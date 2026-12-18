use crate::block::BlockIter;
use crate::compress::CompressionType;
use crate::sstable::{SharedBlockCache, SsTable, SsTableBuilder, SsTableIter};
use crate::{KvIterator, MergeIterator};
use bytes::Bytes;
use loro_common::OrderedMap;

use std::cmp::Ordering;
use std::ops::Bound;

pub(crate) type EntryCheck = fn(&[u8], Option<u8>) -> loro_common::LoroResult<()>;

/// Lightweight saved cursor for a consumer of [`ReadRevision`].
///
/// Retaining a `ReadCursor` across reads never holds onto the mutated key
/// list, so subsequent writes do not keep old keys alive or copy key history.
#[derive(Clone, Debug)]
pub struct ReadCursor {
    generation: std::sync::Arc<()>,
    position: usize,
}

/// A bounded list of keys written since a snapshot reader subscribed.
/// Never holds values. A different generation (including an import, clone,
/// or overflow) asks the consumer to rebuild all of its derived data.
#[derive(Clone, Debug, Default)]
pub struct ReadRevision {
    generation: std::sync::Arc<()>,
    position: usize,
    keys: std::sync::Arc<Vec<Bytes>>,
}

impl ReadRevision {
    /// Extract a compact cursor with no retained keys to store across reads.
    pub fn cursor(&self) -> ReadCursor {
        ReadCursor {
            generation: self.generation.clone(),
            position: self.position,
        }
    }

    /// Keys written since a previous revision of this store.
    pub fn changes_since(&self, previous: &Self) -> Option<&[Bytes]> {
        self.changes_since_position(&previous.generation, previous.position)
    }

    /// Keep only the position after consuming an unusually large batch.
    pub fn into_cursor(mut self) -> Self {
        if self.keys.len() >= 512 {
            self.keys = Default::default();
        }
        self
    }

    /// Keys written since a lightweight cursor was taken from this store.
    pub fn changes_since_cursor(&self, previous: &ReadCursor) -> Option<&[Bytes]> {
        self.changes_since_position(&previous.generation, previous.position)
    }

    fn changes_since_position(
        &self,
        generation: &std::sync::Arc<()>,
        position: usize,
    ) -> Option<&[Bytes]> {
        if !std::sync::Arc::ptr_eq(&self.generation, generation) {
            return None;
        }
        let count = self.position.checked_sub(position)?;
        self.keys.get(self.keys.len().checked_sub(count)?..)
    }
}

#[derive(Debug)]
pub struct MemKvStore {
    read_epoch: Option<ReadRevision>,
    mem_table: OrderedMap<Bytes, Bytes>,
    mem_table_bytes: usize,
    // From the oldest to the newest
    ss_table: Vec<SsTable>,
    block_size: usize,
    compression_type: CompressionType,
    /// It's only true when using it to fuzz.
    /// Otherwise, importing and exporting GC snapshot relies on this field being false to work.
    should_encode_none: bool,
    entry_check: Option<EntryCheck>,
    block_cache: SharedBlockCache,
}

impl Clone for MemKvStore {
    fn clone(&self) -> Self {
        let block_cache = SharedBlockCache::new(self.block_cache.max_bytes());
        let ss_table = self
            .ss_table
            .iter()
            .map(|t| t.clone_with_cache(block_cache.clone()))
            .collect();
        Self {
            read_epoch: None,
            mem_table: self.mem_table.clone(),
            mem_table_bytes: self.mem_table_bytes,
            ss_table,
            block_size: self.block_size,
            compression_type: self.compression_type,
            should_encode_none: self.should_encode_none,
            entry_check: self.entry_check,
            block_cache,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemKvConfig {
    block_size: usize,
    compression_type: CompressionType,
    should_encode_none: bool,
    entry_check: Option<EntryCheck>,
    block_cache: SharedBlockCache,
}

impl Default for MemKvConfig {
    fn default() -> Self {
        Self {
            block_size: MemKvStore::DEFAULT_BLOCK_SIZE,
            compression_type: CompressionType::LZ4,
            should_encode_none: false,
            entry_check: None,
            block_cache: SharedBlockCache::default_per_doc(),
        }
    }
}

impl MemKvConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn block_size(mut self, block_size: usize) -> Self {
        self.block_size = block_size;
        self
    }

    pub fn compression_type(mut self, compression_type: CompressionType) -> Self {
        self.compression_type = compression_type;
        self
    }

    pub fn should_encode_none(mut self, should_encode_none: bool) -> Self {
        self.should_encode_none = should_encode_none;
        self
    }

    /// Check each key and the first byte of its value (None for a tombstone)
    /// before installing a checked table. Large values can stay compressed.
    pub fn check_entry_tag(mut self, check: Option<EntryCheck>) -> Self {
        self.entry_check = check;
        self
    }

    pub fn block_cache(mut self, block_cache: SharedBlockCache) -> Self {
        self.block_cache = block_cache;
        self
    }

    pub fn build(self) -> MemKvStore {
        MemKvStore::new(self)
    }
}

impl MemKvStore {
    pub const DEFAULT_BLOCK_SIZE: usize = 4 * 1024;
    const EXPORT_ENTRY_OVERHEAD: usize = 8;
    const MEM_ENTRY_OVERHEAD: usize = 64;
    const MAX_SS_TABLES: usize = 6;
    const MAX_SEALED_TABLES: usize = 32;
    /// Minimum in-memory table size to lend unchanged ranges on segmented export.
    const SEGMENTED_MEMORY_EXPORT_MIN_BYTES: usize = 8 * 1024 * 1024;
    /// Rotate the read-epoch key list after a batch of keys while keeping the
    /// same generation so small multi-read windows stay valid.
    const READ_EPOCH_ROTATE_KEYS: usize = 512;
    const READ_EPOCH_MAX_KEYS: usize = 16 * 1024;
    const READ_EPOCH_MAX_KEY_LEN: usize = 128;

    pub fn new(config: MemKvConfig) -> Self {
        Self {
            read_epoch: None,
            mem_table: OrderedMap::new(),
            mem_table_bytes: 0,
            ss_table: Vec::new(),
            block_size: config.block_size,
            compression_type: config.compression_type,
            should_encode_none: config.should_encode_none,
            entry_check: config.entry_check,
            block_cache: config.block_cache,
        }
    }

    pub fn set_block_cache(&mut self, block_cache: SharedBlockCache) {
        self.block_cache = block_cache.clone();
        for table in &mut self.ss_table {
            table.set_block_cache(block_cache.clone());
        }
    }

    pub fn block_cache(&self) -> &SharedBlockCache {
        &self.block_cache
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn spill_tables_to_dir(&mut self, dir: &std::path::Path) -> std::io::Result<()> {
        for table in &mut self.ss_table {
            table.spill_to_dir(dir)?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.ss_table.iter().map(SsTable::spilled_disk_bytes).sum()
    }

    /// Reconstruct an empty store preserving configuration and block cache.
    pub fn empty_like(&self) -> Self {
        Self::new(
            MemKvConfig::default()
                .block_size(self.block_size)
                .compression_type(self.compression_type)
                .should_encode_none(self.should_encode_none)
                .check_entry_tag(self.entry_check)
                .block_cache(self.block_cache.clone()),
        )
    }

    /// Approximate RAM footprint of this KV store excluding the `SharedBlockCache`
    /// (which may be shared across stores and should be accounted once per cache).
    pub fn estimated_memory_bytes(&self) -> usize {
        self.mem_table_bytes
            + self
                .ss_table
                .iter()
                .map(SsTable::estimated_memory_bytes)
                .sum::<usize>()
    }

    fn new_builder(&self, use_bloom: bool, include_none: bool) -> SsTableBuilder {
        if use_bloom {
            SsTableBuilder::new_with_bloom(self.block_size, self.compression_type, include_none)
        } else {
            SsTableBuilder::new(self.block_size, self.compression_type, include_none)
        }
    }

    /// Flushes the in-memory write buffer into an incremental L0 SSTable and runs
    /// size-tiered suffix compaction (bounded by `MAX_SS_TABLES`) when needed.
    ///
    /// Unlike [`Self::export_all`], `flush` avoids rewriting a large base SSTable on
    /// small writes, so multiple SSTables (with in-memory Bloom filters on L0/delta
    /// tables for fast negative point lookups) may remain until `export_all()` or
    /// full compaction.
    pub fn flush(&mut self) {
        if self.flush_paged() {
            return;
        }
        self.flush_buffer();
        self.maybe_compact_sstables();
    }

    /// Compress recent writes without a synchronous rewrite of older payloads.
    /// For paged writable bases, incrementally checkpoints into the existing
    /// base writer; for in-memory tables, appends a bounded delta table up to
    /// `MAX_SEALED_TABLES` until the next explicit flush/export.
    pub fn seal_buffer(&mut self) {
        if self.flush_paged() {
            return;
        }
        if self.ss_table.len() < Self::MAX_SEALED_TABLES {
            self.flush_buffer();
        }
    }

    /// Seal buffered writes with a writer, keeping the legacy no-write behavior
    /// when there are no buffered writes or writable paged tables.
    pub fn seal_to_writer(&mut self, writer: crate::SnapshotWriter) {
        if self.mem_table.is_empty() {
            self.flush_paged();
        } else {
            self.seal_to_paged(writer);
        }
    }

    /// Ensure this store is backed by a paged external table. If a writable
    /// paged base already exists, checkpoints into that existing writer;
    /// otherwise merges all current entries once into a fresh paged table using
    /// `writer`.
    pub fn seal_to_paged(&mut self, writer: crate::SnapshotWriter) {
        if self.flush_paged() {
            return;
        }
        if self.mem_table.is_empty() && self.ss_table.is_empty() {
            return;
        }
        let mut builder = SsTableBuilder::new_segmented(
            self.block_size,
            self.compression_type,
            self.should_encode_none,
            None,
        );
        for (k, v) in self.merge_from(0) {
            builder.add(k, v);
        }
        self.install_paged(builder, writer);
    }

    /// Keep only the index resident for a writable, paged base. Reading
    /// untouched blocks or rewriting their bytes would scale with history.
    fn flush_paged(&mut self) -> bool {
        let Some((base_idx, source, write)) =
            self.ss_table
                .iter()
                .enumerate()
                .rev()
                .find_map(|(idx, table)| {
                    let source = table.external_source()?;
                    let write = source.writer()?;
                    Some((idx, source.clone(), write))
                })
        else {
            return false;
        };
        if base_idx == 0 && self.mem_table.is_empty() && self.ss_table.len() == 1 {
            return true;
        }
        let builder = self.segment_builder_at(base_idx, source);
        self.install_paged(builder, write);
        true
    }

    fn segment_builder_at(&self, base_idx: usize, source: crate::SnapshotSlice) -> SsTableBuilder {
        let mut builder = SsTableBuilder::new_segmented(
            self.block_size,
            self.compression_type,
            self.should_encode_none,
            Some(source),
        );
        self.add_encoded_blocks_at(base_idx, &mut builder);
        builder
    }

    fn install_paged(&mut self, builder: SsTableBuilder, write: crate::SnapshotWriter) {
        let next =
            (!builder.is_empty()).then(|| builder.finish_paged(write, self.block_cache.clone()));
        self.ss_table.clear();
        self.ss_table.extend(next);
        self.mem_table.clear();
        self.mem_table_bytes = 0;
    }

    fn flush_buffer(&mut self) {
        if !self.mem_table.is_empty() {
            // Preserve tombstones whenever older SSTables exist so deletions
            // still shadow stale values without rewriting the full table.
            let has_older = !self.ss_table.is_empty();
            let include_none = self.should_encode_none || has_older;
            let mut builder = self.new_builder(has_older, include_none);
            let mem_table = std::mem::take(&mut self.mem_table);
            self.mem_table_bytes = 0;
            for (k, v) in mem_table {
                builder.add(k, v);
            }
            if !builder.is_empty() {
                self.ss_table
                    .push(builder.build_with_cache(self.block_cache.clone()));
            }
        }
    }

    fn maybe_compact_sstables(&mut self) {
        // Keep every external (paged) table out of in-memory compaction, even
        // when an unflushed memtable was flushed below a newly imported slice.
        // Writable paged bases already checkpoint via `flush_paged()`; read-only
        // paged bases only compact the in-memory delta tables above them.
        let min_start = self
            .ss_table
            .iter()
            .rposition(SsTable::is_external)
            .map_or(0, |idx| idx + 1);
        while self.ss_table.len() > min_start + 1 {
            let mut ratio_start = None;
            let mut suffix_bytes = 0usize;
            for i in (min_start..self.ss_table.len() - 1).rev() {
                suffix_bytes = suffix_bytes.saturating_add(self.ss_table[i + 1].data_size());
                if suffix_bytes >= self.ss_table[i].data_size() / 2 {
                    ratio_start = Some(i);
                }
            }
            let count_start = (self.ss_table.len() > Self::MAX_SS_TABLES)
                .then_some((Self::MAX_SS_TABLES - 1).max(min_start));
            let start = match (ratio_start, count_start) {
                (Some(r), Some(c)) => r.min(c),
                (Some(r), None) => r,
                (None, Some(c)) => c,
                (None, None) => break,
            };
            self.compact_sstables_from(start);
        }
    }

    // Keep Vec from doubling a multi-megabyte buffer for the last few
    // bytes. Existing tables can overlap, so bound even compressed hints.
    fn merge_reservation(&self, start: usize) -> usize {
        let bytes = self.ss_table[start..]
            .iter()
            .fold(0usize, |len, t| len.saturating_add(t.data_size()));
        if bytes < 256 * 1024 {
            return 0;
        }
        let slack = (bytes / 50).max(self.mem_table_bytes.min(bytes / 4));
        bytes
            .saturating_add(slack)
            .saturating_add(self.block_size)
            .min(32 * 1024 * 1024)
    }

    fn compact_sstables_from(&mut self, start: usize) {
        debug_assert!(start + 1 < self.ss_table.len());
        // Drop tombstones when compacting all the way to the oldest table (start == 0)
        // unless `should_encode_none` requires retaining them.
        let include_none = self.should_encode_none || start > 0;
        let mut builder = self.new_builder(start > 0, include_none);
        builder.reserve_bytes(self.merge_reservation(start));
        let iter = MergeIterator::new(
            self.ss_table[start..]
                .iter()
                .rev()
                .map(|table| {
                    SsTableIter::new_scan_uncached(table, Bound::Unbounded, Bound::Unbounded)
                })
                .collect(),
        );
        for (k, v) in iter {
            builder.add(k, v);
        }
        self.ss_table.truncate(start);
        if !builder.is_empty() {
            self.ss_table
                .push(builder.build_with_cache(self.block_cache.clone()));
        }
    }

    /// Last live entry at or before `key`. A newly opened snapshot has a
    /// single table. Seek directly to the candidate block in its index, so
    /// a point lookup never initializes the opposite end of a range scan.
    pub fn get_le(&self, key: &[u8]) -> Option<(Bytes, Bytes)> {
        if self.mem_table.is_empty() {
            if let [table] = self.ss_table.as_slice() {
                let idx = table.find_block_idx(key);
                let iter = BlockIter::new_back_to_key(table.read_block_cached(idx), key);
                let value = iter.peek_back_curr_value()?;
                if !value.is_empty() {
                    return Some((iter.peek_back_curr_key()?, value));
                }
            }
        }
        // A tombstone may hide the closest entry. The merged scan already
        // handles this and gives newer tables precedence.
        self.scan(Bound::Unbounded, Bound::Included(key))
            .next_back()
    }

    pub fn get(&self, key: &[u8]) -> Option<Bytes> {
        if let Some(v) = self.mem_table.get(key) {
            if v.is_empty() {
                return None;
            }
            return Some(v.clone());
        }

        for table in self.ss_table.iter().rev() {
            if let Some(value) = table.get(key) {
                return if value.is_empty() { None } else { Some(value) };
            }
        }
        None
    }

    pub fn get_bounded(&self, key: &[u8], max_bytes: usize) -> crate::BoundedGet {
        use crate::BoundedGet;
        if let Some(v) = self.mem_table.get(key) {
            if v.is_empty() {
                return BoundedGet::Missing;
            }
            if v.len() > max_bytes {
                return BoundedGet::ExceedsLimit;
            }
            return BoundedGet::Found(v.clone());
        }

        for table in self.ss_table.iter().rev() {
            match table.get_bounded(key, max_bytes) {
                BoundedGet::Missing => continue,
                BoundedGet::ExceedsLimit => return BoundedGet::ExceedsLimit,
                BoundedGet::Found(value) => {
                    return if value.is_empty() {
                        BoundedGet::Missing
                    } else {
                        BoundedGet::Found(value)
                    };
                }
            }
        }
        BoundedGet::Missing
    }

    pub fn read_epoch(&mut self) -> ReadRevision {
        let current = self.read_epoch.get_or_insert_with(ReadRevision::default);
        let out = current.clone();
        // Preserve a small multi-read window, but handle a whole batch of
        // cold state evictions without invalidating every snapshot link.
        if current.keys.len() >= Self::READ_EPOCH_ROTATE_KEYS {
            current.keys = Default::default();
        }
        out
    }

    fn record_key(&mut self, key: &Bytes) {
        let Some(revision) = &mut self.read_epoch else {
            return;
        };
        if std::sync::Arc::strong_count(&revision.generation) == 1
            || revision.keys.len() >= Self::READ_EPOCH_MAX_KEYS
            || revision.position == usize::MAX
            || key.len() > Self::READ_EPOCH_MAX_KEY_LEN
        {
            self.read_epoch = None;
        } else {
            revision.position += 1;
            std::sync::Arc::make_mut(&mut revision.keys).push(key.clone());
        }
    }
    pub fn set(&mut self, key: &[u8], value: Bytes) {
        if key.is_empty() {
            return;
        }

        let k = Bytes::copy_from_slice(key);
        self.record_key(&k);
        let added = k.len() + value.len() + Self::MEM_ENTRY_OVERHEAD;
        if let Some(old) = self.mem_table.insert(k, value) {
            self.mem_table_bytes = self
                .mem_table_bytes
                .saturating_sub(key.len() + old.len() + Self::MEM_ENTRY_OVERHEAD)
                .saturating_add(added);
        } else {
            self.mem_table_bytes = self.mem_table_bytes.saturating_add(added);
        }
    }

    pub fn compare_and_swap(&mut self, key: &[u8], old: Option<Bytes>, new: Bytes) -> bool {
        if key.is_empty() {
            return false;
        }

        if self.get(key) == old {
            self.set(key, new);
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, key: &[u8]) {
        self.set(key, Bytes::new());
    }

    /// Check if the key exists in the mem table or the sstable
    ///
    /// If the value is empty, it means the key is deleted
    pub fn contains_key(&self, key: &[u8]) -> bool {
        if key.is_empty() {
            return false;
        }

        if let Some(v) = self.mem_table.get(key) {
            return !v.is_empty();
        }

        for table in self.ss_table.iter().rev() {
            if let Some(status) = table.key_status(key) {
                return status.is_live();
            }
        }
        false
    }

    /// Scans all live (non-tombstone) keys within `[start, end]` in sorted order
    /// without decompressing `LargeValueBlock` payloads.
    pub fn scan_keys(
        &self,
        start: std::ops::Bound<&[u8]>,
        end: std::ops::Bound<&[u8]>,
    ) -> Vec<Bytes> {
        if self.ss_table.is_empty() {
            return self
                .mem_table
                .range::<[u8], _>((start, end))
                .filter(|(_, v)| !v.is_empty())
                .map(|(k, _)| k.clone())
                .collect();
        }
        if self.ss_table.len() == 1 && self.mem_table.is_empty() {
            return self.ss_table[0]
                .scan_keys_with_status(start, end)
                .into_iter()
                .filter_map(|(k, status)| status.is_live().then_some(k))
                .collect();
        }

        let mut latest: loro_common::FxHashMap<Bytes, crate::sstable::KeyStatus> =
            loro_common::FxHashMap::default();
        for table in &self.ss_table {
            for (k, status) in table.scan_keys_with_status(start, end) {
                latest.insert(k, status);
            }
        }
        for (k, v) in self.mem_table.range::<[u8], _>((start, end)) {
            latest.insert(
                k.clone(),
                crate::sstable::KeyStatus::from_non_empty(!v.is_empty()),
            );
        }
        let mut keys: Vec<Bytes> = latest
            .into_iter()
            .filter_map(|(k, status)| status.is_live().then_some(k))
            .collect();
        loro_common::compact_sort::sort_unstable(&mut keys);
        keys
    }

    pub fn scan(
        &self,
        start: std::ops::Bound<&[u8]>,
        end: std::ops::Bound<&[u8]>,
    ) -> Box<dyn DoubleEndedIterator<Item = (Bytes, Bytes)> + '_> {
        if self.ss_table.is_empty() {
            return Box::new(
                self.mem_table
                    .range::<[u8], _>((start, end))
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }

        Box::new(MemStoreIterator::new(
            self.mem_table
                .range::<[u8], _>((start, end))
                .map(|(k, v)| (k.clone(), v.clone())),
            MergeIterator::new(
                self.ss_table
                    .iter()
                    .rev()
                    .map(|table| SsTableIter::new_scan(table, start, end))
                    .collect(),
            ),
            true,
        ))
    }

    #[cfg(test)]
    fn cached_block_bytes(&self) -> u64 {
        self.block_cache.used_bytes() as u64
    }

    #[cfg(test)]
    pub(crate) fn ss_table_count(&self) -> usize {
        self.ss_table.len()
    }

    /// The number of valid keys in the mem table and sstable, it's expensive to call
    pub fn len(&self) -> usize {
        self.scan_keys(Bound::Unbounded, Bound::Unbounded).len()
    }

    pub fn is_empty(&self) -> bool {
        if self.ss_table.is_empty() {
            return self.mem_table.values().all(|v| v.is_empty());
        }
        self.scan_keys(Bound::Unbounded, Bound::Unbounded)
            .is_empty()
    }

    pub fn size(&self) -> usize {
        self.mem_table
            .iter()
            .fold(0, |acc, (k, v)| acc + k.len() + v.len())
            + self
                .ss_table
                .iter()
                .map(|table| table.data_size())
                .sum::<usize>()
    }

    fn export_capacity_hint(&self) -> usize {
        debug_assert_eq!(self.ss_table.len(), 1);
        let existing_bytes = self.ss_table[0].data_size();
        let pending_bytes = self.mem_table.iter().fold(0_usize, |size, (key, value)| {
            size.saturating_add(key.len())
                .saturating_add(value.len())
                // Account for entry prefixes, offsets, checksums, and new block metadata.
                .saturating_add(Self::EXPORT_ENTRY_OVERHEAD)
        });
        // Raw memtable values can be far larger than their compressed representation. Bound the
        // hint so a large, highly compressible delta cannot reserve an arbitrary amount up front.
        let pending_headroom = pending_bytes.min((existing_bytes / 4).max(self.block_size));
        existing_bytes
            .saturating_add(pending_headroom)
            // Leave room for a partially filled block and its metadata so a small delta does not
            // push a nearly complete imported SSTable into Vec's geometric growth path.
            .saturating_add(self.block_size)
    }

    fn new_export_builder(&self) -> SsTableBuilder {
        SsTableBuilder::with_capacity(
            self.block_size,
            self.compression_type,
            self.should_encode_none,
            self.export_capacity_hint(),
        )
    }

    pub fn export_all(&mut self) -> Bytes {
        if self.mem_table.is_empty() && self.ss_table.len() == 1 {
            return self.ss_table[0].export_all();
        }

        if self.ss_table.len() == 1 {
            return self.export_with_encoded_block();
        }

        // Pure memtables may contain highly compressible values, while multiple imported SSTables
        // can overlap heavily. In both cases their resident size is a poor capacity hint.
        let mut builder = SsTableBuilder::new(
            self.block_size,
            self.compression_type,
            self.should_encode_none,
        );
        builder.reserve_bytes(self.merge_reservation(0));
        for (k, v) in self.merge_from(0) {
            builder.add(k, v);
        }

        self.finish_export_builder(builder)
    }

    /// Newer tables override older ones. Keep tombstones until the merge
    /// reaches the base, so a deletion in a sealed delta stays deleted.
    fn merge_from(&self, first: usize) -> impl Iterator<Item = (Bytes, Bytes)> + '_ {
        MemStoreIterator::new(
            self.mem_table
                .range::<[u8], _>((Bound::Unbounded, Bound::Unbounded))
                .map(|(k, v)| (k.clone(), v.clone())),
            MergeIterator::new(
                self.ss_table[first..]
                    .iter()
                    .rev()
                    .map(|table| {
                        SsTableIter::new_scan_uncached(table, Bound::Unbounded, Bound::Unbounded)
                    })
                    .collect(),
            ),
            false,
        )
    }

    fn finish_export_builder(&mut self, builder: SsTableBuilder) -> Bytes {
        if builder.is_empty() {
            if !self.should_encode_none {
                self.mem_table.clear();
                self.mem_table_bytes = 0;
                self.ss_table.clear();
            }
            return Bytes::new();
        }
        if self.ss_table.iter().any(SsTable::is_external) {
            // Export is a read. Do not turn a host-backed snapshot into a
            // full resident table: the next save would need both in memory.
            let data = builder.finish_bytes();
            self.seal_after_export();
            return data;
        }
        self.mem_table.clear();
        self.mem_table_bytes = 0;
        let ss = builder.build_with_cache(self.block_cache.clone());
        let ans = ss.export_all();
        let _ = std::mem::replace(&mut self.ss_table, vec![ss]);
        ans
    }

    pub fn import_snapshot_slice(&mut self, bytes: crate::SnapshotSlice) -> Result<(), String> {
        if !bytes.is_empty() {
            let table =
                SsTable::from_snapshot_slice(bytes, self.block_cache.clone(), self.entry_check)
                    .map_err(|e| e.to_string())?;
            self.flush_buffer();
            self.read_epoch.take();
            self.ss_table.push(table);
        }
        Ok(())
    }

    fn import_all_inner(&mut self, bytes: Bytes, validate: bool) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }

        let validation = if validate {
            crate::sstable::BlockValidation::Full(self.entry_check)
        } else {
            crate::sstable::BlockValidation::None
        };
        let ss_table = SsTable::import_all_with(bytes, validation, self.block_cache.clone())
            .map_err(|e| e.to_string())?;
        self.flush_buffer();
        self.read_epoch.take();
        self.ss_table.push(ss_table);
        Ok(())
    }

    /// Verify block checksums, structure and configured entry tags. Can be
    /// called multiple times; later imports override earlier keys.
    pub fn import_all(&mut self, bytes: Bytes) -> Result<(), String> {
        self.import_all_inner(bytes, true)
    }

    /// Like [`Self::import_all`] but skips per-block checksum verification.
    ///
    /// Only use this for trusted bytes produced by this crate, or after the
    /// embedded block checksums have already been validated. An outer envelope
    /// checksum alone is insufficient because it can be recomputed over malformed
    /// inner blocks.
    pub fn import_all_unchecked(&mut self, bytes: Bytes) -> Result<(), String> {
        self.import_all_inner(bytes, false)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    /// Export without restaging an imported snapshot in linear memory.
    /// Most small edits only rewrite the last few blocks and the index.
    pub fn export_segments(&mut self) -> Vec<crate::SnapshotSlice> {
        // A writable base uses the same checkpoint as flush, even for tiny
        // edits. Otherwise each save rechecks all the same dirty blocks.
        if self.flush_paged() {
            return self
                .ss_table
                .first()
                .and_then(SsTable::external_source)
                .cloned()
                .into_iter()
                .collect();
        }

        // A read-only external base (at any index, e.g. imported over an
        // unflushed memtable) or a sole resident table can still lend unchanged
        // ranges to this export without materializing untouched blocks.
        let base = self
            .ss_table
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, table)| {
                (table.is_external() || self.ss_table.len() == 1)
                    .then(|| {
                        table
                            .segmented_source(Self::SEGMENTED_MEMORY_EXPORT_MIN_BYTES)
                            .map(|source| (idx, source))
                    })
                    .flatten()
            });
        let Some((base_idx, source)) = base else {
            return vec![self.export_all().into()];
        };
        if self.mem_table.is_empty() && self.ss_table.len() == 1 {
            return vec![source];
        }
        let result = self.segment_builder_at(base_idx, source).finish_segments();
        self.seal_after_export();
        result
    }

    fn seal_after_export(&mut self) {
        if self.mem_table_bytes > 1024 * 1024 {
            self.seal_buffer();
        }
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn export_with_encoded_block(&mut self) -> Bytes {
        ensure_cov::notify_cov("kv-store::mem_store::export_with_encoded_block");
        let mut builder = self.new_export_builder();
        self.add_encoded_blocks_at(0, &mut builder);
        self.finish_export_builder(builder)
    }

    /// Merge `older` (`ss_table[..base_idx]`) < `ss_table[base_idx]` < `newer`
    /// (`ss_table[base_idx + 1..]` + `mem_table`), reusing untouched blocks of
    /// `ss_table[base_idx]` without decoding them.
    fn add_encoded_blocks_at(&self, base_idx: usize, builder: &mut SsTableBuilder) {
        let table = &self.ss_table[base_idx];
        let mut newer = self.merge_from(base_idx + 1).peekable();
        let mut older = MergeIterator::new(
            self.ss_table[..base_idx]
                .iter()
                .rev()
                .map(|t| SsTableIter::new_scan_uncached(t, Bound::Unbounded, Bound::Unbounded))
                .collect(),
        )
        .peekable();

        fn emit_delta_until(
            newer: &mut std::iter::Peekable<impl Iterator<Item = (Bytes, Bytes)>>,
            older: &mut std::iter::Peekable<impl Iterator<Item = (Bytes, Bytes)>>,
            limit: Option<(&[u8], bool)>,
            builder: &mut SsTableBuilder,
        ) {
            let within = |k: &[u8]| match limit {
                None => true,
                Some((bound, false)) => k < bound,
                Some((bound, true)) => k <= bound,
            };
            loop {
                let n = newer.peek().filter(|(k, _)| within(k.as_ref()));
                let o = older.peek().filter(|(k, _)| within(k.as_ref()));
                match (n, o) {
                    (Some((nk, _)), Some((ok, _))) => match nk.as_ref().cmp(ok.as_ref()) {
                        Ordering::Less => {
                            let (k, v) = newer.next().unwrap();
                            builder.add(k, v);
                        }
                        Ordering::Equal => {
                            let (k, v) = newer.next().unwrap();
                            let _ = older.next();
                            builder.add(k, v);
                        }
                        Ordering::Greater => {
                            let (k, v) = older.next().unwrap();
                            builder.add(k, v);
                        }
                    },
                    (Some(_), None) => {
                        let (k, v) = newer.next().unwrap();
                        builder.add(k, v);
                    }
                    (None, Some(_)) => {
                        let (k, v) = older.next().unwrap();
                        builder.add(k, v);
                    }
                    (None, None) => break,
                }
            }
        }

        for (block_idx, meta) in table.meta.iter().enumerate() {
            let block_first = meta.first_key().as_ref();
            let block_last = meta.last_key().as_ref();
            emit_delta_until(&mut newer, &mut older, Some((block_first, false)), builder);

            let newer_overlaps = newer.peek().is_some_and(|(k, _)| k.as_ref() <= block_last);
            let older_overlaps = older.peek().is_some_and(|(k, _)| k.as_ref() <= block_last);

            if !newer_overlaps && !older_overlaps {
                builder.copy_block_from_table(table, block_idx);
                continue;
            }

            // A large block contains just its first key. `table` shadows `older`
            // and `newer` shadows both, so neither overlap requires decoding the
            // old multi-megabyte payload.
            if meta.is_large() {
                if older.peek().is_some_and(|(k, _)| k.as_ref() == block_first) {
                    let _ = older.next();
                }
                if newer_overlaps {
                    let (key, value) = newer.next().unwrap();
                    debug_assert_eq!(key.as_ref(), block_first);
                    builder.add(key, value);
                } else {
                    builder.copy_block_from_table(table, block_idx);
                }
                continue;
            }

            let block = table.read_block(block_idx);
            let mut iter = BlockIter::new(block);
            while let Some(k) = iter.peek_next_key() {
                emit_delta_until(&mut newer, &mut older, Some((k.as_ref(), false)), builder);
                if older
                    .peek()
                    .is_some_and(|(ok, _)| ok.as_ref() == k.as_ref())
                {
                    let _ = older.next();
                }
                if newer
                    .peek()
                    .is_some_and(|(nk, _)| nk.as_ref() == k.as_ref())
                {
                    let (_, mem_v) = newer.next().unwrap();
                    builder.add(k, mem_v);
                } else {
                    builder.add(k, iter.peek_next_value().unwrap());
                }
                iter.next();
            }

            emit_delta_until(&mut newer, &mut older, Some((block_last, true)), builder);
        }

        emit_delta_until(&mut newer, &mut older, None, builder);
    }
}

/// Double-ended single-element peek buffer over a strictly sorted iterator.
/// When the underlying iterator is exhausted, peeking from one end transfers
/// any remaining element buffered at the opposite end, so `peek::<false>()` is
/// always the minimum remaining item and `peek::<true>()` is always the maximum.
#[derive(Debug)]
struct PeekEnds<I, Item> {
    iter: I,
    front: Option<Item>,
    back: Option<Item>,
}

impl<I, Item> PeekEnds<I, Item>
where
    I: DoubleEndedIterator<Item = Item>,
{
    fn new(iter: I) -> Self {
        Self {
            iter,
            front: None,
            back: None,
        }
    }

    fn peek<const BACK: bool>(&mut self) -> Option<&Item> {
        let (slot, other) = if BACK {
            (&mut self.back, &mut self.front)
        } else {
            (&mut self.front, &mut self.back)
        };
        if slot.is_none() {
            *slot = if BACK {
                self.iter.next_back()
            } else {
                self.iter.next()
            };
            if slot.is_none() {
                *slot = other.take();
            }
        }
        slot.as_ref()
    }

    fn take<const BACK: bool>(&mut self) -> Option<Item> {
        if BACK {
            self.back.take()
        } else {
            self.front.take()
        }
    }
}

#[derive(Debug)]
pub struct MemStoreIterator<T, S> {
    mem: PeekEnds<T, (Bytes, Bytes)>,
    sst: PeekEnds<S, (Bytes, Bytes)>,
    filter_empty: bool,
}

impl<T, S> MemStoreIterator<T, S>
where
    T: DoubleEndedIterator<Item = (Bytes, Bytes)>,
    S: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    fn new(mem: T, sst: S, filter_empty: bool) -> Self {
        Self {
            mem: PeekEnds::new(mem),
            sst: PeekEnds::new(sst),
            filter_empty,
        }
    }

    fn step<const BACK: bool>(&mut self) -> Option<(Bytes, Bytes)> {
        let preferred = if BACK {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        loop {
            let mem_key = self.mem.peek::<BACK>().map(|(k, _)| k);
            let sst_key = self.sst.peek::<BACK>().map(|(k, _)| k);
            let ans = match (mem_key, sst_key) {
                (Some(mk), Some(sk)) => match mk.cmp(sk) {
                    ord if ord == preferred => self.mem.take::<BACK>(),
                    Ordering::Equal => {
                        self.sst.take::<BACK>();
                        self.mem.take::<BACK>()
                    }
                    _ => self.sst.take::<BACK>(),
                },
                (Some(_), None) => self.mem.take::<BACK>(),
                (None, Some(_)) => self.sst.take::<BACK>(),
                (None, None) => None,
            };

            if self.filter_empty && matches!(&ans, Some((_, v)) if v.is_empty()) {
                continue;
            }
            return ans;
        }
    }
}

impl<T, S> Iterator for MemStoreIterator<T, S>
where
    T: DoubleEndedIterator<Item = (Bytes, Bytes)>,
    S: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    type Item = (Bytes, Bytes);
    fn next(&mut self) -> Option<Self::Item> {
        self.step::<false>()
    }
}

impl<T, S> DoubleEndedIterator for MemStoreIterator<T, S>
where
    T: DoubleEndedIterator<Item = (Bytes, Bytes)>,
    S: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    fn next_back(&mut self) -> Option<Self::Item> {
        self.step::<true>()
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{
        import_store, roundtrip_store, scan_all, scan_all_rev, test_kv_config,
    };
    use crate::{compress::CompressionType, mem_store::MemKvConfig, MemKvStore};
    use bytes::Bytes;

    fn encode_none_config() -> MemKvConfig {
        MemKvConfig::default().should_encode_none(true)
    }

    fn new_store() -> MemKvStore {
        MemKvStore::new(encode_none_config())
    }

    #[test]
    fn get_le_matches_reverse_scan_across_block_boundaries_and_tombstones() {
        let mut source = encode_none_config().block_size(64).build();
        for key in (2..100u8).step_by(2) {
            source.set(
                &[key],
                Bytes::from(vec![key; if key == 20 { 512 } else { 8 }]),
            );
        }
        source.remove(&[42]);
        let mut store = import_store(encode_none_config(), source.export_all());
        for overlay in [false, true] {
            if overlay {
                store.remove(&[20]);
                store.set(&[11], Bytes::from_static(b"new"));
            }
            for key in 0..=101 {
                let expected = store
                    .scan(
                        std::ops::Bound::Unbounded,
                        std::ops::Bound::Included(&[key]),
                    )
                    .next_back();
                assert_eq!(store.get_le(&[key]), expected, "{key}, overlay={overlay}");
            }
        }
    }

    #[test]
    fn checked_import_validates_normal_and_large_tags_before_install() {
        fn validate(key: &[u8], tag: Option<u8>) -> loro_common::LoroResult<()> {
            if key.first().copied() != tag {
                return Err(loro_common::LoroError::DecodeDataCorruptionError);
            }
            Ok(())
        }
        for compression in [CompressionType::LZ4, CompressionType::None] {
            for len in [32, 320 * 1024] {
                let mut source = MemKvConfig::default().compression_type(compression).build();
                source.set(b"a", Bytes::from_static(b"apple"));
                source.set(b"b", Bytes::from(vec![b'x'; len]));
                let bad = source.export_all();
                source.set(b"b", Bytes::from(vec![b'b'; len]));
                let good = source.export_all();

                let mut target = MemKvConfig::default()
                    .check_entry_tag(Some(validate))
                    .build();
                assert!(target.import_all(bad.clone()).is_err());
                assert!(target.is_empty());
                target.import_all(good.clone()).unwrap();
                assert_eq!(target.get(b"b").unwrap().len(), len);

                {
                    let mut paged = target.empty_like();
                    assert!(paged.import_snapshot_slice(bad.into()).is_err());
                    assert!(paged.is_empty());
                    paged.import_snapshot_slice(good.into()).unwrap();
                    assert_eq!(paged.get(b"b").unwrap().len(), len);
                }
            }
        }
    }

    #[test]
    fn test_mem_kv_store() {
        let key = &[0];
        let value = Bytes::from_static(&[0]);

        let key2 = &[0, 1];
        let value2 = Bytes::from_static(&[0, 1]);
        let mut store = new_store();
        store.set(key, value.clone());
        assert_eq!(store.get(key), Some(value));
        store.remove(key);
        assert!(store.is_empty());
        assert_eq!(store.get(key), None);
        store.compare_and_swap(key, None, value2.clone());
        assert_eq!(store.get(key), Some(value2.clone()));
        assert!(store.contains_key(key));
        assert!(!store.contains_key(key2));

        store.set(key2, value2.clone());
        assert_eq!(store.get(key2), Some(value2.clone()));
        assert_eq!(store.len(), 2);
        assert_eq!(store.size(), 7);
        let bytes = store.export_all();
        let mut new_store = new_store();
        assert_eq!(new_store.len(), 0);
        assert_eq!(new_store.size(), 0);
        new_store.import_all(bytes).unwrap();

        assert_eq!(scan_all(&store), scan_all(&new_store));
        assert_eq!(scan_all_rev(&store), scan_all_rev(&new_store));
    }

    #[test]
    fn test_large_block() {
        let mut store = new_store();
        let key = &[0];
        let value = Bytes::from_static(&[0]);

        let key2 = &[0, 1];
        let key3 = &[0, 1, 2];
        let large_value = Bytes::from_iter([0; 1024 * 8]);
        let large_value2 = Bytes::from_iter([0; 1024 * 8]);
        store.set(key, value.clone());
        store.set(key2, large_value.clone());
        let v2 = store.get(&[]);
        assert_eq!(v2, None);
        assert_eq!(store.get(key), Some(value.clone()));
        assert_eq!(store.get(key2), Some(large_value.clone()));
        store.export_all();
        store.set(key3, large_value2.clone());
        assert_eq!(store.get(key3), Some(large_value2.clone()));
        assert_eq!(store.len(), 3);

        let iter = scan_all(&store);
        assert_eq!(
            iter,
            vec![
                (Bytes::from_static(key), value.clone()),
                (Bytes::from_static(key2), large_value.clone()),
                (Bytes::from_static(key3), large_value2.clone())
            ]
        );

        let iter2 = store
            .scan(
                std::ops::Bound::Included(key),
                std::ops::Bound::Included(key3),
            )
            .collect::<Vec<_>>();
        assert_eq!(iter, iter2);

        let iter3 = store
            .scan(
                std::ops::Bound::Excluded(key),
                std::ops::Bound::Excluded(key3),
            )
            .collect::<Vec<_>>();
        assert_eq!(iter3.len(), 1);
        assert_eq!(iter3[0], (Bytes::from_static(key2), large_value.clone()));

        let v = store.get(key2).unwrap();
        assert_eq!(v, large_value);

        let v2 = store.get(&[]);
        assert_eq!(v2, None);

        store.compare_and_swap(key, Some(value.clone()), large_value.clone());
        assert!(store.contains_key(key));
    }

    #[test]
    fn block_cache_stays_bounded_during_full_scan() {
        // More decompressed bytes than the block cache budget, so an unbounded cache would
        // exceed it after one full scan.
        const VALUE_SIZE: usize = 4 * 1024;
        const ENTRIES: usize = 2048;
        let mut source = new_store();
        for i in 0..ENTRIES as u16 {
            source.set(&i.to_be_bytes(), Bytes::from(vec![i as u8; VALUE_SIZE]));
        }
        let imported = roundtrip_store(&mut source, encode_none_config());

        assert_eq!(
            imported.get(&0_u16.to_be_bytes()),
            Some(Bytes::from(vec![0; VALUE_SIZE]))
        );
        let entries = scan_all(&imported);
        assert_eq!(entries.len(), ENTRIES);
        let cached = imported.cached_block_bytes();
        assert!(cached > 0);
        assert!(
            cached <= 4 * 1024 * 1024,
            "block cache exceeded its byte budget: {cached}"
        );
    }

    #[test]
    fn export_capacity_hint_covers_a_small_delta() {
        let config = test_kv_config(64, CompressionType::None).should_encode_none(true);
        let mut source = MemKvStore::new(config.clone());
        for i in 0..128_u16 {
            source.set(&i.to_be_bytes(), Bytes::from(vec![i as u8; 32]));
        }
        let mut imported = roundtrip_store(&mut source, config.clone());
        imported.set(&64_u16.to_be_bytes(), Bytes::from(vec![7; 48]));
        imported.set(&256_u16.to_be_bytes(), Bytes::from(vec![8; 48]));

        let capacity_hint = imported.export_capacity_hint();
        let exported = imported.export_all();
        assert!(exported.len() <= capacity_hint);

        let round_tripped = import_store(config, exported);
        assert_eq!(
            round_tripped.get(&64_u16.to_be_bytes()),
            Some(Bytes::from(vec![7; 48]))
        );
        assert_eq!(
            round_tripped.get(&256_u16.to_be_bytes()),
            Some(Bytes::from(vec![8; 48]))
        );
    }

    #[test]
    fn export_capacity_hint_is_bounded_for_a_compressible_delta() {
        let mut source = new_store();
        source.set(b"base", Bytes::from_static(b"value"));
        let mut imported = roundtrip_store(&mut source, encode_none_config());
        let large_value = Bytes::from(vec![0; 1024 * 1024]);
        imported.set(b"large", large_value.clone());

        assert!(imported.export_capacity_hint() < large_value.len());
        let round_tripped = roundtrip_store(&mut imported, encode_none_config());
        assert_eq!(round_tripped.get(b"large"), Some(large_value));
    }

    #[test]
    fn empty_key_mutations_are_ignored() {
        let mut store = new_store();
        let value = Bytes::from_static(b"value");

        store.set(&[], value.clone());
        assert_eq!(store.get(&[]), None);
        assert!(!store.contains_key(&[]));
        assert_eq!(store.len(), 0);
        assert!(store.is_empty());
        assert!(!store.compare_and_swap(&[], None, value.clone()));
        store.remove(&[]);

        let bytes = store.export_all();
        assert!(bytes.is_empty());

        let imported = import_store(encode_none_config(), bytes);
        assert_eq!(imported.get(&[]), None);
        assert_eq!(imported.len(), 0);
    }

    #[test]
    fn same_key() {
        let mut store = new_store();
        let key = &[0];
        let value = Bytes::from_static(&[0]);
        store.set(key, value.clone());
        store.export_all();
        store.set(key, Bytes::new());
        assert_eq!(store.get(key), None);
        assert_eq!(scan_all(&store).len(), 0);
        store.set(key, value.clone());
        assert_eq!(store.get(key), Some(value));
    }

    #[test]
    fn import_several_times() {
        dev_utils::setup_test_log();
        let a = Bytes::from_static(b"a");
        let b = Bytes::from_static(b"b");
        let c = Bytes::from_static(b"c");
        let d = Bytes::from_static(b"d");
        let e = Bytes::from_static(b"e");
        let mut store = new_store();
        store.set(&a, a.clone());
        store.export_all();
        store.set(&c, c.clone());
        let encode1 = store.export_all();
        let mut store2 = new_store();
        store2.set(&b, b.clone());
        store2.export_all();
        store2.set(&c, Bytes::new());
        let encode2 = store2.export_all();
        let mut store3 = new_store();
        store3.set(&d, d.clone());
        store3.set(&a, Bytes::new());
        tracing::info_span!("export da").in_scope(|| {
            store3.export_all();
        });
        store3.set(&e, e.clone());
        store3.set(&c, c.clone());
        let encode3 = tracing::info_span!("export ec").in_scope(|| store3.export_all());

        let mut store = new_store();
        store.import_all(encode1).unwrap();
        store.import_all(encode2).unwrap();
        store.import_all(encode3).unwrap();
        assert_eq!(store.get(&a), None);
        assert_eq!(store.get(&b), Some(b.clone()));
        assert_eq!(store.get(&c), Some(c.clone()));
        assert_eq!(store.get(&d), Some(d.clone()));
        assert_eq!(store.get(&e), Some(e.clone()));
    }

    #[test]
    fn large_config_splits_normal_blocks_before_u16_offsets_overflow() {
        let mut store = MemKvStore::new(
            MemKvConfig::default()
                .block_size(usize::from(u16::MAX) * 2)
                .should_encode_none(true),
        );
        let a = Bytes::from(vec![1; 40_000]);
        let b = Bytes::from(vec![2; 40_000]);
        store.set(b"a", a.clone());
        store.set(b"b", b.clone());

        let imported = roundtrip_store(&mut store, encode_none_config());
        assert_eq!(imported.get(b"a"), Some(a));
        assert_eq!(imported.get(b"b"), Some(b));
    }

    #[test]
    fn large_config_uses_large_block_for_values_bigger_than_normal_offsets() {
        let mut store = MemKvStore::new(
            MemKvConfig::default()
                .block_size(usize::from(u16::MAX) * 2)
                .should_encode_none(true),
        );
        let value = Bytes::from(vec![7; usize::from(u16::MAX) + 1]);
        store.set(b"large", value.clone());

        let imported = roundtrip_store(&mut store, encode_none_config());
        assert_eq!(imported.get(b"large"), Some(value));
    }

    #[test]
    fn incremental_export_does_not_populate_block_cache_for_untouched_blocks() {
        let mut source = MemKvStore::new(MemKvConfig::default());
        for i in 0..400_u16 {
            let key = format!("k-{i:04}");
            let value = vec![(i % 251) as u8; 128];
            source.set(key.as_bytes(), Bytes::from(value));
        }
        let mut store = roundtrip_store(&mut source, MemKvConfig::default());
        // Modify one key in the middle, delete one near the start, and insert one at the end.
        store.set(b"k-0200", Bytes::from_static(b"updated-middle"));
        store.remove(b"k-0010");
        store.set(b"k-0999", Bytes::from_static(b"tail"));
        assert_eq!(store.cached_block_bytes(), 0);

        let exported = store.export_all();
        assert_eq!(
            store.cached_block_bytes(),
            0,
            "export_with_encoded_block should not pollute block_cache"
        );

        let round_tripped = import_store(MemKvConfig::default(), exported);
        assert_eq!(round_tripped.get(b"k-0010"), None);
        assert_eq!(
            round_tripped.get(b"k-0200"),
            Some(Bytes::from_static(b"updated-middle"))
        );
        assert_eq!(
            round_tripped.get(b"k-0999"),
            Some(Bytes::from_static(b"tail"))
        );
        assert_eq!(
            round_tripped.get(b"k-0350"),
            Some(Bytes::from(vec![(350 % 251) as u8; 128]))
        );
        assert_eq!(round_tripped.len(), 400);
    }

    #[test]
    fn incremental_export_removes_imported_tombstones() {
        let mut source = new_store();
        source.set(b"a", Bytes::from_static(b"keep"));
        source.set(b"b", Bytes::new());
        let mut target = roundtrip_store(&mut source, MemKvConfig::default());
        target.set(b"z", Bytes::from_static(b"tail"));
        target.export_all();
        assert_eq!(
            target
                .ss_table
                .iter()
                .map(|t| t.iter().count())
                .sum::<usize>(),
            2
        );
        assert_eq!(target.get(b"a").as_deref(), Some(b"keep".as_slice()));
        assert_eq!(target.get(b"b"), None);
    }

    #[test]
    fn incremental_export_coalesces_small_gap_blocks() {
        use crate::sstable::SsTableBuilder;
        let mut builder = SsTableBuilder::new(4096, CompressionType::None, false);
        for key in [b"a", b"c", b"e"] {
            builder.add(Bytes::copy_from_slice(key), Bytes::from_static(b"v"));
            builder.finish_current_block();
        }
        let mut target = import_store(
            test_kv_config(MemKvStore::DEFAULT_BLOCK_SIZE, CompressionType::None),
            builder.build().export_all(),
        );
        target.set(b"b", Bytes::from_static(b"v"));
        target.set(b"d", Bytes::from_static(b"v"));
        for _ in 0..3 {
            target.set(b"f", Bytes::from_static(b"v"));
            target.export_all();
            assert_eq!(target.ss_table[0].meta_len(), 1);
            assert_eq!(target.len(), 6);
        }
    }

    #[test]
    fn sealing_preserves_overwrites_and_deletes_across_flush_and_export() {
        let mut store = MemKvConfig::default().build();
        store.set(b"removed", Bytes::from_static(b"old"));
        store.set(b"retained", Bytes::from_static(b"first"));
        store.seal_buffer();
        let base_size = store.ss_table[0].data_size();
        store.remove(b"removed");
        for i in 1..=MemKvStore::MAX_SEALED_TABLES {
            store.set(b"latest", Bytes::from(i.to_string()));
            store.set(
                format!("key-{i}").as_bytes(),
                Bytes::from(vec![i as u8; 4097]),
            );
            store.seal_buffer();
            assert_eq!(store.ss_table[0].data_size(), base_size);
        }
        // The last update is still in the memtable. A normal flush must
        // restore the smaller table count and retain newest-wins ordering.
        assert_eq!(store.ss_table_count(), MemKvStore::MAX_SEALED_TABLES);
        assert!(!store.mem_table.is_empty());
        let check = |s: &MemKvStore| {
            assert_eq!(s.len(), MemKvStore::MAX_SEALED_TABLES + 2);
            assert_eq!(s.get(b"removed"), None);
            assert_eq!(s.get(b"retained").as_deref(), Some(b"first".as_slice()));
            assert_eq!(
                s.get(b"latest"),
                Some(Bytes::from(MemKvStore::MAX_SEALED_TABLES.to_string()))
            );
            for i in 1..=MemKvStore::MAX_SEALED_TABLES {
                assert_eq!(
                    s.get(format!("key-{i}").as_bytes()),
                    Some(Bytes::from(vec![i as u8; 4097]))
                );
            }
        };
        check(&store);
        let mut flushed = store.clone();
        flushed.flush();
        assert!(flushed.ss_table_count() <= MemKvStore::MAX_SS_TABLES);
        check(&flushed);
        check(&import_store(MemKvConfig::default(), store.export_all()));
    }

    #[test]
    fn incremental_flush_keeps_base_table_and_bounds_sstable_count() {
        let mut store = MemKvStore::new(test_kv_config(
            MemKvStore::DEFAULT_BLOCK_SIZE,
            CompressionType::None,
        ));
        for i in 0..200_u32 {
            let k = format!("base-{i:04}");
            let v = vec![(i % 251) as u8; 256];
            store.set(k.as_bytes(), Bytes::from(v));
        }
        store.flush();
        assert_eq!(store.ss_table_count(), 1);
        let base_table_id = store.ss_table[0].data_size();

        // A small delta flush must push an L0 table instead of rewriting the large base table.
        store.set(b"delta-0", Bytes::from_static(b"v0"));
        store.flush();
        assert_eq!(store.ss_table_count(), 2);
        assert_eq!(store.ss_table[0].data_size(), base_table_id);

        // Many small flushes stay bounded at <= MAX_SS_TABLES.
        for i in 1..25_u32 {
            store.set(
                format!("delta-{i:02}").as_bytes(),
                Bytes::from_static(b"vx"),
            );
            store.flush();
            assert!(
                store.ss_table_count() <= MemKvStore::MAX_SS_TABLES,
                "ss_table_count={} exceeded MAX_SS_TABLES",
                store.ss_table_count()
            );
        }
        assert_eq!(
            store.cached_block_bytes(),
            0,
            "compaction during flush should not pollute block_cache"
        );
        // The large base table remained untouched.
        assert_eq!(store.ss_table[0].data_size(), base_table_id);
        assert_eq!(store.get(b"delta-24").as_deref(), Some(b"vx".as_slice()));
        assert_eq!(store.len(), 225);

        let exported = store.export_all();
        assert_eq!(store.ss_table_count(), 1);
        let reloaded = import_store(MemKvConfig::default(), exported);
        assert_eq!(reloaded.len(), 225);
        assert_eq!(reloaded.get(b"delta-0").as_deref(), Some(b"v0".as_slice()));
    }

    #[test]
    fn incremental_flush_tombstones_shadow_base_and_empty_tombstone_flush_skips_empty_sst() {
        let mut store = MemKvStore::new(MemKvConfig::default());
        // Flushing only a tombstone into an empty store must not push an empty SSTable.
        store.remove(b"never-existed");
        store.flush();
        assert_eq!(store.ss_table_count(), 0);
        assert!(store.is_empty());

        store.set(b"a", Bytes::from_static(b"base-a"));
        store.set(b"b", Bytes::from_static(b"base-b"));
        store.flush();
        assert_eq!(store.ss_table_count(), 1);

        // Remove `a` and overwrite `b` in L0 without rewriting the base SSTable.
        store.remove(b"a");
        store.set(b"b", Bytes::from_static(b"new-b"));
        store.flush();
        assert_eq!(store.get(b"a"), None);
        assert!(!store.contains_key(b"a"));
        assert_eq!(store.get(b"b").as_deref(), Some(b"new-b".as_slice()));

        let fwd = scan_all(&store);
        let rev = scan_all_rev(&store);
        assert_eq!(
            fwd,
            vec![(Bytes::from_static(b"b"), Bytes::from_static(b"new-b"))]
        );
        assert_eq!(rev, fwd);

        let cloned = store.clone();
        assert_eq!(cloned.get(b"a"), None);
        assert_eq!(cloned.get(b"b").as_deref(), Some(b"new-b".as_slice()));

        let reloaded = roundtrip_store(&mut store, MemKvConfig::default());
        assert_eq!(reloaded.get(b"a"), None);
        assert_eq!(reloaded.get(b"b").as_deref(), Some(b"new-b".as_slice()));
        assert_eq!(reloaded.len(), 1);
    }

    #[test]
    fn bloom_filters_bound_point_read_amplification_across_interleaved_l0_tables() {
        use crate::sstable::{reset_test_block_reads, test_block_reads};
        use crate::SharedBlockCache;

        // Disable block cache and compression so every unskipped SSTable probe counts as a
        // real block read and table sizes scale predictably for size-tiered retention.
        let mut store = MemKvStore::new(
            test_kv_config(MemKvStore::DEFAULT_BLOCK_SIZE, CompressionType::None)
                .block_cache(SharedBlockCache::new(0)),
        );

        // Large base table spanning keys k000000 .. k000499 (500 keys, ~1 MiB).
        let base_val = Bytes::from(vec![b'B'; 2048]);
        for i in 0..500u32 {
            let key = format!("k{i:06}");
            store.set(key.as_bytes(), base_val.clone());
        }
        store.flush();
        assert_eq!(store.ss_table_count(), 1);

        // Add 5 interleaved L0 delta tables whose key ranges span [k000000, k000499]
        // (matching `first_key <= k <= last_key`), with exponentially decreasing sizes
        // so size-tiered compaction leaves all 6 tables live (`MAX_SS_TABLES == 6`).
        let delta_counts = [240usize, 70, 20, 5, 0];
        for (layer, &count) in delta_counts.iter().enumerate() {
            let val = Bytes::from(vec![b'0' + layer as u8; 1024]);
            store.set(format!("k000000-l{layer}").as_bytes(), val.clone());
            store.set(format!("k000499-l{layer}").as_bytes(), val.clone());
            for j in 0..count {
                let key = format!("k{:06}-l{layer}-{j}", (j * 13 + layer * 7) % 498 + 1);
                store.set(key.as_bytes(), val.clone());
            }
            store.flush();
        }
        assert_eq!(store.ss_table_count(), MemKvStore::MAX_SS_TABLES);

        // Verify positive L0 lookups and tombstones have zero false negatives.
        for layer in 0..delta_counts.len() {
            assert!(store.contains_key(format!("k000000-l{layer}").as_bytes()));
            assert_eq!(
                store.get(format!("k000499-l{layer}").as_bytes()).unwrap()[0],
                b'0' + layer as u8
            );
        }

        reset_test_block_reads();
        for i in 0..500u32 {
            let key = format!("k{i:06}");
            let v = store.get(key.as_bytes()).expect("base key must exist");
            assert_eq!(v.len(), 2048);
        }
        let reads = test_block_reads();
        // Without Bloom filters on L0 tables, every one of the 500 lookups would read
        // 1 block from each of the 5 L0 tables + 1 from the base table = 3000 block reads.
        // With 10-bit/key Bloom filters (~0.8% FP rate per L0 table), total reads stay near 1x.
        assert!(
            reads <= 580,
            "expected Bloom filters to keep 500 cold point reads near 1x, got {reads} block reads across {} SSTables",
            store.ss_table_count()
        );
    }

    #[test]
    fn exporting_replacements_skips_the_old_large_values() {
        use crate::sstable::{reset_test_block_reads, test_block_decodes};
        for compression in [CompressionType::LZ4, CompressionType::None] {
            let config = test_kv_config(4096, compression);
            let mut store = MemKvStore::new(config.clone());
            let large = Bytes::from(vec![b'a'; 8192]);
            for key in [b"b", b"d", b"f", b"h"] {
                store.set(key, large.clone());
            }
            let mut cold = roundtrip_store(&mut store, config.clone());
            let replacement = Bytes::from(vec![b'c'; 16384]);
            cold.set(b"a", Bytes::from_static(b"before"));
            cold.set(b"b", replacement.clone());
            cold.set(b"c", Bytes::from_static(b"between"));
            cold.set(b"d", Bytes::from_static(b"small"));
            cold.remove(b"f");
            cold.set(b"i", Bytes::from_static(b"after"));
            reset_test_block_reads();
            let bytes = cold.export_all();
            assert_eq!(test_block_decodes(), 0, "{compression:?}");
            let out = import_store(config, bytes);
            assert_eq!(out.get(b"a").as_deref(), Some(b"before".as_slice()));
            assert_eq!(out.get(b"b"), Some(replacement));
            assert_eq!(out.get(b"c").as_deref(), Some(b"between".as_slice()));
            assert_eq!(out.get(b"d").as_deref(), Some(b"small".as_slice()));
            assert_eq!(out.get(b"f"), None);
            assert_eq!(out.get(b"h"), Some(large));
            assert_eq!(out.get(b"i").as_deref(), Some(b"after".as_slice()));
        }
    }

    #[test]
    fn contains_key_and_scan_keys_skip_decompressing_large_value_blocks() {
        use crate::sstable::{reset_test_block_reads, test_block_decodes, SharedBlockCache};
        use std::ops::Bound;

        for compression in [CompressionType::LZ4, CompressionType::None] {
            let config = test_kv_config(4096, compression).block_cache(SharedBlockCache::new(0));
            let mut store = MemKvStore::new(config.clone());
            let large_a = Bytes::from(vec![b'a'; 8 * 1024]);
            let large_b = Bytes::from(vec![b'b'; 8 * 1024]);
            store.set(b"\x80root_a", large_a);
            store.set(b"\x80root_b", large_b);
            store.set(b"fr", Bytes::from_static(b"frontiers"));
            store.flush();

            // Re-import into a fresh store to mirror cold snapshot loading.
            let mut cold = roundtrip_store(&mut store, config);

            reset_test_block_reads();
            assert!(cold.contains_key(b"\x80root_a"));
            assert!(cold.contains_key(b"\x80root_b"));
            assert!(!cold.contains_key(b"\x80root_missing"));
            let root_keys = cold.scan_keys(Bound::Included(b"\x80".as_slice()), Bound::Unbounded);
            assert_eq!(
                root_keys,
                vec![
                    Bytes::from_static(b"\x80root_a"),
                    Bytes::from_static(b"\x80root_b")
                ]
            );
            assert_eq!(
                test_block_decodes(),
                0,
                "contains_key and root-range scan_keys should not decode LargeValueBlocks ({compression:?})"
            );

            // Tombstone in a newer delta table must shadow the older LargeValueBlock.
            cold.remove(b"\x80root_a");
            cold.flush();
            assert!(!cold.contains_key(b"\x80root_a"));
            assert!(cold.contains_key(b"\x80root_b"));
            let after_delete =
                cold.scan_keys(Bound::Included(b"\x80".as_slice()), Bound::Unbounded);
            assert_eq!(after_delete, vec![Bytes::from_static(b"\x80root_b")]);
        }
    }

    #[test]
    fn corrupt_lz4_large_value_is_rejected_before_lazy_reads() {
        use crate::sstable::{SharedBlockCache, SIZE_OF_U32, XXH_SEED};
        use std::ops::Bound;

        let config =
            test_kv_config(4096, CompressionType::LZ4).block_cache(SharedBlockCache::new(0));
        let mut store = MemKvStore::new(config.clone());
        let mut payload = vec![b'x'; 8 * 1024];
        for (i, b) in payload.iter_mut().enumerate().step_by(97) {
            *b = (i % 251) as u8;
        }
        store.set(b"\x80big", Bytes::from(payload));
        let mut sst = store.export_all().to_vec();

        // Corrupt the LZ4 block length inside the single LargeValueBlock and recompute its xxh32
        // so the failure comes from frame validation, even with a matching checksum.
        let meta_offset = u32::from_le_bytes(sst[sst.len() - 4..].try_into().unwrap()) as usize;
        let block_start = 5usize;
        let lz4_end = meta_offset - SIZE_OF_U32;
        sst[block_start + 7..block_start + 11].copy_from_slice(&0x003F_FFFFu32.to_le_bytes());
        let new_checksum = xxhash_rust::xxh32::xxh32(&sst[block_start..lz4_end], XXH_SEED);
        sst[lz4_end..meta_offset].copy_from_slice(&new_checksum.to_le_bytes());

        let mut cold = MemKvStore::new(config);
        let sst = Bytes::from(sst);
        assert!(cold.import_all(sst.clone()).is_err());
        assert!(cold.is_empty());
        assert!(cold.import_snapshot_slice(sst.clone().into()).is_err());

        // Preserve the lazy-reader contract for the explicit trusted path:
        // an invalid frame must never be mistaken for a live value.
        cold.import_all_unchecked(sst).unwrap();

        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.get(b"\x80big");
        }))
        .is_err());
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.contains_key(b"\x80big");
        }))
        .is_err());
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.scan_keys(Bound::Unbounded, Bound::Unbounded);
        }))
        .is_err());
    }

    #[test]
    fn legacy_read_revisions_track_changes_without_a_lightweight_cursor() {
        let mut store = MemKvConfig::default().build();
        let previous = store.read_epoch().clone().into_cursor();
        store.set(b"key", Bytes::from_static(b"value"));
        let current = store.read_epoch();
        assert_eq!(
            current.changes_since(&previous),
            Some(&[Bytes::from_static(b"key")][..])
        );
        assert!(current
            .changes_since(&super::ReadRevision::default())
            .is_none());
    }

    #[test]
    fn read_revision_and_cursor_cover_removals_clones_bulk_import_and_overflow() {
        let mut data = MemKvConfig::default()
            .compression_type(CompressionType::None)
            .build();
        let start = data.read_epoch().cursor();
        assert!(data.compare_and_swap(b"a", None, Bytes::from_static(b"value")));
        let previous = data.read_epoch().cursor();
        // Holding only `ReadCursor` leaves `keys` uniquely owned so writes mutate in-place.
        let keys_ptr = data.read_epoch.as_ref().unwrap().keys.as_ptr();
        assert_eq!(
            std::sync::Arc::strong_count(&data.read_epoch.as_ref().unwrap().keys),
            1
        );
        data.remove(b"a");
        assert_eq!(data.read_epoch.as_ref().unwrap().keys.as_ptr(), keys_ptr);

        let current_rev = data.read_epoch();
        assert_eq!(current_rev.changes_since_cursor(&start).unwrap().len(), 2);
        assert_eq!(
            current_rev.changes_since_cursor(&previous).unwrap(),
            &[Bytes::from_static(b"a")]
        );
        let current = current_rev.cursor();
        drop(current_rev);

        assert!(data
            .clone()
            .read_epoch()
            .changes_since_cursor(&current)
            .is_none());
        let mut more = MemKvConfig::default().build();
        more.set(b"b", Bytes::from_static(b"another"));
        data.import_all(more.export_all()).unwrap();
        let imported = data.read_epoch();
        assert!(imported.changes_since_cursor(&current).is_none());
        let imported = imported.cursor();

        for n in 0..1025_u32 {
            data.set(b"id", Bytes::copy_from_slice(&n.to_le_bytes()));
        }
        let current_rev = data.read_epoch();
        assert_eq!(
            current_rev.changes_since_cursor(&imported).unwrap().len(),
            1025
        );
        let pos = current_rev.cursor();
        drop(current_rev);

        data.set(b"next", Bytes::from_static(b"content"));
        let later_rev = data.read_epoch();
        assert_eq!(
            later_rev.changes_since_cursor(&pos).unwrap(),
            &[Bytes::from_static(b"next")]
        );
        assert!(later_rev.changes_since_cursor(&imported).is_none());
        let later = later_rev.cursor();
        drop(later_rev);

        for _ in 0..=16 * 1024 {
            data.set(b"id", Bytes::from_static(b"replaced"));
        }
        assert!(data.read_epoch().changes_since_cursor(&later).is_none());
    }

    #[test]
    fn scan_mixed_front_and_back_and_import_over_unflushed_memtable() {
        // Mixed next()/next_back() must neither drop nor duplicate keys buffered in sst/mem.
        let mut store = MemKvConfig::default().build();
        store.set(b"b", Bytes::from_static(b"old_b"));
        store.set(b"c", Bytes::from_static(b"c"));
        store.flush();
        store.set(b"a", Bytes::from_static(b"a"));
        store.set(b"b", Bytes::from_static(b"new_b"));

        let mut iter = store.scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
        assert_eq!(
            iter.next(),
            Some((Bytes::from_static(b"a"), Bytes::from_static(b"a")))
        );
        assert_eq!(
            iter.next_back(),
            Some((Bytes::from_static(b"c"), Bytes::from_static(b"c")))
        );
        assert_eq!(
            iter.next_back(),
            Some((Bytes::from_static(b"b"), Bytes::from_static(b"new_b")))
        );
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next_back(), None);

        // Single-key sst buffered on front must still be yielded by next_back().
        let mut store2 = MemKvConfig::default().build();
        store2.set(b"b", Bytes::from_static(b"sst_b"));
        store2.flush();
        store2.set(b"a", Bytes::from_static(b"mem_a"));
        let mut iter2 = store2.scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
        assert_eq!(
            iter2.next(),
            Some((Bytes::from_static(b"a"), Bytes::from_static(b"mem_a")))
        );
        assert_eq!(
            iter2.next_back(),
            Some((Bytes::from_static(b"b"), Bytes::from_static(b"sst_b")))
        );
        assert_eq!(iter2.next(), None);

        // Later import must override unflushed mem_table writes.
        let mut target = MemKvConfig::default().build();
        target.set(b"k", Bytes::from_static(b"local_old"));
        let mut incoming = MemKvConfig::default().build();
        incoming.set(b"k", Bytes::from_static(b"imported_new"));
        target.import_all(incoming.export_all()).unwrap();
        assert_eq!(target.get(b"k"), Some(Bytes::from_static(b"imported_new")));
    }
}
