---
"loro.js": patch
---

`UndoManager` no longer merges two undo items when the wall clock moves backwards between them. Merging now requires the elapsed time to be within `0..mergeInterval`, as in the Rust implementation.
