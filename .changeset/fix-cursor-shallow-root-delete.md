---
"loro-crdt": patch
---

`getCursorPos` no longer panics on a document imported from a shallow snapshot when the cursor's character was deleted by the op at the shallow root. It now returns the history-cleared error, as it already did for characters deleted by earlier ops.
