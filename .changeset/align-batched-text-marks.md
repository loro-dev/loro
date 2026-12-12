---
"loro-crdt": patch
---

Keep `applyDelta` style changes in sync when a selection starts or ends inside an emoji. The stored change and the event both cover the complete character, matching `mark` and `unmark` (#1370).
