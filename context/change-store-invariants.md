Verified against code 2026-12-14.

# OpLog & ChangeStore Invariants (`crates/loro-internal/src/oplog`)

This document records the core invariants for `OpLog` (`oplog.rs`),
`ChangeStore` (`oplog/change_store/`), `ReplayCache`, `SpanContainers`, and
`HistoryPackPolicy`.

## Lock Ordering & Non-Reentrancy

- **Strict lock order**: `root_history_names` -> `external_kv` -> `inner` ->
  `external_vv` -> `arena`. `parse_failures` is a leaf lock.
- `creator_resolver` reads `ChangeStore` **without** holding the `OpLog` lock,
  so acquiring any two locks out of order can deadlock against it.
- Callbacks passed to `visit_history_blocks` and `visit_cold_span_changes` run
  under both `external_kv` and `inner` locks and **must never re-enter
  `ChangeStore`**.

## Sparse Cache & Block Ownership

- **Sparse `mem_parsed_kv` (#1409)**: `ChangeStoreInner::mem_parsed_kv` is a
  sparse `OrderedMap<ID, Arc<ChangesBlock>>` cache over `external_kv` plus all
  `BlockStorage::Dirty` blocks. Resident entries always shadow their
  `external_kv` key; missing counters below `external_vv[peer]` live cold in
  `external_kv`. Never assume the greatest cached block for a peer is contiguous
  with the next incoming counter — always compare
  `block.counter_range.1 == incoming.counter` against `external_vv[peer]`.
- **`BlockStorage` & non-destructive `push_change` (`change_store/block.rs`)**:
  A `ChangesBlock`'s persistence state is encoded in `BlockStorage::{Dirty,
  FlushedBytes, FlushedParsed { parsed_extent, .. }}`.
  `ChangesBlock::push_change` checks fullness and mergeability **before**
  transitioning `Flushed*` into `Dirty` so a rejected append never strips wire
  bytes or falsely dirties a flushed block.
- **`BlockOwner` separation (`change_store/block.rs`, `replay_cache.rs`)**:
  Trimmed replay windows produced by `extract_replay_window` consume
  `Arc<ChangesBlock>` by value via `ChangesBlock::into_unique_flushed_changes`
  and are owned as `BlockOwner::Window(Arc<Vec<Change>>)`, never as
  `ChangesBlock`. This guarantees by type that a gutted block or partial replay
  window can never remain in `mem_parsed_kv`. Retained text (`BytesSlice`) and
  multi-element list (`ValueSlice`) payloads are detached from block-wide decode
  slabs.
- **Uncached endpoint reads (`oplog.rs`)**: `OpLog::get_max_lamport_at` uses
  `ChangeStore::get_change_uncached` so checkouts over large histories do not
  pin every visited version's payload block in `mem_parsed_kv` (resident blocks
  still hit `mem_parsed_kv` directly and cold bytes come from
  `SharedBlockCache`).
- **Scoped cold-header reader (`change_store/mod.rs`, `oplog.rs`)**:
  `ChangeStore::header_reader()` caches at most one verified
  `Arc<ChangesBlockHeader>` per peer (up to 64 peers, never block bytes or
  `Vec<Change>`, never inserting into `mem_parsed_kv`) for the duration of a
  single `OpLog::try_latest_critical_version_below_meet` walk. This avoids
  re-decoding and re-verifying the same cold block on every newly exposed span
  after `fork()` or snapshot load (#1437) while keeping fail-closed corrupt-body
  verification intact.

## Body Verification, Rollback & Retirement

- **`BodyVerificationState` (`change_store/mod.rs`, `rollback.rs`)**:
  Tracks whether every persisted block body in `external_kv` has been parsed
  cleanly: `Unverified` vs `Verified { extent: ArenaExtent }`. Both
  `visit_all_changes` and `visit_all_changes_cold` transition to `Verified {
  extent: self.arena.extent() }` when `corrupt_block_error().is_ok()` (so cold
  history-cache walks unlock fast paths like `oplog.rs`'s register-only
  concurrency check and avoid unnecessary import rollback scopes without pinning
  cold blocks). `rollback_arena_in` resets to `Unverified` whenever any cached
  block is downgraded or `!arena.keeps(extent)`.
- **Rollback & retirement latch (`change_store/mod.rs`, `rollback.rs`,
  `oplog.rs`)**: `OpLog::begin_import_rollback_with_version` panics on nested
  scopes and arms `ChangeStoreInner::active_rollback`, which `flush_dirty_inner`
  asserts is false so rollback blocks cannot leak into `external_kv`. `retired`
  is checked on flush, `contains_encoded_block`, and range loads.
- **`SpanContainers` invalidation (`span_containers.rs`)**: Stores a
  `ReadCursor` (never `ReadRevision`) and invalidates on KV key overlap,
  revision gap, `rollback_arena`, `retire`, `flush_and_compact_cache`, and
  `evict_flushed_cached_blocks`.
- **`HistoryPackPolicy` (`oplog.rs`)**: Packs local edits only **after**
  inserting into the DAG (and never while `has_import_rollback()` or
  `dag.has_pending_txn()` is active). `reset_to_empty_for_failed_snapshot_import`
  must call `pack_policy.reset_for_empty_doc()` so counters do not leak across a
  failed snapshot import.

## Wire Layout

- **`EncodedBlock` (`block_encode.rs`)**: Do not reorder fields of
  `EncodedBlock`. The leading four `u32`s are read directly as LEB128 varints by
  `decode_block_range`, and `values` **must** remain the final field for
  in-place `encode_with_value_buffer`.
