---
"loro-crdt": patch
---

Support safely importing shallow snapshots rooted at a multi-head critical version (Phase 1), while keeping all formal exports (`Snapshot`, `ShallowSnapshot`, `StateOnly`) single-head or empty for backward compatibility with older clients.
