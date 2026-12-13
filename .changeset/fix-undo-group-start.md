---
"loro.js": patch
---

`UndoManager.groupStart()` now always opens a new undo item. Previously the first commit of a group could merge into the undo item before the group, so `undo()` after the group also reverted earlier edits. This matches the Rust implementation.
