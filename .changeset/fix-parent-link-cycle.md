---
"loro-crdt": patch
---

Reject malformed updates that introduce container parent-link cycles during import decoding and preflight instead of panicking in `SharedArena::depth_step` and poisoning the document lock (#1446).
