# Temporary Checkouts And Other Threads

Verified against code 2026-12-29.

`diff`, `revert_to`, undo without a record, `fork_at`, `export(snapshot_at)`, state-only
exports and shallow snapshots that cannot replay forward check the state out at another
version, read it and check it out back. The import of a shallow snapshot without the latest
state starts at the shallow root and replays. They hold the transaction lock, so nobody writes.
But they release the `DocState` lock in between, and readers take only that one. A reader
on another thread silently got the content of the other version, and `fork()` copied it.
`is_detached()` was true for a moment, so edits failed with `EditWhenDetached`.

## The view gate

`LoroDoc::hide_checkouts` closes the document's `ViewGate` (`lock.rs`) until its guard is
dropped. While it is closed, a thread other than the owner that gets the `OpLog` or
`DocState` lock gives it back and waits for the gate. `is_detached()` returns the value from
before. A new temporary checkout must:

- call it inside a barrier, without holding the `OpLog` or `DocState` lock;
- restore the state and the detached flag before the guard is dropped, also on errors
  (declare the guard before a restoring guard, so it is dropped after it, or use
  `TemporaryCheckout` of `encoding/shallow_snapshot.rs`);
- run no user code while it holds the guard.

A checkout that the caller asked for is not hidden.

## Why it cannot deadlock

- The gate is closed under both locks. So no other thread holds one of them then, and
  none gets one until the gate opens.
- A thread waits before it has the lock it asked for. By the lock order it can hold only the
  transaction lock (which the owner has) or, for `DocState`, the `OpLog` lock (which nobody
  else has while the gate is closed). It may also hold a lock outside the order, so the owner
  must not take one that is held during a read, such as an undo manager's.
- `let_waiters_first`: the threads that waited get their lock before the gate closes again.
  Without it, `diff()` in a loop keeps readers waiting.

`lock.rs` also uses plain std atomics for the owner and the epoch: they change only under
both locks, and loom would explore every load otherwise.

## What this does not cover

- The steps of an undo, `revert_to` or `apply_diff` are visible one by one to readers.
- `is_detached()` can be true while another thread runs `import_batch`.
- Reading two things is two calls. Another thread can edit in between.

## Tests

`crates/loro/tests/temporary_checkout.rs`, and
`a_reader_does_not_see_a_temporary_checkout` in `multi_thread_test.rs` (loom).
