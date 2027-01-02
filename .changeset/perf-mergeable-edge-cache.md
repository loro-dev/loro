---
"loro-crdt": patch
---

Speed up local edits below nested mergeable containers: each mergeable container's edge to its parent map is worked out once and cached, instead of parsing the container ID and computing the marker digest at every level for every op.
