---
"loro-crdt": patch
---

Fix UndoManager errors when undoing or redoing the removal of a movable-list child that contains marked text (#1394).

Keep concurrent text deletions when undoing typing in a deleted tree node (#1383).

Keep older edits in nested children undoable after repeated undo/redo of a parent deletion (#1396).
