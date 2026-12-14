# OpLog & ChangeStore Guidelines

This directory owns Loro's operation log (`../oplog.rs`), DAG (`loro_dag.rs`),
pending changes (`pending_changes.rs`), known-history validation
(`known_history.rs`), and the `change_store/` module tree:

- `change_store/mod.rs`: `ChangeStore`, sparse `mem_parsed_kv` helpers,
  cold-span streaming (`visit_cold_span_blocks_locked`,
  `visit_cold_span_changes`, `visit_all_changes_cold`), KV import/flush.
- `change_store/block.rs`: `ChangesBlock`, `BlockStorage`, `BlockOwner`,
  `BlockChangeRef`, `BlockOpRef`, `ParsedBytesCache`.
- `change_store/replay_cache.rs`: `ReplayCache`, `extract_replay_window`,
  `ChangeStore::replay_reader`.
- `change_store/span_containers.rs`: `SpanContainers` (`ReadCursor`-keyed
  persisted span projection) and `ChangeStore::collect_span_containers`.
- `change_store/rollback.rs`: `ChangeStoreRollback`, `BlockShape`,
  `rollback_import*`, `rollback_arena`, `retire`.
- `change_store/block_encode.rs` & `block_meta_encode.rs`: wire block codecs.

## Critical Invariants

- **Strict lock order**: `root_history_names` -> `external_kv` -> `inner` ->
  `external_vv` -> `arena`. `parse_failures` is a leaf lock. `creator_resolver`
  calls into `ChangeStore` **without** holding the `OpLog` lock, so taking any
  two locks out of order can deadlock against it. Callbacks passed to
  `visit_history_blocks` and `visit_cold_span_changes` run under `external_kv`
  and `inner` locks and **must never re-enter `ChangeStore`**.
- **Sparse `mem_parsed_kv` (#1409)**: `ChangeStoreInner::mem_parsed_kv` is a
  *sparse* `OrderedMap<ID, Arc<ChangesBlock>>` cache of `external_kv` plus all
  `BlockStorage::Dirty` blocks. Resident entries always shadow their
  `external_kv` key; missing counters below `external_vv[peer]` live cold in
  `external_kv`. Never assume the greatest cached block for a peer is contiguous
  with the next incoming counter — always verify
  `block.counter_range.1 == incoming.counter` vs `external_vv[peer]`.
- **`BlockStorage` & non-destructive `push_change`**: A `ChangesBlock`'s
  persistence state is encoded in `BlockStorage::{Dirty, FlushedBytes,
  FlushedParsed { parsed_extent, .. }}`. `ChangesBlock::push_change` must check
  fullness and mergeability **before** transitioning `Flushed*` into `Dirty` so
  a rejected append never strips wire bytes or falsely dirties a flushed block.
- **`BlockOwner` separation**: Trimmed replay windows produced by
  `extract_replay_window` consume `Arc<ChangesBlock>` by value via
  `ChangesBlock::into_unique_flushed_changes` and are owned as
  `BlockOwner::Window(Arc<Vec<Change>>)`, never as `ChangesBlock`, guaranteeing
  by type that a gutted block or partial replay window can never stay in
  `mem_parsed_kv`. Retained text (`BytesSlice`) and multi-element list
  (`ValueSlice`) payloads are detached from block-wide decode slabs.
- **Rollback & retirement latch (`change_store/mod.rs`, `rollback.rs`, `../oplog.rs`)**:
  `OpLog::begin_import_rollback_with_version` panics on nested scopes and arms
  `ChangeStoreInner::active_rollback`, which `flush_dirty_inner` asserts is
  false so rollback blocks cannot leak into `external_kv`. `retired` is checked
  on flush, `contains_encoded_block`, and range loads.
- **`SpanContainers` invalidation**: Stores a `ReadCursor` (not `ReadRevision`)
  and is invalidated on KV key overlap, revision gap, `rollback_arena`,
  `retire`, `flush_and_compact_cache`, and `evict_flushed_cached_blocks`.
- **`may_have_unparsed_bodies` conservativeness**: Only a full `visit_all_changes`
  pass that populates `mem_parsed_kv` clears `may_have_unparsed_bodies`.
  Streaming walks (`visit_history_blocks` / `visit_all_changes_cold`) leave it
  true because temporary parsed bodies are not tracked by `rollback_arena`.
- **`HistoryPackPolicy` (`../oplog.rs`)**: Packs local edits only **after**
  inserting into the DAG (and never while `has_import_rollback()` or
  `dag.has_pending_txn()` is active). `reset_to_empty_for_failed_snapshot_import`
  must call `pack_policy.reset_for_empty_doc()` so counters do not leak across a
  failed snapshot import.
- **`EncodedBlock` wire layout (`block_encode.rs`)**: Do not reorder fields of
  `EncodedBlock`. The leading four `u32`s are read directly as LEB128 varints by
  `decode_block_range`, and `values` **must** remain the final field for
  in-place `encode_with_value_buffer`.

## Validation

- `cargo test -p loro-internal --lib change_store`
- `cargo test -p loro --test change_store_sparse_cache`
