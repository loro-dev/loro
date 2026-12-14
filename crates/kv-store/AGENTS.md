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
    16,384 keys; rotated at >= 512 writes on read).
  - Callers storing a checkpoint across reads (e.g. `SpanContainers`,
    `ReadCache`) **must** store the lightweight `ReadCursor` (`generation` +
    `position`) obtained via `revision.cursor()`, never a cloned `ReadRevision`,
    or every mutation will clone the changelog via `Arc::make_mut` and retain
    stale key buffers.
  - Any store replacement, gap, oversized key, or counter overflow invalidates
    the generation so `changes_since(&cursor)` returns `None`.
- **`CachePolicy::OnePass` (`sstable.rs`)**: Snapshot head validation uses a
  temporary `SharedBlockCache::for_snapshot_read(...)` (`CachePolicy::OnePass`)
  via `TableCacheScope::read_cached` so one-shot validation reads never pin
  large blocks in the long-lived cache.
- **In-place LZ4 decompression (`compress.rs`)**: `large_external_value` decodes
  an independent 2–4 MiB LZ4 frame in one workspace. Every copy must verify
  non-overlap with unread input and fall back to the standard decoder whenever
  the frame layout does not match. Keep `DIRECT_COMPRESS_MIN_LEN` (256 KiB) and
  `CANONICAL_BLOCK_DATA_OFFSET` (`7 + 4`) in sync with `sstable.rs` (`+8`
  checksum / footer framing).
- **`SsTableBuilder::add_raw_block`**: Always record block offsets using
  `self.data_len()` (never `self.data.len()`), because segmented builders flush
  chunks out of `self.data` into `ExportSegments`.

## Validation

- `cargo test -p loro-kv-store`
