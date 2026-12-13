---
"loro-crdt": patch
---

Fix `ChangeStore::insert_change_inner` panicking with `"counter should be continuous"` when committing or importing changes for a peer that has an older block cached in `mem_parsed_kv` while newer blocks remain cold in `external_kv` (#1382).
