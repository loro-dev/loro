---
"loro-crdt": patch
---

Reject malformed snapshot blocks, inconsistent container types and invalid version metadata before they can cause a panic on read or export. Stop cyclic history walks with an error. Reject empty operations and incorrect change lengths, and limit normal KV block decompression to the format's maximum size. Dropping a document after a lock was poisoned now skips the implicit commit to avoid a second panic.
