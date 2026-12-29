---
"loro-crdt": patch
---

Fix `revertTo()` on trees writing about twice as many ops each time, once a node had been
created or deleted since the target version.

- `revertTo()` and `diff()` now compare the two versions of a tree directly. Nodes that existed
  only between them are left out, and each other node changes at most once. A deleted child that
  comes back with its parent, and that the target does not have, is still created and deleted.
- Deleting a subtree is reported and written as one deletion of its root.
- `revertTo()` restores the order of siblings that have the same fractional index.
