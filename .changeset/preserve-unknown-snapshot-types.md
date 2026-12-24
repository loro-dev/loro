---
"loro-crdt": patch
---

Fix snapshots that failed to reopen after importing unknown container types
16–127. Updates with type codes 128–255 now return an error on import because
the snapshot format reserves the high bit for root IDs (#1445).
