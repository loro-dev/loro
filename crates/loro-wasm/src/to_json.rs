use js_sys::{Array, Object, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{self, ContainerID, ContainerType, LoroError, LoroValue},
    DocState, FxHashMap, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;

enum TargetParent {
    Array { arr: JsValue, index: u32 },
    Object { obj: JsValue, key: JsValue },
}

enum FlatNode {
    Scalar(LoroValue),
    Array(Vec<usize>),
    Object(Vec<(String, usize)>),
}

enum CollectItem {
    Container {
        idx: ContainerIdx,
        id: ContainerID,
        shallow_preloaded: Option<LoroValue>,
        slot: usize,
    },
    Plain {
        value: LoroValue,
        slot: usize,
    },
    TreeNodes {
        nodes: LoroValue,
        slot: usize,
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
                            if write_json_scalar(&mut out, v).is_err() {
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
                            stack.push(JsonTask::CloseArr);
                            for (i, child) in list.iter().enumerate().rev() {
                                stack.push(JsonTask::Plain(child.clone()));
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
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
fn assign_to_parent(parent: TargetParent, value: JsValue) -> JsResult<()> {
    match parent {
        TargetParent::Array { arr, index } => {
            crate::container_tree::define_own_index(&arr, index, &value)?;
        }
        TargetParent::Object { obj, key } => {
            crate::container_tree::define_own_prop(&obj, &key, &value)?;
        }
    }
    Ok(())
}

#[inline]
fn alloc_flat_slot(nodes: &mut Vec<FlatNode>) -> usize {
    let slot = nodes.len();
    nodes.push(FlatNode::Scalar(LoroValue::Null));
    slot
}

#[inline]
fn push_plain_or_store(
    value: LoroValue,
    slot: usize,
    nodes: &mut [FlatNode],
    stack: &mut Vec<CollectItem>,
) {
    match value {
        LoroValue::List(_) | LoroValue::Map(_) => stack.push(CollectItem::Plain { value, slot }),
        scalar => nodes[slot] = FlatNode::Scalar(scalar),
    }
}

fn collect_tree_nodes(
    tree_nodes: LoroValue,
    slot: usize,
    state: &DocState,
    nodes: &mut Vec<FlatNode>,
    stack: &mut Vec<CollectItem>,
) {
    let LoroValue::List(list) = tree_nodes else {
        push_plain_or_store(tree_nodes, slot, nodes, stack);
        return;
    };

    let mut child_slots = Vec::with_capacity(list.len());
    for _ in 0..list.len() {
        child_slots.push(alloc_flat_slot(nodes));
    }
    nodes[slot] = FlatNode::Array(child_slots.clone());

    for (idx, node) in list.iter().enumerate().rev() {
        let child_slot = child_slots[idx];
        let LoroValue::Map(map) = node else {
            push_plain_or_store(node.clone(), child_slot, nodes, stack);
            continue;
        };

        let mut entries = Vec::with_capacity(map.len());
        let start = stack.len();
        for (k, child_v) in map.iter() {
            let entry_slot = alloc_flat_slot(nodes);
            entries.push((k.clone(), entry_slot));
            if k == "meta" {
                if let LoroValue::Container(meta_cid) = child_v {
                    let meta_idx = state.register_container_id(meta_cid);
                    stack.push(CollectItem::Container {
                        idx: meta_idx,
                        id: meta_cid.clone(),
                        shallow_preloaded: None,
                        slot: entry_slot,
                    });
                } else {
                    push_plain_or_store(child_v.clone(), entry_slot, nodes, stack);
                }
            } else if k == "children" {
                stack.push(CollectItem::TreeNodes {
                    nodes: child_v.clone(),
                    slot: entry_slot,
                });
            } else {
                push_plain_or_store(child_v.clone(), entry_slot, nodes, stack);
            }
        }
        stack[start..].reverse();
        nodes[child_slot] = FlatNode::Object(entries);
    }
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

    let mut out = Vec::with_capacity(256);
    let mut stack: Vec<JsonTask> = Vec::with_capacity(16);
    stack.push(JsonTask::Plain(value.clone()));
    let ok = (|| -> Result<(), ()> {
        while let Some(task) = stack.pop() {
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
                            stack.push(JsonTask::CloseArr);
                            for (i, child) in list.iter().enumerate().rev() {
                                stack.push(JsonTask::Plain(child.clone()));
                                if i > 0 {
                                    stack.push(JsonTask::Comma);
                                }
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
    loro_value_to_js_fallback(value)
}

fn loro_value_to_js_fallback(value: LoroValue) -> JsResult<JsValue> {
    enum PlainTarget {
        Root,
        Array { arr: JsValue, index: u32 },
        Object { obj: JsValue, key: JsValue },
    }

    let mut keys = KeyCache::new();
    let mut result = JsValue::UNDEFINED;
    let mut stack = vec![(value, PlainTarget::Root)];
    while let Some((val, target)) = stack.pop() {
        let js: JsValue = match val {
            LoroValue::Null => JsValue::NULL,
            LoroValue::Bool(b) => JsValue::from_bool(b),
            LoroValue::Double(f) => JsValue::from_f64(f),
            LoroValue::I64(i) => JsValue::from_f64(i as f64),
            LoroValue::String(s) => JsValue::from_str(&s),
            LoroValue::Binary(binary) => Uint8Array::from(binary.as_slice()).into(),
            LoroValue::Container(id) => JsValue::from_str(&id.to_string()),
            LoroValue::List(list) => {
                let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
                for (i, child) in list.iter().enumerate().rev() {
                    stack.push((
                        child.clone(),
                        PlainTarget::Array {
                            arr: arr_js.clone(),
                            index: i as u32,
                        },
                    ));
                }
                arr_js
            }
            LoroValue::Map(map) => {
                let obj: JsValue = Object::new().into();
                let start = stack.len();
                for (k, child) in map.iter() {
                    let key_js = keys.get_or_insert(k);
                    stack.push((
                        child.clone(),
                        PlainTarget::Object {
                            obj: obj.clone(),
                            key: key_js,
                        },
                    ));
                }
                stack[start..].reverse();
                obj
            }
        };
        match target {
            PlainTarget::Root => result = js,
            PlainTarget::Array { arr, index } => {
                crate::container_tree::define_own_index(&arr, index, &js)?;
            }
            PlainTarget::Object { obj, key } => {
                crate::container_tree::define_own_prop(&obj, &key, &js)?;
            }
        }
    }
    Ok(result)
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

fn collect_doc_fallback_nodes(doc: &InnerLoroDoc) -> Result<Vec<FlatNode>, LoroError> {
    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_shallow_values()?;

    let mut nodes = vec![FlatNode::Object(Vec::new())];
    if visible_roots.is_empty() {
        return Ok(nodes);
    }

    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    let mut root_entries = Vec::with_capacity(visible_roots.len());
    let mut stack = Vec::with_capacity(visible_roots.len());
    for (name, idx, id, shallow) in visible_roots {
        let slot = alloc_flat_slot(&mut nodes);
        root_entries.push((name.to_string(), slot));
        stack.push(CollectItem::Container {
            idx,
            id,
            shallow_preloaded: Some(shallow),
            slot,
        });
    }
    stack.reverse();
    nodes[0] = FlatNode::Object(root_entries);

    while let Some(item) = stack.pop() {
        match item {
            CollectItem::Container {
                idx,
                id,
                shallow_preloaded,
                slot,
            } => {
                let kind = id.container_type();
                let shallow = match shallow_preloaded {
                    Some(v) => v,
                    None => state.try_get_container_shallow_value_ephemeral(idx)?,
                };
                match (shallow, kind) {
                    (LoroValue::Map(map), ContainerType::Map) => {
                        let mut entries = Vec::with_capacity(map.len());
                        let start = stack.len();
                        for (k, v) in map.iter() {
                            let child_slot = alloc_flat_slot(&mut nodes);
                            entries.push((k.clone(), child_slot));
                            if let Some(child_kind) = loro_common::parse_mergeable_marker(&id, k, v)
                            {
                                let child_cid = ContainerID::new_mergeable(&id, k, child_kind);
                                let child_idx = state.register_container_id(&child_cid);
                                stack.push(CollectItem::Container {
                                    idx: child_idx,
                                    id: child_cid,
                                    shallow_preloaded: None,
                                    slot: child_slot,
                                });
                            } else if let LoroValue::Container(child_cid) = v {
                                let child_idx = state.register_container_id(child_cid);
                                stack.push(CollectItem::Container {
                                    idx: child_idx,
                                    id: child_cid.clone(),
                                    shallow_preloaded: None,
                                    slot: child_slot,
                                });
                            } else {
                                push_plain_or_store(v.clone(), child_slot, &mut nodes, &mut stack);
                            }
                        }
                        stack[start..].reverse();
                        nodes[slot] = FlatNode::Object(entries);
                    }
                    (LoroValue::List(list), ContainerType::List | ContainerType::MovableList) => {
                        let mut child_slots = Vec::with_capacity(list.len());
                        for _ in 0..list.len() {
                            child_slots.push(alloc_flat_slot(&mut nodes));
                        }
                        nodes[slot] = FlatNode::Array(child_slots.clone());
                        for (i, v) in list.iter().enumerate().rev() {
                            let child_slot = child_slots[i];
                            if let LoroValue::Container(child_cid) = v {
                                let child_idx = state.register_container_id(child_cid);
                                stack.push(CollectItem::Container {
                                    idx: child_idx,
                                    id: child_cid.clone(),
                                    shallow_preloaded: None,
                                    slot: child_slot,
                                });
                            } else {
                                push_plain_or_store(v.clone(), child_slot, &mut nodes, &mut stack);
                            }
                        }
                    }
                    (tree_nodes, ContainerType::Tree) => {
                        collect_tree_nodes(tree_nodes, slot, &state, &mut nodes, &mut stack);
                    }
                    (value, _) => {
                        push_plain_or_store(value, slot, &mut nodes, &mut stack);
                    }
                }
            }
            CollectItem::Plain { value, slot } => match value {
                LoroValue::List(list) => {
                    let mut child_slots = Vec::with_capacity(list.len());
                    for _ in 0..list.len() {
                        child_slots.push(alloc_flat_slot(&mut nodes));
                    }
                    nodes[slot] = FlatNode::Array(child_slots.clone());
                    for (i, child) in list.iter().enumerate().rev() {
                        push_plain_or_store(child.clone(), child_slots[i], &mut nodes, &mut stack);
                    }
                }
                LoroValue::Map(map) => {
                    let mut entries = Vec::with_capacity(map.len());
                    let start = stack.len();
                    for (k, child) in map.iter() {
                        let child_slot = alloc_flat_slot(&mut nodes);
                        entries.push((k.clone(), child_slot));
                        push_plain_or_store(child.clone(), child_slot, &mut nodes, &mut stack);
                    }
                    stack[start..].reverse();
                    nodes[slot] = FlatNode::Object(entries);
                }
                scalar => nodes[slot] = FlatNode::Scalar(scalar),
            },
            CollectItem::TreeNodes {
                nodes: tree_nodes,
                slot,
            } => {
                collect_tree_nodes(tree_nodes, slot, &state, &mut nodes, &mut stack);
            }
        }
    }

    drop(state);
    Ok(nodes)
}

fn doc_to_json_js_value_fallback(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    // Collect the entire snapshot into a flat pure-Rust arena while holding `DocState`,
    // then release the lock before constructing JS objects or calling `Object.defineProperty`,
    // so re-entrant JS hooks cannot re-lock `DocState` and trap WASM.
    let mut nodes: Vec<Option<FlatNode>> = collect_doc_fallback_nodes(doc)?
        .into_iter()
        .map(Some)
        .collect();

    let mut keys = KeyCache::new();
    let mut result = JsValue::UNDEFINED;
    let mut stack: Vec<(usize, Option<TargetParent>)> = vec![(0, None)];

    while let Some((slot, parent)) = stack.pop() {
        let Some(node) = nodes[slot].take() else {
            continue;
        };
        let js: JsValue = match node {
            FlatNode::Scalar(v) => scalar_to_js_or_none(&v).unwrap_or(JsValue::NULL),
            FlatNode::Array(children) => {
                let arr_js: JsValue = Array::new_with_length(children.len() as u32).into();
                for (i, child_slot) in children.into_iter().enumerate().rev() {
                    stack.push((
                        child_slot,
                        Some(TargetParent::Array {
                            arr: arr_js.clone(),
                            index: i as u32,
                        }),
                    ));
                }
                arr_js
            }
            FlatNode::Object(entries) => {
                let obj_js: JsValue = Object::new().into();
                for (k, child_slot) in entries.into_iter().rev() {
                    let key_js = keys.get_or_insert(&k);
                    stack.push((
                        child_slot,
                        Some(TargetParent::Object {
                            obj: obj_js.clone(),
                            key: key_js,
                        }),
                    ));
                }
                obj_js
            }
        };
        if let Some(parent) = parent {
            assign_to_parent(parent, js)?;
        } else {
            result = js;
        }
    }

    Ok(result)
}
