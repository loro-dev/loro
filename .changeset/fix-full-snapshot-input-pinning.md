---
"loro-crdt": patch
---

Release large snapshot input buffers when only `OpLog` or only `DocState` compacts/rewrites its base SSTable by copying much smaller sibling or shallow-root sections (`>= 8x` size skew with larger section `>= 4 KiB`) out of shared `Bytes` inputs on import, and decode borrowed `&[u8]` snapshot imports per-section without cross-section pinning.
