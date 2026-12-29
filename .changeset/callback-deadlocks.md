---
"loro-crdt": patch
---

Fix deadlocks when callbacks use the document, and undo racing with other threads (Rust and
the native bindings; JavaScript runs on one thread).

- Callbacks of `import`, `checkout`, `undo` and `redo` run after the document is released. Using
  the document in one could hang forever, even on one thread.
- A delivery no longer waits for a callback on another thread, and events arrive in the order of
  the changes. `commit()` can return before its event is delivered if another thread is in a
  callback of the document. The event goes to those who were subscribed when it returned.
- `undo()` no longer fails when another thread commits or changes the peer id at the same moment.
- Text or list edits that a subscriber makes in reply to an undo or redo no longer make later
  undos and redos change the wrong positions.
- A callback that panics during an undo no longer loses the redo step.
- Commits made while another thread runs `diff()` no longer lose their events, and no longer wait
  for seconds if that thread calls it in a loop.
- `pause()`, grouping and the other undo settings apply to exactly the edits made before or after
  them, also with several threads.
- `set_peer_id()` commits pending edits first. What a subscriber writes in reply to that commit
  keeps the old peer id.
