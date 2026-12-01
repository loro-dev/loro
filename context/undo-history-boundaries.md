# Undo/redo history boundaries

Verified against code 2026-11-12; dead steps 2026-12-01.

`crates/loro-internal/src/undo.rs`: `UndoManager::perform` processes at most
one recorded `StackItem` per call to `undo` or `redo`. Grouping and the merge
interval can put several edits, including edits to different containers, into
that one item.

The merge window starts when a new item is actually added, not merely when
`record_checkpoint` decides against requesting a merge. `Stack::push_with_merge`
can reject a requested merge after a remote import, on an empty tail row, or
when counter spans are not contiguous. These new items reset `last_undo_time`;
actual merges keep the item's original timestamp (#1233). The timer uses wall
clock milliseconds, independently of commit timestamps. Deterministic coverage
lives in `undo.rs::merge_timer_tests` and `crates/loro-wasm/tests/undo.test.ts`.
The WASM `setOnPush` span check still identifies the newly created item and keeps
its metadata when later pushes merge into it (#1253).

Remote edits can make the item's inverse a no-op. For example, inserting a
MovableList element locally and then deleting it remotely leaves nothing for
the inverse delete to remove. A move/set whose element was deleted remotely
also cannot write an inverse. Such an item is removed from its stack when the
remote change arrives ("Dead steps are dropped" below), so `undo` normally
never meets one. Where that cannot be decided cheaply the item stays, and its
lack of generated operations must not cause `perform` to pop another item: the
next item may create an unrelated parent container, which would then disappear
in the same undo call (#1183).

A consumed no-op still runs the existing `on_pop` and cursor bookkeeping. It
returns `false`, generates no opposite-stack entry, and leaves other items for
later calls. Callers must check `can_undo` / `can_redo` to decide whether history
remains. The public Rust and WASM wrappers share this implementation.

## Dead steps are dropped

**Invariant:** each `undo()`/`redo()` call performs one step that still has an
effect; steps that lost all effect to remote changes are removed from the
stacks when those changes arrive. Decided by the repo owner on 2026-12-01, to
match CodeMirror 6 `history` (an event left with no changes after mapping is
dropped) and Quill History (`transformStack` splices entries whose delta is
empty). `can_undo()`/`can_redo()` then say whether a call would change the
document, and one keypress undoes one step the user can see. A skip loop
inside `undo()` (Yjs, Excalidraw) was rejected: `perform` still processes one
item per call.

Code: `crates/loro-internal/src/undo/dead_steps.rs` (module docs state the
same), `Stack::drop_dead_top_steps`, `UndoManagerInner::drop_dead_steps`.

**Dead** is judged by the rule undo itself follows
([undo-log.md](undo-log.md), "Which ops an undo may revert"): rebased over the
changes recorded after it, nothing in the step is still this peer's op in
effect that undo would change. Per kind:

| Step | Dead when |
| --- | --- |
| Inserted text or list items | others deleted all of it |
| Map keys, tree node metadata | another peer's write (or delete) wins every key it wrote |
| Tree node created or moved | another peer moved or deleted the node |
| Movable-list insert, move, set | another peer deleted the element, moved it again (for a move), set it again (for a set) |
| Counter increment; a deletion (undo puts content back) | never, while the container is there |
| Anything | its container was removed with its holder, and no step recreated it |

A step with several parts is dead only when all are; a partly dead step stays
and undoes what is left. A step is judged against the document as it is when
the change arrives. If a later remote change brings the target back (a
concurrent move that revives a deleted tree node or list element and arrives
after the deletion), the dropped step does not come back.

**The judge reuses the undo pipeline.** `dead_steps::dead_step_inverse`
computes what `LoroDoc::undo_internal_with` would apply for the step, from
the same pieces in the same order: the recorded inverse (`LocalInverse::seal`,
`SealedInverse::full_diff`), the remap view, the rebase in `undo::undo` over
the row's recorded changes, rule 1 of the ownership stage
(`ownership::keep_owned`, which `ownership::decide` also starts with), and the
movable-list identity plan (`movable_list::prepare`). The step is dead only if
every entry of the result writes no op: an empty diff, an identity plan with
no edit (`Plan::writes_nothing`), or a container `apply_diff` would skip
(`LoroDoc::undo_skips_unreachable`, shared with the apply loop). It reads the
state and two lamports; no history, no checkout. A false "dead" would lose
undo history, so everything undecided keeps the step:

- no recorded inverse ([undo-log.md](undo-log.md), "Not recorded yet": text
  marks, mixed text edits, deleting a child container, mergeable containers,
  ops interleaved with other peers' ops);
- an inverse over `MAX_JUDGED_INVERSE_BYTES` (64 KiB);
- remaining entries that would write a value the target already has.

Such a step is consumed by `undo()` with `false`, as before.

**Only the top step of each stack is judged**, as in CodeMirror. Only for it
are the later changes at hand (its row's diff), and only for it is the state
the one its undo starts from: for a step below, this peer's later steps are
still in effect, so a container one of them deleted looks dead although
undoing that step brings it back. A step below the top is judged when it
becomes the top. So `undo_count()` can still count a dead step under a live
one; the top never is one (when decidable). Judging happens:

1. when a remote change is composed into the stacks: an import event, or a
   local commit the manager does not record (paused, excluded origin). In the
   `subscribe_root` callback, `UndoManagerInner::after_remote_events`;
2. after `UndoManager::catch_up` composed a stretch the stacks got no event
   for (`resume()`, and before each undo/redo picks its step);
3. after an undo/redo popped the step above (`UndoManager::judge_new_top`):
   the row's diff was passed down, and an undo can itself leave the next step
   dead (it restored another peer's losing write, which the step below does
   not own).

When the top is dead it is dropped and the next one judged, until one stays.
Case 3 also removes a step that never had an effect (a commit whose edits
cancel out, or the redo of an undo that wrote the value a key already had: its
recorded inverse is empty). Such a step is not judged when it is recorded; it
goes when it becomes the top after an undo/redo or when a remote change
touches its containers, and until then `undo()` consumes it with `false`.
A step is judged only while the stacks are in sync with the state
(`in_sync_with` equals the state's version, no `Stack::missed` stretch
pending); otherwise the stack stays due (`Stack::judge_due`) until case 1 or 2
finds it in sync. While a paused manager's document is detached nothing is
dropped; `resume()` does it.

**What a drop does.** The same as performing the step as a no-op did to its
stack, minus what belongs to the user popping it: the row's recorded changes
are rebased over the step's inverse (`transform_remote_over_step`, as
`before_diff` does), and the item goes with its metadata. `on_pop` is **not**
called, `on_push` is not called, nothing is pushed on the opposite stack, and
`last_popped_selection`, the open group and the merge window are untouched.
This is the rule eviction by `set_max_undo_steps` already follows. A new local
edit never merges into the item below a dropped one (their spans are not
contiguous), so it starts a new item.

**Cost.** Nothing runs without an `UndoManager`. With one, each stack keeps a
`dead_steps::TopWatch` for its top step: an import whose events do not touch
the step's containers costs one hash probe per event container, plus one
cached liveness check per container of the step when the import writes a map
key or removes list elements or tree nodes (the step's container may have
been removed with its holder). The first
event that does reads the recorded inverse once; later ones rebase the
step's inserted ranges over the event (O(event + inverse)) and tick off the
map keys and tree nodes the event names whose winner is no longer this peer's
(rule 1, one state read each). The judge runs only when nothing of the step
is known to be alive (all ranges deleted, all keys and nodes lost), or one of
the step's containers became dead, so normally once per step, when it dies. Events on movable lists and on copies of recreated
containers do not name elements; they ask for the judge at most
`MAX_OPAQUE_JUDGES` (64) times per top step. Steps with more than
`MAX_WATCHED_CONTAINERS` (32) containers are not watched on import (they are
still judged in cases 2 and 3). The watch only filters: it can leave a dead
step on the stack, never drop one. Measurements:
`crates/loro/examples/undo_dead_steps_bench.rs` (table below); bounded
tests, which count judge runs instead of timing them:
`a_live_step_is_not_judged_on_every_import`,
`judging_a_movable_list_step_is_bounded`, `a_large_step_is_not_judged`
(`src/undo/dead_steps_tests.rs`).

Per import with a manager attached, release build, best of 3, two runs each
(`undo_dead_steps_bench`, 2026-12-01; "main" is 48c1f842, the same file built
there). The no-manager column moved by up to 1.5 µs between the two builds
with no code of this change on its path, so differences of that size are
noise:

| Scenario (a collaborator's small updates, imported one by one) | No manager | Main | With dropping |
| --- | --- | --- | --- |
| Text of 10k chars, 50 typed steps; remote types and deletes all over | 7.6-9.1 µs | 9.7-9.9 µs | 10.4-10.6 µs |
| Text: the top step typed 5000 chars; remote deletes inside it | 4.2-4.4 | 8.1-8.2 | 8.9-9.1 |
| List of 100k; the top step inserted 10 items; remote inserts and deletes | 5.0-5.5 | 8.5-9.1 | 9.9 |
| Text of 1M chars with 10k marks; remote types and deletes | 8.2-9.7 | 8.8-10.0 | 10.3-10.7 |
| Tree of 50k nodes; the top step moved a node; remote moves, creates, deletes | 22-26 | 23-27 | 25 |
| Map; the top step set 20 keys; remote writes other keys | 2.0-2.2 | 3.1 | 3.1-3.3 |
| Movable list of 10k; the top step moved an item; remote moves and deletes | 13.5-14.8 | 14.8-15.6 | 16.1-16.4 |
| 10k recreated containers (remaps); remote edits the copies | | 628-639 | 614-624 |
| Import with no visible change, 1.2M-op history | | 163-170 | 163 |

So about 1 µs per import where the events touch the top step's containers
(the watch rebases the step's ranges over each event), and nothing measurable
elsewhere. The undo after such an invisible import is unchanged (60-68 µs).

**Tests.** `crates/loro/tests/undo_dead_steps.rs` (each kind, partly dead
steps, groups, redo, paused/detached catch-up, two managers, callbacks),
`crates/loro-internal/src/undo/dead_steps_tests.rs` (a manager that drops
against one that keeps every step, on random edits: same documents after each
"undo until something changes"), `crates/loro-wasm/tests/undo.test.ts`.

loro.js does not drop dead steps: `loro-js/src/runtime/undo.ts` keeps every
item until an undo/redo consumes it, with `false` for a no-op (a known
difference from Rust since 2026-12-01; the differential suites only undo
right after an edit of one peer, where both agree).
`UndoManager.undo` and `redo` there also consume one
item. Their result is whether `#invert` produced an opposite-stack item, not
whether an item was popped. An empty inverse returns `false` while preserving
pop callbacks, tracked-range cleanup and the remaining history.

`LoroDoc._subscribeUndo` in `loro-js/src/runtime/document.ts` also delivers
local commits with empty state diffs to the manager, while public state
subscriptions remain silent. Without this notification, a local MovableList
insertion and deletion grouped into one item is never recorded, and undo
instead consumes an earlier item. This is the `insert/delete undo (one peer)`
differential profile, seed 2, step 33; changing the boolean return alone does
not fix it. The subscription cleanup removes both listeners.

This boundary rule does not change grouping or error handling. MovableList
identity replay (#1209) deletes an inserted element even if it moved remotely,
so remote movement alone is no longer a no-op trigger. The regression tests
use remote deletion instead, including a missing move target for redo.

Regressions:

- `crates/loro/tests/integration_test/undo_test.rs`: `noop_history_boundaries`
  covers undo before a scalar edit or parent creation, redo before a parent
  creation, unchanged versions for no-ops, subsequent history and convergence.
- `crates/loro-internal/tests/undo.rs`:
  `consecutive_noops_consume_one_item_and_notify_once` covers multiple no-ops
  and one pop callback per item.
- `crates/loro-wasm/tests/undo.test.ts` covers the exposed JS methods.
- `loro-js/tests/undo-noop.test.ts` covers no-op undo and redo return values,
  unchanged versions/frontiers, pop callbacks, subsequent parent history and
  notification cleanup when the manager is destroyed.

## Undo stack limit

`UndoManagerInner::trim_undo_stack` removes the oldest undo items after a local
checkpoint, after redo pushes an undo item, and immediately when
`set_max_undo_steps` changes the limit (#1232). Zero drops all undo items and
prevents new ones from being retained; redo history is preserved. Eviction drops
the item's metadata with it and does not invoke `on_pop`, which is reserved for
consuming history through undo/redo. The WASM wrapper stores metadata on these
same Rust items by counter span, without a parallel JS metadata stack.

`crates/loro-internal/tests/undo.rs` and `crates/loro-wasm/tests/undo.test.ts`
cover dynamic shrinking, redo at the limit, zero, and metadata/cursor callbacks.

## Split spans within one history item

`src/undo.rs::undo` processes the peer's spans oldest first. For span `i`,
`A_i` checks out from its last op to its dependencies. The accumulated inverse
of earlier spans is transformed only as far as these dependencies, so it can
be composed directly after `A_i`. Taking it through span `i` and back through
`A_i` loses information: backspaces restore text in reverse order (#1245),
and a replacement can revive intermediate text (#1228). Only the final span
transforms its accumulated inverse to the latest state, using either the
frontiers or the undo manager's supplied remote diff. Undo and redo share this
calculation.

Inverse map writes compose in execution order (`DiffBatch::compose_inverse`),
even when the next inverse restores an older timestamp. Ordinary map event
composition still resolves by timestamp. MovableList native plans still capture
each span's before/after state and undo them newest first; changing the forward
bridge does not change their identity or anchor rules.

`crates/loro/tests/undo_split_spans.rs` covers two/three/five backspaces,
intermediate-state dependencies imported before/after group end, redo cycles,
2,000 seeded random groups with remote edits, concurrent mixed-container edits,
and MovableList child revival. Imports touching a grouped container end the
manual group, so overlapping remote edits are delivered after group end.
`src/undo/split_span_tests.rs` checks the final bridge to latest and a large cut
whose `fork()` has more than two history spans at decoded block boundaries.
