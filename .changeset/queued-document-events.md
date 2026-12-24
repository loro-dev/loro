---
"loro-crdt": patch
---

Deliver nested document events in order when a subscriber edits a different container. This keeps undo and redo steps usable after nested commits and prevents a callback from stalling while it waits for its own queued change.
