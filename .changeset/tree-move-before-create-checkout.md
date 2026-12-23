---
"loro-crdt": patch
---

Fix a panic in `checkout`, `diff` and `revert_to` on a tree history where a move comes before the create of its target. `import` accepts such history, but retreating the create hit an assertion with the doc locks held.
