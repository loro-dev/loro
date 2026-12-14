Verified against code 2026-12-14.

# KV Store Invariants (`crates/kv-store`)

`loro-kv-store` provides Loro's SSTable-backed `MemKvStore` and `FileKvStore`,
paged snapshot backing (`SnapshotSource` / `SnapshotSlice`), shared block
caching, and LZ4 block compression.

## Snapshot Paging & Lock Safety

- **`SnapshotSource` & `SnapshotWriter` (`snapshot_source.rs`)**:
  `SnapshotSource::read_exact` and `SnapshotWriter` run while `DocState` /
  `ChangeStore` / `MemKvStore` locks are held. Implementations must be
  synchronous, non-reentrant, never call user callbacks, and never mutate
  underlying bytes once published.
- **Flat `SnapshotSlice::persist` segments**: `SnapshotSlice::persist` accepts
  typed `Segment::{Reused(Range<usize>), Owned(Bytes)}` and flattens reused
  subranges against the base backing so repeated paged seals never chain nested
  `Segments` layers.

## SSTable & Block Layout

- **Explicit block/iterator state machines (`block.rs`, `sstable.rs`,
  `mem_store.rs`)**:
  - `BlockBuilderState::{Empty, Normal, Large}` enforces single-key large blocks
    and rejects empty builds.
  - `BlockKeyRange::{Large, Normal}` replaces the coupled `(is_large,
    Option<last_key>)` representation in `BlockMeta`.
  - `SsTableIterState::{Exhausted, Single, Double}` returns `Exhausted` for
    inverted ranges without panicking, and `BlockIter::finish()` crosses indices
    so reverse iteration cannot resurrect an exhausted iterator.
  - `MemStoreIterator` uses `PeekEnds` so mixed `next()`/`next_back()` calls
    never lose or duplicate keys.
- **`SmallBlocks::VerifiedLive` soundness (`sstable.rs`)**: `SsTable::from_parts`
  accepts `SmallBlocks::VerifiedLive` **only** from a locally built table whose
  builder stripped tombstones (`!self.include_none`). Any external / imported
  table must pass `SmallBlocks::Unverified` so `import_all_with` /
  `from_snapshot_slice` validates block structure and tombstones.
- **`SsTableBuilder` output modes (`sstable.rs`)**: `TableOutput` distinguishes
  `Contiguous`, `SegmentedFresh`, and `SegmentedFromBase` so only builders with
  an explicit base `SnapshotSlice` can reuse blocks. Always record block offsets
  via `self.data_len()` (never `self.data.len()`), because segmented builders
  flush chunks out of `self.data` into `ExportSegments`.
- **Import validation (`sstable.rs`)**: `BlockValidation::{None, ChecksumsOnly,
  Full(Option<EntryCheck>)}` governs block verification during `import_all_with`.
- **Bloom filter finalization**: `reuse_block`, `add_new_block`, and
  `add_raw_block` assert `self.bloom_hashes.is_none()` so blocks are never added
  after bloom encoding begins.

## Caching, Compaction & Compression

- **Single-lock `SharedBlockCache` (`sstable.rs`)**: `SharedBlockCache` stores
  `parent`, `explicit_max_bytes`, `default_max_bytes`, and `local` under one
  `RwLock<SharedCacheState>` so parent delegation cannot race and custom default
  caps survive `set_explicit_max_bytes(None)`.
- **`CachePolicy::OnePass` (`sstable.rs`)**: Snapshot head validation uses a
  temporary `SharedBlockCache::for_snapshot_read(...)` (`CachePolicy::OnePass`)
  via `TableCacheScope::read_cached` so one-shot validation reads never pin
  large blocks in the long-lived cache.
- **Import & compaction safety (`mem_store.rs`)**: `import_all_inner` and
  `import_snapshot_slice` flush `mem_table` before pushing a newer table so old
  local writes cannot shadow imported keys. `flush_paged`, `export_segments`,
  and `maybe_compact_sstables` locate external (paged) tables at any `ss_table`
  index (`min_start = last_external + 1`) and `add_encoded_blocks_at` merges
  `older < base < newer` while reusing untouched blocks of the external table
  without materializing it. Use `seal_buffer()` for in-memory sealing and
  `seal_to_paged(writer)` for paged snapshot sealing.
- **In-place LZ4 decompression (`compress.rs`)**: `large_external_value` decodes
  an independent 2–4 MiB LZ4 frame in one workspace. Every copy must verify
  non-overlap with unread input and fall back to the standard decoder whenever
  the frame layout does not match. `compress_with_trailer_cap` takes the
  caller's trailer length explicitly and `decode_one_at_end` derives the frame
  offset from the parsed `lz4_flex` block pointer.

## Incremental Read Tracking

- **`ReadRevision` vs `ReadCursor` (`mem_store.rs`)**:
  - `ReadRevision` owns an `Arc<Vec<Bytes>>` of recent mutated keys (capped at
    `READ_EPOCH_MAX_KEYS` = 16,384; rotated at >= `READ_EPOCH_ROTATE_KEYS` = 512
    writes on read). It retains its original `Clone`, `Default`,
    `into_cursor()`, and `changes_since(&revision)` APIs for existing Rust
    consumers.
  - Callers storing checkpoints across reads (`SpanContainers`, `ReadCache`)
    take a lightweight `ReadCursor` (`generation` + `position`) via
    `revision.cursor()`, avoiding `Arc::make_mut` changelog cloning.
  - Any store replacement, gap, oversized key (`READ_EPOCH_MAX_KEY_LEN`), or
    counter overflow invalidates the generation so `changes_since_cursor(&cursor)`
    returns `None`.
