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
    /// Monotonic store operation epoch of the last real state access/mutation.
    last_access_epoch: u64,
}

// Keep per-container store wrappers compact (one per resident container slot).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<ContainerWrapper>() <= 96);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<ContainerWrapper>() <= 64);

#[derive(Debug)]
enum ContainerData {
    State {
        state: State,
        sync_state: SyncState,
        /// Second-chance bit for cold state demotion (`InnerStore::demote_cold_states`).
        referenced: bool,
    },
    /// Always flushed (backed by `InnerStore::kv`).
    Lazy(Box<LazyContainerData>),
}

/// Value-cache bookkeeping for a `LazyContainerData::ValueDecoded` wrapper.
#[derive(Debug, Default)]
struct ValueCacheMeta {
    /// Whether this wrapper is currently enqueued in `InnerStore::value_cache_queue`.
    in_queue: bool,
    /// Second-chance bit for the value-cache eviction clock.
    referenced: bool,
    /// Exact contribution currently included in `InnerStore::value_cache_bytes`.
    accounted_bytes: usize,
}

#[derive(Debug)]
enum LazyContainerData {
    Encoded {
        bytes: Bytes,
        payload_offset: usize,
    },
    ValueDecoded {
        bytes: Bytes,
        value: LazyDecodedValue,
        state_offset: usize,
        cache: ValueCacheMeta,
    },
}

impl LazyContainerData {
    #[inline]
    fn bytes(&self) -> &Bytes {
        match self {
            Self::Encoded { bytes, .. } | Self::ValueDecoded { bytes, .. } => bytes,
        }
    }

    #[inline]
    fn bytes_mut(&mut self) -> &mut Bytes {
        match self {
            Self::Encoded { bytes, .. } | Self::ValueDecoded { bytes, .. } => bytes,
        }
    }

    #[inline]
    fn value(&self) -> Option<&LazyDecodedValue> {
        match self {
            Self::Encoded { .. } => None,
            Self::ValueDecoded { value, .. } => Some(value),
        }
    }

    #[inline]
    fn cache(&self) -> Option<&ValueCacheMeta> {
        match self {
            Self::Encoded { .. } => None,
            Self::ValueDecoded { cache, .. } => Some(cache),
        }
    }

    #[inline]
    fn cache_mut(&mut self) -> Option<&mut ValueCacheMeta> {
        match self {
            Self::Encoded { .. } => None,
            Self::ValueDecoded { cache, .. } => Some(cache),
        }
    }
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
            // The wrapper header must match the full type on the KV key.
            // ContainerIdx only has four bits for an unknown kind (#1445).
            kind: if idx.is_unknown() {
                arena.get_container_id(idx).unwrap().container_type()
            } else {
                idx.get_type()
            },
            data: ContainerData::State {
                state,
                sync_state: SyncState::Dirty,
                referenced: true,
            },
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
            ContainerData::State { state, .. } => Some(state),
            ContainerData::Lazy(_) => None,
        }
    }

    /// It will decode the state if it is not decoded.
    pub fn get_state(&mut self, idx: ContainerIdx, ctx: ContainerCreationContext) -> &State {
        let _ = self.decode_state(idx, ctx).unwrap();
        let ContainerData::State {
            state, referenced, ..
        } = &mut self.data
        else {
            unreachable!("ContainerWrapper state should be decoded");
        };
        *referenced = true;
        state
    }

    /// It will decode the state if it is not decoded.
    pub fn get_state_mut(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> &mut State {
        let _ = self.decode_state(idx, ctx).unwrap();
        let ContainerData::State {
            state,
            sync_state,
            referenced,
        } = &mut self.data
        else {
            unreachable!("ContainerWrapper state should be decoded");
        };
        *sync_state = SyncState::Dirty;
        *referenced = true;
        state
    }

    pub(crate) fn try_get_value(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<LoroValue> {
        match &mut self.data {
            ContainerData::State {
                state, referenced, ..
            } => {
                trace!("state");
                *referenced = true;
                Ok(state.get_value())
            }
            ContainerData::Lazy(lazy) => {
                if let Some(value) = lazy.value() {
                    trace!("value");
                    return Ok(value.to_loro_value());
                }
                trace!("decode value");
                self.decode_value(idx, ctx)?;
                match &mut self.data {
                    ContainerData::State { state, .. } => Ok(state.get_value()),
                    ContainerData::Lazy(lazy) => Ok(lazy
                        .value()
                        .expect("decode_value populates lazy value")
                        .to_loro_value()),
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
            ContainerData::State {
                state: State::MapState(map),
                ..
            } => Some(map.len() == 0),
            ContainerData::Lazy(lazy) => lazy.value()?.as_map().map(OrderedMap::is_empty),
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
            ContainerData::State { state, .. } => Ok(state.get_value()),
            ContainerData::Lazy(lazy) => match lazy.as_ref() {
                LazyContainerData::ValueDecoded { value, .. } => {
                    Ok(value.to_loro_value_ephemeral())
                }
                LazyContainerData::Encoded { bytes, .. } => {
                    let mut temporary = Self::try_new_from_bytes(bytes.clone())?;
                    temporary.try_get_value(idx, ctx)
                }
            },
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
            ContainerData::State {
                state: State::MapState(map_state),
                ..
            } => Ok(ContainerShallowValue::SharedMap(Box::new(
                map_state.to_shared_map(),
            ))),
            ContainerData::State { state, .. } => {
                Ok(ContainerShallowValue::Value(state.get_value()))
            }
            ContainerData::Lazy(lazy) => {
                if let Some(cached) = lazy.value() {
                    if !matches!(
                        &cached.kind,
                        LazyDecodedValueKind::Map { value, .. } if value.get().is_none()
                    ) {
                        return Ok(ContainerShallowValue::Value(
                            cached.to_loro_value_ephemeral(),
                        ));
                    }
                }
                Self::shallow_value_from_cold_bytes(lazy.bytes().clone(), idx, ctx)
            }
        }
    }

    /// Bounded variant of [`Self::try_get_shallow_value_shared_ephemeral`] that
    /// rejects oversized resident or lazy wrappers via O(1) metadata checks
    /// before decoding or cloning their values.
    pub(crate) fn try_get_shallow_value_bounded(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
        max_children: usize,
        max_bytes: usize,
    ) -> LoroResult<Option<crate::state::ContainerShallowValue>> {
        use crate::state::State;
        let exceeds = match &self.data {
            ContainerData::State { state, .. } => match state {
                State::TreeState(t) => t.trees_len() > max_children,
                State::RichtextState(t) => t.len_utf8() > max_bytes,
                State::MapState(m) => m.len().saturating_mul(5) > max_bytes,
                State::ListState(l) => l.len().saturating_mul(2) > max_bytes,
                State::MovableListState(l) => l.len().saturating_mul(2) > max_bytes,
                _ => false,
            },
            ContainerData::Lazy(lazy) => lazy.bytes().len() > max_bytes,
        };
        if exceeds {
            return Ok(None);
        }
        self.try_get_shallow_value_shared_ephemeral(idx, ctx)
            .map(Some)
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
            ContainerData::State { state, .. } => Ok(state.get_child_containers()),
            ContainerData::Lazy(lazy) => {
                let mut temporary = Self::try_new_from_bytes(lazy.bytes().clone())?;
                let _ = temporary.decode_state(idx, ctx)?;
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
            ContainerData::State { state, .. } => {
                Some(f(MapReadView::State(state.as_map_state().unwrap())))
            }
            ContainerData::Lazy(lazy) => Some(f(MapReadView::Lazy(lazy.value()?.as_map()?))),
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
            ContainerData::State { state, .. } => match self.kind {
                ContainerType::List => Some(f(ListReadView::List(state.as_list_state().unwrap()))),
                ContainerType::MovableList => Some(f(ListReadView::MovableList(
                    state.as_movable_list_state().unwrap(),
                ))),
                _ => None,
            },
            ContainerData::Lazy(lazy) => match lazy.value()? {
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
            ContainerData::State { state, .. } => {
                Some(state.as_richtext_state_mut().unwrap().len(pos_type))
            }
            ContainerData::Lazy(lazy) => lazy.value()?.text_len(pos_type),
        }
    }

    pub fn encode(&mut self) -> Bytes {
        let ContainerData::State { state, .. } = &mut self.data else {
            let ContainerData::Lazy(lazy) = &self.data else {
                unreachable!()
            };
            return lazy.bytes().clone();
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
            let bytes = std::mem::take(lazy.bytes_mut());
            *lazy.bytes_mut() = crate::utils::detach_small_kv_value(bytes);
        }
    }

    #[cfg(test)]
    pub(super) fn lazy_bytes_ptr_for_test(&self) -> Option<*const u8> {
        match &self.data {
            ContainerData::Lazy(lazy) => Some(lazy.bytes().as_ptr()),
            ContainerData::State { .. } => None,
        }
    }

    pub fn try_new_from_bytes(bytes: Bytes) -> LoroResult<Self> {
        let header = Self::decode_header(&bytes)?;
        Ok(Self {
            depth: header.depth,
            kind: header.kind,
            parent: header.parent,
            data: ContainerData::Lazy(Box::new(LazyContainerData::Encoded {
                bytes,
                payload_offset: header.payload_offset,
            })),
            last_access_epoch: 0,
        })
    }

    fn decode_value(&mut self, idx: ContainerIdx, ctx: ContainerCreationContext) -> LoroResult<()> {
        let (bytes, payload_offset) = match &self.data {
            ContainerData::State { .. } => return Ok(()),
            ContainerData::Lazy(lazy) => match lazy.as_ref() {
                LazyContainerData::ValueDecoded { .. } => return Ok(()),
                LazyContainerData::Encoded {
                    bytes,
                    payload_offset,
                } => (bytes.clone(), *payload_offset),
            },
        };

        let (value, state_offset, decoded_state) =
            self.decode_value_from_bytes(&bytes, payload_offset, idx, ctx)?;
        if let Some(state) = decoded_state {
            self.data = ContainerData::State {
                state,
                sync_state: SyncState::Flushed,
                referenced: true,
            };
            return Ok(());
        }

        self.data = ContainerData::Lazy(Box::new(LazyContainerData::ValueDecoded {
            bytes,
            value,
            state_offset,
            cache: ValueCacheMeta::default(),
        }));
        Ok(())
    }

    pub(super) fn has_cached_value(&self) -> bool {
        match &self.data {
            ContainerData::State { .. } => true,
            ContainerData::Lazy(lazy) => lazy.value().is_some(),
        }
    }

    /// Whether this wrapper holds an evictable cached decoded value: a lazy
    /// wrapper is always flushed and backed by KV, so dropping it loses nothing.
    pub(super) fn is_evictable_cached_value(&self) -> bool {
        matches!(
            &self.data,
            ContainerData::Lazy(lazy) if matches!(lazy.as_ref(), LazyContainerData::ValueDecoded { .. })
        )
    }

    pub(super) fn is_in_value_cache_queue(&self) -> bool {
        matches!(
            &self.data,
            ContainerData::Lazy(lazy) if lazy.cache().is_some_and(|c| c.in_queue)
        )
    }

    pub(super) fn set_in_value_cache_queue(&mut self, value: bool) {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(cache) = lazy.cache_mut() {
                cache.in_queue = value;
            }
        }
    }

    pub(super) fn mark_value_cache_referenced(&mut self) {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(cache) = lazy.cache_mut() {
                cache.referenced = true;
            }
        }
    }

    /// Returns and clears the second-chance bit.
    pub(super) fn take_value_cache_referenced(&mut self) -> bool {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(cache) = lazy.cache_mut() {
                return std::mem::take(&mut cache.referenced);
            }
        }
        false
    }

    pub(super) fn estimated_cached_value_bytes(&self) -> usize {
        match &self.data {
            ContainerData::State { .. } => 0,
            ContainerData::Lazy(lazy) => lazy.value().map_or(0, |v| v.estimated_bytes()),
        }
    }

    pub(super) fn replace_accounted_value_cache_bytes(&mut self, bytes: usize) -> usize {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(cache) = lazy.cache_mut() {
                return std::mem::replace(&mut cache.accounted_bytes, bytes);
            }
        }
        0
    }

    pub(super) fn take_accounted_value_cache_bytes(&mut self) -> usize {
        if let ContainerData::Lazy(lazy) = &mut self.data {
            if let Some(cache) = lazy.cache_mut() {
                return std::mem::take(&mut cache.accounted_bytes);
            }
        }
        0
    }

    pub(super) fn needs_value_cache_tracking(&self) -> bool {
        self.is_evictable_cached_value()
    }

    #[inline]
    pub(super) fn try_mark_value_cache_hit(&mut self) -> bool {
        let ContainerData::Lazy(lazy) = &mut self.data else {
            return false;
        };
        let LazyContainerData::ValueDecoded { value, cache, .. } = lazy.as_mut() else {
            return false;
        };
        if cache.in_queue && value.estimated_bytes() == cache.accounted_bytes {
            cache.referenced = true;
            true
        } else {
            false
        }
    }

    pub(super) fn is_materialized_state(&self) -> bool {
        matches!(self.data, ContainerData::State { .. })
    }

    pub(super) fn is_fully_materialized_state(&self) -> bool {
        match &self.data {
            ContainerData::State {
                state: State::RichtextState(s),
                ..
            } => s.is_loaded(),
            ContainerData::State { .. } => true,
            ContainerData::Lazy(_) => false,
        }
    }

    pub(super) fn take_state_referenced(&mut self) -> bool {
        match &mut self.data {
            ContainerData::State { referenced, .. } => std::mem::take(referenced),
            ContainerData::Lazy(_) => false,
        }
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
            ContainerData::State { state, .. } => {
                std::mem::size_of::<Self>().saturating_add(state.estimated_heap_bytes())
            }
            ContainerData::Lazy(_) => {
                std::mem::size_of::<Self>().saturating_add(std::mem::size_of::<LazyContainerData>())
            }
        }
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        if let ContainerData::State { state, .. } = &mut self.data {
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
            lazy.value().map(|v| &v.kind),
            Some(LazyDecodedValueKind::Map { value, .. }) if value.get().is_some()
        )
    }

    fn decode_value_from_bytes(
        &self,
        bytes: &Bytes,
        value_offset: usize,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<(LazyDecodedValue, usize, Option<State>)> {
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

    /// Materialize a `Lazy` wrapper into `ContainerData::State`, returning any
    /// `accounted_value_cache_bytes` that belonged to the replaced lazy value so
    /// [`InnerStore`] can subtract them from `value_cache_bytes` immediately.
    pub(super) fn decode_state(
        &mut self,
        idx: ContainerIdx,
        ctx: ContainerCreationContext,
    ) -> LoroResult<usize> {
        if matches!(self.data, ContainerData::State { .. }) {
            return Ok(0);
        }

        if matches!(
            &self.data,
            ContainerData::Lazy(lazy) if matches!(lazy.as_ref(), LazyContainerData::Encoded { .. })
        ) {
            self.decode_value(idx, ctx)?;
        }

        if matches!(self.data, ContainerData::State { .. }) {
            return Ok(0);
        }

        let ContainerData::Lazy(lazy) = &self.data else {
            unreachable!();
        };
        let LazyContainerData::ValueDecoded {
            bytes,
            value,
            state_offset,
            cache,
        } = lazy.as_ref()
        else {
            unreachable!();
        };
        let dropped_cache_bytes = cache.accounted_bytes;
        let b = &bytes[*state_offset..];
        let v = value.to_loro_value();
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
        self.data = ContainerData::State {
            state,
            sync_state: SyncState::Flushed,
            referenced: true,
        };
        Ok(dropped_cache_bytes)
    }

    pub(crate) fn is_state_empty(&self) -> bool {
        match &self.data {
            ContainerData::State { state, .. } => state.is_state_empty(),
            ContainerData::Lazy(_) => false,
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
            ContainerData::State { state, .. } => {
                is_cleared(self.kind, &state.get_value())
                    && state
                        .as_richtext_state()
                        .is_none_or(|text| text.len_entity() == 0)
            }
            // A lazy text's value does not show its anchors; keep it.
            ContainerData::Lazy(_) if self.kind == ContainerType::Text => false,
            ContainerData::Lazy(lazy) => lazy
                .value()
                .is_some_and(|value| is_cleared(self.kind, &value.to_loro_value())),
        }
    }

    pub(crate) fn is_flushed(&self) -> bool {
        match &self.data {
            ContainerData::Lazy(_) => true,
            ContainerData::State { sync_state, .. } => matches!(sync_state, SyncState::Flushed),
        }
    }

    pub(super) fn mark_flushed(&mut self) {
        if let ContainerData::State { sync_state, .. } = &mut self.data {
            *sync_state = SyncState::Flushed;
        }
    }

    /// Return the read stamp for a dirty wrapper (assigning `current` on first
    /// observation), or `None` if the wrapper is already flushed.
    pub(super) fn dirty_read_stamp(
        &mut self,
        current: Option<&std::sync::Arc<()>>,
    ) -> Option<Option<std::sync::Arc<()>>> {
        let ContainerData::State { sync_state, .. } = &mut self.data else {
            return None;
        };
        match sync_state {
            SyncState::Flushed => None,
            SyncState::DirtyStamped(stamp) => Some(current.map(|_| stamp.clone())),
            SyncState::Dirty => {
                let assigned = current.cloned();
                if let Some(s) = &assigned {
                    *sync_state = SyncState::DirtyStamped(s.clone());
                }
                Some(assigned)
            }
        }
    }

    pub(crate) fn parent(&self) -> Option<&ContainerID> {
        self.parent.as_ref()
    }
}
