# KV Store Guidelines

`crates/kv-store` (`loro-kv-store`) provides Loro's SSTable-backed `MemKvStore`
and `FileKvStore`, snapshot paging (`SnapshotSource` / `SnapshotSlice`),
shared block caching, and LZ4 block compression.

## Invariants

- **`SnapshotSource` & `SnapshotWriter` lock-safety**: `SnapshotSource::read_exact`
  and `SnapshotWriter` run while `DocState` / `ChangeStore` / `MemKvStore` locks
  are held. Implementations must be synchronous, non-reentrant, never call user
  callbacks, and never mutate underlying bytes once published.
- **Flat `SnapshotSlice::persist` segments**: `SnapshotSlice::persist` takes
  typed `Segment::{Reused(Range<usize>), Owned(Bytes)}` and flattens reused
  subranges against the base backing so repeated paged seals never chain
  nested `Segments` layers.
- **`SmallBlocks::VerifiedLive` soundness (`sstable.rs`)**: `SsTable::from_parts`
  accepts `SmallBlocks::VerifiedLive` **only** from a locally built table whose
  builder stripped tombstones (`!self.include_none`). Any external / imported
  table must pass `SmallBlocks::Unverified` so `import_all_with` /
  `from_snapshot_slice` validates block structure and tombstones.
- **`ReadRevision` vs `ReadCursor` (`mem_store.rs`)**:
  - `ReadRevision` owns an `Arc<Vec<Bytes>>` of recent mutated keys (capped at
    `READ_EPOCH_MAX_KEYS` = 16,384 keys; rotated at >= `READ_EPOCH_ROTATE_KEYS`
    = 512 writes on read). It intentionally does not implement `Clone` or
    `Default` so callers cannot accidentally retain a full revision handle.
  - Callers storing a checkpoint across reads (e.g. `SpanContainers`,
    `ReadCache`) obtain the lightweight `ReadCursor` (`generation` +
    `position`) via `revision.cursor()`, avoiding `Arc::make_mut` changelog
    cloning on subsequent mutations.
  - Any store replacement, gap, oversized key (`READ_EPOCH_MAX_KEY_LEN`), or
    counter overflow invalidates the generation so `changes_since(&cursor)`
    returns `None`.
- **`CachePolicy::OnePass` (`sstable.rs`)**: Snapshot head validation uses a
  temporary `SharedBlockCache::for_snapshot_read(...)` (`CachePolicy::OnePass`)
  via `TableCacheScope::read_cached` so one-shot validation reads never pin
  large blocks in the long-lived cache.
- **In-place LZ4 decompression (`compress.rs`)**: `large_external_value` decodes
  an independent 2–4 MiB LZ4 frame in one workspace. Every copy must verify
  non-overlap with unread input and fall back to the standard decoder whenever
  the frame layout does not match. `compress_with_trailer_cap` takes the
  caller's trailer length explicitly (and `decode_one_at_end` derives the frame
  data offset from the parsed `lz4_flex` block pointer), so `compress.rs` has no
  hardcoded block-framing offsets.
- **`SsTableBuilder` output modes (`sstable.rs`)**: `TableOutput` distinguishes
  `Contiguous`, `SegmentedFresh`, and `SegmentedFromBase` so only builders with
  an explicit base `SnapshotSlice` can reuse blocks. Always record block offsets
  using `self.data_len()` (never `self.data.len()`), because segmented builders
  flush chunks out of `self.data` into `ExportSegments`.
- **Import validation (`sstable.rs`)**: `BlockValidation::{None, ChecksumsOnly,
  Full(Option<EntryCheck>)}` governs block verification during `import_all_with`.
- **Sealing (`mem_store.rs`)**: Use `seal_buffer()` for in-memory SSTable
  sealing and `seal_to_paged(writer)` for paged snapshot sealing.
- **Explicit block/iterator states (`block.rs`, `sstable.rs`, `mem_store.rs`)**:
  `BlockBuilderState::{Empty, Normal, Large}` enforces single-key large blocks
  and non-empty builds; `BlockKeyRange::{Large, Normal}` replaces `(is_large,
  Option<last_key>)`; `SsTableIterState::{Exhausted, Single, Double}` handles
  inverted ranges without panicking; `MemStoreIterator` uses `PeekEnds` so
  mixed `next()`/`next_back()` calls never lose or duplicate keys.
- **Single-lock `SharedBlockCache` & compaction safety**: `SharedBlockCache`
  holds `parent`, `explicit_max_bytes`, `default_max_bytes`, and `local` under
  one `RwLock<SharedCacheState>` so parent delegation cannot race and custom
  defaults survive `set_explicit_max_bytes(None)`. `MemKvStore::import_all_inner`
  and `import_snapshot_slice` flush `mem_table` before pushing a newer table,
  and `maybe_compact_sstables` never compacts a read-only external base at
  `ss_table[0]`.

## Validation

- `cargo test -p loro-kv-store`
