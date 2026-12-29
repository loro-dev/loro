pub(crate) mod arena;
#[cfg(feature = "counter")]
pub(crate) mod counter_snapshot;
pub(crate) mod fast_snapshot;
pub(crate) mod json_schema;
mod outdated_encode_reordered;
mod shallow_snapshot;
pub(crate) use shallow_snapshot::with_temporary_checkout;
#[cfg(test)]
pub(crate) use shallow_snapshot::{
    export_multi_head_shallow_snapshot_for_test, export_multi_head_state_only_snapshot_for_test,
};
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
use loro_common::{ContainerType, IdSpan, InternalString, LoroEncodeError, LoroResult, ID};
use std::borrow::Cow;

/// Update columns have a full byte for the kind, but snapshot keys reserve
/// bit 7 for root IDs. Reject unrepresentable kinds before registering IDs.
/// Typed JSON can also supply Unknown(k) for an already known type code.
fn validate_container_type(kind: ContainerType) -> LoroResult<()> {
    if let ContainerType::Unknown(raw) = kind {
        if raw >= 128 || ContainerType::try_from_u8(raw)? != kind {
            return Err(LoroError::DecodeError(
                format!("Container type {kind} cannot be preserved in a snapshot").into(),
            ));
        }
    }
    Ok(())
}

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

pub(crate) const MAGIC_BYTES: [u8; 4] = *b"loro";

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
    pub mode: EncodeMode,
    pub body: &'a [u8],
}

impl<'a> ParsedHeaderAndBody<'a> {
    pub(crate) fn from_mode_and_body(mode: EncodeMode, body: &'a [u8]) -> Self {
        Self { mode, body }
    }
}

pub(crate) const XXH_SEED: u32 = u32::from_le_bytes(*b"LORO");
const FAST_CHECKSUM_RANGE: std::ops::Range<usize> = 16..20;
const CHECKSUM_BODY_OFFSET: usize = 20;

fn verify_fast_checksum(expected_checksum: &[u8; 16], actual: u32) -> LoroResult<()> {
    let expected = u32::from_le_bytes(expected_checksum[12..16].try_into().unwrap());
    if actual != expected {
        return Err(LoroError::DecodeChecksumMismatchError);
    }
    Ok(())
}

fn verify_checksum(mode: EncodeMode, checksum: &[u8; 16], checksum_body: &[u8]) -> LoroResult<()> {
    match mode {
        EncodeMode::OutdatedRle | EncodeMode::OutdatedSnapshot => {
            if md5::compute(checksum_body).0 != *checksum {
                return Err(LoroError::DecodeChecksumMismatchError);
            }
        }
        EncodeMode::FastSnapshot | EncodeMode::FastUpdates => {
            verify_fast_checksum(checksum, xxhash_rust::xxh32::xxh32(checksum_body, XXH_SEED))?;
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
        verify_checksum(mode, &checksum, &bytes[CHECKSUM_BODY_OFFSET..])?;
    }
    Ok((checksum, mode))
}

/// Validate a [`SnapshotSlice`]'s 22-byte Loro envelope, require
/// `EncodeMode::FastSnapshot`, verify its streaming XXH32 checksum, and return
/// the body slice.
pub(crate) fn parse_fast_snapshot_slice_body(
    bytes: &crate::kv_store::SnapshotSlice,
) -> LoroResult<crate::kv_store::SnapshotSlice> {
    let mut header_buf = [0u8; MIN_HEADER_SIZE];
    let header_len = bytes.len().min(MIN_HEADER_SIZE);
    bytes.read_exact(0, &mut header_buf[..header_len]);
    let (checksum, mode) = parse_header_parts(&header_buf[..header_len], false)?;
    if !matches!(mode, EncodeMode::FastSnapshot) {
        return Err(LoroError::DecodeError("Expected a fast snapshot".into()));
    }
    let actual = bytes.checksum_range(CHECKSUM_BODY_OFFSET..bytes.len(), XXH_SEED);
    verify_fast_checksum(&checksum, actual)?;
    Ok(bytes.slice(MIN_HEADER_SIZE..bytes.len()))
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
    let (_, mode) = parse_header_parts(bytes, check_checksum)?;
    Ok(ParsedHeaderAndBody {
        mode,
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

#[doc(hidden)]
#[derive(Debug)]
pub struct SnapshotParts {
    pub(crate) len: usize,
    sections: [Vec<crate::kv_store::SnapshotSlice>; 3],
}

impl SnapshotParts {
    pub fn encoded_len(&self) -> usize {
        self.len
    }

    /// Copy directly to a random-access destination. The checksum is filled
    /// last, so even a host-backed block crosses the WASM boundary only once
    /// in each direction. The document's locks have all been released.
    pub fn write_into(&self, mut put: impl FnMut(usize, &[u8])) {
        let mut header = init_encoded_buf(EncodeMode::FastSnapshot, MIN_HEADER_SIZE);
        let mut checksum = xxhash_rust::xxh32::Xxh32::new(XXH_SEED);
        checksum.update(&header[CHECKSUM_BODY_OFFSET..]);
        let mut offset = header.len();
        let mut scratch = Vec::new();
        let mut emit = |bytes: &[u8]| {
            if !bytes.is_empty() {
                checksum.update(bytes);
                put(offset, bytes);
                offset += bytes.len();
            }
        };
        for section in &self.sections {
            let length = section.iter().map(|p| p.len()).sum::<usize>();
            emit(&(length as u32).to_le_bytes());
            for part in section {
                part.visit_chunks(&mut scratch, &mut emit);
            }
        }
        debug_assert_eq!(offset, self.len);
        header[FAST_CHECKSUM_RANGE].copy_from_slice(&checksum.digest().to_le_bytes());
        put(0, &header)
    }

    pub fn concat(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.len];
        self.write_into(|offset, chunk| bytes[offset..offset + chunk.len()].copy_from_slice(chunk));
        bytes
    }
}

pub(crate) fn export_snapshot_parts(
    doc: &LoroDoc,
    shallow_since: Option<&Frontiers>,
) -> Result<SnapshotParts, LoroEncodeError> {
    let snapshot = if let Some(f) = shallow_since {
        // Use exactly the same reachability check and pruning as a normal
        // shallow export. Even with contiguous sections, building a second
        // copy of the whole envelope can exhaust the remaining WASM heap.
        shallow_snapshot_sections(doc, f)?.map(|bytes| vec![bytes.into()])
    } else {
        fast_snapshot::encode_segments(doc)?
    };
    let (body_len, sections) = snapshot.into_framed_sections()?;
    let len = MIN_HEADER_SIZE
        .checked_add(body_len)
        .ok_or_else(|| LoroEncodeError::internal("snapshot length overflow"))?;
    Ok(SnapshotParts { len, sections })
}

#[cfg(test)]
#[test]
fn segmented_export_matches_full_and_shallow_snapshot_envelopes() {
    use crate::cursor::PosType;
    let doc = LoroDoc::new_auto_commit();
    assert_eq!(
        doc.export_snapshot_parts(None).unwrap().concat(),
        doc.export(ExportMode::Snapshot).unwrap()
    );
    let t = doc.get_text("body");
    t.insert(0, &"hello 🦊".repeat(512), PosType::Unicode)
        .unwrap();
    let earlier = doc.oplog_frontiers();
    let first = doc.export_snapshot_parts(None).unwrap();
    assert_eq!(first.concat(), doc.export(ExportMode::Snapshot).unwrap());
    let peer = LoroDoc::new_auto_commit();
    peer.import(&first.concat()).unwrap();
    assert_eq!(peer.get_text("body").to_string(), t.to_string());
    t.mark(3, 6, "bold", true.into(), PosType::Unicode).unwrap();
    let latest = doc.oplog_frontiers();
    assert_eq!(
        doc.export_snapshot_parts(None).unwrap().concat(),
        doc.export(ExportMode::Snapshot).unwrap()
    );
    for root in [&earlier, &latest] {
        let parts = doc.export_snapshot_parts(Some(root)).unwrap();
        let expected = doc.export(ExportMode::shallow_snapshot(root)).unwrap();
        assert_eq!(parts.concat(), expected);
        let copy = LoroDoc::from_snapshot(&parts.concat()).unwrap();
        assert_eq!(copy.oplog_frontiers(), latest);
        assert_eq!(copy.get_text("body").to_string(), t.to_string());
    }
    let missing = Frontiers::from(loro_common::ID::new(9, 9999));
    assert!(doc.export_snapshot_parts(Some(&missing)).is_err());
    assert_eq!(doc.oplog_frontiers(), latest);
}

#[cfg(test)]
mod paged_snapshot_tests {
    use super::*;
    use crate::{cursor::PosType, SnapshotValue};
    use loro_common::{ContainerID, ContainerType, LoroValue};
    use std::sync::Arc;

    fn open(bytes: Vec<u8>) -> LoroResult<LoroDoc> {
        LoroDoc::from_snapshot_source(Arc::new(Bytes::from(bytes)))
    }

    #[derive(Debug)]
    struct CountedSource {
        bytes: Vec<u8>,
        calls: std::sync::atomic::AtomicUsize,
        total: std::sync::atomic::AtomicUsize,
    }

    impl crate::kv_store::SnapshotSource for CountedSource {
        fn byte_len(&self) -> usize {
            self.bytes.len()
        }

        fn read_exact(&self, offset: usize, out: &mut [u8]) {
            use std::sync::atomic::Ordering::Relaxed;
            self.calls.fetch_add(1, Relaxed);
            self.total.fetch_add(out.len(), Relaxed);
            out.copy_from_slice(&self.bytes[offset..offset + out.len()]);
        }
    }

    fn check_paged_open(peers: u64, photo: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let doc = LoroDoc::new_auto_commit();
        if photo {
            let mut x = 47u32;
            let noise = (0..3 * 1024 * 1024)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect::<Vec<_>>();
            doc.set_peer_id(1).unwrap();
            doc.get_map("album")
                .insert("photo", LoroValue::Binary(noise.into()))
                .unwrap();
            doc.commit_then_renew();
        }
        let caption = doc.get_text("caption");
        for peer in 2..peers + 2 {
            doc.set_peer_id(peer).unwrap();
            caption.insert_unicode(0, "hi").unwrap();
            doc.commit_then_renew();
        }
        let source = Arc::new(CountedSource {
            bytes: doc.export(ExportMode::Snapshot).unwrap(),
            calls: Default::default(),
            total: Default::default(),
        });
        let copy = LoroDoc::from_snapshot_source(source.clone()).unwrap();
        let calls = source.calls.load(Relaxed);
        let total = source.total.load(Relaxed);
        let size = source.bytes.len();
        // Allow the envelope and table checksum passes, metadata, and cold block
        // lookups. Re-reading the first block per peer exceeds both budgets.
        assert!(calls < 256, "{calls} reads");
        assert!(total < 5 * size, "{total} bytes read for {size} bytes");
        assert_eq!(copy.oplog_vv(), doc.oplog_vv());
        assert_eq!(copy.get_state_deep_value(), doc.get_state_deep_value());
    }

    #[test]
    fn paged_open_many_sequential_peers() {
        check_paged_open(1000, false);
    }

    #[test]
    fn paged_open_does_not_reread_large_first_block_for_each_peer() {
        check_paged_open(50, true);
    }

    #[test]
    fn paged_read_is_pinned_and_sequential_exports_are_independent() {
        let base = LoroDoc::new_auto_commit();
        let mut x = 47u32;
        let noise = (0..384 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect::<Vec<u8>>();
        base.get_map("bin")
            .insert("key", LoroValue::Binary(noise.into()))
            .unwrap();
        base.get_text("body")
            .insert(0, "before", PosType::Unicode)
            .unwrap();
        let doc = open(base.export(ExportMode::Snapshot).unwrap()).unwrap();
        let old = doc.state_frontiers();
        let reader = doc
            .app_state()
            .lock()
            .snapshot_reader(crate::SnapshotRead::Cached)
            .unwrap()
            .unwrap();
        let text = doc.get_text("body");
        text.insert(6, "!", PosType::Unicode).unwrap();
        let first = doc.export_snapshot_parts(None).unwrap();
        text.insert(7, "new", PosType::Unicode).unwrap();
        let second = doc.export_snapshot_parts(None).unwrap();
        reader
            .with_value(
                &ContainerID::new_root("body", ContainerType::Text),
                |value| {
                    assert!(matches!(value, SnapshotValue::Text("before")));
                },
            )
            .unwrap();
        assert_eq!(
            LoroDoc::from_snapshot(&first.concat())
                .unwrap()
                .get_text("body")
                .to_string(),
            "before!"
        );
        let latest = LoroDoc::from_snapshot(&second.concat()).unwrap();
        assert_eq!(latest.get_state_deep_value(), doc.get_state_deep_value());
        assert_eq!(latest.oplog_frontiers(), doc.oplog_frontiers());
        let before = doc.oplog().lock().change_store().estimated_memory_bytes().1;
        assert_eq!(doc.len_changes(), latest.len_changes());
        assert_eq!(
            doc.oplog().lock().change_store().estimated_memory_bytes().1,
            before
        );
        doc.checkout(&old).unwrap();
        let detached = doc.export_snapshot_parts(None).unwrap();
        assert!(doc.is_detached());
        assert_eq!(text.to_string(), "before");
        assert_eq!(
            open(detached.concat())
                .unwrap()
                .get_text("body")
                .to_string(),
            "before!new"
        );
        doc.checkout_to_latest();
        assert_eq!(text.to_string(), "before!new");
    }

    #[test]
    fn paged_snapshots_check_outer_lengths_mode_and_embedded_checksums() {
        let doc = LoroDoc::new_auto_commit();
        doc.get_text("t")
            .insert(0, "old", PosType::Unicode)
            .unwrap();
        let good = doc.export(ExportMode::Snapshot).unwrap();
        for n in [
            0,
            3,
            21,
            MIN_HEADER_SIZE,
            MIN_HEADER_SIZE + 3,
            MIN_HEADER_SIZE + 11,
        ] {
            assert!(open(good[..n].to_vec()).is_err());
        }
        let mut extra = good.clone();
        extra.push(0);
        finish_encoded_checksum(&mut extra);
        assert!(open(extra).is_err());
        let mut bad = good.clone();
        bad[MIN_HEADER_SIZE..MIN_HEADER_SIZE + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        finish_encoded_checksum(&mut bad);
        assert!(open(bad).is_err());
        let mut changed = good.clone();
        changed[MIN_HEADER_SIZE + 4 + 5] ^= 0x80;
        assert!(open(changed.clone()).is_err());
        finish_encoded_checksum(&mut changed);
        assert!(open(changed).is_err());
        assert!(open(doc.export(ExportMode::all_updates()).unwrap()).is_err());
        let shallow = doc
            .export(ExportMode::shallow_snapshot_owned(doc.state_frontiers()))
            .unwrap();
        let peer = open(shallow).unwrap();
        assert_eq!(peer.get_text("t").to_string(), "old");
        assert_eq!(
            LoroDoc::from_snapshot(&peer.export_snapshot_parts(None).unwrap().concat())
                .unwrap()
                .get_text("t")
                .to_string(),
            "old"
        );
    }
}

pub(crate) fn export_fast_snapshot(doc: &LoroDoc) -> Result<Vec<u8>, LoroEncodeError> {
    let snapshot = fast_snapshot::encode_snapshot_inner(doc)?;
    encode_snapshot_envelope(&snapshot)
}

pub(crate) fn export_snapshot_at_inner(
    doc: &LoroDoc,
    frontiers: &Frontiers,
) -> Result<fast_snapshot::Snapshot, LoroEncodeError> {
    let frontiers = resolve_target_version(doc, frontiers)?;
    shallow_snapshot::encode_snapshot_at_inner(doc, &frontiers)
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
    let prefix_len = uleb128_len(block.len() as u64);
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
pub(crate) fn uleb128_len(v: u64) -> usize {
    if v == 0 {
        1
    } else {
        (u64::BITS - v.leading_zeros()).div_ceil(7) as usize
    }
}

/// Write a one-op block straight into its envelope. The variable-size data
/// gives a lower bound on the prefix width, so even a large paste normally
/// needs no shift. Only blocks near a ULEB128 boundary need more room.
pub(crate) fn encode_single_update_block(
    payload_len: usize,
    write_block: impl FnOnce(&mut Vec<u8>),
) -> Vec<u8> {
    let mut out = init_encoded_buf(EncodeMode::FastUpdates, 128 + payload_len);
    let reserved = uleb128_len(payload_len as u64);
    let start = MIN_HEADER_SIZE + reserved;
    out.resize(start, 0);
    write_block(&mut out);
    let len = out.len() - start;
    let needed = uleb128_len(len as u64);
    match needed.cmp(&reserved) {
        std::cmp::Ordering::Greater => {
            let extra = needed - reserved;
            let end = out.len();
            out.resize(end + extra, 0);
            out.copy_within(start..end, start + extra);
        }
        std::cmp::Ordering::Less => {
            let shrink = reserved - needed;
            let end = out.len();
            out.copy_within(start..end, start - shrink);
            out.truncate(end - shrink);
        }
        std::cmp::Ordering::Equal => {}
    }
    loro_common::write_uleb128_io(&mut &mut out[MIN_HEADER_SIZE..], len as u64);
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
    encode_snapshot_envelope(&shallow_snapshot_sections(doc, f)?)
}

fn shallow_snapshot_sections(
    doc: &LoroDoc,
    f: &Frontiers,
) -> Result<fast_snapshot::Snapshot, LoroEncodeError> {
    let f = resolve_target_version(doc, f)?;
    let (snapshot, _) = shallow_snapshot::export_shallow_snapshot_inner(
        doc,
        &f,
        shallow_snapshot::CachedShallowRoot::Prune,
    )?;
    Ok(snapshot)
}

/// Checks that the version to export is reachable and returns its minimal frontiers.
///
/// Callers may pass ids that are ancestors of other ids. They must not reach the
/// snapshot: import rejects a head that is not the last op of its peer.
fn resolve_target_version(doc: &LoroDoc, f: &Frontiers) -> Result<Frontiers, LoroEncodeError> {
    let oplog = doc.oplog.lock();
    // Validate every supplied id before dropping ancestors. A retained root
    // head may be redundant beside a later op, but a trimmed id is unavailable.
    if f.iter()
        .any(|id| !oplog.vv().includes_id(id) || oplog.shallow_since_vv().includes_id(id))
    {
        return Err(LoroEncodeError::FrontiersNotFound(format!("{f:?}")));
    }

    let target = crate::version::try_shrink_frontiers(f, &oplog.dag)?;
    // Only the minimal version determines whether the entire shallow root
    // is covered. In particular, a proper subset of a multi-head root fails.
    if oplog.dag.is_before_shallow_root(&target) {
        return Err(LoroEncodeError::FrontiersNotFound(format!("{f:?}")));
    }
    Ok(target)
}

pub(crate) fn export_state_only_snapshot_at_shallow_root_for_check(
    doc: &LoroDoc,
    shallow_root: &Frontiers,
) -> Result<fast_snapshot::Snapshot, LoroEncodeError> {
    let shallow_root = resolve_target_version(doc, shallow_root)?;
    shallow_snapshot::export_state_only_snapshot_at_shallow_root_for_check(doc, &shallow_root)
}

pub(crate) fn export_state_only_snapshot(
    doc: &LoroDoc,
    f: &Frontiers,
) -> Result<Vec<u8>, LoroEncodeError> {
    let f = resolve_target_version(doc, f)?;
    let (snapshot, _) = shallow_snapshot::export_state_only_snapshot_inner(doc, &f)?;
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
    let checksum_body = &ans[CHECKSUM_BODY_OFFSET..];
    let checksum = xxhash_rust::xxh32::xxh32(checksum_body, XXH_SEED);
    ans[FAST_CHECKSUM_RANGE].copy_from_slice(&checksum.to_le_bytes());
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
