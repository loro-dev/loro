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

pub(super) struct DocSnapshot {
    roots: Vec<(InternalString, ContainerID)>,
    pub(super) containers: FxHashMap<ContainerID, SnapshotContainer>,
}

pub(super) struct ContainerSnapshot {
    root_id: ContainerID,
    pub(super) containers: FxHashMap<ContainerID, SnapshotContainer>,
}

#[inline]
fn push_pending_if_unseen(
    child_cid: ContainerID,
    state: &DocState,
    containers: &FxHashMap<ContainerID, SnapshotContainer>,
    pending: &mut Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>,
) {
    if !containers.contains_key(&child_cid) {
        let child_idx = state.register_container_id(&child_cid);
        pending.push((child_idx, child_cid, None));
    }
}

fn collect_map_children<'a, K: AsRef<str> + 'a>(
    parent_id: &ContainerID,
    entries: impl Iterator<Item = (&'a K, &'a LoroValue)>,
    state: &DocState,
    containers: &FxHashMap<ContainerID, SnapshotContainer>,
    pending: &mut Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>,
) -> bool {
    let mut has_child = false;
    for (k, v) in entries {
        if let Some(child_cid) = map_entry_child_cid(parent_id, k.as_ref(), v) {
            has_child = true;
            push_pending_if_unseen(child_cid, state, containers, pending);
        }
    }
    has_child
}

fn collect_containers_into(
    state: &mut DocState,
    mut pending: Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>,
    containers: &mut FxHashMap<ContainerID, SnapshotContainer>,
    deep_value_key_order: bool,
) -> Result<(), LoroError> {
    let mut tree_scan_stack: Vec<LoroValue> = Vec::new();
    while let Some((idx, id, shallow_preloaded)) = pending.pop() {
        if containers.contains_key(&id) {
            continue;
        }
        let kind = id.container_type();
        let shallow = match shallow_preloaded {
            Some(v) => v,
            None => state.try_get_container_shallow_value_shared_ephemeral(idx)?,
        };
        let entry = match (shallow, kind) {
            (
                ContainerShallowValue::ColdPostcard(cold),
                ContainerType::Map | ContainerType::List | ContainerType::MovableList,
            ) => {
                let rehashed = cold.scan_container(&id, deep_value_key_order, |child_cid| {
                    push_pending_if_unseen(child_cid, state, containers, &mut pending);
                })?;
                match rehashed {
                    Some(entries) => SnapshotContainer::ReorderedColdMap { cold, entries },
                    None => SnapshotContainer::Shallow(ContainerShallowValue::ColdPostcard(cold)),
                }
            }
            (ContainerShallowValue::SharedMap(mut map), ContainerType::Map) => {
                let has_child =
                    collect_map_children(&id, map.iter(), state, containers, &mut pending);
                if deep_value_key_order && has_child && map.len() == map.capacity() {
                    map.reserve(1);
                }
                SnapshotContainer::Shallow(ContainerShallowValue::SharedMap(map))
            }
            (ContainerShallowValue::Value(LoroValue::Map(mut map)), ContainerType::Map) => {
                let has_child =
                    collect_map_children(&id, map.iter(), state, containers, &mut pending);
                if deep_value_key_order && has_child && map.len() == map.capacity() {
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
                        push_pending_if_unseen(child_cid.clone(), state, containers, &mut pending);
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
                            push_pending_if_unseen(
                                meta_cid.clone(),
                                state,
                                containers,
                                &mut pending,
                            );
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
    Ok(())
}

/// Collect container-level shallow snapshots while holding `DocState`, then
/// release the lock before returning so Phase 2 JS calls can never re-enter
/// a locked `DocState`.
pub(super) fn collect_doc_snapshot(doc: &InnerLoroDoc) -> Result<DocSnapshot, LoroError> {
    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_containers()?;
    if visible_roots.is_empty() {
        return Ok(DocSnapshot {
            roots: Vec::new(),
            containers: FxHashMap::default(),
        });
    }
    loro_internal::loro_common::compact_sort::sort_by(&mut visible_roots, |a, b| {
        a.0.as_str().cmp(b.0.as_str())
    });
    let mut roots = Vec::with_capacity(visible_roots.len());
    let mut containers =
        FxHashMap::with_capacity_and_hasher(visible_roots.len(), Default::default());
    let mut pending = Vec::with_capacity(visible_roots.len());
    for (name, idx, id, shallow) in visible_roots {
        roots.push((name, id.clone()));
        pending.push((idx, id, shallow));
    }
    collect_containers_into(&mut state, pending, &mut containers, false)?;
    Ok(DocSnapshot { roots, containers })
}

pub(super) fn collect_container_snapshot(
    doc: &InnerLoroDoc,
    id: &ContainerID,
) -> Result<ContainerSnapshot, LoroError> {
    let mut state = doc.app_state().lock();
    let idx = state.register_container_id(id);
    let mut containers = FxHashMap::with_capacity_and_hasher(1, Default::default());
    collect_containers_into(
        &mut state,
        vec![(idx, id.clone(), None)],
        &mut containers,
        true,
    )?;
    Ok(ContainerSnapshot {
        root_id: id.clone(),
        containers,
    })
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
    #[cfg(feature = "low-memory")]
    private: bool,
    pub(super) root: JsValue,
    keys: KeyCache,
}

impl JsValueSink {
    fn new() -> Self {
        Self {
            frames: Vec::with_capacity(16),
            #[cfg(feature = "low-memory")]
            private: false,
            root: JsValue::NULL,
            keys: KeyCache::default(),
        }
    }

    #[inline]
    #[cfg(feature = "low-memory")]
    pub(super) fn private() -> Self {
        Self {
            private: true,
            ..Self::new()
        }
    }

    pub(super) fn attach(&mut self, val: JsValue) -> JsResult<()> {
        match self.frames.last_mut() {
            Some(JsFrame::Object { obj, pending_key }) => {
                let key = pending_key
                    .take()
                    .ok_or_else(|| JsValue::from_str("missing object key in toJSON"))?;
                #[cfg(feature = "low-memory")]
                if self.private {
                    return super::read_cache::hiddenWrite(obj, &key, &val);
                }
                crate::container_tree::stateSet(obj, &key, &val)?;
            }
            Some(JsFrame::Array { arr, index }) => {
                let idx = *index;
                *index += 1;
                #[cfg(feature = "low-memory")]
                if self.private {
                    return super::read_cache::hiddenWrite(
                        arr,
                        &JsValue::from_f64(idx as f64),
                        &val,
                    );
                }
                crate::container_tree::stateIndex(arr, idx, &val)?;
            }
            None => self.root = val,
        }
        Ok(())
    }

    #[inline]
    pub(super) fn start(&mut self, is_map: bool, len: usize) -> JsResult<()> {
        let target: JsValue = if is_map {
            Object::new().into()
        } else {
            #[cfg(feature = "low-memory")]
            if self.private {
                super::read_cache::privateArray(len as u32)
            } else {
                Array::new_with_length(len as u32).into()
            }
            #[cfg(not(feature = "low-memory"))]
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
    pub(super) fn end(&mut self, _is_map: bool) -> JsResult<()> {
        self.frames.pop();
        Ok(())
    }

    #[inline]
    pub(super) fn key(&mut self, key: &str) -> JsResult<()> {
        let key_js = self.keys.get_or_insert(key);
        match self.frames.last_mut() {
            Some(JsFrame::Object { pending_key, .. }) => {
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

#[cfg(feature = "low-memory")]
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
            // the rehash order of a deep read. Borrow all other decoded maps.
            if let ContainerShallowValue::SharedMap(map) = shallow {
                if !deep || map.len() != map.capacity() || !super::map_has_child(id, map.iter()) {
                    return Ok(ContainerData::Borrowed { id, shallow });
                }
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
    #[cfg(feature = "low-memory")]
    Lazy(&'a loro_internal::SnapshotReader, bool, usize),
    #[cfg(feature = "low-memory")]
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
        _sink: &mut JsValueSink,
    ) -> JsResult<ContainerData<'a>> {
        let containers = match self {
            Self::Eager(containers) => containers,
            #[cfg(feature = "low-memory")]
            Self::Cells(cells) => return cells.visit(cref.into_owned(), _sink),
            #[cfg(feature = "low-memory")]
            Self::Lazy(reader, deep, visited) => {
                *visited += 1;
                return read_snapshot(reader, cref.into_owned(), *deep, _sink);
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

#[cfg(feature = "low-memory")]
pub(super) fn try_lazy(
    doc: &InnerLoroDoc,
    container: Option<&ContainerID>,
    cache: &super::ReadCache,
) -> JsResult<Option<JsValue>> {
    let (reader, roots) = {
        let mut state = doc.app_state().lock();
        let reader = if container.is_some() {
            state.container_snapshot_reader()?
        } else {
            state.snapshot_reader(false)?
        };
        let Some(reader) = reader else {
            return Ok(None);
        };
        let mut roots = if container.is_some() {
            Vec::new()
        } else {
            state.visible_root_containers()?
        };
        loro_internal::loro_common::compact_sort::sort_by(&mut roots, |a, b| {
            a.0.as_str().cmp(b.0.as_str())
        });
        let roots = roots
            .into_iter()
            .map(|(name, _, id, _)| (name, Cow::Owned(id)))
            .collect();
        (reader, roots)
    };
    let mut source = SnapshotSource::Lazy(&reader, container.is_some(), 0);
    let mut sink = JsValueSink::new();
    if let Some(id) = container {
        walk_snapshot_container(&mut source, &mut sink, Cow::Borrowed(id))?;
    } else {
        walk_snapshot_doc_roots(&mut source, &mut sink, roots)?;
    }
    if let SnapshotSource::Lazy(_, _, visited) = source {
        cache.observe(visited);
    }
    Ok(Some(sink.root))
}

pub(super) fn materialize_doc_snapshot(snapshot: DocSnapshot) -> JsResult<JsValue> {
    let DocSnapshot { roots, containers } = snapshot;
    if roots.is_empty() {
        return Ok(Object::new().into());
    }
    let mut source = SnapshotSource::Eager(&containers);
    let mut sink = JsValueSink::new();
    let root_refs = roots
        .into_iter()
        .map(|(n, cid)| (n, Cow::Owned(cid)))
        .collect();
    walk_snapshot_doc_roots(&mut source, &mut sink, root_refs)?;
    Ok(sink.root)
}

pub(super) fn materialize_container_snapshot(snapshot: ContainerSnapshot) -> JsResult<JsValue> {
    let ContainerSnapshot {
        root_id,
        containers,
    } = snapshot;
    let mut source = SnapshotSource::Eager(&containers);
    let mut sink = JsValueSink::new();
    walk_snapshot_container(&mut source, &mut sink, Cow::Borrowed(&root_id))?;
    Ok(sink.root)
}

pub(super) fn materialize_plain_value(value: &LoroValue) -> JsResult<JsValue> {
    let mut sink = JsValueSink::new();
    walk_js_plain(value, &mut sink)?;
    Ok(sink.root)
}
