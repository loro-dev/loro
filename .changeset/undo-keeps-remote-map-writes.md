---
"loro-crdt": patch
---

`UndoManager` undo/redo now only reverts this peer's own edits that are still in effect. It no longer overwrites a map key (including tree node metadata) or a `LoroMovableList` value that another peer set after the local edit, also after several undos/redos in a row. Before, undoing a local `map.set("k", …)` after importing another peer's later write to `k` deleted or reverted that peer's value.
