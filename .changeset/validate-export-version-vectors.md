---
"loro-crdt": patch
---

Reject invalid, freed or foreign `VersionVector` objects in update exports and `exportJsonUpdates` before committing pending edits. Subclasses and transparent proxies, including Vue reactive references, remain supported. Use the original vector if a proxy hides its own properties or wraps a frozen object. To transfer a vector between WASM instances, call `vector.encode()` and `VersionVector.decode(bytes)`.
