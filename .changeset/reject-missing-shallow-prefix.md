---
"loro-crdt": patch
---

Shallow snapshot imports now reject missing history instead of leaving operations pending indefinitely (#1040). A batch can supply the missing history in any order. If the receiving document has trimmed a required dependency, the entire shallow snapshot is rejected. Fresh documents can still initialize directly from a snapshot.
