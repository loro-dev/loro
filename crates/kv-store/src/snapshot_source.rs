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

// Replacing a paged table must not produce a chain of references to
// previous tables. Retain only a flat index of the source ranges in use.
#[derive(Clone, Debug)]
enum Backing {
    Single(Arc<dyn SnapshotSource>),
    Segments(Arc<[Piece]>),
}

#[derive(Debug)]
struct Piece {
    offset: usize,
    source: Arc<dyn SnapshotSource>,
    start: usize,
    len: usize,
}

impl Backing {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Single(a), Self::Single(b)) => Arc::ptr_eq(a, b),
            (Self::Segments(a), Self::Segments(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn contiguous(&self) -> Option<&[u8]> {
        match self {
            Self::Single(source) => source.contiguous(),
            Self::Segments(_) => None,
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
            Self::Segments(pieces) => {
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
            Backing::Segments(pieces) => pieces.first()?.source.writer(),
        }
    }

    /// Persist a builder's output. Preserve all unchanged ranges in place.
    /// Only newly encoded bytes (owned by the builder) cross into the host.
    pub(crate) fn persist(&self, parts: Vec<Self>, write: SnapshotWriter) -> Self {
        let mut pieces: Vec<Piece> = Vec::with_capacity(parts.len());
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
        for part in parts {
            if part.source.same(&self.source) {
                part.source.visit(part.start, part.len, &mut push);
            } else {
                let data = part.source.contiguous().expect("newly encoded bytes");
                let chunk = write(&data[part.start..part.start + part.len]);
                assert_eq!(chunk.byte_len(), part.len);
                push(&chunk, 0, part.len);
            }
        }
        Self {
            source: Backing::Segments(pieces.into()),
            start: 0,
            len: offset,
        }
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
    pub fn load(&self, range: Range<usize>) -> Bytes {
        let part = self.slice(range);
        let mut out = vec![0; part.len()];
        part.read_into(&mut out);
        Bytes::from(out)
    }
    pub(crate) fn read_into(&self, out: &mut [u8]) {
        assert_eq!(self.len, out.len());
        self.source.read_exact(self.start, out);
    }
    pub(crate) fn try_join(&mut self, right: &Self) -> bool {
        if !self.source.same(&right.source) || self.start + self.len != right.start {
            return false;
        }
        self.len += right.len;
        true
    }
    /// Visit borrowed native bytes directly or read bounded chunks from the host.
    pub fn visit_chunks(&self, scratch: &mut Vec<u8>, mut visit: impl FnMut(&[u8])) {
        if let Some(data) = self.source.contiguous() {
            visit(&data[self.start..self.start + self.len]);
            return;
        }
        let size = self.len.min(256 * 1024);
        if scratch.len() < size {
            scratch.resize(size, 0)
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
        assert!(self.len >= 4 && offset <= self.len - 4);
        let mut n = [0; 4];
        self.source.read_exact(self.start + offset, &mut n);
        u32::from_le_bytes(n)
    }
    /// The same hash as on a contiguous byte slice, with bounded scratch space.
    pub fn checksum(&self, range: Range<usize>, seed: u32, scratch: &mut [u8]) -> u32 {
        assert!(!scratch.is_empty() && range.start <= range.end && range.end <= self.len);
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
            let Backing::Segments(parts) = &snapshot[0].source else {
                panic!("expected paged bytes")
            };
            assert!(
                parts.len() <= 5,
                "replaced block ranges must not accumulate"
            );
            assert!(parts.iter().all(|p| p.source.writer().is_some()));
            if x == 5 {
                held = Some(snapshot);
            }
        }
        let mut old = store();
        old.import_all(collect(&held.unwrap())).unwrap();
        assert_eq!(old.get(b"b").unwrap(), Bytes::from(vec![5; 64 * 1024]));
        assert_eq!(old.get(b"d").unwrap(), Bytes::from(vec![5]));
        assert_eq!(old.get(b"a"), loaded.get(b"a"));
        assert!(old.get(b"c").is_none());
        assert!(loaded.get(b"c").is_none());
        let snapshot = loaded.export_segments().pop().unwrap();
        // Read and hash across the header, a reused range, data and a new index.
        let whole = snapshot.load(0..snapshot.len());
        let tail = snapshot.slice(3..snapshot.len() - 2);
        assert_eq!(tail.load(0..tail.len()), whole.slice(3..whole.len() - 2));
        assert_eq!(
            tail.checksum(0..tail.len(), 17, &mut [0u8; 97]),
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
            assert!(store()
                .import_snapshot_slice(Bytes::from(corrupt).into())
                .is_err());
        }
    }

    #[test]
    fn paged_import_checks_ranges_and_inner_checksums_before_install() {
        let mut source = store();
        source.set(b"a", Bytes::from_static(b"test block"));
        let good = source.export_all();
        let mut sink = store();
        sink.set(b"b", Bytes::from_static(b"unchanged"));
        for len in 1..good.len() {
            assert!(sink
                .import_snapshot_slice(good.slice(..len).into())
                .is_err());
        }
        for at in [0, 4, 5, good.len() - 5, good.len() - 1] {
            let mut bad = good.to_vec();
            bad[at] ^= 0xff;
            assert!(sink.import_snapshot_slice(Bytes::from(bad).into()).is_err());
            assert!(sink.get(b"a").is_none());
        }
        assert_eq!(sink.get(b"b").unwrap().as_ref(), b"unchanged");
    }

    #[test]
    fn read_revision_covers_removals_clones_bulk_import_and_overflow() {
        let mut data = store();
        let start = data.read_epoch();
        assert!(data.compare_and_swap(b"a", None, Bytes::from_static(b"value")));
        let previous = data.read_epoch();
        data.remove(b"a");
        let current = data.read_epoch();
        assert_eq!(current.changes_since(&start).unwrap().len(), 2);
        assert_eq!(
            current.changes_since(&previous).unwrap(),
            &[Bytes::from_static(b"a")]
        );
        assert!(data.clone().read_epoch().changes_since(&current).is_none());
        let mut more = store();
        more.set(b"b", Bytes::from_static(b"another"));
        data.import_all(more.export_all()).unwrap();
        let imported = data.read_epoch();
        assert!(imported.changes_since(&current).is_none());
        for n in 0..1025_u32 {
            data.set(b"id", Bytes::copy_from_slice(&n.to_le_bytes()));
        }
        let current = data.read_epoch();
        assert_eq!(current.changes_since(&imported).unwrap().len(), 1025);
        let pos = current.into_cursor();
        data.set(b"next", Bytes::from_static(b"content"));
        let later = data.read_epoch();
        assert_eq!(
            later.changes_since(&pos).unwrap(),
            &[Bytes::from_static(b"next")]
        );
        assert!(later.changes_since(&imported).is_none());
        assert!(pos.changes_since(&later).is_none());
        for _ in 0..=16 * 1024 {
            data.set(b"id", Bytes::from_static(b"replaced"));
        }
        assert!(data.read_epoch().changes_since(&later).is_none());
    }
}
