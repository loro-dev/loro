---
"loro-crdt": patch
---

`VersionVector.encode()` now writes entries in ascending numeric peer ID order.
The same entries produce the same bytes after snapshot import or update replay.
Older encodings still decode, but re-encoding them may change their byte order.
