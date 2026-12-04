//! Fast snapshot encoding and decoding.
//!
//! # Layout
//!
//! - u32 in little endian for len of bytes for oplog
//! - oplog bytes
//! - u32 in little endian for len of bytes for state
//! - state bytes
//! - u32 in little endian for len of bytes for gc
//! - gc bytes
//!
//! All of `oplog bytes`, `state bytes` and `gc bytes` are encoded KV store bytes.
//!
//!
//!
use std::{io::Write, ops::Range, sync::Arc};

use crate::{
    arena::SharedArena,
    change::Change,
    configure::{DefaultRandom, SecureRandomGenerator},
    encoding::shallow_snapshot,
    oplog::ChangeStore,
    sync::AtomicUsize,
    version::Frontiers,
    LoroDoc, OpLog, VersionVector,
};
use bytes::Bytes;
use loro_common::{HasCounterSpan, IdSpan, InternalString, LoroEncodeError, LoroError, LoroResult};

use super::{EncodedBlobMode, ImportBlobMetadata, ParsedHeaderAndBody, ParsedHeaderAndBodyBytes};
pub(crate) const EMPTY_MARK: &[u8] = b"E";
pub(crate) struct Snapshot {
    pub oplog_bytes: Bytes,
    pub state_bytes: Option<Bytes>,
    pub shallow_root_state_bytes: Bytes,
}

impl Snapshot {
    pub(super) fn encoded_len(&self) -> Option<usize> {
        let state_len = self
            .state_bytes
            .as_ref()
            .map_or(EMPTY_MARK.len(), Bytes::len);
        u32::try_from(self.oplog_bytes.len()).ok()?;
        u32::try_from(state_len).ok()?;
        u32::try_from(self.shallow_root_state_bytes.len()).ok()?;
        (3 * std::mem::size_of::<u32>())
            .checked_add(self.oplog_bytes.len())?
            .checked_add(state_len)?
            .checked_add(self.shallow_root_state_bytes.len())
    }

    /// Copies small pinned sections out of a shared import buffer so later
    /// compactions or rewrites of a much larger store (or of both stores when
    /// `shallow_root_state_bytes` is small) can release the original buffer.
    /// See context/memory-budget.md, "Shallow root input buffer".
    fn unpin_shared_sections(&mut self) {
        let oplog_len = self.oplog_bytes.len();
        let state_len = self.state_bytes.as_ref().map_or(0, Bytes::len);
        let shallow_len = self.shallow_root_state_bytes.len();
        if shallow_len == 0 {
            let Some(state) = self.state_bytes.as_mut() else {
                return;
            };
            if should_copy_smaller_section(oplog_len, state_len) {
                *state = Bytes::copy_from_slice(state);
            } else if should_copy_smaller_section(state_len, oplog_len) {
                self.oplog_bytes = Bytes::copy_from_slice(&self.oplog_bytes);
            }
        } else if copy_shallow_sections(oplog_len, state_len, shallow_len) {
            self.shallow_root_state_bytes = Bytes::copy_from_slice(&self.shallow_root_state_bytes);
            if let Some(state) = self.state_bytes.as_mut() {
                *state = Bytes::copy_from_slice(state);
            }
        } else {
            if should_copy_smaller_section(oplog_len.saturating_add(state_len), shallow_len) {
                self.shallow_root_state_bytes =
                    Bytes::copy_from_slice(&self.shallow_root_state_bytes);
            }
            if self.state_bytes.is_some()
                && should_copy_smaller_section(state_len, oplog_len.saturating_add(shallow_len))
            {
                self.oplog_bytes = Bytes::copy_from_slice(&self.oplog_bytes);
            }
        }
    }
}

pub(super) fn _encode_snapshot<W: Write>(s: &Snapshot, w: &mut W) {
    w.write_all(&(s.oplog_bytes.len() as u32).to_le_bytes())
        .unwrap();
    w.write_all(&s.oplog_bytes).unwrap();
    let state_bytes = s.state_bytes.as_deref().unwrap_or(EMPTY_MARK);
    w.write_all(&(state_bytes.len() as u32).to_le_bytes())
        .unwrap();
    w.write_all(state_bytes).unwrap();
    w.write_all(&(s.shallow_root_state_bytes.len() as u32).to_le_bytes())
        .unwrap();
    w.write_all(&s.shallow_root_state_bytes).unwrap();
}

struct SnapshotSectionRanges {
    oplog: Range<usize>,
    state: Range<usize>,
    shallow: Range<usize>,
}

fn parse_snapshot_section_ranges(bytes: &[u8]) -> LoroResult<SnapshotSectionRanges> {
    fn read_len_and_range(
        bytes: &[u8],
        offset: &mut usize,
        name: &str,
    ) -> LoroResult<Range<usize>> {
        let len_bytes = bytes.get(*offset..*offset + 4).ok_or_else(|| {
            LoroError::DecodeError(
                "decode_snapshot: unexpected end of snapshot bytes"
                    .to_string()
                    .into_boxed_str(),
            )
        })?;
        let len = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;
        *offset += 4;
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| {
                LoroError::DecodeError(
                    format!("decode_snapshot: invalid {name} bytes length").into_boxed_str(),
                )
            })?;
        let range = *offset..end;
        *offset = end;
        Ok(range)
    }

    let mut offset = 0usize;
    let oplog = read_len_and_range(bytes, &mut offset, "oplog")?;
    let state = read_len_and_range(bytes, &mut offset, "state")?;
    let shallow = read_len_and_range(bytes, &mut offset, "shallow root")?;
    if offset != bytes.len() {
        return Err(LoroError::DecodeError(
            "decode_snapshot: trailing bytes after snapshot"
                .to_string()
                .into_boxed_str(),
        ));
    }

    Ok(SnapshotSectionRanges {
        oplog,
        state,
        shallow,
    })
}

pub(super) fn _decode_snapshot_bytes(bytes: Bytes) -> LoroResult<Snapshot> {
    let ranges = parse_snapshot_section_ranges(&bytes)?;
    let state_bytes = if &bytes[ranges.state.clone()] == EMPTY_MARK {
        None
    } else {
        Some(bytes.slice(ranges.state))
    };

    Ok(Snapshot {
        oplog_bytes: bytes.slice(ranges.oplog),
        state_bytes,
        shallow_root_state_bytes: bytes.slice(ranges.shallow),
    })
}

fn _decode_snapshot_slice(bytes: &[u8]) -> LoroResult<Snapshot> {
    let ranges = parse_snapshot_section_ranges(bytes)?;
    let state_slice = &bytes[ranges.state];
    let state_bytes = if state_slice == EMPTY_MARK {
        None
    } else {
        Some(Bytes::copy_from_slice(state_slice))
    };

    Ok(Snapshot {
        oplog_bytes: Bytes::copy_from_slice(&bytes[ranges.oplog]),
        state_bytes,
        shallow_root_state_bytes: Bytes::copy_from_slice(&bytes[ranges.shallow]),
    })
}

fn parse_snapshot_meta_partial_range(bytes: &[u8]) -> LoroResult<(usize, usize, bool)> {
    let ranges =
        parse_snapshot_section_ranges(bytes).map_err(|_| LoroError::DecodeDataCorruptionError)?;
    Ok((
        ranges.oplog.start,
        ranges.oplog.end,
        !ranges.shallow.is_empty(),
    ))
}

pub(super) fn _decode_snapshot_meta_partial(bytes: &[u8]) -> LoroResult<(&[u8], bool)> {
    let (start, end, is_shallow) = parse_snapshot_meta_partial_range(bytes)?;
    Ok((&bytes[start..end], is_shallow))
}

pub(super) fn _decode_snapshot_meta_partial_bytes(bytes: Bytes) -> LoroResult<(Bytes, bool)> {
    let (start, end, is_shallow) = parse_snapshot_meta_partial_range(&bytes)?;
    Ok((bytes.slice(start..end), is_shallow))
}

/// Minimum size of the larger snapshot section before we copy a much smaller
/// sibling section out of a shared input buffer. Below this threshold, any
/// pinned input memory is smaller than a single default KV block (`4 KiB`) and
/// keeping cold-start imports zero-copy avoids extra allocations.
const MIN_UNPIN_SECTION_BYTES: usize = 4 * 1024;

/// Whether a smaller section should be copied out of a shared import buffer so
/// that rewriting the larger section(s) later can release the buffer.
///
/// Copies only when `larger_len` is at least [`MIN_UNPIN_SECTION_BYTES`] and
/// at least 8x `smaller_len` (keeping transient extra allocation at most 1/8 of
/// `larger_len` and zero extra peak when proportional or tiny).
fn should_copy_smaller_section(larger_len: usize, smaller_len: usize) -> bool {
    larger_len >= MIN_UNPIN_SECTION_BYTES && larger_len >= smaller_len.saturating_mul(8)
}

/// Whether a shallow snapshot's state and shallow-root sections are copied out
/// of the input on import, so that they do not keep its op log section allocated.
/// The copy is a transient extra allocation of their size; it is skipped when
/// the op log section, the most that could stay allocated unaccounted, is under
/// an eighth of them.
fn copy_shallow_sections(oplog_len: usize, state_len: usize, shallow_len: usize) -> bool {
    oplog_len.saturating_mul(8) >= state_len.saturating_add(shallow_len)
}

pub(crate) fn decode_snapshot(
    doc: &LoroDoc,
    bytes: Bytes,
    origin: InternalString,
) -> LoroResult<()> {
    let mut snapshot = _decode_snapshot_bytes(bytes)?;
    snapshot.unpin_shared_sections();
    decode_snapshot_inner(snapshot, doc, origin)
}

pub(crate) fn decode_snapshot_slice(
    doc: &LoroDoc,
    bytes: &[u8],
    origin: InternalString,
) -> LoroResult<()> {
    let snapshot = _decode_snapshot_slice(bytes)?;
    decode_snapshot_inner(snapshot, doc, origin)
}

pub(crate) fn decode_snapshot_inner(
    snapshot: Snapshot,
    doc: &LoroDoc,
    origin: InternalString,
) -> Result<(), LoroError> {
    // A tree's fractional-index setting is kept in its state, which decoding
    // replaces, so carry it over, also when the import fails (loro-dev/loro#1288).
    let tree_settings = doc.app_state().lock().tree_fractional_index_settings();
    let result = decode_snapshot_into_empty_doc(snapshot, doc, origin);
    if !tree_settings.is_empty() {
        doc.app_state()
            .lock()
            .set_tree_fractional_index_settings(&tree_settings);
    }
    result
}

fn decode_snapshot_into_empty_doc(
    snapshot: Snapshot,
    doc: &LoroDoc,
    origin: InternalString,
) -> Result<(), LoroError> {
    let Snapshot {
        oplog_bytes,
        state_bytes,
        shallow_root_state_bytes,
    } = snapshot;
    ensure_cov::notify_cov("loro_internal::import::fast_snapshot::decode_snapshot");
    let mut oplog = doc.oplog().lock();
    if !oplog.is_empty() {
        return Err(LoroError::DecodeError(
            "decode_snapshot: cannot import snapshot into a non-empty doc"
                .to_string()
                .into_boxed_str(),
        ));
    }

    let mut state = doc.app_state().lock();

    state.check_before_decode_snapshot()?;

    if !state.frontiers.is_empty() {
        return Err(LoroError::DecodeError(
            "decode_snapshot: app state frontiers must be empty before import"
                .to_string()
                .into_boxed_str(),
        ));
    }

    if !oplog.frontiers().is_empty() {
        return Err(LoroError::DecodeError(
            "decode_snapshot: oplog frontiers must be empty before import"
                .to_string()
                .into_boxed_str(),
        ));
    }
    let need_calc = state_bytes.is_none();
    let checkout_origin = origin.clone();

    let arena_checkpoint = oplog.arena.checkpoint_for_rollback();
    let decode_result = (|| -> LoroResult<()> {
        oplog.decode_change_store(oplog_bytes)?;
        let state_frontiers;
        if shallow_root_state_bytes.is_empty() {
            ensure_cov::notify_cov("loro_internal::import::snapshot::normal");
            if let Some(bytes) = state_bytes {
                state.store.decode(bytes)?;
            }
            state_frontiers = oplog.frontiers().clone();
        } else {
            ensure_cov::notify_cov("loro_internal::import::snapshot::gc");
            let shallow_root_state_frontiers = state.store.decode_gc(
                shallow_root_state_bytes.clone(),
                oplog.dag().shallow_since_frontiers().clone(),
                doc.config.clone(),
            )?;
            state.store.decode_state_by_two_bytes(
                shallow_root_state_bytes,
                state_bytes.unwrap_or_default(),
            )?;

            let shallow_root_store = state.shallow_root_store().cloned();
            oplog.with_history_cache(|h| {
                h.set_shallow_root_store(shallow_root_store);
            });

            if need_calc {
                ensure_cov::notify_cov("shallow_snapshot::need_calc");
                state_frontiers = shallow_root_state_frontiers.ok_or_else(|| {
                    LoroError::DecodeError(
                        "decode_snapshot: shallow root frontiers are missing"
                            .to_string()
                            .into_boxed_str(),
                    )
                })?;
            } else {
                ensure_cov::notify_cov("shallow_snapshot::dont_need_calc");
                state_frontiers = oplog.frontiers().clone();
            }
        }

        state.init_with_states_and_version(state_frontiers, &oplog, vec![], false, origin)?;
        oplog.set_block_cache(doc.kv_block_cache.clone());
        state.set_block_cache(doc.kv_block_cache.clone());
        Ok(())
    })();

    if let Err(e) = decode_result {
        state.reset_to_empty_for_failed_snapshot_import();
        oplog.reset_to_empty_for_failed_snapshot_import(arena_checkpoint, &mut state);
        oplog.set_block_cache(doc.kv_block_cache.clone());
        state.set_block_cache(doc.kv_block_cache.clone());
        return Err(e);
    }
    drop(state);
    drop(oplog);
    if need_calc {
        doc.set_detached(true);
        if let Err(e) = doc._checkout_to_latest_without_commit_as_import(false, checkout_origin) {
            doc.set_detached(false);
            let mut oplog = doc.oplog().lock();
            let mut state = doc.app_state().lock();
            state.reset_to_empty_for_failed_snapshot_import();
            oplog.reset_to_empty_for_failed_snapshot_import(arena_checkpoint, &mut state);
            oplog.set_block_cache(doc.kv_block_cache.clone());
            state.set_block_cache(doc.kv_block_cache.clone());
            return Err(e);
        }
        debug_assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
    }

    Ok(())
}

impl OpLog {
    pub(super) fn decode_change_store(&mut self, bytes: bytes::Bytes) -> LoroResult<()> {
        let v = self.change_store().import_all(bytes)?;
        self.dag.set_version_by_fast_snapshot_import(v)?;
        self.refresh_visible_op_count();
        Ok(())
    }
}

pub(crate) fn encode_snapshot_inner(doc: &LoroDoc) -> Result<Snapshot, LoroEncodeError> {
    encode_snapshot_inner_with(doc, shallow_snapshot::CachedShallowRoot::Prune)
}

/// Snapshot for `LoroDoc::fork`: a shallow doc's cached root is copied
/// verbatim instead of being filtered.
pub(crate) fn encode_snapshot_inner_for_fork(doc: &LoroDoc) -> Result<Snapshot, LoroEncodeError> {
    encode_snapshot_inner_with(doc, shallow_snapshot::CachedShallowRoot::Verbatim)
}

fn encode_snapshot_inner_with(
    doc: &LoroDoc,
    cached_root: shallow_snapshot::CachedShallowRoot,
) -> Result<Snapshot, LoroEncodeError> {
    assert!(doc.drop_pending_events().is_empty());
    let old_state_frontiers = doc.state_frontiers();
    let was_detached = doc.is_detached();
    let oplog = doc.oplog().lock();
    let mut state = doc.app_state().lock();
    let is_gc = state.store.shallow_root_store().is_some();
    if is_gc {
        // TODO: PERF: this can be optimized by reusing the bytes of gc store
        let f = oplog.shallow_since_frontiers().clone();
        drop(state);
        drop(oplog);
        let (snapshot, _) = shallow_snapshot::export_shallow_snapshot_inner(doc, &f, cached_root)?;
        return Ok(snapshot);
    }

    assert!(!state.is_in_txn());
    let oplog_bytes = oplog.encode_change_store();
    if oplog.is_shallow() {
        assert_eq!(
            oplog.shallow_since_frontiers(),
            state.store.shallow_root_frontiers().unwrap()
        );
    }
    if was_detached {
        let latest = oplog.frontiers().clone();
        drop(state);
        drop(oplog);
        // The op log can hold history the state rejects, imported while detached.
        doc._checkout_without_emitting(&latest, false, true)
            .map_err(LoroEncodeError::from)?;
        state = doc.app_state().lock();
    }
    // Every container referenced by applied ops/diffs already has a store entry
    // (`ensure_containers_created_by_op` / `ensure_containers_created_by_internal_diff`), so a
    // full snapshot does not need to walk the alive-container graph: flushing the store and
    // exporting the kv bytes is sufficient, and it keeps snapshot-backed state lazy. Only
    // shallow snapshot export still derives the alive set (to filter retained keys).
    let snapshot: Result<Snapshot, LoroEncodeError> = Ok(Snapshot {
        oplog_bytes,
        state_bytes: Some(state.store.encode()),
        shallow_root_state_bytes: Bytes::new(),
    });
    if was_detached {
        drop(state);
        doc._checkout_without_emitting(&old_state_frontiers, false, true)
            .unwrap();
        doc.drop_pending_events();
    }

    snapshot
}

fn parse_oplog_len_range(bytes: &[u8]) -> Result<usize, LoroError> {
    let oplog_len = bytes
        .get(0..4)
        .ok_or_else(|| LoroError::DecodeError("decode_oplog: missing length prefix".into()))?;
    let oplog_len = u32::from_le_bytes(
        oplog_len
            .try_into()
            .expect("slice length checked to be exactly 4"),
    ) as usize;
    let end = 4usize
        .checked_add(oplog_len)
        .ok_or_else(|| LoroError::DecodeError("decode_oplog: invalid oplog length".into()))?;
    if bytes.len() < end {
        return Err(LoroError::DecodeError(
            "decode_oplog: invalid oplog length".into(),
        ));
    }
    Ok(end)
}

pub(crate) fn decode_oplog(
    oplog: &mut OpLog,
    bytes: &[u8],
    values: crate::oplog::ImportedValues,
) -> Result<Vec<Change>, LoroError> {
    let end = parse_oplog_len_range(bytes)?;
    decode_oplog_bytes(oplog, bytes[..end].to_vec().into(), values)
}

pub(crate) fn decode_oplog_bytes(
    oplog: &mut OpLog,
    bytes: Bytes,
    values: crate::oplog::ImportedValues,
) -> Result<Vec<Change>, LoroError> {
    let end = parse_oplog_len_range(&bytes)?;
    let oplog_bytes = bytes.slice(4..end);
    let mut changes = ChangeStore::decode_snapshot_for_updates(oplog_bytes, oplog, values)?;
    changes.sort_unstable_by_key(|x| x.lamport);
    Ok(changes)
}

pub(crate) fn encode_updates<W: std::io::Write>(doc: &LoroDoc, vv: &VersionVector, w: &mut W) {
    let oplog = doc.oplog().lock();
    oplog.export_blocks_from(vv, w);
}

pub(crate) fn encode_updates_in_range<W: std::io::Write>(
    oplog: &OpLog,
    spans: &[IdSpan],
    w: &mut W,
) {
    oplog.export_blocks_in_range(spans, w);
}

pub(crate) fn decode_updates(oplog: &mut OpLog, body: Bytes) -> Result<Vec<Change>, LoroError> {
    decode_updates_slice(oplog, body.as_ref())
}

/// Decode FastUpdates from a borrowed body. Each block is parsed once. The
/// change store does not keep the block bytes, so this path does not copy them.
pub(crate) fn decode_updates_slice(
    oplog: &mut OpLog,
    body: &[u8],
) -> Result<Vec<Change>, LoroError> {
    let mut reader = body;
    let mut changes = Vec::new();
    while !reader.is_empty() {
        let len = leb128::read::unsigned(&mut reader)
            .map_err(|_| LoroError::DecodeError("decode_updates: invalid block length".into()))?;
        let len = usize::try_from(len)
            .map_err(|_| LoroError::DecodeError("decode_updates: block length overflow".into()))?;
        let bytes = reader.get(..len).ok_or_else(|| {
            LoroError::DecodeError("decode_updates: truncated block payload".into())
        })?;
        let block_changes = oplog
            .change_store()
            .decode_update_block_slice(bytes, oplog.vv())?;
        if changes.is_empty() {
            changes = block_changes;
        } else {
            changes.extend(block_changes);
        }
        reader = &reader[len..];
    }
    if changes.len() > 1 {
        changes.sort_unstable_by_key(|x| x.lamport);
    }
    Ok(changes)
}

pub(crate) fn count_updates_for_batch(body: Bytes, arena: &SharedArena) -> LoroResult<u32> {
    // Validate in isolation before any blob is applied. The sort key only
    // needs the count and does not create a peer.
    let changes =
        decode_update_blocks(body, |block| ChangeStore::decode_block_bytes(block, arena))?;
    Ok(changes.len() as u32)
}

fn decode_update_blocks(
    body: Bytes,
    mut decode_block: impl FnMut(Bytes) -> LoroResult<Vec<Change>>,
) -> LoroResult<Vec<Change>> {
    let mut reader: &[u8] = body.as_ref();
    let mut changes = Vec::new();
    while !reader.is_empty() {
        let len = leb128::read::unsigned(&mut reader)
            .map_err(|_| LoroError::DecodeError("decode_updates: invalid block length".into()))?;
        let len = usize::try_from(len)
            .map_err(|_| LoroError::DecodeError("decode_updates: block length overflow".into()))?;
        let bytes = reader.get(..len).ok_or_else(|| {
            LoroError::DecodeError("decode_updates: truncated block payload".into())
        })?;
        let block_changes = decode_block(body.slice_ref(bytes))?;
        if changes.is_empty() {
            changes = block_changes;
        } else {
            changes.extend(block_changes);
        }
        reader = &reader[len..];
    }

    Ok(changes)
}

fn new_metadata_oplog() -> OpLog {
    let oplog = OpLog::new(Arc::new(AtomicUsize::new(0)));
    // Preserve the peer-ID draw made by the former temporary LoroDoc, including
    // entropy failures and deterministic test/loom random sequences.
    let _ = DefaultRandom.next_u64();
    oplog
}

fn decode_snapshot_blob_meta_from_parts(
    oplog_bytes: Bytes,
    is_shallow: bool,
) -> LoroResult<ImportBlobMetadata> {
    let mode = if is_shallow {
        EncodedBlobMode::ShallowSnapshot
    } else {
        EncodedBlobMode::Snapshot
    };

    let mut oplog = new_metadata_oplog();
    oplog.decode_change_store(oplog_bytes)?;
    let timestamp = oplog.get_greatest_timestamp(oplog.dag.frontiers());
    let f = oplog.dag.shallow_since_frontiers().clone();
    let start_timestamp = oplog.get_timestamp_of_version(&f);
    let change_num = oplog.change_store().change_num() as u32;

    Ok(ImportBlobMetadata {
        mode,
        partial_start_vv: oplog.dag.shallow_since_vv().to_vv(),
        partial_end_vv: oplog.vv().clone(),
        start_timestamp,
        start_frontiers: f,
        end_timestamp: timestamp,
        change_num,
    })
}

pub(crate) fn decode_snapshot_blob_meta(
    parsed: ParsedHeaderAndBody,
) -> LoroResult<ImportBlobMetadata> {
    let (oplog_bytes, is_shallow) = _decode_snapshot_meta_partial(parsed.body)?;
    decode_snapshot_blob_meta_from_parts(oplog_bytes.to_vec().into(), is_shallow)
}

pub(crate) fn decode_snapshot_blob_meta_bytes(
    parsed: ParsedHeaderAndBodyBytes,
) -> LoroResult<ImportBlobMetadata> {
    let (oplog_bytes, is_shallow) = _decode_snapshot_meta_partial_bytes(parsed.body)?;
    decode_snapshot_blob_meta_from_parts(oplog_bytes, is_shallow)
}

pub(crate) fn decode_updates_blob_meta(
    parsed: ParsedHeaderAndBody,
) -> LoroResult<ImportBlobMetadata> {
    decode_updates_blob_meta_from_body(parsed.body.to_vec().into())
}

pub(crate) fn decode_updates_blob_meta_bytes(
    parsed: ParsedHeaderAndBodyBytes,
) -> LoroResult<ImportBlobMetadata> {
    decode_updates_blob_meta_from_body(parsed.body)
}

fn decode_updates_blob_meta_from_body(body: Bytes) -> LoroResult<ImportBlobMetadata> {
    let mut oplog = new_metadata_oplog();
    let changes = decode_updates(&mut oplog, body)?;
    let mut start_vv = VersionVector::new();
    let mut end_vv = VersionVector::new();
    for c in changes.iter() {
        match start_vv.get(&c.id.peer).copied() {
            Some(start) if start <= c.id.counter => {}
            _ => {
                start_vv.insert(c.id.peer, c.id.counter);
            }
        }
        match end_vv.get(&c.id.peer).copied() {
            Some(end) if end >= c.ctr_end() => {}
            _ => {
                end_vv.insert(c.id.peer, c.ctr_end());
            }
        }
    }

    let mut start_frontiers = Frontiers::new();
    for c in changes.iter() {
        for dep in c.deps().iter() {
            if let Some(start_counter) = start_vv.get(&dep.peer) {
                if *start_counter > dep.counter {
                    start_frontiers.push(dep);
                }
            } else if end_vv.get(&dep.peer).is_none() {
                start_frontiers.push(dep);
            }
        }
    }

    Ok(ImportBlobMetadata {
        mode: EncodedBlobMode::Updates,
        partial_start_vv: start_vv,
        partial_end_vv: end_vv,
        start_timestamp: changes.first().map(|x| x.timestamp).unwrap_or(0),
        start_frontiers,
        end_timestamp: changes.last().map(|x| x.timestamp).unwrap_or(0),
        change_num: changes.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        encoding::ExportMode, handler::HandlerTrait, utils::kv_wrapper::KvWrapper, MapHandler,
    };

    fn snapshot_sections(doc: &LoroDoc) -> Snapshot {
        let encoded = doc.export(ExportMode::Snapshot).unwrap();
        let parsed = crate::encoding::parse_header_and_body(&encoded, true).unwrap();
        _decode_snapshot_bytes(Bytes::copy_from_slice(parsed.body)).unwrap()
    }

    /// Imports `encoded` from a buffer whose drop is observable, runs `after`,
    /// and returns whether the buffer was released.
    fn input_released_after(encoded: &[u8], after: impl FnOnce(&LoroDoc)) -> bool {
        let parsed = crate::encoding::parse_header_and_body(encoded, true).unwrap();
        input_body_released_after(parsed.body, after)
    }

    fn input_body_released_after(body: &[u8], after: impl FnOnce(&LoroDoc)) -> bool {
        struct Owner(Vec<u8>, Arc<std::sync::atomic::AtomicBool>);
        impl AsRef<[u8]> for Owner {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        impl Drop for Owner {
            fn drop(&mut self) {
                self.1.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let body = Bytes::from_owner(Owner(body.to_vec(), released.clone()));
        let doc = LoroDoc::new_auto_commit();
        doc.with_barrier(|| decode_snapshot(&doc, body, Default::default()))
            .unwrap();
        after(&doc);
        let ans = released.load(std::sync::atomic::Ordering::SeqCst);
        drop(doc);
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
        ans
    }

    fn doc_with_history() -> (LoroDoc, Frontiers) {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let map = doc.get_map("m");
        for i in 0..200 {
            map.insert(&format!("k{i}"), "v".repeat(100)).unwrap();
        }
        doc.commit_then_renew();
        let middle = doc.oplog_frontiers();
        let text = doc.get_text("t");
        for _ in 0..50 {
            text.insert(0, "abc", crate::cursor::PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
        }
        (doc, middle)
    }

    /// A shallow root used to keep a slice of the whole import input, so the op
    /// log and state sections stayed allocated after their stores were rewritten
    /// (enough new data + `reclaim_memory` to trigger base SSTable compaction),
    /// uncounted by the statistics. Incremental L0 flushes intentionally keep
    /// small delta tables separate from the base snapshot slice until compacted.
    #[test]
    fn rewritten_stores_release_the_snapshot_input_buffer() {
        let (src, middle) = doc_with_history();
        let full = src.export(ExportMode::Snapshot).unwrap();
        let shallow = src.export(ExportMode::shallow_snapshot(&middle)).unwrap();
        let parsed = crate::encoding::parse_header_and_body(&shallow, true).unwrap();
        let sections = _decode_snapshot_bytes(Bytes::copy_from_slice(parsed.body)).unwrap();
        assert!(copy_shallow_sections(
            sections.oplog_bytes.len(),
            sections.state_bytes.as_ref().map_or(0, Bytes::len),
            sections.shallow_root_state_bytes.len()
        ));
        for (name, bytes) in [("full", &full), ("shallow", &shallow)] {
            let released = input_released_after(bytes, |doc| {
                assert_eq!(doc.get_deep_value(), src.get_deep_value());
                let map = doc.get_map("m");
                for i in 0..200 {
                    let mut v = String::new();
                    for j in 0..8 {
                        v.push_str(&format!(
                            "{i:04}_{j}_{:016x}_",
                            ((i * 8 + j) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        ));
                    }
                    map.insert(&format!("k{i}"), v).unwrap();
                    doc.commit_then_renew();
                }
                let text = doc.get_text("t");
                for i in 0..80 {
                    let mut chunk = String::new();
                    for j in 0..8 {
                        chunk.push_str(&format!(
                            "{i:03}_{j}_{:08x}_",
                            ((i * 8 + j) as u32).wrapping_mul(2654435761)
                        ));
                    }
                    text.insert(0, &chunk, crate::cursor::PosType::Unicode)
                        .unwrap();
                    doc.commit_then_renew();
                }
                let _ = doc.reclaim_memory();
            });
            assert!(released, "{name}: the input buffer is still allocated");
        }
    }

    #[test]
    fn snapshot_encoded_len_matches_written_len() {
        for snapshot in [
            Snapshot {
                oplog_bytes: Bytes::from_static(b"oplog"),
                state_bytes: Some(Bytes::from_static(b"state")),
                shallow_root_state_bytes: Bytes::new(),
            },
            Snapshot {
                oplog_bytes: Bytes::new(),
                state_bytes: None,
                shallow_root_state_bytes: Bytes::from_static(b"shallow"),
            },
        ] {
            let expected_len = snapshot.encoded_len().unwrap();
            let mut encoded = Vec::new();
            _encode_snapshot(&snapshot, &mut encoded);
            assert_eq!(encoded.len(), expected_len);
        }
    }

    #[test]
    fn decode_updates_rejects_truncated_block() {
        let doc = LoroDoc::new();
        let mut oplog = doc.oplog.lock();
        let err = decode_updates(&mut oplog, Bytes::from_static(&[0x02, 0x01]))
            .expect_err("truncated update block should be rejected");
        assert!(matches!(err, LoroError::DecodeError(_)));
    }

    #[test]
    fn full_export_round_trips_lazy_child_parent_conflict_but_shallow_rejects() {
        fn doc_with_child(root: &str) -> (LoroDoc, loro_common::ContainerID) {
            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(42).unwrap();
            let child = doc
                .get_map(root)
                .insert_container("child", MapHandler::new_detached())
                .unwrap();
            child.insert("value", root).unwrap();
            let child_id = child.id();
            (doc, child_id)
        }

        let (parent_a, child_a) = doc_with_child("parent-a");
        let (parent_b, child_b) = doc_with_child("parent-b");
        assert_eq!(child_a, child_b, "test setup needs the same child id");

        let mut sections_a = snapshot_sections(&parent_a);
        let sections_b = snapshot_sections(&parent_b);
        let state_a = KvWrapper::new_mem();
        state_a
            .import(sections_a.state_bytes.take().unwrap())
            .unwrap();
        let state_b = KvWrapper::new_mem();
        state_b.import(sections_b.state_bytes.unwrap()).unwrap();
        let child_key = child_a.to_bytes();
        state_a.insert(&child_key, state_b.get(&child_key).unwrap());

        let target = LoroDoc::new();
        decode_snapshot_inner(
            Snapshot {
                oplog_bytes: sections_a.oplog_bytes,
                state_bytes: Some(state_a.export()),
                shallow_root_state_bytes: sections_a.shallow_root_state_bytes,
            },
            &target,
            Default::default(),
        )
        .unwrap();

        // Full snapshot export is a byte-faithful round-trip of the imported kv and does not
        // re-derive the container graph, so it must succeed even with conflicting lazy parent
        // metadata. The alive-container walk (and its validation) now only runs for shallow
        // exports, which must still reject the conflict.
        let reexported = target
            .export(ExportMode::Snapshot)
            .expect("full export round-trips lazy state without walking it");
        let reimported = LoroDoc::new();
        reimported.import(&reexported).unwrap();

        let err = target
            .export(ExportMode::StateOnly(None))
            .expect_err("shallow export walks the graph and must reject the conflict");
        assert!(err.to_string().contains("snapshot state encodes parent"));
    }

    #[test]
    fn full_export_round_trips_malformed_lazy_wrapper_but_shallow_rejects() {
        let source = LoroDoc::new_auto_commit();
        source.get_map("root").insert("value", 1).unwrap();
        let mut sections = snapshot_sections(&source);
        let state = KvWrapper::new_mem();
        state.import(sections.state_bytes.take().unwrap()).unwrap();
        let root = loro_common::ContainerID::new_root("root", crate::ContainerType::Map);
        state.insert(
            &root.to_bytes(),
            Bytes::from(vec![crate::ContainerType::Map.to_u8()]),
        );

        let target = LoroDoc::new();
        decode_snapshot_inner(
            Snapshot {
                oplog_bytes: sections.oplog_bytes,
                state_bytes: Some(state.export()),
                shallow_root_state_bytes: sections.shallow_root_state_bytes,
            },
            &target,
            Default::default(),
        )
        .unwrap();

        // Full snapshot export no longer decodes lazy wrappers, so the malformed entry is
        // round-tripped as-is; the error surfaces where the wrapper is actually read, e.g. the
        // shallow-export walk.
        target
            .export(ExportMode::Snapshot)
            .expect("full export round-trips lazy state without decoding it");

        let err = target
            .export(ExportMode::StateOnly(None))
            .expect_err("shallow export decodes the wrapper and must return an error");
        assert!(err.to_string().contains("Decode container state failed"));
    }

    #[test]
    fn unpin_shared_sections_decisions() {
        fn assert_unpin(
            oplog_len: usize,
            state_len: Option<usize>,
            shallow_len: usize,
            expect_oplog_copied: bool,
            expect_state_copied: bool,
            expect_shallow_copied: bool,
        ) {
            struct Owner(Vec<u8>, Arc<std::sync::atomic::AtomicBool>);
            impl AsRef<[u8]> for Owner {
                fn as_ref(&self) -> &[u8] {
                    &self.0
                }
            }
            impl Drop for Owner {
                fn drop(&mut self) {
                    self.1.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }

            let state_bytes_len = state_len.unwrap_or(0);
            let total = oplog_len + state_bytes_len + shallow_len;
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let shared = Bytes::from_owner(Owner(vec![7u8; total.max(1)], dropped.clone()));
            let base = shared.as_ptr() as usize;
            let base_end = base + total.max(1);
            let is_copied = |b: &Bytes| !(base..base_end).contains(&(b.as_ptr() as usize));

            let oplog_bytes = shared.slice(0..oplog_len);
            let state_bytes = state_len.map(|n| shared.slice(oplog_len..oplog_len + n));
            let shallow_root_state_bytes = shared
                .slice(oplog_len + state_bytes_len..oplog_len + state_bytes_len + shallow_len);
            drop(shared);

            let mut snapshot = Snapshot {
                oplog_bytes,
                state_bytes,
                shallow_root_state_bytes,
            };
            snapshot.unpin_shared_sections();

            assert_eq!(
                is_copied(&snapshot.oplog_bytes),
                expect_oplog_copied,
                "oplog ({oplog_len}, {state_len:?}, {shallow_len})"
            );
            if let Some(state) = &snapshot.state_bytes {
                assert_eq!(
                    is_copied(state),
                    expect_state_copied,
                    "state ({oplog_len}, {state_len:?}, {shallow_len})"
                );
            } else {
                assert!(!expect_state_copied);
            }
            if shallow_len > 0 {
                assert_eq!(
                    is_copied(&snapshot.shallow_root_state_bytes),
                    expect_shallow_copied,
                    "shallow ({oplog_len}, {state_len:?}, {shallow_len})"
                );
            }

            // Dropping only the still-shared sections must release `Owner`.
            if !expect_oplog_copied {
                snapshot.oplog_bytes = Bytes::new();
            }
            if !expect_state_copied {
                snapshot.state_bytes = None;
            }
            if !expect_shallow_copied {
                snapshot.shallow_root_state_bytes = Bytes::new();
            }
            assert!(
                dropped.load(std::sync::atomic::Ordering::SeqCst),
                "copied section unexpectedly still pinned Owner ({oplog_len}, {state_len:?}, {shallow_len})"
            );
        }

        // Full snapshot: copy the smaller section only when the larger side is
        // at least 4 KiB and >= 8x the smaller side.
        assert_unpin(4096, Some(512), 0, false, true, false);
        assert_unpin(512, Some(4096), 0, true, false, false);
        assert_unpin(4096, Some(513), 0, false, false, false);
        assert_unpin(513, Some(4096), 0, false, false, false);
        assert_unpin(100_000, Some(100_000), 0, false, false, false);
        assert_unpin(2048, Some(64), 0, false, false, false);
        assert_unpin(64, Some(2048), 0, false, false, false);
        assert_unpin(100_000, None, 0, false, false, false);

        // Shallow snapshot:
        // 1. `copy_shallow_sections` (`oplog * 8 >= state + shallow`) copies shallow + state.
        assert_unpin(100, Some(400), 400, false, true, true);
        // 2. Small proportional shallow snapshot stays zero-copy.
        assert_unpin(100, Some(2000), 400, false, false, false);
        // 3. Small shallow root under large proportional oplog + state copies shallow root.
        assert_unpin(12_500, Some(100_000), 400, false, false, true);
        // 4. Huge state copies both oplog and shallow root.
        assert_unpin(100, Some(8192), 400, true, false, true);
        // 5. Large `state_bytes == None` (`need_calc`) shallow snapshot with small root copies shallow root.
        assert_unpin(8192, None, 400, false, false, true);
    }

    fn pseudo_random_str(seed: u64, len: usize) -> String {
        let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.push((b'a' + (x % 26) as u8) as char);
        }
        out
    }

    #[test]
    fn full_snapshot_rewriting_only_oplog_releases_input_buffer() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        let text = src.get_text("t");
        // Build a large history that ends in a tiny current state.
        for i in 0..160 {
            let chunk = pseudo_random_str(i as u64, 256);
            text.insert(0, &chunk, crate::cursor::PosType::Unicode)
                .unwrap();
            src.commit_then_renew();
            if i + 1 < 160 {
                text.delete(0, 256, crate::cursor::PosType::Unicode)
                    .unwrap();
                src.commit_then_renew();
            }
        }
        let encoded = src.export(ExportMode::Snapshot).unwrap();
        let parsed = crate::encoding::parse_header_and_body(&encoded, true).unwrap();
        let sections = _decode_snapshot_bytes(Bytes::copy_from_slice(parsed.body)).unwrap();
        assert!(sections.shallow_root_state_bytes.is_empty());
        let state_len = sections.state_bytes.as_ref().unwrap().len();
        let oplog_len = sections.oplog_bytes.len();
        assert!(
            should_copy_smaller_section(oplog_len, state_len),
            "expected oplog ({oplog_len}) >= 4096 and >= 8x state ({state_len})"
        );

        let expected = src.get_deep_value();
        let released = input_released_after(&encoded, |doc| {
            // Read DocState (populating kv_block_cache too) and do NOT call
            // reclaim_memory() or rewrite DocState's base SSTable.
            assert_eq!(doc.get_deep_value(), expected);

            // Append enough new history and flush only OpLog to trigger OpLog
            // base SSTable compaction (`suffix >= base / 2`).
            doc.set_peer_id(2).unwrap();
            let extra = doc.get_text("extra");
            for i in 0..240 {
                let chunk = pseudo_random_str((i + 10_000) as u64, 256);
                extra
                    .insert(0, &chunk, crate::cursor::PosType::Unicode)
                    .unwrap();
                doc.commit_then_renew();
            }
            {
                let oplog = doc.oplog().lock();
                oplog.compact_history();
                oplog.flush_kv();
            }
            // DocState was never flushed/reclaimed and still serves the imported value.
            assert_eq!(doc.get_map("m").len(), 0);
            assert_eq!(doc.get_text("t").to_string().len(), 256);
        });
        assert!(
            released,
            "rewriting only OpLog should release a large-oplog full snapshot input buffer"
        );
    }

    #[test]
    fn full_snapshot_rewriting_only_state_releases_input_buffer() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        src.get_map("m").insert("k", "v").unwrap();
        src.commit_then_renew();

        let mut sections = snapshot_sections(&src);
        let state_kv = KvWrapper::new_mem();
        state_kv
            .import(sections.state_bytes.take().unwrap())
            .unwrap();
        // Pad state with valid empty-map entries until state_len >= 4096 and >= 8x oplog_len.
        let empty_map_state = state_kv.get(&src.get_map("m").id().to_bytes()).unwrap();
        let mut padded_count = 0usize;
        for i in 0..400 {
            let cid = loro_common::ContainerID::new_root(
                &format!("pad_{i:04}_{}", pseudo_random_str(i as u64, 24)),
                crate::ContainerType::Map,
            );
            state_kv.insert(&cid.to_bytes(), empty_map_state.clone());
            padded_count += 1;
        }
        let large_state_bytes = state_kv.export();
        let oplog_len = sections.oplog_bytes.len();
        let state_len = large_state_bytes.len();
        assert!(
            should_copy_smaller_section(state_len, oplog_len),
            "expected state ({state_len}) >= 4096 and >= 8x oplog ({oplog_len})"
        );

        let snapshot = Snapshot {
            oplog_bytes: sections.oplog_bytes,
            state_bytes: Some(large_state_bytes),
            shallow_root_state_bytes: Bytes::new(),
        };
        let mut body = Vec::new();
        _encode_snapshot(&snapshot, &mut body);

        let released = input_body_released_after(&body, |doc| {
            // Rewrite only DocState's base SSTable via cold-demotion + flush
            // without touching OpLog or calling reclaim_memory(). Use a key
            // past `pad_*` so creation does not cache a base SSTable block in
            // `kv_block_cache`.
            doc.set_peer_id(2).unwrap();
            let big = doc.get_map("zzz_big");
            for i in 0..500 {
                big.insert(&format!("k_{i}"), pseudo_random_str((i + 5000) as u64, 96))
                    .unwrap();
            }
            doc.commit_then_renew();
            {
                let mut state = doc.app_state().lock();
                let _ = state.store.demote_cold_states(0, &Default::default(), true);
                state.flush_kv();
            }
            assert_eq!(doc.oplog_vv().get(&1).copied(), Some(1));
        });
        assert!(
            released,
            "rewriting only DocState should release a large-state full snapshot input buffer (padded {padded_count} entries)"
        );
    }

    #[test]
    fn full_snapshot_proportional_input_stays_zero_copy() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        let map = src.get_map("m");
        for i in 0..80 {
            map.insert(&format!("k{i}"), pseudo_random_str(i as u64, 128))
                .unwrap();
        }
        src.commit_then_renew();
        let encoded = src.export(ExportMode::Snapshot).unwrap();
        let parsed = crate::encoding::parse_header_and_body(&encoded, true).unwrap();
        let sections = _decode_snapshot_bytes(Bytes::copy_from_slice(parsed.body)).unwrap();
        let oplog_len = sections.oplog_bytes.len();
        let state_len = sections.state_bytes.as_ref().unwrap().len();
        assert!(
            !should_copy_smaller_section(oplog_len, state_len)
                && !should_copy_smaller_section(state_len, oplog_len),
            "expected proportional sections: oplog={oplog_len}, state={state_len}"
        );

        let released = input_released_after(&encoded, |doc| {
            doc.set_peer_id(2).unwrap();
            let extra = doc.get_map("extra");
            for i in 0..120 {
                extra
                    .insert(&format!("e{i}"), pseudo_random_str((i + 1000) as u64, 128))
                    .unwrap();
                doc.commit_then_renew();
            }
            // Rewriting only OpLog does NOT release a proportional snapshot yet,
            // because DocState intentionally kept a zero-copy slice.
            {
                let oplog = doc.oplog().lock();
                oplog.compact_history();
                oplog.flush_kv();
            }
        });
        assert!(
            !released,
            "proportional snapshot should keep zero-copy state slice until DocState is also rewritten"
        );
    }

    #[test]
    fn shallow_snapshot_small_root_with_proportional_stores_releases_input_buffer() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        src.get_map("m")
            .insert("k", pseudo_random_str(1, 256))
            .unwrap();
        src.commit_then_renew();
        let middle = src.oplog_frontiers();

        let text = src.get_text("t");
        for i in 0..80 {
            text.insert(
                0,
                &pseudo_random_str(i as u64, 128),
                crate::cursor::PosType::Unicode,
            )
            .unwrap();
            src.commit_then_renew();
        }
        let encoded_shallow = src.export(ExportMode::shallow_snapshot(&middle)).unwrap();
        let parsed = crate::encoding::parse_header_and_body(&encoded_shallow, true).unwrap();
        let mut sections = _decode_snapshot_bytes(Bytes::copy_from_slice(parsed.body)).unwrap();

        let shallow_kv = KvWrapper::new_mem();
        shallow_kv
            .import(sections.shallow_root_state_bytes.clone())
            .unwrap();
        let empty_map_state = shallow_kv.get(&src.get_map("m").id().to_bytes()).unwrap();

        // Expand `state_bytes` so `oplog_len * 8 < state_len + shallow_len` (copy_shallow_sections
        // is false) and `state_len < 8 * (oplog_len + shallow_len)`, while `oplog + state` is
        // >= 4 KiB and >= 8x `shallow_len`.
        let state_kv = KvWrapper::new_mem();
        state_kv
            .import(sections.state_bytes.take().unwrap())
            .unwrap();
        let target_state_len = sections.oplog_bytes.len() * 8 + 100;
        let mut i = 0usize;
        let mut add_pads = |count: usize| {
            for _ in 0..count {
                let cid = loro_common::ContainerID::new_root(
                    &format!("pad_{i:04}_{}", pseudo_random_str(i as u64, 24)),
                    crate::ContainerType::Map,
                );
                state_kv.insert(&cid.to_bytes(), empty_map_state.clone());
                i += 1;
            }
        };
        let initial_len = state_kv.export().len();
        if initial_len < target_state_len {
            let approx_entry_bytes = empty_map_state.len() + 36;
            let bulk = ((target_state_len - initial_len) / approx_entry_bytes) * 3 / 4;
            add_pads(bulk);
        }
        while state_kv.export().len() < target_state_len {
            add_pads(5);
        }
        let state_bytes = state_kv.export();
        let oplog_len = sections.oplog_bytes.len();
        let state_len = state_bytes.len();
        let shallow_len = sections.shallow_root_state_bytes.len();
        assert!(!copy_shallow_sections(oplog_len, state_len, shallow_len));
        assert!(!should_copy_smaller_section(
            state_len,
            oplog_len.saturating_add(shallow_len)
        ));
        assert!(should_copy_smaller_section(
            oplog_len.saturating_add(state_len),
            shallow_len
        ));

        let snapshot = Snapshot {
            oplog_bytes: sections.oplog_bytes,
            state_bytes: Some(state_bytes),
            shallow_root_state_bytes: sections.shallow_root_state_bytes,
        };
        let mut body = Vec::new();
        _encode_snapshot(&snapshot, &mut body);

        let released = input_body_released_after(&body, |doc| {
            // Rewrite both OpLog and DocState (via edit + reclaim_memory).
            // GcStore still holds `shallow_root_state_bytes` for the doc's
            // lifetime, so it must have been copied out on import.
            doc.set_peer_id(2).unwrap();
            let big = doc.get_map("zzz_big");
            for j in 0..600 {
                big.insert(&format!("k_{j}"), pseudo_random_str((j + 9000) as u64, 96))
                    .unwrap();
                doc.commit_then_renew();
            }
            let _ = doc.reclaim_memory();
        });
        assert!(
            released,
            "shallow root must not pin a larger proportional oplog + state input buffer after reclaim_memory"
        );
    }

    #[test]
    fn decode_snapshot_slice_rejects_invalid_lengths_and_detaches_sections() {
        let err = _decode_snapshot_slice(&[100, 0, 0, 0, 1, 2, 3])
            .err()
            .expect("truncated slice should fail before allocating");
        assert!(matches!(err, LoroError::DecodeError(_)));

        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        let map = src.get_map("m");
        for i in 0..80 {
            map.insert(&format!("k{i}"), pseudo_random_str(i as u64, 128))
                .unwrap();
        }
        src.commit_then_renew();
        let encoded = src.export(ExportMode::Snapshot).unwrap();
        let doc = LoroDoc::from_snapshot(&encoded).unwrap();
        assert_eq!(doc.get_deep_value(), src.get_deep_value());
    }
}
