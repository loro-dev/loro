---
"loro-crdt": patch
---

`getCursorPos` on a document imported from a shallow snapshot no longer returns the history-cleared error for characters deleted after the shallow root when the root falls inside a multi-character delete op. Only characters deleted at or before the root still report it.
