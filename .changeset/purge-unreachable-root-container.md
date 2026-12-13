---
"loro-crdt": patch
---

`deleteRootContainer` now empties a root container that is already unreachable,
such as a mergeable root whose owning tree node was deleted, together with every
container nested in it (child containers, tree node metadata and mergeable
children, also a mergeable child whose map key was later overwritten or deleted).
Their content no longer stays in the document state, in state-only exports, or
in shallow snapshots exported at a frontier after the purge. The old child
container of a normal (non-mergeable) map value that was overwritten is not
reached, and a root or mergeable text keeps the value of a mark whose style
expands both ways (`expand: "both"`) in snapshots, since such a mark still
applies to text inserted at its place. A purge that fails changes nothing.

Snapshots keep the state of a deleted root text that still holds style anchors
(for example of a mark with `expand: "both"`), so a replica made from the
snapshot can import later edits to that text. They used to drop it, and the
import failed with "text diff retains 1 items but state only has 0".
