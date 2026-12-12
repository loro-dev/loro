---
"loro-crdt": patch
---

Fix undo, redo and revert when one map edit hides a mergeable child and restores another. The restored child could lose its contents or an edit could fail with a deleted-container error (#1361).
