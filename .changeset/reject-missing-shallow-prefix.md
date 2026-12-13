---
"loro-crdt": patch
---

Importing a shallow snapshot into a document missing the history it omits now throws an error instead of leaving the snapshot pending indefinitely (#1040). Sync the missing updates from a full-history peer and retry. Empty documents can still initialize directly from the snapshot.
