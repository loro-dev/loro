---
"loro-crdt": patch
---

Fix `getByPath` returning `undefined` for a tree root addressed by its index, such as `"tree/0"`. It now returns the root node's metadata map, as `"tree/0/0"` does for a child.
