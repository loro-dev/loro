use std::borrow::Cow;

use js_sys::{Array, Object, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{ContainerID, ContainerType, InternalString, LoroError, LoroValue},
    ColdMapEntryOffsets, ColdPostcard, ContainerShallowValue, DocState, FxHashMap,
    LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use super::{
    map_entry_child_cid,
    walker::{walk_js_plain, walk_snapshot_container, walk_snapshot_doc_roots, ContainerData},
    ScalarRef,
};
use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;
const MAX_CACHED_KEY_LEN: usize = 128;
const MAX_CACHED_KEY_BYTES: usize = 64 * 1024;

// =============================================================================
// Phase 1: Pure Rust snapshot collection (holds `DocState` lock, zero JS calls)
// =============================================================================

pub(super) enum SnapshotContainer {
    Shallow(ContainerShallowValue),
    ReorderedColdMap {
        cold: ColdPostcard,
        entries: Vec<ColdMapEntryOffsets>,
    },
}

type Pending = Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>;

/// Captured under the state lock. A standalone container needs deep-value
/// key order throughout its subtree, even for cached child links.
pub(super) enum SnapshotRoots<'a> {
    Document(Vec<(InternalString, ContainerID)>),
    Container(&'a ContainerID),
}

impl<'a> SnapshotRoots<'a> {
    // Keep errors as LoroError until the guard is gone. Converting errors
    // into JsValue under the lock could itself reenter the document.
    pub(super) fn capture(
        doc: &InnerLoroDoc,
        container: Option<&'a ContainerID>,
        mode: loro_internal::SnapshotRead<'_>,
    ) -> Result<Option<(loro_internal::SnapshotReader, Self)>, LoroError> {
        let mut state = doc.app_state().lock();
        let Some(reader) = state.snapshot_reader(mode)? else {
            return Ok(None);
        };
        Ok(Some((reader, Self::collect(&mut state, container, None)?)))
    }

    fn collect(
        state: &mut DocState,
        container: Option<&'a ContainerID>,
        mut pending: Option<&mut Pending>,
    ) -> Result<Self, LoroError> {
        if let Some(id) = container {
            if let Some(queue) = pending {
                queue.push((state.register_container_id(id), id.clone(), None));
            }
            return Ok(Self::Container(id));
        }
        let roots = super::sorted_visible_roots(state)?;
        if let Some(queue) = &mut pending {
            queue.reserve(roots.len());
        }
        Ok(Self::Document(
            roots
                .into_iter()
                .map(|(name, idx, id, shallow)| {
                    if let Some(queue) = &mut pending {
                        queue.push((idx, id.clone(), shallow));
                    }
                    (name, id)
                })
                .collect(),
        ))
    }

    pub(super) fn deep(&self) -> bool {
        matches!(self, Self::Container(_))
    }

    pub(super) fn walk<'s>(
        self,
        source: &mut SnapshotSource<'s>,
        sink: &mut JsValueSink,
    ) -> JsResult<()>
    where
        'a: 's,
    {
        match self {
            Self::Document(roots) => walk_snapshot_doc_roots(source, sink, roots),
            Self::Container(id) => walk_snapshot_container(source, sink, Cow::Borrowed(id)),
        }
    }
}

struct CaptureBudget {
    remaining_containers: usize,
    remaining_bytes: usize,
}

impl CaptureBudget {
    fn new(limits: super::SmallReadLimits, initial_pending: usize) -> Option<Self> {
        Some(Self {
            remaining_containers: limits.max_containers.checked_sub(initial_pending)?,
            remaining_bytes: limits.max_bytes,
        })
    }

    #[inline]
    fn try_reserve_child(&mut self) -> bool {
        let Some(next) = self.remaining_containers.checked_sub(1) else {
            return false;
        };
        self.remaining_containers = next;
        true
    }

    #[inline]
    fn refund_duplicate(&mut self) {
        self.remaining_containers += 1;
    }

    #[inline]
    fn consume_bytes(&mut self, shallow: &ContainerShallowValue) -> bool {
        let used = shallow.estimated_bytes_capped(self.remaining_bytes.saturating_add(1));
        let Some(next) = self.remaining_bytes.checked_sub(used) else {
            return false;
        };
        self.remaining_bytes = next;
        true
    }
}

#[inline]
fn push_pending_if_unseen(
    child_cid: ContainerID,
    state: &DocState,
    containers: &FxHashMap<ContainerID, SnapshotContainer>,
    pending: &mut Pending,
    budget: &mut Option<CaptureBudget>,
) -> bool {
    if !containers.contains_key(&child_cid) {
        if budget.as_mut().is_some_and(|b| !b.try_reserve_child()) {
            return false;
        }
        let child_idx = state.register_container_id(&child_cid);
        pending.push((child_idx, child_cid, None));
    }
    true
}

fn collect_map_children<'a, K: AsRef<str> + 'a>(
    parent_id: &ContainerID,
    entries: impl Iterator<Item = (&'a K, &'a LoroValue)>,
    state: &DocState,
    containers: &FxHashMap<ContainerID, SnapshotContainer>,
    pending: &mut Pending,
    budget: &mut Option<CaptureBudget>,
) -> Option<bool> {
    let mut has_child = false;
    for (k, v) in entries {
        if let Some(child_cid) = map_entry_child_cid(parent_id, k.as_ref(), v) {
            has_child = true;
            if !push_pending_if_unseen(child_cid, state, containers, pending, budget) {
                return None;
            }
        }
    }
    Some(has_child)
}

fn collect_containers_into(
    state: &mut DocState,
    mut pending: Pending,
    containers: &mut FxHashMap<ContainerID, SnapshotContainer>,
    deep_value_key_order: bool,
    limits: Option<super::SmallReadLimits>,
) -> Result<bool, LoroError> {
    let mut budget = match limits {
        Some(limits) => {
            let Some(b) = CaptureBudget::new(limits, pending.len()) else {
                return Ok(false);
            };
            Some(b)
        }
        None => None,
    };
    let mut tree_scan_stack: Vec<LoroValue> = Vec::new();
    while let Some((idx, id, shallow_preloaded)) = pending.pop() {
        if containers.contains_key(&id) {
            if let Some(b) = &mut budget {
                b.refund_duplicate();
            }
            continue;
        }
        let kind = id.container_type();
        let shallow = match shallow_preloaded {
            Some(v) => v,
            None => match &budget {
                Some(b) => {
                    let Some(v) = state.try_get_container_shallow_value_bounded(
                        idx,
                        b.remaining_containers,
                        b.remaining_bytes,
                    )?
                    else {
                        return Ok(false);
                    };
                    v
                }
                None => state.try_get_container_shallow_value_shared_ephemeral(idx)?,
            },
        };
        if budget.as_mut().is_some_and(|b| !b.consume_bytes(&shallow)) {
            return Ok(false);
        }
        let entry = match (shallow, kind) {
            (
                ContainerShallowValue::ColdPostcard(cold),
                ContainerType::Map | ContainerType::List | ContainerType::MovableList,
            ) => {
                let mut exceeded = false;
                let rehashed = cold.scan_container(&id, deep_value_key_order, |child_cid| {
                    if exceeded {
                        return;
                    }
                    if !push_pending_if_unseen(
                        child_cid,
                        state,
                        containers,
                        &mut pending,
                        &mut budget,
                    ) {
                        exceeded = true;
                    }
                })?;
                if exceeded {
                    return Ok(false);
                }
                match rehashed {
                    Some(entries) => SnapshotContainer::ReorderedColdMap { cold, entries },
                    None => SnapshotContainer::Shallow(ContainerShallowValue::ColdPostcard(cold)),
                }
            }
            (ContainerShallowValue::SharedMap(mut map), ContainerType::Map) => {
                let Some(has_child) = collect_map_children(
                    &id,
                    map.iter(),
                    state,
                    containers,
                    &mut pending,
                    &mut budget,
                ) else {
                    return Ok(false);
                };
                if super::map_needs_deep_rehash(
                    deep_value_key_order,
                    has_child,
                    map.len(),
                    map.capacity(),
                ) {
                    map.reserve(1);
                }
                SnapshotContainer::Shallow(ContainerShallowValue::SharedMap(map))
            }
            (ContainerShallowValue::Value(LoroValue::Map(mut map)), ContainerType::Map) => {
                let Some(has_child) = collect_map_children(
                    &id,
                    map.iter(),
                    state,
                    containers,
                    &mut pending,
                    &mut budget,
                ) else {
                    return Ok(false);
                };
                if super::map_needs_deep_rehash(
                    deep_value_key_order,
                    has_child,
                    map.len(),
                    map.capacity(),
                ) {
                    map.make_mut().reserve(1);
                }
                SnapshotContainer::Shallow(ContainerShallowValue::Value(LoroValue::Map(map)))
            }
            (
                ContainerShallowValue::Value(LoroValue::List(list)),
                ContainerType::List | ContainerType::MovableList,
            ) => {
                for v in list.iter() {
                    if let LoroValue::Container(child_cid) = v {
                        if !push_pending_if_unseen(
                            child_cid.clone(),
                            state,
                            containers,
                            &mut pending,
                            &mut budget,
                        ) {
                            return Ok(false);
                        }
                    }
                }
                SnapshotContainer::Shallow(ContainerShallowValue::Value(LoroValue::List(list)))
            }
            (ContainerShallowValue::Value(LoroValue::List(list)), ContainerType::Tree) => {
                tree_scan_stack.push(LoroValue::List(list.clone()));
                while let Some(LoroValue::List(list)) = tree_scan_stack.pop() {
                    for node in list.iter() {
                        let LoroValue::Map(map) = node else { continue };
                        if let Some(LoroValue::Container(meta_cid)) = map.get("meta") {
                            if !push_pending_if_unseen(
                                meta_cid.clone(),
                                state,
                                containers,
                                &mut pending,
                                &mut budget,
                            ) {
                                return Ok(false);
                            }
                        }
                        if let Some(children @ LoroValue::List(c)) = map.get("children") {
                            if !c.is_empty() {
                                tree_scan_stack.push(children.clone());
                            }
                        }
                    }
                }
                SnapshotContainer::Shallow(ContainerShallowValue::Value(LoroValue::List(list)))
            }
            (other, _) => SnapshotContainer::Shallow(other),
        };
        containers.insert(id, entry);
    }
    Ok(true)
}

type CapturedSnapshot<'a> = (SnapshotRoots<'a>, FxHashMap<ContainerID, SnapshotContainer>);

pub(super) fn capture_eager<'a>(
    doc: &InnerLoroDoc,
    container: Option<&'a ContainerID>,
    small_limits: Option<super::SmallReadLimits>,
) -> Result<Option<CapturedSnapshot<'a>>, LoroError> {
    let mut state = doc.app_state().lock();
    let active_limits =
        match small_limits.map(|l| l.resolve(&state, super::budget::fast_path_byte_cap())) {
            None | Some(super::ResolvedSmallLimits::NotLargeStore) => None,
            Some(super::ResolvedSmallLimits::Bounded(bounded)) => Some(bounded),
            Some(super::ResolvedSmallLimits::BudgetExhausted) => return Ok(None),
        };
    let mut pending = Vec::new();
    let roots = SnapshotRoots::collect(&mut state, container, Some(&mut pending))?;
    let mut containers = FxHashMap::with_capacity_and_hasher(pending.len(), Default::default());
    if !collect_containers_into(
        &mut state,
        pending,
        &mut containers,
        roots.deep(),
        active_limits,
    )? {
        return Ok(None);
    }
    Ok(Some((roots, containers)))
}

// =============================================================================
// Phase 2: Pure JS materialization (never touches `InnerLoroDoc` or `DocState`)
// =============================================================================

#[derive(Default)]
pub(crate) struct KeyCache {
    map: FxHashMap<String, JsValue>,
    cached_bytes: usize,
}

impl KeyCache {
    pub(crate) fn get_or_insert(&mut self, key: &str) -> JsValue {
        if key.len() <= MAX_CACHED_KEY_LEN {
            if let Some(js) = self.map.get(key) {
                return js.clone();
            }
        }
        let js = JsValue::from_str(key);
        if key.len() <= MAX_CACHED_KEY_LEN
            && self.map.len() < MAX_CACHED_KEYS
            && self.cached_bytes.saturating_add(key.len()) <= MAX_CACHED_KEY_BYTES
        {
            self.cached_bytes += key.len();
            self.map.insert(key.to_owned(), js.clone());
        }
        js
    }
}

#[inline]
pub(super) fn scalar_ref_to_js(value: ScalarRef<'_>) -> JsValue {
    match value {
        ScalarRef::Null => JsValue::NULL,
        ScalarRef::Bool(b) => JsValue::from_bool(b),
        ScalarRef::F64(f) => JsValue::from_f64(f),
        ScalarRef::I64(i) => JsValue::from_f64(i as f64),
        ScalarRef::Str(s) => JsValue::from_str(s),
        ScalarRef::Binary(binary) => Uint8Array::from(binary).into(),
        ScalarRef::Container(id) => JsValue::from_str(&id.to_string()),
    }
}

enum JsFrame {
    Object {
        obj: JsValue,
        pending_key: Option<JsValue>,
    },
    Array {
        arr: JsValue,
        index: u32,
    },
}

pub(super) struct JsValueSink {
    frames: Vec<JsFrame>,
    private: bool,
    root: JsValue,
    keys: KeyCache,
}

impl JsValueSink {
    fn new() -> Self {
        Self {
            frames: Vec::with_capacity(16),
            private: false,
            root: JsValue::NULL,
            keys: KeyCache::default(),
        }
    }

    #[inline]
    pub(super) fn private() -> Self {
        Self {
            private: true,
            ..Self::new()
        }
    }

    #[inline]
    pub(super) fn take_root(&mut self) -> JsValue {
        debug_assert!(self.frames.is_empty(), "unclosed frames in JsValueSink");
        std::mem::replace(&mut self.root, JsValue::NULL)
    }

    pub(super) fn attach(&mut self, val: JsValue) -> JsResult<()> {
        match self.frames.last_mut() {
            Some(JsFrame::Object { obj, pending_key }) => {
                let key = pending_key
                    .take()
                    .ok_or_else(|| JsValue::from_str("missing object key in toJSON"))?;
                if self.private {
                    super::read_cache::hiddenWrite(obj, &key, &val)?;
                } else {
                    crate::container_tree::stateSet(obj, &key, &val)?;
                }
            }
            Some(JsFrame::Array { arr, index }) => {
                let idx = *index;
                *index += 1;
                if self.private {
                    super::read_cache::hiddenIndex(arr, idx, &val)?;
                } else {
                    crate::container_tree::stateIndex(arr, idx, &val)?;
                }
            }
            None => self.root = val,
        }
        Ok(())
    }

    #[inline]
    pub(super) fn start(&mut self, is_map: bool, len: usize) -> JsResult<()> {
        let target: JsValue = if is_map {
            Object::new().into()
        } else if self.private {
            super::read_cache::privateArray(len as u32)
        } else {
            Array::new_with_length(len as u32).into()
        };
        self.attach(target.clone())?;
        self.frames.push(if is_map {
            JsFrame::Object {
                obj: target,
                pending_key: None,
            }
        } else {
            JsFrame::Array {
                arr: target,
                index: 0,
            }
        });
        Ok(())
    }

    #[inline]
    pub(super) fn end(&mut self, is_map: bool) -> JsResult<()> {
        let popped = self.frames.pop();
        debug_assert!(matches!(
            (is_map, &popped),
            (
                true,
                Some(JsFrame::Object {
                    pending_key: None,
                    ..
                })
            ) | (false, Some(JsFrame::Array { .. }))
        ));
        Ok(())
    }

    #[inline]
    pub(super) fn key(&mut self, key: &str) -> JsResult<()> {
        let key_js = self.keys.get_or_insert(key);
        match self.frames.last_mut() {
            Some(JsFrame::Object { pending_key, .. }) => {
                debug_assert!(pending_key.is_none(), "duplicate key emitted without value");
                *pending_key = Some(key_js);
                Ok(())
            }
            _ => Err(JsValue::from_str("key emitted outside object in toJSON")),
        }
    }

    #[inline]
    pub(super) fn scalar(&mut self, value: ScalarRef<'_>) -> JsResult<()> {
        self.attach(scalar_ref_to_js(value))
    }
}

pub(super) fn read_snapshot<'a>(
    reader: &'a loro_internal::SnapshotReader,
    id: ContainerID,
    deep: bool,
    sink: &mut JsValueSink,
) -> JsResult<ContainerData<'a>> {
    use loro_internal::SnapshotValue;
    reader.with_value(&id, |value| match value {
        SnapshotValue::Text(s) => {
            sink.scalar(ScalarRef::Str(s))?;
            Ok(ContainerData::Emitted)
        }
        SnapshotValue::Overlay(id, shallow) => {
            // Only a full map with children needs an owned table to reproduce
            // the rehash order of a deep read. Borrow all other decoded maps,
            // and rehash once here so the walker does not rescan `map_has_child`.
            if let ContainerShallowValue::SharedMap(map) = shallow {
                if super::map_needs_deep_rehash(
                    deep,
                    super::map_has_child(id, map.iter()),
                    map.len(),
                    map.capacity(),
                ) {
                    let mut owned = map.clone();
                    owned.reserve(1);
                    return Ok(ContainerData::Owned {
                        id: id.clone(),
                        shallow: ContainerShallowValue::SharedMap(owned),
                        deep_value_key_order: false,
                    });
                }
                return Ok(ContainerData::Borrowed { id, shallow });
            }
            Ok(ContainerData::Owned {
                id: id.clone(),
                shallow: shallow.clone(),
                deep_value_key_order: deep,
            })
        }
        SnapshotValue::Container(shallow) => Ok(ContainerData::Owned {
            id: id.clone(),
            shallow,
            deep_value_key_order: deep,
        }),
    })?
}

pub(super) enum SnapshotSource<'a> {
    Eager(&'a FxHashMap<ContainerID, SnapshotContainer>),
    Lazy {
        reader: &'a loro_internal::SnapshotReader,
        deep: bool,
        visited: &'a mut usize,
    },
    Cells(super::read_cache::CellWalk<'a>),
}

impl<'a> SnapshotSource<'a> {
    #[inline]
    pub(super) fn make_child_ref(&self, id: ContainerID) -> Cow<'a, ContainerID> {
        Cow::Owned(id)
    }

    pub(super) fn fetch(
        &mut self,
        cref: Cow<'a, ContainerID>,
        sink: &mut JsValueSink,
    ) -> JsResult<ContainerData<'a>> {
        let containers = match self {
            Self::Eager(containers) => containers,
            Self::Cells(cells) => return cells.visit(cref.into_owned(), sink),
            Self::Lazy {
                reader,
                deep,
                visited,
            } => {
                **visited += 1;
                return read_snapshot(reader, cref.into_owned(), *deep, sink);
            }
        };
        let Some((id, entry)) = containers.get_key_value(cref.as_ref()) else {
            return Ok(ContainerData::Missing);
        };
        Ok(match entry {
            SnapshotContainer::ReorderedColdMap { cold, entries } => ContainerData::ReorderedCold {
                id,
                cold,
                entries: entries.as_slice(),
            },
            SnapshotContainer::Shallow(shallow) => ContainerData::Borrowed { id, shallow },
        })
    }
}

pub(super) fn try_materialize(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    small_limits: Option<super::SmallReadLimits>,
) -> JsResult<Option<(JsValue, usize)>> {
    let Some((roots, containers)) = capture_eager(doc, container, small_limits)? else {
        return Ok(None);
    };
    let visited = containers.len();
    let mut sink = JsValueSink::new();
    roots.walk(&mut SnapshotSource::Eager(&containers), &mut sink)?;
    Ok(Some((sink.take_root(), visited)))
}

pub(super) fn walk_lazy_captured(
    reader: &loro_internal::SnapshotReader,
    roots: SnapshotRoots<'_>,
) -> JsResult<(JsValue, usize)> {
    let mut visited = 0;
    let mut source = SnapshotSource::Lazy {
        reader,
        deep: roots.deep(),
        visited: &mut visited,
    };
    let mut sink = JsValueSink::new();
    roots.walk(&mut source, &mut sink)?;
    Ok((sink.take_root(), visited))
}

pub(super) fn try_lazy(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
) -> JsResult<Option<(JsValue, usize)>> {
    use loro_internal::SnapshotRead;
    let mode = if container.is_some() {
        SnapshotRead::Container
    } else {
        SnapshotRead::Document
    };
    let Some((reader, roots)) = SnapshotRoots::capture(doc, container, mode)? else {
        return Ok(None);
    };
    Ok(Some(walk_lazy_captured(&reader, roots)?))
}

pub(super) fn materialize_plain_value(value: &LoroValue) -> JsResult<JsValue> {
    let mut sink = JsValueSink::new();
    walk_js_plain(value, &mut sink)?;
    Ok(sink.root)
}
