use loro_common::{Counter, Lamport, LoroError, LoroResult, PeerID, ID};
use once_cell::sync::OnceCell;
use rle::HasLength;
use serde_columnar::{
    AnyRleDecoder, AnyRleEncoder, BoolRleDecoder, BoolRleEncoder, DeltaOfDeltaEncoder,
};

use crate::{change::Change, encoding::value_register::ValueRegister, version::Frontiers};

use super::block_encode::ChangesBlockHeader;

pub(crate) fn encode_changes(
    block: &[Change],
    peer_register: &mut ValueRegister<PeerID>,
) -> (Vec<u8>, Vec<u8>) {
    let peer = block[0].peer();
    let mut timestamp_encoder = DeltaOfDeltaEncoder::new();
    let mut lamport_encoder = DeltaOfDeltaEncoder::new();
    let mut commit_msg_len_encoder = AnyRleEncoder::<u32>::new();
    let mut commit_msgs = String::new();
    let mut dep_self_encoder = BoolRleEncoder::new();
    let mut dep_len_encoder = AnyRleEncoder::<usize>::new();
    let mut encoded_deps = EncodedDeps {
        peer_idx: AnyRleEncoder::new(),
        counter: DeltaOfDeltaEncoder::new(),
    };
    // First Counter + Change Len
    let mut lengths_bytes = Vec::new();

    for (i, c) in block.iter().enumerate() {
        let is_last = i == block.len() - 1;
        if !is_last {
            loro_common::write_uleb128(&mut lengths_bytes, c.atom_len() as u64);
            lamport_encoder
                .append(c.lamport() as i64)
                .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
        }
        timestamp_encoder
            .append(c.timestamp())
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
        if let Some(msg) = c.commit_msg.as_ref() {
            commit_msg_len_encoder
                .append(msg.len() as u32)
                .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
            commit_msgs.push_str(msg);
        } else {
            commit_msg_len_encoder
                .append(0)
                .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
        }

        let mut dep_on_self = false;
        for dep in c.deps().iter() {
            if dep.peer == peer {
                dep_on_self = true;
            } else {
                let peer_idx = peer_register.register(&dep.peer);
                encoded_deps
                    .peer_idx
                    .append(peer_idx as u32)
                    .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
                encoded_deps
                    .counter
                    .append(dep.counter as i64)
                    .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
            }
        }

        dep_self_encoder
            .append(dep_on_self)
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
        dep_len_encoder
            .append(if dep_on_self {
                c.deps().len() - 1
            } else {
                c.deps().len()
            })
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
    }

    // TODO: capacity
    let mut ans = Vec::with_capacity(block.len() * 15);
    loro_common::write_uleb128(&mut ans, peer_register.vec().len() as u64);
    ans.extend(peer_register.vec().iter().flat_map(|p| p.to_le_bytes()));
    ans.append(&mut lengths_bytes);
    ans.append(
        &mut dep_self_encoder
            .finish()
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed()),
    );
    ans.append(
        &mut dep_len_encoder
            .finish()
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed()),
    );
    ans.append(
        &mut encoded_deps
            .peer_idx
            .finish()
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed()),
    );
    ans.append(
        &mut encoded_deps
            .counter
            .finish()
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed()),
    );
    ans.append(
        &mut lamport_encoder
            .finish()
            .unwrap_or_else(|_| crate::encoding::columnar_encode_failed()),
    );

    let mut t = timestamp_encoder
        .finish()
        .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
    let mut cml = commit_msg_len_encoder
        .finish()
        .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
    let mut cms = commit_msgs.into_bytes();
    let mut meta = Vec::with_capacity(t.len() + cml.len() + cms.len());
    meta.append(&mut t);
    meta.append(&mut cml);
    meta.append(&mut cms);

    (ans, meta)
}

fn block_err(msg: &'static str) -> LoroError {
    LoroError::DecodeError(msg.into())
}

fn read_leb_u64(bytes: &mut &[u8]) -> LoroResult<u64> {
    leb128::read::unsigned(bytes)
        .map_err(|e| LoroError::DecodeError(format!("Decode block error {e}").into_boxed_str()))
}

struct HeaderColumnCursor<'a> {
    bytes: &'a [u8],
    peer_bytes: &'a [u8],
    peer_num: usize,
}

impl<'a> HeaderColumnCursor<'a> {
    fn open(mut bytes: &'a [u8], n_changes: usize) -> LoroResult<Self> {
        if n_changes == 0 {
            return Err(block_err("Decode block error: empty change block"));
        }
        let peer_num = usize::try_from(read_leb_u64(&mut bytes)?)
            .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        let peers_bytes_len = peer_num
            .checked_mul(8)
            .ok_or_else(|| block_err("Decode block error: peer length overflow"))?;
        if peer_num == 0 || bytes.len() < peers_bytes_len {
            return Err(block_err("Decode block error: invalid peer table"));
        }
        let (peer_bytes, rest) = bytes.split_at(peers_bytes_len);
        Ok(Self {
            bytes: rest,
            peer_bytes,
            peer_num,
        })
    }

    fn block_peer(&self) -> PeerID {
        PeerID::from_le_bytes(self.peer_bytes[..8].try_into().unwrap())
    }

    fn check_min_len(&self, n_changes: usize) -> LoroResult<()> {
        // Every change except the last has at least one length byte. Check before
        // any count-sized allocation, including the compressed columns below.
        if n_changes - 1 > self.bytes.len() {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        Ok(())
    }

    fn read_lengths(
        &mut self,
        n_changes: usize,
        first_counter: Counter,
        counter_len: Counter,
        mut on_change: impl FnMut(usize, Counter, Counter),
    ) -> LoroResult<Counter> {
        if counter_len < 0 {
            return Err(block_err("Decode block error: invalid counter length"));
        }
        self.check_min_len(n_changes)?;
        let mut cur_counter = first_counter;
        let mut known_len: Counter = 0;
        for idx in 0..n_changes - 1 {
            let len = Counter::try_from(read_leb_u64(&mut self.bytes)?)
                .map_err(|_| LoroError::DecodeDataCorruptionError)?;
            known_len = known_len
                .checked_add(len)
                .ok_or_else(|| block_err("Decode block error: counter length overflow"))?;
            let next_counter = cur_counter
                .checked_add(len)
                .ok_or_else(|| block_err("Decode block error: counter overflow"))?;
            on_change(idx, cur_counter, next_counter);
            cur_counter = next_counter;
        }
        let last_len = counter_len
            .checked_sub(known_len)
            .filter(|&l| l >= 0)
            .ok_or_else(|| block_err("Decode block error: invalid counter length"))?;
        let final_counter = cur_counter
            .checked_add(last_len)
            .ok_or_else(|| block_err("Decode block error: counter overflow"))?;
        on_change(n_changes - 1, cur_counter, final_counter);
        Ok(last_len)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_deps_and_lamports<S>(
        self,
        n_changes: usize,
        lamport_start: Lamport,
        lamport_len: Lamport,
        last_len: Counter,
        on_deps: impl FnOnce(&[bool], &[usize], &[usize]) -> LoroResult<S>,
        mut on_dep_counter: impl FnMut(&mut S, usize, Counter, &[usize], &[usize]),
        mut on_lamport: impl FnMut(usize, Lamport),
    ) -> LoroResult<(S, Lamport)> {
        let invalid_deps = || block_err("Decode block error: invalid deps");
        let (dep_self, bytes) = BoolRleDecoder::new(self.bytes)
            .take_n_finalize(n_changes)
            .map_err(|_| invalid_deps())?;
        let (deps_len, bytes) = AnyRleDecoder::<usize>::new(bytes)
            .take_n_finalize(n_changes)
            .map_err(|_| invalid_deps())?;
        let other_dep_num = deps_len.iter().try_fold(0usize, |sum, &len| {
            // These are dependencies on OTHER peers; a frontier has at most one
            // dependency per peer, and the block's own peer is at index zero.
            if len >= self.peer_num {
                return Err(LoroError::DecodeDataCorruptionError);
            }
            sum.checked_add(len)
                .ok_or(LoroError::DecodeDataCorruptionError)
        })?;
        // Each dependency counter after the first needs at least one bit in the
        // following delta-of-delta column. Even RLE peer indices cannot justify
        // more counters than this byte-derived bound. Check before allocating.
        if other_dep_num.saturating_sub(1) > bytes.len().saturating_mul(8) {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        let (dep_peers, bytes) = AnyRleDecoder::<usize>::new(bytes)
            .take_n_finalize(other_dep_num)
            .map_err(|_| invalid_deps())?;
        if dep_peers.iter().any(|&idx| idx >= self.peer_num) {
            return Err(block_err("Decode block error: invalid peer index"));
        }
        let mut state = on_deps(&dep_self, &deps_len, &dep_peers)?;
        let bytes = visit_delta_of_delta(bytes, other_dep_num, |dep_idx, value| {
            if !(0..=Counter::MAX as i64).contains(&value) {
                return Err(LoroError::DecodeDataCorruptionError);
            }
            on_dep_counter(&mut state, dep_idx, value as Counter, &deps_len, &dep_peers);
            Ok(())
        })?;
        let last_lamport = compute_last_lamport(lamport_start, lamport_len, last_len)?;
        let rest = visit_delta_of_delta(bytes, n_changes - 1, |idx, value| {
            let lp = Lamport::try_from(value).map_err(|_| LoroError::DecodeDataCorruptionError)?;
            on_lamport(idx, lp);
            Ok(())
        })?;
        if !rest.is_empty() {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        Ok((state, last_lamport))
    }
}

fn compute_last_lamport(
    lamport_start: Lamport,
    lamport_len: Lamport,
    last_len: Counter,
) -> LoroResult<Lamport> {
    let last_len =
        u32::try_from(last_len).map_err(|_| block_err("Decode block error: invalid lamport"))?;
    lamport_start
        .checked_add(lamport_len)
        .and_then(|end| end.checked_sub(last_len))
        .ok_or_else(|| block_err("Decode block error: invalid lamport"))
}

pub(crate) fn decode_changes_header(
    bytes: &[u8],
    n_changes: usize,
    first_counter: Counter,
    counter_len: Counter,
    lamport_start: Lamport,
    lamport_len: Lamport,
) -> LoroResult<ChangesBlockHeader> {
    let mut cursor = HeaderColumnCursor::open(bytes, n_changes)?;
    cursor.check_min_len(n_changes)?;
    let peers: Vec<PeerID> = cursor
        .peer_bytes
        .chunks_exact(8)
        .map(|chunk| PeerID::from_le_bytes(chunk.try_into().unwrap()))
        .collect();
    let block_peer = peers[0];
    let end_counter = first_counter
        .checked_add(counter_len)
        .ok_or_else(|| block_err("Decode block error: counter overflow"))?;

    let mut counters = Vec::with_capacity(n_changes.saturating_add(1));
    let last_len = cursor.read_lengths(n_changes, first_counter, counter_len, |_, start, _| {
        counters.push(start);
    })?;
    counters.push(end_counter);

    let mut lamports = Vec::with_capacity(n_changes);
    let ((deps, _, _), last_lamport) = cursor.finish_deps_and_lamports(
        n_changes,
        lamport_start,
        lamport_len,
        last_len,
        |dep_self, _, _| {
            let mut deps = Vec::with_capacity(n_changes);
            for (i, &self_dep) in dep_self.iter().enumerate() {
                let mut f = Frontiers::default();
                if self_dep {
                    let dep_counter = counters[i]
                        .checked_sub(1)
                        .ok_or_else(|| block_err("Decode block error: invalid self dependency"))?;
                    f.push(ID::new(block_peer, dep_counter));
                }
                deps.push(f);
            }
            Ok((deps, 0usize, 0usize))
        },
        |(deps, change_idx, rem), dep_idx, counter, deps_len, dep_peers| {
            while *rem == 0 {
                *rem = deps_len[*change_idx];
                *change_idx += 1;
            }
            deps[*change_idx - 1].push(ID::new(peers[dep_peers[dep_idx]], counter));
            *rem -= 1;
        },
        |_, lp| lamports.push(lp),
    )?;
    lamports.push(last_lamport);

    Ok(ChangesBlockHeader {
        peer: block_peer,
        counter: first_counter,
        n_changes,
        peers,
        counters,
        deps_groups: deps,
        lamports,
        keys: OnceCell::new(),
        cids: OnceCell::new(),
    })
}

/// Stream the existing serde_columnar delta-of-delta wire format without its
/// unchecked bit reads/arithmetic or count-sized allocation before validation.
/// Each value after the optional head consumes at least one bit.
fn visit_delta_of_delta(
    bytes: &[u8],
    count: usize,
    mut on_value: impl FnMut(usize, i64) -> LoroResult<()>,
) -> LoroResult<&[u8]> {
    let corrupt = || LoroError::DecodeDataCorruptionError;
    let (head, bytes): (Option<i64>, _) =
        postcard::take_from_bytes(bytes).map_err(|_| corrupt())?;
    let (&last_used_bit, bits) = bytes.split_first().ok_or_else(corrupt)?;
    if last_used_bit > 8
        || head.is_some() != (count != 0)
        || count.saturating_sub(1) > bits.len().saturating_mul(8)
    {
        return Err(corrupt());
    }
    let mut bit_index = 0usize;
    let mut read = |width: usize| -> LoroResult<u64> {
        let mut value = 0u64;
        for _ in 0..width {
            let byte = *bits.get(bit_index / 8).ok_or_else(corrupt)?;
            value = (value << 1) | u64::from((byte >> (7 - bit_index % 8)) & 1);
            bit_index = bit_index.checked_add(1).ok_or_else(corrupt)?;
        }
        Ok(value)
    };
    let mut value = head.unwrap_or(0);
    let mut delta = 0i64;
    if count != 0 {
        on_value(0, value)?;
    }
    for idx in 1..count {
        if read(1)? != 0 {
            let (width, bias) = if read(1)? == 0 {
                (7, 63)
            } else if read(1)? == 0 {
                (9, 255)
            } else if read(1)? == 0 {
                (12, 2047)
            } else if read(1)? == 0 {
                (21, (1 << 20) - 1)
            } else {
                (64, 0)
            };
            let delta_of_delta = (read(width)? as i64)
                .checked_sub(bias)
                .ok_or_else(corrupt)?;
            delta = delta.checked_add(delta_of_delta).ok_or_else(corrupt)?;
        }
        value = value.checked_add(delta).ok_or_else(corrupt)?;
        on_value(idx, value)?;
    }
    // The last-byte bit count belongs to this column, not the following bytes.
    let expected_last = if bit_index == 0 {
        0
    } else {
        (bit_index - 1) % 8 + 1
    };
    if usize::from(last_used_bit) != expected_last {
        return Err(corrupt());
    }
    Ok(&bits[bit_index.div_ceil(8)..])
}

pub(super) fn decode_delta_of_delta<T: TryFrom<i64>>(
    bytes: &[u8],
    count: usize,
) -> LoroResult<(Vec<T>, &[u8])> {
    let mut values = Vec::with_capacity(count.saturating_add(1).min(4096));
    let rest = visit_delta_of_delta(bytes, count, |_, value| {
        values.push(T::try_from(value).map_err(|_| LoroError::DecodeDataCorruptionError)?);
        Ok(())
    })?;
    Ok((values, rest))
}

/// Validate a delta-of-delta column of `count` elements without allocating a `Vec`,
/// returning the element at `target_index` (when `count > 0`) and the remaining slice.
pub(super) fn decode_nth_delta_of_delta_i64(
    bytes: &[u8],
    count: usize,
    target_index: usize,
) -> LoroResult<(Option<i64>, &[u8])> {
    if count != 0 && target_index >= count {
        return Err(LoroError::DecodeDataCorruptionError);
    }
    let mut target_val = None;
    let rest = visit_delta_of_delta(bytes, count, |idx, value| {
        if idx == target_index {
            target_val = Some(value);
        }
        Ok(())
    })?;
    Ok((target_val, rest))
}

/// Resolve `(change_index, lamport_at_id)` for `target_id` from a block's header column
/// without allocating `Peers`, `Frontiers`, or `Lamport` vectors in the common case.
pub(super) fn decode_change_index_and_lamport_at(
    bytes: &[u8],
    n_changes: usize,
    first_counter: Counter,
    counter_len: Counter,
    lamport_start: Lamport,
    lamport_len: Lamport,
    target_id: ID,
) -> LoroResult<Option<(usize, Lamport)>> {
    let mut cursor = HeaderColumnCursor::open(bytes, n_changes)?;
    if cursor.block_peer() != target_id.peer {
        return Ok(None);
    }
    let end_counter = first_counter
        .checked_add(counter_len)
        .ok_or_else(|| block_err("Decode block error: counter overflow"))?;
    if target_id.counter < first_counter || target_id.counter >= end_counter {
        return Ok(None);
    }
    cursor.check_min_len(n_changes)?;

    // Fast zero-allocation validation for single-change blocks with zero foreign deps.
    if n_changes == 1 {
        let valid_zero_foreign_deps = (first_counter >= 1
            && cursor.bytes == [0, 1, 1, 0, 0, 0, 0, 0])
            || cursor.bytes == [1, 1, 0, 0, 0, 0, 0];
        if valid_zero_foreign_deps {
            let last_lamport = compute_last_lamport(lamport_start, lamport_len, counter_len)?;
            let offset = (target_id.counter - first_counter) as Lamport;
            let lamport_at = last_lamport
                .checked_add(offset)
                .ok_or_else(|| block_err("Decode block error: invalid lamport"))?;
            return Ok(Some((0, lamport_at)));
        }
    }

    let mut found: Option<(usize, Counter)> = None;
    let last_len =
        cursor.read_lengths(n_changes, first_counter, counter_len, |idx, start, next| {
            if found.is_none() && target_id.counter < next {
                found = Some((idx, start));
            }
        })?;
    let (target_idx, change_start_counter) = found.ok_or(LoroError::DecodeDataCorruptionError)?;

    let mut target_lamport = None;
    let ((), last_lamport) = cursor.finish_deps_and_lamports(
        n_changes,
        lamport_start,
        lamport_len,
        last_len,
        |dep_self, _, _| {
            if dep_self[0] && (first_counter == 0 || first_counter == Counter::MIN) {
                return Err(block_err("Decode block error: invalid self dependency"));
            }
            Ok(())
        },
        |_, _, _, _, _| {},
        |idx, lp| {
            if idx == target_idx {
                target_lamport = Some(lp);
            }
        },
    )?;
    let change_lamport = if target_idx < n_changes - 1 {
        target_lamport.ok_or(LoroError::DecodeDataCorruptionError)?
    } else {
        last_lamport
    };
    let offset = (target_id.counter - change_start_counter) as Lamport;
    let lamport_at = change_lamport
        .checked_add(offset)
        .ok_or_else(|| block_err("Decode block error: invalid lamport"))?;
    Ok(Some((target_idx, lamport_at)))
}

struct EncodedDeps {
    peer_idx: AnyRleEncoder<u32>,
    counter: DeltaOfDeltaEncoder,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_rejects_unbounded_change_and_dependency_counts() {
        let mut bytes = vec![1];
        bytes.extend(1u64.to_le_bytes());
        assert!(decode_changes_header(&bytes, usize::MAX, 0, 1, 0, 1).is_err());
        for len in [u32::MAX as usize, usize::MAX] {
            let mut header = bytes.clone();
            let mut own = BoolRleEncoder::new();
            own.append(false).unwrap();
            header.extend(own.finish().unwrap());
            let mut deps = AnyRleEncoder::<usize>::new();
            deps.append(len).unwrap();
            header.extend(deps.finish().unwrap());
            assert!(decode_changes_header(&header, 1, 0, 1, 0, 1).is_err());
        }
    }

    #[test]
    fn header_rejects_rle_amplified_dependency_total() {
        let mut bytes = Vec::new();
        leb128::write::unsigned(&mut bytes, 257).unwrap();
        for peer in 0u64..257 {
            bytes.extend(peer.to_le_bytes());
        }
        bytes.extend([1; 255]);
        let mut own = BoolRleEncoder::new();
        let mut deps = AnyRleEncoder::<usize>::new();
        for _ in 0..256 {
            own.append(false).unwrap();
            deps.append(256).unwrap();
        }
        bytes.extend(own.finish().unwrap());
        bytes.extend(deps.finish().unwrap());
        // Individually valid lengths must not imply 65,536 entries from
        // a few bytes of compressed peer indices and missing counter bits.
        let mut peers = AnyRleEncoder::<usize>::new();
        for _ in 0..65536 {
            peers.append(1).unwrap();
        }
        bytes.extend(peers.finish().unwrap());
        assert!(decode_changes_header(&bytes, 256, 0, 256, 0, 256).is_err());
    }

    fn encoded(values: &[i64]) -> Vec<u8> {
        let mut encoder = DeltaOfDeltaEncoder::new();
        for &value in values {
            encoder.append(value).unwrap();
        }
        encoder.finish().unwrap()
    }

    #[test]
    fn checked_delta_columns_match_encoder_and_preserve_following_bytes() {
        // Exercise every delta-of-delta prefix, both signs, empty/singleton,
        // multi-byte bit boundaries, and the full-width signed form.
        for values in [
            vec![],
            vec![0],
            vec![i64::MIN],
            vec![i64::MAX],
            vec![0; 18],
            (0..33).collect(),
            vec![
                0,
                64,
                128,
                65,
                321,
                66,
                2114,
                67,
                1_048_643,
                68,
                1 << 40,
                69,
            ],
            vec![0, i64::MIN],
            vec![0, i64::MAX],
        ] {
            let mut bytes = encoded(&values);
            for end in 0..bytes.len() {
                assert!(decode_delta_of_delta::<i64>(&bytes[..end], values.len()).is_err());
            }
            bytes.extend([0xab, 0xcd]);
            let (actual, rest) = decode_delta_of_delta::<i64>(&bytes, values.len()).unwrap();
            assert_eq!(actual, values);
            assert_eq!(rest, &[0xab, 0xcd]);
        }
    }

    #[test]
    fn checked_delta_columns_reject_corruption_and_arithmetic_overflow() {
        let mut bad_last_bit = encoded(&[1, 1]);
        let (_, rest): (Option<i64>, _) = postcard::take_from_bytes(&bad_last_bit).unwrap();
        let offset = bad_last_bit.len() - rest.len();
        bad_last_bit[offset] = 255;
        assert!(decode_delta_of_delta::<i64>(&bad_last_bit, 2).is_err());
        assert!(decode_delta_of_delta::<i64>(&[0, 0], usize::MAX).is_err());
        assert!(decode_delta_of_delta::<u32>(&encoded(&[-1]), 1).is_err());
        // Valid [0,1,2] bits would overflow when its head becomes i64::MAX.
        let normal = encoded(&[0, 1, 2]);
        let (_, tail): (Option<i64>, _) = postcard::take_from_bytes(&normal).unwrap();
        let mut overflow = postcard::to_allocvec(&Some(i64::MAX)).unwrap();
        overflow.extend(tail);
        assert!(decode_delta_of_delta::<i64>(&overflow, 3).is_err());
        // A second delta-of-delta of +1 overflows the previous i64::MAX delta.
        let normal = encoded(&[0, i64::MAX]);
        let mut overflow = normal;
        let (_, tail): (Option<i64>, _) = postcard::take_from_bytes(&overflow).unwrap();
        let offset = overflow.len() - tail.len();
        // First full-width value consumes 69 bits; append prefix 10 + seven
        // bits for +1. The last byte contains 6 used bits (78 in total).
        overflow[offset] = 6;
        *overflow.last_mut().unwrap() |= 0b00000101;
        overflow.push(0);
        assert!(decode_delta_of_delta::<i64>(&overflow, 3).is_err());
    }

    #[test]
    fn reject_negative_counter_len_and_last_len() {
        assert!(compute_last_lamport(0, 10, -1).is_err());
        let mut cursor = HeaderColumnCursor {
            peer_bytes: &[],
            peer_num: 1,
            bytes: &[5],
        };
        assert!(cursor.read_lengths(2, 0, -1, |_, _, _| {}).is_err());
        // known_len = 5 > counter_len = 3 -> last_len would be -2
        assert!(cursor.read_lengths(2, 0, 3, |_, _, _| {}).is_err());
    }
}
