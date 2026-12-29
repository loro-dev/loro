# User Callbacks: Panics And Deadlocks

Verified against code 2026-12-29.

Subscribers, pre-commit callbacks, and local-update callbacks are user code. A
panic in one of them reaches the caller of the Loro method that ran it. It must
not break the document. That means it must not poison a doc lock, lose another
subscriber's event or a commit's local update, or hang another thread. This only
applies where panics unwind. Under `panic = "abort"` (WASM) nothing is caught.

## Where each guard is

- `SubscriberSet::retain` (`utils/subscription.rs`) calls a snapshot of the subscribers
  under `DeferredPanic` and raises the first panic after it has ended the delivery
  (`emitting`). An entry left there would make later emits on this thread queue forever.
- `DeferredPanic` runs steps that must all happen even if one panics, and raises
  the first panic at the end. It is used by `SubscriberSetWithQueue::emit`
  (queued payloads), `Observer::emit_all` (container-level sets, the root set, and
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
  guard, renews the txn, and raises the panic again.

## Which locks a callback runs under

A callback may use its document, and other threads may be in callbacks at the same time.
Four rules keep that from deadlocking:

1. **A delivery never waits for another thread's delivery.** `SubscriberSet::retain` used
   to check the subscribers out and make other threads sleep until they were back. The
   waiting thread could hold what the running callback needed: the transaction lock (an
   import), the undo gate, or a delivery on another document. Recursive payloads are
   queued per thread.
2. **Event, local-update and peer-id callbacks run without the transaction lock.** Inside
   `with_barrier`, `checkout` and `BatchImportGuard::finish`, `emit_events` only stores
   the events (`deferred_notifications`). They are delivered once the transaction is
   renewed and the lock released. A new operation that holds the lock and can record events
   must do the same.
3. **No user code runs under the undo gate or an undo manager's lock.** What updates the
   stacks is separate from what calls the application: a manager's callback
   (`subscribe_manager`, `ManagerCallback`) records the step and returns the `on_push`
   call as a `HookCall`. `LoroDoc::lock_exclusive` commits the pending edits before it
   takes the gate. A commit made under the gate updates the managers at once, and
   `held_deliveries` keeps the hooks and the public event until `Exclusive` releases the
   gate, also after an error. By then the stacks are complete, so a callback that panics
   cannot leave them behind the document. An item is pushed with empty metadata and
   `on_push` fills it in (`push_meta`), found by the start of its span. Counters start
   again for a new peer, so `peer_changes` tells its items from those of the old one.
4. **Events have two orders** (`undo/delivery.rs`). `DocState::take_events_to_deliver`
   gives each event a turn in both under the state lock.
   - `UndoOrder`, for the undo managers. Updating them runs no user code, so a thread waits
     for the turns before its own, and the stacks are up to date when `commit()` returns.
     A peer change has a turn here too. Between taking a turn and delivering it, a thread
     must take no lock it could wait for and run no user code. That is why a barrier renews
     the transaction with the lock it already has.
   - `PublicOrder`, for the public subscribers. Nobody waits for them: a thread that is not
     next leaves its event, with the subscribers of that moment, for the thread that is
     delivering. So whoever unsubscribes after `commit()` still gets the event, and whoever
     subscribes after it does not. If more than `MAX_LEFT` events
     are left, the threads that add to them pause (at most `MAX_PAUSE` each) and take over
     the delivery, so one thread is not stuck with the events of the others. The
     callback may wait for a lock which a pausing thread holds, so while one callback runs,
     each pause that timed out halves the next one, down to `MIN_PAUSE` times the number of
     pausing threads. It never becomes zero: the callback may also just be slow, and without
     pauses the backlog has no limit.

   Use `take_events` for events that are dropped or returned; a turn that nobody delivers
   holds the others up.

Every call on the manager that reads or changes its history (`undo`, `can_undo`, `pause`,
`group_start`, `clear`, ..) first waits for the stack updates of other threads
(`Observer::settle_undo`), so it acts on exactly the edits applied before it. An undo that
ran while another thread's commit was applied but not recorded failed with `OutOfBound` or
`UndoInvalidIdSpan`.

An implicit commit (`commit_for_barrier`, before an export, import, checkout, ..) must
end with nothing pending, but a subscriber that writes something new for every event always
leaves another edit. So the last of `MAX_IMPLICIT_COMMITS` rounds keeps the transaction lock:
the undo managers get that commit at once, and `DeferredNotifications::commits` holds its
event and local update until the operation has released the lock. Whoever calls
`commit_for_barrier` must therefore deliver the deferred notifications. The answer to
that last event stays pending, so it is not part of the export. A subscriber that also
*commits* its answer to every event still never ends: that is a loop of the application.

What subscribers write in reply to an undo is not a new edit, or an app that keeps a
derived value would lose its redo stack on each undo. A thread or a time span cannot tell a
reply from an edit: another thread can deliver the event, commit the reply or edit
meanwhile. So the event of an undo is marked with its manager (`undo/reply.rs`,
`DocDiff::undone_by`), and what a thread writes or imports while it delivers a marked event
is marked too. A transaction that also has other edits is an ordinary edit, so `perform`
commits a reply that its subscribers left pending, at most `MAX_REPLY_COMMITS` times: a
subscriber that answers every event always leaves another one. (One that another thread writes later,
because it delivers the event, can still join the next edit.)
`UndoManagerInner::record_reply` adds a reply to the step that the last undo pushed. If
another change in between touches a container of the step or of the reply, the step would be
rebased over that change twice. Then the reply is taken like a commit with an excluded
origin. Either way it never becomes a step and never clears the redo stack. A step whose
values such a reply overwrote has no effect, so its undo or redo returns `false`.
A reply that joins the step still moves the positions of the steps on the other stack, since
those are next while the reply is there. Its map values are not composed there: they would
make the older steps of a derived value have no effect.

What follows for users:

- `commit()` can return before its event is delivered, if another thread is in a callback
  of this document. That thread delivers the event. The callback can then run after its
  `Subscription` was dropped.
- Two threads can run the same local-update, peer-id or pre-commit callback at the same
  time, which `Send + Sync` allows. One that returns `false` may still be running on
  another thread.
- The metadata of the item that `on_push` was called for is empty until it returns.
- `set_peer_id` with pending edits commits them first. What a subscriber of that commit
  writes still gets the old peer id, except after the last of 16 rounds (below).
- After 16 rounds of replies, the last event is delivered when the operation is done. Its
  subscriber sees the document as the operation left it: `set_peer_id` has changed the peer
  id already, and `checkout` may have detached the document, so that an edit fails with
  `AutoCommitNotStarted`.
- Changes of the peer id are announced in order, also if a callback changes it again before
  the first change is announced (`unannounced_peer_ids`). With several peer-id callbacks and
  several threads, a callback can still get two changes in the other order.

Pre-commit callbacks still run under the transaction lock (see below). Using the document
there returns an error or panics; it used to hang in release builds. `undo`, `redo`,
`revert_to` and `apply_diff` return `DuplicatedTransactionError`.

### A busy thread must not starve the others

The mutex is not fair. A thread that called `diff()` in a loop took the transaction lock back
before a waiting thread woke up, and an edit waited for up to seconds. So a thread that finds
the lock taken waits for it in the `turnstile` (`lock.rs`), and a barrier
(`commit_for_barrier`) passes through the turnstile before it locks. A thread in it
waits for nothing but the lock, so it adds no new way to deadlock. The turnstile is
not fair either: while several threads edit without any pause, `export`, `import` and `diff`
can wait for tens to hundreds of milliseconds, and those edits get up to about half the
throughput. A pause of 200 µs between edits is enough to avoid it.

### Locks of the application

Loro cannot see a lock of the application, or the transaction lock of another document that
a pre-commit callback uses. Do not commit, undo, import or export while holding a lock that
one of the callbacks takes. In Rust 2021, `if let Some(x) = lock.lock().unwrap().take()
{ .. }` holds the lock for the whole body.

## Nested document events

A Rust or native subscriber can call back into the document synchronously.
In `src/subscription.rs`, `Observer::emit_all` handles each event in two stages
on the emitting thread.

1. The undo managers receive it at commit or import time (`notify_managers`), before any
   public subscribers. A public callback that writes and commits a receipt can then
   undo it immediately. A pause or group around that commit also works.
   Then the `on_push` hooks run. If one commits another edit, the managers record it at
   once, but its hooks wait in `Emission::from_hooks` until all hooks of the current event
   have run. `UndoManager::perform` does the same (`run_hooks`) for edits from `on_pop` and
   the opposite stack's `on_push`. The inverse ends at the counter sampled before either
   hook.
2. Public subscribers receive the event in order, containers before the root.
   A callback can enqueue another event on this document, even for a
   different container. Only the outer call drains `pending`. Previously a
   map receipt could overtake a text event at the root, reversing the
   counters at `UndoManagerInner::record_checkpoint_at`. It could also keep
   retrying an earlier text event while its subscriber was still running.

This order applies even to public callbacks registered before a manager.
They used to run before `on_push` in some cases. Capture the editor selection
before committing if `on_push` saves it. A cache maintained by a public
subscriber still has the previous selection. Pause recording or configure
excluded origins before committing to skip an edit. Doing either in the
callback affects later commits. Calling `clear()` there also removes the
current step.

Public subscribers are selected at delivery, unless the event is left for another thread. For example, if a text
callback subscribes to the map, commits to it and drops the subscription
before returning, the temporary subscriber misses the queued map event.
A subscriber added after that commit but before delivery can receive it.
Avoid double-applying an edit by letting the outer call return before reading
the current value and subscribing to future changes. The WASM wrapper queues
JS callbacks separately (`crates/loro-wasm/src/lib.rs`,
`put_js_value_in_pending_queue`). It also queues `onPush` before public
subscriptions for a local edit.

The queue lock is released before calling subscribers. Each emitting thread
drains its own queue in order and removes its entry before `DeferredPanic`
raises the first panic. Another document on the same thread and disjoint
callbacks on other threads can still run synchronously. The order between
threads comes from the turns above.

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

`crates/loro/tests/callback_deadlock.rs`: every document operation in every callback kind,
callbacks that edit while another thread delivers, two documents that sync in callbacks,
undo racing with edits and peer changes, mirrored documents undone on two threads,
event order across threads, manager settings while another thread is in a hook, whose edits
join a redo step, and a panic in the middle of an undo.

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
`crates/loro/tests/contracts/events_subscriptions.rs` covers undo and redo
after nested commits and inside a queued import callback, including excluded
origins, pause, grouping, two managers observing an edit from `on_push`,
and edits from both hooks during undo. The panic tests also check that
a panicking `on_pop` still delivers its commit and preserves the original panic.
