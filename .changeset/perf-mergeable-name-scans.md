---
"loro-crdt": patch
---

Speed up edits and reads in documents with nested mergeable containers: the mergeable marker digest computes its CRC-32 from a lookup table, and mergeable container names are scanned byte by byte instead of char by char. Results and stored bytes are unchanged.
