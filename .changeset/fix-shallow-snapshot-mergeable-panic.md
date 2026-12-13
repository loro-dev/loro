---
"loro-crdt": patch
---

Fix a panic when exporting a shallow snapshot at an earlier frontier via the forward-replay path if a mergeable container was created after that frontier under a post-root parent (such as a tree node created after the frontier) (#1361).
