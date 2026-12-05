---
"loro-crdt": patch
---

`UndoManager.resume()` no longer reads the ops of an open transaction as changes that reached the state without an event. Ops written while paused and committed after `resume()` were composed onto the stacks once as missed and once as the commit's own step, so a later undo reverted the wrong positions (typing `X` then `Z` into `hello` and undoing gave `XZello`), and every `resume()` with pending ops read history.
