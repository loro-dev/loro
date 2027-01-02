---
"loro-crdt": patch
---

Fix a panic on importing a change that depends on the greatest op counter
(2147483647) of a peer. The dependency counts as missing and the change waits.
