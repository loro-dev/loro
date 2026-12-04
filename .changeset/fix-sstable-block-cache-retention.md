---
"loro-crdt": patch
---

Fix SSTable block-cache retention across snapshot exports, compactions, and disk spills (loro-dev/loro#1367). Decoded `Block`s no longer retain zero-copy `Bytes` slices of the parent SSTable buffer, and dropped SSTables evict their own cached block entries from `SharedBlockCache` instead of leaving stale blocks allocated until `reclaimMemory()`.
