---
"loro.js": minor
---

Bring `loro.js` into broad behavioral parity with `loro-rs` (`loro-crdt` 1.21.3): full Rust-parity `UndoManager` (ownership rules, Rule 3 losing concurrent writes, container/element remaps, dead-step skipping, exact `CounterSum` undo deltas, rich-text style recovery, multi-peer `MovableList` identity undo, `maxUndoBytes`/`usedBytes`), RFC 9535 `JSONPath` parser/evaluator and conservative NFA `subscribeJsonpath`, `EphemeralStore`/`Awareness` protocol and lifecycle parity, `importBatchDetailed`, `deleteRootContainer`, `toContainerTree`, shallow snapshot critical-root validation, mergeable containers, unknown containers, and codec/import validation.

Breaking strict-TypeScript parity note: to match `loro-crdt` WASM, `LoroTreeNode.children()`, `index()`, and `getLastMoveId()` can now return `undefined`. `ValueWithContainerID` is now exported and used for `getDeepValueWithID()` / `getRangeDeepValueWithID()`, and `LoroList.toContainerTree()` narrows to `{ type: "List" }`.
