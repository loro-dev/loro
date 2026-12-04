use js_sys::{Array, Object, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{
        self, ContainerID, ContainerType, LoroError, LoroListValue, LoroMapValue, LoroValue,
    },
    DocState, FxHashMap, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;

/// Cap the transient UTF-8 JSON staging buffer when a global memory budget is active
/// so a read-only `toJSON()` cannot grow WASM linear memory past the configured limit
/// before falling back to the streaming object builder.
#[inline]
fn json_fast_path_byte_cap() -> usize {
    let budget = loro_internal::global_memory_budget();
    if budget.max_wasm_linear_bytes.is_none() && budget.max_heap_bytes.is_none() {
        return usize::MAX;
    }
    let stats = loro_internal::global_memory_stats();
    let mut cap = usize::MAX;
    if let Some(max_lin) = budget.max_wasm_linear_bytes {
        // Divide by 8 so Vec doubling (old + 2x new) and allocator page rounding
        // never push WASM linear memory past `max_wasm_linear_bytes`.
        let headroom = max_lin.saturating_sub(stats.wasm_linear_memory_bytes) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    if let Some(max_heap) = budget.max_heap_bytes {
        let headroom = max_heap.saturating_sub(stats.allocated_heap_bytes) / 8;
        cap = cap.min(usize::try_from(headroom).unwrap_or(usize::MAX));
    }
    cap
}

enum PopulateTask {
    ContainerMap {
        id: ContainerID,
        map: LoroMapValue,
        obj: JsValue,
    },
    PlainMap {
        map: LoroMapValue,
        obj: JsValue,
    },
    ContainerList {
        list: LoroListValue,
        arr: JsValue,
    },
    PlainList {
        list: LoroListValue,
        arr: JsValue,
    },
    TreeNodes {
        list: LoroListValue,
        arr: JsValue,
    },
}

struct KeyCache {
    map: FxHashMap<String, JsValue>,
}

impl KeyCache {
    fn new() -> Self {
        Self {
            map: FxHashMap::with_capacity_and_hasher(64, Default::default()),
        }
    }

    fn get_or_insert(&mut self, key: &str) -> JsValue {
        if let Some(js) = self.map.get(key) {
            return js.clone();
        }
        let js = JsValue::from_str(key);
        if self.map.len() < MAX_CACHED_KEYS {
            self.map.insert(key.to_owned(), js.clone());
        }
        js
    }
}

#[inline]
fn write_json_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        out.reserve(bytes.len() + 2);
        out.push(b'"');
        out.extend_from_slice(bytes);
        out.push(b'"');
    } else {
        serde_json::to_writer(out, s).expect("writing JSON string to Vec<u8> cannot fail");
    }
}

#[inline]
fn write_json_i64(out: &mut Vec<u8>, v: i64) {
    // Fast base-10 formatting into stack buffer without serde_json overhead.
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let neg = v < 0;
    let mut n = v.unsigned_abs();
    if n == 0 {
        out.push(b'0');
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
fn write_json_scalar(out: &mut Vec<u8>, value: &LoroValue) -> Result<bool, ()> {
    match value {
        LoroValue::Null => out.extend_from_slice(b"null"),
        LoroValue::Bool(true) => out.extend_from_slice(b"true"),
        LoroValue::Bool(false) => out.extend_from_slice(b"false"),
        LoroValue::I64(i) => write_json_i64(out, *i),
        LoroValue::Double(f) => {
            if !f.is_finite() {
                return Err(());
            }
            serde_json::to_writer(out, f).map_err(|_| ())?;
        }
        LoroValue::String(s) => write_json_str(out, s),
        LoroValue::Container(id) => write_json_str(out, &id.to_string()),
        LoroValue::Binary(_) => return Err(()),
        LoroValue::List(_) | LoroValue::Map(_) => return Ok(false),
    }
    Ok(true)
}

enum JsonStreamErr {
    Fallback,
    Loro(LoroError),
}

impl From<LoroError> for JsonStreamErr {
    fn from(e: LoroError) -> Self {
        JsonStreamErr::Loro(e)
    }
}

enum JsonTask {
    OpenObj,
    CloseObj,
    CloseArr,
    Comma,
    Key(String),
    Container {
        idx: ContainerIdx,
        id: ContainerID,
        shallow_preloaded: Option<LoroValue>,
    },
    Plain(LoroValue),
    TreeNodes(LoroValue),
}

fn stream_tree_nodes(
    nodes: LoroValue,
    state: &DocState,
    stack: &mut Vec<JsonTask>,
    out: &mut Vec<u8>,
) -> Result<(), JsonStreamErr> {
    let LoroValue::List(list) = nodes else {
        match write_json_scalar(out, &nodes) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                stack.push(JsonTask::Plain(nodes));
                return Ok(());
            }
            Err(()) => return Err(JsonStreamErr::Fallback),
        }
    };

    out.push(b'[');
    if list.is_empty() {
        out.push(b']');
        return Ok(());
    }
    stack.push(JsonTask::CloseArr);
    for (idx, node) in list.iter().enumerate().rev() {
        if let LoroValue::Map(map) = node {
            stack.push(JsonTask::CloseObj);
            let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
            for (i, (k, child_v)) in entries.into_iter().enumerate().rev() {
                if k == "meta" {
                    if let LoroValue::Container(meta_cid) = child_v {
                        let meta_idx = state.register_container_id(meta_cid);
                        stack.push(JsonTask::Container {
                            idx: meta_idx,
                            id: meta_cid.clone(),
                            shallow_preloaded: None,
                        });
                    } else {
                        stack.push(JsonTask::Plain(child_v.clone()));
                    }
                } else if k == "children" {
                    stack.push(JsonTask::TreeNodes(child_v.clone()));
                } else {
                    stack.push(JsonTask::Plain(child_v.clone()));
                }
                stack.push(JsonTask::Key(k.clone()));
                if i > 0 {
                    stack.push(JsonTask::Comma);
                }
            }
            stack.push(JsonTask::OpenObj);
        } else {
            stack.push(JsonTask::Plain(node.clone()));
        }
        if idx > 0 {
            stack.push(JsonTask::Comma);
        }
    }
    Ok(())
}

fn try_doc_to_json_string(doc: &InnerLoroDoc) -> Result<Option<String>, LoroError> {
    let max_out_bytes = json_fast_path_byte_cap();
    if max_out_bytes < 256 {
        return Ok(None);
    }

    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_shallow_values()?;
    if visible_roots.is_empty() {
        return Ok(Some("{}".to_string()));
    }
    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    let mut out = Vec::with_capacity(256);
    out.push(b'{');
    let mut stack = Vec::with_capacity(visible_roots.len() * 3 + 4);
    stack.push(JsonTask::CloseObj);

    for (i, (name, idx, id, shallow)) in visible_roots.into_iter().enumerate().rev() {
        stack.push(JsonTask::Container {
            idx,
            id,
            shallow_preloaded: Some(shallow),
        });
        stack.push(JsonTask::Key(name.to_string()));
        if i > 0 {
            stack.push(JsonTask::Comma);
        }
    }

    let res: Result<(), JsonStreamErr> = (|| {
        while let Some(task) = stack.pop() {
            if out.len() > max_out_bytes {
                return Err(JsonStreamErr::Fallback);
            }
            match task {
                JsonTask::OpenObj => out.push(b'{'),
                JsonTask::CloseObj => out.push(b'}'),
                JsonTask::CloseArr => out.push(b']'),
                JsonTask::Comma => out.push(b','),
                JsonTask::Key(k) => {
                    write_json_str(&mut out, &k);
                    out.push(b':');
                }
                JsonTask::Container {
                    idx,
                    id,
                    shallow_preloaded,
                } => {
                    let kind = id.container_type();
                    // Fast zero-clone streaming path for decoded List/MovableList containers
                    // (skips allocating temporary Vec<LoroValue>; Map containers always use
                    // `try_get_container_shallow_value_ephemeral` so hot, cold, fast, and
                    // fallback paths share identical key enumeration order).
                    if shallow_preloaded.is_none()
                        && matches!(kind, ContainerType::List | ContainerType::MovableList)
                        && state.has_decoded_container_state(idx)
                    {
                        let mark = out.len();
                        out.push(b'[');
                        let mut first = true;
                        let mut need_worklist = false;
                        let mut fallback = false;
                        state.for_each_list_value(idx, |v| {
                            if need_worklist || fallback {
                                return;
                            }
                            match v {
                                LoroValue::Container(_)
                                | LoroValue::List(_)
                                | LoroValue::Map(_) => {
                                    need_worklist = true;
                                    return;
                                }
                                LoroValue::Binary(_) => {
                                    fallback = true;
                                    return;
                                }
                                LoroValue::Double(f) if !f.is_finite() => {
                                    fallback = true;
                                    return;
                                }
                                _ => {}
                            }
                            if !first {
                                out.push(b',');
                            }
                            first = false;
                            if write_json_scalar(&mut out, v).is_err() || out.len() > max_out_bytes
                            {
                                fallback = true;
                            }
                        });
                        if fallback {
                            return Err(JsonStreamErr::Fallback);
                        }
                        if !need_worklist {
                            out.push(b']');
                            continue;
                        }
                        out.truncate(mark);
                        out.push(b'[');
                        stack.push(JsonTask::CloseArr);
                        let mut items: Vec<LoroValue> = Vec::new();
                        state.for_each_list_value(idx, |v| {
                            items.push(v.clone());
                        });
                        for (i, v) in items.into_iter().enumerate().rev() {
                            if let LoroValue::Container(child_cid) = v {
                                let child_idx = state.register_container_id(&child_cid);
                                stack.push(JsonTask::Container {
                                    idx: child_idx,
                                    id: child_cid,
                                    shallow_preloaded: None,
                                });
                            } else {
                                if matches!(v, LoroValue::Binary(_)) {
                                    return Err(JsonStreamErr::Fallback);
                                }
                                stack.push(JsonTask::Plain(v));
                            }
                            if i > 0 {
                                stack.push(JsonTask::Comma);
                            }
                        }
                        continue;
                    }

                    let shallow = match shallow_preloaded {
                        Some(v) => v,
                        None => state.try_get_container_shallow_value_ephemeral(idx)?,
                    };
                    match (shallow, kind) {
                        (LoroValue::Map(map), ContainerType::Map) => {
                            out.push(b'{');
                            if map.is_empty() {
                                out.push(b'}');
                                continue;
                            }
                            stack.push(JsonTask::CloseObj);
                            let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                            for (i, (k, v)) in entries.into_iter().enumerate().rev() {
                                if let Some(child_kind) =
                                    loro_common::parse_mergeable_marker(&id, k, v)
                                {
                                    let child_cid = ContainerID::new_mergeable(&id, k, child_kind);
                                    let child_idx = state.register_container_id(&child_cid);
                                    stack.push(JsonTask::Container {
                                        idx: child_idx,
                                        id: child_cid,
                                        shallow_preloaded: None,
                                    });
                                } else if let LoroValue::Container(child_cid) = v {
                                    let child_idx = state.register_container_id(child_cid);
                                    stack.push(JsonTask::Container {
                                        idx: child_idx,
                                        id: child_cid.clone(),
                                        shallow_preloaded: None,
                                    });
                                } else {
                                    if matches!(v, LoroValue::Binary(_)) {
                                        return Err(JsonStreamErr::Fallback);
                                    }
                                    stack.push(JsonTask::Plain(v.clone()));
                                }
                                stack.push(JsonTask::Key(k.clone()));
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
                            }
                        }
                        (
                            LoroValue::List(list),
                            ContainerType::List | ContainerType::MovableList,
                        ) => {
                            out.push(b'[');
                            if list.is_empty() {
                                out.push(b']');
                                continue;
                            }
                            stack.push(JsonTask::CloseArr);
                            for (i, v) in list.iter().enumerate().rev() {
                                if let LoroValue::Container(child_cid) = v {
                                    let child_idx = state.register_container_id(child_cid);
                                    stack.push(JsonTask::Container {
                                        idx: child_idx,
                                        id: child_cid.clone(),
                                        shallow_preloaded: None,
                                    });
                                } else {
                                    if matches!(v, LoroValue::Binary(_)) {
                                        return Err(JsonStreamErr::Fallback);
                                    }
                                    stack.push(JsonTask::Plain(v.clone()));
                                }
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
                            }
                        }
                        (nodes, ContainerType::Tree) => {
                            stream_tree_nodes(nodes, &state, &mut stack, &mut out)?;
                        }
                        (value, _) => match write_json_scalar(&mut out, &value) {
                            Ok(true) => {}
                            Ok(false) => stack.push(JsonTask::Plain(value)),
                            Err(()) => return Err(JsonStreamErr::Fallback),
                        },
                    }
                }
                JsonTask::Plain(value) => match write_json_scalar(&mut out, &value) {
                    Ok(true) => {}
                    Ok(false) => match value {
                        LoroValue::List(list) => {
                            out.push(b'[');
                            if list.is_empty() {
                                out.push(b']');
                                continue;
                            }
                            // Stream consecutive scalar elements directly to avoid O(N)
                            // worklist stack growth on large plain numeric/string arrays.
                            let mut split_at = None;
                            for (i, child) in list.iter().enumerate() {
                                if i > 0 {
                                    out.push(b',');
                                }
                                match write_json_scalar(&mut out, child) {
                                    Ok(true) => {
                                        if out.len() > max_out_bytes {
                                            return Err(JsonStreamErr::Fallback);
                                        }
                                    }
                                    Ok(false) => {
                                        split_at = Some(i);
                                        break;
                                    }
                                    Err(()) => return Err(JsonStreamErr::Fallback),
                                }
                            }
                            if let Some(start) = split_at {
                                stack.push(JsonTask::CloseArr);
                                for (offset, child) in list[start..].iter().enumerate().rev() {
                                    stack.push(JsonTask::Plain(child.clone()));
                                    if offset > 0 {
                                        stack.push(JsonTask::Comma);
                                    }
                                }
                            } else {
                                out.push(b']');
                            }
                        }
                        LoroValue::Map(map) => {
                            out.push(b'{');
                            if map.is_empty() {
                                out.push(b'}');
                                continue;
                            }
                            stack.push(JsonTask::CloseObj);
                            let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                            for (i, (k, child)) in entries.into_iter().enumerate().rev() {
                                if matches!(child, LoroValue::Binary(_))
                                    || matches!(child, LoroValue::Double(f) if !f.is_finite())
                                {
                                    return Err(JsonStreamErr::Fallback);
                                }
                                stack.push(JsonTask::Plain(child.clone()));
                                stack.push(JsonTask::Key(k.clone()));
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
                            }
                        }
                        _ => unreachable!("scalars already handled above"),
                    },
                    Err(()) => return Err(JsonStreamErr::Fallback),
                },
                JsonTask::TreeNodes(nodes) => {
                    stream_tree_nodes(nodes, &state, &mut stack, &mut out)?;
                }
            }
        }
        Ok(())
    })();

    drop(state);
    match res {
        Ok(()) => {
            let s = String::from_utf8(out)
                .map_err(|_| LoroError::DecodeError("invalid UTF-8 in toJSON".into()))?;
            Ok(Some(s))
        }
        Err(JsonStreamErr::Fallback) => Ok(None),
        Err(JsonStreamErr::Loro(e)) => Err(e),
    }
}

#[inline]
fn scalar_to_js_or_none(value: &LoroValue) -> Option<JsValue> {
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
fn materialize_plain(value: &LoroValue, stack: &mut Vec<PopulateTask>) -> JsValue {
    if let Some(scalar) = scalar_to_js_or_none(value) {
        return scalar;
    }
    match value {
        LoroValue::List(list) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::PlainList {
                    list: list.clone(),
                    arr: arr_js.clone(),
                });
            }
            arr_js
        }
        LoroValue::Map(map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::PlainMap {
                    map: map.clone(),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        _ => unreachable!("scalars already handled above"),
    }
}

#[inline]
fn materialize_container(
    id: &ContainerID,
    containers: &FxHashMap<ContainerID, LoroValue>,
    stack: &mut Vec<PopulateTask>,
) -> JsValue {
    let Some(shallow) = containers.get(id) else {
        return JsValue::NULL;
    };
    match (shallow, id.container_type()) {
        (LoroValue::Map(map), ContainerType::Map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::ContainerMap {
                    id: id.clone(),
                    map: map.clone(),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        (LoroValue::List(list), ContainerType::List | ContainerType::MovableList) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::ContainerList {
                    list: list.clone(),
                    arr: arr_js.clone(),
                });
            }
            arr_js
        }
        (LoroValue::List(list), ContainerType::Tree) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::TreeNodes {
                    list: list.clone(),
                    arr: arr_js.clone(),
                });
            }
            arr_js
        }
        (other, _) => materialize_plain(other, stack),
    }
}

fn drain_populate_tasks(
    mut stack: Vec<PopulateTask>,
    containers: &FxHashMap<ContainerID, LoroValue>,
) -> JsResult<()> {
    let mut keys = KeyCache::new();
    while let Some(task) = stack.pop() {
        match task {
            PopulateTask::ContainerMap { id, map, obj } => {
                let start = stack.len();
                for (k, v) in map.iter() {
                    let key_js = keys.get_or_insert(k);
                    let child_js =
                        if let Some(child_kind) = loro_common::parse_mergeable_marker(&id, k, v) {
                            let child_cid = ContainerID::new_mergeable(&id, k, child_kind);
                            materialize_container(&child_cid, containers, &mut stack)
                        } else if let LoroValue::Container(child_cid) = v {
                            materialize_container(child_cid, containers, &mut stack)
                        } else {
                            materialize_plain(v, &mut stack)
                        };
                    crate::container_tree::define_own_prop(&obj, &key_js, &child_js)?;
                }
                stack[start..].reverse();
            }
            PopulateTask::PlainMap { map, obj } => {
                let start = stack.len();
                for (k, child) in map.iter() {
                    let key_js = keys.get_or_insert(k);
                    let child_js = materialize_plain(child, &mut stack);
                    crate::container_tree::define_own_prop(&obj, &key_js, &child_js)?;
                }
                stack[start..].reverse();
            }
            PopulateTask::ContainerList { list, arr } => {
                let start = stack.len();
                for (i, v) in list.iter().enumerate() {
                    let child_js = if let LoroValue::Container(child_cid) = v {
                        materialize_container(child_cid, containers, &mut stack)
                    } else {
                        materialize_plain(v, &mut stack)
                    };
                    crate::container_tree::define_own_index(&arr, i as u32, &child_js)?;
                }
                stack[start..].reverse();
            }
            PopulateTask::PlainList { list, arr } => {
                let start = stack.len();
                for (i, child) in list.iter().enumerate() {
                    let child_js = materialize_plain(child, &mut stack);
                    crate::container_tree::define_own_index(&arr, i as u32, &child_js)?;
                }
                stack[start..].reverse();
            }
            PopulateTask::TreeNodes { list, arr } => {
                let start = stack.len();
                for (idx, node) in list.iter().enumerate() {
                    let LoroValue::Map(map) = node else {
                        let child_js = materialize_plain(node, &mut stack);
                        crate::container_tree::define_own_index(&arr, idx as u32, &child_js)?;
                        continue;
                    };

                    let obj_js: JsValue = Object::new().into();
                    crate::container_tree::define_own_index(&arr, idx as u32, &obj_js)?;
                    for (k, child_v) in map.iter() {
                        let key_js = keys.get_or_insert(k);
                        let child_js = if k == "meta" {
                            if let LoroValue::Container(meta_cid) = child_v {
                                materialize_container(meta_cid, containers, &mut stack)
                            } else {
                                materialize_plain(child_v, &mut stack)
                            }
                        } else if k == "children" {
                            if let LoroValue::List(children) = child_v {
                                let child_arr: JsValue =
                                    Array::new_with_length(children.len() as u32).into();
                                if !children.is_empty() {
                                    stack.push(PopulateTask::TreeNodes {
                                        list: children.clone(),
                                        arr: child_arr.clone(),
                                    });
                                }
                                child_arr
                            } else {
                                materialize_plain(child_v, &mut stack)
                            }
                        } else {
                            materialize_plain(child_v, &mut stack)
                        };
                        crate::container_tree::define_own_prop(&obj_js, &key_js, &child_js)?;
                    }
                }
                stack[start..].reverse();
            }
        }
    }
    Ok(())
}

/// Convert a `LoroValue` into a JS value, streaming nested `Map`/`List` values into a
/// single UTF-8 JSON buffer parsed once via `JSON.parse` when no `Binary` or non-finite
/// floating-point numbers are present. Falls back to an iterative own-property builder
/// otherwise, propagating any JS exception as `Err(JsValue)` rather than trapping.
pub(crate) fn loro_value_to_js_fast(value: LoroValue) -> JsResult<JsValue> {
    match &value {
        LoroValue::Map(m) if !m.is_empty() => {}
        LoroValue::List(l) if !l.is_empty() => {}
        LoroValue::Map(_) => return Ok(Object::new().into()),
        LoroValue::List(_) => return Ok(Array::new().into()),
        other => return Ok(scalar_to_js_or_none(other).unwrap_or(JsValue::NULL)),
    }

    let max_out_bytes = json_fast_path_byte_cap();
    if max_out_bytes < 256 {
        return loro_value_to_js_fallback(&value);
    }

    let mut out = Vec::with_capacity(256);
    let mut stack: Vec<JsonTask> = Vec::with_capacity(16);
    stack.push(JsonTask::Plain(value.clone()));
    let ok = (|| -> Result<(), ()> {
        while let Some(task) = stack.pop() {
            if out.len() > max_out_bytes {
                return Err(());
            }
            match task {
                JsonTask::OpenObj => out.push(b'{'),
                JsonTask::CloseObj => out.push(b'}'),
                JsonTask::CloseArr => out.push(b']'),
                JsonTask::Comma => out.push(b','),
                JsonTask::Key(k) => {
                    write_json_str(&mut out, &k);
                    out.push(b':');
                }
                JsonTask::Plain(v) => match write_json_scalar(&mut out, &v) {
                    Ok(true) => {}
                    Ok(false) => match v {
                        LoroValue::List(list) => {
                            out.push(b'[');
                            if list.is_empty() {
                                out.push(b']');
                                continue;
                            }
                            let mut split_at = None;
                            for (i, child) in list.iter().enumerate() {
                                if i > 0 {
                                    out.push(b',');
                                }
                                match write_json_scalar(&mut out, child) {
                                    Ok(true) => {
                                        if out.len() > max_out_bytes {
                                            return Err(());
                                        }
                                    }
                                    Ok(false) => {
                                        split_at = Some(i);
                                        break;
                                    }
                                    Err(()) => return Err(()),
                                }
                            }
                            if let Some(start) = split_at {
                                stack.push(JsonTask::CloseArr);
                                for (offset, child) in list[start..].iter().enumerate().rev() {
                                    stack.push(JsonTask::Plain(child.clone()));
                                    if offset > 0 {
                                        stack.push(JsonTask::Comma);
                                    }
                                }
                            } else {
                                out.push(b']');
                            }
                        }
                        LoroValue::Map(map) => {
                            out.push(b'{');
                            if map.is_empty() {
                                out.push(b'}');
                                continue;
                            }
                            stack.push(JsonTask::CloseObj);
                            let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                            for (i, (k, child)) in entries.into_iter().enumerate().rev() {
                                if matches!(child, LoroValue::Binary(_))
                                    || matches!(child, LoroValue::Double(f) if !f.is_finite())
                                {
                                    return Err(());
                                }
                                stack.push(JsonTask::Plain(child.clone()));
                                stack.push(JsonTask::Key(k.clone()));
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
                            }
                        }
                        _ => unreachable!(),
                    },
                    Err(()) => return Err(()),
                },
                JsonTask::Container { .. } | JsonTask::TreeNodes(_) => unreachable!(),
            }
        }
        Ok(())
    })();

    if ok.is_ok() {
        if let Ok(json) = String::from_utf8(out) {
            return js_sys::JSON::parse(&json);
        }
    }
    loro_value_to_js_fallback(&value)
}

fn loro_value_to_js_fallback(value: &LoroValue) -> JsResult<JsValue> {
    let empty_containers = FxHashMap::default();
    let mut stack = Vec::new();
    let root = materialize_plain(value, &mut stack);
    drain_populate_tasks(stack, &empty_containers)?;
    Ok(root)
}

/// Convert the document state directly into a JS JSON value without allocating an
/// intermediate whole-document deep `LoroValue` tree. Runs strictly iteratively
/// using a heap worklist so arbitrarily nested documents cannot overflow the stack.
///
/// Fast path: streams UTF-8 JSON into a single buffer and parses it in one
/// `JSON.parse` boundary crossing. Falls back to the JS-object builder whenever
/// a `Binary` value or non-finite floating-point number is encountered.
pub(crate) fn doc_to_json_js_value(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    if let Some(json) = try_doc_to_json_string(doc)? {
        return js_sys::JSON::parse(&json);
    }

    doc_to_json_js_value_fallback(doc)
}

struct FallbackSnapshot {
    roots: Vec<(String, ContainerID)>,
    containers: FxHashMap<ContainerID, LoroValue>,
}

fn collect_doc_fallback_snapshot(doc: &InnerLoroDoc) -> Result<FallbackSnapshot, LoroError> {
    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_shallow_values()?;
    if visible_roots.is_empty() {
        return Ok(FallbackSnapshot {
            roots: Vec::new(),
            containers: FxHashMap::default(),
        });
    }

    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    let mut roots = Vec::with_capacity(visible_roots.len());
    let mut containers: FxHashMap<ContainerID, LoroValue> =
        FxHashMap::with_capacity_and_hasher(visible_roots.len(), Default::default());
    let mut pending: Vec<(ContainerIdx, ContainerID, Option<LoroValue>)> =
        Vec::with_capacity(visible_roots.len());
    let mut tree_scan_stack: Vec<LoroValue> = Vec::new();

    for (name, idx, id, shallow) in visible_roots {
        roots.push((name.to_string(), id.clone()));
        pending.push((idx, id, Some(shallow)));
    }

    while let Some((idx, id, shallow_preloaded)) = pending.pop() {
        if containers.contains_key(&id) {
            continue;
        }
        let kind = id.container_type();
        let shallow = match shallow_preloaded {
            Some(v) => v,
            None => state.try_get_container_shallow_value_ephemeral(idx)?,
        };
        match (&shallow, kind) {
            (LoroValue::Map(map), ContainerType::Map) => {
                for (k, v) in map.iter() {
                    if let Some(child_kind) = loro_common::parse_mergeable_marker(&id, k, v) {
                        let child_cid = ContainerID::new_mergeable(&id, k, child_kind);
                        if !containers.contains_key(&child_cid) {
                            let child_idx = state.register_container_id(&child_cid);
                            pending.push((child_idx, child_cid, None));
                        }
                    } else if let LoroValue::Container(child_cid) = v {
                        if !containers.contains_key(child_cid) {
                            let child_idx = state.register_container_id(child_cid);
                            pending.push((child_idx, child_cid.clone(), None));
                        }
                    }
                }
            }
            (LoroValue::List(list), ContainerType::List | ContainerType::MovableList) => {
                for v in list.iter() {
                    if let LoroValue::Container(child_cid) = v {
                        if !containers.contains_key(child_cid) {
                            let child_idx = state.register_container_id(child_cid);
                            pending.push((child_idx, child_cid.clone(), None));
                        }
                    }
                }
            }
            (LoroValue::List(_), ContainerType::Tree) => {
                tree_scan_stack.push(shallow.clone());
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
            }
            _ => {}
        }
        containers.insert(id, shallow);
    }

    drop(state);
    Ok(FallbackSnapshot { roots, containers })
}

fn doc_to_json_js_value_fallback(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    // Collect only container-level shallow snapshots while holding `DocState` —
    // plain `LoroValue::List`/`Map` values stay shared by `Arc` with zero per-scalar
    // duplication — then drop the lock before calling JS `Object.defineProperty` so
    // re-entrant hooks cannot re-lock `DocState` and trap WASM.
    let FallbackSnapshot { roots, containers } = collect_doc_fallback_snapshot(doc)?;

    let root_js: JsValue = Object::new().into();
    if roots.is_empty() {
        return Ok(root_js);
    }

    let mut stack = Vec::with_capacity(roots.len());
    let mut keys = KeyCache::new();
    for (name, cid) in roots {
        let key_js = keys.get_or_insert(&name);
        let child_js = materialize_container(&cid, &containers, &mut stack);
        crate::container_tree::define_own_prop(&root_js, &key_js, &child_js)?;
    }
    stack.reverse();

    drain_populate_tasks(stack, &containers)?;
    Ok(root_js)
}
