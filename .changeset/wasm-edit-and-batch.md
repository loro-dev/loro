---
"loro-crdt": patch
---

Speed up plain text edits, encoding local updates and importing batches from many peers. Preserve the binary format, synchronous local update notifications and per-blob import results.

Reduce temporary allocations for `LoroText.update()` by diffing only the changed region of a string.
