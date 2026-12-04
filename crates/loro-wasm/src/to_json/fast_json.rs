use loro_internal::{
    container::idx::ContainerIdx,
    loro_common::{
        self, ContainerID, ContainerType, InternalString, LoroError, LoroListValue, LoroValue,
    },
    ColdMapEntryOffsets, ColdPostcard, ContainerShallowValue, DocState, LoroDoc as InnerLoroDoc,
    PostcardValueHeader,
};

use super::budget::{json_fast_path_byte_cap, BudgetedJsonBuf};

enum JsonStreamErr {
    Fallback,
    Loro(LoroError),
}

impl From<LoroError> for JsonStreamErr {
    fn from(e: LoroError) -> Self {
        JsonStreamErr::Loro(e)
    }
}

struct ColdJsonFrame {
    left: usize,
    is_map: bool,
    first: bool,
}

enum ColdJsonRoot {
    Sequential {
        offset: usize,
        left: usize,
        is_map: bool,
        first: bool,
    },
    Reordered {
        entries: Vec<ColdMapEntryOffsets>,
        index: usize,
    },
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
    ColdPostcard {
        id: ContainerID,
        cold: ColdPostcard,
        root: ColdJsonRoot,
        nested_offset: usize,
        nested_frames: Vec<ColdJsonFrame>,
    },
    Plain(LoroValue),
    /// Cursor over remaining elements of a `LoroValue::List` (O(1) stack per list).
    ListTail {
        list: LoroListValue,
        index: usize,
        resolve_containers: bool,
    },
    TreeNodes(LoroValue),
}

/// Emit a plain (non-root-container) postcard value header into `out`.
/// Returns `Ok(true)` if a non-empty nested collection frame was pushed.
#[inline]
fn write_cold_plain_header(
    header: PostcardValueHeader<'_>,
    out: &mut BudgetedJsonBuf,
    nested_frames: &mut Vec<ColdJsonFrame>,
) -> Result<bool, JsonStreamErr> {
    match header {
        PostcardValueHeader::Null => out
            .extend_bytes(b"null")
            .map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::Bool(true) => out
            .extend_bytes(b"true")
            .map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::Bool(false) => out
            .extend_bytes(b"false")
            .map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::I64(i) => out.write_i64(i).map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::Double(f) => out.write_f64(f).map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::String(s) => out.write_str(s).map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::Binary(_) => return Err(JsonStreamErr::Fallback),
        PostcardValueHeader::Container(child_cid) => out
            .write_str(&child_cid.to_string())
            .map_err(|()| JsonStreamErr::Fallback)?,
        PostcardValueHeader::List(n) => {
            out.check_list(n).map_err(|()| JsonStreamErr::Fallback)?;
            out.push_byte(b'[').map_err(|()| JsonStreamErr::Fallback)?;
            if n == 0 {
                out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
            } else {
                out.check_frames(
                    nested_frames
                        .len()
                        .saturating_mul(std::mem::size_of::<ColdJsonFrame>()),
                )
                .map_err(|()| JsonStreamErr::Fallback)?;
                nested_frames.push(ColdJsonFrame {
                    left: n,
                    is_map: false,
                    first: true,
                });
                return Ok(true);
            }
        }
        PostcardValueHeader::Map(n) => {
            out.check_map_min(n).map_err(|()| JsonStreamErr::Fallback)?;
            out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?;
            if n == 0 {
                out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?;
            } else {
                out.check_frames(
                    nested_frames
                        .len()
                        .saturating_mul(std::mem::size_of::<ColdJsonFrame>()),
                )
                .map_err(|()| JsonStreamErr::Fallback)?;
                nested_frames.push(ColdJsonFrame {
                    left: n,
                    is_map: true,
                    first: true,
                });
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn push_json_map_entries<'a, K: AsRef<str> + 'a>(
    iter: impl ExactSizeIterator<Item = (&'a K, &'a LoroValue)> + Clone,
    container_parent: Option<(&ContainerID, &DocState)>,
    keys_cloned: bool,
    mut make_key: impl FnMut(&K, &mut usize) -> JsonTask,
    stack: &mut Vec<JsonTask>,
    stack_key_bytes: &mut usize,
    out: &mut BudgetedJsonBuf,
) -> Result<(), JsonStreamErr> {
    out.check_keys(
        iter.clone().map(|(k, _)| k.as_ref()),
        keys_cloned,
        stack.len(),
        stack.capacity(),
        std::mem::size_of::<JsonTask>(),
        *stack_key_bytes,
    )
    .map_err(|()| JsonStreamErr::Fallback)?;
    stack.push(JsonTask::CloseObj);
    let entries: Vec<(&'a K, &'a LoroValue)> = iter.collect();
    for (i, (k, v)) in entries.into_iter().enumerate().rev() {
        let key_str = k.as_ref();
        if let Some((parent_id, state)) = container_parent {
            if let Some(child_kind) = loro_common::parse_mergeable_marker(parent_id, key_str, v) {
                let child_cid = ContainerID::new_mergeable(parent_id, key_str, child_kind);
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
        } else {
            if matches!(v, LoroValue::Binary(_))
                || matches!(v, LoroValue::Double(f) if !f.is_finite())
            {
                return Err(JsonStreamErr::Fallback);
            }
            stack.push(JsonTask::Plain(v.clone()));
        }
        stack.push(make_key(k, stack_key_bytes));
        if i > 0 {
            stack.push(JsonTask::Comma);
        }
    }
    Ok(())
}

fn stream_tree_nodes(
    nodes: LoroValue,
    state: &DocState,
    stack: &mut Vec<JsonTask>,
    stack_key_bytes: &mut usize,
    out: &mut BudgetedJsonBuf,
) -> Result<(), JsonStreamErr> {
    let LoroValue::List(list) = nodes else {
        match out.write_scalar(&nodes) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                stack.push(JsonTask::Plain(nodes));
                return Ok(());
            }
            Err(()) => return Err(JsonStreamErr::Fallback),
        }
    };

    out.check_tree(
        list.len(),
        stack.len(),
        stack.capacity(),
        std::mem::size_of::<JsonTask>(),
        *stack_key_bytes,
    )
    .map_err(|()| JsonStreamErr::Fallback)?;

    out.push_byte(b'[').map_err(|()| JsonStreamErr::Fallback)?;
    if list.is_empty() {
        out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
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

fn stream_json_tasks(
    mut state: Option<&mut DocState>,
    stack: &mut Vec<JsonTask>,
    out: &mut BudgetedJsonBuf,
    deep_value_key_order: bool,
) -> Result<(), JsonStreamErr> {
    let mut stack_key_bytes = 0usize;
    while let Some(task) = stack.pop() {
        out.check_worklist(
            stack
                .capacity()
                .saturating_mul(std::mem::size_of::<JsonTask>()),
            stack_key_bytes,
        )
        .map_err(|()| JsonStreamErr::Fallback)?;

        match task {
            JsonTask::OpenObj => out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?,
            JsonTask::CloseObj => out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?,
            JsonTask::CloseArr => out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?,
            JsonTask::Comma => out.push_byte(b',').map_err(|()| JsonStreamErr::Fallback)?,
            JsonTask::Key(k) => {
                stack_key_bytes = stack_key_bytes.saturating_sub(k.len());
                out.write_str(&k).map_err(|()| JsonStreamErr::Fallback)?;
                out.push_byte(b':').map_err(|()| JsonStreamErr::Fallback)?;
            }
            JsonTask::SharedKey(k) => {
                out.write_str(k.as_str())
                    .map_err(|()| JsonStreamErr::Fallback)?;
                out.push_byte(b':').map_err(|()| JsonStreamErr::Fallback)?;
            }
            JsonTask::Container {
                idx,
                id,
                shallow_preloaded,
            } => {
                let state = state
                    .as_deref_mut()
                    .expect("DocState required for Container");
                let kind = id.container_type();
                // Fast zero-clone streaming path for decoded List/MovableList containers
                // (skips allocating temporary Vec<LoroValue>; Map containers always use
                // `try_get_container_shallow_value_shared_ephemeral` so hot, cold, fast,
                // and fallback paths share identical key enumeration order without copying
                // decoded MapState key strings or materializing cold snapshot collections).
                if shallow_preloaded.is_none()
                    && matches!(kind, ContainerType::List | ContainerType::MovableList)
                    && state.has_decoded_container_state(idx)
                {
                    let mark = out.len();
                    out.push_byte(b'[').map_err(|()| JsonStreamErr::Fallback)?;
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
                        if !first && out.push_byte(b',').is_err() {
                            fallback = true;
                            return;
                        }
                        first = false;
                        if out.write_scalar(v).is_err() {
                            fallback = true;
                        }
                    });
                    if fallback {
                        return Err(JsonStreamErr::Fallback);
                    }
                    if !need_worklist {
                        out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
                        continue;
                    }
                    // Fall through to cursor-based ListTail via shallow value.
                    out.truncate(mark);
                }

                let shallow = match shallow_preloaded {
                    Some(v) => v,
                    None => state.try_get_container_shallow_value_shared_ephemeral(idx)?,
                };
                match (shallow, kind) {
                    (
                        ContainerShallowValue::ColdPostcard(cold),
                        ContainerType::Map | ContainerType::List | ContainerType::MovableList,
                    ) => {
                        out.refresh_cap().map_err(|()| JsonStreamErr::Fallback)?;
                        let is_map = cold.is_map();
                        if is_map {
                            out.check_map_min(cold.len())
                                .map_err(|()| JsonStreamErr::Fallback)?;
                        } else {
                            out.check_list(cold.len())
                                .map_err(|()| JsonStreamErr::Fallback)?;
                        }
                        out.push_byte(if is_map { b'{' } else { b'[' })
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        if cold.is_empty() {
                            out.push_byte(if is_map { b'}' } else { b']' })
                                .map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        let root = if deep_value_key_order && is_map {
                            if let Some(entries) = cold.rehash_map_for_deep_value(&id)? {
                                ColdJsonRoot::Reordered { entries, index: 0 }
                            } else {
                                ColdJsonRoot::Sequential {
                                    offset: cold.entries_offset(),
                                    left: cold.len(),
                                    is_map,
                                    first: true,
                                }
                            }
                        } else {
                            ColdJsonRoot::Sequential {
                                offset: cold.entries_offset(),
                                left: cold.len(),
                                is_map,
                                first: true,
                            }
                        };
                        stack.push(JsonTask::ColdPostcard {
                            id,
                            cold,
                            root,
                            nested_offset: 0,
                            nested_frames: Vec::new(),
                        });
                    }
                    (ContainerShallowValue::SharedMap(mut map), ContainerType::Map) => {
                        out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        if deep_value_key_order && map.len() == map.capacity() {
                            let has_child = map.iter().any(|(k, v)| {
                                matches!(v, LoroValue::Container(_))
                                    || loro_common::parse_mergeable_marker(&id, k.as_str(), v)
                                        .is_some()
                            });
                            if has_child {
                                map.reserve(1);
                            }
                        }
                        push_json_map_entries(
                            map.iter(),
                            Some((&id, state)),
                            false,
                            |k, _| JsonTask::SharedKey(k.clone()),
                            stack,
                            &mut stack_key_bytes,
                            out,
                        )?;
                    }
                    (ContainerShallowValue::Value(LoroValue::Map(mut map)), ContainerType::Map) => {
                        out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        if deep_value_key_order && map.len() == map.capacity() {
                            let has_child = map.iter().any(|(k, v)| {
                                matches!(v, LoroValue::Container(_))
                                    || loro_common::parse_mergeable_marker(&id, k, v).is_some()
                            });
                            if has_child {
                                map.make_mut().reserve(1);
                            }
                        }
                        push_json_map_entries(
                            map.iter(),
                            Some((&id, state)),
                            true,
                            |k, key_bytes| {
                                *key_bytes = key_bytes.saturating_add(k.len());
                                JsonTask::Key(k.clone())
                            },
                            stack,
                            &mut stack_key_bytes,
                            out,
                        )?;
                    }
                    (
                        ContainerShallowValue::Value(LoroValue::List(list)),
                        ContainerType::List | ContainerType::MovableList,
                    ) => {
                        out.check_list(list.len())
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        out.push_byte(b'[').map_err(|()| JsonStreamErr::Fallback)?;
                        if list.is_empty() {
                            out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        stack.push(JsonTask::ListTail {
                            list,
                            index: 0,
                            resolve_containers: true,
                        });
                    }
                    (ContainerShallowValue::Value(nodes), ContainerType::Tree) => {
                        stream_tree_nodes(nodes, state, stack, &mut stack_key_bytes, out)?;
                    }
                    (ContainerShallowValue::Value(value), _) => match out.write_scalar(&value) {
                        Ok(true) => {}
                        Ok(false) => stack.push(JsonTask::Plain(value)),
                        Err(()) => return Err(JsonStreamErr::Fallback),
                    },
                    (ContainerShallowValue::SharedMap(_), _)
                    | (ContainerShallowValue::ColdPostcard(_), _) => {
                        unreachable!(
                            "SharedMap/ColdPostcard only produced for matching container types"
                        )
                    }
                }
            }
            JsonTask::ColdPostcard {
                id,
                cold,
                mut root,
                mut nested_offset,
                mut nested_frames,
            } => {
                let state = state
                    .as_deref()
                    .expect("DocState required for ColdPostcard");
                let mut paused_child: Option<(ContainerIdx, ContainerID)> = None;
                loop {
                    if !nested_frames.is_empty() {
                        let mut cursor = cold.cursor_at(nested_offset);
                        while let Some(top) = nested_frames.last_mut() {
                            if top.left == 0 {
                                let close = if top.is_map { b'}' } else { b']' };
                                out.push_byte(close).map_err(|()| JsonStreamErr::Fallback)?;
                                nested_frames.pop();
                                continue;
                            }
                            if !top.first {
                                out.push_byte(b',').map_err(|()| JsonStreamErr::Fallback)?;
                            }
                            top.first = false;
                            top.left -= 1;
                            if top.is_map {
                                let k = cursor.read_str()?;
                                out.write_str(k).map_err(|()| JsonStreamErr::Fallback)?;
                                out.push_byte(b':').map_err(|()| JsonStreamErr::Fallback)?;
                            }
                            let header = cursor.read_value_header()?;
                            write_cold_plain_header(header, out, &mut nested_frames)?;
                        }
                        nested_offset = cold.offset_of(&cursor);
                        if let ColdJsonRoot::Sequential { offset, .. } = &mut root {
                            *offset = nested_offset;
                        }
                    }

                    let (is_map, map_key, mut cursor) = match &mut root {
                        ColdJsonRoot::Sequential {
                            offset,
                            left,
                            is_map,
                            first,
                        } => {
                            if *left == 0 {
                                let close = if *is_map { b'}' } else { b']' };
                                out.push_byte(close).map_err(|()| JsonStreamErr::Fallback)?;
                                break;
                            }
                            if !*first {
                                out.push_byte(b',').map_err(|()| JsonStreamErr::Fallback)?;
                            }
                            *first = false;
                            *left -= 1;
                            let mut cursor = cold.cursor_at(*offset);
                            let key = if *is_map {
                                let k = cursor.read_str()?;
                                out.write_str(k).map_err(|()| JsonStreamErr::Fallback)?;
                                out.push_byte(b':').map_err(|()| JsonStreamErr::Fallback)?;
                                Some(k)
                            } else {
                                None
                            };
                            (*is_map, key, cursor)
                        }
                        ColdJsonRoot::Reordered { entries, index } => {
                            if *index >= entries.len() {
                                out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?;
                                break;
                            }
                            if *index > 0 {
                                out.push_byte(b',').map_err(|()| JsonStreamErr::Fallback)?;
                            }
                            let (ks, ke, vo) = entries[*index];
                            *index += 1;
                            let k = cold.str_at(ks, ke)?;
                            out.write_str(k).map_err(|()| JsonStreamErr::Fallback)?;
                            out.push_byte(b':').map_err(|()| JsonStreamErr::Fallback)?;
                            (true, Some(k), cold.cursor_at(vo))
                        }
                    };

                    let header = cursor.read_value_header()?;
                    let after_header_offset = cold.offset_of(&cursor);
                    if let ColdJsonRoot::Sequential { offset, .. } = &mut root {
                        *offset = after_header_offset;
                    }
                    match header {
                        PostcardValueHeader::Binary(bin) => {
                            if is_map {
                                if let Some(k) = map_key {
                                    if let Some(child_kind) =
                                        loro_common::parse_mergeable_marker_bytes(&id, k, bin)
                                    {
                                        let child_cid =
                                            ContainerID::new_mergeable(&id, k, child_kind);
                                        let child_idx = state.register_container_id(&child_cid);
                                        paused_child = Some((child_idx, child_cid));
                                        break;
                                    }
                                }
                            }
                            return Err(JsonStreamErr::Fallback);
                        }
                        PostcardValueHeader::Container(child_cid) => {
                            let child_idx = state.register_container_id(&child_cid);
                            paused_child = Some((child_idx, child_cid));
                            break;
                        }
                        other => {
                            if write_cold_plain_header(other, out, &mut nested_frames)? {
                                nested_offset = after_header_offset;
                            }
                        }
                    }
                }
                if let Some((child_idx, child_cid)) = paused_child {
                    stack.push(JsonTask::ColdPostcard {
                        id,
                        cold,
                        root,
                        nested_offset,
                        nested_frames,
                    });
                    stack.push(JsonTask::Container {
                        idx: child_idx,
                        id: child_cid,
                        shallow_preloaded: None,
                    });
                }
            }
            JsonTask::ListTail {
                list,
                mut index,
                resolve_containers,
            } => {
                while index < list.len() {
                    if index > 0 {
                        out.push_byte(b',').map_err(|()| JsonStreamErr::Fallback)?;
                    }
                    let v = &list[index];
                    if resolve_containers {
                        if let LoroValue::Container(child_cid) = v {
                            let child_idx =
                                state.as_deref().unwrap().register_container_id(child_cid);
                            let child_id = child_cid.clone();
                            let next = index + 1;
                            if next < list.len() {
                                stack.push(JsonTask::ListTail {
                                    list,
                                    index: next,
                                    resolve_containers: true,
                                });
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
                    }
                    match out.write_scalar(v) {
                        Ok(true) => index += 1,
                        Ok(false) => {
                            let child = v.clone();
                            let next = index + 1;
                            if next < list.len() {
                                stack.push(JsonTask::ListTail {
                                    list,
                                    index: next,
                                    resolve_containers,
                                });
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
                    out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
                }
            }
            JsonTask::Plain(value) => match out.write_scalar(&value) {
                Ok(true) => {}
                Ok(false) => match value {
                    LoroValue::List(list) => {
                        out.check_list(list.len())
                            .map_err(|()| JsonStreamErr::Fallback)?;
                        out.push_byte(b'[').map_err(|()| JsonStreamErr::Fallback)?;
                        if list.is_empty() {
                            out.push_byte(b']').map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        stack.push(JsonTask::ListTail {
                            list,
                            index: 0,
                            resolve_containers: false,
                        });
                    }
                    LoroValue::Map(map) => {
                        out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?;
                        if map.is_empty() {
                            out.push_byte(b'}').map_err(|()| JsonStreamErr::Fallback)?;
                            continue;
                        }
                        push_json_map_entries(
                            map.iter(),
                            None,
                            true,
                            |k, key_bytes| {
                                *key_bytes = key_bytes.saturating_add(k.len());
                                JsonTask::Key(k.clone())
                            },
                            stack,
                            &mut stack_key_bytes,
                            out,
                        )?;
                    }
                    _ => unreachable!("scalars already handled above"),
                },
                Err(()) => return Err(JsonStreamErr::Fallback),
            },
            JsonTask::TreeNodes(nodes) => {
                let state = state.as_deref().expect("DocState required for TreeNodes");
                stream_tree_nodes(nodes, state, stack, &mut stack_key_bytes, out)?;
            }
        }
    }
    Ok(())
}

fn run_json_fast_path(
    mut state: Option<&mut DocState>,
    deep_value_key_order: bool,
    seed: impl FnOnce(
        Option<&mut DocState>,
        &mut BudgetedJsonBuf,
        &mut Vec<JsonTask>,
    ) -> Result<Option<String>, JsonStreamErr>,
) -> Result<Option<String>, LoroError> {
    let max_out_bytes = json_fast_path_byte_cap();
    if max_out_bytes < 256 {
        return Ok(None);
    }

    let mut out = BudgetedJsonBuf::new(256, max_out_bytes);
    let mut stack = Vec::with_capacity(16);
    if let Some(early) = match seed(state.as_deref_mut(), &mut out, &mut stack) {
        Ok(early) => early,
        Err(JsonStreamErr::Fallback) => return Ok(None),
        Err(JsonStreamErr::Loro(e)) => return Err(e),
    } {
        return Ok(Some(early));
    }

    let res = stream_json_tasks(state, &mut stack, &mut out, deep_value_key_order);
    drop(stack);
    match res {
        Ok(()) => Ok(Some(out.into_string()?)),
        Err(JsonStreamErr::Fallback) => Ok(None),
        Err(JsonStreamErr::Loro(e)) => Err(e),
    }
}

pub(super) fn try_doc_to_json_string(doc: &InnerLoroDoc) -> Result<Option<String>, LoroError> {
    let mut state = doc.app_state().lock();
    run_json_fast_path(Some(&mut state), false, |state, out, stack| {
        let state = state.unwrap();
        let mut visible_roots = state.visible_root_containers()?;
        if visible_roots.is_empty() {
            return Ok(Some("{}".to_string()));
        }
        out.push_byte(b'{').map_err(|()| JsonStreamErr::Fallback)?;
        out.check_keys(
            visible_roots.iter().map(|r| r.0.as_str()),
            false,
            1,
            0,
            std::mem::size_of::<JsonTask>(),
            0,
        )
        .map_err(|()| JsonStreamErr::Fallback)?;
        visible_roots.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

        stack.reserve(visible_roots.len() * 3 + 4);
        stack.push(JsonTask::CloseObj);
        for (i, (name, idx, id, shallow)) in visible_roots.into_iter().enumerate().rev() {
            stack.push(JsonTask::Container {
                idx,
                id,
                shallow_preloaded: shallow,
            });
            stack.push(JsonTask::SharedKey(name));
            if i > 0 {
                stack.push(JsonTask::Comma);
            }
        }
        Ok(None)
    })
}

pub(super) fn try_container_to_json_string(
    doc: &InnerLoroDoc,
    id: &ContainerID,
) -> Result<Option<String>, LoroError> {
    let mut state = doc.app_state().lock();
    run_json_fast_path(Some(&mut state), true, |state, _out, stack| {
        let idx = state.unwrap().register_container_id(id);
        stack.push(JsonTask::Container {
            idx,
            id: id.clone(),
            shallow_preloaded: None,
        });
        Ok(None)
    })
}

pub(super) fn try_plain_value_to_json_string(value: &LoroValue) -> Option<String> {
    run_json_fast_path(None, false, |_state, _out, stack| {
        stack.push(JsonTask::Plain(value.clone()));
        Ok(None)
    })
    .ok()
    .flatten()
}
