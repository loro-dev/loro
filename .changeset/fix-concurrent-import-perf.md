---
"loro-crdt": patch
---

Fix two concurrent text import performance issues:
- Cache verified cold-block headers inside a scoped `ChangeHeaderReader` during `try_latest_critical_version_below_meet`, eliminating the O(N²) cold-block re-parse/re-verify regression after `fork()` and `detach()`/`attach()` (#1437).
- Retain a bounded, memory-budget-tracked `ConcurrentImportCache` on `DiffCalculator` across consecutive concurrent text imports when no critical version separates them, keeping per-import cost O(log N) instead of growing linearly with edits since the last full sync, and clearing it automatically once peers sync or on rollback/memory reclamation (#1430).
