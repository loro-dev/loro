---
"loro-crdt": patch
---

Stop small lazily loaded containers and change blocks from keeping a whole decoded 4 KiB KV block in memory. A value of at most 3 KiB that a document keeps (a loaded container, or a parsed change block) is now copied out of its block, so the block is freed when the block cache evicts it. Reading 75 small containers from 75 different blocks kept 394 KB before and 103 KB after; temporary reads and `load_all` stay zero-copy.
