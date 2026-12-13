---
"loro-crdt": patch
---

`deleteRootContainer` now also works on a root container that is already
unreachable, such as a mergeable root whose owning tree node was deleted, and
deletes the visible content of every container nested in it (child containers,
tree node metadata and mergeable children, also a mergeable child whose map key
was later overwritten or deleted). The deletions are ordinary ops; hiding the
root stays local to the document. It does not erase everything: history keeps
the original ops, the old child container of an overwritten normal map value is
not reached, and a text keeps the style anchors later edits need, with the
values of marks whose style expands both ways (`expand: "both"`). A purge that
fails changes nothing.

Snapshots keep the state of a deleted root text that still holds style anchors,
so a replica made from the snapshot can import later edits to that text. They
used to drop it, and the import failed with "text diff retains 1 items but
state only has 0". Such a root is now exported as an empty root.
