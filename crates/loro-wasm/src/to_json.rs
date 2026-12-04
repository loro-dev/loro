use js_sys::{Array, Object, Reflect, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{self, ContainerID, ContainerType, LoroError, LoroValue},
    DocState, FxHashMap, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;

enum TargetParent {
    Array {
        arr: Array,
        index: u32,
    },
    Object {
        obj: JsValue,
        key: JsValue,
        is_proto: bool,
    },
}

enum WorkItem {
    Container {
        idx: ContainerIdx,
        id: ContainerID,
        shallow_preloaded: Option<LoroValue>,
        parent: TargetParent,
    },
    Plain {
        value: LoroValue,
        parent: TargetParent,
    },
    TreeNodes {
        nodes: LoroValue,
        parent: TargetParent,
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
                    // Fast zero-clone streaming path for decoded Map/List/MovableList containers
                    // (skips allocating temporary FxHashMap<String, LoroValue> / Vec<LoroValue>).
                    if shallow_preloaded.is_none() && state.has_decoded_container_state(idx) {
                        match kind {
                            ContainerType::Map => {
                                let mark = out.len();
                                out.push(b'{');
                                let mut first = true;
                                let mut need_worklist = false;
                                let mut fallback = false;
                                state.for_each_map_entry(idx, |k, v| {
                                    if need_worklist || fallback {
                                        return;
                                    }
                                    match v {
                                        LoroValue::Container(_)
                                        | LoroValue::Binary(_)
                                        | LoroValue::List(_)
                                        | LoroValue::Map(_) => {
                                            need_worklist = true;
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
                                    write_json_str(&mut out, k);
                                    out.push(b':');
                                    if write_json_scalar(&mut out, v).is_err() {
                                        fallback = true;
                                    }
                                });
                                if fallback {
                                    return Err(JsonStreamErr::Fallback);
                                }
                                if !need_worklist {
                                    out.push(b'}');
                                    continue;
                                }
                                // Map has nested containers/values/binary: rewind and expand via worklist.
                                out.truncate(mark);
                                out.push(b'{');
                                stack.push(JsonTask::CloseObj);
                                let mut entries: Vec<(String, LoroValue)> = Vec::new();
                                state.for_each_map_entry(idx, |k, v| {
                                    entries.push((k.to_owned(), v.clone()));
                                });
                                let len = entries.len();
                                for (i, (k, v)) in entries.into_iter().enumerate().rev() {
                                    if let Some(child_kind) =
                                        loro_common::parse_mergeable_marker(&id, &k, &v)
                                    {
                                        let child_cid =
                                            ContainerID::new_mergeable(&id, &k, child_kind);
                                        let child_idx = state.register_container_id(&child_cid);
                                        stack.push(JsonTask::Container {
                                            idx: child_idx,
                                            id: child_cid,
                                            shallow_preloaded: None,
                                        });
                                    } else if let LoroValue::Container(child_cid) = v {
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
                                    stack.push(JsonTask::Key(k));
                                    if i > 0 {
                                        stack.push(JsonTask::Comma);
                                    }
                                }
                                let _ = len;
                                continue;
                            }
                            ContainerType::List | ContainerType::MovableList => {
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
                            _ => {}
                        }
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
        TargetParent::Array { arr, index } => arr.set(index, value),
        TargetParent::Object { obj, key, is_proto } => {
            if is_proto {
                crate::container_tree::define_own_prop(&obj, &key, &value)?;
            } else {
                Reflect::set(&obj, &key, &value)?;
            }
        }
    }
    Ok(())
}

#[inline]
fn push_plain_or_assign(
    value: LoroValue,
    parent: TargetParent,
    stack: &mut Vec<WorkItem>,
) -> JsResult<()> {
    if let Some(scalar) = scalar_to_js_or_none(&value) {
        return assign_to_parent(parent, scalar);
    }
    stack.push(WorkItem::Plain { value, parent });
    Ok(())
}

fn expand_tree_nodes(
    nodes: &LoroValue,
    parent: TargetParent,
    state: &DocState,
    stack: &mut Vec<WorkItem>,
    keys: &mut KeyCache,
) -> JsResult<()> {
    let LoroValue::List(list) = nodes else {
        let js = scalar_to_js_or_none(nodes).unwrap_or(JsValue::NULL);
        return assign_to_parent(parent, js);
    };

    let arr = Array::new_with_length(list.len() as u32);
    assign_to_parent(parent, arr.clone().into())?;
    if list.is_empty() {
        return Ok(());
    }

    for (idx, node) in list.iter().enumerate().rev() {
        let LoroValue::Map(map) = node else {
            let item_parent = TargetParent::Array {
                arr: arr.clone(),
                index: idx as u32,
            };
            push_plain_or_assign(node.clone(), item_parent, stack)?;
            continue;
        };

        let obj = Object::new();
        let obj_js: JsValue = obj.into();
        arr.set(idx as u32, obj_js.clone());
        let start = stack.len();
        for (k, child_v) in map.iter() {
            let key_js = keys.get_or_insert(k);
            let child_parent = TargetParent::Object {
                obj: obj_js.clone(),
                key: key_js,
                is_proto: k == "__proto__",
            };
            if k == "meta" {
                if let LoroValue::Container(meta_cid) = child_v {
                    let meta_idx = state.register_container_id(meta_cid);
                    stack.push(WorkItem::Container {
                        idx: meta_idx,
                        id: meta_cid.clone(),
                        shallow_preloaded: None,
                        parent: child_parent,
                    });
                } else {
                    stack.push(WorkItem::Plain {
                        value: child_v.clone(),
                        parent: child_parent,
                    });
                }
            } else if k == "children" {
                stack.push(WorkItem::TreeNodes {
                    nodes: child_v.clone(),
                    parent: child_parent,
                });
            } else {
                stack.push(WorkItem::Plain {
                    value: child_v.clone(),
                    parent: child_parent,
                });
            }
        }
        stack[start..].reverse();
    }
    Ok(())
}

/// Convert a `LoroValue` into a JS value, streaming nested `Map`/`List` values into a
/// single UTF-8 JSON buffer parsed once via `JSON.parse` when no `Binary` or non-finite
/// floating-point numbers are present. Falls back to `JsValue::from(value)` otherwise.
pub(crate) fn loro_value_to_js_fast(value: LoroValue) -> JsValue {
    match &value {
        LoroValue::Map(m) if !m.is_empty() => {}
        LoroValue::List(l) if !l.is_empty() => {}
        _ => return value.into(),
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
            if let Ok(parsed) = js_sys::JSON::parse(&json) {
                return parsed;
            }
        }
    }
    loro_value_to_js_fallback(value)
}

fn loro_value_to_js_fallback(value: LoroValue) -> JsValue {
    enum PlainTarget {
        Root,
        Array {
            arr: Array,
            index: u32,
        },
        Object {
            obj: JsValue,
            key: JsValue,
            is_proto: bool,
        },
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
                let arr = Array::new_with_length(list.len() as u32);
                for (i, child) in list.iter().enumerate().rev() {
                    stack.push((
                        child.clone(),
                        PlainTarget::Array {
                            arr: arr.clone(),
                            index: i as u32,
                        },
                    ));
                }
                arr.into()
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
                            is_proto: k == "__proto__",
                        },
                    ));
                }
                stack[start..].reverse();
                obj
            }
        };
        match target {
            PlainTarget::Root => result = js,
            PlainTarget::Array { arr, index } => arr.set(index, js),
            PlainTarget::Object { obj, key, is_proto } => {
                if is_proto {
                    crate::container_tree::define_own_prop(&obj, &key, &js).unwrap();
                } else {
                    Reflect::set(&obj, &key, &js).unwrap();
                }
            }
        }
    }
    result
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

fn doc_to_json_js_value_fallback(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_shallow_values()?;

    let root_obj = Object::new();
    let root_js: JsValue = root_obj.into();
    if visible_roots.is_empty() {
        return Ok(root_js);
    }

    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    let mut keys = KeyCache::new();
    let mut stack = Vec::with_capacity(visible_roots.len());
    for (name, idx, id, shallow) in visible_roots.into_iter().rev() {
        let key_js = keys.get_or_insert(name.as_str());
        let is_proto = name.as_str() == "__proto__";
        stack.push(WorkItem::Container {
            idx,
            id,
            shallow_preloaded: Some(shallow),
            parent: TargetParent::Object {
                obj: root_js.clone(),
                key: key_js,
                is_proto,
            },
        });
    }

    while let Some(item) = stack.pop() {
        match item {
            WorkItem::Container {
                idx,
                id,
                shallow_preloaded,
                parent,
            } => {
                let kind = id.container_type();
                let shallow = match shallow_preloaded {
                    Some(v) => v,
                    None => state.try_get_container_shallow_value_ephemeral(idx)?,
                };
                match (shallow, kind) {
                    (LoroValue::Map(map), ContainerType::Map) => {
                        let obj = Object::new();
                        let obj_js: JsValue = obj.into();
                        assign_to_parent(parent, obj_js.clone())?;
                        let start = stack.len();
                        for (k, v) in map.iter() {
                            let key_js = keys.get_or_insert(k);
                            let child_parent = TargetParent::Object {
                                obj: obj_js.clone(),
                                key: key_js,
                                is_proto: k == "__proto__",
                            };
                            if let Some(child_kind) = loro_common::parse_mergeable_marker(&id, k, v)
                            {
                                let child_cid = ContainerID::new_mergeable(&id, k, child_kind);
                                let child_idx = state.register_container_id(&child_cid);
                                stack.push(WorkItem::Container {
                                    idx: child_idx,
                                    id: child_cid,
                                    shallow_preloaded: None,
                                    parent: child_parent,
                                });
                            } else if let LoroValue::Container(child_cid) = v {
                                let child_idx = state.register_container_id(child_cid);
                                stack.push(WorkItem::Container {
                                    idx: child_idx,
                                    id: child_cid.clone(),
                                    shallow_preloaded: None,
                                    parent: child_parent,
                                });
                            } else {
                                stack.push(WorkItem::Plain {
                                    value: v.clone(),
                                    parent: child_parent,
                                });
                            }
                        }
                        stack[start..].reverse();
                    }
                    (LoroValue::List(list), ContainerType::List | ContainerType::MovableList) => {
                        let arr = Array::new_with_length(list.len() as u32);
                        assign_to_parent(parent, arr.clone().into())?;
                        for (i, v) in list.iter().enumerate().rev() {
                            let child_parent = TargetParent::Array {
                                arr: arr.clone(),
                                index: i as u32,
                            };
                            if let LoroValue::Container(child_cid) = v {
                                let child_idx = state.register_container_id(child_cid);
                                stack.push(WorkItem::Container {
                                    idx: child_idx,
                                    id: child_cid.clone(),
                                    shallow_preloaded: None,
                                    parent: child_parent,
                                });
                            } else {
                                push_plain_or_assign(v.clone(), child_parent, &mut stack)?;
                            }
                        }
                    }
                    (nodes, ContainerType::Tree) => {
                        expand_tree_nodes(&nodes, parent, &state, &mut stack, &mut keys)?;
                    }
                    (value, _) => {
                        push_plain_or_assign(value, parent, &mut stack)?;
                    }
                }
            }
            WorkItem::Plain { value, parent } => {
                if let Some(scalar) = scalar_to_js_or_none(&value) {
                    assign_to_parent(parent, scalar)?;
                    continue;
                }
                match value {
                    LoroValue::List(list) => {
                        let arr = Array::new_with_length(list.len() as u32);
                        assign_to_parent(parent, arr.clone().into())?;
                        for (i, child) in list.iter().enumerate().rev() {
                            let child_parent = TargetParent::Array {
                                arr: arr.clone(),
                                index: i as u32,
                            };
                            push_plain_or_assign(child.clone(), child_parent, &mut stack)?;
                        }
                    }
                    LoroValue::Map(map) => {
                        let obj = Object::new();
                        let obj_js: JsValue = obj.into();
                        assign_to_parent(parent, obj_js.clone())?;
                        let start = stack.len();
                        for (k, child) in map.iter() {
                            let key_js = keys.get_or_insert(k);
                            let child_parent = TargetParent::Object {
                                obj: obj_js.clone(),
                                key: key_js,
                                is_proto: k == "__proto__",
                            };
                            stack.push(WorkItem::Plain {
                                value: child.clone(),
                                parent: child_parent,
                            });
                        }
                        stack[start..].reverse();
                    }
                    _ => unreachable!("scalars already handled above"),
                }
            }
            WorkItem::TreeNodes { nodes, parent } => {
                expand_tree_nodes(&nodes, parent, &state, &mut stack, &mut keys)?;
            }
        }
    }

    Ok(root_js)
}
