---
"loro-crdt": patch
---

Fix undo and redo after nested commits from synchronous Rust and native subscription callbacks. Undo managers record commits before public callbacks run. Nested notifications now reach public subscribers in order, including across containers. Subscribers are selected when each queued event is delivered.
