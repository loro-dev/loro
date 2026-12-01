---
"loro-crdt": patch
---

`UndoManager` now applies its collaboration rule in one place for every container kind: undo/redo only reverts an op of this peer that is still in effect, and a value an undo restored keeps the writer of the op it restores.

- Tree: undo/redo leaves a node alone when another peer's move or deletion of it is in effect. Before, only a redo that deleted a node was held back; an undo could move a node back from where a collaborator had put it, or revive a node a collaborator had deleted. A place an undo restored for a collaborator stays theirs: undoing an earlier move or the node's creation no longer takes the node away from it.
- MovableList: when undo removes your winning `set` and a collaborator's concurrent `set` holds a child container, that container's content comes back (as a new container with the same content, like for Map), instead of the older value.
- Undo no longer follows a stale "recreated copy" mapping when the original container or list element came back without an import event naming it (for example a list inside a tree node that was deleted locally while a collaborator moved the element).
- Imports no longer scan the undo manager's recreated-id tables, and an undo step no longer copies them.
- An older edit inside a container that undo had recreated (after its list element or map key was deleted) is now undone in the right place when collaborators edited the container since, before or after it was recreated. Before, the undo could remove a collaborator's text or list item instead of yours, or do nothing.
- Undo after a reconnect: changes imported while the document was detached (`detach()` or a checkout, with the undo manager paused) are taken into account when an earlier step is undone. Before, positions were not adjusted for them, so the undo could delete a collaborator's insertion.
- Undo in detached editing mode no longer leaves the document marked as attached.
