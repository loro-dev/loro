use js_sys::{Array, Object, Uint8Array};
use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{
        self, ContainerID, ContainerType, InternalString, LoroError, LoroListValue, LoroValue,
    },
    ContainerShallowValue, DocState, FxHashMap, LoroDoc as InnerLoroDoc,
};
use wasm_bindgen::JsValue;

use crate::JsResult;

const MAX_CACHED_KEYS: usize = 4096;
const MAX_CACHED_KEY_LEN: usize = 128;
const MAX_CACHED_KEY_BYTES: usize = 64 * 1024;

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

enum PopulateTask<'a> {
    ContainerMap {
        id: &'a ContainerID,
        iter: std::collections::hash_map::Iter<'a, String, LoroValue>,
        obj: JsValue,
    },
    ContainerSharedMap {
        id: &'a ContainerID,
        iter: std::collections::hash_map::Iter<'a, InternalString, LoroValue>,
        obj: JsValue,
    },
    PlainMap {
        iter: std::collections::hash_map::Iter<'a, String, LoroValue>,
        obj: JsValue,
    },
    ContainerList {
        slice: &'a [LoroValue],
        arr: JsValue,
        index: usize,
    },
    PlainList {
        slice: &'a [LoroValue],
        arr: JsValue,
        index: usize,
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
fn capped_reserve(out: &mut Vec<u8>, extra: usize, max: usize) -> Result<(), ()> {
    let needed = out.len().checked_add(extra).ok_or(())?;
    if needed > max {
        return Err(());
    }
    if out.capacity() < needed {
        let target = out.capacity().saturating_mul(2).max(needed).min(max);
        out.reserve_exact(target - out.len());
    }
    Ok(())
}

#[inline]
fn push_byte_capped(out: &mut Vec<u8>, b: u8, max: usize) -> Result<(), ()> {
    capped_reserve(out, 1, max)?;
    out.push(b);
    Ok(())
}

#[inline]
fn extend_bytes_capped(out: &mut Vec<u8>, bytes: &[u8], max: usize) -> Result<(), ()> {
    capped_reserve(out, bytes.len(), max)?;
    out.extend_from_slice(bytes);
    Ok(())
}

struct CappedWriter<'a> {
    out: &'a mut Vec<u8>,
    max: usize,
}

impl std::io::Write for CappedWriter<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        capped_reserve(self.out, buf.len(), self.max)
            .map_err(|()| std::io::Error::other("json buffer cap exceeded"))?;
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn write_json_str_capped(out: &mut Vec<u8>, s: &str, max: usize) -> Result<(), ()> {
    let bytes = s.as_bytes();
    let min_len = bytes.len().checked_add(2).ok_or(())?;
    if min_len > max.saturating_sub(out.len()) {
        return Err(());
    }
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        capped_reserve(out, min_len, max)?;
        out.push(b'"');
        out.extend_from_slice(bytes);
        out.push(b'"');
        Ok(())
    } else {
        let mut writer = CappedWriter { out, max };
        serde_json::to_writer(&mut writer, s).map_err(|_| ())
    }
}

#[inline]
fn write_json_i64_capped(out: &mut Vec<u8>, v: i64, max: usize) -> Result<(), ()> {
    // Fast base-10 formatting into stack buffer without serde_json overhead.
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let neg = v < 0;
    let mut n = v.unsigned_abs();
    if n == 0 {
        return push_byte_capped(out, b'0', max);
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
    extend_bytes_capped(out, &buf[i..], max)
}

#[inline]
fn write_json_scalar_capped(out: &mut Vec<u8>, value: &LoroValue, max: usize) -> Result<bool, ()> {
    match value {
        LoroValue::Null => extend_bytes_capped(out, b"null", max)?,
        LoroValue::Bool(true) => extend_bytes_capped(out, b"true", max)?,
        LoroValue::Bool(false) => extend_bytes_capped(out, b"false", max)?,
        LoroValue::I64(i) => write_json_i64_capped(out, *i, max)?,
        LoroValue::Double(f) => {
            if !f.is_finite() {
                return Err(());
            }
            let mut writer = CappedWriter { out, max };
            serde_json::to_writer(&mut writer, f).map_err(|_| ())?;
        }
        LoroValue::String(s) => write_json_str_capped(out, s, max)?,
        LoroValue::Container(id) => write_json_str_capped(out, &id.to_string(), max)?,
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
    SharedKey(InternalString),
    Container {
        idx: ContainerIdx,
        id: ContainerID,
        shallow_preloaded: Option<ContainerShallowValue>,
    },
    Plain(LoroValue),
    /// Cursor over remaining elements of a plain `LoroValue::List` (O(1) stack per list).
    PlainListTail {
        list: LoroListValue,
        index: usize,
    },
    /// Cursor over remaining elements of a container `LoroValue::List` (O(1) stack per list).
    ContainerListTail {
        list: LoroListValue,
        index: usize,
    },
    TreeNodes(LoroValue),
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn check_keys_fast_budget<'a>(
    keys: impl ExactSizeIterator<Item = &'a str>,
    keys_cloned: bool,
    out_len: usize,
    out_cap: usize,
    stack_len: usize,
    stack_cap: usize,
    stack_key_bytes: usize,
    max_out_bytes: usize,
) -> Result<(), ()> {
    if max_out_bytes == usize::MAX {
        return Ok(());
    }
    let map_len = keys.len();
    let remaining_out = max_out_bytes.saturating_sub(out_len);
    // Every map entry emits at least 5 bytes (`"":0,`).
    if map_len.saturating_mul(5) > remaining_out {
        return Err(());
    }
    let task_size = std::mem::size_of::<JsonTask>();
    let new_tasks = map_len.saturating_mul(3).saturating_add(1);
    let target_stack_len = stack_len.saturating_add(new_tasks);
    // Account for live `out` buffer, temporary `entries` Vec, `stack` (including
    // realloc overlap when growing), and already-queued `JsonTask::Key(String)`s.
    let entries_bytes = map_len.saturating_mul(std::mem::size_of::<(&String, &LoroValue)>());
    let stack_bytes = if target_stack_len > stack_cap {
        stack_cap
            .saturating_add(target_stack_len.max(stack_cap.saturating_mul(2)))
            .saturating_mul(task_size)
    } else {
        stack_cap.saturating_mul(task_size)
    };
    let mut est_alloc_bytes = out_cap
        .saturating_add(entries_bytes)
        .saturating_add(stack_bytes)
        .saturating_add(stack_key_bytes);
    if est_alloc_bytes > max_out_bytes {
        return Err(());
    }
    let mut min_json_bytes = 0usize;
    for k in keys {
        min_json_bytes = min_json_bytes.saturating_add(k.len().saturating_add(5));
        if min_json_bytes > remaining_out {
            return Err(());
        }
        if keys_cloned {
            // Account for cloning the key into `JsonTask::Key(String)` plus allocator metadata.
            est_alloc_bytes = est_alloc_bytes.saturating_add(k.len().saturating_add(16));
            if est_alloc_bytes > max_out_bytes {
                return Err(());
            }
        }
    }
    Ok(())
}

#[inline]
fn check_list_fast_budget(list_len: usize, out_len: usize, max_out_bytes: usize) -> Result<(), ()> {
    if max_out_bytes == usize::MAX {
        return Ok(());
    }
    // Every non-empty list of length N emits at least 2*N bytes (`0,0,...`).
    if list_len.saturating_mul(2) > max_out_bytes.saturating_sub(out_len) {
        return Err(());
    }
    Ok(())
}

fn stream_tree_nodes(
    nodes: LoroValue,
    state: &DocState,
    stack: &mut Vec<JsonTask>,
    stack_key_bytes: &mut usize,
    out: &mut Vec<u8>,
    max_out_bytes: usize,
) -> Result<(), JsonStreamErr> {
    let LoroValue::List(list) = nodes else {
        match write_json_scalar_capped(out, &nodes, max_out_bytes) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                stack.push(JsonTask::Plain(nodes));
                return Ok(());
            }
            Err(()) => return Err(JsonStreamErr::Fallback),
        }
    };

    check_list_fast_budget(list.len(), out.len(), max_out_bytes)
        .map_err(|()| JsonStreamErr::Fallback)?;
    if max_out_bytes != usize::MAX {
        let task_size = std::mem::size_of::<JsonTask>();
        let new_tasks = list.len().saturating_mul(16).saturating_add(1);
        let target_stack_len = stack.len().saturating_add(new_tasks);
        let stack_bytes = if target_stack_len > stack.capacity() {
            stack
                .capacity()
                .saturating_add(target_stack_len.max(stack.capacity().saturating_mul(2)))
                .saturating_mul(task_size)
        } else {
            stack.capacity().saturating_mul(task_size)
        };
        let est_alloc_bytes = out
            .capacity()
            .saturating_add(stack_bytes)
            .saturating_add(*stack_key_bytes)
            .saturating_add(list.len().saturating_mul(256));
        if est_alloc_bytes > max_out_bytes {
            return Err(JsonStreamErr::Fallback);
        }
    }

    push_byte_capped(out, b'[', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?;
    if list.is_empty() {
        push_byte_capped(out, b']', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?;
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
                *stack_key_bytes = stack_key_bytes.saturating_add(k.len());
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

fn stream_container_json_tasks(
    state: &mut DocState,
    stack: &mut Vec<JsonTask>,
    out: &mut Vec<u8>,
    max_out_bytes: usize,
) -> Result<(), JsonStreamErr> {
    let mut stack_key_bytes = 0usize;
    while let Some(task) = stack.pop() {
        if max_out_bytes != usize::MAX
            && out
                .capacity()
                .saturating_add(
                    stack
                        .capacity()
                        .saturating_mul(std::mem::size_of::<JsonTask>()),
                )
                .saturating_add(stack_key_bytes)
                > max_out_bytes.saturating_mul(2)
        {
            return Err(JsonStreamErr::Fallback);
        }
        match task {
            JsonTask::OpenObj => {
                push_byte_capped(out, b'{', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?
            }
            JsonTask::CloseObj => {
                push_byte_capped(out, b'}', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?
            }
            JsonTask::CloseArr => {
                push_byte_capped(out, b']', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?
            }
            JsonTask::Comma => {
                push_byte_capped(out, b',', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?
            }
            JsonTask::Key(k) => {
                stack_key_bytes = stack_key_bytes.saturating_sub(k.len());
                write_json_str_capped(out, &k, max_out_bytes)
                    .map_err(|()| JsonStreamErr::Fallback)?;
                push_byte_capped(out, b':', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?;
            }
            JsonTask::SharedKey(k) => {
                write_json_str_capped(out, k.as_str(), max_out_bytes)
                    .map_err(|()| JsonStreamErr::Fallback)?;
                push_byte_capped(out, b':', max_out_bytes).map_err(|()| JsonStreamErr::Fallback)?;
            }
            JsonTask::Container {
                idx,
                id,
                shallow_preloaded,
            } => {
                let kind = id.container_type();
                // Fast zero-clone streaming path for decoded List/MovableList containers
                // (skips allocating temporary Vec<LoroValue>; Map containers always use
                // `try_get_container_shallow_value_shared_ephemeral` so hot, cold, fast,
                // and fallback paths share identical key enumeration order without copying
                // decoded MapState key strings).
                if shallow_preloaded.is_none()
                    && matches!(kind, ContainerType::List | ContainerType::MovableList)
                    && state.has_decoded_container_state(idx)
                {
                    let mark = out.len();
                    push_byte_capped(out, b'[', max_out_bytes)
                        .map_err(|()| JsonStreamErr::Fallback)?;
                    let mut first = true;
                    let mut need_worklist = false;
                    let mut fallback = false;
                    state.for_each_list_value(idx, |v| {
                        if need_worklist || fallback {
                            return;
                        }
                        match v {
                            LoroValue::Container(_) | LoroValue::List(_) | LoroValue::Map(_) => {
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
                        if !first && push_byte_capped(out, b',', max_out_bytes).is_err() {
                            fallback = true;
                            return;
                        }
                        first = false;
                        if write_json_scalar_capped(out, v, max_out_bytes).is_err() {
                            fallback = true;
                        }
                    });
                    if fallback {
                        return Err(JsonStreamErr::Fallback);
                    }
                    if !need_worklist {
                        push_byte_capped(out, b']', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        continue;
                    }
                    // Fall through to cursor-based ContainerListTail via shallow value.
                    out.truncate(mark);
                }

                let shallow = match shallow_preloaded {
                    Some(v) => v,
                    None => state.try_get_container_shallow_value_shared_ephemeral(idx)?,
                };
                match (shallow, kind) {
                    (ContainerShallowValue::SharedMap(map), ContainerType::Map) => {
                        push_byte_capped(out, b'{', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            push_byte_capped(out, b'}', max_out_bytes)
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        check_keys_fast_budget(
                            map.keys().map(InternalString::as_str),
                            false,
                            out.len(),
                            out.capacity(),
                            stack.len(),
                            stack.capacity(),
                            stack_key_bytes,
                            max_out_bytes,
                        )
                        .map_err(|()| JsonStreamErr::Fallback)?;
                        stack.push(JsonTask::CloseObj);
                        let entries: Vec<(&InternalString, &LoroValue)> = map.iter().collect();
                        for (i, (k, v)) in entries.into_iter().enumerate().rev() {
                            if let Some(child_kind) =
                                loro_common::parse_mergeable_marker(&id, k.as_str(), v)
                            {
                                let child_cid =
                                    ContainerID::new_mergeable(&id, k.as_str(), child_kind);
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
                                if matches!(v, LoroValue::Binary(_))
                                    || matches!(v, LoroValue::Double(f) if !f.is_finite())
                                {
                                    return Err(JsonStreamErr::Fallback);
                                }
                                stack.push(JsonTask::Plain(v.clone()));
                            }
                            stack.push(JsonTask::SharedKey(k.clone()));
                            if i > 0 {
                                stack.push(JsonTask::Comma);
                            }
                        }
                    }
                    (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => {
                        push_byte_capped(out, b'{', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            push_byte_capped(out, b'}', max_out_bytes)
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        check_keys_fast_budget(
                            map.keys().map(String::as_str),
                            true,
                            out.len(),
                            out.capacity(),
                            stack.len(),
                            stack.capacity(),
                            stack_key_bytes,
                            max_out_bytes,
                        )
                        .map_err(|()| JsonStreamErr::Fallback)?;
                        stack.push(JsonTask::CloseObj);
                        let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                        for (i, (k, v)) in entries.into_iter().enumerate().rev() {
                            if let Some(child_kind) = loro_common::parse_mergeable_marker(&id, k, v)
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
                                if matches!(v, LoroValue::Binary(_))
                                    || matches!(v, LoroValue::Double(f) if !f.is_finite())
                                {
                                    return Err(JsonStreamErr::Fallback);
                                }
                                stack.push(JsonTask::Plain(v.clone()));
                            }
                            stack_key_bytes = stack_key_bytes.saturating_add(k.len());
                            stack.push(JsonTask::Key(k.clone()));
                            if i > 0 {
                                stack.push(JsonTask::Comma);
                            }
                        }
                    }
                    (
                        ContainerShallowValue::Value(LoroValue::List(list)),
                        ContainerType::List | ContainerType::MovableList,
                    ) => {
                        check_list_fast_budget(list.len(), out.len(), max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        push_byte_capped(out, b'[', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if list.is_empty() {
                            push_byte_capped(out, b']', max_out_bytes)
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        stack.push(JsonTask::ContainerListTail { list, index: 0 });
                    }
                    (ContainerShallowValue::Value(nodes), ContainerType::Tree) => {
                        stream_tree_nodes(
                            nodes,
                            state,
                            stack,
                            &mut stack_key_bytes,
                            out,
                            max_out_bytes,
                        )?;
                    }
                    (ContainerShallowValue::Value(value), _) => {
                        match write_json_scalar_capped(out, &value, max_out_bytes) {
                            Ok(true) => {}
                            Ok(false) => stack.push(JsonTask::Plain(value)),
                            Err(()) => return Err(JsonStreamErr::Fallback),
                        }
                    }
                    (ContainerShallowValue::SharedMap(_), _) => {
                        unreachable!("SharedMap is only produced for ContainerType::Map")
                    }
                }
            }
            JsonTask::ContainerListTail { list, mut index } => {
                while index < list.len() {
                    if index > 0 {
                        push_byte_capped(out, b',', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                    }
                    let v = &list[index];
                    if let LoroValue::Container(child_cid) = v {
                        let child_idx = state.register_container_id(child_cid);
                        let child_id = child_cid.clone();
                        let next = index + 1;
                        if next < list.len() {
                            stack.push(JsonTask::ContainerListTail { list, index: next });
                        } else {
                            stack.push(JsonTask::CloseArr);
                        }
                        stack.push(JsonTask::Container {
                            idx: child_idx,
                            id: child_id,
                            shallow_preloaded: None,
                        });
                        index = usize::MAX;
                        break;
                    }
                    match write_json_scalar_capped(out, v, max_out_bytes) {
                        Ok(true) => index += 1,
                        Ok(false) => {
                            let child = v.clone();
                            let next = index + 1;
                            if next < list.len() {
                                stack.push(JsonTask::ContainerListTail { list, index: next });
                            } else {
                                stack.push(JsonTask::CloseArr);
                            }
                            stack.push(JsonTask::Plain(child));
                            index = usize::MAX;
                            break;
                        }
                        Err(()) => return Err(JsonStreamErr::Fallback),
                    }
                }
                if index != usize::MAX {
                    push_byte_capped(out, b']', max_out_bytes)
                        .map_err(|()| JsonStreamErr::Fallback)?;
                }
            }
            JsonTask::PlainListTail { list, mut index } => {
                while index < list.len() {
                    if index > 0 {
                        push_byte_capped(out, b',', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                    }
                    match write_json_scalar_capped(out, &list[index], max_out_bytes) {
                        Ok(true) => index += 1,
                        Ok(false) => {
                            let child = list[index].clone();
                            let next = index + 1;
                            if next < list.len() {
                                stack.push(JsonTask::PlainListTail { list, index: next });
                            } else {
                                stack.push(JsonTask::CloseArr);
                            }
                            stack.push(JsonTask::Plain(child));
                            index = usize::MAX;
                            break;
                        }
                        Err(()) => return Err(JsonStreamErr::Fallback),
                    }
                }
                if index != usize::MAX {
                    push_byte_capped(out, b']', max_out_bytes)
                        .map_err(|()| JsonStreamErr::Fallback)?;
                }
            }
            JsonTask::Plain(value) => match write_json_scalar_capped(out, &value, max_out_bytes) {
                Ok(true) => {}
                Ok(false) => match value {
                    LoroValue::List(list) => {
                        check_list_fast_budget(list.len(), out.len(), max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        push_byte_capped(out, b'[', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if list.is_empty() {
                            push_byte_capped(out, b']', max_out_bytes)
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        stack.push(JsonTask::PlainListTail { list, index: 0 });
                    }
                    LoroValue::Map(map) => {
                        push_byte_capped(out, b'{', max_out_bytes)
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            push_byte_capped(out, b'}', max_out_bytes)
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        check_keys_fast_budget(
                            map.keys().map(String::as_str),
                            true,
                            out.len(),
                            out.capacity(),
                            stack.len(),
                            stack.capacity(),
                            stack_key_bytes,
                            max_out_bytes,
                        )
                        .map_err(|()| JsonStreamErr::Fallback)?;
                        stack.push(JsonTask::CloseObj);
                        let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                        for (i, (k, child)) in entries.into_iter().enumerate().rev() {
                            if matches!(child, LoroValue::Binary(_))
                                || matches!(child, LoroValue::Double(f) if !f.is_finite())
                            {
                                return Err(JsonStreamErr::Fallback);
                            }
                            stack.push(JsonTask::Plain(child.clone()));
                            stack_key_bytes = stack_key_bytes.saturating_add(k.len());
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
                stream_tree_nodes(
                    nodes,
                    state,
                    stack,
                    &mut stack_key_bytes,
                    out,
                    max_out_bytes,
                )?;
            }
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
    let mut visible_roots = state.visible_root_shallow_values_shared()?;
    if visible_roots.is_empty() {
        return Ok(Some("{}".to_string()));
    }
    if check_keys_fast_budget(
        visible_roots.iter().map(|r| r.0.as_str()),
        false,
        1,
        256,
        1,
        0,
        0,
        max_out_bytes,
    )
    .is_err()
    {
        return Ok(None);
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
        stack.push(JsonTask::SharedKey(name));
        if i > 0 {
            stack.push(JsonTask::Comma);
        }
    }

    let res = stream_container_json_tasks(&mut state, &mut stack, &mut out, max_out_bytes);
    drop(state);
    drop(stack);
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

fn try_container_to_json_string(
    doc: &InnerLoroDoc,
    id: &ContainerID,
) -> Result<Option<String>, LoroError> {
    let max_out_bytes = json_fast_path_byte_cap();
    if max_out_bytes < 256 {
        return Ok(None);
    }

    let mut state = doc.app_state().lock();
    let idx = state.register_container_id(id);
    let mut out = Vec::with_capacity(256);
    let mut stack = Vec::with_capacity(16);
    stack.push(JsonTask::Container {
        idx,
        id: id.clone(),
        shallow_preloaded: None,
    });

    let res = stream_container_json_tasks(&mut state, &mut stack, &mut out, max_out_bytes);
    drop(state);
    drop(stack);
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
fn materialize_plain<'a>(value: &'a LoroValue, stack: &mut Vec<PopulateTask<'a>>) -> JsValue {
    if let Some(scalar) = scalar_to_js_or_none(value) {
        return scalar;
    }
    match value {
        LoroValue::List(list) => {
            let arr_js: JsValue = Array::new_with_length(list.len() as u32).into();
            if !list.is_empty() {
                stack.push(PopulateTask::PlainList {
                    slice: list.as_slice(),
                    arr: arr_js.clone(),
                    index: 0,
                });
            }
            arr_js
        }
        LoroValue::Map(map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::PlainMap {
                    iter: map.iter(),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        _ => unreachable!("scalars already handled above"),
    }
}

#[inline]
fn materialize_container<'a>(
    id: &ContainerID,
    containers: &'a FxHashMap<ContainerID, ContainerShallowValue>,
    stack: &mut Vec<PopulateTask<'a>>,
) -> JsValue {
    let Some((stored_id, shallow)) = containers.get_key_value(id) else {
        return JsValue::NULL;
    };
    match (shallow, stored_id.container_type()) {
        (ContainerShallowValue::SharedMap(map), ContainerType::Map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::ContainerSharedMap {
                    id: stored_id,
                    iter: map.iter(),
                    obj: obj_js.clone(),
                });
            }
            obj_js
        }
        (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => {
            let obj_js: JsValue = Object::new().into();
            if !map.is_empty() {
                stack.push(PopulateTask::ContainerMap {
                    id: stored_id,
                    iter: map.iter(),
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
                stack.push(PopulateTask::ContainerList {
                    slice: list.as_slice(),
                    arr: arr_js.clone(),
                    index: 0,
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
        (ContainerShallowValue::SharedMap(_), _) => {
            unreachable!("SharedMap is only produced for ContainerType::Map")
        }
    }
}

fn drain_populate_tasks<'a>(
    stack: &mut Vec<PopulateTask<'a>>,
    containers: &'a FxHashMap<ContainerID, ContainerShallowValue>,
    keys: &mut KeyCache,
) -> JsResult<()> {
    while let Some(task) = stack.pop() {
        match task {
            PopulateTask::ContainerMap { id, mut iter, obj } => {
                while let Some((k, v)) = iter.next() {
                    let key_js = keys.get_or_insert(k);
                    let before = stack.len();
                    let child_js =
                        if let Some(child_kind) = loro_common::parse_mergeable_marker(id, k, v) {
                            let child_cid = ContainerID::new_mergeable(id, k, child_kind);
                            materialize_container(&child_cid, containers, stack)
                        } else if let LoroValue::Container(child_cid) = v {
                            materialize_container(child_cid, containers, stack)
                        } else {
                            materialize_plain(v, stack)
                        };
                    crate::container_tree::define_own_prop(&obj, &key_js, &child_js)?;
                    if stack.len() > before {
                        let child_task = stack.pop().unwrap();
                        if iter.len() > 0 {
                            stack.push(PopulateTask::ContainerMap { id, iter, obj });
                        }
                        stack.push(child_task);
                        break;
                    }
                }
            }
            PopulateTask::ContainerSharedMap { id, mut iter, obj } => {
                while let Some((k, v)) = iter.next() {
                    let key_str = k.as_str();
                    let key_js = keys.get_or_insert(key_str);
                    let before = stack.len();
                    let child_js = if let Some(child_kind) =
                        loro_common::parse_mergeable_marker(id, key_str, v)
                    {
                        let child_cid = ContainerID::new_mergeable(id, key_str, child_kind);
                        materialize_container(&child_cid, containers, stack)
                    } else if let LoroValue::Container(child_cid) = v {
                        materialize_container(child_cid, containers, stack)
                    } else {
                        materialize_plain(v, stack)
                    };
                    crate::container_tree::define_own_prop(&obj, &key_js, &child_js)?;
                    if stack.len() > before {
                        let child_task = stack.pop().unwrap();
                        if iter.len() > 0 {
                            stack.push(PopulateTask::ContainerSharedMap { id, iter, obj });
                        }
                        stack.push(child_task);
                        break;
                    }
                }
            }
            PopulateTask::PlainMap { mut iter, obj } => {
                while let Some((k, child)) = iter.next() {
                    let key_js = keys.get_or_insert(k);
                    let before = stack.len();
                    let child_js = materialize_plain(child, stack);
                    crate::container_tree::define_own_prop(&obj, &key_js, &child_js)?;
                    if stack.len() > before {
                        let child_task = stack.pop().unwrap();
                        if iter.len() > 0 {
                            stack.push(PopulateTask::PlainMap { iter, obj });
                        }
                        stack.push(child_task);
                        break;
                    }
                }
            }
            PopulateTask::ContainerList {
                slice,
                arr,
                mut index,
            } => {
                while index < slice.len() {
                    let before = stack.len();
                    let v = &slice[index];
                    let child_js = if let LoroValue::Container(child_cid) = v {
                        materialize_container(child_cid, containers, stack)
                    } else {
                        materialize_plain(v, stack)
                    };
                    crate::container_tree::define_own_index(&arr, index as u32, &child_js)?;
                    if stack.len() > before {
                        if index + 1 < slice.len() {
                            let child_task = stack.pop().unwrap();
                            stack.push(PopulateTask::ContainerList {
                                slice,
                                arr,
                                index: index + 1,
                            });
                            stack.push(child_task);
                        }
                        break;
                    }
                    index += 1;
                }
            }
            PopulateTask::PlainList {
                slice,
                arr,
                mut index,
            } => {
                while index < slice.len() {
                    let before = stack.len();
                    let child_js = materialize_plain(&slice[index], stack);
                    crate::container_tree::define_own_index(&arr, index as u32, &child_js)?;
                    if stack.len() > before {
                        if index + 1 < slice.len() {
                            let child_task = stack.pop().unwrap();
                            stack.push(PopulateTask::PlainList {
                                slice,
                                arr,
                                index: index + 1,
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
                        crate::container_tree::define_own_index(&arr, index as u32, &child_js)?;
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
                    crate::container_tree::define_own_index(&arr, index as u32, &obj_js)?;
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
                        crate::container_tree::define_own_prop(&obj_js, &key_js, &child_js)?;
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
    let mut stack_key_bytes = 0usize;
    stack.push(JsonTask::Plain(value.clone()));
    let ok = (|| -> Result<(), ()> {
        while let Some(task) = stack.pop() {
            if max_out_bytes != usize::MAX
                && out
                    .capacity()
                    .saturating_add(
                        stack
                            .capacity()
                            .saturating_mul(std::mem::size_of::<JsonTask>()),
                    )
                    .saturating_add(stack_key_bytes)
                    > max_out_bytes.saturating_mul(2)
            {
                return Err(());
            }
            match task {
                JsonTask::OpenObj => push_byte_capped(&mut out, b'{', max_out_bytes)?,
                JsonTask::CloseObj => push_byte_capped(&mut out, b'}', max_out_bytes)?,
                JsonTask::CloseArr => push_byte_capped(&mut out, b']', max_out_bytes)?,
                JsonTask::Comma => push_byte_capped(&mut out, b',', max_out_bytes)?,
                JsonTask::Key(k) => {
                    stack_key_bytes = stack_key_bytes.saturating_sub(k.len());
                    write_json_str_capped(&mut out, &k, max_out_bytes)?;
                    push_byte_capped(&mut out, b':', max_out_bytes)?;
                }
                JsonTask::PlainListTail { list, mut index } => {
                    while index < list.len() {
                        if index > 0 {
                            push_byte_capped(&mut out, b',', max_out_bytes)?;
                        }
                        match write_json_scalar_capped(&mut out, &list[index], max_out_bytes) {
                            Ok(true) => index += 1,
                            Ok(false) => {
                                let child = list[index].clone();
                                let next = index + 1;
                                if next < list.len() {
                                    stack.push(JsonTask::PlainListTail { list, index: next });
                                } else {
                                    stack.push(JsonTask::CloseArr);
                                }
                                stack.push(JsonTask::Plain(child));
                                index = usize::MAX;
                                break;
                            }
                            Err(()) => return Err(()),
                        }
                    }
                    if index != usize::MAX {
                        push_byte_capped(&mut out, b']', max_out_bytes)?;
                    }
                }
                JsonTask::Plain(v) => match write_json_scalar_capped(&mut out, &v, max_out_bytes) {
                    Ok(true) => {}
                    Ok(false) => match v {
                        LoroValue::List(list) => {
                            check_list_fast_budget(list.len(), out.len(), max_out_bytes)?;
                            push_byte_capped(&mut out, b'[', max_out_bytes)?;
                            if list.is_empty() {
                                push_byte_capped(&mut out, b']', max_out_bytes)?;
                                continue;
                            }
                            stack.push(JsonTask::PlainListTail { list, index: 0 });
                        }
                        LoroValue::Map(map) => {
                            push_byte_capped(&mut out, b'{', max_out_bytes)?;
                            if map.is_empty() {
                                push_byte_capped(&mut out, b'}', max_out_bytes)?;
                                continue;
                            }
                            check_keys_fast_budget(
                                map.keys().map(String::as_str),
                                true,
                                out.len(),
                                out.capacity(),
                                stack.len(),
                                stack.capacity(),
                                stack_key_bytes,
                                max_out_bytes,
                            )?;
                            stack.push(JsonTask::CloseObj);
                            let entries: Vec<(&String, &LoroValue)> = map.iter().collect();
                            for (i, (k, child)) in entries.into_iter().enumerate().rev() {
                                if matches!(child, LoroValue::Binary(_))
                                    || matches!(child, LoroValue::Double(f) if !f.is_finite())
                                {
                                    return Err(());
                                }
                                stack.push(JsonTask::Plain(child.clone()));
                                stack_key_bytes = stack_key_bytes.saturating_add(k.len());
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
                JsonTask::SharedKey(_)
                | JsonTask::Container { .. }
                | JsonTask::ContainerListTail { .. }
                | JsonTask::TreeNodes(_) => unreachable!(),
            }
        }
        Ok(())
    })();

    drop(stack);
    if ok.is_ok() {
        if let Ok(json) = String::from_utf8(out) {
            return js_sys::JSON::parse(&json);
        }
    } else {
        drop(out);
    }
    loro_value_to_js_fallback(&value)
}

fn loro_value_to_js_fallback(value: &LoroValue) -> JsResult<JsValue> {
    let empty_containers = FxHashMap::default();
    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    let root = materialize_plain(value, &mut stack);
    drain_populate_tasks(&mut stack, &empty_containers, &mut keys)?;
    Ok(root)
}

/// Convert the document state directly into a JS JSON value without allocating an
/// intermediate whole-document deep `LoroValue` tree. Runs strictly iteratively
/// using a heap worklist so arbitrarily nested documents cannot overflow the stack.
///
/// Fast path: streams UTF-8 JSON into a single buffer and parses it in one
/// `JSON.parse` boundary crossing. Falls back to the JS-object builder whenever
/// a `Binary` value, non-finite floating-point number, or memory-budget cap is
/// encountered.
pub(crate) fn doc_to_json_js_value(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    doc.record_read_access();
    if let Some(json) = try_doc_to_json_string(doc)? {
        return js_sys::JSON::parse(&json);
    }

    doc_to_json_js_value_fallback(doc)
}

/// Convert a single attached container directly into a JS JSON value without
/// materializing an intermediate deep `LoroValue` tree or copying decoded `MapState`
/// key strings.
pub(crate) fn container_to_json_js_value(
    doc: &InnerLoroDoc,
    id: &ContainerID,
) -> JsResult<JsValue> {
    doc.record_read_access();
    if let Some(json) = try_container_to_json_string(doc, id)? {
        return js_sys::JSON::parse(&json);
    }

    container_to_json_js_value_fallback(doc, id)
}

fn collect_containers_into(
    state: &mut DocState,
    mut pending: Vec<(ContainerIdx, ContainerID, Option<ContainerShallowValue>)>,
    containers: &mut FxHashMap<ContainerID, ContainerShallowValue>,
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
        match (&shallow, kind) {
            (ContainerShallowValue::SharedMap(map), ContainerType::Map) => {
                for (k, v) in map.iter() {
                    if let Some(child_kind) =
                        loro_common::parse_mergeable_marker(&id, k.as_str(), v)
                    {
                        let child_cid = ContainerID::new_mergeable(&id, k.as_str(), child_kind);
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
            (ContainerShallowValue::Value(LoroValue::Map(map)), ContainerType::Map) => {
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
            }
            _ => {}
        }
        containers.insert(id, shallow);
    }
    Ok(())
}

struct FallbackSnapshot {
    roots: Vec<(InternalString, ContainerID)>,
    containers: FxHashMap<ContainerID, ContainerShallowValue>,
}

fn collect_doc_fallback_snapshot(doc: &InnerLoroDoc) -> Result<FallbackSnapshot, LoroError> {
    let mut state = doc.app_state().lock();
    let mut visible_roots = state.visible_root_shallow_values_shared()?;
    if visible_roots.is_empty() {
        return Ok(FallbackSnapshot {
            roots: Vec::new(),
            containers: FxHashMap::default(),
        });
    }

    visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    let mut roots = Vec::with_capacity(visible_roots.len());
    let mut containers: FxHashMap<ContainerID, ContainerShallowValue> =
        FxHashMap::with_capacity_and_hasher(visible_roots.len(), Default::default());
    let mut pending = Vec::with_capacity(visible_roots.len());

    for (name, idx, id, shallow) in visible_roots {
        roots.push((name, id.clone()));
        pending.push((idx, id, Some(shallow)));
    }

    collect_containers_into(&mut state, pending, &mut containers)?;
    drop(state);
    Ok(FallbackSnapshot { roots, containers })
}

fn doc_to_json_js_value_fallback(doc: &InnerLoroDoc) -> JsResult<JsValue> {
    // Collect only container-level shallow snapshots while holding `DocState` —
    // decoded `MapState` keys share `InternalString` Arcs and plain `LoroValue`
    // collections stay shared by `Arc` with zero per-scalar duplication — then
    // drop the lock before calling JS `Object.defineProperty` so re-entrant hooks
    // cannot re-lock `DocState` and trap WASM.
    let FallbackSnapshot { roots, containers } = collect_doc_fallback_snapshot(doc)?;

    let root_js: JsValue = Object::new().into();
    if roots.is_empty() {
        return Ok(root_js);
    }

    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    for (name, cid) in &roots {
        let key_js = keys.get_or_insert(name.as_str());
        let child_js = materialize_container(cid, &containers, &mut stack);
        crate::container_tree::define_own_prop(&root_js, &key_js, &child_js)?;
        drain_populate_tasks(&mut stack, &containers, &mut keys)?;
    }
    Ok(root_js)
}

fn container_to_json_js_value_fallback(doc: &InnerLoroDoc, id: &ContainerID) -> JsResult<JsValue> {
    let containers = {
        let mut state = doc.app_state().lock();
        let idx = state.register_container_id(id);
        let mut containers: FxHashMap<ContainerID, ContainerShallowValue> =
            FxHashMap::with_capacity_and_hasher(1, Default::default());
        collect_containers_into(&mut state, vec![(idx, id.clone(), None)], &mut containers)?;
        containers
    };

    let mut stack = Vec::new();
    let mut keys = KeyCache::new();
    let root = materialize_container(id, &containers, &mut stack);
    drain_populate_tasks(&mut stack, &containers, &mut keys)?;
    Ok(root)
}
