---
"loro-crdt": patch
---

`forkAt` accepts frontiers where one id is an ancestor of another again (#1426). Since 1.21.0 it failed with `DecodeDataCorruptionError` when the ancestor was not the last op of its peer. Rust `snapshot_at` and state-only exports at such frontiers can be imported again. Shallow exports accept a retained root id alongside its descendant.
