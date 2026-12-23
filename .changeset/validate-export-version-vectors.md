---
"loro-crdt": patch
---

Reject invalid, freed or foreign `VersionVector` objects in update exports and `exportJsonUpdates` before committing pending edits. To transfer a vector between WASM instances, call `vector.encode()` and `VersionVector.decode(bytes)`.
