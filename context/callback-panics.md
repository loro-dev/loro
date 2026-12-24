# User Callbacks That Panic

Verified against code 2026-12-24.

Subscribers, pre-commit callbacks, and local-update callbacks are user code. A
panic in one of them reaches the caller of the Loro method that ran it. It must
not break the document. That means it must not poison a doc lock, lose another
subscriber's event or a commit's local update, or hang another thread. This only
applies where panics unwind. Under `panic = "abort"` (WASM) nothing is caught.

## Where each guard is

- `SubscriberSet::retain` (`utils/subscription.rs`) checks an emitter's
  subscribers out and leaves a thread-id marker in their place. It runs every
  callback under `DeferredPanic`, puts the subscribers back, and only then raises
  the first panic again. Before this, the subscribers were dropped with the
  marker left behind. Later emits on the same thread then queued their events
  forever, and emits on other threads slept in the `retain` loop forever.
- `DeferredPanic` runs steps that must all happen even if one panics, and raises
  the first panic at the end. It is used by `SubscriberSetWithQueue::emit`
  (queued payloads), `Observer::emit` (container-level sets, the root set, and
  queued events), `LoroDoc::emit_events`, and the commit's `on_commit`
  (`txn.rs:txn_with_origin`). There the events are already taken out of the
  state, and the local update is what apps send to their peers.
- Pre-commit callbacks run in `Transaction::_commit` while `commit_internal`
  holds the txn lock, the change is applied to the state, and the op log holds
  it as uncommitted. `_commit` catches the panic and finishes the commit as if the
  callback had returned. Then `Transaction::commit` raises it at its end,
  `commit_internal` raises it after it has released the txn guard, and `Drop`
  raises it only if the thread is not already unwinding.
- `LoroDoc::with_barrier` runs its closure under `catch_unwind`, releases the txn
  guard, renews the txn, and raises the panic again. Import events are emitted
  inside the barrier, so a subscriber that panicked during `import` used to
  poison the txn lock.

## Nested document events

`Observer::emit` in `src/subscription.rs` finishes delivery to containers and
then to the root before starting the next event on this document and thread.
If a text callback writes a receipt to a map, that receipt goes behind any
events already queued. Checking just the subscribers targeted by the receipt
let it reach the root first. That reversed the counters seen by
`UndoManagerInner::record_checkpoint_at` and could leave older undo steps
unreachable. A nested emit could also keep retrying a queued text event
while the callback that would unblock it was still on the stack.

The queue lock is released before calling subscribers. Each emitting thread
drains its own queue in order and removes its entry before `DeferredPanic`
raises the first panic. Another document on the same thread and disjoint
callbacks on other threads can still run synchronously.

`UndoManager` is a root subscriber. Wait for the outer call to return before
using the new history. A `pause()` / `resume()` pair or a group opened
and closed entirely inside a callback ends before queued events reach the
manager. Keep the pause or group active through their delivery. To omit just
a receipt from the undo stack, give it an excluded origin.

## Why pre-commit callbacks stay under the txn lock

The txn lock is what keeps other threads from starting a transaction or
committing while a commit is half done: the state is in txn mode and
`OpLog::uncommitted_change` is set. Releasing it around the callback would need
another "commit in progress" guard with the same effect. It would also let the
callback re-enter the doc in the middle of the commit.

## What this does not cover

A panic inside Loro (a bug) while it holds the op log or state lock still
poisons that lock, and `LoroMutex` turns every later lock into a panic.
`with_barrier` keeps the txn lock clean and re-raises the original panic, not the
poisoned-lock panic of its cleanup.

On the last user handle, `LoroDoc::drop` skips the implicit commit if any of
`txn`, `oplog`, `state`, `diff_calculator` or `memory_budget` is poisoned.
Checking all five before the commit also covers cleanup work that a simple
pending edit may never reach. The nonblocking `is_poisoned` check leaves the
lock poisoned. It prevents a second panic during unwinding and does not make
the document usable again. The normal handle release still runs.

## Tests

`loro::test::dropping_a_doc_with_a_poisoned_lock_does_not_panic` exercises
each of the five locks with a pending edit, both on ordinary drop and during
unwinding. The pre-commit counter must stay at zero in all ten cases.

`crates/loro/tests/callback_panic.rs`: a panicking pre-commit callback, root
subscriber, and local-update subscriber, and a subscriber that panics during
`import`. On the previous code the pre-commit and import cases poisoned the txn
lock and aborted the test process when the doc was dropped. The subscriber case
lost events and hung the other thread.

`subscription::test::nested_commits_to_same_and_different_containers_keep_event_order`
checks that delivery completes and the root sees a continuous version sequence.
`queued_receipts_keep_their_undo_boundaries` in
`crates/loro/tests/contracts/events_subscriptions.rs` covers nested imports,
excluded origins, a paused manager and the remote prefix after undo and redo.
