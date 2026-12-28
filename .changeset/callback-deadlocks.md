---
"loro-crdt": patch
---

Event callbacks of `import`, `checkout` and similar calls now run after the document is
released, and a delivery no longer waits for a callback on another thread. In Rust and the
native bindings, using the document in such a callback could hang forever, even on one
thread. `undo()` no longer fails when another thread commits at the same moment.
