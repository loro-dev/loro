---
"loro-crdt": patch
"loro.js": patch
---

Release unused history, snapshot buffers and ephemeral state sooner. Prevent cycles when inserting detached containers and allow listeners to destroy their store during a notification. Fix retained WASM undo callbacks when metadata access throws.
