---
"loro-crdt": patch
---

Fix `toJSON()` on individual small containers taking time proportional to the whole document once encoded state exceeds 1 MiB (#1434), and prevent read-only handler queries such as `LoroTree.getNodes()` from marking flushed containers dirty.
