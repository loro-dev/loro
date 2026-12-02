---
"loro-crdt": patch
---

`UndoManager` now removes an undo/redo step from its stack as soon as remote changes leave it with nothing to undo, instead of keeping it until `undo()` consumed it and returned `false`.

A step is removed when, for example, collaborators deleted all the text it inserted, another peer's write won every map key it set, or the tree node or movable-list element it moved was deleted or moved again by another peer. A step that still has some effect stays and undoes what is left.

What changes for callers:

- `canUndo()` / `canRedo()` become `false` when the only remaining steps have no effect, so an undo button is not left enabled for a keypress that does nothing.
- `undo()` / `redo()` now undo the previous step that still has an effect, where they used to consume the dead step and return `false`. Each call still performs one step.
- `onPop` is **not** called for a step removed this way (the user did not pop it); its metadata from `onPush` is discarded with it. `onPush` is unaffected.
- Local edits the manager does not record (excluded origins, edits while paused) count like remote changes here.

Steps are checked when the change is imported, after `resume()` catches up, and when a step becomes the top of its stack. Steps Loro cannot check cheaply (text style marks, some mixed or very large steps) behave as before: `undo()` consumes them and returns `false`.

Limits, so that an import stays cheap and no history is lost:

- One import checks at most 16 steps and 64 KiB of recorded steps, for all undo managers of the document together. If it left more steps without effect, each following import that changes something visible checks as many again (an import with no visible change does not), and the next `undo()` / `redo()` / `resume()` finishes for its manager before it picks its step. Until then `canUndo()` can still be `true` with only such steps left; that `undo()` then returns `false` and `canUndo()` turns `false`.
- A step inside a container that is only hidden is kept, because the container can come back with the same id: below a deleted tree node or movable-list element (a concurrent move revives it), or below a mergeable map whose key was deleted and ensured again. Undoing it while the container is away returns `false`, as before.
- Nothing is removed while the document is detached (checked out, or in detached editing mode), also not by local edits the manager does not record. It happens once the document is attached again.
