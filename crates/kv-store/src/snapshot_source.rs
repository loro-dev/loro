//! Immutable storage for a snapshot kept outside the process's linear heap.
use bytes::Bytes;
use std::{ops::Range, sync::Arc};

/// Make an immutable copy outside linear memory. A writer runs under the
/// same locks as a read, so the same no-reentrancy rules apply.
pub type SnapshotWriter = fn(&[u8]) -> Arc<dyn SnapshotSource>;

/// An infallible read of privately owned, immutable bytes. Reads can run
/// under a store lock. They must never call user code, block on the owner
/// of that lock, or expose the bytes to mutation or detachment.
pub trait SnapshotSource: std::fmt::Debug + Send + Sync {
    /// Constant for the lifetime of the source.
    fn byte_len(&self) -> usize;
    /// If present, the same bytes as those returned by `read_exact`.
    fn contiguous(&self) -> Option<&[u8]> {
        None
    }
    /// Optional storage for newly encoded blocks. The result must use the
    /// same storage and support a writer for subsequent flushes.
    fn writer(&self) -> Option<SnapshotWriter> {
        None
    }
    /// Fill `out` with the bytes starting at `offset`.
    fn read_exact(&self, offset: usize, out: &mut [u8]);
}

impl SnapshotSource for Bytes {
    fn byte_len(&self) -> usize {
        self.len()
    }
    fn contiguous(&self) -> Option<&[u8]> {
        Some(self)
    }
    fn read_exact(&self, offset: usize, out: &mut [u8]) {
        out.copy_from_slice(&self[offset..offset + out.len()]);
    }
}

impl From<Bytes> for SnapshotSlice {
    fn from(data: Bytes) -> Self {
        Self::new(Arc::new(data))
    }
}

/// Typed segment emitted by a segmented SSTable build: either a byte range
/// reused verbatim from the base `SnapshotSlice`, or freshly encoded bytes.
#[derive(Debug)]
pub(crate) enum Segment {
    Reused(Range<usize>),
    Owned(Bytes),
}

// Replacing a paged table must not produce a chain of references to
// previous tables. Retain only a flat index of the source ranges in use.
#[derive(Clone, Debug)]
enum Backing {
    Single(Arc<dyn SnapshotSource>),
    Segments {
        pieces: Arc<[Piece]>,
        writer: SnapshotWriter,
    },
}

#[derive(Debug)]
struct Piece {
    offset: usize,
    source: Arc<dyn SnapshotSource>,
    start: usize,
    len: usize,
}

impl Backing {
    fn contiguous(&self) -> Option<&[u8]> {
        match self {
            Self::Single(source) => source.contiguous(),
            Self::Segments { .. } => None,
        }
    }

    fn visit(
        &self,
        mut offset: usize,
        mut len: usize,
        mut f: impl FnMut(&Arc<dyn SnapshotSource>, usize, usize),
    ) {
        if len == 0 {
            return;
        }
        match self {
            Self::Single(source) => f(source, offset, len),
            Self::Segments { pieces, .. } => {
                let i = pieces.partition_point(|p| p.offset + p.len <= offset);
                for piece in &pieces[i..] {
                    let skip = offset - piece.offset;
                    let n = (piece.len - skip).min(len);
                    f(&piece.source, piece.start + skip, n);
                    len -= n;
                    if len == 0 {
                        return;
                    }
                    offset += n;
                }
                unreachable!("segmented read beyond table")
            }
        }
    }

    fn read_exact(&self, offset: usize, out: &mut [u8]) {
        let mut at = 0;
        self.visit(offset, out.len(), |source, start, len| {
            source.read_exact(start, &mut out[at..at + len]);
            at += len;
        });
    }

    #[cfg(test)]
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Single(a), Self::Single(b)) => Arc::ptr_eq(a, b),
            (Self::Segments { pieces: a, .. }, Self::Segments { pieces: b, .. }) => {
                Arc::ptr_eq(a, b)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SnapshotSlice {
    source: Backing,
    start: usize,
    len: usize,
}

impl SnapshotSlice {
    pub fn new(source: Arc<dyn SnapshotSource>) -> Self {
        Self {
            start: 0,
            len: source.byte_len(),
            source: Backing::Single(source),
        }
    }

    pub(crate) fn writer(&self) -> Option<SnapshotWriter> {
        match &self.source {
            Backing::Single(s) => s.writer(),
            Backing::Segments { writer, .. } => Some(*writer),
        }
    }

    pub(crate) fn contiguous(&self) -> Option<&[u8]> {
        self.source
            .contiguous()
            .map(|data| &data[self.start..self.start + self.len])
    }

    /// Persist a segmented builder's output. Reused ranges are flattened onto
    /// their underlying `SnapshotSource`s so table replacements never retain a
    /// chain of old indexes; only freshly encoded `Owned` chunks cross into the
    /// host via `write`.
    pub(crate) fn persist(
        base: Option<&Self>,
        segments: Vec<Segment>,
        write: SnapshotWriter,
    ) -> Self {
        let mut pieces: Vec<Piece> = Vec::with_capacity(segments.len());
        let mut offset = 0usize;
        let mut push = |source: &Arc<dyn SnapshotSource>, start: usize, len: usize| {
            if let Some(last) = pieces
                .last_mut()
                .filter(|p| Arc::ptr_eq(&p.source, source) && p.start + p.len == start)
            {
                last.len += len;
            } else {
                pieces.push(Piece {
                    offset,
                    source: source.clone(),
                    start,
                    len,
                });
            }
            offset = offset.checked_add(len).expect("table length overflow");
        };
        for seg in segments {
            match seg {
                Segment::Reused(range) => {
                    let base = base.expect("reused segment requires a base SnapshotSlice");
                    assert!(range.start <= range.end && range.end <= base.len);
                    base.source
                        .visit(base.start + range.start, range.len(), &mut push);
                }
                Segment::Owned(data) => {
                    let chunk = write(&data);
                    assert_eq!(chunk.byte_len(), data.len());
                    push(&chunk, 0, data.len());
                }
            }
        }
        Self {
            source: Backing::Segments {
                pieces: pieces.into(),
                writer: write,
            },
            start: 0,
            len: offset,
        }
    }

    /// Materialize a segmented builder's output as `SnapshotSlice` parts without
    /// writing to a host writer (for read-only segmented exports).
    pub(crate) fn into_parts(base: Option<&Self>, segments: Vec<Segment>) -> Vec<Self> {
        segments
            .into_iter()
            .map(|seg| match seg {
                Segment::Reused(range) => base
                    .expect("reused segment requires a base SnapshotSlice")
                    .slice(range),
                Segment::Owned(data) => data.into(),
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn slice(&self, range: Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= self.len);
        Self {
            start: self.start + range.start,
            len: range.len(),
            source: self.source.clone(),
        }
    }

    pub fn read_exact(&self, offset: usize, out: &mut [u8]) {
        assert!(offset <= self.len && out.len() <= self.len - offset);
        self.source.read_exact(self.start + offset, out);
    }

    pub(crate) const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;

    pub fn load(&self, range: Range<usize>) -> Bytes {
        assert!(range.start <= range.end && range.end <= self.len);
        let mut out = vec![0; range.len()];
        self.read_exact(range.start, &mut out);
        Bytes::from(out)
    }

    pub fn load_all(&self) -> Bytes {
        self.load(0..self.len)
    }

    /// Visit borrowed native bytes directly or read bounded chunks from the host.
    pub fn visit_chunks(&self, scratch: &mut Vec<u8>, mut visit: impl FnMut(&[u8])) {
        if let Some(data) = self.contiguous() {
            visit(data);
            return;
        }
        let size = self.len.min(Self::DEFAULT_CHUNK_SIZE);
        if scratch.len() < size {
            scratch.resize(size, 0);
        }
        self.read_chunks(0..self.len, &mut scratch[..size], visit);
    }

    fn read_chunks(&self, range: Range<usize>, scratch: &mut [u8], mut visit: impl FnMut(&[u8])) {
        assert!(range.is_empty() || !scratch.is_empty());
        let mut start = range.start;
        while start < range.end {
            let n = (range.end - start).min(scratch.len());
            self.source
                .read_exact(self.start + start, &mut scratch[..n]);
            visit(&scratch[..n]);
            start += n;
        }
    }

    pub fn read_u32_le(&self, offset: usize) -> u32 {
        let mut n = [0; 4];
        self.read_exact(offset, &mut n);
        u32::from_le_bytes(n)
    }

    /// Compute XXH32 over `range`, hashing contiguous sources directly and
    /// streaming non-contiguous sources through a bounded scratch buffer.
    pub fn checksum_range(&self, range: Range<usize>, seed: u32) -> u32 {
        assert!(range.start <= range.end && range.end <= self.len);
        if let Some(data) = self.contiguous() {
            return xxhash_rust::xxh32::xxh32(&data[range], seed);
        }
        if range.is_empty() {
            return xxhash_rust::xxh32::xxh32(&[], seed);
        }
        let mut scratch = vec![0; range.len().min(Self::DEFAULT_CHUNK_SIZE)];
        self.checksum(range, seed, &mut scratch)
    }

    /// Streaming XXH32 reusing a caller-owned scratch buffer.
    pub fn checksum(&self, range: Range<usize>, seed: u32, scratch: &mut [u8]) -> u32 {
        assert!(!scratch.is_empty() && range.start <= range.end && range.end <= self.len);
        if let Some(data) = self.contiguous() {
            return xxhash_rust::xxh32::xxh32(&data[range], seed);
        }
        let mut hasher = xxhash_rust::xxh32::Xxh32::new(seed);
        self.read_chunks(range, scratch, |bytes| hasher.update(bytes));
        hasher.digest()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compress::CompressionType, MemKvConfig, MemKvStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Counted {
        data: Bytes,
        max_read: AtomicUsize,
        reads: AtomicUsize,
    }

    impl SnapshotSource for Counted {
        fn byte_len(&self) -> usize {
            self.data.len()
        }
        fn read_exact(&self, offset: usize, out: &mut [u8]) {
            self.max_read.fetch_max(out.len(), Ordering::Relaxed);
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.data.read_exact(offset, out)
        }
    }

    fn store() -> MemKvStore {
        MemKvStore::new(MemKvConfig::default().compression_type(CompressionType::None))
    }

    fn collect(parts: &[SnapshotSlice]) -> Bytes {
        let mut output = vec![];
        let mut scratch = vec![];
        for part in parts {
            part.visit_chunks(&mut scratch, |p| output.extend_from_slice(p));
        }
        output.into()
    }

    #[test]
    fn paged_export_reuses_unmodified_blocks_and_preserves_edit_order() {
        let mut base = store();
        let large = Bytes::from(vec![42; 2 * 1024 * 1024]);
        base.set(b"a", large.clone());
        base.set(b"b", Bytes::from_static(b"old"));
        base.set(b"c", Bytes::from_static(b"will delete"));
        base.set(b"d", large.clone());
        let data = base.export_all();
        let source = Arc::new(Counted {
            data: data.clone(),
            max_read: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        let mut loaded = store();
        loaded
            .import_snapshot_slice(SnapshotSlice::new(source.clone()))
            .unwrap();
        assert_eq!(collect(&loaded.export_segments()), data);
        loaded.set(b"b", Bytes::from_static(b"new"));
        loaded.remove(b"c");
        loaded.seal_buffer();
        let snapshot = loaded.export_segments();
        loaded.remove(b"a");
        loaded.seal_buffer();
        loaded.set(b"b", Bytes::from_static(b"later"));
        let mut before = store();
        before.import_all(collect(&snapshot)).unwrap();
        let mut after = store();
        after
            .import_all(collect(&loaded.export_segments()))
            .unwrap();
        assert!(source.max_read.load(Ordering::Relaxed) <= 256 * 1024);
        assert_eq!(before.get(b"a"), Some(large.clone()));
        assert_eq!(before.get(b"b").unwrap().as_ref(), b"new");
        assert_eq!(after.get(b"b").unwrap().as_ref(), b"later");
        assert!(before.get(b"c").is_none());
        assert!(after.get(b"a").is_none());
        assert!(after.get(b"c").is_none());
        assert_eq!(after.get(b"d"), Some(large));
    }

    #[derive(Debug)]
    struct Writable(Bytes);

    impl SnapshotSource for Writable {
        fn byte_len(&self) -> usize {
            self.0.len()
        }
        fn read_exact(&self, offset: usize, out: &mut [u8]) {
            self.0.read_exact(offset, out)
        }
        fn writer(&self) -> Option<SnapshotWriter> {
            Some(|bytes| Arc::new(Self(Bytes::copy_from_slice(bytes))))
        }
    }

    #[test]
    fn seal_to_writer_keeps_the_latest_value_across_tables_and_removals() {
        let mut live = store();
        live.set(b"a", Bytes::from_static(b"old"));
        live.set(b"b", Bytes::from_static(b"deleted"));
        live.set(b"c", Bytes::from_static(b"kept"));
        live.flush();
        live.remove(b"b");
        live.set(b"a", Bytes::from_static(b"new"));
        live.seal_buffer();
        live.set(b"d", Bytes::from(vec![7; 512 * 1024]));
        live.seal_to_writer(|s| Arc::new(Writable(Bytes::copy_from_slice(s))));
        assert_eq!(live.ss_table_count(), 1);
        let prior = live.export_segments();
        assert_eq!(prior.len(), 1);
        assert!(prior[0].writer().is_some());
        live.remove(b"d");
        live.set(b"a", Bytes::from_static(b"last"));
        live.seal_buffer();
        assert_eq!(live.get(b"a").as_deref(), Some(&b"last"[..]));
        assert_eq!(live.get(b"d"), None);
        let mut old = store();
        old.import_all(collect(&prior)).unwrap();
        assert_eq!(old.get(b"a").as_deref(), Some(&b"new"[..]));
        assert_eq!(old.get(b"b"), None);
        assert_eq!(old.get(b"c").as_deref(), Some(&b"kept"[..]));
        assert_eq!(old.get(b"d"), Some(Bytes::from(vec![7; 512 * 1024])));
    }

    #[test]
    fn paged_export_checkpoints_a_small_edit_once() {
        let mut base = store();
        base.set(b"key", Bytes::from_static(b"original"));
        let mut doc = store();
        doc.import_snapshot_slice(SnapshotSlice::new(Arc::new(Writable(base.export_all()))))
            .unwrap();
        doc.set(b"key", Bytes::from_static(b"first"));
        let first = doc.export_segments();
        let again = doc.export_segments();
        assert_eq!(first.len(), 1);
        assert_eq!(again.len(), 1);
        assert!(first[0].source.same(&again[0].source));
        doc.set(b"key", Bytes::from_static(b"second"));
        let second = doc.export_segments();
        for (sections, expected) in [(first, "first"), (second, "second")] {
            let mut reopened = store();
            reopened.import_all(collect(&sections)).unwrap();
            assert_eq!(reopened.get(b"key").as_deref(), Some(expected.as_bytes()));
        }
    }

    #[test]
    fn paged_flush_reuses_only_verified_small_blocks() {
        use crate::sstable::{reset_test_block_reads, test_block_decodes};

        for compression in [CompressionType::None, CompressionType::LZ4] {
            let config = || MemKvConfig::default().compression_type(compression);
            let mut source = MemKvStore::new(config().should_encode_none(true));
            source.set(b"a", Bytes::from_static(b"keep"));
            source.set(b"b", Bytes::new());
            source.set(b"c", Bytes::from_static(b"remove"));
            let mut doc = MemKvStore::new(config());
            doc.import_snapshot_slice(SnapshotSlice::new(Arc::new(Writable(source.export_all()))))
                .unwrap();

            // The external table can contain tombstones. Verify the block the
            // first time even though the new key does not intersect it.
            doc.set(b"x", Bytes::from_static(b"one"));
            reset_test_block_reads();
            doc.flush();
            assert!(test_block_decodes() > 0);

            // A fresh output cannot contain tombstones. An unrelated edit
            // can keep this range without fetching its compressed bytes again.
            let mut other = doc.clone();
            for edited in [&mut doc, &mut other] {
                edited.set(b"z", Bytes::from_static(b"two"));
                reset_test_block_reads();
                edited.flush();
                assert_eq!(test_block_decodes(), 0);

                // A deletion inside a reused range must still take effect.
                edited.remove(b"c");
                edited.flush();
                let mut reopened = store();
                reopened
                    .import_all(collect(&edited.export_segments()))
                    .unwrap();
                assert_eq!(reopened.get(b"a"), Some(Bytes::from_static(b"keep")));
                assert!(reopened.get(b"b").is_none());
                assert!(reopened.get(b"c").is_none());
                assert_eq!(reopened.get(b"x"), Some(Bytes::from_static(b"one")));
                assert_eq!(reopened.get(b"z"), Some(Bytes::from_static(b"two")));
            }
        }
    }

    #[test]
    fn paged_seals_keep_a_flat_immutable_table_and_drop_replaced_ranges() {
        let mut initial = store();
        for key in [b"a", b"b", b"c"] {
            initial.set(key, Bytes::from(vec![key[0]; 32 * 1024]));
        }
        let source = SnapshotSlice::new(Arc::new(Writable(initial.export_all())));
        let mut loaded = store();
        loaded.import_snapshot_slice(source).unwrap();
        loaded.remove(b"c");
        let mut held = None;
        for x in 0..48u8 {
            let data = Bytes::from(vec![x; 64 * 1024]);
            loaded.set(b"b", data.clone());
            loaded.set(b"d", Bytes::from(vec![x]));
            if x % 2 == 0 {
                loaded.seal_buffer();
            } else {
                loaded.flush();
            }
            assert_eq!(loaded.ss_table_count(), 1);
            assert_eq!(loaded.get(b"b"), Some(data));
            let snapshot = loaded.export_segments();
            assert_eq!(snapshot.len(), 1);
            let Backing::Segments { pieces, .. } = &snapshot[0].source else {
                panic!("expected paged bytes")
            };
            assert!(
                pieces.len() <= 5,
                "replaced block ranges must not accumulate"
            );
            assert!(snapshot[0].writer().is_some());
            assert!(pieces.iter().all(|p| p.source.writer().is_some()));
            if x == 3 {
                held = Some(snapshot);
            }
        }
        // Repeated exports without edits reuse the exact checkpointed backing.
        let again = loaded.export_segments();
        assert_eq!(again.len(), 1);
        let mut old = store();
        old.import_all(collect(&held.unwrap())).unwrap();
        assert_eq!(old.get(b"b").unwrap(), Bytes::from(vec![3; 64 * 1024]));
        assert_eq!(old.get(b"d").unwrap(), Bytes::from(vec![3]));
        assert_eq!(old.get(b"a"), loaded.get(b"a"));
        assert!(old.get(b"c").is_none());
        assert!(loaded.get(b"c").is_none());
        let snapshot = again.into_iter().next().unwrap();
        // Read and hash across the header, a reused range, data and a new index.
        let whole = snapshot.load_all();
        let tail = snapshot.slice(3..snapshot.len() - 2);
        assert_eq!(tail.load_all(), whole.slice(3..whole.len() - 2));
        assert_eq!(
            tail.checksum(0..tail.len(), 17, &mut [0u8; 97]),
            xxhash_rust::xxh32::xxh32(&whole[3..whole.len() - 2], 17)
        );
        assert_eq!(
            tail.checksum_range(0..tail.len(), 17),
            xxhash_rust::xxh32::xxh32(&whole[3..whole.len() - 2], 17)
        );
        let mut reopened = store();
        reopened.import_all(whole).unwrap();
        assert_eq!(reopened.get(b"b"), loaded.get(b"b"));
        loaded.set(b"c", Bytes::from(vec![7; 2 * 1024 * 1024]));
        let saved = loaded.export_segments();
        assert_eq!(saved.len(), 1);
        assert!(saved[0].writer().is_some());
        for k in [b"a", b"b", b"c", b"d"] {
            loaded.remove(k);
        }
        loaded.flush();
        assert!(loaded.is_empty());
        let mut held = store();
        held.import_all(collect(&saved)).unwrap();
        assert_eq!(
            held.get(b"c").unwrap(),
            Bytes::from(vec![7; 2 * 1024 * 1024])
        );
    }

    #[test]
    fn importing_paged_slice_over_unflushed_writes_stays_paged_and_avoids_materializing() {
        use crate::sstable::{reset_test_block_reads, test_block_decodes};

        let mut base = store();
        base.set(b"large_untouched", Bytes::from(vec![0x5a; 256 * 1024]));
        base.set(b"shared", Bytes::from_static(b"from_snapshot"));
        base.set(b"z_base", Bytes::from_static(b"base_tail"));
        let base_bytes = base.export_all();

        // 1) Writable paged snapshot imported over unflushed local writes:
        // later import shadows earlier local writes, and repeated set/seal/export
        // stays on the paged path without decoding untouched large blocks.
        let mut writable_doc = store();
        writable_doc.set(b"a_local_only", Bytes::from_static(b"local_v0"));
        writable_doc.set(b"shared", Bytes::from_static(b"stale_local"));
        writable_doc.set(b"large_untouched", Bytes::from_static(b"stale_large"));
        writable_doc
            .import_snapshot_slice(SnapshotSlice::new(Arc::new(Writable(base_bytes.clone()))))
            .unwrap();
        assert_eq!(
            writable_doc.get(b"shared").as_deref(),
            Some(b"from_snapshot".as_slice())
        );

        for i in 0..6u8 {
            writable_doc.set(format!("zz_edit_{i}").as_bytes(), Bytes::from(vec![i; 64]));
            reset_test_block_reads();
            if i % 2 == 0 {
                writable_doc.seal_buffer();
            } else {
                writable_doc.flush();
            }
            assert_eq!(writable_doc.ss_table_count(), 1);
            // After the first checkpoint, untouched blocks (including the large
            // value) are reused directly without decoding.
            if i > 0 {
                assert_eq!(test_block_decodes(), 0);
            }
            let segs = writable_doc.export_segments();
            assert_eq!(segs.len(), 1);
            assert!(segs[0].writer().is_some());
        }

        let exported = collect(&writable_doc.export_segments());
        let mut reopened = store();
        reopened.import_all(exported).unwrap();
        assert_eq!(
            reopened.get(b"a_local_only").as_deref(),
            Some(b"local_v0".as_slice())
        );
        assert_eq!(
            reopened.get(b"shared").as_deref(),
            Some(b"from_snapshot".as_slice())
        );
        assert_eq!(
            reopened.get(b"large_untouched").unwrap(),
            Bytes::from(vec![0x5a; 256 * 1024])
        );
        assert_eq!(
            reopened.get(b"z_base").as_deref(),
            Some(b"base_tail".as_slice())
        );
        for i in 0..6u8 {
            assert_eq!(
                reopened.get(format!("zz_edit_{i}").as_bytes()).unwrap(),
                Bytes::from(vec![i; 64])
            );
        }

        // 2) Read-only paged snapshot imported over unflushed local writes:
        // exceeding MAX_SS_TABLES compacts only in-memory delta tables above
        // the external table (never materializing it), and export_segments()
        // still reuses its untouched large range.
        let mut ro_doc = store();
        ro_doc.set(b"a_local_only", Bytes::from_static(b"local_v0"));
        ro_doc.set(b"shared", Bytes::from_static(b"stale_local"));
        let counted = Arc::new(Counted {
            data: base_bytes,
            max_read: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        let ro_source = SnapshotSlice::new(counted.clone());
        ro_doc.import_snapshot_slice(ro_source.clone()).unwrap();
        let reads_after_import = counted.reads.load(Ordering::Relaxed);
        reset_test_block_reads();
        for i in 0..10u8 {
            ro_doc.set(format!("zz_ro_{i}").as_bytes(), Bytes::from(vec![i; 64]));
            ro_doc.flush();
        }
        // Compaction only touches in-memory delta tables above the external base
        // and never reads or materializes the external table from its host source.
        assert_eq!(counted.reads.load(Ordering::Relaxed), reads_after_import);
        let segs = ro_doc.export_segments();
        assert!(
            segs.iter().any(|s| s.source.same(&ro_source.source)),
            "expected export_segments to reuse untouched ranges from read-only external base"
        );
        let mut reopened_ro = store();
        reopened_ro.import_all(collect(&segs)).unwrap();
        assert_eq!(
            reopened_ro.get(b"a_local_only").as_deref(),
            Some(b"local_v0".as_slice())
        );
        assert_eq!(
            reopened_ro.get(b"shared").as_deref(),
            Some(b"from_snapshot".as_slice())
        );
        assert_eq!(
            reopened_ro.get(b"large_untouched").unwrap(),
            Bytes::from(vec![0x5a; 256 * 1024])
        );
        for i in 0..10u8 {
            assert_eq!(
                reopened_ro.get(format!("zz_ro_{i}").as_bytes()).unwrap(),
                Bytes::from(vec![i; 64])
            );
        }
    }

    #[test]
    fn paged_import_batches_reads_but_checks_every_block() {
        let mut base = store();
        for i in 0..1024u32 {
            let n = if i == 512 { 300 * 1024 } else { 1024 };
            base.set(&i.to_be_bytes(), Bytes::from(vec![42; n]));
        }
        let data = base.export_all();
        let source = Arc::new(Counted {
            data: data.clone(),
            max_read: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        let mut loaded = store();
        loaded
            .import_snapshot_slice(SnapshotSlice::new(source.clone()))
            .unwrap();
        assert!(source.reads.load(Ordering::Relaxed) < 32);
        assert!(source.max_read.load(Ordering::Relaxed) <= 256 * 1024);
        for at in [100, 256 * 1024, 640 * 1024, 1024 * 1024] {
            let mut corrupt = data.to_vec();
            corrupt[at] ^= 1;
            let bad = Arc::new(Counted {
                data: Bytes::from(corrupt),
                max_read: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
            });
            assert!(store()
                .import_snapshot_slice(SnapshotSlice::new(bad))
                .is_err());
        }
        // Truncated non-contiguous source must be rejected without modifying the target.
        let mut sink = store();
        sink.set(b"b", Bytes::from_static(b"unchanged"));
        let trunc = Arc::new(Counted {
            data: data.slice(..data.len() - 5),
            max_read: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        assert!(sink
            .import_snapshot_slice(SnapshotSlice::new(trunc))
            .is_err());
        assert_eq!(sink.get(b"b").as_deref(), Some(&b"unchanged"[..]));
    }

    #[test]
    fn get_bounded_rejects_oversized_large_blocks_without_reading_or_caching() {
        let mut seed: u32 = 99;
        let incompressible: Vec<u8> = (0..300 * 1024)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let compressible = vec![b'x'; 300 * 1024];

        // Use default LZ4 compression so `b_noise` stays incompressible (~300 KiB raw)
        // while `c_zeros` compresses to a tiny LZ4 frame that expands to 300 KiB.
        let mut base = MemKvStore::new(MemKvConfig::default());
        base.set(b"a_small", Bytes::from_static(b"hello"));
        base.set(b"b_noise", Bytes::from(incompressible));
        base.set(b"c_zeros", Bytes::from(compressible));
        let data = base.export_all();

        let source = Arc::new(Counted {
            data,
            max_read: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
        });
        let mut loaded = MemKvStore::new(MemKvConfig::default());
        loaded
            .import_snapshot_slice(SnapshotSlice::new(source.clone()))
            .unwrap();
        loaded.block_cache().clear();
        source.reads.store(0, Ordering::Relaxed);

        let limit = 256 * 1024;
        // Uncompressed/incompressible 300 KiB large block is rejected from metadata alone:
        // zero host reads and zero bytes added to the warm block cache.
        assert_eq!(
            loaded.get_bounded(b"b_noise", limit),
            crate::BoundedGet::ExceedsLimit
        );
        assert_eq!(source.reads.load(Ordering::Relaxed), 0);
        assert_eq!(loaded.block_cache().local_used_bytes(), 0);

        // Highly compressible 300 KiB large block is also rejected without polluting the cache.
        assert_eq!(
            loaded.get_bounded(b"c_zeros", limit),
            crate::BoundedGet::ExceedsLimit
        );
        assert_eq!(loaded.block_cache().local_used_bytes(), 0);

        // Missing key in large-block range does not read the large block either.
        let reads_before_missing = source.reads.load(Ordering::Relaxed);
        assert_eq!(
            loaded.get_bounded(b"b_noise_missing", limit),
            crate::BoundedGet::Missing
        );
        assert_eq!(source.reads.load(Ordering::Relaxed), reads_before_missing);

        // Small value in a normal block is returned and warm-cached for subsequent reads.
        assert_eq!(
            loaded.get_bounded(b"a_small", limit),
            crate::BoundedGet::Found(Bytes::from_static(b"hello"))
        );
        let reads_after_small = source.reads.load(Ordering::Relaxed);
        assert_eq!(
            loaded.get_bounded(b"a_small", limit),
            crate::BoundedGet::Found(Bytes::from_static(b"hello"))
        );
        assert_eq!(source.reads.load(Ordering::Relaxed), reads_after_small);
    }
}
