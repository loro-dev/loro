---
"loro-crdt": patch
"loro.js": patch
---

Release unused history, snapshot buffers, undo provenance/remaps, and ephemeral state sooner. Prevent cycles when inserting detached containers, harden WASM JS/Proxy boundary reads and undo callback cleanup, and fix `PackedText` source compaction.

Notes on `EphemeralStore` and `Awareness` lifecycle:
- `EphemeralStoreWasm` now exposes `hasEntries()` (including deletion tombstones awaiting expiration), and `loro.js` aligns `isEmpty()` with `loro-crdt` to check live visible entries only.
- `Awareness` and `EphemeralStore` wrappers now own freeing their underlying `inner` handle and support `destroy()`, `free()`, and `[Symbol.dispose]()`; callers should dispose the wrapper rather than freeing `wrapper.inner` directly.
