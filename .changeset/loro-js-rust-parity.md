---
"loro.js": minor
---

Bring `loro.js` into broad behavioral parity with `loro-rs` (`loro-crdt` 1.21.4): full Rust-parity `UndoManager` (ownership rules, Rule 3 losing concurrent writes, container/element remaps, dead-step skipping, exact `CounterSum` undo deltas, rich-text style recovery, multi-peer `MovableList` identity undo, `maxUndoBytes`/`usedBytes`), RFC 9535 `JSONPath` parser/evaluator and conservative NFA `subscribeJsonpath`, `EphemeralStore`/`Awareness` protocol and lifecycle parity, `importBatchDetailed`, `deleteRootContainer`, `toContainerTree`, shallow snapshot critical-root validation, mergeable containers, unknown containers, and codec/import validation.

Breaking changes, all to match `loro-crdt`:

**Types**

- `LoroTreeNode.children()`, `index()`, and `getLastMoveId()` can return `undefined`. `children()` of a leaf node now does, instead of `[]`.
- `ValueWithContainerID` is exported and used for `getDeepValueWithID()` / `getRangeDeepValueWithID()`, and `LoroList.toContainerTree()` narrows to `{ type: "List" }`.
- `getOpsInChange()` returns `unknown[]` instead of `JsonOp[]`, and the objects have a different structure: Rust's serialized ops, for example `{ container: { Root: { name, container_type } }, content: { List: { Insert: … } } }`. Use `exportJsonUpdates()` for `JsonOp`s.

**JSONPath**

- The syntax is strict RFC 9535. Names that start with a digit or contain `-` need quotes: `$.map.00000999`, `$.list.0`, and `$.a-b` now throw a `SyntaxError`. Write `$.map['00000999']`, `$.list[0]`, and `$['a-b']`.
- Queries do not read tree node data: `$.tree[0].meta.x` returns `[]`, and `$..x` throws if the document has a tree.

**Events and commits**

- `event.origin` is `""` instead of `undefined` when no origin was set, `"checkout"` for checkouts, and `"undo"` for a redo too (it was `"redo"`).
- `subscribePreCommit` callbacks run before `subscribeFirstCommitFromPeer` callbacks, so `changeMeta.length` does not count ops that the latter add.
- `opCount()`, `oplogVersion()`, and `oplogFrontiers()` include edits that are not committed yet.
- `travelChangeAncestors()` visits the newest change first instead of the oldest.
- `checkout()` to the current version of a detached document leaves it detached.
- Deleting a missing key of an `EphemeralStore` emits no event.

**Undo**

- `setPeerId()` clears the undo and redo stacks.
- `undo()` commits pending edits first, so it reverts them instead of the step before.
- `undo()` and `redo()` skip steps that other peers' edits left without effect and perform the next one that has an effect. Before, such a step returned `false` and stayed on top of the stack.
- `mergeInterval` counts from the first edit of a step. Before, it counted from the last one, so typing without a pause became a single step. With the default of 1000 ms, each step now covers about one second of typing. Set a longer `mergeInterval`, or use `groupStart()` and `groupEnd()`, for larger steps.
- `groupStart()` throws if a group is already open. Before, the call was accepted. Call `groupEnd()` first.

One difference from `loro-crdt` is intended. When you delete a child container while another peer writes into it, undoing the deletion restores the container with that peer's writes, at any depth. `loro-crdt` 1.21.4 restores it without them. `loro.js` 0.4.5 kept them if the container was in a `LoroMap` or `LoroList`, but not in a `LoroMovableList`, and it restored a `LoroTree` in a `LoroMap` or `LoroList` without any nodes. Writes that arrive only after the undo are not shown, as before.

**Containers and values**

- Editing a deleted child container throws.
- A deleted tree node's `parent()` returns a placeholder node instead of its old parent, and its `fractionalIndex()`, `index()`, and `children()` return `undefined`.
- With fractional indexes disabled, `fractionalIndex()` returns `"80"` instead of `undefined`, and `createNode(parent, index)` throws.
- A cursor on a `MovableList` item no longer resolves after the item has moved: `getCursorPos()` returns `undefined`.
- `NaN` and `Infinity` are accepted instead of throwing, and a JavaScript `Map` is stored as an object with its entries instead of `{}`.
- `mark()` and `convertPos()` accept a position inside a surrogate pair instead of throwing or returning `undefined`.
- Some error messages changed to Rust's text.
