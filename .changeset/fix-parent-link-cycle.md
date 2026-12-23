---
"loro-crdt": patch
---

Importing an update that creates a cycle in container parent links now returns a decode error and leaves the document usable (#1446). Rejected updates preserve existing container paths. Children created by pending updates become accessible once their dependencies arrive.
