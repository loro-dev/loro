---
"loro-crdt": patch
---

Fix undo/redo of a tree deletion damaging the revived nodes' data: lists in a descendant's metadata were appended again on every undo (2 entries became 4, then 8) and regular child containers came back under new container ids; the metadata of a leaf opened from a snapshot was cleared. The ops were synced to other peers. A subtree now comes back with one move op, as it is, with whatever other peers wrote inside it while it was deleted; and redoing a deletion leaves the node alone when another peer has moved it since. Undo and redo of tree deletions also no longer check the document out, so the first undo and redo after opening a long history no longer take time that grows with it (loro-dev/loro#1361).
