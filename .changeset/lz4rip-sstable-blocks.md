---
"loro-crdt": patch
---

Compress snapshot SSTable blocks with lz4rip's Ratio profile instead of lz4_flex. The LZ4 frame format does not change, so older versions read new snapshots and new versions read old ones. On four test documents, snapshots are 1.5-4.5% smaller on three and 0.7% larger on one, and reading a document after import is 0.6-10% faster.
