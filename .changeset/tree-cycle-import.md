---
"loro-crdt": patch
---

Reject a tree create or move that would form a cycle in the author's version of the tree. The import returns a decode error and rolls back before applying the update. Concurrent moves from different branches still use the existing tree merge rules.
