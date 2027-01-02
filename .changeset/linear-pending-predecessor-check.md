---
"loro-crdt": patch
---

Fix imports getting quadratically slower when changes of several interleaved
peers arrive out of order, for example all updates of one author before those of
another. Checking that a change includes its peer's previous change no longer
walks everything that is still waiting for a dependency.
