//! # Encode
//!
//! ```log
//! ≈4KB after compression
//!
//!  N = Number of Changes
//!
//!  Peer_1 = This Peer
//!
//!
//! ┌────────────────────────┬─────────────────────────────────────┐
//! │ LEB Counter Start&Len  │  LEB Lamport Start&Len              │◁───┐
//! └────────────────────────┴─────────────────────────────────────┘    │
//! ┌──────────────┬──────────────┬────────────────────────────────┐    │
//! │    LEB N     │ LEB Peer Num │      8B Peer_1,...,Peer_x      │◁───┤
//! └──────────────┴──────────────┴────────────────────────────────┘    │
//! ┌──────────────────────────────────────────────────────────────┐    │
//! │                   N LEB128 Change AtomLen                    │◁───┼─────  Important metadata
//! └──────────────────────────────────────────────────────────────┘    │
//! ┌───────────────────┬────────────────────────┬─────────────────┐    │
//! │N DepOnSelf BoolRle│ N Delta Rle Deps Lens  │     Dep IDs     │◁───┤
//! └───────────────────┴────────────────────────┴─────────────────┘    │
//! ┌──────────────────────────────────────────────────────────────┐    │
//! │                   N LEB128 Delta Lamports                    │◁───┘
//! └──────────────────────────────────────────────────────────────┘
//! ┌──────────────────────────────────────────────────────────────┐
//! │               N LEB128 DeltaOfDelta Timestamps               │
//! └──────────────────────────────────────────────────────────────┘
//! ┌────────────────────────────────┬─────────────────────────────┐
//! │    N Rle Commit Msg Lengths    │       Commit Messages       │
//! └────────────────────────────────┴─────────────────────────────┘
//!
//!  ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ Encoded Operations ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─
//!
//! ┌────────────────────┬─────────────────────────────────────────┐
//! │ ContainerIDs Size  │             ContainerIDs                │
//! └────────────────────┴─────────────────────────────────────────┘
//! ┌────────────────────┬─────────────────────────────────────────┐
//! │  Key Strings Size  │               Key Strings               │
//! └────────────────────┴─────────────────────────────────────────┘
//! ┌────────────────────┬─────────────────────────────────────────┐
//! │  Position Size     │               Position                  │
//! └────────────────────┴─────────────────────────────────────────┘
//! ┌────────┬──────────┬──────────┬───────┬───────────────────────┐
//! │        │          │          │       │                       │
//! │        │          │          │       │                       │
//! │        │          │          │       │                       │
//! │  Ops   │  LEB128  │   RLE    │ Delta │                       │
//! │  Size  │ Lengths  │Containers│  RLE  │       ValueType       │
//! │        │          │          │ Props │                       │
//! │        │          │          │       │                       │
//! │        │          │          │       │                       │
//! │        │          │          │       │                       │
//! └────────┴──────────┴──────────┴───────┴───────────────────────┘
//! ┌──────────────────────────────────────────────────────────────┐
//! │             (Encoded with Ops By serde_columnar)             │
//! │                       Delete Start IDs                       │
//! │                                                              │
//! └──────────────────────────────────────────────────────────────┘
//! ┌────────────────┬─────────────────────────────────────────────┐
//! │                │                                             │
//! │Value Bytes Size│                Value Bytes                  │
//! │                │                                             │
//! └────────────────┴─────────────────────────────────────────────┘
//! ```

use std::borrow::Cow;
use std::io::Write;
use std::sync::Arc;

use fractional_index::FractionalIndex;
use loro_common::{
    ContainerID, Counter, HasCounterSpan, HasLamportSpan, InternalString, Lamport, LoroError,
    LoroResult, PeerID, TreeID, ID,
};
use once_cell::sync::OnceCell;
use rle::HasLength;
use serde::{Deserialize, Serialize};
use serde_columnar::{columnar, AnyRleDecoder, Itertools};

use super::block_meta_encode::{
    decode_change_index_and_lamport_at, decode_changes_header, decode_delta_of_delta,
    decode_nth_delta_of_delta_i64,
};
use crate::arena::SharedArena;
use crate::change::{Change, Timestamp};
use crate::container::list::list_op::InnerListOp;
use crate::container::tree::tree_op;
use crate::encoding::arena::{ContainerArena, EncodedContainer, PositionArena};
use crate::encoding::value_register::ValueRegister;
use crate::encoding::{
    self, decode_op, encode_op, get_op_prop, DecodedBlockBuffers, EncodedDeleteStartId,
    IterableEncodedDeleteStartId,
};
use crate::op::{InnerContent, Op};

/// Wire layout for an encoded change block (serialized with `postcard`).
///
/// # Wire-Layout Invariants (DO NOT REORDER)
/// - The leading four `u32` fields (`counter_start`, `counter_len`, `lamport_start`,
///   `lamport_len`) are read directly as LEB128 varints by [`decode_block_range`].
/// - `values` MUST remain the final field: [`encode_with_value_buffer`] serializes
///   the prefix with an empty `values`, pops its trailing `0` length byte, appends
///   the LEB128 byte length, and slides `values` forward in-place to avoid copying
///   multi-MiB payloads into a second buffer.
#[derive(Debug, Serialize, Deserialize)]
struct EncodedBlock<'a> {
    counter_start: u32,
    counter_len: u32,
    lamport_start: u32,
    lamport_len: u32,
    n_changes: u32,
    #[serde(borrow)]
    header: Cow<'a, [u8]>,
    // timestamp and commit messages
    #[serde(borrow)]
    change_meta: Cow<'a, [u8]>,
    // ---------------------- Ops ----------------------
    #[serde(borrow)]
    cids: Cow<'a, [u8]>,
    #[serde(borrow)]
    keys: Cow<'a, [u8]>,
    #[serde(borrow)]
    positions: Cow<'a, [u8]>,
    #[serde(borrow)]
    ops: Cow<'a, [u8]>,
    #[serde(borrow)]
    delete_start_ids: Cow<'a, [u8]>,
    #[serde(borrow)]
    values: Cow<'a, [u8]>,
}

// MARK: encode_block
/// Every change in a block shares the same peer.
pub fn encode_block(block: &[Change], arena: &SharedArena) -> Vec<u8> {
    encode_block_inner(block, arena, false).0
}

pub(crate) fn encode_block_with_header(
    block: &[Change],
    arena: &SharedArena,
) -> (Vec<u8>, ChangesBlockHeader) {
    let (bytes, header) = encode_block_inner(block, arena, true);
    (bytes, header.unwrap())
}

fn encode_block_inner(
    block: &[Change],
    arena: &SharedArena,
    collect_header: bool,
) -> (Vec<u8>, Option<ChangesBlockHeader>) {
    if block.is_empty() {
        panic!("Empty block")
    }

    let inline = block.len() == 1 && block[0].ops().len() <= 8;
    let peer = block[0].peer();
    let mut encoded_ops = Vec::with_capacity(if inline { block[0].ops().len() } else { 0 });
    let mut registers = Registers {
        peer_register: ValueRegister::for_block(inline),
        key_register: ValueRegister::for_block(inline),
        cid_register: ValueRegister::for_block(inline),
        position_register: ValueRegister::for_block(inline),
    };
    registers.peer_register.register(&peer);

    let mut has_tree = false;
    let mut op_container_indexes: smallvec::SmallVec<[u32; 8]> = smallvec::SmallVec::new();
    arena.with_idx_to_id(|ids| {
        for c in block {
            for op in c.ops().iter() {
                if matches!(&op.content, InnerContent::Tree(_)) {
                    has_tree = true;
                }
                let cid = &ids[op.container.to_index() as usize];
                op_container_indexes.push(registers.cid_register.register(cid) as u32);
            }
        }
    });

    if has_tree {
        // Init position register, making it ordered by fractional index
        let mut position_list = Vec::new();
        for c in block {
            for op in c.ops().iter() {
                if let InnerContent::Tree(tree_op) = &op.content {
                    match &**tree_op {
                        tree_op::TreeOp::Create { position, .. }
                        | tree_op::TreeOp::Move { position, .. } => {
                            position_list.push(position.clone());
                        }
                        tree_op::TreeOp::Delete { .. } => {}
                    }
                }
            }
        }

        loro_common::compact_sort::sort_unstable(&mut position_list);
        position_list.dedup();
        for position in position_list {
            registers.position_register.register(&position);
        }
    }

    let mut del_starts = smallvec::SmallVec::new();
    let mut value_writer = ValueWriter::new();
    let mut op_container_indexes = op_container_indexes.into_iter();
    for c in block {
        for op in c.ops().iter() {
            let cidx = op_container_indexes.next().unwrap();
            let prop = get_op_prop(op, &mut registers);
            let value_kind = encode_op(op, &mut del_starts, &mut value_writer, &mut registers);
            encoded_ops.push(EncodedOp {
                container_index: cidx,
                prop,
                value_type: value_kind.to_u8(),
                len: op.atom_len() as u32,
            })
        }
    }

    let cids = registers.cid_register.vec();
    let container_arena = ContainerArena::from_containers(
        cids,
        &mut registers.peer_register,
        &mut registers.key_register,
    );
    let keys = registers.key_register.vec();
    let keys_bytes = encode_keys(keys);
    let position_vec = registers.position_register.vec();
    let position_bytes = if position_vec.is_empty() {
        Vec::new()
    } else {
        PositionArena::from_positions(position_vec.iter().map(|p| p.as_bytes())).encode_v2()
    };

    //      ┌──────────┬──────────┬───────┬────────────────────────────────┐
    //      │          │          │       │                                │
    //      │          │          │       │                                │
    //      │          │          │       │                                │
    //      │  LEB128  │   RLE    │ Delta │                                │
    //      │ Lengths  │Containers│  RLE  │           ValueType            │
    //      │          │          │ Props │                                │
    //      │          │          │       │                                │
    //      │          │          │       │                                │
    //      │          │          │       │                                │
    //      └──────────┴──────────┴───────┴────────────────────────────────┘

    use super::block_meta_encode::unwrap_col;

    let ops_bytes = unwrap_col(serde_columnar::to_vec(&EncodedOps { ops: encoded_ops }));

    let delete_id_starts_bytes = if del_starts.is_empty() {
        Vec::new()
    } else {
        unwrap_col(serde_columnar::to_vec(&EncodedDeleteStartIds {
            delete_start_ids: del_starts.into_vec(),
        }))
    };
    //      ┌────────────────┬─────────────────────────────────────────────┐
    //      │Value Bytes Size│                Value Bytes                  │
    //      └────────────────┴─────────────────────────────────────────────┘

    // PeerIDs
    let mut peer_register = registers.peer_register;

    // Change meta
    let (header, change_meta) = encode_changes(block, &mut peer_register);

    let block_header = collect_header.then(|| {
        let mut counters = Vec::with_capacity(block.len() + 1);
        let mut lamports = Vec::with_capacity(block.len());
        let mut deps_groups = Vec::with_capacity(block.len());
        for c in block {
            counters.push(c.id.counter);
            lamports.push(c.lamport());
            deps_groups.push(c.deps().clone());
        }
        counters.push(block.last().unwrap().ctr_end());
        ChangesBlockHeader {
            peer,
            counter: block[0].id.counter,
            n_changes: block.len(),
            peers: peer_register.unwrap_vec(),
            counters,
            lamports,
            deps_groups,
            keys: OnceCell::with_value(keys.to_vec()),
            cids: OnceCell::with_value(cids.to_vec()),
        }
    });

    let value_bytes = value_writer.finish();
    let out = EncodedBlock {
        counter_start: block[0].id.counter as u32,
        counter_len: (block.last().unwrap().ctr_end() - block[0].id.counter) as u32,
        lamport_start: block[0].lamport(),
        lamport_len: block.last().unwrap().lamport_end() - block[0].lamport(),
        n_changes: block.len() as u32,
        header: header.into(),
        change_meta: change_meta.into(),
        cids: container_arena.encode().into(),
        keys: keys_bytes.into(),
        positions: position_bytes.into(),
        ops: ops_bytes.into(),
        delete_start_ids: delete_id_starts_bytes.into(),
        values: value_bytes.into(),
    };

    if out.values.len() >= 64 * 1024 {
        return (encode_with_value_buffer(out), block_header);
    }
    (postcard::to_allocvec(&out).unwrap(), block_header)
}

/// In the postcard layout the last column is a length-prefixed byte
/// sequence. Preserve the ordinary serializer for all preceding fields,
/// then slide the values forward in their own allocation. Growing a
/// second vector one byte at a time otherwise doubles multi-MiB payloads.
fn encode_with_value_buffer(mut block: EncodedBlock<'_>) -> Vec<u8> {
    let mut values = std::mem::take(&mut block.values).into_owned();
    let mut prefix = postcard::to_allocvec(&block).unwrap();
    assert_eq!(prefix.pop(), Some(0), "missing empty values column");
    loro_common::write_uleb128(&mut prefix, values.len() as u64);
    let len = values.len();
    values.reserve_exact(prefix.len());
    values.resize(len + prefix.len(), 0);
    values.copy_within(..len, prefix.len());
    values[..prefix.len()].copy_from_slice(&prefix);
    values
}

/// Encode the common single-row columns directly. Their wire layout is the
/// same as serde_columnar's singleton literal runs. External dependencies,
/// multiple ops, and Tree positions use the general encoder.
pub(crate) fn encode_single_op_update(change: &Change, arena: &SharedArena) -> Option<Vec<u8>> {
    let [op] = &change.ops().vec()[..] else {
        return None;
    };
    if matches!(op.content, InnerContent::Tree(_)) {
        return None;
    }
    let self_dep = match (change.deps().len(), change.deps().as_single()) {
        (0, _) => false,
        (1, Some(id)) if id.peer == change.id.peer => true,
        _ => return None,
    };

    let mut registers = Registers {
        peer_register: ValueRegister::for_block(true),
        key_register: ValueRegister::for_block(true),
        cid_register: ValueRegister::for_block(true),
        position_register: ValueRegister::for_block(true),
    };
    registers.peer_register.register(&change.id.peer);
    let mut deletes = smallvec::SmallVec::new();
    let mut values = ValueWriter::new();
    let prop = get_op_prop(op, &mut registers);
    let kind = encode_op(op, &mut deletes, &mut values, &mut registers).to_u8();
    let cid = arena.get_container_id(op.container).unwrap();
    let cid = EncodedContainer::register(
        &cid,
        &mut registers.peer_register,
        &mut registers.key_register,
    );

    use crate::encoding::uleb128_len;
    use loro_common::write_uleb128;
    let peers = registers.peer_register.vec();
    let keys = registers.key_register.vec();
    let values = values.as_bytes();
    let msg = change.commit_msg.as_deref().unwrap_or("").as_bytes();
    let len = op.atom_len() as u64;
    let timestamp = zigzag(change.timestamp());
    let keys_len: usize = keys
        .iter()
        .map(|k| uleb128_len(k.len() as u64) + k.len())
        .sum();
    let update = encoding::encode_single_update_block(values.len() + msg.len() + keys_len, |out| {
        write_uleb128(out, change.id.counter as u32 as u64);
        write_uleb128(out, len);
        write_uleb128(out, change.lamport() as u64);
        write_uleb128(out, len);
        out.push(1); // one change

        // Peer table, self-dependency BoolRle, zero foreign dependencies
        // and empty peer, counter and Lamport delta columns.
        let n = peers.len() as u64;
        let tail = [1, 1, 0, 0, 0, 0, 0];
        let header_len =
            uleb128_len(n) + std::mem::size_of_val(peers) + usize::from(self_dep) + tail.len();
        write_uleb128(out, header_len as u64);
        write_uleb128(out, n);
        for peer in peers {
            out.extend_from_slice(&peer.to_le_bytes());
        }
        if self_dep {
            out.push(0);
        }
        out.extend_from_slice(&tail);

        // Some(timestamp), no delta tail bits, one literal message length.
        let msg_len = msg.len() as u64;
        let meta_len = 3 + uleb128_len(timestamp) + uleb128_len(msg_len) + msg.len();
        write_uleb128(out, meta_len as u64);
        out.push(1);
        write_uleb128(out, timestamp);
        out.extend_from_slice(&[0, 1]);
        write_uleb128(out, msg_len);
        out.extend_from_slice(msg);

        // ContainerArena serializes an ordinary row of four fields.
        write_single_row(out, 4, |out| {
            out.extend_from_slice(&[cid.is_root as u8, cid.kind]);
            write_uleb128(out, cid.peer_idx as u64);
            write_uleb128(out, zigzag(cid.key_idx_or_counter.into()));
        });
        write_uleb128(out, keys_len as u64);
        write_keys(keys, &mut *out);
        out.push(0); // no tree positions

        // Four length-prefixed literal columns. Container index 0 and
        // value type (a raw u8) each take exactly two bytes including -1.
        write_single_row(out, 4, |out| {
            out.extend_from_slice(&[2, 1, 0]);
            write_literal(out, zigzag(prop.into()));
            out.extend_from_slice(&[2, 1, kind]);
            write_literal(out, len);
        });

        if let Some(delete) = deletes.first() {
            write_single_row(out, 3, |out| {
                write_literal(out, zigzag(delete.peer_idx as i64));
                write_literal(out, zigzag(delete.counter.into()));
                write_literal(out, zigzag(delete.len as i64));
            });
        } else {
            out.push(0);
        }
        write_uleb128(out, values.len() as u64);
        out.extend_from_slice(values);
    });
    #[cfg(debug_assertions)]
    {
        let general = encode_block(std::slice::from_ref(change), arena);
        let mut body = Vec::new();
        loro_common::write_uleb128(&mut body, general.len() as u64);
        body.extend_from_slice(&general);
        assert_eq!(
            encoding::parse_header_and_body(&update, true).unwrap().body,
            body
        );
    }
    Some(update)
}

#[inline]
fn zigzag(value: i64) -> u64 {
    ((value >> 63) as u64) ^ ((value as u64) << 1)
}

/// Only for the container, op and delete rows. At most four integer fields
/// (each at most ten bytes plus a literal prefix) fit a one-byte length.
fn write_single_row(out: &mut Vec<u8>, fields: u8, write: impl FnOnce(&mut Vec<u8>)) {
    let prefix = out.len();
    out.extend_from_slice(&[0, 1, fields]);
    write(out);
    let len = out.len() - prefix - 1;
    debug_assert!(len < 128);
    out[prefix] = len as u8;
}

/// A literal run of one is the signed count -1 (ZigZag 1), then its value.
fn write_literal(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&[1 + encoding::uleb128_len(value) as u8, 1]);
    loro_common::write_uleb128(out, value);
}

fn encode_keys(keys: &[loro_common::InternalString]) -> Vec<u8> {
    let mut keys_bytes = Vec::new();
    write_keys(keys, &mut keys_bytes);
    keys_bytes
}

fn write_keys(keys: &[InternalString], mut output: impl Write) {
    for key in keys {
        let bytes = key.as_bytes();
        loro_common::write_uleb128_io(&mut output, bytes.len() as u64);
        loro_common::write_all_infallible(&mut output, bytes);
    }
}

fn decode_keys(mut bytes: &[u8]) -> LoroResult<Vec<InternalString>> {
    let mut keys = Vec::new();
    while !bytes.is_empty() {
        let len = usize::try_from(
            leb128::read::unsigned(&mut bytes).map_err(|_| LoroError::DecodeDataCorruptionError)?,
        )
        .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        if bytes.len() < len {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let key =
            std::str::from_utf8(&bytes[..len]).map_err(|_| LoroError::DecodeDataCorruptionError)?;
        keys.push(key.into());
        bytes = &bytes[len..];
    }

    Ok(keys)
}

struct Registers {
    peer_register: ValueRegister<PeerID>,
    key_register: ValueRegister<loro_common::InternalString>,
    cid_register: ValueRegister<ContainerID>,
    position_register: ValueRegister<FractionalIndex>,
}

use crate::encoding::value::{
    RawTreeMove, Value, ValueDecodedArenasTrait, ValueEncodeRegister, ValueKind, ValueReader,
    ValueWriter,
};
use crate::oplog::change_store::block_meta_encode::encode_changes;
use crate::version::Frontiers;
impl ValueEncodeRegister for Registers {
    fn key_mut(&mut self) -> &mut ValueRegister<loro_common::InternalString> {
        &mut self.key_register
    }

    fn peer_mut(&mut self) -> &mut ValueRegister<PeerID> {
        &mut self.peer_register
    }

    fn encode_tree_op(&mut self, op: &tree_op::TreeOp) -> encoding::value::Value<'static> {
        match op {
            tree_op::TreeOp::Create {
                target,
                parent,
                position,
            }
            | tree_op::TreeOp::Move {
                target,
                parent,
                position,
            } => encoding::value::Value::RawTreeMove(RawTreeMove {
                subject_peer_idx: self.peer_register.register(&target.peer),
                subject_cnt: target.counter,
                is_parent_null: parent.is_none(),
                parent_peer_idx: parent.map_or(0, |p| self.peer_register.register(&p.peer)),
                parent_cnt: parent.map_or(0, |p| p.counter),
                position_idx: self.position_register.register(position),
            }),
            tree_op::TreeOp::Delete { target } => {
                let parent = TreeID::delete_root();
                encoding::value::Value::RawTreeMove(RawTreeMove {
                    subject_peer_idx: self.peer_register.register(&target.peer),
                    subject_cnt: target.counter,
                    is_parent_null: false,
                    parent_peer_idx: self.peer_register.register(&parent.peer),
                    parent_cnt: parent.counter,
                    position_idx: 0,
                })
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChangesBlockHeader {
    pub peer: PeerID,
    pub counter: Counter,
    pub n_changes: usize,
    pub peers: Vec<PeerID>,
    /// This has n + 1 elements, where counters[n] is the end counter of the
    /// last change in the block.
    ///
    /// You can infer the size of kth change by taking counters[k + 1] - counters[k]
    pub counters: Vec<Counter>,
    /// This has n elements
    pub lamports: Vec<Lamport>,
    pub deps_groups: Vec<Frontiers>,
    pub keys: OnceCell<Vec<InternalString>>,
    pub cids: OnceCell<Vec<ContainerID>>,
}

fn decode_encoded_block(bytes: &[u8]) -> LoroResult<EncodedBlock<'_>> {
    postcard::from_bytes(bytes)
        .map_err(|e| LoroError::DecodeError(format!("Decode block error {e}").into_boxed_str()))
}

pub fn decode_header(m_bytes: &[u8]) -> LoroResult<ChangesBlockHeader> {
    let doc = decode_encoded_block(m_bytes)?;
    decode_header_from_doc(&doc)
}

// MARK: decode_block_from_doc
fn decode_header_from_doc(doc: &EncodedBlock) -> Result<ChangesBlockHeader, LoroError> {
    let EncodedBlock {
        n_changes,
        header,
        counter_len,
        counter_start,
        lamport_len,
        lamport_start,
        ..
    } = doc;
    let ans: ChangesBlockHeader = decode_changes_header(
        header,
        *n_changes as usize,
        Counter::try_from(*counter_start).map_err(|_| LoroError::DecodeDataCorruptionError)?,
        Counter::try_from(*counter_len).map_err(|_| LoroError::DecodeDataCorruptionError)?,
        *lamport_start,
        *lamport_len,
    )?;
    Ok(ans)
}

#[columnar(vec, ser, de, iterable)]
#[derive(Debug, Clone)]
struct EncodedOp {
    #[columnar(strategy = "DeltaRle")]
    container_index: u32,
    #[columnar(strategy = "DeltaRle")]
    prop: i32,
    #[columnar(strategy = "Rle")]
    value_type: u8,
    #[columnar(strategy = "Rle")]
    len: u32,
}

#[columnar(ser, de)]
struct EncodedOps {
    #[columnar(class = "vec", iter = "EncodedOp")]
    ops: Vec<EncodedOp>,
}

#[columnar(ser, de)]
struct EncodedDeleteStartIds {
    #[columnar(class = "vec", iter = "EncodedDeleteStartId")]
    delete_start_ids: Vec<EncodedDeleteStartId>,
}

struct ValueDecodeArena<'a> {
    peers: &'a [PeerID],
    keys: &'a [InternalString],
}

impl ValueDecodedArenasTrait for ValueDecodeArena<'_> {
    fn keys(&self) -> &[InternalString] {
        self.keys
    }

    fn peers(&self) -> &[PeerID] {
        self.peers
    }
}

/// Read the counter and lamport ranges from the first fields of an encoded block
/// without decoding the rest.
///
/// The block is a postcard-encoded [`EncodedBlock`], whose leading `u32` fields are
/// varints, so they can be read as LEB128 in declaration order. There is no version
/// prefix: reading one shifted every field and broke lamport lookups on blocks that
/// only live in the KV store (`ChangeStore::get_change_by_lamport_lte`).
pub fn decode_block_range(
    mut bytes: &[u8],
) -> LoroResult<((Counter, Counter), (Lamport, Lamport))> {
    fn read_varint<T: TryFrom<u64>>(bytes: &mut &[u8], name: &str) -> LoroResult<T> {
        let v = leb128::read::unsigned(bytes).map_err(|e| {
            LoroError::DecodeError(format!("Failed to read {name}: {e}").into_boxed_str())
        })?;
        T::try_from(v).map_err(|_| LoroError::DecodeDataCorruptionError)
    }
    let counter_start: Counter = read_varint(&mut bytes, "counter start")?;
    let counter_len: Counter = read_varint(&mut bytes, "counter length")?;
    let lamport_start: Lamport = read_varint(&mut bytes, "lamport start")?;
    let lamport_len: Lamport = read_varint(&mut bytes, "lamport length")?;
    Ok((
        (
            counter_start,
            counter_start
                .checked_add(counter_len)
                .ok_or(LoroError::DecodeDataCorruptionError)?,
        ),
        (
            lamport_start,
            lamport_start
                .checked_add(lamport_len)
                .ok_or(LoroError::DecodeDataCorruptionError)?,
        ),
    ))
}

/// Read `(lamport, timestamp)` for `id` from an encoded block without decoding
/// ops, values, keys, or container IDs, and without registering anything in `SharedArena`.
pub(super) fn decode_lamport_and_timestamp_at(
    bytes: &[u8],
    id: ID,
    header: Option<&ChangesBlockHeader>,
) -> LoroResult<Option<(Lamport, Timestamp)>> {
    let doc = decode_encoded_block(bytes)?;
    let n_changes = doc.n_changes as usize;
    if n_changes == 0 || n_changes - 1 > doc.header.len() {
        return Err(LoroError::DecodeDataCorruptionError);
    }

    let (change_idx, lamport) = if let Some(header) = header {
        if n_changes != header.n_changes {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        if header.peer != id.peer {
            return Ok(None);
        }
        let start = *header
            .counters
            .first()
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        let end = *header
            .counters
            .last()
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        if id.counter < start || id.counter >= end {
            return Ok(None);
        }
        let idx = match header.counters[..n_changes].binary_search(&id.counter) {
            Ok(i) => i,
            Err(i) => i
                .checked_sub(1)
                .ok_or(LoroError::DecodeDataCorruptionError)?,
        };
        let change_start = header.counters[idx];
        let lp = header.lamports[idx]
            .checked_add((id.counter - change_start) as Lamport)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        (idx, lp)
    } else {
        let first_counter = Counter::try_from(doc.counter_start)
            .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        let counter_len =
            Counter::try_from(doc.counter_len).map_err(|_| LoroError::DecodeDataCorruptionError)?;
        let Some(found) = decode_change_index_and_lamport_at(
            &doc.header,
            n_changes,
            first_counter,
            counter_len,
            doc.lamport_start,
            doc.lamport_len,
            id,
        )?
        else {
            return Ok(None);
        };
        found
    };

    let (timestamp, _) = decode_nth_delta_of_delta_i64(&doc.change_meta, n_changes, change_idx)?;
    let timestamp = timestamp.ok_or(LoroError::DecodeDataCorruptionError)?;
    Ok(Some((lamport, timestamp)))
}

fn decode_cids_for_header<'a>(
    doc: &EncodedBlock<'_>,
    header: &'a ChangesBlockHeader,
) -> LoroResult<&'a [ContainerID]> {
    if let Some(cids) = header.cids.get() {
        return Ok(cids.as_slice());
    }
    let keys = header
        .keys
        .get_or_try_init(|| decode_keys(doc.keys.as_ref()))?;
    let decode_arena = ValueDecodeArena {
        peers: &header.peers,
        keys,
    };
    let cids = header.cids.get_or_try_init(|| {
        ContainerArena::decode(doc.cids.as_ref())?
            .iter()
            .map(|x| x.as_container_id(&decode_arena))
            .try_collect()
    })?;
    Ok(cids.as_slice())
}

pub(super) fn decode_block_cids(bytes: &[u8]) -> LoroResult<Vec<ContainerID>> {
    let doc = decode_encoded_block(bytes)?;
    let header = decode_header_from_doc(&doc)?;
    decode_cids_for_header(&doc, &header)?;
    Ok(header.cids.into_inner().unwrap_or_default())
}

pub(crate) fn decode_cids_in_header<'a>(
    bytes: &[u8],
    header: &'a ChangesBlockHeader,
) -> LoroResult<&'a [ContainerID]> {
    if let Some(cids) = header.cids.get() {
        return Ok(cids.as_slice());
    }
    let doc = decode_encoded_block(bytes)?;
    decode_cids_for_header(&doc, header)
}

/// Visit a Text-insert-only block without building changes or allocating arena
/// strings. Other op kinds use the general decoder and semantic comparison.
/// Timestamps/messages are intentionally irrelevant to known-history equality.
pub(super) fn visit_text_insert_block(
    bytes: &[u8],
    mut on_insert: impl FnMut(Counter, &ContainerID, u32, &str, u32, &Frontiers) -> LoroResult<()>,
) -> LoroResult<bool> {
    use crate::encoding::value::{ValueKind, ValueReader};
    let doc: EncodedBlock<'_> =
        postcard::from_bytes(bytes).map_err(|_| LoroError::DecodeDataCorruptionError)?;
    let header = decode_header_from_doc(&doc)?;
    let cids = decode_cids_for_header(&doc, &header)?;
    let mut reader = ValueReader::new(&doc.values);
    let ops = serde_columnar::iter_from_bytes::<EncodedOps>(&doc.ops)?.ops;
    let mut counter = header.counter;
    let mut change_index = 0;
    for op in ops {
        let op = op?;
        if op.len == 0 {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let cid = cids
            .get(op.container_index as usize)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        if cid.container_type() != loro_common::ContainerType::Text
            || op.value_type != ValueKind::Str.to_u8()
        {
            return Ok(false);
        }
        let text = reader.read_str()?;
        if crate::encoding::str_unicode_len(text) != op.len as usize {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let implicit_deps = Frontiers::from_id(ID::new(
            header.peer,
            counter
                .checked_sub(1)
                .ok_or(LoroError::DecodeDataCorruptionError)?,
        ));
        let deps = if header.counters.get(change_index) == Some(&counter) {
            header
                .deps_groups
                .get(change_index)
                .ok_or(LoroError::DecodeDataCorruptionError)?
        } else {
            &implicit_deps
        };
        on_insert(counter, cid, op.prop as u32, text, op.len, deps)?;
        counter = counter
            .checked_add(op.len as Counter)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        if header.counters.get(change_index + 1) == Some(&counter) {
            change_index += 1;
        } else if header
            .counters
            .get(change_index + 1)
            .is_none_or(|&end| counter > end)
        {
            return Err(LoroError::DecodeDataCorruptionError);
        }
    }
    if Some(&counter) != header.counters.last() {
        return Err(LoroError::DecodeDataCorruptionError);
    }
    Ok(true)
}

// MARK: decode_block
pub fn decode_block(
    m_bytes: &[u8],
    shared_arena: &SharedArena,
    header: Option<&ChangesBlockHeader>,
) -> LoroResult<Vec<Change>> {
    let doc = decode_encoded_block(m_bytes)?;
    let header_on_stack;
    let header = if let Some(header) = header {
        header
    } else {
        header_on_stack = decode_header_from_doc(&doc)?;
        &header_on_stack
    };
    decode_block_from_doc(&doc, shared_arena, header)
}

/// One postcard parse, then the version-vector short circuit or a full decode.
pub(super) fn decode_block_bytes_once(
    bytes: &[u8],
    arena: &SharedArena,
    covered: impl FnOnce(&ChangesBlockHeader) -> bool,
) -> LoroResult<Option<Vec<Change>>> {
    let doc = decode_encoded_block(bytes)?;
    let header = decode_header_from_doc(&doc)?;
    if covered(&header) {
        return Ok(None);
    }
    Ok(Some(decode_block_from_doc(&doc, arena, &header)?))
}

fn decode_block_from_doc(
    doc: &EncodedBlock<'_>,
    shared_arena: &SharedArena,
    header: &ChangesBlockHeader,
) -> LoroResult<Vec<Change>> {
    let n_changes = doc.n_changes as usize;
    // A cached header must never allow the count in the bytes to bypass the
    // header's byte-derived bound before decoding metadata columns.
    if n_changes != header.n_changes || n_changes == 0 || n_changes - 1 > doc.header.len() {
        return Err(LoroError::DecodeDataCorruptionError);
    }
    let mut changes = Vec::with_capacity(n_changes);
    let (timestamps, bytes) = decode_delta_of_delta::<i64>(doc.change_meta.as_ref(), n_changes)?;
    let commit_msg_len_decoder = AnyRleDecoder::<u32>::new(bytes);
    let (commit_msg_lens, commit_msgs) = commit_msg_len_decoder
        .take_n_finalize(n_changes)
        .map_err(|_| LoroError::DecodeDataCorruptionError)?;
    let mut commit_msg_index = 0u32;
    let cids = decode_cids_for_header(doc, header)?;
    let keys = header
        .keys
        .get_or_try_init(|| decode_keys(doc.keys.as_ref()))?;
    let decode_arena = ValueDecodeArena {
        peers: &header.peers,
        keys,
    };
    let positions = if doc.positions.is_empty() {
        Vec::new()
    } else {
        PositionArena::decode_v2(doc.positions.as_ref())?.try_parse_to_positions()?
    };
    // Text values are substrings of `values`, so its length bounds the text.
    let mut buffers = DecodedBlockBuffers::new(doc.values.len());
    let mut value_reader = ValueReader::new(doc.values.as_ref());
    let encoded_ops_iters = serde_columnar::iter_from_bytes::<EncodedOps>(doc.ops.as_ref())?;
    let op_iter = encoded_ops_iters.ops;
    // Read delete ids lazily, like the ops: a run-length column can declare far
    // more entries than its bytes, and only the delete ops consume them.
    let mut del_iter = if doc.delete_start_ids.is_empty() {
        None
    } else {
        Some(
            serde_columnar::iter_from_bytes::<EncodedDeleteStartIds>(
                doc.delete_start_ids.as_ref(),
            )?
            .delete_start_ids,
        )
    }
    .into_iter()
    .flatten();
    for i in 0..n_changes {
        let commit_msg: Option<Arc<str>> = {
            let len = *commit_msg_lens
                .get(i)
                .ok_or(LoroError::DecodeDataCorruptionError)?;
            if len == 0 {
                None
            } else {
                let end = commit_msg_index
                    .checked_add(len)
                    .ok_or(LoroError::DecodeDataCorruptionError)?;
                if commit_msgs.len() < end as usize {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                match std::str::from_utf8(&commit_msgs[commit_msg_index as usize..end as usize]) {
                    Ok(s) => {
                        commit_msg_index = end;
                        Some(Arc::from(s))
                    }
                    Err(_) => {
                        tracing::error!("Invalid UTF8 String");
                        return LoroResult::Err(LoroError::DecodeDataCorruptionError);
                    }
                }
            }
        };
        changes.push(Change {
            ops: Default::default(),
            deps: header
                .deps_groups
                .get(i)
                .ok_or(LoroError::DecodeDataCorruptionError)?
                .clone(),
            id: ID::new(
                header.peer,
                *header
                    .counters
                    .get(i)
                    .ok_or(LoroError::DecodeDataCorruptionError)?,
            ),
            lamport: *header
                .lamports
                .get(i)
                .ok_or(LoroError::DecodeDataCorruptionError)?,
            timestamp: *timestamps
                .get(i)
                .ok_or(LoroError::DecodeDataCorruptionError)? as Timestamp,
            commit_msg,
        })
    }

    // Header cids are valid. Registering them before the op loop keeps their
    // indices if a later op fails; a failed import does not reuse indices.
    let c_idxs = shared_arena.register_containers(cids);
    let mut counter = doc.counter_start as Counter;
    let mut change_index = 0;
    let peer = header.peer;
    // Pending list slices cannot be merged until `take_pending_values` fills
    // them (#1197). Push unmerged, patch, then coalesce.
    let mut pending_patches: smallvec::SmallVec<[(usize, usize, u32); 8]> =
        smallvec::SmallVec::new();
    for op in op_iter {
        let EncodedOp {
            container_index,
            prop,
            value_type,
            len,
        } = op?;
        // Check the range before decoding a value or consuming a delete id.
        // A run of zero-length ops would never advance to the next change.
        let change_end = *header
            .counters
            .get(change_index + 1)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        let next_counter = Counter::try_from(len)
            .ok()
            .filter(|&len| len > 0)
            .and_then(|len| counter.checked_add(len))
            .filter(|&end| end <= change_end)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        let value = Value::decode(
            ValueKind::from_u8(value_type),
            &mut value_reader,
            &decode_arena,
            ID::new(peer, counter),
        )?;

        let cid = cids
            .get(container_index as usize)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        let pending_before = buffers.pending_insert_count();
        let content = decode_op(
            cid,
            value,
            &mut del_iter,
            &mut buffers,
            &decode_arena,
            &positions,
            prop,
            ID::new(peer, counter),
        )?;

        // The op's counters come from `len`, so its content must be exactly that
        // long. Otherwise its counters overlap the ops after it, or skip ones
        // no op holds (loro-dev/loro#1293). A list insert whose values arrive
        // later is checked when they are patched in.
        if buffers.pending_insert_count() == pending_before && content.atom_len() != len as usize {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let c_idx = *c_idxs
            .get(container_index as usize)
            .ok_or(LoroError::DecodeDataCorruptionError)?;
        let op = Op {
            counter,
            container: c_idx,
            content,
        };

        if change_index >= changes.len() {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let decoded_ops = changes[change_index].ops.vec_mut();
        let op_index = decoded_ops.len();
        decoded_ops.push(op);
        if buffers.pending_insert_count() != pending_before {
            pending_patches.push((change_index, op_index, len));
        }
        counter = next_counter;
        if counter == change_end {
            change_index += 1;
        }
    }
    if change_index != changes.len() {
        return Err(LoroError::DecodeDataCorruptionError);
    }
    if let Some((from, to)) = buffers.take_pending_values() {
        for (change_index, op_index, len) in pending_patches {
            match &mut changes[change_index].ops.vec_mut()[op_index].content {
                InnerContent::List(InnerListOp::Insert { slice, .. }) => {
                    slice.replace_buffer(&from, &to);
                    if slice.len() != len as usize {
                        return Err(LoroError::DecodeDataCorruptionError);
                    }
                }
                _ => unreachable!("pending insert was not a list insert"),
            }
        }
    }
    for change in &mut changes {
        coalesce_decoded_ops(&mut change.ops);
    }
    Ok(changes)
}

fn coalesce_decoded_ops(ops: &mut rle::RleVec<[Op; 1]>) {
    use rle::Mergable;
    let raw = ops.vec_mut();
    if raw.len() > 1 {
        let mut write = 0;
        for read in 1..raw.len() {
            let (head, tail) = raw.split_at_mut(read);
            if head[write].is_mergable(&tail[0], &()) {
                head[write].merge(&tail[0], &());
            } else {
                write += 1;
                if write != read {
                    raw.swap(write, read);
                }
            }
        }
        raw.truncate(write + 1);
    }
    if raw.capacity() > raw.len() {
        raw.shrink_to_fit();
    }
}

#[cfg(test)]
mod test {
    use std::{borrow::Cow, panic::AssertUnwindSafe};

    use loro_common::ContainerType;

    use crate::encoding::value::{EncodedTreeMove, Value};
    use crate::{cursor::PosType, loro::ExportMode, IdSpan, LoroDoc};

    use super::*;

    #[test]
    fn reused_values_buffer_matches_postcard_at_length_boundaries() {
        let source = LoroDoc::new_auto_commit();
        source.set_peer_id(1).unwrap();
        source.get_text("text").insert_unicode(0, "🌏").unwrap();
        source.commit_then_renew();
        let oplog = source.oplog().lock();
        let change = oplog.change_store().get_change(ID::new(1, 0)).unwrap();
        let bytes = encode_block(std::slice::from_ref(&*change), &oplog.arena);
        for len in [0, 1, 127, 128, 16383, 16384, 65536, 2_097_151, 2_097_152] {
            let mut block: EncodedBlock<'_> = postcard::from_bytes(&bytes).unwrap();
            block.values = Cow::Owned((0..len).map(|i| i as u8).collect());
            let expected = postcard::to_allocvec(&block).unwrap();
            assert_eq!(encode_with_value_buffer(block), expected);
        }
    }

    #[test]
    fn cached_header_does_not_trust_modified_metadata_count() {
        let source = LoroDoc::new_auto_commit();
        source.set_peer_id(1).unwrap();
        source.get_text("text").insert_unicode(0, "x").unwrap();
        source.commit_then_renew();
        let oplog = source.oplog().lock();
        let change = oplog.change_store().get_change(ID::new(1, 0)).unwrap();
        let bytes = encode_block(std::slice::from_ref(&*change), &oplog.arena);
        let header = decode_header(&bytes).unwrap();
        let mut block: EncodedBlock<'_> = postcard::from_bytes(&bytes).unwrap();
        block.n_changes = u32::MAX;
        let damaged = postcard::to_allocvec(&block).unwrap();
        assert!(decode_block(&damaged, &SharedArena::new(), Some(&header)).is_err());
        assert!(decode_header(&damaged).is_err());
    }

    #[test]
    fn damaged_header_and_metadata_columns_return_without_panicking() {
        let source = LoroDoc::new_auto_commit();
        source.set_peer_id(1).unwrap();
        source.get_text("text").insert_unicode(0, "a").unwrap();
        source.commit_then_renew();
        source.get_text("text").insert_unicode(1, "b").unwrap();
        source.commit_then_renew();
        let oplog = source.oplog().lock();
        let changes: Vec<_> = [0, 1]
            .into_iter()
            .map(|counter| {
                (*oplog
                    .change_store()
                    .get_change(ID::new(1, counter))
                    .unwrap())
                .clone()
            })
            .collect();
        let bytes = encode_block(&changes, &oplog.arena);
        for metadata in [false, true] {
            let block: EncodedBlock<'_> = postcard::from_bytes(&bytes).unwrap();
            let column = if metadata {
                &block.change_meta
            } else {
                &block.header
            };
            for end in 0..column.len() {
                let mut damaged: EncodedBlock<'_> = postcard::from_bytes(&bytes).unwrap();
                if metadata {
                    damaged.change_meta = column[..end].into();
                } else {
                    damaged.header = column[..end].into();
                }
                let damaged = postcard::to_allocvec(&damaged).unwrap();
                assert!(decode_block(&damaged, &SharedArena::new(), None).is_err());
            }
            for index in 0..column.len() {
                for value in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut mutated = column.to_vec();
                    mutated[index] = value;
                    let mut damaged: EncodedBlock<'_> = postcard::from_bytes(&bytes).unwrap();
                    if metadata {
                        damaged.change_meta = mutated.into();
                    } else {
                        damaged.header = mutated.into();
                    }
                    let damaged = postcard::to_allocvec(&damaged).unwrap();
                    // Some mutations remain valid; neither outcome may panic.
                    let _ = decode_block(&damaged, &SharedArena::new(), None);
                }
            }
        }
    }

    #[test]
    fn decoded_changes_keep_no_spare_op_capacity() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let text = doc.get_text("text");
        // Each insert lands before the previous one, so no two of them merge into one op.
        for _ in 0..9 {
            text.insert(0, "x", PosType::Unicode).unwrap();
        }
        doc.commit_then_renew();
        let changes = doc.oplog().lock().change_store().get_change(ID::new(1, 0));
        let change = changes.unwrap();
        let bytes = encode_block(std::slice::from_ref(&*change), &doc.oplog().lock().arena);

        let decoded = decode_block(&bytes, &SharedArena::new(), None).unwrap();

        let ops = decoded[0].ops.vec();
        assert_eq!(ops.len(), 9);
        assert_eq!(ops.capacity(), ops.len());
    }

    #[test]
    fn block_range_rejects_overflow_instead_of_panicking_on_external_bytes() {
        for fields in [
            [u64::MAX, 0, 0, 0],
            [Counter::MAX as u64, 1, 0, 0],
            [0, u64::MAX, 0, 0],
            [0, 0, Lamport::MAX as u64, 1],
        ] {
            let mut bytes = Vec::new();
            for field in fields {
                leb128::write::unsigned(&mut bytes, field).unwrap();
            }
            assert!(decode_block_range(&bytes).is_err());
        }
    }

    /// Blocks written by older versions or by loro.js can hold adjacent list
    /// inserts that the current rules merge while decoding. A one-value insert
    /// followed by a larger one used to merge with a slice whose values were not
    /// decoded yet, and panicked (loro-dev/loro#1197 CI, loro.js differential).
    #[test]
    fn decode_block_with_unmerged_adjacent_list_inserts() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        doc.get_list("list").insert(0, "a").unwrap();
        doc.commit_then_renew();

        let oplog = doc.oplog.lock();
        let mut changes = Vec::new();
        oplog
            .change_store()
            .visit_all_changes(&mut |change| changes.push(change.clone()));
        assert_eq!(changes.len(), 1);
        let mut change = changes.pop().unwrap();
        let first = change.ops.vec()[0].clone();
        let mut second = first.clone();
        second.counter = 1;
        second.content = InnerContent::List(InnerListOp::Insert {
            slice: crate::op::ValueSlice::new(vec!["b".into(), "c".into()]),
            pos: 1,
        });
        // Bypass `RleVec::push`, which would merge the two ops.
        change.ops.vec_mut().push(second);
        let bytes = encode_block(&[change], &oplog.arena);

        let decoded = decode_block(&bytes, &oplog.arena, None).unwrap();
        let mut values = Vec::new();
        for op in decoded[0].ops.iter() {
            let InnerContent::List(InnerListOp::Insert { slice, .. }) = &op.content else {
                unreachable!()
            };
            values.extend_from_slice(slice.as_slice());
        }
        assert_eq!(values, vec!["a".into(), "b".into(), "c".into()]);
    }

    #[test]
    fn decode_block_rejects_corrupt_payload_without_panic() {
        let doc = LoroDoc::new_auto_commit();
        doc.get_map("map").insert("x", 100).unwrap();
        doc.commit_then_renew();

        let oplog = doc.oplog.lock();
        let mut changes = Vec::new();
        oplog
            .change_store()
            .visit_all_changes(&mut |change| changes.push(change.clone()));
        let block_bytes = encode_block(&changes, &oplog.arena);
        let mut encoded: EncodedBlock = postcard::from_bytes(&block_bytes).unwrap();
        encoded.change_meta = Cow::Owned(vec![0x80]);
        let corrupt = postcard::to_allocvec(&encoded).unwrap();

        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            decode_block(&corrupt, &oplog.arena, None)
        }));
        assert!(result.is_ok(), "corrupt block payload should not panic");
        assert!(result.unwrap().is_err());
    }

    #[test]
    fn cold_text_reader_errors_fall_back_without_recording_parse_failures() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        doc.set_change_merge_interval(-1);
        doc.get_text("t").insert_unicode(0, "ab").unwrap();
        doc.commit_then_renew();
        doc.get_text("t").insert_unicode(2, "c").unwrap();
        doc.commit_then_renew();
        let oplog = doc.oplog.lock();
        let mut changes = Vec::new();
        oplog
            .change_store()
            .visit_all_changes(&mut |change| changes.push(change.clone()));
        assert_eq!(changes.len(), 2);
        let block_bytes = encode_block(&changes, &oplog.arena);

        for crosses_change_boundary in [false, true] {
            let mut encoded: EncodedBlock = postcard::from_bytes(&block_bytes).unwrap();
            if crosses_change_boundary {
                // The header starts with a peer count, peer IDs, then the first
                // change's atom length. Move its end from counter 2 to counter 1
                // while keeping the two-character insert and total range intact.
                let mut header = encoded.header.as_ref();
                let peers = leb128::read::unsigned(&mut header).unwrap() as usize;
                let length_offset = encoded.header.len() - header.len() + peers * 8;
                assert_eq!(encoded.header[length_offset], 2);
                encoded.header.to_mut()[length_offset] = 1;
            } else {
                // A text op whose encoded length differs from its text is
                // corrupt for both readers (loro-dev/loro#1293).
                let mut ops: EncodedOps = serde_columnar::from_bytes(&encoded.ops).unwrap();
                ops.ops[0].len = 1;
                encoded.ops = Cow::Owned(serde_columnar::to_vec(&ops).unwrap());
                let bytes = postcard::to_allocvec(&encoded).unwrap();
                assert!(visit_text_insert_block(&bytes, |_, _, _, _, _, _| Ok(())).is_err());
                assert!(decode_block(&bytes, &SharedArena::new(), None).is_err());
                continue;
            }
            // An op that runs past the end of its change is corrupt for both
            // readers too.
            let bytes = postcard::to_allocvec(&encoded).unwrap();
            assert!(visit_text_insert_block(&bytes, |_, _, _, _, _, _| Ok(())).is_err());
            assert!(decode_block(&bytes, &SharedArena::new(), None).is_err());

            let store = crate::oplog::ChangeStore::new_for_test();
            let id = ID::new(1, 0);
            store
                .external_kv
                .lock()
                .set(&id.to_bytes(), bytes.clone().into());
            let mut visits = 0;
            assert!(!store
                .check_text_insert_block(&bytes, |_, _, _, _, _, _| {
                    visits += 1;
                    // Even a mismatch before a later reader error must fall back.
                    Err(LoroError::UsedOpID { id })
                })
                .unwrap());
            if crosses_change_boundary {
                assert_eq!(visits, 1);
            }
            // The cold reader records nothing; the normal parser decides.
            assert!(store.corrupt_block_error().is_ok());
            assert!(store.get_change(id).is_none());
            assert!(store.corrupt_block_error().is_err());
        }
    }

    /// A list insert with several values and an out-of-range position must be
    /// rejected. The error message formats the op, which read its values before
    /// the block's value buffer was filled, and panicked under the op log lock
    /// (loro-dev/loro#1197 review).
    #[test]
    fn invalid_position_of_multi_value_list_insert_is_rejected() {
        for kind in [ContainerType::List, ContainerType::MovableList] {
            let value_arena = ValueDecodeArena {
                peers: &[1],
                keys: &[],
            };
            let result = decode_op(
                &ContainerID::new_root("list", kind),
                Value::LoroValue(vec![1_i64, 2].into()),
                &mut std::iter::empty(),
                &mut DecodedBlockBuffers::new(0),
                &value_arena,
                &[],
                -1,
                ID::new(1, 0),
            );
            assert!(matches!(result, Err(LoroError::DecodeError(_))));
        }

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let list = doc.get_list("list");
        list.push(1).unwrap();
        list.push(2).unwrap();
        doc.commit_then_renew();
        let block = {
            let oplog = doc.oplog.lock();
            let mut changes = Vec::new();
            oplog
                .change_store()
                .visit_all_changes(&mut |change| changes.push(change.clone()));
            let InnerContent::List(InnerListOp::Insert { slice, pos }) =
                &mut changes[0].ops.vec_mut()[0].content
            else {
                unreachable!()
            };
            assert_eq!(slice.len(), 2);
            *pos = u32::MAX;
            encode_block(&changes, &oplog.arena)
        };
        let update = encoding::encode_with(encoding::EncodeMode::FastUpdates, &mut |ans| {
            leb128::write::unsigned(ans, block.len() as u64).unwrap();
            ans.extend_from_slice(&block);
            Ok(())
        })
        .unwrap();

        let target = LoroDoc::new_auto_commit();
        assert!(target.import(&update).is_err());
        target.get_list("list").push(3).unwrap();
        target.commit_then_renew();
        assert_eq!(
            crate::ToJson::to_json(&target.get_deep_value()),
            r#"{"list":[3]}"#
        );
    }

    #[test]
    fn tree_move_payload_is_rejected_without_panic() {
        let value_arena = ValueDecodeArena {
            peers: &[1],
            keys: &[],
        };
        let cid = ContainerID::Root {
            name: "tree".into(),
            container_type: ContainerType::Tree,
        };
        let value = Value::TreeMove(EncodedTreeMove {
            target_idx: 0,
            is_parent_null: true,
            parent_idx: 0,
            position: 0,
        });
        let mut deletes = std::iter::empty();

        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            decode_op(
                &cid,
                value,
                &mut deletes,
                &mut DecodedBlockBuffers::new(0),
                &value_arena,
                &[],
                0,
                ID::new(1, 0),
            )
        }));

        assert!(result.is_ok(), "tree move payload should not panic");
        assert!(matches!(
            result.unwrap(),
            Err(LoroError::DecodeDataCorruptionError)
        ));
    }

    #[test]
    pub fn encode_single_text_edit() {
        let doc = LoroDoc::new();
        doc.start_auto_commit();
        doc.get_map("map").insert("x", 100).unwrap();
        // doc.get_text("text").insert(0, "Hi").unwrap();
        // let node = doc.get_tree("tree").create(None).unwrap();
        // doc.get_tree("tree").create(node).unwrap();
        diagnose(&doc);
        doc.get_map("map").insert("y", 20).unwrap();
        diagnose(&doc);
        doc.get_map("map").insert("z", 1000).unwrap();
        diagnose(&doc);
        doc.get_text("text")
            .insert(0, "Hello", PosType::Unicode)
            .unwrap();
        diagnose(&doc);
        doc.get_text("text")
            .insert(2, "He", PosType::Unicode)
            .unwrap();
        diagnose(&doc);
        doc.get_text("text").delete(1, 4, PosType::Unicode).unwrap();
        diagnose(&doc);
        doc.get_text("text").delete(0, 2, PosType::Unicode).unwrap();
        diagnose(&doc);
    }

    #[test]
    fn single_span_export_round_trips_each_character() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let text = doc.get_text("text");
        for i in 0..32 {
            text.insert_unicode(i, "a").unwrap();
        }
        let value = doc.get_deep_value();
        let fresh = LoroDoc::new();
        for i in 0..32 {
            let span = IdSpan::new(1, i, i + 1);
            let bytes = doc
                .export(ExportMode::updates_in_range(std::slice::from_ref(&span)))
                .unwrap();
            fresh.import(&bytes).unwrap();
        }
        assert_eq!(fresh.get_deep_value(), value);
        let again = fresh.export(ExportMode::all_updates()).unwrap();
        let third = LoroDoc::new();
        third.import(&again).unwrap();
        assert_eq!(third.get_deep_value(), value);
    }

    #[test]
    fn single_op_local_update_matches_general_encoder_across_edges() {
        use crate::handler::HandlerTrait;

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let receiver = LoroDoc::new();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let captured_clone = captured.clone();
        let _sub = doc.subscribe_local_update(Box::new(move |bytes| {
            captured_clone.lock().unwrap().push(bytes.to_vec());
            true
        }));

        let map = doc.get_map("map");
        let text = doc.get_text("text");
        for (i, ts) in [0i64, 1, -1, -123456789, i64::MIN, i64::MAX]
            .into_iter()
            .enumerate()
        {
            doc.set_next_commit_options(
                crate::loro::CommitOptions::new()
                    .timestamp(ts)
                    .commit_msg(&format!("msg-{i}")),
            );
            map.insert(&format!("k{i}"), i as i64).unwrap();
            doc.commit_then_renew();
        }

        // Trigger self_dep = true and delete ops
        text.insert_unicode(0, "hello world").unwrap();
        doc.commit_then_renew();
        text.delete(1, 3, PosType::Unicode).unwrap();
        doc.commit_then_renew();

        // Trigger foreign peer inside ContainerID
        let peer2 = LoroDoc::new_auto_commit();
        peer2.set_peer_id(2).unwrap();
        let sub_map = peer2
            .get_map("root")
            .insert_container("child", crate::MapHandler::new_detached())
            .unwrap();
        sub_map.insert("a", 1).unwrap();
        let peer2_snap = peer2.export(ExportMode::Snapshot).unwrap();
        doc.import(&peer2_snap).unwrap();
        receiver.import(&peer2_snap).unwrap();
        let imported_child = doc.get_map(sub_map.id());
        imported_child.insert("b", 2).unwrap();
        doc.commit_then_renew();

        let updates = captured.lock().unwrap();
        assert!(!updates.is_empty());
        for u in updates.iter() {
            receiver.import(u).unwrap();
        }
        assert_eq!(receiver.get_deep_value(), doc.get_deep_value());
    }

    /// The block holding peer 1's change at `counter`.
    fn change_block(doc: &LoroDoc, counter: Counter) -> Vec<u8> {
        let oplog = doc.oplog().lock();
        let change = oplog
            .change_store()
            .get_change(ID::new(1, counter))
            .unwrap();
        encode_block(std::slice::from_ref(&*change), &oplog.arena)
    }

    /// `bytes` with its op column (and delete id column, if given) replaced.
    fn replace_ops(
        bytes: &[u8],
        ops: Vec<EncodedOp>,
        delete_start_ids: Option<Vec<EncodedDeleteStartId>>,
    ) -> Vec<u8> {
        let mut block: EncodedBlock<'_> = postcard::from_bytes(bytes).unwrap();
        block.ops = Cow::Owned(serde_columnar::to_vec(&EncodedOps { ops }).unwrap());
        if let Some(delete_start_ids) = delete_start_ids {
            block.delete_start_ids = Cow::Owned(
                serde_columnar::to_vec(&EncodedDeleteStartIds { delete_start_ids }).unwrap(),
            );
        }
        postcard::to_allocvec(&block).unwrap()
    }

    /// A block holding one change of peer 1 at counter 1: a map deletion, or a
    /// one-character text deletion.
    fn deletion_block(text: bool) -> Vec<u8> {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        doc.set_change_merge_interval(-1);
        if text {
            doc.get_text("t").insert_unicode(0, "a").unwrap();
            doc.commit_then_renew();
            doc.get_text("t").delete_unicode(0, 1).unwrap();
        } else {
            doc.get_map("m").insert("k", 1).unwrap();
            doc.commit_then_renew();
            doc.get_map("m").delete("k").unwrap();
        }
        doc.commit_then_renew();
        change_block(&doc, 1)
    }

    /// The block's ops, and its delete ids, decoded as columns.
    fn op_columns(bytes: &[u8]) -> (Vec<EncodedOp>, Vec<EncodedDeleteStartId>) {
        let block: EncodedBlock<'_> = postcard::from_bytes(bytes).unwrap();
        let ops: EncodedOps = serde_columnar::from_bytes(&block.ops).unwrap();
        let delete_start_ids = if block.delete_start_ids.is_empty() {
            Vec::new()
        } else {
            serde_columnar::from_bytes::<EncodedDeleteStartIds>(&block.delete_start_ids)
                .unwrap()
                .delete_start_ids
        };
        (ops.ops, delete_start_ids)
    }

    /// Run-length columns can declare many identical ops in a few bytes. An op
    /// of length zero takes no counter, so the block's counter range would not
    /// bound how many of them are decoded. Such ops must be refused.
    #[test]
    fn zero_length_ops_are_rejected() {
        const N: usize = 1_000_000;
        for text in [false, true] {
            let bytes = deletion_block(text);
            assert!(decode_block(&bytes, &SharedArena::new(), None).is_ok());
            let (ops, delete_start_ids) = op_columns(&bytes);
            assert_eq!(ops.len(), 1);
            let mut op = ops[0].clone();
            op.len = 0;
            let delete_start_ids = text.then(|| {
                let mut id = delete_start_ids[0].clone();
                id.len = 0;
                vec![id; N]
            });
            let crafted = replace_ops(&bytes, vec![op; N], delete_start_ids);
            assert!(crafted.len() < 200, "{}", crafted.len());
            assert!(decode_block(&crafted, &SharedArena::new(), None).is_err());
            assert!(visit_text_insert_block(&crafted, |_, _, _, _, _, _| Ok(())).is_err());
        }
    }

    /// The ops of a block must cover its counter range exactly: no more, so a
    /// long run of ops is refused at the end of the range, and no less.
    #[test]
    fn ops_must_cover_the_block_counter_range() {
        // More ops than the range holds.
        let bytes = deletion_block(false);
        let (ops, _) = op_columns(&bytes);
        let crafted = replace_ops(&bytes, vec![ops[0].clone(); 1_000_000], None);
        assert!(decode_block(&crafted, &SharedArena::new(), None).is_err());

        // Fewer ops than the range holds.
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        doc.get_map("m").insert("a", 1).unwrap();
        doc.get_map("m").insert("b", 2).unwrap();
        doc.commit_then_renew();
        let bytes = change_block(&doc, 0);
        assert!(decode_block(&bytes, &SharedArena::new(), None).is_ok());
        let (ops, _) = op_columns(&bytes);
        assert_eq!(ops.len(), 2);
        let crafted = replace_ops(&bytes, ops[..1].to_vec(), None);
        assert!(decode_block(&crafted, &SharedArena::new(), None).is_err());
    }

    /// An update whose block holds zero-length ops is refused by import and by
    /// `decode_import_blob_meta`, including by a doc that holds the change it
    /// depends on. That doc stays usable and can be dropped.
    #[test]
    fn import_refuses_update_with_zero_length_ops() {
        for text in [false, true] {
            let source = LoroDoc::new_auto_commit();
            source.set_peer_id(1).unwrap();
            if text {
                source.get_text("t").insert_unicode(0, "a").unwrap();
            } else {
                source.get_map("m").insert("k", 1).unwrap();
            }
            source.commit_then_renew();
            let base = source.export(ExportMode::all_updates()).unwrap();
            let vv = source.oplog_vv();
            if text {
                source.get_text("t").delete_unicode(0, 1).unwrap();
            } else {
                source.get_map("m").delete("k").unwrap();
            }
            source.commit_then_renew();
            let update = source.export(ExportMode::updates(&vv)).unwrap();

            // Header, then one length-prefixed block.
            let mut body = &update[22..];
            let len = leb128::read::unsigned(&mut body).unwrap() as usize;
            assert_eq!(body.len(), len);
            let (ops, delete_start_ids) = op_columns(body);
            let mut op = ops[0].clone();
            op.len = 0;
            let delete_start_ids = text.then(|| {
                let mut id = delete_start_ids[0].clone();
                id.len = 0;
                vec![id; 1_000_000]
            });
            let block = replace_ops(body, vec![op; 1_000_000], delete_start_ids);
            let mut crafted = update[..22].to_vec();
            leb128::write::unsigned(&mut crafted, block.len() as u64).unwrap();
            crafted.extend_from_slice(&block);
            let sum = xxhash_rust::xxh32::xxh32(&crafted[20..], u32::from_le_bytes(*b"LORO"));
            crafted[16..20].copy_from_slice(&sum.to_le_bytes());

            assert!(LoroDoc::decode_import_blob_meta(&crafted, true).is_err());
            assert!(LoroDoc::new().import(&crafted).is_err());
            let doc = LoroDoc::new_auto_commit();
            doc.import(&base).unwrap();
            let value = doc.get_deep_value();
            assert!(doc.import(&crafted).is_err());
            assert_eq!(doc.get_deep_value(), value);
            doc.import(&update).unwrap();
            assert_eq!(doc.get_deep_value(), source.get_deep_value());
            drop(doc);
        }
    }

    fn diagnose(doc: &LoroDoc) {
        let bytes = doc.export(ExportMode::all_updates()).unwrap();
        println!("Old Update bytes {:?}", dev_utils::ByteSize(bytes.len()));

        let bytes = doc.export(ExportMode::all_updates()).unwrap();
        println!("Update bytes {:?}", dev_utils::ByteSize(bytes.len()));
        // assert!(bytes.len() < 30);

        let bytes = doc.export(ExportMode::Snapshot).unwrap();
        println!("Snapshot bytes {:?}", dev_utils::ByteSize(bytes.len()));
        // assert!(bytes.len() < 30);

        let json = doc
            .export_json_updates(&Default::default(), &doc.oplog_vv(), true)
            .unwrap();
        let json_string = serde_json::to_string(&json.changes).unwrap();
        println!(
            "JSON string bytes {:?}",
            dev_utils::ByteSize(json_string.len())
        );
        let bytes = postcard::to_allocvec(&json.changes).unwrap();
        println!("JSON update bytes {:?}", dev_utils::ByteSize(bytes.len()));
        println!("\n\n")
    }
}
