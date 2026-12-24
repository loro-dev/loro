---
"loro-crdt": patch
---

Importing an update that creates a cycle in container parent links now returns a decode error and leaves the document usable, including after reopening a snapshot or forking a document (#1446). Rejected updates preserve existing container paths. Children created by pending updates become accessible once their dependencies arrive.
