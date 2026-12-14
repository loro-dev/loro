---
"loro-crdt": patch
---

Unify the low-memory snapshot, text, history, and JSON read paths as the default build (removing the `low-memory` Cargo feature flag), and fix edge cases in reentrant JSON cache reads, `SharedKvStore` forwarding, cold-span streaming, failed `park()` eviction in the experimental Node pool, and `PackedText` unpacking on no-op unmarks and undo deletes.
