use crate::block::BlockIter;
use crate::compress::CompressionType;
use crate::sstable::{SharedBlockCache, SsTable, SsTableBuilder, SsTableIter};
use crate::{KvIterator, MergeIterator};
use bytes::Bytes;

use std::ops::Bound;
use std::{cmp::Ordering, collections::BTreeMap};

#[derive(Debug)]
pub struct MemKvStore {
    mem_table: BTreeMap<Bytes, Bytes>,
    mem_table_bytes: usize,
    // From the oldest to the newest
    ss_table: Vec<SsTable>,
    block_size: usize,
    compression_type: CompressionType,
    /// It's only true when using it to fuzz.
    /// Otherwise, importing and exporting GC snapshot relies on this field being false to work.
    should_encode_none: bool,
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
            mem_table: self.mem_table.clone(),
            mem_table_bytes: self.mem_table_bytes,
            ss_table,
            block_size: self.block_size,
            compression_type: self.compression_type,
            should_encode_none: self.should_encode_none,
            block_cache,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemKvConfig {
    block_size: usize,
    compression_type: CompressionType,
    should_encode_none: bool,
    block_cache: SharedBlockCache,
}

impl Default for MemKvConfig {
    fn default() -> Self {
        Self {
            block_size: MemKvStore::DEFAULT_BLOCK_SIZE,
            compression_type: CompressionType::LZ4,
            should_encode_none: false,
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

    pub fn new(config: MemKvConfig) -> Self {
        Self {
            mem_table: BTreeMap::new(),
            mem_table_bytes: 0,
            ss_table: Vec::new(),
            block_size: config.block_size,
            compression_type: config.compression_type,
            should_encode_none: config.should_encode_none,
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

    /// Flushes the in-memory write buffer into an incremental L0 SSTable and runs
    /// size-tiered suffix compaction (bounded by `MAX_SS_TABLES`) when needed.
    ///
    /// Unlike [`Self::export_all`], `flush` avoids rewriting a large base SSTable on
    /// small writes, so multiple SSTables (with in-memory Bloom filters on L0/delta
    /// tables for fast negative point lookups) may remain until `export_all()` or
    /// full compaction.
    pub fn flush(&mut self) {
        if !self.mem_table.is_empty() {
            // Preserve tombstones whenever older SSTables exist so deletions
            // still shadow stale values without rewriting the full table.
            let has_older = !self.ss_table.is_empty();
            let include_none = self.should_encode_none || has_older;
            let mut builder = if has_older {
                SsTableBuilder::new_with_bloom(self.block_size, self.compression_type, include_none)
            } else {
                SsTableBuilder::new(self.block_size, self.compression_type, include_none)
            };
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
        self.maybe_compact_sstables();
    }

    fn maybe_compact_sstables(&mut self) {
        while self.ss_table.len() > 1 {
            let mut ratio_start = None;
            let mut suffix_bytes = 0usize;
            for i in (0..self.ss_table.len() - 1).rev() {
                suffix_bytes = suffix_bytes.saturating_add(self.ss_table[i + 1].data_size());
                if suffix_bytes >= self.ss_table[i].data_size() / 2 {
                    ratio_start = Some(i);
                }
            }
            let count_start =
                (self.ss_table.len() > Self::MAX_SS_TABLES).then_some(Self::MAX_SS_TABLES - 1);
            let start = match (ratio_start, count_start) {
                (Some(r), Some(c)) => r.min(c),
                (Some(r), None) => r,
                (None, Some(c)) => c,
                (None, None) => break,
            };
            self.compact_sstables_from(start);
        }
    }

    fn compact_sstables_from(&mut self, start: usize) {
        debug_assert!(start + 1 < self.ss_table.len());
        // Drop tombstones when compacting all the way to the oldest table (start == 0)
        // unless `should_encode_none` requires retaining them.
        let include_none = self.should_encode_none || start > 0;
        let mut builder = if start > 0 {
            SsTableBuilder::new_with_bloom(self.block_size, self.compression_type, include_none)
        } else {
            SsTableBuilder::new(self.block_size, self.compression_type, include_none)
        };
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

    pub fn set(&mut self, key: &[u8], value: Bytes) {
        if key.is_empty() {
            return;
        }

        let k = Bytes::copy_from_slice(key);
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

        match self.get(key) {
            Some(v) => {
                if old == Some(v) {
                    self.set(key, new);
                    true
                } else {
                    false
                }
            }
            None => {
                if old.is_none() {
                    self.set(key, new);
                    true
                } else {
                    false
                }
            }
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
            if let Some(non_empty) = table.contains_key_non_empty(key) {
                return non_empty;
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
                .filter_map(|(k, non_empty)| non_empty.then_some(k))
                .collect();
        }

        let mut latest: BTreeMap<Bytes, bool> = BTreeMap::new();
        for table in &self.ss_table {
            for (k, non_empty) in table.scan_keys_with_status(start, end) {
                latest.insert(k, non_empty);
            }
        }
        for (k, v) in self.mem_table.range::<[u8], _>((start, end)) {
            latest.insert(k.clone(), !v.is_empty());
        }
        latest
            .into_iter()
            .filter_map(|(k, non_empty)| non_empty.then_some(k))
            .collect()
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
        // TODO: PERF
        self.scan(Bound::Unbounded, Bound::Unbounded).count()
    }

    pub fn is_empty(&self) -> bool {
        self.scan(Bound::Unbounded, Bound::Unbounded)
            .next()
            .is_none()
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
        // we could use scan() here, we should keep the empty value
        let iter = MemStoreIterator::new(
            self.mem_table
                .range::<[u8], _>((Bound::Unbounded, Bound::Unbounded))
                .map(|(k, v)| (k.clone(), v.clone())),
            MergeIterator::new(
                self.ss_table
                    .iter()
                    .rev()
                    .map(|table| {
                        SsTableIter::new_scan_uncached(table, Bound::Unbounded, Bound::Unbounded)
                    })
                    .collect(),
            ),
            false,
        );

        for (k, v) in iter {
            builder.add(k, v);
        }

        self.finish_export_builder(builder)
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
        self.mem_table.clear();
        self.mem_table_bytes = 0;
        let ss = builder.build_with_cache(self.block_cache.clone());
        let ans = ss.export_all();
        let _ = std::mem::replace(&mut self.ss_table, vec![ss]);
        ans
    }

    /// Import a serialized store, verifying every block's checksum. Can be
    /// called multiple times; later imports override earlier keys.
    pub fn import_all(&mut self, bytes: Bytes) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }

        let ss_table = SsTable::import_all_with_cache(bytes, false, true, self.block_cache.clone())
            .map_err(|e| e.to_string())?;
        self.ss_table.push(ss_table);
        Ok(())
    }

    /// Like [`Self::import_all`] but skips per-block checksum verification.
    ///
    /// Only use this for trusted bytes produced by this crate, or after the
    /// embedded block checksums have already been validated. An outer envelope
    /// checksum alone is insufficient because it can be recomputed over malformed
    /// inner blocks.
    pub fn import_all_unchecked(&mut self, bytes: Bytes) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }

        let ss_table =
            SsTable::import_all_with_cache(bytes, false, false, self.block_cache.clone())
                .map_err(|e| e.to_string())?;
        self.ss_table.push(ss_table);
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn export_with_encoded_block(&mut self) -> Bytes {
        ensure_cov::notify_cov("kv-store::mem_store::export_with_encoded_block");
        let mut builder = self.new_export_builder();
        let table = &self.ss_table[0];
        let mut mem_iter = self.mem_table.iter().peekable();

        for (block_idx, meta) in table.meta.iter().enumerate() {
            while let Some((mem_k, mem_v)) = mem_iter.peek() {
                if mem_k.as_ref() >= meta.first_key.as_ref() {
                    break;
                }
                builder.add((*mem_k).clone(), (*mem_v).clone());
                mem_iter.next();
            }

            let block_last = meta.last_key.as_ref().unwrap_or(&meta.first_key);
            let overlaps_mem = mem_iter
                .peek()
                .is_some_and(|(mem_k, _)| mem_k.as_ref() <= block_last.as_ref());

            if !overlaps_mem {
                builder.copy_block_from_table(table, block_idx);
                continue;
            }

            let block = table.read_block(block_idx);

            let mut iter = BlockIter::new(block);
            while let Some(k) = iter.peek_next_key() {
                loop {
                    match mem_iter.peek() {
                        Some((mem_k, mem_v)) => match k.as_ref().cmp(mem_k.as_ref()) {
                            Ordering::Greater => {
                                builder.add((*mem_k).clone(), (*mem_v).clone());
                                mem_iter.next();
                            }
                            Ordering::Equal => {
                                builder.add(k, (*mem_v).clone());
                                mem_iter.next();
                                iter.next();
                                break;
                            }
                            Ordering::Less => {
                                builder.add(k, iter.peek_next_value().unwrap());
                                iter.next();
                                break;
                            }
                        },
                        None => {
                            builder.add(k, iter.peek_next_value().unwrap());
                            iter.next();
                            break;
                        }
                    }
                }
            }

            while let Some((mem_k, mem_v)) = mem_iter.peek() {
                if mem_k.as_ref() > block_last.as_ref() {
                    break;
                }
                builder.add((*mem_k).clone(), (*mem_v).clone());
                mem_iter.next();
            }
        }

        for (mem_k, mem_v) in mem_iter {
            builder.add(mem_k.clone(), mem_v.clone());
        }

        self.finish_export_builder(builder)
    }

    #[allow(unused)]
    fn check_encode_data_correctness(&self, bytes: &Bytes) {
        let this_data: BTreeMap<Bytes, Bytes> =
            self.scan(Bound::Unbounded, Bound::Unbounded).collect();
        let mut other_kv = MemKvStore::new(Default::default());
        other_kv.import_all(bytes.clone()).unwrap();
        let other_data: BTreeMap<Bytes, Bytes> =
            other_kv.scan(Bound::Unbounded, Bound::Unbounded).collect();
        assert_eq!(this_data, other_data);
    }
}

#[derive(Debug)]
pub struct MemStoreIterator<T, S> {
    mem: T,
    sst: S,
    current_mem: Option<(Bytes, Bytes)>,
    current_sstable: Option<(Bytes, Bytes)>,
    back_mem: Option<(Bytes, Bytes)>,
    back_sstable: Option<(Bytes, Bytes)>,
    filter_empty: bool,
}

impl<T, S> MemStoreIterator<T, S>
where
    T: DoubleEndedIterator<Item = (Bytes, Bytes)>,
    S: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    fn new(mut mem: T, sst: S, filter_empty: bool) -> Self {
        let current_mem = mem.next();
        let back_mem = mem.next_back();
        Self {
            mem,
            sst,
            current_mem,
            back_mem,
            current_sstable: None,
            back_sstable: None,
            filter_empty,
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
        loop {
            if self.current_sstable.is_none() {
                if let Some((k, v)) = self.sst.next() {
                    self.current_sstable = Some((k, v));
                }
            }

            if self.current_mem.is_none() && self.back_mem.is_some() {
                std::mem::swap(&mut self.back_mem, &mut self.current_mem);
            }
            let ans = match (&self.current_mem, &self.current_sstable) {
                (Some((mem_key, _)), Some((iter_key, _))) => match mem_key.cmp(iter_key) {
                    Ordering::Less => self.current_mem.take().inspect(|_kv| {
                        self.current_mem = self.mem.next();
                    }),
                    Ordering::Equal => {
                        self.current_sstable.take();
                        self.current_mem.take().inspect(|_kv| {
                            self.current_mem = self.mem.next();
                        })
                    }
                    Ordering::Greater => self.current_sstable.take(),
                },
                (Some(_), None) => self.current_mem.take().inspect(|_kv| {
                    self.current_mem = self.mem.next();
                }),
                (None, Some(_)) => self.current_sstable.take(),
                (None, None) => None,
            };

            if self.filter_empty {
                if let Some((_k, v)) = &ans {
                    if v.is_empty() {
                        continue;
                    }
                }
            }

            return ans;
        }
    }
}

impl<T, S> DoubleEndedIterator for MemStoreIterator<T, S>
where
    T: DoubleEndedIterator<Item = (Bytes, Bytes)>,
    S: DoubleEndedIterator<Item = (Bytes, Bytes)>,
{
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.back_sstable.is_none() {
            if let Some((k, v)) = self.sst.next_back() {
                self.back_sstable = Some((k, v));
            }
        }

        if self.back_mem.is_none() && self.current_mem.is_some() {
            std::mem::swap(&mut self.back_mem, &mut self.current_mem);
        }

        let ans = match (&self.back_mem, &self.back_sstable) {
            (Some((mem_key, _)), Some((iter_key, _))) => match mem_key.cmp(iter_key) {
                Ordering::Greater => self.back_mem.take().inspect(|_kv| {
                    self.back_mem = self.mem.next_back();
                }),
                Ordering::Equal => {
                    self.back_sstable.take();
                    self.back_mem.take().inspect(|_kv| {
                        self.back_mem = self.mem.next_back();
                    })
                }
                Ordering::Less => self.back_sstable.take(),
            },
            (Some(_), None) => self.back_mem.take().inspect(|_kv| {
                self.back_mem = self.mem.next_back();
            }),
            (None, Some(_)) => self.back_sstable.take(),
            (None, None) => None,
        };
        if self.filter_empty {
            if let Some((_k, v)) = &ans {
                if v.is_empty() {
                    return self.next_back();
                }
            }
        }
        ans
    }
}

#[cfg(test)]
mod tests {
    use std::vec;

    use crate::{compress::CompressionType, mem_store::MemKvConfig, MemKvStore};
    use bytes::Bytes;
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

        let iter1 = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect::<Vec<_>>();
        let iter2 = new_store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect::<Vec<_>>();
        assert_eq!(iter1, iter2);

        let iter1 = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .rev()
            .collect::<Vec<_>>();
        let iter2 = new_store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .rev()
            .collect::<Vec<_>>();
        assert_eq!(iter1, iter2);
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

        let iter = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect::<Vec<_>>();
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
        let mut source = MemKvStore::new(MemKvConfig::default().should_encode_none(true));
        for i in 0..ENTRIES as u16 {
            source.set(&i.to_be_bytes(), Bytes::from(vec![i as u8; VALUE_SIZE]));
        }
        let bytes = source.export_all();
        let mut imported = MemKvStore::new(MemKvConfig::default().should_encode_none(true));
        imported.import_all(bytes).unwrap();

        assert_eq!(
            imported.get(&0_u16.to_be_bytes()),
            Some(Bytes::from(vec![0; VALUE_SIZE]))
        );
        let entries = imported
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect::<Vec<_>>();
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
        let config = MemKvConfig::default()
            .block_size(64)
            .compression_type(CompressionType::None)
            .should_encode_none(true);
        let mut source = MemKvStore::new(config);
        for i in 0..128_u16 {
            source.set(&i.to_be_bytes(), Bytes::from(vec![i as u8; 32]));
        }
        let bytes = source.export_all();

        let mut imported = MemKvStore::new(
            MemKvConfig::default()
                .block_size(64)
                .compression_type(CompressionType::None)
                .should_encode_none(true),
        );
        imported.import_all(bytes).unwrap();
        imported.set(&64_u16.to_be_bytes(), Bytes::from(vec![7; 48]));
        imported.set(&256_u16.to_be_bytes(), Bytes::from(vec![8; 48]));

        let capacity_hint = imported.export_capacity_hint();
        let exported = imported.export_all();
        assert!(exported.len() <= capacity_hint);

        let mut round_tripped = MemKvStore::new(
            MemKvConfig::default()
                .block_size(64)
                .compression_type(CompressionType::None)
                .should_encode_none(true),
        );
        round_tripped.import_all(exported).unwrap();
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
        let bytes = source.export_all();

        let mut imported = new_store();
        imported.import_all(bytes).unwrap();
        let large_value = Bytes::from(vec![0; 1024 * 1024]);
        imported.set(b"large", large_value.clone());

        assert!(imported.export_capacity_hint() < large_value.len());
        let exported = imported.export_all();
        let mut round_tripped = new_store();
        round_tripped.import_all(exported).unwrap();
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

        let mut imported = new_store();
        imported.import_all(bytes).unwrap();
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
        let iter = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect::<Vec<_>>();
        assert_eq!(iter.len(), 0);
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

        let bytes = store.export_all();
        let mut imported = new_store();
        imported.import_all(bytes).unwrap();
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

        let bytes = store.export_all();
        let mut imported = new_store();
        imported.import_all(bytes).unwrap();
        assert_eq!(imported.get(b"large"), Some(value));
    }

    #[test]
    fn incremental_export_does_not_populate_block_cache_for_untouched_blocks() {
        let mut source = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
        for i in 0..400_u16 {
            let key = format!("k-{i:04}");
            let value = vec![(i % 251) as u8; 128];
            source.set(key.as_bytes(), Bytes::from(value));
        }
        let base_bytes = source.export_all();

        let mut store = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
        store.import_all(base_bytes).unwrap();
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

        let mut round_tripped = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
        round_tripped.import_all(exported).unwrap();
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
        let mut target = MemKvStore::new(MemKvConfig::default());
        target.import_all(source.export_all()).unwrap();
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
        let mut target =
            MemKvStore::new(MemKvConfig::default().compression_type(CompressionType::None));
        target.import_all(builder.build().export_all()).unwrap();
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
    fn incremental_flush_keeps_base_table_and_bounds_sstable_count() {
        let mut store = MemKvStore::new(
            MemKvConfig::default()
                .compression_type(CompressionType::None)
                .should_encode_none(false),
        );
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
        let mut reloaded = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
        reloaded.import_all(exported).unwrap();
        assert_eq!(reloaded.len(), 225);
        assert_eq!(reloaded.get(b"delta-0").as_deref(), Some(b"v0".as_slice()));
    }

    #[test]
    fn incremental_flush_tombstones_shadow_base_and_empty_tombstone_flush_skips_empty_sst() {
        let mut store = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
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

        let fwd: Vec<_> = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .collect();
        let rev: Vec<_> = store
            .scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded)
            .rev()
            .collect();
        assert_eq!(
            fwd,
            vec![(Bytes::from_static(b"b"), Bytes::from_static(b"new-b"))]
        );
        assert_eq!(rev, fwd);

        let cloned = store.clone();
        assert_eq!(cloned.get(b"a"), None);
        assert_eq!(cloned.get(b"b").as_deref(), Some(b"new-b".as_slice()));

        let exported = store.export_all();
        let mut reloaded = MemKvStore::new(MemKvConfig::default().should_encode_none(false));
        reloaded.import_all(exported).unwrap();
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
            MemKvConfig::default()
                .should_encode_none(false)
                .compression_type(CompressionType::None)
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
    fn contains_key_and_scan_keys_skip_decompressing_large_value_blocks() {
        use crate::sstable::{reset_test_block_reads, test_block_reads, SharedBlockCache};
        use std::ops::Bound;

        for compression in [CompressionType::LZ4, CompressionType::None] {
            let mut store = MemKvStore::new(
                MemKvConfig::default()
                    .compression_type(compression)
                    .block_size(4096)
                    .block_cache(SharedBlockCache::new(0)),
            );
            let large_a = Bytes::from(vec![b'a'; 128 * 1024]);
            let large_b = Bytes::from(vec![b'b'; 128 * 1024]);
            store.set(b"\x80root_a", large_a);
            store.set(b"\x80root_b", large_b);
            store.set(b"fr", Bytes::from_static(b"frontiers"));
            store.flush();

            // Re-import into a fresh store to mirror cold snapshot loading.
            let exported = store.export_all();
            let mut cold = MemKvStore::new(
                MemKvConfig::default()
                    .compression_type(compression)
                    .block_size(4096)
                    .block_cache(SharedBlockCache::new(0)),
            );
            cold.import_all(exported).unwrap();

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
                test_block_reads(),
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
    fn corrupt_second_lz4_block_in_large_value_fails_contains_key_and_scan_keys_like_get() {
        use crate::sstable::{SharedBlockCache, SIZE_OF_U32, XXH_SEED};
        use std::ops::Bound;

        let mut store = MemKvStore::new(
            MemKvConfig::default()
                .compression_type(CompressionType::LZ4)
                .block_size(4096)
                .block_cache(SharedBlockCache::new(0)),
        );
        // > 4 MiB payload guarantees at least two LZ4 blocks even with Max4MB block size.
        let mut payload = vec![b'x'; 4 * 1024 * 1024 + 1024];
        for (i, b) in payload.iter_mut().enumerate().step_by(97) {
            *b = (i % 251) as u8;
        }
        store.set(b"\x80big", Bytes::from(payload));
        let mut sst = store.export_all().to_vec();

        // SSTable layout: 4 magic + 1 schema_ver + [large block (lz4 frame + 4B xxh32)] + meta + 4B meta_offset
        let meta_offset = u32::from_le_bytes(sst[sst.len() - 4..].try_into().unwrap()) as usize;
        let block_start = 5usize;
        let block_end = meta_offset;
        let lz4_end = block_end - SIZE_OF_U32;
        // Standard header is 7 bytes (4 magic + flg + bd + hc). Skip block 1 to reach block 2 header.
        let b1_raw = u32::from_le_bytes(sst[block_start + 7..block_start + 11].try_into().unwrap());
        let b1_len = (b1_raw & 0x7FFF_FFFF) as usize;
        let b2_off = block_start + 11 + b1_len;
        assert!(b2_off + 4 < lz4_end, "expected at least two LZ4 blocks");
        // Corrupt block 2 length so it points past the frame, then recompute block checksum.
        sst[b2_off..b2_off + 4].copy_from_slice(&0x003F_FFFFu32.to_le_bytes());
        let new_checksum = xxhash_rust::xxh32::xxh32(&sst[block_start..lz4_end], XXH_SEED);
        sst[lz4_end..block_end].copy_from_slice(&new_checksum.to_le_bytes());

        let mut cold = MemKvStore::new(
            MemKvConfig::default()
                .compression_type(CompressionType::LZ4)
                .block_cache(SharedBlockCache::new(0)),
        );
        cold.import_all(Bytes::from(sst)).unwrap();

        let get_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.get(b"\x80big");
        }));
        let contains_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.contains_key(b"\x80big");
        }));
        let scan_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cold.scan_keys(Bound::Unbounded, Bound::Unbounded);
        }));
        assert!(get_err.is_err());
        assert!(contains_err.is_err());
        assert!(scan_err.is_err());
    }

    fn new_store() -> MemKvStore {
        MemKvStore::new(MemKvConfig::default().should_encode_none(true))
    }
}
