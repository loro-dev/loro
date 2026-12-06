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
    walker::{
        walk_container, walk_doc_roots, walk_plain, ContainerData, ContainerSource, JsonSink,
    },
    ScalarRef,
};
use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;
const MAX_CACHED_KEY_LEN: usize = 128;
const MAX_CACHED_KEY_BYTES: usize = 64 * 1024;

// =============================================================================
// Phase 1: Pure Rust snapshot collection (holds `DocState` lock, zero JS calls)
// =============================================================================

enum SnapshotContainer {
    Shallow(ContainerShallowValue),
    ReorderedColdMap {
        cold: ColdPostcard,
        entries: Vec<ColdMapEntryOffsets>,
    },
}

pub(super) struct DocSnapshot {
    roots: Vec<(InternalString, ContainerID)>,
    containers: FxHashMap<ContainerID, SnapshotContainer>,
}

pub(super) struct ContainerSnapshot {
    root_id: ContainerID,
    containers: FxHashMap<ContainerID, SnapshotContainer>,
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
    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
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

struct JsValueSink {
    frames: Vec<JsFrame>,
    root: JsValue,
    keys: KeyCache,
}

impl JsValueSink {
    fn new() -> Self {
        Self {
            frames: Vec::with_capacity(16),
            root: JsValue::NULL,
            keys: KeyCache::default(),
        }
    }

    #[inline]
    fn attach(&mut self, val: JsValue) -> JsResult<()> {
        match self.frames.last_mut() {
            Some(JsFrame::Object { obj, pending_key }) => {
                let key = pending_key
                    .take()
                    .ok_or_else(|| JsValue::from_str("missing object key in toJSON"))?;
                crate::container_tree::stateSet(obj, &key, &val)?;
            }
            Some(JsFrame::Array { arr, index }) => {
                let idx = *index;
                *index += 1;
                crate::container_tree::stateIndex(arr, idx, &val)?;
            }
            None => self.root = val,
        }
        Ok(())
    }
}

impl JsonSink for JsValueSink {
    type Err = JsValue;

    #[inline]
    fn start(&mut self, is_map: bool, len: usize) -> JsResult<()> {
        let target: JsValue = if is_map {
            Object::new().into()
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
    fn end(&mut self, _is_map: bool) -> JsResult<()> {
        self.frames.pop();
        Ok(())
    }

    #[inline]
    fn key(&mut self, key: &str) -> JsResult<()> {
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
    fn scalar(&mut self, value: ScalarRef<'_>) -> JsResult<()> {
        self.attach(scalar_ref_to_js(value))
    }
}

struct SnapshotSource<'a>(&'a FxHashMap<ContainerID, SnapshotContainer>);

impl<'a> ContainerSource<'a> for SnapshotSource<'a> {
    type ContainerRef = Cow<'a, ContainerID>;

    #[inline]
    fn make_child_ref(&self, id: ContainerID) -> Cow<'a, ContainerID> {
        Cow::Owned(id)
    }

    fn fetch<S: JsonSink>(
        &mut self,
        cref: Cow<'a, ContainerID>,
        _sink: &mut S,
    ) -> Result<ContainerData<'a>, S::Err> {
        let Some((id, entry)) = self.0.get_key_value(cref.as_ref()) else {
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

pub(super) fn materialize_doc_snapshot(snapshot: DocSnapshot) -> JsResult<JsValue> {
    let DocSnapshot { roots, containers } = snapshot;
    if roots.is_empty() {
        return Ok(Object::new().into());
    }
    let mut source = SnapshotSource(&containers);
    let mut sink = JsValueSink::new();
    let root_refs = roots
        .into_iter()
        .map(|(n, cid)| (n, Cow::Owned(cid)))
        .collect();
    walk_doc_roots(&mut source, &mut sink, root_refs)?;
    Ok(sink.root)
}

pub(super) fn materialize_container_snapshot(snapshot: ContainerSnapshot) -> JsResult<JsValue> {
    let ContainerSnapshot {
        root_id,
        containers,
    } = snapshot;
    let mut source = SnapshotSource(&containers);
    let mut sink = JsValueSink::new();
    walk_container(&mut source, &mut sink, Cow::Borrowed(&root_id))?;
    Ok(sink.root)
}

pub(super) fn materialize_plain_value(value: &LoroValue) -> JsResult<JsValue> {
    let mut sink = JsValueSink::new();
    walk_plain(value, &mut sink)?;
    Ok(sink.root)
}
