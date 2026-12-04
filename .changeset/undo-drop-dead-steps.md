---
"loro-crdt": patch
---

`UndoManager.undo()` / `redo()` now skip steps that would change nothing and perform the first step that has an effect.

A step changes nothing when, for example, collaborators deleted all the text it inserted, another peer's write won every map key it set, or the tree node or movable-list element it moved was deleted or moved again by another peer. Before, such a step was consumed by a call that returned `false`, and the user had to press undo again. A step that still has some effect is performed and undoes what is left.

What changes for callers:

- One `undo()` / `redo()` call can remove more than one step from its stack: the steps it skips and the one it performs.
- `onPop` is called only for the step that is performed, not for skipped steps; the metadata `onPush` stored for a skipped step is discarded.
- `undo()` / `redo()` return `false` when only such steps were left (the stack is empty afterwards), when the stack was empty, or when the step performed is one Loro cannot check in advance and it wrote nothing.

What does not change:

- Nothing happens when changes are imported. `canUndo()` / `canRedo()` report whether any step is on the stack; the steps may all be without effect, in which case the next call returns `false`.
- Steps Loro cannot check in advance are never skipped: text style marks, a text with inserted and deleted text in one step, steps that delete a child container, steps in a container that is only hidden and can come back (below a deleted tree node or movable-list element, or a mergeable map whose key was deleted), very large steps, and every step while the document is detached. They are performed one per call, as before.
