---
"loro-crdt": patch
---

Fix an O(N) per-round DAG walk regression in `_find_meet_and_mode` during concurrent bidirectional syncs by terminating the walk as soon as either side has no remaining entries in the queue.
