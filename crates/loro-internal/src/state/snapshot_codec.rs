//! Shared fast-snapshot peer/ID encoding helpers and sequence diff bounds validation.

use std::io::Write;

use loro_common::{IdFull, Lamport, LoroError, LoroResult, PeerID};
use serde_columnar::columnar;

use crate::encoding::value_register::ValueRegister;

pub(crate) fn state_decode_error(message: impl Into<Box<str>>) -> LoroError {
    LoroError::DecodeError(message.into())
}

pub(crate) fn write_peer_table<W: Write>(peers: &[PeerID], mut w: W) {
    loro_common::write_uleb128_io(&mut w, peers.len() as u64);
    for peer in peers {
        loro_common::write_all_infallible(&mut w, &peer.to_le_bytes());
    }
}

pub(crate) fn decode_peer_table(bytes: &mut &[u8], context: &str) -> LoroResult<Vec<PeerID>> {
    let peer_num = leb128::read::unsigned(bytes)
        .map_err(|_| state_decode_error(format!("{context}: invalid peer table length")))?;
    let peer_num = usize::try_from(peer_num)
        .map_err(|_| state_decode_error(format!("{context}: peer table length overflow")))?;
    let peer_bytes_len = peer_num
        .checked_mul(std::mem::size_of::<PeerID>())
        .ok_or_else(|| state_decode_error(format!("{context}: peer table byte length overflow")))?;
    if bytes.len() < peer_bytes_len {
        return Err(state_decode_error(format!(
            "{context}: truncated peer table"
        )));
    }

    let peer_bytes = &bytes[..peer_bytes_len];
    let peers = peer_bytes
        .chunks_exact(std::mem::size_of::<PeerID>())
        .map(|chunk| {
            let mut buf = [0u8; std::mem::size_of::<PeerID>()];
            buf.copy_from_slice(chunk);
            PeerID::from_le_bytes(buf)
        })
        .collect();
    *bytes = &bytes[peer_bytes_len..];
    Ok(peers)
}

pub(crate) fn decode_peer_from_table(
    peers: &[PeerID],
    peer_idx: usize,
    context: &str,
) -> LoroResult<PeerID> {
    peers
        .get(peer_idx)
        .copied()
        .ok_or_else(|| state_decode_error(format!("{context}: peer index out of range")))
}

pub(crate) fn read_state_leb_u64(bytes: &mut &[u8], context: &str) -> LoroResult<u64> {
    leb128::read::unsigned(bytes)
        .map_err(|_| state_decode_error(format!("{context}: invalid integer")))
}

pub(crate) fn decode_counter(counter: i32, context: &str) -> LoroResult<i32> {
    if counter < 0 {
        return Err(state_decode_error(format!("{context}: negative counter")));
    }

    Ok(counter)
}

pub(crate) fn decode_lamport_from_delta(
    counter: i32,
    lamport_sub_counter: i32,
    context: &str,
) -> LoroResult<Lamport> {
    decode_counter(counter, context)?;
    let lamport = counter
        .checked_add(lamport_sub_counter)
        .ok_or_else(|| state_decode_error(format!("{context}: lamport overflow")))?;
    u32::try_from(lamport).map_err(|_| state_decode_error(format!("{context}: negative lamport")))
}

#[inline]
pub(crate) fn encode_id_full(id: IdFull, peers: &mut ValueRegister<PeerID>) -> (usize, i32, i32) {
    (
        peers.register(&id.peer),
        id.counter,
        id.lamport as i32 - id.counter,
    )
}

#[inline]
pub(crate) fn decode_id_full(
    peers: &[PeerID],
    peer_idx: usize,
    counter: i32,
    lamport_sub_counter: i32,
    context: &str,
) -> LoroResult<IdFull> {
    let peer = decode_peer_from_table(peers, peer_idx, context)?;
    let lamport = decode_lamport_from_delta(counter, lamport_sub_counter, context)?;
    Ok(IdFull::new(peer, counter, lamport))
}

#[columnar(vec, ser, de, iterable)]
#[derive(Debug, Clone)]
pub(crate) struct ColumnarIdFull {
    #[columnar(strategy = "DeltaRle")]
    pub(crate) peer_idx: usize,
    #[columnar(strategy = "DeltaRle")]
    pub(crate) counter: i32,
    #[columnar(strategy = "DeltaRle")]
    pub(crate) lamport_sub_counter: i32,
}

impl ColumnarIdFull {
    #[inline]
    pub(crate) fn encode(id: IdFull, peers: &mut ValueRegister<PeerID>) -> Self {
        let (peer_idx, counter, lamport_sub_counter) = encode_id_full(id, peers);
        Self {
            peer_idx,
            counter,
            lamport_sub_counter,
        }
    }

    #[inline]
    pub(crate) fn decode(self, peers: &[PeerID], context: &str) -> LoroResult<IdFull> {
        decode_id_full(
            peers,
            self.peer_idx,
            self.counter,
            self.lamport_sub_counter,
            context,
        )
    }
}

pub(crate) enum SequenceOp {
    Retain(usize),
    Insert(usize),
    Delete(usize),
    Replace { insert: usize, delete: usize },
}

#[derive(Clone, Copy)]
pub(crate) enum SequenceBoundsKind {
    List,
    MovableList,
    Text,
}

impl SequenceBoundsKind {
    pub(crate) fn err(self, detail: std::fmt::Arguments<'_>) -> LoroError {
        match self {
            Self::List => LoroError::internal(format!("list diff {detail}")),
            Self::MovableList => {
                LoroError::DecodeError(format!("movable list diff {detail}").into_boxed_str())
            }
            Self::Text => LoroError::DecodeError(format!("text diff {detail}").into_boxed_str()),
        }
    }
}

pub(crate) fn check_sequence_retain(
    kind: SequenceBoundsKind,
    pos: usize,
    len: usize,
) -> LoroResult<()> {
    if pos > len {
        return Err(kind.err(format_args!("retains {pos} items but state only has {len}")));
    }
    Ok(())
}

pub(crate) fn check_sequence_delete(
    kind: SequenceBoundsKind,
    start: usize,
    delete: usize,
    len: usize,
) -> LoroResult<()> {
    check_sequence_retain(kind, start, len)?;
    if start.saturating_add(delete) > len {
        return Err(kind.err(format_args!(
            "deletes {delete} at {start} but state only has {len}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_sequence_delta_bounds(
    kind: SequenceBoundsKind,
    initial_len: usize,
    ops: impl IntoIterator<Item = SequenceOp>,
) -> LoroResult<()> {
    let mut cursor = 0usize;
    let mut projected = initial_len;
    for op in ops {
        match op {
            SequenceOp::Retain(len) => {
                cursor = cursor.saturating_add(len);
                check_sequence_retain(kind, cursor, projected)?;
            }
            SequenceOp::Insert(len) => {
                if cursor > projected {
                    return Err(kind.err(format_args!(
                        "inserts at {cursor} but state only has {projected}"
                    )));
                }
                cursor = cursor.saturating_add(len);
                projected = projected.saturating_add(len);
            }
            SequenceOp::Delete(delete) => {
                if delete > 0 {
                    check_sequence_delete(kind, cursor, delete, projected)?;
                    projected -= delete;
                }
            }
            SequenceOp::Replace { insert, delete } => {
                if delete > 0 {
                    check_sequence_delete(kind, cursor, delete, projected)?;
                    projected -= delete;
                }
                if insert > 0 {
                    cursor = cursor.saturating_add(insert);
                    projected = projected.saturating_add(insert);
                }
            }
        }
    }
    Ok(())
}
