pub(crate) mod arena;
pub(crate) mod fast_snapshot;
pub(crate) mod json_schema;
mod outdated_encode_reordered;
mod shallow_snapshot;
pub(crate) mod value;
pub(crate) mod value_register;
pub(crate) use outdated_encode_reordered::{
    decode_op, encode_op, get_op_prop, str_unicode_len, DecodedBlockBuffers, EncodedDeleteStartId,
    IterableEncodedDeleteStartId,
};
use outdated_encode_reordered::{import_changes_to_oplog, ImportChangesResult};
#[doc(hidden)]
pub use value::{EncodedTreeMove, MarkStart, OwnedFutureValue, OwnedValue, RawTreeMove};

use crate::oplog::ImportedValues;
use crate::version::{Frontiers, VersionRange};
use crate::LoroDoc;
use crate::{arena::SharedArena, change::Change};
use crate::{oplog::OpLog, LoroError, VersionVector};
use bytes::Bytes;
use loro_common::{IdSpan, InternalString, LoroEncodeError, LoroResult, ID};
use std::borrow::Cow;

/// The mode of the export.
///
/// Loro CRDT internally consists of two parts: document history and current document state.
/// The export modes offer various options to meet different requirements.
/// These modes do not include remote changes waiting for missing dependencies.
/// Persist those separately with [`LoroDoc::export_pending_updates`].
///
/// - CRDT property: Documents maintain consistent states when they receive the same set of updates.
/// - In real-time collaboration, peers typically only need to synchronize updates
///   (operations/history) to achieve consistency.
///
/// ## Update Export
///
/// - Exports only the history part, containing multiple operations.
/// - Suitable for real-time collaboration scenarios where peers only need to synchronize updates.
///
/// ## Snapshot Export
///
/// ### Default Snapshot
///
/// - Includes complete history and current full state.
///
/// ### Shallow Snapshot
///
/// - Contains the complete current state.
/// - Retains partial history starting from a specified version.
///
/// ### State-only Snapshot
///
/// - Exports the state of the target version.
/// - Includes a minimal set of operation history.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum ExportMode<'a> {
    /// It contains the full history and the current state of the document.
    Snapshot,
    /// It contains the history since the `from` version vector.
    Updates { from: Cow<'a, VersionVector> },
    /// This mode exports the history in the specified range.
    UpdatesInRange { spans: Cow<'a, [IdSpan]> },
    /// The shallow snapshot only contains the history since the target frontiers
    ShallowSnapshot(Cow<'a, Frontiers>),
    /// The state only snapshot exports the state of the target version
    /// with a minimal set of history (a few ops).
    ///
    /// It's a shallow snapshot with depth=1 at the target version.
    /// If the target version is None, it will use the latest version as the target version.
    StateOnly(Option<Cow<'a, Frontiers>>),
    /// The snapshot at the specified frontiers. It contains the full history
    /// till the target frontiers and the state at the target frontiers.
    SnapshotAt { version: Cow<'a, Frontiers> },
}

impl<'a> ExportMode<'a> {
    /// It contains the full history and the current state of the document.
    pub fn snapshot() -> Self {
        ExportMode::Snapshot
    }

    /// It contains the history since the `from` version vector.
    pub fn updates(from: &'a VersionVector) -> Self {
        ExportMode::Updates {
            from: Cow::Borrowed(from),
        }
    }

    /// It contains the history since the `from` version vector.
    pub fn updates_owned(from: VersionVector) -> Self {
        ExportMode::Updates {
            from: Cow::Owned(from),
        }
    }

    /// It contains all the history of the document.
    pub fn all_updates() -> Self {
        ExportMode::Updates {
            from: Cow::Owned(Default::default()),
        }
    }

    /// This mode exports the history in the specified range.
    pub fn updates_in_range(spans: impl Into<Cow<'a, [IdSpan]>>) -> Self {
        ExportMode::UpdatesInRange {
            spans: spans.into(),
        }
    }

    /// The shallow snapshot only contains the history since the target frontiers.
    pub fn shallow_snapshot(frontiers: &'a Frontiers) -> Self {
        ExportMode::ShallowSnapshot(Cow::Borrowed(frontiers))
    }

    /// The shallow snapshot only contains the history since the target frontiers.
    pub fn shallow_snapshot_owned(frontiers: Frontiers) -> Self {
        ExportMode::ShallowSnapshot(Cow::Owned(frontiers))
    }

    /// The shallow snapshot only contains the history since the target frontiers.
    pub fn shallow_snapshot_since(id: ID) -> Self {
        let frontiers = Frontiers::from_id(id);
        ExportMode::ShallowSnapshot(Cow::Owned(frontiers))
    }

    /// The state only snapshot exports the state of the target version
    /// with a minimal set of history (a few ops).
    ///
    /// It's a shallow snapshot with depth=1 at the target version.
    /// If the target version is None, it will use the latest version as the target version.
    pub fn state_only(frontiers: Option<&'a Frontiers>) -> Self {
        ExportMode::StateOnly(frontiers.map(Cow::Borrowed))
    }

    /// The snapshot at the specified frontiers. It contains the full history
    /// till the target frontiers and the state at the target frontiers.
    pub fn snapshot_at(frontiers: &'a Frontiers) -> Self {
        ExportMode::SnapshotAt {
            version: Cow::Borrowed(frontiers),
        }
    }

    /// This mode exports the history within the specified version vector.
    pub fn updates_till(vv: &VersionVector) -> ExportMode<'static> {
        let mut spans = Vec::with_capacity(vv.len());
        for (peer, counter) in vv.iter() {
            if *counter > 0 {
                spans.push(IdSpan::new(*peer, 0, *counter));
            }
        }

        ExportMode::UpdatesInRange {
            spans: Cow::Owned(spans),
        }
    }
}

const MAGIC_BYTES: [u8; 4] = *b"loro";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodeMode {
    // This is a config option, it won't be used in encoding.
    Auto = 255,
    OutdatedRle = 1,
    OutdatedSnapshot = 2,
    FastSnapshot = 3,
    FastUpdates = 4,
}

impl EncodeMode {
    pub fn to_bytes(self) -> [u8; 2] {
        (self as u16).to_be_bytes()
    }

    pub fn is_snapshot(self) -> bool {
        matches!(
            self,
            EncodeMode::OutdatedSnapshot | EncodeMode::FastSnapshot
        )
    }
}

impl TryFrom<[u8; 2]> for EncodeMode {
    type Error = LoroError;

    fn try_from(value: [u8; 2]) -> Result<Self, Self::Error> {
        match u16::from_be_bytes(value) {
            1 => Ok(EncodeMode::OutdatedRle),
            2 => Ok(EncodeMode::OutdatedSnapshot),
            3 => Ok(EncodeMode::FastSnapshot),
            4 => Ok(EncodeMode::FastUpdates),
            255 => Ok(EncodeMode::Auto),
            v => Err(LoroError::IncompatibleFutureEncodingError(v as usize)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportStatus {
    pub success: VersionRange,
    pub pending: Option<VersionRange>,
}

/// What happened to one blob of [`LoroDoc::import_batch_detailed`](crate::LoroDoc::import_batch_detailed).
#[derive(Debug, PartialEq)]
pub enum ImportBlobOutcome {
    /// The blob was imported, and its changes are in the document.
    ///
    /// This is the status its import returned at its turn in the batch. Changes in
    /// `pending` wait for a dependency, which a later blob of the same batch may have
    /// brought: the status of that blob then counts them in its `success`.
    Imported(ImportStatus),
    /// The blob failed on its own, and the other blobs were imported without it.
    ///
    /// Conflicting ids ([`LoroError::UsedOpID`]), bytes that do not decode and a bad
    /// checksum are found before anything of the blob is applied.
    Failed(LoroError),
    /// The blob imported, but the closing checkout of the batch failed and the whole
    /// batch was rolled back, so nothing of this blob is in the document.
    ///
    /// The error is in [`ImportBatchDetail::rollback_error`]. The checkout checks the
    /// batch as a whole and cannot say which blob it rejected.
    RolledBack,
}

/// The result of [`LoroDoc::import_batch_detailed`](crate::LoroDoc::import_batch_detailed).
#[derive(Debug, PartialEq)]
pub struct ImportBatchDetail {
    /// One outcome per blob, in the order the blobs were passed.
    pub blobs: Vec<ImportBlobOutcome>,
    /// The batch as a whole: `success` is everything its blobs imported, and `pending`
    /// is everything the document still waits for when the batch ends, updates
    /// parked before the batch included.
    pub status: ImportStatus,
    /// The error of the closing checkout, when it failed and the whole batch was
    /// rolled back. The document is then as it was before the call, no blob is
    /// [`ImportBlobOutcome::Imported`], and `status.success` is empty.
    pub rollback_error: Option<LoroError>,
}

pub(crate) fn decode_oplog(
    oplog: &mut OpLog,
    parsed: ParsedHeaderAndBody,
    values: ImportedValues,
) -> Result<ImportStatus, LoroError> {
    let changes =
        decode_oplog_changes_blob(oplog, parsed.mode, BlobBytes::Slice(parsed.body), values)?;
    // Outdated decoders do not go through `import_changes_and_apply`. Compare
    // here so a restored outdated import still honors the caller's mode.
    let changes = oplog.check_and_trim_known_part_of_changes(changes, values)?;
    let result = apply_decoded_changes_to_oplog(oplog, changes)?;
    if result.has_deps_before_shallow_root {
        return Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion);
    }

    Ok(result.status)
}

fn dispatch_import_mode<A, T>(
    mode: EncodeMode,
    arg: A,
    on_snapshot: impl FnOnce(A) -> LoroResult<T>,
    on_updates: impl FnOnce(A) -> LoroResult<T>,
) -> LoroResult<T> {
    match mode {
        EncodeMode::Auto => unreachable!(),
        EncodeMode::OutdatedRle | EncodeMode::OutdatedSnapshot => {
            Err(LoroError::ImportUnsupportedEncodingMode)
        }
        EncodeMode::FastSnapshot => on_snapshot(arg),
        EncodeMode::FastUpdates => on_updates(arg),
    }
}

/// Borrowed or ref-counted encoded blob bytes.
///
/// Callers MUST validate section bounds on [`Self::as_slice`] before calling
/// [`Self::slice_range`] or [`Self::into_bytes`], so malformed borrowed inputs
/// never trigger allocations before validation fails.
#[derive(Clone)]
pub(crate) enum BlobBytes<'a> {
    Slice(&'a [u8]),
    Bytes(Bytes),
}

impl<'a> BlobBytes<'a> {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Slice(bytes) => bytes,
            Self::Bytes(bytes) => bytes,
        }
    }

    #[inline]
    pub(crate) fn slice_range(&self, range: std::ops::Range<usize>) -> Bytes {
        match self {
            Self::Slice(bytes) => Bytes::copy_from_slice(&bytes[range]),
            Self::Bytes(bytes) => bytes.slice(range),
        }
    }

    #[inline]
    pub(crate) fn into_bytes(self) -> Bytes {
        match self {
            Self::Slice(bytes) => Bytes::copy_from_slice(bytes),
            Self::Bytes(bytes) => bytes,
        }
    }

    #[inline]
    pub(crate) fn is_owned(&self) -> bool {
        matches!(self, Self::Bytes(_))
    }
}

pub(crate) fn decode_oplog_changes_blob(
    oplog: &mut OpLog,
    mode: EncodeMode,
    body: BlobBytes<'_>,
    values: ImportedValues,
) -> Result<Vec<Change>, LoroError> {
    dispatch_import_mode(
        mode,
        (oplog, body),
        |(oplog, body)| fast_snapshot::decode_oplog(oplog, body, values),
        |(oplog, body)| fast_snapshot::decode_updates(oplog, body.as_slice()),
    )
}

#[cfg(test)]
pub(crate) fn decode_oplog_changes(
    oplog: &mut OpLog,
    parsed: ParsedHeaderAndBody,
    values: ImportedValues,
) -> Result<Vec<Change>, LoroError> {
    decode_oplog_changes_blob(oplog, parsed.mode, BlobBytes::Slice(parsed.body), values)
}

pub(crate) struct ApplyDecodedChangesResult {
    pub status: ImportStatus,
    pub has_deps_before_shallow_root: bool,
}

pub(crate) fn apply_decoded_changes_to_oplog(
    oplog: &mut OpLog,
    changes: Vec<Change>,
) -> LoroResult<ApplyDecodedChangesResult> {
    let ImportChangesResult {
        mut imported,
        latest_ids,
        pending_changes,
        changes_that_have_deps_before_shallow_root,
    } = import_changes_to_oplog(changes, oplog)?;

    // TODO: PERF: should we use hashmap to filter latest_ids with the same peer first?
    let dropped_trimmed = oplog.try_apply_pending(latest_ids, Some(&mut imported))?;
    // Applying previously parked pending ops can unlock deps of `pending_changes`.
    // Those are applied here (and counted in `imported`); only still-blocked ones
    // remain in the returned pending range.
    let (pending, dropped_unknown) =
        oplog.import_unknown_lamport_pending_changes(pending_changes, Some(&mut imported))?;
    Ok(ApplyDecodedChangesResult {
        status: ImportStatus {
            success: imported,
            pending: (!pending.is_empty()).then_some(pending),
        },
        has_deps_before_shallow_root: !changes_that_have_deps_before_shallow_root.is_empty()
            || dropped_trimmed
            || dropped_unknown,
    })
}

pub(crate) struct ParsedHeaderAndBody<'a> {
    #[allow(dead_code)]
    pub checksum: [u8; 16],
    #[allow(dead_code)]
    pub checksum_body: &'a [u8],
    pub mode: EncodeMode,
    pub body: &'a [u8],
}

impl<'a> ParsedHeaderAndBody<'a> {
    pub(crate) fn from_mode_and_body(mode: EncodeMode, body: &'a [u8]) -> Self {
        Self {
            checksum: [0; 16],
            checksum_body: &[],
            mode,
            body,
        }
    }
}

const XXH_SEED: u32 = u32::from_le_bytes(*b"LORO");
fn verify_checksum(mode: EncodeMode, checksum: &[u8; 16], checksum_body: &[u8]) -> LoroResult<()> {
    match mode {
        EncodeMode::OutdatedRle | EncodeMode::OutdatedSnapshot => {
            if md5::compute(checksum_body).0 != *checksum {
                return Err(LoroError::DecodeChecksumMismatchError);
            }
        }
        EncodeMode::FastSnapshot | EncodeMode::FastUpdates => {
            let mut expected_bytes = [0; 4];
            expected_bytes.copy_from_slice(&checksum[12..16]);
            let expected = u32::from_le_bytes(expected_bytes);
            if xxhash_rust::xxh32::xxh32(checksum_body, XXH_SEED) != expected {
                return Err(LoroError::DecodeChecksumMismatchError);
            }
        }
        EncodeMode::Auto => {
            return Err(LoroError::DecodeError(
                "Invalid import mode `Auto` in encoded blob"
                    .to_string()
                    .into_boxed_str(),
            ));
        }
    }

    Ok(())
}

const MIN_HEADER_SIZE: usize = 22;
fn parse_header_parts(
    bytes: &[u8],
    check_checksum: bool,
) -> Result<([u8; 16], EncodeMode), LoroError> {
    if bytes.len() < MIN_HEADER_SIZE {
        return Err(LoroError::DecodeError("Invalid import data".into()));
    }
    if bytes[..4] != MAGIC_BYTES {
        return Err(LoroError::DecodeError("Invalid magic bytes".into()));
    }
    let checksum: [u8; 16] = bytes[4..20].try_into().unwrap();
    let mode: EncodeMode = [bytes[20], bytes[21]].try_into()?;
    if mode == EncodeMode::Auto {
        return Err(LoroError::DecodeError(
            "Invalid import mode `Auto` in encoded blob".into(),
        ));
    }
    if check_checksum {
        verify_checksum(mode, &checksum, &bytes[20..])?;
    }
    Ok((checksum, mode))
}

pub(crate) fn parse_header_and_body_blob(
    blob: BlobBytes<'_>,
    check_checksum: bool,
) -> Result<(EncodeMode, BlobBytes<'_>), LoroError> {
    let (_, mode) = parse_header_parts(blob.as_slice(), check_checksum)?;
    let body = match blob {
        BlobBytes::Slice(bytes) => BlobBytes::Slice(&bytes[MIN_HEADER_SIZE..]),
        BlobBytes::Bytes(bytes) => BlobBytes::Bytes(bytes.slice(MIN_HEADER_SIZE..)),
    };
    Ok((mode, body))
}

#[cfg(any(test, debug_assertions))]
pub(crate) fn parse_header_and_body(
    bytes: &[u8],
    check_checksum: bool,
) -> Result<ParsedHeaderAndBody<'_>, LoroError> {
    let (checksum, mode) = parse_header_parts(bytes, check_checksum)?;
    Ok(ParsedHeaderAndBody {
        mode,
        checksum_body: &bytes[20..],
        checksum,
        body: &bytes[MIN_HEADER_SIZE..],
    })
}

fn encode_snapshot_envelope(
    snapshot: &fast_snapshot::Snapshot,
) -> Result<Vec<u8>, LoroEncodeError> {
    let expected_len = snapshot
        .encoded_len()
        .and_then(|len| MIN_HEADER_SIZE.checked_add(len))
        .ok_or_else(|| LoroEncodeError::internal("snapshot length overflow"))?;
    let encoded = encode_with_capacity(EncodeMode::FastSnapshot, expected_len, &mut |ans| {
        fast_snapshot::_encode_snapshot(snapshot, ans);
        Ok(())
    })?;
    debug_assert_eq!(encoded.len(), expected_len);
    Ok(encoded)
}

pub(crate) fn export_fast_snapshot(doc: &LoroDoc) -> Result<Vec<u8>, LoroEncodeError> {
    let snapshot = fast_snapshot::encode_snapshot_inner(doc)?;
    encode_snapshot_envelope(&snapshot)
}

pub(crate) fn export_snapshot_at_inner(
    doc: &LoroDoc,
    frontiers: &Frontiers,
) -> Result<fast_snapshot::Snapshot, LoroEncodeError> {
    check_target_version_reachable(doc, frontiers)?;
    shallow_snapshot::encode_snapshot_at_inner(doc, frontiers)
}

pub(crate) fn export_snapshot_at(
    doc: &LoroDoc,
    frontiers: &Frontiers,
) -> Result<Vec<u8>, LoroEncodeError> {
    let snapshot = export_snapshot_at_inner(doc, frontiers)?;
    encode_snapshot_envelope(&snapshot)
}

pub(crate) fn export_fast_updates(doc: &LoroDoc, vv: &VersionVector) -> Vec<u8> {
    encode_with(EncodeMode::FastUpdates, &mut |ans| {
        fast_snapshot::encode_updates(doc, vv, ans);
        Ok(())
    })
    .unwrap()
}

#[cold]
#[inline(never)]
pub(crate) fn columnar_encode_failed() -> ! {
    panic!("columnar encode failed")
}

pub(crate) fn export_pending_updates(oplog: &OpLog) -> Result<Option<Vec<u8>>, LoroEncodeError> {
    let changes = oplog.pending_changes.export_changes(oplog.vv())?;
    if changes.is_empty() {
        return Ok(None);
    }

    encode_with(EncodeMode::FastUpdates, &mut |ans| {
        // A singleton block needs neither continuous history nor a DAG-resolved
        // Lamport. Never insert these incomplete changes into a ChangeStore.
        for change in &changes {
            let bytes =
                crate::oplog::encode_change_block(std::slice::from_ref(change), &oplog.arena);
            loro_common::write_uleb128(ans, bytes.len() as u64);
            ans.extend_from_slice(&bytes);
        }
        Ok(())
    })
    .map(Some)
}

pub(crate) fn encode_single_change_fast_update(change: &Change, arena: &SharedArena) -> Vec<u8> {
    if let Some(update) = crate::oplog::encode_single_op_update(change, arena) {
        return update;
    }
    let block = crate::oplog::encode_change_block(std::slice::from_ref(change), arena);
    let prefix_len = (u64::BITS - (block.len() as u64).leading_zeros()).div_ceil(7) as usize;
    encode_with_capacity(
        EncodeMode::FastUpdates,
        MIN_HEADER_SIZE + prefix_len + block.len(),
        &mut |output| {
            loro_common::write_uleb128(output, block.len() as u64);
            output.extend_from_slice(&block);
            Ok(())
        },
    )
    .unwrap()
}

#[inline]
fn uleb128_len(v: u64) -> usize {
    if v == 0 {
        1
    } else {
        (u64::BITS - v.leading_zeros()).div_ceil(7) as usize
    }
}

pub(crate) fn encode_update_slices(u32s: [u32; 5], slices: [&[u8]; 8]) -> Vec<u8> {
    let mut block_len = 0usize;
    for v in u32s {
        block_len += uleb128_len(v as u64);
    }
    for s in slices {
        block_len += uleb128_len(s.len() as u64) + s.len();
    }
    let prefix_len = uleb128_len(block_len as u64);
    let mut out = init_encoded_buf(
        EncodeMode::FastUpdates,
        MIN_HEADER_SIZE + prefix_len + block_len,
    );
    loro_common::write_uleb128(&mut out, block_len as u64);
    for v in u32s {
        loro_common::write_uleb128(&mut out, v as u64);
    }
    for s in slices {
        loro_common::write_uleb128(&mut out, s.len() as u64);
        out.extend_from_slice(s);
    }
    finish_encoded_checksum(&mut out);
    out
}

pub(crate) fn export_fast_updates_in_range(oplog: &OpLog, spans: &[IdSpan]) -> Vec<u8> {
    encode_with(EncodeMode::FastUpdates, &mut |ans| {
        fast_snapshot::encode_updates_in_range(oplog, spans, ans);
        Ok(())
    })
    .unwrap()
}

pub(crate) fn export_shallow_snapshot(
    doc: &LoroDoc,
    f: &Frontiers,
) -> Result<Vec<u8>, LoroEncodeError> {
    check_target_version_reachable(doc, f)?;
    let (snapshot, _) = shallow_snapshot::export_shallow_snapshot_inner(
        doc,
        f,
        shallow_snapshot::CachedShallowRoot::Prune,
    )?;
    encode_snapshot_envelope(&snapshot)
}

pub(crate) fn check_target_version_reachable(
    doc: &LoroDoc,
    f: &Frontiers,
) -> Result<(), LoroEncodeError> {
    let oplog = doc.oplog.lock();
    if !oplog.dag.can_export_shallow_snapshot_on(f) {
        return Err(LoroEncodeError::FrontiersNotFound(format!("{f:?}")));
    }

    Ok(())
}

pub(crate) fn export_state_only_snapshot(
    doc: &LoroDoc,
    f: &Frontiers,
) -> Result<Vec<u8>, LoroEncodeError> {
    check_target_version_reachable(doc, f)?;
    let (snapshot, _) = shallow_snapshot::export_state_only_snapshot_inner(doc, f)?;
    encode_snapshot_envelope(&snapshot)
}

pub(crate) fn encode_with(
    mode: EncodeMode,
    f: &mut dyn FnMut(&mut Vec<u8>) -> Result<(), LoroEncodeError>,
) -> Result<Vec<u8>, LoroEncodeError> {
    encode_with_capacity(mode, MIN_HEADER_SIZE, f)
}

fn init_encoded_buf(mode: EncodeMode, capacity: usize) -> Vec<u8> {
    let mut ans = Vec::with_capacity(capacity);
    let mut header = [0u8; MIN_HEADER_SIZE];
    header[..4].copy_from_slice(&MAGIC_BYTES);
    header[20..22].copy_from_slice(&mode.to_bytes());
    ans.extend_from_slice(&header);
    ans
}

fn finish_encoded_checksum(ans: &mut [u8]) {
    let checksum_body = &ans[20..];
    let checksum = xxhash_rust::xxh32::xxh32(checksum_body, XXH_SEED);
    ans[16..20].copy_from_slice(&checksum.to_le_bytes());
}

fn encode_with_capacity(
    mode: EncodeMode,
    capacity: usize,
    f: &mut dyn FnMut(&mut Vec<u8>) -> Result<(), LoroEncodeError>,
) -> Result<Vec<u8>, LoroEncodeError> {
    // HEADER
    let mut ans = init_encoded_buf(mode, capacity);

    // BODY
    f(&mut ans)?;

    // CHECKSUM in HEADER
    finish_encoded_checksum(&mut ans);
    Ok(ans)
}

pub(crate) fn decode_snapshot_blob(
    doc: &LoroDoc,
    mode: EncodeMode,
    body: BlobBytes<'_>,
    origin: InternalString,
) -> Result<ImportStatus, LoroError> {
    match mode {
        EncodeMode::OutdatedSnapshot => return Err(LoroError::ImportUnsupportedEncodingMode),
        EncodeMode::FastSnapshot => fast_snapshot::decode_snapshot(doc, body, origin)?,
        _ => {
            return Err(LoroError::DecodeError(
                format!("Invalid snapshot encoding mode: {mode:?}").into_boxed_str(),
            ));
        }
    }
    Ok(ImportStatus {
        success: VersionRange::from_vv(&doc.oplog_vv()),
        pending: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EncodedBlobMode {
    Snapshot,
    OutdatedSnapshot,
    ShallowSnapshot,
    OutdatedRle,
    Updates,
}

impl std::fmt::Display for EncodedBlobMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            EncodedBlobMode::OutdatedRle => "outdated-update",
            EncodedBlobMode::OutdatedSnapshot => "outdated-snapshot",
            EncodedBlobMode::Snapshot => "snapshot",
            EncodedBlobMode::ShallowSnapshot => "shallow-snapshot",
            EncodedBlobMode::Updates => "update",
        })
    }
}

impl EncodedBlobMode {
    pub fn is_snapshot(&self) -> bool {
        matches!(
            self,
            EncodedBlobMode::Snapshot
                | EncodedBlobMode::ShallowSnapshot
                | EncodedBlobMode::OutdatedSnapshot
        )
    }
}

#[derive(Debug, Clone)]
pub struct ImportBlobMetadata {
    /// The partial start version vector.
    ///
    /// Import blob includes all the ops from `partial_start_vv` to `partial_end_vv`.
    /// However, it does not constitute a complete version vector, as it only contains counters
    /// from peers included within the import blob.
    pub partial_start_vv: VersionVector,
    /// The partial end version vector.
    ///
    /// Import blob includes all the ops from `partial_start_vv` to `partial_end_vv`.
    /// However, it does not constitute a complete version vector, as it only contains counters
    /// from peers included within the import blob.
    pub partial_end_vv: VersionVector,
    pub start_timestamp: i64,
    pub start_frontiers: Frontiers,
    pub end_timestamp: i64,
    pub change_num: u32,
    pub mode: EncodedBlobMode,
}

fn decode_import_blob_meta_inner(
    blob: BlobBytes<'_>,
    check_checksum: bool,
) -> LoroResult<ImportBlobMetadata> {
    let (mode, body) = parse_header_and_body_blob(blob, check_checksum)?;
    dispatch_import_mode(
        mode,
        body,
        fast_snapshot::decode_snapshot_blob_meta_body,
        |body| fast_snapshot::decode_updates_blob_meta_body(body.as_slice()),
    )
}

impl LoroDoc {
    /// Decodes the metadata for an imported blob from the provided bytes.
    pub fn decode_import_blob_meta(
        blob: &[u8],
        check_checksum: bool,
    ) -> LoroResult<ImportBlobMetadata> {
        decode_import_blob_meta_inner(BlobBytes::Slice(blob), check_checksum)
    }

    /// Decodes the metadata for an imported blob from owned ref-counted bytes without extra copies.
    pub fn decode_import_blob_meta_bytes(
        blob: Bytes,
        check_checksum: bool,
    ) -> LoroResult<ImportBlobMetadata> {
        decode_import_blob_meta_inner(BlobBytes::Bytes(blob), check_checksum)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use loro_common::{loro_value, ContainerID, ContainerType, LoroValue, ID};

    #[test]
    fn fast_snapshot_envelope_has_exact_length_and_valid_checksum() {
        let doc = LoroDoc::new_auto_commit();
        doc.get_map("root").insert("key", "value").unwrap();
        let encoded = doc.export(ExportMode::Snapshot).unwrap();
        assert_eq!(&encoded[..4], &MAGIC_BYTES);
        assert_eq!(&encoded[20..22], &EncodeMode::FastSnapshot.to_bytes());
        let parsed = parse_header_and_body(&encoded, true).unwrap();
        assert_eq!(parsed.mode, EncodeMode::FastSnapshot);
        assert_eq!(encoded.len(), MIN_HEADER_SIZE + parsed.body.len());

        let mut corrupted = encoded;
        *corrupted.last_mut().unwrap() ^= 1;
        assert!(matches!(
            parse_header_and_body(&corrupted, true),
            Err(LoroError::DecodeChecksumMismatchError)
        ));
    }

    #[test]
    fn test_value_encode_size() {
        fn assert_size(value: LoroValue, max_size: usize) {
            let size = postcard::to_allocvec(&value).unwrap().len();
            assert!(
                size <= max_size,
                "value: {:?}, size: {}, max_size: {}",
                value,
                size,
                max_size
            );
        }

        assert_size(LoroValue::Null, 1);
        assert_size(LoroValue::I64(1), 2);
        assert_size(LoroValue::Double(1.), 9);
        assert_size(LoroValue::Bool(true), 2);
        assert_size(LoroValue::String("123".to_string().into()), 5);
        assert_size(LoroValue::Binary(vec![1, 2, 3].into()), 5);
        assert_size(
            loro_value!({
                "a": 1,
                "b": 2,
            }),
            10,
        );
        assert_size(loro_value!([1, 2, 3]), 8);
        assert_size(
            LoroValue::Container(ContainerID::new_normal(ID::new(1, 1), ContainerType::Map)),
            5,
        );
        assert_size(
            LoroValue::Container(ContainerID::new_root("a", ContainerType::Map)),
            5,
        );
    }
}
