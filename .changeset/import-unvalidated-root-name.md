---
"loro-crdt": patch
---

`import` no longer panics on an update that writes to a new root map whose name contains `/` or `\0`, is empty, or uses the reserved mergeable prefix. It now imports it like any other root.
