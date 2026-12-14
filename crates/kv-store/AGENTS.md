# KV Store Guidelines

`crates/kv-store` (`loro-kv-store`) provides Loro's SSTable-backed `MemKvStore`
and `FileKvStore`, snapshot paging (`SnapshotSource` / `SnapshotSlice`),
shared block caching, and LZ4 block compression.

## Critical Rules

Read [context/kv-store-invariants.md](../../context/kv-store-invariants.md)
before changing `MemKvStore`, `SsTable`, `SnapshotSlice`, `SharedBlockCache`,
or `ReadRevision`/`ReadCursor`.

- **`SnapshotSource` & `SnapshotWriter` run under locks**: implementations must
  be synchronous, non-reentrant, and never invoke user callbacks or mutate
  published bytes.
- **Explicit block/iterator states**: preserve `BlockBuilderState`,
  `BlockKeyRange`, `SsTableIterState`, and `PeekEnds` invariants; never pass
  `SmallBlocks::VerifiedLive` for external/imported tables.
- **Single-lock `SharedBlockCache` & compaction**: keep cache delegation under
  one `RwLock<SharedCacheState>`, flush `mem_table` before pushing imported
  tables, and keep external (paged) tables at any index out of compaction while
  preserving paged export/checkpoint paths.
- **Checkpoints use `ReadCursor`**: never retain `ReadRevision` across reads;
  use `seal_buffer()` / `seal_to_paged(writer)` for sealing and `self.data_len()`
  for segmented builder offsets.

## Validation

- `cargo test -p loro-kv-store`
