---
"loro-crdt": patch
---

Fix undo and redo after nested commits in synchronous Rust and native callbacks. Public subscribers receive nested events in order. Subscriptions are checked when each event is delivered.

For local edits, the undo listener (`onPush` in JavaScript, registered with `set_on_push` in Rust) now runs before container and document subscriptions, even if you subscribed first. If you save a selection in undo metadata, capture it in the editor before committing. A cache updated by a subscription still holds the previous selection. Pause recording or set up excluded origins before committing to skip an edit.

In Rust and native bindings, writes inside undo hooks count as new edits even when the hook leaves them uncommitted. To keep redo history, set an excluded origin and commit these writes inside the hook. Otherwise the next user edit can join the same transaction and be excluded too. After writing, let the hook return before operating any undo manager on the document.
