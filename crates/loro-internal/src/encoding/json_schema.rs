use super::outdated_encode_reordered::ValueRegister;
use crate::{
    arena::SharedArena,
    change::{Change, ChangeRef},
    container::{
        list::list_op::{DeleteSpan, DeleteSpanWithId, InnerListOp},
        map::MapSet,
        richtext::TextStyleInfoFlag,
        tree::tree_op::TreeOp,
    },
    op::{FutureInnerContent, InnerContent, Op, ValueSlice},
    oplog::BlockChangeRef,
    version::Frontiers,
    OpLog, VersionVector,
};
use either::Either;
use json::{JsonChange, JsonOpContent, JsonSchema};
use loro_common::{
    ContainerID, ContainerType, Counter, HasCounterSpan, HasId, IdLp, IdSpan, LoroError,
    LoroResult, LoroValue, PeerID, TreeID, ID,
};
use rle::{HasLength, RleVec, Sliceable};
use std::sync::Arc;

const SCHEMA_VERSION: u8 = 1;

fn refine_vv(vv: &VersionVector, oplog: &OpLog) -> VersionVector {
    let mut refined = VersionVector::new();
    for (&peer, &counter) in vv.iter() {
        if counter <= 0 {
            continue;
        }
        let end = oplog.vv().get(&peer).copied().unwrap_or(0);
        if end <= counter {
            refined.insert(peer, end);
        } else {
            refined.insert(peer, counter);
        }
    }
    refined
}

pub(crate) fn try_export_json<'a, 'c: 'a>(
    oplog: &'c OpLog,
    start_vv: &VersionVector,
    end_vv: &VersionVector,
    with_peer_compression: bool,
) -> LoroResult<JsonSchema> {
    let actual_start_vv = refine_vv(start_vv, oplog);
    let actual_end_vv = refine_vv(end_vv, oplog);

    let frontiers = oplog.dag.try_vv_to_frontiers(&actual_start_vv)?;

    let diff_changes = init_encode(oplog, &actual_start_vv, &actual_end_vv);
    // Legacy iteration records a bad block and skips it. Do not return that gap.
    oplog.check_history_parsable()?;
    let (changes, peers) = if with_peer_compression {
        let mut peer_register = ValueRegister::<PeerID>::new();
        let changes = encode_changes(&diff_changes, &oplog.arena, Some(&mut peer_register));
        (changes, Some(peer_register.unwrap_vec()))
    } else {
        (encode_changes(&diff_changes, &oplog.arena, None), None)
    };
    Ok(JsonSchema {
        changes,
        schema_version: SCHEMA_VERSION,
        peers,
        start_version: frontiers,
    })
}

pub(crate) fn export_json_in_id_span(oplog: &OpLog, mut id_span: IdSpan) -> Vec<json::JsonChange> {
    id_span.normalize_();
    if id_span.counter.end <= 0 {
        return vec![];
    }
    id_span.counter.start = id_span.counter.start.max(0);
    id_span.counter.end = id_span.counter.end.max(0);

    let end = oplog.vv().get(&id_span.peer).copied().unwrap_or(0);
    if id_span.counter.start >= end {
        return vec![];
    }

    id_span.counter.end = id_span.counter.end.min(end);
    let mut diff_changes: Vec<Either<BlockChangeRef, Change>> = Vec::new();
    while id_span.counter.start < id_span.counter.end {
        let Some(change) = oplog.get_change_at(id_span.id_start()) else {
            break;
        };
        let ctr_end = change.ctr_end();
        if change.id.counter >= id_span.counter.start && change.ctr_end() <= id_span.counter.end {
            diff_changes.push(Either::Left(change));
        } else {
            let start = if change.id.counter < id_span.counter.start {
                (id_span.counter.start - change.id.counter) as usize
            } else {
                0
            };

            let end = if change.ctr_end() > id_span.counter.end {
                (id_span.counter.end - change.id.counter) as usize
            } else {
                change.atom_len()
            };

            diff_changes.push(Either::Right(change.slice(start, end)));
        }

        id_span.counter.start = ctr_end;
    }

    encode_changes(&diff_changes, &oplog.arena, None)
}

pub(crate) fn decode_json_changes(
    json: JsonSchema,
    arena: &SharedArena,
) -> LoroResult<Vec<Change>> {
    decode_changes(json, arena)
}

fn init_encode<'s, 'a: 's>(
    oplog: &'a OpLog,
    start_vv: &VersionVector,
    end_vv: &VersionVector,
) -> Vec<Either<BlockChangeRef, Change>> {
    let mut diff_changes: Vec<Either<BlockChangeRef, Change>> = Vec::new();
    for change in oplog.iter_changes_peer_by_peer(start_vv, end_vv) {
        let start_cnt = start_vv.get(&change.id.peer).copied().unwrap_or(0);
        let end_cnt = end_vv.get(&change.id.peer).copied().unwrap_or(0);
        if change.id.counter < start_cnt {
            if change.ctr_end() <= start_cnt {
                continue;
            }

            let offset = start_cnt - change.id.counter;
            let to = change
                .atom_len()
                .min((end_cnt - change.id.counter) as usize);
            diff_changes.push(Either::Right(change.slice(offset as usize, to)));
        } else if change.id.counter + change.atom_len() as i32 > end_cnt {
            let len = end_cnt - change.id.counter;
            diff_changes.push(Either::Right(change.slice(0, len as usize)));
        } else {
            diff_changes.push(Either::Left(change));
        }
    }
    loro_common::compact_sort::sort_by_key(&mut diff_changes, |x| match x {
        Either::Left(c) => c.lamport,
        Either::Right(c) => c.lamport,
    });
    diff_changes
}

trait PeerMapper {
    type Error;

    fn map_peer(&mut self, peer: PeerID) -> Result<PeerID, Self::Error>;

    fn map_id(&mut self, id: ID) -> Result<ID, Self::Error> {
        Ok(ID::new(self.map_peer(id.peer)?, id.counter))
    }

    fn map_idlp(&mut self, idlp: IdLp) -> Result<IdLp, Self::Error> {
        Ok(IdLp {
            peer: self.map_peer(idlp.peer)?,
            lamport: idlp.lamport,
        })
    }

    fn map_tree_id(&mut self, tree: TreeID) -> Result<TreeID, Self::Error> {
        Ok(TreeID {
            peer: self.map_peer(tree.peer)?,
            counter: tree.counter,
        })
    }

    fn map_container_id(&mut self, container: ContainerID) -> Result<ContainerID, Self::Error> {
        match container {
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => Ok(ContainerID::Normal {
                peer: self.map_peer(peer)?,
                counter,
                container_type,
            }),
            r => Ok(r),
        }
    }

    fn map_value(&mut self, value: &LoroValue) -> Result<LoroValue, Self::Error> {
        if let LoroValue::Container(id) = value {
            if id.is_normal() {
                return Ok(LoroValue::Container(self.map_container_id(id.clone())?));
            }
        }
        Ok(value.clone())
    }

    fn map_value_in_place(&mut self, value: &mut LoroValue) -> Result<(), Self::Error> {
        if let LoroValue::Container(id) = value {
            if id.is_normal() {
                *id = self.map_container_id(id.clone())?;
            }
        }
        Ok(())
    }
}

impl PeerMapper for Option<&mut ValueRegister<PeerID>> {
    type Error = std::convert::Infallible;

    fn map_peer(&mut self, peer: PeerID) -> Result<PeerID, Self::Error> {
        Ok(match self {
            Some(peer_register) => peer_register.register(&peer) as PeerID,
            None => peer,
        })
    }
}

impl PeerMapper for &Option<Vec<PeerID>> {
    type Error = LoroError;

    fn map_peer(&mut self, peer: PeerID) -> LoroResult<PeerID> {
        get_peer_from_peers(self, peer)
    }
}

fn encode_list_values(
    slice: &ValueSlice,
    peer_register: &mut Option<&mut ValueRegister<PeerID>>,
) -> Vec<LoroValue> {
    slice
        .as_slice()
        .iter()
        .map(|v| peer_register.map_value(v).unwrap())
        .collect()
}

pub(crate) fn get_peer_from_peers(peers: &Option<Vec<PeerID>>, peer: PeerID) -> LoroResult<PeerID> {
    match peers {
        Some(peers) => peers.get(peer as usize).copied().ok_or_else(|| {
            LoroError::DecodeError("peer index out of range in compressed peer table".into())
        }),
        None => Ok(peer),
    }
}
pub(crate) fn encode_change_to_json(change: ChangeRef<'_>, arena: &SharedArena) -> JsonSchema {
    let f = change.deps.clone();
    let changes = vec![encode_change(change, arena, None)];
    JsonSchema {
        changes,
        schema_version: SCHEMA_VERSION,
        peers: None,
        start_version: f,
    }
}

fn encode_changes(
    diff_changes: &[Either<BlockChangeRef, Change>],
    arena: &SharedArena,
    mut peer_register: Option<&mut ValueRegister<PeerID>>,
) -> Vec<json::JsonChange> {
    let mut changes = Vec::with_capacity(diff_changes.len());
    for change in diff_changes.iter() {
        let change: &Change = match change {
            Either::Left(c) => c,
            Either::Right(c) => c,
        };
        let c = encode_change(
            ChangeRef::from_change(change),
            arena,
            peer_register.as_deref_mut(),
        );
        changes.push(c);
    }
    changes
}

pub(crate) fn encode_change(
    change: ChangeRef<'_, Op>,
    arena: &SharedArena,
    mut peer_register: Option<&mut ValueRegister<PeerID>>,
) -> JsonChange {
    let mut ops = Vec::with_capacity(change.ops.len());
    for Op {
        counter,
        container,
        content,
    } in change.ops.iter()
    {
        let container = peer_register
            .map_container_id(arena.get_container_id(*container).unwrap())
            .unwrap();
        let op = match container.container_type() {
            ContainerType::List => match content {
                InnerContent::List(list) => JsonOpContent::List(match list {
                    InnerListOp::Insert { slice, pos } => json::ListOp::Insert {
                        pos: *pos,
                        value: encode_list_values(slice, &mut peer_register),
                    },
                    InnerListOp::Delete(span) => json::ListOp::Delete {
                        pos: span.pos,
                        len: span.signed_len,
                        start_id: peer_register.map_id(span.id_start).unwrap(),
                    },
                    _ => unreachable!(),
                }),
                _ => unreachable!(),
            },
            ContainerType::MovableList => match content {
                InnerContent::List(list) => JsonOpContent::MovableList(match list {
                    InnerListOp::Insert { slice, pos } => json::MovableListOp::Insert {
                        pos: *pos,
                        value: encode_list_values(slice, &mut peer_register),
                    },
                    InnerListOp::Delete(span) => json::MovableListOp::Delete {
                        pos: span.pos,
                        len: span.signed_len,
                        start_id: peer_register.map_id(span.id_start).unwrap(),
                    },
                    InnerListOp::Move {
                        from,
                        elem_id: from_id,
                        to,
                    } => json::MovableListOp::Move {
                        from: *from,
                        to: *to,
                        elem_id: peer_register.map_idlp(*from_id).unwrap(),
                    },
                    InnerListOp::Set(set) => json::MovableListOp::Set {
                        elem_id: peer_register.map_idlp(set.elem_id).unwrap(),
                        value: peer_register.map_value(&set.value).unwrap(),
                    },
                    _ => unreachable!(),
                }),
                _ => unreachable!(),
            },
            ContainerType::Text => match content {
                InnerContent::List(list) => JsonOpContent::Text(match list {
                    InnerListOp::InsertText {
                        slice,
                        unicode_len: _,
                        pos,
                    } => {
                        let text = String::from_utf8(slice.as_bytes().to_vec()).unwrap();
                        json::TextOp::Insert { pos: *pos, text }
                    }
                    InnerListOp::Delete(span) => json::TextOp::Delete {
                        pos: span.pos,
                        len: span.signed_len,
                        start_id: peer_register.map_id(span.id_start).unwrap(),
                    },
                    InnerListOp::StyleStart(style) => json::TextOp::Mark {
                        start: style.start,
                        end: style.end,
                        style_key: style.key.to_string(),
                        style_value: style.value.clone(),
                        info: style.info.to_byte(),
                    },
                    InnerListOp::StyleEnd => json::TextOp::MarkEnd,
                    _ => unreachable!(),
                }),
                _ => unreachable!(),
            },
            ContainerType::Map => match content {
                InnerContent::Map(map) => JsonOpContent::Map(match &map.value {
                    Some(v) => json::MapOp::Insert {
                        key: map.key.to_string(),
                        value: peer_register.map_value(v).unwrap(),
                    },
                    None => json::MapOp::Delete {
                        key: map.key.to_string(),
                    },
                }),
                _ => unreachable!(),
            },
            ContainerType::Tree => match content {
                InnerContent::Tree(op) => JsonOpContent::Tree(match &**op {
                    TreeOp::Create {
                        target,
                        parent,
                        position,
                    }
                    | TreeOp::Move {
                        target,
                        parent,
                        position,
                    } => {
                        let target = peer_register.map_tree_id(*target).unwrap();
                        let parent = parent.map(|p| peer_register.map_tree_id(p).unwrap());
                        let fractional_index = position.clone();
                        if matches!(&**op, TreeOp::Create { .. }) {
                            json::TreeOp::Create {
                                target,
                                parent,
                                fractional_index,
                            }
                        } else {
                            json::TreeOp::Move {
                                target,
                                parent,
                                fractional_index,
                            }
                        }
                    }
                    TreeOp::Delete { target } => json::TreeOp::Delete {
                        target: peer_register.map_tree_id(*target).unwrap(),
                    },
                }),
                _ => unreachable!(),
            },
            ContainerType::Unknown(_) => {
                let InnerContent::Future(FutureInnerContent::Unknown { prop, value }) = content
                else {
                    unreachable!();
                };
                JsonOpContent::Future(json::FutureOpWrapper {
                    prop: *prop,
                    value: json::FutureOp::Unknown((**value).clone()),
                })
            }
            #[cfg(feature = "counter")]
            ContainerType::Counter => {
                let InnerContent::Future(f) = content else {
                    unreachable!()
                };
                match f {
                    FutureInnerContent::Counter(x) => {
                        JsonOpContent::Future(json::FutureOpWrapper {
                            prop: 0,
                            value: json::FutureOp::Counter(super::OwnedValue::F64(*x)),
                        })
                    }
                    _ => unreachable!(),
                }
            }
        };
        ops.push(json::JsonOp {
            counter: *counter,
            container,
            content: op,
        });
    }
    let mut deps: Vec<ID> = change.deps.iter().collect();
    // Make sure the order is deterministic
    loro_common::compact_sort::sort(&mut deps);
    json::JsonChange {
        id: peer_register.map_id(*change.id).unwrap(),
        ops,
        deps: deps
            .into_iter()
            .map(|id| peer_register.map_id(id).unwrap())
            .collect(),
        lamport: *change.lamport,
        timestamp: *change.timestamp,
        msg: change.commit_msg.as_deref().map(|x| x.to_string()),
    }
}

fn decode_changes(json: JsonSchema, arena: &SharedArena) -> LoroResult<Vec<Change>> {
    let JsonSchema {
        schema_version,
        start_version,
        peers,
        changes,
    } = json;
    if schema_version != SCHEMA_VERSION {
        return Err(LoroError::DecodeError(
            format!(
                "unsupported json schema version: expected {SCHEMA_VERSION}, got {schema_version}"
            )
            .into_boxed_str(),
        ));
    }
    validate_json_frontiers(&start_version)?;

    let mut peer_map = &peers;
    let mut ans = Vec::with_capacity(changes.len());
    for json::JsonChange {
        id,
        timestamp,
        deps,
        lamport,
        msg,
        ops: json_ops,
    } in changes
    {
        let id = peer_map.map_id(id)?;
        validate_json_id_counter(id, "change id")?;
        let mut ops: RleVec<[Op; 1]> = RleVec::new();
        let mut expected_counter = id.counter;
        if json_ops.is_empty() {
            return Err(LoroError::DecodeError(
                "invalid json change: change must contain at least one op".into(),
            ));
        }

        for op in json_ops {
            let next_counter = validate_json_op_step(expected_counter, &op).map_err(|msg| {
                LoroError::DecodeError(format!("invalid json op counter: {msg}").into_boxed_str())
            })?;
            let op = decode_op(op, arena, peer_map)?;
            validate_json_op_created_container_ids(id.peer, &op)?;
            ops.push(op);
            expected_counter = next_counter;
        }

        let deps = deps
            .into_iter()
            .map(|id| peer_map.map_id(id))
            .collect::<LoroResult<Vec<_>>>()?;
        for dep in &deps {
            validate_json_id_counter(*dep, "dependency id")?;
        }

        let change = Change {
            id,
            timestamp,
            deps: Frontiers::from_iter(deps),
            lamport,
            ops,
            commit_msg: msg.map(|x| x.into()),
        };
        ans.push(change);
    }
    Ok(ans)
}

fn validate_non_negative_counter(counter: Counter, name: &str) -> LoroResult<()> {
    if counter < 0 {
        return Err(LoroError::DecodeError(
            format!("invalid json counter: {name} counter must be non-negative").into_boxed_str(),
        ));
    }

    Ok(())
}

fn validate_json_frontiers(frontiers: &Frontiers) -> LoroResult<()> {
    for id in frontiers.iter() {
        validate_non_negative_counter(id.counter, "start version id")?;
    }

    Ok(())
}

fn validate_json_id_counter(id: ID, name: &str) -> LoroResult<()> {
    validate_non_negative_counter(id.counter, name)
}

fn validate_json_container_id_counter(id: &ContainerID, name: &str) -> LoroResult<()> {
    if let ContainerID::Normal { counter, .. } = id {
        validate_non_negative_counter(*counter, name)?;
    }

    Ok(())
}

fn checked_json_op_len(op: &json::JsonOp) -> Result<Counter, &'static str> {
    let op_len = op.content.op_len();
    if op_len == 0 {
        return Err("op length must be greater than zero");
    }
    Counter::try_from(op_len).map_err(|_| "op length is too large")
}

fn validate_json_op_step(
    expected_counter: Counter,
    op: &json::JsonOp,
) -> Result<Counter, &'static str> {
    if expected_counter < 0 || op.counter < 0 {
        return Err("op counters must be non-negative");
    }
    let op_len = checked_json_op_len(op)?;
    if op.counter != expected_counter {
        return Err("op counters must be contiguous with the change id");
    }
    expected_counter
        .checked_add(op_len)
        .ok_or("op counter overflow")
}

fn validate_json_op_created_container_ids(peer: PeerID, op: &Op) -> LoroResult<()> {
    match &op.content {
        InnerContent::List(list) => match list {
            InnerListOp::Insert { slice, .. } => {
                for (offset, value) in slice.as_slice().iter().enumerate() {
                    let LoroValue::Container(id) = value else {
                        validate_json_value_has_no_container_refs(value)?;
                        continue;
                    };
                    let offset = Counter::try_from(offset).map_err(|_| {
                        LoroError::DecodeError(
                            "invalid json container id: list offset is too large".into(),
                        )
                    })?;
                    let counter = op.counter.checked_add(offset).ok_or_else(|| {
                        LoroError::DecodeError("invalid json container id: counter overflow".into())
                    })?;
                    validate_json_created_container_id(id, ID::new(peer, counter))?;
                }
            }
            InnerListOp::Set(set) => {
                if let LoroValue::Container(id) = &set.value {
                    validate_json_created_container_id(id, ID::new(peer, op.counter))?;
                } else {
                    validate_json_value_has_no_container_refs(&set.value)?;
                }
            }
            InnerListOp::Move { .. }
            | InnerListOp::InsertText { .. }
            | InnerListOp::Delete(_)
            | InnerListOp::StyleEnd => {}
            InnerListOp::StyleStart(style) => {
                validate_json_value_has_no_container_refs(&style.value)?;
            }
        },
        InnerContent::Map(map) => {
            if let Some(value) = &map.value {
                if let LoroValue::Container(id) = value {
                    validate_json_created_container_id(id, ID::new(peer, op.counter))?;
                } else {
                    validate_json_value_has_no_container_refs(value)?;
                }
            }
        }
        InnerContent::Tree(tree) => {
            if let TreeOp::Create { target, .. } = tree.as_ref() {
                validate_json_tree_create_target(target, ID::new(peer, op.counter))?;
            }
        }
        InnerContent::Future(_) => {}
    }

    Ok(())
}

fn validate_json_value_has_no_container_refs(value: &LoroValue) -> LoroResult<()> {
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            LoroValue::Container(_) => {
                return Err(LoroError::DecodeError(
                    "invalid json container id: container values must not be nested".into(),
                ));
            }
            LoroValue::List(list) => {
                stack.extend(list.iter());
            }
            LoroValue::Map(map) => {
                stack.extend(map.values());
            }
            LoroValue::Null
            | LoroValue::Bool(_)
            | LoroValue::Double(_)
            | LoroValue::I64(_)
            | LoroValue::Binary(_)
            | LoroValue::String(_) => {}
        }
    }

    Ok(())
}

fn validate_json_created_container_id(id: &ContainerID, expected_id: ID) -> LoroResult<()> {
    let ContainerID::Normal { peer, counter, .. } = id else {
        return Err(LoroError::DecodeError(
            "invalid json container id: created child containers must be normal".into(),
        ));
    };

    if *peer != expected_id.peer || *counter != expected_id.counter {
        return Err(LoroError::DecodeError(
            "invalid json container id: created child container id must match the op id".into(),
        ));
    }

    Ok(())
}

fn validate_json_tree_create_target(target: &TreeID, expected_id: ID) -> LoroResult<()> {
    if target.peer != expected_id.peer || target.counter != expected_id.counter {
        return Err(LoroError::DecodeError(
            "invalid json tree target: tree create target must match the op id".into(),
        ));
    }

    Ok(())
}

fn decode_list_insert_op(
    pos: u32,
    mut values: Vec<LoroValue>,
    mut peers: &Option<Vec<PeerID>>,
) -> LoroResult<InnerContent> {
    for v in values.iter_mut() {
        peers.map_value_in_place(v)?;
    }
    Ok(InnerContent::List(InnerListOp::Insert {
        slice: ValueSlice::new(values),
        pos,
    }))
}

fn decode_delete_op(
    pos: i32,
    len: i32,
    start_id: ID,
    mut peers: &Option<Vec<PeerID>>,
    name: &str,
) -> LoroResult<InnerContent> {
    let id_start = peers.map_id(start_id)?;
    validate_non_negative_counter(id_start.counter, name)?;
    Ok(InnerContent::List(InnerListOp::Delete(
        DeleteSpanWithId {
            id_start,
            span: DeleteSpan {
                pos: pos as isize,
                signed_len: len as isize,
            },
        }
        .into(),
    )))
}

fn decode_tree_target_and_parent(
    target: TreeID,
    parent: Option<TreeID>,
    mut peers: &Option<Vec<PeerID>>,
    target_name: &str,
    parent_name: &str,
) -> LoroResult<(TreeID, Option<TreeID>)> {
    let target = peers.map_tree_id(target)?;
    validate_non_negative_counter(target.counter, target_name)?;
    let parent = match parent {
        Some(p) => {
            let parent = peers.map_tree_id(p)?;
            validate_non_negative_counter(parent.counter, parent_name)?;
            Some(parent)
        }
        None => None,
    };
    Ok((target, parent))
}

fn decode_op(
    op: json::JsonOp,
    arena: &SharedArena,
    mut peers: &Option<Vec<PeerID>>,
) -> LoroResult<Op> {
    let json::JsonOp {
        counter,
        container,
        content,
    } = op;
    let container = peers.map_container_id(container)?;
    validate_json_container_id_counter(&container, "op container")?;
    let idx = arena.register_container(&container);
    let content = match container.container_type() {
        ContainerType::Text => match content {
            JsonOpContent::Text(text) => match text {
                json::TextOp::Insert { pos, text } => {
                    let (slice, result) = arena.alloc_str_with_slice(&text);
                    InnerContent::List(InnerListOp::InsertText {
                        slice,
                        unicode_len: (result.end - result.start) as u32,
                        pos,
                    })
                }
                json::TextOp::Delete { pos, len, start_id } => {
                    decode_delete_op(pos, len, start_id, peers, "text delete start id")?
                }
                json::TextOp::Mark {
                    start,
                    end,
                    style_key,
                    style_value,
                    info,
                } => InnerContent::List(InnerListOp::new_style_start(
                    start,
                    end,
                    style_key.into(),
                    style_value,
                    TextStyleInfoFlag::from_byte(info),
                )),
                json::TextOp::MarkEnd => InnerContent::List(InnerListOp::StyleEnd),
            },
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for text container".into(),
                ))
            }
        },
        ContainerType::List => match content {
            JsonOpContent::List(list) => match list {
                json::ListOp::Insert { pos, value } => decode_list_insert_op(pos, value, peers)?,
                json::ListOp::Delete { pos, len, start_id } => {
                    decode_delete_op(pos, len, start_id, peers, "list delete start id")?
                }
            },
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for list container".into(),
                ))
            }
        },
        ContainerType::MovableList => match content {
            JsonOpContent::MovableList(list) => match list {
                json::MovableListOp::Insert { pos, value } => {
                    decode_list_insert_op(pos, value, peers)?
                }
                json::MovableListOp::Delete { pos, len, start_id } => {
                    decode_delete_op(pos, len, start_id, peers, "movable list delete start id")?
                }
                json::MovableListOp::Move {
                    from,
                    elem_id: from_id,
                    to,
                } => InnerContent::List(InnerListOp::Move {
                    from,
                    elem_id: peers.map_idlp(from_id)?,
                    to,
                }),
                json::MovableListOp::Set { elem_id, mut value } => {
                    let elem_id = peers.map_idlp(elem_id)?;
                    peers.map_value_in_place(&mut value)?;
                    InnerContent::List(InnerListOp::new_set(elem_id, value))
                }
            },
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for movable list container".into(),
                ))
            }
        },
        ContainerType::Map => match content {
            JsonOpContent::Map(map) => match map {
                json::MapOp::Insert { key, mut value } => {
                    peers.map_value_in_place(&mut value)?;
                    InnerContent::Map(std::sync::Arc::new(MapSet {
                        key: key.into(),
                        value: Some(value),
                    }))
                }
                json::MapOp::Delete { key } => InnerContent::Map(std::sync::Arc::new(MapSet {
                    key: key.into(),
                    value: None,
                })),
            },
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for map container".into(),
                ))
            }
        },
        ContainerType::Tree => match content {
            JsonOpContent::Tree(tree) => match tree {
                json::TreeOp::Create {
                    target,
                    parent,
                    fractional_index,
                } => {
                    let (target, parent) = decode_tree_target_and_parent(
                        target,
                        parent,
                        peers,
                        "tree create target",
                        "tree create parent",
                    )?;
                    InnerContent::Tree(Arc::new(TreeOp::Create {
                        target,
                        parent,
                        position: fractional_index,
                    }))
                }
                json::TreeOp::Move {
                    target,
                    parent,
                    fractional_index,
                } => {
                    let (target, parent) = decode_tree_target_and_parent(
                        target,
                        parent,
                        peers,
                        "tree move target",
                        "tree move parent",
                    )?;
                    InnerContent::Tree(Arc::new(TreeOp::Move {
                        target,
                        parent,
                        position: fractional_index,
                    }))
                }
                json::TreeOp::Delete { target } => {
                    let target = peers.map_tree_id(target)?;
                    validate_non_negative_counter(target.counter, "tree delete target")?;
                    InnerContent::Tree(Arc::new(TreeOp::Delete { target }))
                }
            },
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for tree container".into(),
                ))
            }
        },
        ContainerType::Unknown(_) => match content {
            JsonOpContent::Future(json::FutureOpWrapper {
                prop,
                value: json::FutureOp::Unknown(value),
            }) => InnerContent::Future(FutureInnerContent::Unknown {
                prop,
                value: Box::new(value),
            }),
            _ => {
                return Err(LoroError::DecodeError(
                    "invalid op content for unknown container".into(),
                ))
            }
        },
        #[cfg(feature = "counter")]
        ContainerType::Counter => {
            let JsonOpContent::Future(json::FutureOpWrapper { prop: _, value }) = content else {
                return Err(LoroError::DecodeError(
                    "invalid op content for counter container".into(),
                ));
            };
            use crate::encoding::OwnedValue;
            match value {
                json::FutureOp::Counter(OwnedValue::F64(c))
                | json::FutureOp::Unknown(OwnedValue::F64(c)) => {
                    InnerContent::Future(FutureInnerContent::Counter(c))
                }
                json::FutureOp::Counter(OwnedValue::I64(c))
                | json::FutureOp::Unknown(OwnedValue::I64(c)) => {
                    InnerContent::Future(FutureInnerContent::Counter(c as f64))
                }
                _ => {
                    return Err(LoroError::DecodeError(
                        "invalid counter op value type".into(),
                    ))
                }
            }
        } // Note: The Future Type need try to parse Op from the unknown content
    };
    if let InnerContent::List(list_op) = &content {
        list_op.check_positions()?;
    }
    Ok(Op {
        counter,
        container: idx,
        content,
    })
}

impl TryFrom<&str> for JsonSchema {
    type Error = serde_json::Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        serde_json::from_str(value)
    }
}

impl TryFrom<&String> for JsonSchema {
    type Error = serde_json::Error;

    fn try_from(value: &String) -> Result<Self, Self::Error> {
        serde_json::from_str(value)
    }
}

impl TryFrom<String> for JsonSchema {
    type Error = serde_json::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        serde_json::from_str(&value)
    }
}

pub mod json {
    use crate::{
        encoding::OwnedValue,
        version::{Frontiers, VersionRange},
    };
    use fractional_index::FractionalIndex;
    use loro_common::{ContainerID, Counter, IdLp, Lamport, LoroValue, PeerID, TreeID, ID};
    use serde::{Deserialize, Serialize};
    use std::ops::Range;

    use super::{get_peer_from_peers, redact_value};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct JsonSchema {
        pub schema_version: u8,
        #[serde(with = "self::serde_impl::frontiers")]
        pub start_version: Frontiers,
        #[serde(default, with = "self::serde_impl::peer_id")]
        pub peers: Option<Vec<PeerID>>,
        pub changes: Vec<JsonChange>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct JsonChange {
        #[serde(with = "self::serde_impl::id")]
        pub id: ID,
        pub timestamp: i64,
        #[serde(with = "self::serde_impl::deps")]
        pub deps: Vec<ID>,
        pub lamport: Lamport,
        pub msg: Option<String>,
        pub ops: Vec<JsonOp>,
    }

    impl JsonChange {
        pub fn checked_op_len(&self) -> Option<usize> {
            let Some(last_op) = self.ops.last() else {
                return Some(0);
            };
            if last_op.counter < self.id.counter {
                return None;
            }

            let counter_delta = last_op.counter.checked_sub(self.id.counter)?;
            let counter_delta = usize::try_from(counter_delta).ok()?;
            counter_delta.checked_add(last_op.content.op_len())
        }

        pub fn op_len(&self) -> usize {
            self.checked_op_len().unwrap_or(0)
        }
    }

    #[derive(Debug, Clone)]
    pub struct JsonOp {
        pub content: JsonOpContent,
        pub container: ContainerID,
        pub counter: i32,
    }

    #[derive(Debug, Clone)]
    pub enum JsonOpContent {
        List(ListOp),
        MovableList(MovableListOp),
        Map(MapOp),
        Text(TextOp),
        Tree(TreeOp),
        Future(FutureOpWrapper),
    }

    impl JsonOpContent {
        pub fn op_len(&self) -> usize {
            match self {
                JsonOpContent::List(list_op) => list_op.op_len(),
                JsonOpContent::MovableList(movable_list_op) => movable_list_op.op_len(),
                JsonOpContent::Map(..) => 1,
                JsonOpContent::Text(text_op) => text_op.op_len(),
                JsonOpContent::Tree(..) => 1,
                JsonOpContent::Future(..) => 1,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct FutureOpWrapper {
        pub value: FutureOp,
        pub prop: i32,
    }

    #[derive(Debug, Clone)]
    pub enum ListOp {
        Insert {
            pos: u32,
            value: Vec<LoroValue>,
        },
        Delete {
            pos: i32,
            len: i32,
            start_id: ID,
        },
    }

    impl ListOp {
        fn op_len(&self) -> usize {
            match self {
                ListOp::Insert { value: values, .. } => values.len(),
                ListOp::Delete { len, .. } => (*len).unsigned_abs() as usize,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub enum MovableListOp {
        Insert {
            pos: u32,
            value: Vec<LoroValue>,
        },
        Delete {
            pos: i32,
            len: i32,
            start_id: ID,
        },
        Move {
            from: u32,
            to: u32,
            elem_id: IdLp,
        },
        Set {
            elem_id: IdLp,
            value: LoroValue,
        },
    }

    impl MovableListOp {
        fn op_len(&self) -> usize {
            match self {
                MovableListOp::Insert { value: values, .. } => values.len(),
                MovableListOp::Delete { len, .. } => (*len).unsigned_abs() as usize,
                MovableListOp::Move { .. } => 1,
                MovableListOp::Set { .. } => 1,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub enum MapOp {
        Insert { key: String, value: LoroValue },
        Delete { key: String },
    }

    #[derive(Debug, Clone)]
    pub enum TextOp {
        Insert {
            pos: u32,
            text: String,
        },
        Delete {
            pos: i32,
            len: i32,
            start_id: ID,
        },
        Mark {
            start: u32,
            end: u32,
            style_key: String,
            style_value: LoroValue,
            info: u8,
        },
        MarkEnd,
    }

    impl TextOp {
        fn op_len(&self) -> usize {
            match self {
                TextOp::Insert { text, .. } => text.chars().count(),
                TextOp::Delete { len, .. } => len.unsigned_abs() as usize,
                TextOp::Mark { .. } => 1,
                TextOp::MarkEnd => 1,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub enum TreeOp {
        Create {
            target: TreeID,
            parent: Option<TreeID>,
            fractional_index: FractionalIndex,
        },
        Move {
            target: TreeID,
            parent: Option<TreeID>,
            fractional_index: FractionalIndex,
        },
        Delete {
            target: TreeID,
        },
    }

    #[derive(Debug, Clone)]
    pub enum FutureOp {
        #[cfg(feature = "counter")]
        Counter(OwnedValue),
        Unknown(OwnedValue),
    }

    mod serde_impl {

        use loro_common::{
            encode_loro_binary_string, ContainerID, ContainerType, IdLp, LoroValue, TreeID, ID,
        };
        use super::FractionalIndex;
        use serde::{
            de::{DeserializeOwned, DeserializeSeed, Error, IgnoredAny, MapAccess, SeqAccess, Visitor},
            ser::{SerializeMap, SerializeStruct},
            Deserialize, Deserializer, Serialize, Serializer,
        };
        use serde_json::{Map, Value};

        #[allow(unused_imports)]
        use crate::encoding::OwnedValue;

        const MAX_JSON_OP_CONTENT_DEPTH: usize = 136;

        struct BufferedJsonValue(serde_json::Value);

        #[derive(Clone, Copy)]
        struct BufferedJsonSeed {
            remaining_depth: usize,
        }

        impl BufferedJsonSeed {
            fn nested<E: Error>(self) -> Result<Self, E> {
                Ok(Self {
                    remaining_depth: self
                        .remaining_depth
                        .checked_sub(1)
                        .ok_or_else(|| E::custom("LoroValue nesting depth exceeds 128"))?,
                })
            }
        }

        impl<'de> Deserialize<'de> for BufferedJsonValue {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                BufferedJsonSeed {
                    remaining_depth: MAX_JSON_OP_CONTENT_DEPTH,
                }
                .deserialize(deserializer)
                .map(BufferedJsonValue)
            }
        }

        impl<'de> DeserializeSeed<'de> for BufferedJsonSeed {
            type Value = serde_json::Value;

            fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }
        }

        impl<'de> Visitor<'de> for BufferedJsonSeed {
            type Value = serde_json::Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E: Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Bool(value))
            }

            fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(value.into()))
            }

            fn visit_i128<E: Error>(self, value: i128) -> Result<Self::Value, E> {
                let de = serde::de::value::I128Deserializer::new(value);
                serde_json::Number::deserialize(de).map(serde_json::Value::Number)
            }

            fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Number(value.into()))
            }

            fn visit_u128<E: Error>(self, value: u128) -> Result<Self::Value, E> {
                let de = serde::de::value::U128Deserializer::new(value);
                serde_json::Number::deserialize(de).map(serde_json::Value::Number)
            }

            fn visit_f64<E: Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(serde_json::Number::from_f64(value)
                    .map_or(serde_json::Value::Null, serde_json::Value::Number))
            }

            fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(String::from(value)))
            }

            fn visit_string<E: Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(value))
            }

            fn visit_bytes<E: Error>(self, value: &[u8]) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(encode_loro_binary_string(value)))
            }

            fn visit_byte_buf<E: Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
                Ok(serde_json::Value::String(encode_loro_binary_string(&value)))
            }

            fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                self.deserialize(deserializer)
            }

            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(serde_json::Value::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let seed = self.nested()?;
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element_seed(seed)? {
                    vec.push(elem);
                }
                Ok(serde_json::Value::Array(vec))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let seed = self.nested()?;
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    values.insert(key, map.next_value_seed(seed)?);
                }
                Ok(serde_json::Value::Object(values))
            }
        }

        impl Serialize for super::JsonOp {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                let mut s = serializer.serialize_struct("Op", 3)?;
                s.serialize_field("container", &self.container.to_string())?;
                s.serialize_field("content", &self.content)?;
                s.serialize_field("counter", &self.counter)?;
                s.end()
            }
        }

        impl<'de> Deserialize<'de> for super::JsonOp {
            fn deserialize<D>(deserializer: D) -> Result<super::JsonOp, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct __Visitor;

                impl<'de> Visitor<'de> for __Visitor {
                    type Value = super::JsonOp;
                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("struct Op")
                    }

                    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                    where
                        A: MapAccess<'de>,
                    {
                        let mut container = None;
                        let mut content = None;
                        let mut counter = None;

                        while let Some(key) = map.next_key::<String>()? {
                            match key.as_str() {
                                "container" => {
                                    if container.is_some() {
                                        return Err(A::Error::duplicate_field("container"));
                                    }
                                    let value = map.next_value::<String>()?;
                                    container =
                                        Some(ContainerID::try_from(value.as_str()).map_err(
                                            |_| A::Error::custom("invalid container id"),
                                        )?);
                                }
                                "content" => {
                                    if content.is_some() {
                                        return Err(A::Error::duplicate_field("content"));
                                    }
                                    content = Some(map.next_value::<BufferedJsonValue>()?.0);
                                }
                                "counter" => {
                                    if counter.is_some() {
                                        return Err(A::Error::duplicate_field("counter"));
                                    }
                                    counter = Some(map.next_value::<i32>()?);
                                }
                                _ => {
                                    let _ = map.next_value::<IgnoredAny>()?;
                                }
                            }
                        }

                        let container =
                            container.ok_or_else(|| A::Error::missing_field("container"))?;
                        let content = content.ok_or_else(|| A::Error::missing_field("content"))?;
                        let op = json_op_content_from_value(&container, content)?;
                        let counter = counter.ok_or_else(|| A::Error::missing_field("counter"))?;
                        Ok(super::JsonOp {
                            container,
                            content: op,
                            counter,
                        })
                    }
                }
                const FIELDS: &[&str] = &["container", "content", "counter"];
                deserializer.deserialize_struct("JsonOp", FIELDS, __Visitor)
            }
        }

        struct DisplayStr<'a, T: std::fmt::Display>(&'a T);
        impl<T: std::fmt::Display> Serialize for DisplayStr<'_, T> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0.to_string())
            }
        }

        struct OptDisplayStr<'a, T: std::fmt::Display>(&'a Option<T>);
        impl<T: std::fmt::Display> Serialize for OptDisplayStr<'_, T> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self.0 {
                    Some(v) => s.serialize_str(&v.to_string()),
                    None => s.serialize_none(),
                }
            }
        }

        struct JsonSchemaValueRef<'a>(&'a LoroValue);
        impl Serialize for JsonSchemaValueRef<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                loro_common::serialize_json_schema_value(self.0, s)
            }
        }

        struct JsonSchemaValuesRef<'a>(&'a [LoroValue]);
        impl Serialize for JsonSchemaValuesRef<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                loro_common::serialize_json_schema_values(self.0, s)
            }
        }

        fn take_object<E: Error>(value: Value) -> Result<Map<String, Value>, E> {
            match value {
                Value::Object(map) => Ok(map),
                _ => Err(E::custom("expected JSON object")),
            }
        }

        fn take_field<T: DeserializeOwned, E: Error>(
            map: &mut Map<String, Value>,
            field: &'static str,
        ) -> Result<T, E> {
            let val = map.remove(field).ok_or_else(|| E::missing_field(field))?;
            serde_json::from_value(val).map_err(E::custom)
        }

        fn take_str_field<E: Error>(
            map: &mut Map<String, Value>,
            field: &'static str,
        ) -> Result<String, E> {
            match map.remove(field).ok_or_else(|| E::missing_field(field))? {
                Value::String(s) => Ok(s),
                _ => Err(E::custom(format!("expected string for field `{field}`"))),
            }
        }

        fn take_parsed<T, E: Error>(
            map: &mut Map<String, Value>,
            field: &'static str,
            err_msg: &'static str,
        ) -> Result<T, E>
        where
            T: for<'a> TryFrom<&'a str>,
        {
            let s = take_str_field(map, field)?;
            T::try_from(s.as_str()).map_err(|_| E::custom(err_msg))
        }

        fn take_opt_tree_id<E: Error>(
            map: &mut Map<String, Value>,
            field: &'static str,
        ) -> Result<Option<TreeID>, E> {
            match map.remove(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => TreeID::try_from(s.as_str())
                    .map(Some)
                    .map_err(|_| E::custom("invalid TreeID format")),
                Some(_) => Err(E::custom(format!("expected string or null for `{field}`"))),
            }
        }

        fn hex_nibble<E: Error>(b: u8) -> Result<u8, E> {
            match b {
                b'0'..=b'9' => Ok(b - b'0'),
                b'a'..=b'f' => Ok(b - b'a' + 10),
                b'A'..=b'F' => Ok(b - b'A' + 10),
                _ => Err(E::custom("invalid fractional index hex")),
            }
        }

        fn parse_fractional_index_hex<E: Error>(s: &str) -> Result<FractionalIndex, E> {
            let raw = s.as_bytes();
            if !raw.len().is_multiple_of(2) {
                return Err(E::custom("invalid fractional index hex length"));
            }
            let mut bytes = Vec::with_capacity(raw.len() / 2);
            for pair in raw.chunks_exact(2) {
                let hi = hex_nibble(pair[0])?;
                let lo = hex_nibble(pair[1])?;
                bytes.push((hi << 4) | lo);
            }
            Ok(FractionalIndex::from_bytes(bytes))
        }

        fn take_fractional_index<E: Error>(map: &mut Map<String, Value>) -> Result<FractionalIndex, E> {
            match map.remove("fractional_index") {
                None | Some(Value::Null) => Ok(FractionalIndex::default()),
                Some(Value::String(s)) => parse_fractional_index_hex(&s),
                Some(_) => Err(E::custom("expected string for field `fractional_index`")),
            }
        }

        fn list_op_from_value<E: Error>(value: Value) -> Result<super::ListOp, E> {
            let mut map = take_object(value)?;
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                "insert" => Ok(super::ListOp::Insert {
                    pos: take_field(&mut map, "pos")?,
                    value: take_field(&mut map, "value")?,
                }),
                "delete" => Ok(super::ListOp::Delete {
                    pos: take_field(&mut map, "pos")?,
                    len: take_field(&mut map, "len")?,
                    start_id: take_parsed::<ID, E>(&mut map, "start_id", "invalid ID format")?,
                }),
                _ => Err(E::unknown_variant(&ty, &["insert", "delete"])),
            }
        }

        fn movable_list_op_from_value<E: Error>(value: Value) -> Result<super::MovableListOp, E> {
            let mut map = take_object(value)?;
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                "insert" => Ok(super::MovableListOp::Insert {
                    pos: take_field(&mut map, "pos")?,
                    value: take_field(&mut map, "value")?,
                }),
                "delete" => Ok(super::MovableListOp::Delete {
                    pos: take_field(&mut map, "pos")?,
                    len: take_field(&mut map, "len")?,
                    start_id: take_parsed::<ID, E>(&mut map, "start_id", "invalid ID format")?,
                }),
                "move" => Ok(super::MovableListOp::Move {
                    from: take_field(&mut map, "from")?,
                    to: take_field(&mut map, "to")?,
                    elem_id: take_parsed::<IdLp, E>(&mut map, "elem_id", "invalid IdLp format")?,
                }),
                "set" => Ok(super::MovableListOp::Set {
                    elem_id: take_parsed::<IdLp, E>(&mut map, "elem_id", "invalid IdLp format")?,
                    value: take_field(&mut map, "value")?,
                }),
                _ => Err(E::unknown_variant(&ty, &["insert", "delete", "move", "set"])),
            }
        }

        fn map_op_from_value<E: Error>(value: Value) -> Result<super::MapOp, E> {
            let mut map = take_object(value)?;
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                "insert" => Ok(super::MapOp::Insert {
                    key: take_str_field(&mut map, "key")?,
                    value: take_field(&mut map, "value")?,
                }),
                "delete" => Ok(super::MapOp::Delete {
                    key: take_str_field(&mut map, "key")?,
                }),
                _ => Err(E::unknown_variant(&ty, &["insert", "delete"])),
            }
        }

        fn text_op_from_value<E: Error>(value: Value) -> Result<super::TextOp, E> {
            let mut map = take_object(value)?;
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                "insert" => Ok(super::TextOp::Insert {
                    pos: take_field(&mut map, "pos")?,
                    text: take_str_field(&mut map, "text")?,
                }),
                "delete" => Ok(super::TextOp::Delete {
                    pos: take_field(&mut map, "pos")?,
                    len: take_field(&mut map, "len")?,
                    start_id: take_parsed::<ID, E>(&mut map, "start_id", "invalid ID format")?,
                }),
                "mark" => Ok(super::TextOp::Mark {
                    start: take_field(&mut map, "start")?,
                    end: take_field(&mut map, "end")?,
                    style_key: take_str_field(&mut map, "style_key")?,
                    style_value: take_field(&mut map, "style_value")?,
                    info: take_field(&mut map, "info")?,
                }),
                "mark_end" => Ok(super::TextOp::MarkEnd),
                _ => Err(E::unknown_variant(&ty, &["insert", "delete", "mark", "mark_end"])),
            }
        }

        fn tree_op_from_value<E: Error>(value: Value) -> Result<super::TreeOp, E> {
            let mut map = take_object(value)?;
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                "create" => Ok(super::TreeOp::Create {
                    target: take_parsed::<TreeID, E>(&mut map, "target", "invalid TreeID format")?,
                    parent: take_opt_tree_id(&mut map, "parent")?,
                    fractional_index: take_fractional_index(&mut map)?,
                }),
                "move" => Ok(super::TreeOp::Move {
                    target: take_parsed::<TreeID, E>(&mut map, "target", "invalid TreeID format")?,
                    parent: take_opt_tree_id(&mut map, "parent")?,
                    fractional_index: take_fractional_index(&mut map)?,
                }),
                "delete" => Ok(super::TreeOp::Delete {
                    target: take_parsed::<TreeID, E>(&mut map, "target", "invalid TreeID format")?,
                }),
                _ => Err(E::unknown_variant(&ty, &["create", "move", "delete"])),
            }
        }

        fn future_op_from_map<E: Error>(mut map: Map<String, Value>) -> Result<super::FutureOp, E> {
            let ty = take_str_field(&mut map, "type")?;
            match ty.as_str() {
                #[cfg(feature = "counter")]
                "counter" => serde_json::from_value::<OwnedValue>(Value::Object(map))
                    .map(super::FutureOp::Counter)
                    .map_err(E::custom),
                "unknown" => serde_json::from_value::<OwnedValue>(Value::Object(map))
                    .map(super::FutureOp::Unknown)
                    .map_err(E::custom),
                _ => Err(E::unknown_variant(&ty, &["counter", "unknown"])),
            }
        }

        fn future_op_wrapper_from_value<E: Error>(value: Value) -> Result<super::FutureOpWrapper, E> {
            let mut map = take_object(value)?;
            let prop: i32 = take_field(&mut map, "prop")?;
            let value = future_op_from_map(map)?;
            Ok(super::FutureOpWrapper { value, prop })
        }

        impl Serialize for super::JsonOpContent {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::JsonOpContent::List(v) => v.serialize(s),
                    super::JsonOpContent::MovableList(v) => v.serialize(s),
                    super::JsonOpContent::Map(v) => v.serialize(s),
                    super::JsonOpContent::Text(v) => v.serialize(s),
                    super::JsonOpContent::Tree(v) => v.serialize(s),
                    super::JsonOpContent::Future(v) => v.serialize(s),
                }
            }
        }

        impl<'de> Deserialize<'de> for super::JsonOpContent {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let value = BufferedJsonValue::deserialize(d)?.0;
                list_op_from_value::<D::Error>(value.clone())
                    .map(super::JsonOpContent::List)
                    .or_else(|_| movable_list_op_from_value::<D::Error>(value.clone()).map(super::JsonOpContent::MovableList))
                    .or_else(|_| map_op_from_value::<D::Error>(value.clone()).map(super::JsonOpContent::Map))
                    .or_else(|_| text_op_from_value::<D::Error>(value.clone()).map(super::JsonOpContent::Text))
                    .or_else(|_| tree_op_from_value::<D::Error>(value.clone()).map(super::JsonOpContent::Tree))
                    .or_else(|_| future_op_wrapper_from_value::<D::Error>(value).map(super::JsonOpContent::Future))
            }
        }

        impl Serialize for super::ListOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::ListOp::Insert { pos, value } => {
                        let mut m = s.serialize_map(Some(3))?;
                        m.serialize_entry("type", "insert")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("value", &JsonSchemaValuesRef(value))?;
                        m.end()
                    }
                    super::ListOp::Delete { pos, len, start_id } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "delete")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("len", len)?;
                        m.serialize_entry("start_id", &DisplayStr(start_id))?;
                        m.end()
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for super::ListOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                list_op_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        impl Serialize for super::MovableListOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::MovableListOp::Insert { pos, value } => {
                        let mut m = s.serialize_map(Some(3))?;
                        m.serialize_entry("type", "insert")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("value", &JsonSchemaValuesRef(value))?;
                        m.end()
                    }
                    super::MovableListOp::Delete { pos, len, start_id } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "delete")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("len", len)?;
                        m.serialize_entry("start_id", &DisplayStr(start_id))?;
                        m.end()
                    }
                    super::MovableListOp::Move { from, to, elem_id } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "move")?;
                        m.serialize_entry("from", from)?;
                        m.serialize_entry("to", to)?;
                        m.serialize_entry("elem_id", &DisplayStr(elem_id))?;
                        m.end()
                    }
                    super::MovableListOp::Set { elem_id, value } => {
                        let mut m = s.serialize_map(Some(3))?;
                        m.serialize_entry("type", "set")?;
                        m.serialize_entry("elem_id", &DisplayStr(elem_id))?;
                        m.serialize_entry("value", &JsonSchemaValueRef(value))?;
                        m.end()
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for super::MovableListOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                movable_list_op_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        impl Serialize for super::MapOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::MapOp::Insert { key, value } => {
                        let mut m = s.serialize_map(Some(3))?;
                        m.serialize_entry("type", "insert")?;
                        m.serialize_entry("key", key)?;
                        m.serialize_entry("value", &JsonSchemaValueRef(value))?;
                        m.end()
                    }
                    super::MapOp::Delete { key } => {
                        let mut m = s.serialize_map(Some(2))?;
                        m.serialize_entry("type", "delete")?;
                        m.serialize_entry("key", key)?;
                        m.end()
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for super::MapOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                map_op_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        impl Serialize for super::TextOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::TextOp::Insert { pos, text } => {
                        let mut m = s.serialize_map(Some(3))?;
                        m.serialize_entry("type", "insert")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("text", text)?;
                        m.end()
                    }
                    super::TextOp::Delete { pos, len, start_id } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "delete")?;
                        m.serialize_entry("pos", pos)?;
                        m.serialize_entry("len", len)?;
                        m.serialize_entry("start_id", &DisplayStr(start_id))?;
                        m.end()
                    }
                    super::TextOp::Mark {
                        start,
                        end,
                        style_key,
                        style_value,
                        info,
                    } => {
                        let mut m = s.serialize_map(Some(6))?;
                        m.serialize_entry("type", "mark")?;
                        m.serialize_entry("start", start)?;
                        m.serialize_entry("end", end)?;
                        m.serialize_entry("style_key", style_key)?;
                        m.serialize_entry("style_value", &JsonSchemaValueRef(style_value))?;
                        m.serialize_entry("info", info)?;
                        m.end()
                    }
                    super::TextOp::MarkEnd => {
                        let mut m = s.serialize_map(Some(1))?;
                        m.serialize_entry("type", "mark_end")?;
                        m.end()
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for super::TextOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                text_op_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        impl Serialize for super::TreeOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    super::TreeOp::Create {
                        target,
                        parent,
                        fractional_index,
                    } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "create")?;
                        m.serialize_entry("target", &DisplayStr(target))?;
                        m.serialize_entry("parent", &OptDisplayStr(parent))?;
                        m.serialize_entry("fractional_index", &DisplayStr(fractional_index))?;
                        m.end()
                    }
                    super::TreeOp::Move {
                        target,
                        parent,
                        fractional_index,
                    } => {
                        let mut m = s.serialize_map(Some(4))?;
                        m.serialize_entry("type", "move")?;
                        m.serialize_entry("target", &DisplayStr(target))?;
                        m.serialize_entry("parent", &OptDisplayStr(parent))?;
                        m.serialize_entry("fractional_index", &DisplayStr(fractional_index))?;
                        m.end()
                    }
                    super::TreeOp::Delete { target } => {
                        let mut m = s.serialize_map(Some(2))?;
                        m.serialize_entry("type", "delete")?;
                        m.serialize_entry("target", &DisplayStr(target))?;
                        m.end()
                    }
                }
            }
        }

        impl<'de> Deserialize<'de> for super::TreeOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                tree_op_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        impl Serialize for super::FutureOp {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut m = s.serialize_map(None)?;
                match self {
                    #[cfg(feature = "counter")]
                    super::FutureOp::Counter(v) => {
                        m.serialize_entry("type", "counter")?;
                        v.serialize_fields(&mut m)?;
                    }
                    super::FutureOp::Unknown(v) => {
                        m.serialize_entry("type", "unknown")?;
                        v.serialize_fields(&mut m)?;
                    }
                }
                m.end()
            }
        }

        impl<'de> Deserialize<'de> for super::FutureOp {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let map = take_object(BufferedJsonValue::deserialize(d)?.0)?;
                future_op_from_map(map)
            }
        }

        impl Serialize for super::FutureOpWrapper {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut m = s.serialize_map(None)?;
                match &self.value {
                    #[cfg(feature = "counter")]
                    super::FutureOp::Counter(v) => {
                        m.serialize_entry("type", "counter")?;
                        v.serialize_fields(&mut m)?;
                    }
                    super::FutureOp::Unknown(v) => {
                        m.serialize_entry("type", "unknown")?;
                        v.serialize_fields(&mut m)?;
                    }
                }
                m.serialize_entry("prop", &self.prop)?;
                m.end()
            }
        }

        impl<'de> Deserialize<'de> for super::FutureOpWrapper {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                future_op_wrapper_from_value(BufferedJsonValue::deserialize(d)?.0)
            }
        }

        fn json_op_content_from_value<E: Error>(
            container: &ContainerID,
            value: serde_json::Value,
        ) -> Result<super::JsonOpContent, E> {
            match container.container_type() {
                ContainerType::List => list_op_from_value(value).map(super::JsonOpContent::List),
                ContainerType::MovableList => {
                    movable_list_op_from_value(value).map(super::JsonOpContent::MovableList)
                }
                ContainerType::Map => map_op_from_value(value).map(super::JsonOpContent::Map),
                ContainerType::Text => text_op_from_value(value).map(super::JsonOpContent::Text),
                ContainerType::Tree => tree_op_from_value(value).map(super::JsonOpContent::Tree),
                ContainerType::Unknown(_) => {
                    future_op_wrapper_from_value(value).map(super::JsonOpContent::Future)
                }
                #[cfg(feature = "counter")]
                ContainerType::Counter => match future_op_wrapper_from_value::<E>(value.clone()) {
                    Ok(op) => Ok(super::JsonOpContent::Future(op)),
                    Err(_) => {
                        let value =
                            serde_json::from_value::<OwnedValue>(value).map_err(E::custom)?;
                        Ok(super::JsonOpContent::Future(super::FutureOpWrapper {
                            prop: 0,
                            value: super::FutureOp::Counter(value),
                        }))
                    }
                },
            }
        }

        macro_rules! string_serde_mod {
            (single $mod_name:ident, $ty:path, $err:literal) => {
                pub mod $mod_name {
                    use serde::{Deserialize, Deserializer, Serializer};
                    pub fn serialize<S: Serializer>(v: &$ty, s: S) -> Result<S::Ok, S::Error> {
                        s.serialize_str(&v.to_string())
                    }
                    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
                        // NOTE: https://github.com/serde-rs/serde/issues/2467 we use String here
                        let s = String::deserialize(d)?;
                        <$ty>::try_from(s.as_str()).map_err(|_| serde::de::Error::custom($err))
                    }
                }
            };
        }

        string_serde_mod!(single id, loro_common::ID, "invalid ID format");

        pub mod frontiers {
            use loro_common::ID;
            use serde::{ser::SerializeMap, Deserializer, Serializer};

            use crate::version::Frontiers;

            pub fn serialize<S>(f: &Frontiers, s: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                let mut map = s.serialize_map(Some(f.len()))?;
                let mut ids: Vec<ID> = f.iter().collect();
                // Make sure the order is deterministic
                loro_common::compact_sort::sort(&mut ids);
                for id in ids {
                    map.serialize_entry(&id.peer.to_string(), &id.counter)?;
                }
                map.end()
            }

            pub fn deserialize<'de, D>(d: D) -> Result<Frontiers, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct __Visitor;
                impl<'de> serde::de::Visitor<'de> for __Visitor {
                    type Value = Frontiers;
                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("a Frontiers")
                    }

                    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                    where
                        A: serde::de::MapAccess<'de>,
                    {
                        let mut f = Frontiers::default();
                        while let Some((k, v)) = map.next_entry::<String, i32>()? {
                            f.push(ID::new(
                                k.parse().map_err(|_| {
                                    serde::de::Error::custom("invalid peer id in frontiers")
                                })?,
                                v,
                            ))
                        }
                        Ok(f)
                    }
                }
                d.deserialize_map(__Visitor)
            }
        }

        pub mod deps {
            use loro_common::ID;
            use serde::{Deserialize, Deserializer, Serializer};

            pub fn serialize<S: Serializer>(deps: &[ID], s: S) -> Result<S::Ok, S::Error> {
                s.collect_seq(deps.iter().map(ToString::to_string))
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ID>, D::Error> {
                Vec::<String>::deserialize(d)?
                    .into_iter()
                    .map(|x| {
                        ID::try_from(x.as_str())
                            .map_err(|_| serde::de::Error::custom("invalid ID in deps"))
                    })
                    .collect()
            }
        }

        pub mod peer_id {
            use loro_common::PeerID;
            use serde::{Deserialize, Deserializer, Serializer};

            pub fn serialize<S: Serializer>(
                peers: &Option<Vec<PeerID>>,
                s: S,
            ) -> Result<S::Ok, S::Error> {
                match peers {
                    Some(peers) => s.collect_seq(peers.iter().map(ToString::to_string)),
                    None => s.serialize_none(),
                }
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(
                d: D,
            ) -> Result<Option<Vec<PeerID>>, D::Error> {
                Option::<Vec<String>>::deserialize(d)?
                    .map(|x| {
                        x.into_iter()
                            .map(|x| {
                                x.parse()
                                    .map_err(|_| serde::de::Error::custom("invalid peer id"))
                            })
                            .collect()
                    })
                    .transpose()
            }
        }
    }

    #[derive(thiserror::Error, Debug, PartialEq, Eq)]
    pub enum RedactError {
        #[error("unknown operation type")]
        UnknownOperationType,
        #[error("invalid schema: {0}")]
        InvalidSchema(String),
    }

    fn invalid_schema(message: impl Into<String>) -> RedactError {
        RedactError::InvalidSchema(message.into())
    }

    fn validate_redactable_change(change: &JsonChange) -> Result<usize, RedactError> {
        if change.id.counter < 0 {
            return Err(invalid_schema("change id counter must be non-negative"));
        }

        let mut expected_counter = change.id.counter;
        for op in &change.ops {
            expected_counter =
                super::validate_json_op_step(expected_counter, op).map_err(invalid_schema)?;
        }

        let len = expected_counter
            .checked_sub(change.id.counter)
            .ok_or_else(|| invalid_schema("change counter overflow"))?;
        usize::try_from(len).map_err(|_| invalid_schema("change length is too large"))
    }

    /// Redacts sensitive content within the specified range by replacing it with default values.
    ///
    /// This method applies the following redaction rules:
    ///
    /// - Preserves delete and move operations without changes
    /// - Replaces text insertion content with the Unicode replacement character (U+FFFD)
    /// - Substitutes list and map insert values with `LoroValue::Null`
    /// - Maintains child container creation operations
    /// - Replaces text mark values with `LoroValue::Null`
    /// - Preserves map insertion and text annotation keys
    /// - Resets counter operations to zero
    /// - Leaves unknown operation types (from future Loro versions) unchanged
    ///
    /// This approach ensures sensitive data removal while preserving the document's overall
    /// structure. Redacted documents maintain seamless collaboration capabilities with both
    /// redacted and non-redacted versions.
    pub fn redact(json: &mut JsonSchema, range: VersionRange) -> Result<(), RedactError> {
        let peers = json.peers.clone();
        let mut errors = Vec::new();
        for change in json.changes.iter_mut() {
            let real_peer = get_peer_from_peers(&peers, change.id.peer)
                .map_err(|_| RedactError::InvalidSchema("peer index out of range".to_string()))?;
            let real_id = ID::new(real_peer, change.id.counter);
            let change_len = validate_redactable_change(change)?;
            if !range.has_overlap_with(real_id.to_span(change_len)) {
                continue;
            }

            let redact_range = range.get(&real_peer).copied().unwrap();
            for op in change.ops.iter_mut() {
                if op.counter >= redact_range.1 {
                    break;
                }

                let len = super::checked_json_op_len(op).map_err(invalid_schema)?;
                let op_end = op
                    .counter
                    .checked_add(len)
                    .ok_or_else(|| invalid_schema("op counter overflow"))?;
                if op_end <= redact_range.0 {
                    continue;
                }

                let result = redact_op(
                    &mut op.content,
                    redact_range.0.saturating_sub(op.counter).max(0).min(len)
                        ..redact_range.1.saturating_sub(op.counter).max(0).min(len),
                );
                match result {
                    Ok(()) => {}
                    Err(e) => errors.push(e),
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.pop().unwrap())
        }
    }

    fn redact_op(op: &mut JsonOpContent, range: Range<Counter>) -> Result<(), RedactError> {
        match op {
            JsonOpContent::List(list_op) => {
                match list_op {
                    ListOp::Insert { value: values, .. } => {
                        for i in range {
                            redact_value(&mut values[i as usize]);
                        }
                    }
                    ListOp::Delete { .. } => {
                        // Delete op won't be changed
                    }
                }
            }
            JsonOpContent::MovableList(movable_list_op) => {
                match movable_list_op {
                    MovableListOp::Insert { value: values, .. } => {
                        for i in range {
                            redact_value(&mut values[i as usize]);
                        }
                    }
                    MovableListOp::Delete { .. } | MovableListOp::Move { .. } => {
                        // Delete and move ops won't be changed
                    }
                    MovableListOp::Set { value, .. } => {
                        assert!(range.start == 0 && range.len() == 1);
                        redact_value(value);
                    }
                }
            }
            JsonOpContent::Map(map_op) => {
                match map_op {
                    MapOp::Insert { value, .. } => {
                        assert!(range.start == 0 && range.len() == 1);
                        redact_value(value);
                    }
                    MapOp::Delete { .. } => {
                        // Delete op won't be changed
                    }
                }
            }
            JsonOpContent::Text(text_op) => {
                match text_op {
                    TextOp::Insert { text, .. } => {
                        let mut chars = vec![];
                        for (i, c) in text.chars().enumerate() {
                            if i < range.start as usize || i >= range.end as usize {
                                chars.push(c);
                            } else {
                                chars.push("� ".chars().next().unwrap());
                            }
                        }
                        *text = chars.into_iter().collect();
                    }
                    TextOp::Delete { .. } => {
                        // Delete op won't be changed
                    }
                    TextOp::Mark { style_value, .. } => {
                        assert!(range.start == 0 && range.len() == 1);
                        *style_value = LoroValue::Null;
                    }
                    TextOp::MarkEnd => {
                        // MarkEnd won't be changed
                    }
                }
            }
            JsonOpContent::Tree(..) => {
                // Creation of child container won't be changed
            }
            JsonOpContent::Future(future_op_wrapper) => match &mut future_op_wrapper.value {
                #[cfg(feature = "counter")]
                FutureOp::Counter(owned_value) => {
                    *owned_value = OwnedValue::I64(0);
                }
                FutureOp::Unknown(..) => {
                    return Err(RedactError::UnknownOperationType);
                }
            },
        }

        Ok(())
    }
}

fn redact_value(v: &mut LoroValue) {
    match v {
        LoroValue::Container(_) => {}
        _ => *v = LoroValue::Null,
    }
}

#[cfg(test)]
mod tests {
    use crate::{LoroDoc, VersionVector};

    #[test]
    fn json_range_version() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(0).unwrap();
        let list = doc.get_list("list");
        list.insert(0, "a").unwrap();
        list.insert(0, "b").unwrap();
        list.insert(0, "c").unwrap();
        let json = doc
            .export_json_updates(
                &VersionVector::from_iter(vec![(0, 1)]),
                &VersionVector::from_iter(vec![(0, 2)]),
                true,
            )
            .unwrap();
        assert_eq!(json.changes[0].ops.len(), 1);
        let json = doc
            .export_json_updates(
                &VersionVector::from_iter(vec![(0, 0)]),
                &VersionVector::from_iter(vec![(0, 2)]),
                true,
            )
            .unwrap();
        assert_eq!(json.changes[0].ops.len(), 2);
    }
}
