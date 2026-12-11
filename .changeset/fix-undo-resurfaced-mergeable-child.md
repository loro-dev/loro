---
"loro-crdt": patch
---

Fix `UndoManager` losing content, or throwing `ContainersNotFound`, when undoing a step that re-ensured a hidden mergeable container and deleted a child container of it. The child's content (for example its own mergeable children) is now restored before the container is hidden again, so it comes back when the container resurfaces.
