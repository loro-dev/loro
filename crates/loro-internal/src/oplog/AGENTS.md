# OpLog & ChangeStore Guidelines

This directory owns Loro's operation log (`../oplog.rs`), DAG (`loro_dag.rs`),
pending changes (`pending_changes.rs`), known-history validation
(`known_history.rs`), and `change_store/` (`mod.rs`, `block.rs`,
`replay_cache.rs`, `span_containers.rs`, `rollback.rs`, `block_encode.rs`,
`block_meta_encode.rs`).

## Critical Rules

Read [context/change-store-invariants.md](../../../../context/change-store-invariants.md)
before changing `ChangeStore`, `ReplayCache`, `SpanContainers`, or
`HistoryPackPolicy`.

- **Strict lock order**: `root_history_names` -> `external_kv` -> `inner` ->
  `external_vv` -> `arena` (`parse_failures` is a leaf). Visitor callbacks run
  under `external_kv` + `inner` and must never re-enter `ChangeStore`.
- **Sparse cache & ownership**: `mem_parsed_kv` is a sparse cache shadowing
  `external_kv`; `push_change` validates before dirtying; trimmed replay windows
  consume `Arc<ChangesBlock>` by value into `BlockOwner::Window`.
- **Verification & rollback**: `BodyVerificationState` tracks the verified
  `ArenaExtent` across both eager and cold full walks (`rollback_arena_in`
  resets it if the checkpoint does not keep that extent). `active_rollback`
  forbids flushing to `external_kv` during rollback scopes.
- **Wire layout**: do not reorder `EncodedBlock` fields in `block_encode.rs`.

## Validation

- `cargo test -p loro-internal --lib change_store`
- `cargo test -p loro --test change_store_sparse_cache`
