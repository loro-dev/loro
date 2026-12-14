use bytes::Bytes;
use loro_common::{
    ContainerID, ContainerType, InternalString, LoroError, LoroResult, LoroValue, OrderedMap,
};
use once_cell::sync::OnceCell;
use tracing::trace;

#[cfg(feature = "counter")]
use crate::state::counter_state::CounterState;
use crate::{
    arena::SharedArena,
    container::idx::ContainerIdx,
    cursor::PosType,
    state::{
        unknown_state::UnknownState, ContainerCreationContext, ContainerState, FastStateSnapshot,
        IndexType, ListState, MapState, MovableListState, RichtextState, State, TreeState,
    },
    utils::utf16::{count_unicode_chars, count_utf16_len},
};

/// Borrowed read-only view over either a materialized `MapState` or a lazy
/// `OrderedMap` cache, avoiding `OnceCell` materialization of the full `LoroValue`.
pub(crate) enum MapReadView<'a> {
    State(&'a MapState),
    Lazy(&'a OrderedMap<String, LoroValue>),
}

impl<'a> MapReadView<'a> {
    #[inline]
    pub(crate) fn get(&self, key: &str) -> Option<&'a LoroValue> {
        match self {
            Self::State(map) => map.get(key),
            Self::Lazy(map) => map.get(key),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::State(map) => map.len(),
            Self::Lazy(map) => map.len(),
        }
    }

    pub(crate) fn for_each(&self, mut f: impl FnMut(&str, &LoroValue)) {
        match self {
            Self::State(map) => {
                for (key, value) in map.iter() {
                    if let Some(v) = value.value.as_ref() {
                        f(key.as_ref(), v);
                    }
                }
            }
            Self::Lazy(map) => {
                for (key, value) in map.iter() {
                    f(key.as_str(), value);
                }
            }
        }
    }

    pub(crate) fn keys(&self) -> Vec<InternalString> {
        match self {
            Self::State(map) => map
                .iter()
                .filter(|(_, value)| value.value.is_some())
                .map(|(key, _)| key.clone())
                .collect(),
            Self::Lazy(map) => map.keys().map(|key| key.as_str().into()).collect(),
        }
    }
}

/// Borrowed read-only view over either a materialized `ListState` /
/// `MovableListState` or a lazy decoded list slice.
pub(crate) enum ListReadView<'a> {
    List(&'a ListState),
    MovableList(&'a MovableListState),
    Slice(&'a [LoroValue]),
}

impl<'a> ListReadView<'a> {
    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<&'a LoroValue> {
        match self {
            Self::List(l) => l.get(index),
            Self::MovableList(l) => l.get(index, IndexType::ForUser),
            Self::Slice(s) => s.get(index),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::List(l) => l.len(),
            Self::MovableList(l) => l.len(),
            Self::Slice(s) => s.len(),
        }
    }

    pub(crate) fn for_each(&self, mut f: impl FnMut(&LoroValue)) {
        match self {
            Self::List(l) => l.iter().for_each(&mut f),
            Self::MovableList(l) => l.iter().for_each(&mut f),
            Self::Slice(s) => s.iter().for_each(&mut f),
        }
    }
}

/// Persistence and incremental-read tracking state of a [`ContainerWrapper`].
///
/// By construction, a flushed wrapper cannot carry a dirty `read_stamp`, and
/// any mutation transitioning to `Dirty` drops any prior stamp atomically.
#[derive(Debug, Clone)]
enum SyncState {
    Flushed,
    Dirty,
    /// One identity per snapshot that first observed this dirty value.
    /// Unlike an access epoch, this changes across uncommitted writes.
    DirtyStamped(std::sync::Arc<()>),
}

#[derive(Debug)]
pub(crate) struct ContainerWrapper {
    depth: usize,
    kind: ContainerType,
    parent: Option<ContainerID>,
    data: ContainerData,
    sync_state: SyncState,
    /// Whether this wrapper is currently enqueued in the store's bounded
    /// decoded-value cache (`InnerStore::value_cache_queue`).
    in_value_cache_queue: bool,
    /// Second-chance bit for the value-cache eviction clock: set on every read
    /// that uses the cached value, cleared when the eviction pass considers
    /// this wrapper.
    value_cache_referenced: bool,
    /// Second-chance bit for cold state demotion (`InnerStore::demote_cold_states`).
    state_referenced: bool,
    /// Exact contribution currently included in `InnerStore::value_cache_bytes`.
    accounted_value_cache_bytes: usize,
    /// Monotonic store operation epoch of the last real state access/mutation.
    last_access_epoch: u64,
}

#[derive(Debug)]
enum ContainerData {
    State(State),
    Lazy(Box<LazyContainerData>),
}

#[derive(Debug)]
struct LazyContainerData {
    /// Lazily decoded snapshot bytes and optional decoded value.
    bytes: Option<Bytes>,
    value: Option<LazyDecodedValue>,
    bytes_offset_for_value: Option<usize>,
    bytes_offset_for_state: Option<usize>,
}

struct DecodedHeader {
    kind: ContainerType,
    depth: usize,
    parent: Option<ContainerID>,
    payload_offset: usize,
}

#[derive(Debug)]
struct LazyDecodedValue {
    kind: LazyDecodedValueKind,
    cached_bytes: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
enum LazyDecodedValueKind {
    Value(LoroValue),
    Text {
        value: LoroValue,
        unicode_len: usize,
        utf16_len: usize,
    },
    Map {
        ordered: OrderedMap<String, LoroValue>,
        value: OnceCell<LoroValue>,
    },
}

impl LazyDecodedValue {
    fn plain(value: LoroValue) -> Self {
        Self {
            kind: LazyDecodedValueKind::Value(value),
            cached_bytes: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    fn text(value: LoroValue) -> Self {
        let text = value
            .as_string()
            .expect("decoded text value should be a string");
        Self {
            kind: LazyDecodedValueKind::Text {
                unicode_len: count_unicode_chars(text.as_bytes()),
                utf16_len: count_utf16_len(text.as_bytes()),
                value,
            },
            cached_bytes: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    fn map(ordered: OrderedMap<String, LoroValue>) -> Self {
        Self {
            kind: LazyDecodedValueKind::Map {
                ordered,
                value: OnceCell::new(),
            },
            cached_bytes: std::sync::atomic::AtomicUsize::new(usize::MAX),
        }
    }

    fn ordered_map_to_loro_value(ordered: &OrderedMap<String, LoroValue>) -> LoroValue {
        LoroValue::Map(
            ordered
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<loro_common::LoroMapValue>(),
        )
    }

    fn to_loro_value(&self) -> LoroValue {
        match &self.kind {
            LazyDecodedValueKind::Value(value) | LazyDecodedValueKind::Text { value, .. } => {
                value.clone()
            }
            LazyDecodedValueKind::Map { ordered, value } => {
                let mut initialized = false;
                let v = value.get_or_init(|| {
                    initialized = true;
                    Self::ordered_map_to_loro_value(ordered)
                });
                if initialized {
                    self.cached_bytes
                        .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
                }
                v.clone()
            }
        }
    }

    fn to_loro_value_ephemeral(&self) -> LoroValue {
        match &self.kind {
            LazyDecodedValueKind::Value(value) | LazyDecodedValueKind::Text { value, .. } => {
                value.clone()
            }
            LazyDecodedValueKind::Map { ordered, value } => value
                .get()
                .cloned()
                .unwrap_or_else(|| Self::ordered_map_to_loro_value(ordered)),
        }
    }

    fn as_map(&self) -> Option<&OrderedMap<String, LoroValue>> {
        match &self.kind {
            LazyDecodedValueKind::Map { ordered, .. } => Some(ordered),
            _ => None,
        }
    }

    fn text_len(&self, pos_type: PosType) -> Option<usize> {
        let LazyDecodedValueKind::Text {
            value,
            unicode_len,
            utf16_len,
        } = &self.kind
        else {
            return None;
        };
        match pos_type {
            PosType::Unicode => Some(*unicode_len),
            PosType::Utf16 => Some(*utf16_len),
            PosType::Event if cfg!(feature = "wasm") => Some(*utf16_len),
            PosType::Event => Some(*unicode_len),
            PosType::Bytes => value.as_string().map(|s| s.len()),
            PosType::Entity => None,
        }
    }

    fn estimated_bytes(&self) -> usize {
        let cached = self.cached_bytes.load(std::sync::atomic::Ordering::Relaxed);
        if cached != usize::MAX {
            return cached;
        }
        let computed = match &self.kind {
            LazyDecodedValueKind::Value(value) | LazyDecodedValueKind::Text { value, .. } => {
                std::mem::size_of::<Self>()
                    .saturating_add(value.estimated_heap_bytes())
                    .saturating_sub(std::mem::size_of::<LoroValue>())
            }
            LazyDecodedValueKind::Map { ordered, value } => {
                let ordered_bytes: usize = ordered
                    .iter()
                    .map(|(k, v)| k.capacity() + v.estimated_heap_bytes() + 32)
                    .sum();
                let materialized = value.get().map_or(0, |v| v.estimated_heap_bytes());
                std::mem::size_of::<Self>()
                    .saturating_add(ordered_bytes)
                    .saturating_add(materialized)
            }
        };
        self.cached_bytes
            .store(computed, std::sync::atomic::Ordering::Relaxed);
        computed
    }
}

impl ContainerWrapper {
    pub fn new(state: State, arena: &SharedArena) -> Self {
        let idx = state.container_idx();
        let parent = arena
            .get_parent(idx)
            .and_then(|p| arena.get_container_id(p));
        let depth = arena
            .get_depth(idx)
            .expect("InternalError: a container gets state only once its parent is known")
            .get() as usize;
        Self {
            depth,
            parent,
            kind: idx.get_type(),
            data: ContainerData::State(state),
            sync_state: SyncState::Dirty,
            in_value_cache_queue: false,
            value_cache_referenced: false,
            state_referenced: true,
            accounted_value_cache_bytes: 0,
            last_access_epoch: 0,
        }
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub(crate) fn kind(&self) -> ContainerType {
        self.kind
    }

    /// It will not decode the state if it is not decoded
    #[allow(unused)]
    pub fn try_get_state(&self) -> Option<&State> {
        match &self.data {
            ContainerData::State(state) => Some(state),
            ContainerData::Lazy(_) => None,
        }
    }

    /// It will decode the state if it is not decoded
    pub fn get_state(&mut self, idx: ContainerIdx, ctx: ContainerCreationContext) -> &State {
        self.decode_state(idx, ctx).unwrap();
        self.state_referenced = true;
        match &self.data {
            ContainerData::State(state) => state,
            ContainerData::Lazy(_) => unreachable!("ContainerWrapper state should be decoded"),
        }
    }

    /// It will decode the state if it is not decoded
    pub fn get_state_mut(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> &mut State {
        self.decode_state(idx, ctx).unwrap();
        self.sync_state = SyncState::Dirty;
        self.state_referenced = true;
        match &mut self.data {
            ContainerData::State(state) => state,
            ContainerData::Lazy(_) => unreachable!("ContainerWrapper state should be decoded"),
        }
    }

    pub(crate) fn try_get_value(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<LoroValue> {
        match &mut self.data {
            ContainerData::State(state) => {
                trace!("state");
                self.state_referenced = true;
                Ok(state.get_value())
            }
            ContainerData::Lazy(lazy) if lazy.value.is_some() => {
                trace!("value");
                Ok(lazy.value.as_ref().unwrap().to_loro_value())
            }
            ContainerData::Lazy(_) => {
                trace!("decode value");
                self.decode_value(idx, ctx)?;
                match &mut self.data {
                    ContainerData::State(state) => Ok(state.get_value()),
                    ContainerData::Lazy(lazy) => Ok(lazy.value.as_ref().unwrap().to_loro_value()),
                }
            }
        }
    }

    pub fn get_value(&mut self, idx: ContainerIdx, ctx: ContainerCreationContext) -> LoroValue {
        self.try_get_value(idx, ctx).unwrap()
    }

    /// Return no answer when a map would need decoding. In particular, do not
    /// initialize a lazy map's OnceCell just to ask whether its value is empty.
    pub(super) fn resident_map_is_empty(&self) -> Option<bool> {
        match &self.data {
            ContainerData::State(State::MapState(map)) => Some(map.len() == 0),
            ContainerData::Lazy(lazy) => lazy.value.as_ref()?.as_map().map(OrderedMap::is_empty),
            _ => None,
        }
    }

    /// Read the current value without populating the lazy-value cache.
    ///
    /// Snapshot export uses this while walking reachable containers. Keeping the decoded value
    /// on every lazy wrapper would turn that walk into full state materialization.
    pub(crate) fn try_get_value_ephemeral(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<LoroValue> {
        match &mut self.data {
            ContainerData::State(state) => Ok(state.get_value()),
            ContainerData::Lazy(lazy) if lazy.value.is_some() => {
                Ok(lazy.value.as_ref().unwrap().to_loro_value_ephemeral())
            }
            ContainerData::Lazy(lazy) => {
                let Some(bytes) = lazy.bytes.clone() else {
                    return Ok(self.kind.default_value());
                };
                let mut temporary = Self::try_new_from_bytes(bytes)?;
                temporary.try_get_value(idx, ctx)
            }
        }
    }

    pub(crate) fn parent_and_shallow_value_from_cold_bytes(
        bytes: Bytes,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<(Option<ContainerID>, crate::state::ContainerShallowValue)> {
        Self::read_cold(bytes, idx.get_type(), || idx, ctx)
    }

    fn read_cold(
        bytes: Bytes,
        expected_kind: ContainerType,
        idx: impl FnOnce() -> ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<(Option<ContainerID>, crate::state::ContainerShallowValue)> {
        let cold_kind = match expected_kind {
            ContainerType::Map => Some(crate::state::ColdCollectionKind::Map),
            ContainerType::List | ContainerType::MovableList => {
                Some(crate::state::ColdCollectionKind::List)
            }
            _ => None,
        };
        if let Some(cold_kind) = cold_kind {
            let header = Self::decode_checked_header(&bytes, expected_kind)?;
            let cold = crate::state::ColdPostcard::parse(bytes, header.payload_offset, cold_kind)?;
            return Ok((
                header.parent,
                crate::state::ContainerShallowValue::ColdPostcard(cold),
            ));
        }
        let mut temporary = Self::try_new_from_bytes(bytes)?;
        let parent = temporary.parent().cloned();
        let value = temporary.try_get_value(idx(), ctx)?;
        Ok((parent, crate::state::ContainerShallowValue::Value(value)))
    }

    fn decode_checked_header(
        bytes: &[u8],
        expected_kind: ContainerType,
    ) -> LoroResult<DecodedHeader> {
        let header = Self::decode_header(bytes)?;
        if header.kind != expected_kind {
            return Err(LoroError::DecodeError(
                "Decode container state failed: container kind mismatch".into(),
            ));
        }
        Ok(header)
    }

    pub(crate) fn with_cold_value<'reader, R>(
        bytes: Bytes,
        id: &ContainerID,
        arena: &SharedArena,
        ctx: ContainerCreationContext,
        visit: impl FnOnce(crate::state::SnapshotValue<'_, 'reader>) -> R,
    ) -> LoroResult<R> {
        use crate::state::SnapshotValue;
        let kind = id.container_type();
        if kind == ContainerType::Text {
            // Borrow the leading postcard string directly from the validated
            // block. The full text can be several MiB for a single container.
            let header = Self::decode_checked_header(&bytes, kind)?;
            let (text, _) = postcard::take_from_bytes::<&str>(&bytes[header.payload_offset..])
                .map_err(|_| LoroError::DecodeError("Decode text value failed".into()))?;
            return Ok(visit(SnapshotValue::Text(text)));
        }
        let (_, value) = Self::read_cold(bytes, kind, || arena.register_container(id), ctx)?;
        Ok(visit(SnapshotValue::Container(value)))
    }

    pub(crate) fn shallow_value_from_cold_bytes(
        bytes: Bytes,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<crate::state::ContainerShallowValue> {
        Self::parent_and_shallow_value_from_cold_bytes(bytes, idx, ctx).map(|(_, value)| value)
    }

    pub(crate) fn try_get_shallow_value_shared_ephemeral(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<crate::state::ContainerShallowValue> {
        use crate::state::{ContainerShallowValue, State};
        match &mut self.data {
            ContainerData::State(State::MapState(map_state)) => Ok(
                ContainerShallowValue::SharedMap(Box::new(map_state.to_shared_map())),
            ),
            ContainerData::State(state) => Ok(ContainerShallowValue::Value(state.get_value())),
            ContainerData::Lazy(lazy) => {
                if let Some(cached) = lazy.value.as_ref() {
                    if !matches!(
                        &cached.kind,
                        LazyDecodedValueKind::Map { value, .. } if value.get().is_none()
                    ) {
                        return Ok(ContainerShallowValue::Value(
                            cached.to_loro_value_ephemeral(),
                        ));
                    }
                }
                let Some(bytes) = lazy.bytes.clone() else {
                    if let Some(cached) = lazy.value.as_ref() {
                        return Ok(ContainerShallowValue::Value(
                            cached.to_loro_value_ephemeral(),
                        ));
                    }
                    return Ok(ContainerShallowValue::Value(self.kind.default_value()));
                };
                Self::shallow_value_from_cold_bytes(bytes, idx, ctx)
            }
        }
    }

    /// Meta map ids of every node in a tree container, including deleted nodes, without caching
    /// a decoded state that was not already resident.
    ///
    /// The tree's `LoroValue` only lists alive nodes, but a deleted node can be revived by a later
    /// op (a move out of a deleted ancestor, or a peer's `Move` of a directly deleted node) and
    /// then its meta map is live again. Retention walks use this instead of the value.
    pub(crate) fn try_get_tree_meta_ids_ephemeral(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<Vec<ContainerID>> {
        debug_assert_eq!(self.kind, ContainerType::Tree);
        match &self.data {
            ContainerData::State(state) => Ok(state.get_child_containers()),
            ContainerData::Lazy(lazy) => {
                let Some(bytes) = lazy.bytes.clone() else {
                    return Ok(Vec::new());
                };
                let mut temporary = Self::try_new_from_bytes(bytes)?;
                temporary.decode_state(idx, ctx)?;
                Ok(temporary.try_get_state().unwrap().get_child_containers())
            }
        }
    }

    pub(crate) fn with_map_read<R>(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
        f: impl FnOnce(MapReadView<'_>) -> R,
    ) -> Option<R> {
        self.decode_value(idx, ctx).unwrap();
        match &self.data {
            ContainerData::State(state) => {
                Some(f(MapReadView::State(state.as_map_state().unwrap())))
            }
            ContainerData::Lazy(lazy) => Some(f(MapReadView::Lazy(lazy.value.as_ref()?.as_map()?))),
        }
    }

    pub(crate) fn with_list_read<R>(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
        f: impl FnOnce(ListReadView<'_>) -> R,
    ) -> Option<R> {
        if matches!(self.data, ContainerData::Lazy(_)) {
            self.decode_value(idx, ctx).unwrap();
        }
        match &self.data {
            ContainerData::State(state) => match self.kind {
                ContainerType::List => Some(f(ListReadView::List(state.as_list_state().unwrap()))),
                ContainerType::MovableList => Some(f(ListReadView::MovableList(
                    state.as_movable_list_state().unwrap(),
                ))),
                _ => None,
            },
            ContainerData::Lazy(lazy) => match lazy.value.as_ref()? {
                LazyDecodedValue {
                    kind: LazyDecodedValueKind::Value(LoroValue::List(list)),
                    ..
                } => Some(f(ListReadView::Slice(list.as_slice()))),
                _ => None,
            },
        }
    }

    pub(crate) fn text_len(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
        pos_type: PosType,
    ) -> Option<usize> {
        if pos_type == PosType::Entity {
            return Some(
                self.get_state(idx, ctx)
                    .as_richtext_state()
                    .unwrap()
                    .len_entity(),
            );
        }
        self.decode_value(idx, ctx).unwrap();
        match &mut self.data {
            ContainerData::State(state) => {
                Some(state.as_richtext_state_mut().unwrap().len(pos_type))
            }
            ContainerData::Lazy(lazy) => lazy.value.as_ref()?.text_len(pos_type),
        }
    }

    pub fn encode(&mut self) -> Bytes {
        let ContainerData::State(state) = &mut self.data else {
            let lazy = match &self.data {
                ContainerData::Lazy(lazy) => lazy,
                ContainerData::State(_) => unreachable!(),
            };
            assert!(self.is_flushed(), "lazy container should be flushed");
            return lazy.bytes.as_ref().unwrap().clone();
        };

        // ContainerType
        // Depth
        // ParentID
        // StateSnapshot
        let cap = state
            .as_richtext_state()
            .map(|s| s.encoded_capacity())
            .unwrap_or(0);
        let mut output = if cap > 64 * 1024 {
            Vec::with_capacity(cap.saturating_add(128))
        } else {
            Vec::new()
        };
        output.push(self.kind.to_u8());
        loro_common::write_uleb128(&mut output, self.depth as u64);
        postcard::to_io(&self.parent, &mut output).unwrap();
        state.encode_snapshot_fast(&mut output);
        output.into()
    }

    /// Decode the wrapper header (kind, depth, parent id) and locate where the
    /// container state payload starts. Single source of truth for the header
    /// layout written by [`Self::encode`].
    fn decode_header(bytes: &[u8]) -> LoroResult<DecodedHeader> {
        fn err() -> LoroError {
            LoroError::DecodeError("Decode container state failed".to_string().into_boxed_str())
        }

        if bytes.is_empty() {
            return Err(err());
        }
        let kind = ContainerType::try_from_u8(bytes[0])?;
        let mut reader = &bytes[1..];
        let depth = leb128::read::unsigned(&mut reader).map_err(|_| err())?;
        let (parent, reader) =
            postcard::take_from_bytes::<Option<ContainerID>>(reader).map_err(|_| err())?;
        Ok(DecodedHeader {
            kind,
            depth: depth as usize,
            parent,
            payload_offset: bytes.len() - reader.len(),
        })
    }

    /// Byte offset where the container state payload starts inside an encoded
    /// [`ContainerWrapper`] value (after the kind byte, depth, and parent id).
    pub(crate) fn payload_offset(bytes: &[u8]) -> LoroResult<usize> {
        Ok(Self::decode_header(bytes)?.payload_offset)
    }

    /// Parent id encoded in the header of a stored container wrapper, read
    /// without touching the state payload.
    pub(crate) fn try_decode_parent(bytes: &[u8]) -> LoroResult<Option<ContainerID>> {
        Ok(Self::decode_header(bytes)?.parent)
    }

    pub fn new_from_bytes(bytes: Bytes) -> Self {
        Self::try_new_from_bytes(bytes).unwrap()
    }

    /// Copy small lazy bytes out of their KV block, for a wrapper built from KV bytes that
    /// stays resident as a lazy wrapper; see `crate::utils::detach_small_kv_value`. Call it
    /// after `new_from_bytes` has validated the header. Offsets into the bytes stay valid:
    /// the copy is identical.
    pub(crate) fn detach_small_kv_bytes(&mut self) {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(bytes) = lazy.bytes.take() {
                lazy.bytes = Some(crate::utils::detach_small_kv_value(bytes));
            }
        }
    }

    #[cfg(test)]
    pub(super) fn lazy_bytes_ptr_for_test(&self) -> Option<*const u8> {
        match &self.data {
            ContainerData::Lazy(lazy) => lazy.bytes.as_ref().map(|b| b.as_ptr()),
            ContainerData::State(_) => None,
        }
    }

    pub fn try_new_from_bytes(bytes: Bytes) -> LoroResult<Self> {
        let header = Self::decode_header(&bytes)?;
        Ok(Self {
            depth: header.depth,
            kind: header.kind,
            parent: header.parent,
            data: ContainerData::Lazy(Box::new(LazyContainerData {
                value: None,
                bytes: Some(bytes.clone()),
                bytes_offset_for_value: Some(header.payload_offset),
                bytes_offset_for_state: None,
            })),
            sync_state: SyncState::Flushed,
            in_value_cache_queue: false,
            value_cache_referenced: false,
            state_referenced: false,
            accounted_value_cache_bytes: 0,
            last_access_epoch: 0,
        })
    }

    fn decode_value(&mut self, idx: ContainerIdx, ctx: ContainerCreationContext) -> LoroResult<()> {
        if matches!(self.data, ContainerData::State(_)) {
            return Ok(());
        }

        if matches!(&self.data, ContainerData::Lazy(lazy) if lazy.value.is_some()) {
            return Ok(());
        }

        let (v, state_offset, decoded_state) = self.decode_value_from_bytes(idx, ctx)?;
        if let Some(state) = decoded_state {
            self.data = ContainerData::State(state);
            return Ok(());
        }

        let ContainerData::Lazy(lazy) = &mut self.data else {
            unreachable!();
        };
        lazy.value = Some(v);
        lazy.bytes_offset_for_state = Some(state_offset);
        Ok(())
    }

    pub(super) fn has_cached_value(&self) -> bool {
        match &self.data {
            ContainerData::State(_) => true,
            ContainerData::Lazy(lazy) => lazy.value.is_some(),
        }
    }

    /// Whether this wrapper holds an evictable cached decoded value: a flushed
    /// lazy wrapper is a pure cache over the KV bytes, so dropping it loses
    /// nothing (a later read re-creates it from the KV store).
    pub(super) fn is_evictable_cached_value(&self) -> bool {
        self.is_flushed() && matches!(&self.data, ContainerData::Lazy(lazy) if lazy.value.is_some())
    }

    pub(super) fn is_in_value_cache_queue(&self) -> bool {
        self.in_value_cache_queue
    }

    pub(super) fn set_in_value_cache_queue(&mut self, value: bool) {
        self.in_value_cache_queue = value;
    }

    pub(super) fn mark_value_cache_referenced(&mut self) {
        self.value_cache_referenced = true;
    }

    /// Returns and clears the second-chance bit.
    pub(super) fn take_value_cache_referenced(&mut self) -> bool {
        std::mem::take(&mut self.value_cache_referenced)
    }

    pub(super) fn estimated_cached_value_bytes(&self) -> usize {
        match &self.data {
            ContainerData::State(_) => 0,
            ContainerData::Lazy(lazy) => lazy.value.as_ref().map_or(0, |v| v.estimated_bytes()),
        }
    }

    pub(super) fn replace_accounted_value_cache_bytes(&mut self, bytes: usize) -> usize {
        std::mem::replace(&mut self.accounted_value_cache_bytes, bytes)
    }

    pub(super) fn take_accounted_value_cache_bytes(&mut self) -> usize {
        std::mem::take(&mut self.accounted_value_cache_bytes)
    }

    pub(super) fn needs_value_cache_tracking(&self) -> bool {
        self.accounted_value_cache_bytes != 0 || self.is_evictable_cached_value()
    }

    #[inline]
    pub(super) fn try_mark_value_cache_hit(&mut self) -> bool {
        if self.in_value_cache_queue
            && self.is_evictable_cached_value()
            && self.estimated_cached_value_bytes() == self.accounted_value_cache_bytes
        {
            self.value_cache_referenced = true;
            true
        } else {
            false
        }
    }

    pub(super) fn is_materialized_state(&self) -> bool {
        matches!(self.data, ContainerData::State(_))
    }

    pub(super) fn is_fully_materialized_state(&self) -> bool {
        match &self.data {
            ContainerData::State(State::RichtextState(s)) => s.is_loaded(),
            ContainerData::State(_) => true,
            ContainerData::Lazy(_) => false,
        }
    }

    pub(super) fn take_state_referenced(&mut self) -> bool {
        std::mem::take(&mut self.state_referenced)
    }

    #[inline]
    pub(super) fn last_access_epoch(&self) -> u64 {
        self.last_access_epoch
    }

    #[inline]
    pub(super) fn set_last_access_epoch(&mut self, epoch: u64) {
        self.last_access_epoch = epoch;
    }

    pub(crate) fn estimated_state_bytes(&self) -> usize {
        match &self.data {
            ContainerData::State(state) => {
                std::mem::size_of::<Self>().saturating_add(state.estimated_heap_bytes())
            }
            ContainerData::Lazy(_) => {
                std::mem::size_of::<Self>().saturating_add(std::mem::size_of::<LazyContainerData>())
            }
        }
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        if let ContainerData::State(state) = &mut self.data {
            state.reclaim_auxiliary_caches();
        }
    }

    #[cfg(test)]
    pub(super) fn has_cached_value_for_test(&self) -> bool {
        self.has_cached_value()
    }

    #[cfg(test)]
    pub(super) fn has_materialized_map_value_for_test(&self) -> bool {
        let ContainerData::Lazy(lazy) = &self.data else {
            return false;
        };
        matches!(
            lazy.value.as_ref().map(|v| &v.kind),
            Some(LazyDecodedValueKind::Map { value, .. }) if value.get().is_some()
        )
    }

    fn value_bytes_and_offset(&mut self) -> Option<(Bytes, usize)> {
        let ContainerData::Lazy(lazy) = &mut self.data else {
            return None;
        };

        let bytes = lazy.bytes.as_ref()?.clone();
        if lazy.bytes_offset_for_value.is_none() {
            lazy.bytes_offset_for_value = Some(Self::decode_header(&bytes).unwrap().payload_offset);
        }

        Some((bytes, lazy.bytes_offset_for_value.unwrap()))
    }

    fn decode_value_from_bytes(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<(LazyDecodedValue, usize, Option<State>)> {
        let Some((bytes, value_offset)) = self.value_bytes_and_offset() else {
            return Ok((LazyDecodedValue::plain(self.kind.default_value()), 0, None));
        };
        let b = &bytes[value_offset..];
        macro_rules! decode_plain {
            ($ty:ty) => {{
                let (v, rest) = <$ty>::decode_value(b)?;
                (
                    LazyDecodedValue::plain(v),
                    b.len() - rest.len() + value_offset,
                )
            }};
        }

        let mut decoded_state = None;
        let (v, state_offset) = match self.kind {
            ContainerType::Text => {
                let (v, rest) = RichtextState::decode_value(b)?;
                (
                    LazyDecodedValue::text(v),
                    b.len() - rest.len() + value_offset,
                )
            }
            ContainerType::Map => {
                let (v, rest) = MapState::decode_value_as_btree_map(b)?;
                (
                    LazyDecodedValue::map(v),
                    b.len() - rest.len() + value_offset,
                )
            }
            ContainerType::Tree => {
                let mut state = TreeState::decode_snapshot_fast(idx, (LoroValue::Null, b), ctx)?;
                let value = state.get_value();
                decoded_state = Some(State::TreeState(Box::new(state)));
                (LazyDecodedValue::plain(value), value_offset)
            }
            ContainerType::List => decode_plain!(ListState),
            ContainerType::MovableList => decode_plain!(MovableListState),
            #[cfg(feature = "counter")]
            ContainerType::Counter => decode_plain!(CounterState),
            ContainerType::Unknown(_) => decode_plain!(UnknownState),
        };

        Ok((v, state_offset, decoded_state))
    }

    pub(super) fn decode_state(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<()> {
        if matches!(self.data, ContainerData::State(_)) {
            return Ok(());
        }

        let need_value = matches!(&self.data, ContainerData::Lazy(lazy) if lazy.value.is_none());
        if need_value {
            self.decode_value(idx, ctx)?;
        }

        if matches!(self.data, ContainerData::State(_)) {
            return Ok(());
        }

        let ContainerData::Lazy(lazy) = &self.data else {
            unreachable!();
        };
        let bytes = lazy.bytes.as_ref().unwrap();
        let offset = lazy.bytes_offset_for_state.unwrap();
        let b = &bytes[offset..];
        let v = lazy.value.as_ref().unwrap().to_loro_value();
        macro_rules! decode_state_arm {
            ($ty:ty) => {
                <$ty>::decode_snapshot_fast(idx, (v, b), ctx)?.into()
            };
        }
        let state: State = match self.kind {
            ContainerType::Text => decode_state_arm!(RichtextState),
            ContainerType::Map => decode_state_arm!(MapState),
            ContainerType::List => decode_state_arm!(ListState),
            ContainerType::MovableList => decode_state_arm!(MovableListState),
            ContainerType::Tree => decode_state_arm!(TreeState),
            #[cfg(feature = "counter")]
            ContainerType::Counter => decode_state_arm!(CounterState),
            ContainerType::Unknown(_) => decode_state_arm!(UnknownState),
        };
        self.data = ContainerData::State(state);
        self.state_referenced = true;
        Ok(())
    }

    #[allow(unused)]
    pub(crate) fn is_state_empty(&self) -> bool {
        match &self.data {
            ContainerData::State(state) => state.is_state_empty(),
            ContainerData::Lazy(lazy) => {
                // FIXME: it's not very accurate...
                lazy.bytes.as_ref().unwrap().len() > 10
            }
        }
    }

    /// Whether a deleted root's state can be left out of the store (and so of
    /// snapshots) without losing anything later ops need: its value is cleared, and
    /// a text holds no style anchors either. Text op positions are entity indexes
    /// and every anchor counts as one, so a replica without them misplaces every
    /// later op on the text (or fails to import it). See
    /// `context/delete-root-container.md`.
    pub(crate) fn is_deleted_root_value_cleared(&mut self) -> bool {
        use crate::state::deleted_root_container_value_is_cleared as is_cleared;
        match &mut self.data {
            ContainerData::State(state) => {
                is_cleared(self.kind, &state.get_value())
                    && state
                        .as_richtext_state()
                        .is_none_or(|text| text.len_entity() == 0)
            }
            // A lazy text's value does not show its anchors; keep it.
            ContainerData::Lazy(_) if self.kind == ContainerType::Text => false,
            ContainerData::Lazy(lazy) => lazy
                .value
                .as_ref()
                .is_some_and(|value| is_cleared(self.kind, &value.to_loro_value())),
        }
    }

    pub(crate) fn is_flushed(&self) -> bool {
        matches!(self.sync_state, SyncState::Flushed)
    }

    pub(super) fn mark_flushed(&mut self) {
        self.sync_state = SyncState::Flushed;
    }

    /// Return the read stamp for a dirty wrapper (assigning `current` on first
    /// observation), or `None` if the wrapper is already flushed.
    pub(super) fn dirty_read_stamp(
        &mut self,
        current: Option<&std::sync::Arc<()>>,
    ) -> Option<Option<std::sync::Arc<()>>> {
        match &self.sync_state {
            SyncState::Flushed => None,
            SyncState::DirtyStamped(stamp) => Some(current.map(|_| stamp.clone())),
            SyncState::Dirty => {
                let assigned = current.cloned();
                if let Some(s) = &assigned {
                    self.sync_state = SyncState::DirtyStamped(s.clone());
                }
                Some(assigned)
            }
        }
    }

    pub(crate) fn parent(&self) -> Option<&ContainerID> {
        self.parent.as_ref()
    }
}
