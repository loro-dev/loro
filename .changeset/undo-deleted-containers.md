---
"loro-crdt": patch
---

Fix UndoManager errors when undoing or redoing the removal of a movable-list child that contains marked text (#1394).

Keep concurrent text deletions when undoing typing in a deleted tree node (#1383).

Keep older edits in nested children undoable after repeated undo/redo of a parent deletion (#1396).

Keep the original and its undo-created copy distinct when a remote move brings a movable-list child back. Undoing another removal of that item no longer appends its text twice. Preserve collaborators' text styles when undo restores a tree node or mergeable child.
