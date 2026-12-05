use js_sys::{Array, Object, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{self, ContainerID, ContainerType, InternalString, LoroError, LoroValue},
    ColdMapEntryOffsets, ColdPostcard, ContainerShallowValue, DocState, FxHashMap,
    LoroDoc as InnerLoroDoc, PostcardValueHeader,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;
const MAX_CACHED_KEY_LEN: usize = 128;
const MAX_CACHED_KEY_BYTES: usize = 64 * 1024;

// =============================================================================
// Phase 1: Pure Rust snapshot collection (holds `DocState` lock, zero JS calls)
// =============================================================================

enum SnapshotContainer {
    Shallow(ContainerShallowValue),
    /// Cold postcard `Map` whose top-level entry order was rehashed to match
    /// `DocState::deep_value_of`'s `FxHashMap::insert` at exact capacity boundaries
    /// (`len == 3, 7, 14, 28, ...`), storing only `(key_start, key_end, val_offset)`
    /// byte offsets into `cold` with zero key-string copies.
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

fn collect_map_children<'a, K: AsRef<str> + 'a>(
    parent_id: &ContainerID,
    entries: impl Iterator<Item = (&'a K, &'a LoroValue)>,
    state: &DocState,
    containers: &FxHashMap<ContainerID, SnapshotContainer>,
    pending: &mut Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>,
) -> bool {
    let mut has_child = false;
    for (k, v) in entries {
        let key_str = k.as_ref();
        if let Some(child_kind) = loro_common::parse_mergeable_marker(parent_id, key_str, v) {
            has_child = true;
            let child_cid = ContainerID::new_mergeable(parent_id, key_str, child_kind);
            if !containers.contains_key(&child_cid) {
                let child_idx = state.register_container_id(&child_cid);
                pending.push((child_idx, child_cid, None));
            }
        } else if let LoroValue::Container(child_cid) = v {
            has_child = true;
            if !containers.contains_key(child_cid) {
                let child_idx = state.register_container_id(child_cid);
                pending.push((child_idx, child_cid.clone(), None));
            }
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
                // Single pass validates the postcard bytes, discovers child containers,
                // and computes rehashed entry offsets when needed.
                let rehashed = cold.scan_container(&id, deep_value_key_order, |child_cid| {
                    if !containers.contains_key(&child_cid) {
                        let child_idx = state.register_container_id(&child_cid);
                        pending.push((child_idx, child_cid, None));
                    }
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
                        if !containers.contains_key(child_cid) {
                            let child_idx = state.register_container_id(child_cid);
                            pending.push((child_idx, child_cid.clone(), None));
                        }
                    }
                }
                SnapshotContainer::Shallow(ContainerShallowValue::Value(LoroValue::List(list)))
            }
            (ContainerShallowValue::Value(LoroValue::List(list)), ContainerType::Tree) => {
                tree_scan_stack.push(LoroValue::List(list.clone()));
                while let Some(tree_val) = tree_scan_stack.pop() {
                    let LoroValue::List(list) = tree_val else {
                        continue;
                    };
                    for node in list.iter() {
                        let LoroValue::Map(map) = node else {
                            continue;
                        };
                        if let Some(LoroValue::Container(meta_cid)) = map.get("meta") {
                            if !containers.contains_key(meta_cid) {
                                let meta_idx = state.register_container_id(meta_cid);
                                pending.push((meta_idx, meta_cid.clone(), None));
                            }
                        }
                        if let Some(children) = map.get("children") {
                            if matches!(children, LoroValue::List(c) if !c.is_empty()) {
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
    let mut containers: FxHashMap<ContainerID, SnapshotContainer> =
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
    let mut containers: FxHashMap<ContainerID, SnapshotContainer> =
        FxHashMap::with_capacity_and_hasher(1, Default::default());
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

struct ColdJsFrame {
    target: JsValue,
    left: usize,
    index: u32,
    is_map: bool,
}

enum ColdJsRoot<'a> {
    Sequential {
        offset: usize,
        target: JsValue,
        left: usize,
        index: u32,
        is_map: bool,
    },
    Reordered {
        entries: &'a [ColdMapEntryOffsets],
        index: usize,
        target: JsValue,
    },
}

impl ColdJsRoot<'_> {
    #[inline]
    fn has_remaining(&self) -> bool {
        match self {
            ColdJsRoot::Sequential { left, .. } => *left > 0,
            ColdJsRoot::Reordered { entries, index, .. } => *index < entries.len(),
        }
    }
}

enum MapIter<'a> {
    Owned(std::collections::hash_map::Iter<'a, String, LoroValue>),
    Shared(std::collections::hash_map::Iter<'a, InternalString, LoroValue>),
}

impl<'a> MapIter<'a> {
    #[inline]
    fn next_entry(&mut self) -> Option<(&'a str, &'a LoroValue)> {
        match self {
            MapIter::Owned(it) => it.next().map(|(k, v)| (k.as_str(), v)),
            MapIter::Shared(it) => it.next().map(|(k, v)| (k.as_str(), v)),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            MapIter::Owned(it) => it.len(),
            MapIter::Shared(it) => it.len(),
        }
    }
}

enum PopulateTask<'a> {
    ColdPostcard {
        id: &'a ContainerID,
        cold: &'a ColdPostcard,
        root: ColdJsRoot<'a>,
        nested_offset: usize,
        nested_frames: Vec<ColdJsFrame>,
    },
    Map {
        /// `Some(id)` for container maps (resolve child containers & mergeable markers);
        /// `None` for plain `LoroValue::Map` values.
        container_id: Option<&'a ContainerID>,
        iter: MapIter<'a>,
        obj: JsValue,
    },
    List {
        slice: &'a [LoroValue],
        arr: JsValue,
        index: usize,
        resolve_containers: bool,
    },
    TreeNodes {
        slice: &'a [LoroValue],
        arr: JsValue,
        index: usize,
    },
}

struct KeyCache {
    map: FxHashMap<String, JsValue>,
    cached_bytes: usize,
}

impl KeyCache {
    fn new() -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(64, Default::default()),
            cached_bytes: 0,
        }
    }

    fn get_or_insert(&mut self, key: &str) -> JsValue {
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
pub(super) fn scalar_to_js_or_none(value: &LoroValue) -> Option<JsValue> {
    Some(match value {
        LoroValue::Null => JsValue::NULL,
        LoroValue::Bool(b) => JsValue::from_bool(*b),
        LoroValue::Double(f) => JsValue::from_f64(*f),
        LoroValue::I64(i) => JsValue::from_f64(*i as f64),
        LoroValue::String(s) => JsValue::from_str(s),
        LoroValue::Binary(binary) => Uint8Array::from(binary.as_slice()).into(),
        LoroValue::Container(id) => JsValue::from_str(&id.to_string()),
        LoroValue::List(_) | LoroValue::Map(_) => return None,
    })
}

#[inline]
fn materialize_plain<'a>(value: &'a LoroValue, stack: &mut Vec<PopulateTask<'a>>) -> JsValue {
    if let Some(scalar) = scalar_to_js_or_none(value) {
        return scalar;
    }
    match value {
        LoroValue::List(list) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::List {
                    slice: list.as_slice(),
                    arr: arr_js.clone(),
                    index: 0,
                    resolve_containers: false,
                });
            }
            arr_js
        }
        LoroValue::Map(map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::Map {
                    container_id: None,
                    iter: MapIter::Owned(map.iter()),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        _ => unreachable!("scalars already handled above"),
    }
}

#[inline]
fn materialize_cold_plain_header(
    header: PostcardValueHeader<'_>,
    nested_frames: &mut Vec<ColdJsFrame>,
) -> (JsValue, bool) {
    match header {
        PostcardValueHeader::Null => (JsValue::NULL, false),
        PostcardValueHeader::Bool(b) => (JsValue::from_bool(b), false),
        PostcardValueHeader::Double(f) => (JsValue::from_f64(f), false),
        PostcardValueHeader::I64(i) => (JsValue::from_f64(i as f64), false),
        PostcardValueHeader::String(s) => (JsValue::from_str(s), false),
        PostcardValueHeader::Binary(bin) => (Uint8Array::from(bin).into(), false),
        PostcardValueHeader::Container(child_cid) => {
            (JsValue::from_str(&child_cid.to_string()), false)
        }
        PostcardValueHeader::List(n) => {
            let arr_js: JsValue = Array::new_with_length(n as u32).into();
            let opened = n > 0;
            if opened {
                nested_frames.push(ColdJsFrame {
                    target: arr_js.clone(),
                    left: n,
                    index: 0,
                    is_map: false,
                });
            }
            (arr_js, opened)
        }
        PostcardValueHeader::Map(n) => {
            let obj_js: JsValue = Object::new().into();
            let opened = n > 0;
            if opened {
                nested_frames.push(ColdJsFrame {
                    target: obj_js.clone(),
                    left: n,
                    index: 0,
                    is_map: true,
                });
            }
            (obj_js, opened)
        }
    }
}

#[inline]
fn materialize_container<'a>(
    id: &ContainerID,
    containers: &'a FxHashMap<ContainerID, SnapshotContainer>,
    stack: &mut Vec<PopulateTask<'a>>,
) -> JsValue {
    let Some((stored_id, entry)) = containers.get_key_value(id) else {
        return JsValue::NULL;
    };
    let shallow = match entry {
        SnapshotContainer::ReorderedColdMap { cold, entries } => {
            let obj_js: JsValue = Object::new().into();
            if !entries.is_empty() {
                stack.push(PopulateTask::ColdPostcard {
                    id: stored_id,
                    cold,
                    root: ColdJsRoot::Reordered {
                        entries: entries.as_slice(),
                        index: 0,
                        target: obj_js.clone(),
                    },
                    nested_offset: 0,
                    nested_frames: Vec::new(),
                });
            }
            return obj_js;
        }
        SnapshotContainer::Shallow(s) => s,
    };
    match (shallow, stored_id.container_type()) {
        (
            ContainerShallowValue::ColdPostcard(cold),
            ContainerType::Map | ContainerType::List | ContainerType::MovableList,
        ) => {
            let is_map = cold.is_map();
            let root_js: JsValue = if is_map {
                Object::new().into()
            } else {
                Array::new_with_length(cold.len() as u32).into()
            };
            if !cold.is_empty() {
                stack.push(PopulateTask::ColdPostcard {
                    id: stored_id,
                    cold,
                    root: ColdJsRoot::Sequential {
                        offset: cold.entries_offset(),
                        target: root_js.clone(),
                        left: cold.len(),
                        index: 0,
                        is_map,
                    },
                    nested_offset: 0,
                    nested_frames: Vec::new(),
                });
            }
            root_js
        }
        (ContainerShallowValue::SharedMap(map), ContainerType::Map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::Map {
                    container_id: Some(stored_id),
                    iter: MapIter::Shared(map.iter()),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::Map {
                    container_id: Some(stored_id),
                    iter: MapIter::Owned(map.iter()),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        (
            ContainerShallowValue::Value(LoroValue::List(list)),
            ContainerType::List | ContainerType::MovableList,
        ) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::List {
                    slice: list.as_slice(),
                    arr: arr_js.clone(),
                    index: 0,
                    resolve_containers: true,
                });
            }
            arr_js
        }
        (ContainerShallowValue::Value(LoroValue::List(list)), ContainerType::Tree) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::TreeNodes {
                    slice: list.as_slice(),
                    arr: arr_js.clone(),
                    index: 0,
                });
            }
            arr_js
        }
        (ContainerShallowValue::Value(other), _) => materialize_plain(other, stack),
        (ContainerShallowValue::SharedMap(_), _) | (ContainerShallowValue::ColdPostcard(_), _) => {
            unreachable!("SharedMap/ColdPostcard only produced for matching container types")
        }
    }
}

fn drain_populate_tasks<'a>(
    stack: &mut Vec<PopulateTask<'a>>,
    containers: &'a FxHashMap<ContainerID, SnapshotContainer>,
    keys: &mut KeyCache,
) -> JsResult<()> {
    while let Some(task) = stack.pop() {
        match task {
            PopulateTask::ColdPostcard {
                id,
                cold,
                mut root,
                mut nested_offset,
                mut nested_frames,
            } => loop {
                if !nested_frames.is_empty() {
                    let mut cursor = cold.cursor_at(nested_offset);
                    while let Some(top) = nested_frames.last_mut() {
                        if top.left == 0 {
                            nested_frames.pop();
                            continue;
                        }
                        top.left -= 1;
                        let is_map = top.is_map;
                        let target = top.target.clone();
                        let list_index = if is_map {
                            0
                        } else {
                            let idx = top.index;
                            top.index += 1;
                            idx
                        };
                        let map_key = if is_map {
                            Some(cursor.read_str()?)
                        } else {
                            None
                        };
                        let header = cursor.read_value_header()?;
                        let (val_js, _) = materialize_cold_plain_header(header, &mut nested_frames);
                        if let Some(k) = map_key {
                            let key_js = keys.get_or_insert(k);
                            crate::container_tree::stateSet(&target, &key_js, &val_js)?;
                        } else {
                            crate::container_tree::stateIndex(&target, list_index, &val_js)?;
                        }
                    }
                    nested_offset = cold.offset_of(&cursor);
                    if let ColdJsRoot::Sequential { offset, .. } = &mut root {
                        *offset = nested_offset;
                    }
                }

                let (is_map, target, list_index, map_key, mut cursor) = match &mut root {
                    ColdJsRoot::Sequential {
                        offset,
                        target,
                        left,
                        index,
                        is_map,
                    } => {
                        if *left == 0 {
                            break;
                        }
                        *left -= 1;
                        let list_idx = if *is_map {
                            0
                        } else {
                            let cur = *index;
                            *index += 1;
                            cur
                        };
                        let mut cursor = cold.cursor_at(*offset);
                        let key = if *is_map {
                            Some(cursor.read_str()?)
                        } else {
                            None
                        };
                        (*is_map, target.clone(), list_idx, key, cursor)
                    }
                    ColdJsRoot::Reordered {
                        entries,
                        index,
                        target,
                    } => {
                        if *index >= entries.len() {
                            break;
                        }
                        let (ks, ke, vo) = entries[*index];
                        *index += 1;
                        let key = cold.str_at(ks, ke)?;
                        (true, target.clone(), 0, Some(key), cold.cursor_at(vo))
                    }
                };

                let before = stack.len();
                let header = cursor.read_value_header()?;
                let after_header_offset = cold.offset_of(&cursor);
                if let ColdJsRoot::Sequential { offset, .. } = &mut root {
                    *offset = after_header_offset;
                }
                let (val_js, opened_nested) = match header {
                    PostcardValueHeader::Binary(bin) => {
                        if is_map {
                            if let Some(k) = map_key {
                                if let Some(child_kind) =
                                    loro_common::parse_mergeable_marker_bytes(id, k, bin)
                                {
                                    let child_cid = ContainerID::new_mergeable(id, k, child_kind);
                                    (materialize_container(&child_cid, containers, stack), false)
                                } else {
                                    (Uint8Array::from(bin).into(), false)
                                }
                            } else {
                                (Uint8Array::from(bin).into(), false)
                            }
                        } else {
                            (Uint8Array::from(bin).into(), false)
                        }
                    }
                    PostcardValueHeader::Container(child_cid) => {
                        (materialize_container(&child_cid, containers, stack), false)
                    }
                    other => materialize_cold_plain_header(other, &mut nested_frames),
                };

                if let Some(k) = map_key {
                    let key_js = keys.get_or_insert(k);
                    crate::container_tree::stateSet(&target, &key_js, &val_js)?;
                } else {
                    crate::container_tree::stateIndex(&target, list_index, &val_js)?;
                }

                if opened_nested {
                    nested_offset = after_header_offset;
                    continue;
                }
                if stack.len() > before {
                    let child_task = stack.pop().unwrap();
                    if root.has_remaining() {
                        stack.push(PopulateTask::ColdPostcard {
                            id,
                            cold,
                            root,
                            nested_offset,
                            nested_frames,
                        });
                    }
                    stack.push(child_task);
                    break;
                }
            },
            PopulateTask::Map {
                container_id,
                mut iter,
                obj,
            } => {
                while let Some((k, v)) = iter.next_entry() {
                    let key_js = keys.get_or_insert(k);
                    let before = stack.len();
                    let child_js = if let Some(id) = container_id {
                        if let Some(child_kind) = loro_common::parse_mergeable_marker(id, k, v) {
                            let child_cid = ContainerID::new_mergeable(id, k, child_kind);
                            materialize_container(&child_cid, containers, stack)
                        } else if let LoroValue::Container(child_cid) = v {
                            materialize_container(child_cid, containers, stack)
                        } else {
                            materialize_plain(v, stack)
                        }
                    } else {
                        materialize_plain(v, stack)
                    };
                    crate::container_tree::stateSet(&obj, &key_js, &child_js)?;
                    if stack.len() > before {
                        let child_task = stack.pop().unwrap();
                        if iter.len() > 0 {
                            stack.push(PopulateTask::Map {
                                container_id,
                                iter,
                                obj,
                            });
                        }
                        stack.push(child_task);
                        break;
                    }
                }
            }
            PopulateTask::List {
                slice,
                arr,
                mut index,
                resolve_containers,
            } => {
                while index < slice.len() {
                    let before = stack.len();
                    let v = &slice[index];
                    let child_js = if resolve_containers {
                        if let LoroValue::Container(child_cid) = v {
                            materialize_container(child_cid, containers, stack)
                        } else {
                            materialize_plain(v, stack)
                        }
                    } else {
                        materialize_plain(v, stack)
                    };
                    crate::container_tree::stateIndex(&arr, index as u32, &child_js)?;
                    if stack.len() > before {
                        if index + 1 < slice.len() {
                            let child_task = stack.pop().unwrap();
                            stack.push(PopulateTask::List {
                                slice,
                                arr,
                                index: index + 1,
                                resolve_containers,
                            });
                            stack.push(child_task);
                        }
                        break;
                    }
                    index += 1;
                }
            }
            PopulateTask::TreeNodes {
                slice,
                arr,
                mut index,
            } => {
                while index < slice.len() {
                    let before = stack.len();
                    let node = &slice[index];
                    let LoroValue::Map(map) = node else {
                        let child_js = materialize_plain(node, stack);
                        crate::container_tree::stateIndex(&arr, index as u32, &child_js)?;
                        if stack.len() > before {
                            if index + 1 < slice.len() {
                                let child_task = stack.pop().unwrap();
                                stack.push(PopulateTask::TreeNodes {
                                    slice,
                                    arr,
                                    index: index + 1,
                                });
                                stack.push(child_task);
                            }
                            break;
                        }
                        index += 1;
                        continue;
                    };

                    let obj_js: JsValue = Object::new().into();
                    crate::container_tree::stateIndex(&arr, index as u32, &obj_js)?;
                    for (k, child_v) in map.iter() {
                        let key_js = keys.get_or_insert(k);
                        let child_js = if k == "meta" {
                            if let LoroValue::Container(meta_cid) = child_v {
                                materialize_container(meta_cid, containers, stack)
                            } else {
                                materialize_plain(child_v, stack)
                            }
                        } else if k == "children" {
                            if let LoroValue::List(children) = child_v {
                                let child_arr: JsValue =
                                    Array::new_with_length(children.len() as u32).into();
                                if !children.is_empty() {
                                    stack.push(PopulateTask::TreeNodes {
                                        slice: children.as_slice(),
                                        arr: child_arr.clone(),
                                        index: 0,
                                    });
                                }
                                child_arr
                            } else {
                                materialize_plain(child_v, stack)
                            }
                        } else {
                            materialize_plain(child_v, stack)
                        };
                        crate::container_tree::stateSet(&obj_js, &key_js, &child_js)?;
                    }
                    if stack.len() > before {
                        stack[before..].reverse();
                        if index + 1 < slice.len() {
                            stack.insert(
                                before,
                                PopulateTask::TreeNodes {
                                    slice,
                                    arr,
                                    index: index + 1,
                                },
                            );
                        }
                        break;
                    }
                    index += 1;
                }
            }
        }
    }
    Ok(())
}

pub(super) fn materialize_doc_snapshot(snapshot: DocSnapshot) -> JsResult<JsValue> {
    let DocSnapshot { roots, containers } = snapshot;
    let root_js: JsValue = Object::new().into();
    if roots.is_empty() {
        return Ok(root_js);
    }

    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    for (name, cid) in &roots {
        let key_js = keys.get_or_insert(name.as_str());
        let child_js = materialize_container(cid, &containers, &mut stack);
        crate::container_tree::stateSet(&root_js, &key_js, &child_js)?;
        drain_populate_tasks(&mut stack, &containers, &mut keys)?;
    }
    Ok(root_js)
}

pub(super) fn materialize_container_snapshot(snapshot: ContainerSnapshot) -> JsResult<JsValue> {
    let ContainerSnapshot {
        root_id,
        containers,
    } = snapshot;
    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    let root = materialize_container(&root_id, &containers, &mut stack);
    drain_populate_tasks(&mut stack, &containers, &mut keys)?;
    Ok(root)
}

pub(super) fn materialize_plain_value(value: &LoroValue) -> JsResult<JsValue> {
    let empty_containers = FxHashMap::default();
    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    let root = materialize_plain(value, &mut stack);
    drain_populate_tasks(&mut stack, &empty_containers, &mut keys)?;
    Ok(root)
}
