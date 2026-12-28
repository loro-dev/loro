---
"loro-crdt": patch
---

Fix deadlocks when callbacks use the document, and undo racing with other threads (Rust and
the native bindings; JavaScript runs on one thread).

- Callbacks of `import`, `checkout`, `undo` and `redo` run after the document is released. Using
  the document in one could hang forever, even on one thread.
- A delivery no longer waits for a callback on another thread, and events arrive in the order of
  the changes. `commit()` can return before its event is delivered if another thread is in a
  callback of the document.
- `undo()` no longer fails when another thread commits or changes the peer id at the same moment.
- A callback that panics during an undo no longer loses the redo step.
- Commits made while another thread runs `diff()` no longer lose their events.
- A commit made in the event callback of an undo is a separate undo step.
