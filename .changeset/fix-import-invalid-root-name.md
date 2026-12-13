---
"loro-crdt": patch
---

Reject invalid root container names (empty, containing `/`, or containing NUL) with `DecodeError` during binary and JSON import instead of panicking, avoid calling `ContainerID::new_root` on decoded container IDs inside the import fast path, and guard `LoroDoc::drop` against poisoned locks so unwinding never double-panics.
