---
"loro-crdt": patch
---

Fix `UndoManager` `undo()`/`redo()` throwing `ContainerDeleted` when the step removes a container from a `MovableList` and also writes back a text style inside it.
