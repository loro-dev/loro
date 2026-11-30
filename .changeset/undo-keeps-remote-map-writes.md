---
"loro-crdt": patch
---

`UndoManager` undo/redo now only reverts this peer's own edits that are still in effect. It no longer overwrites a map key (including tree node metadata) or a `LoroMovableList` value that another peer set after the local edit, also after several undos/redos in a row. Before, undoing a local `map.set("k", …)` after importing another peer's later write to `k` deleted or reverted that peer's value.

Undoing a map write (including tree node metadata) that won over a concurrent write by another peer now shows that peer's value, as if the undone write never happened, instead of the value before the edit. Redo puts the undone value back unless another peer wrote the key again after the undo.

The same holds for `LoroMovableList` values. When the losing map value is a child container, undo brings back a copy with its contents (a map key can only hold a child its own op created).
