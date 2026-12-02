# Undo/redo history boundaries

Verified against code 2026-11-12; dead steps 2026-12-02.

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
| Anything | its container is gone for good: a map or a list no longer holds it (or its holder), and no step recreated it |

A step with several parts is dead only when all are; a partly dead step stays
and undoes what is left.

**Hidden is not gone.** A container can be unreachable and still come back
with its own id: below a deleted tree node or movable-list element (a
concurrent move with a greater lamport revives it), or below a mergeable map
whose key was deleted (another peer ensures the same map again). Undoing a
step inside it writes nothing while it is away, but the step is **kept**:
dropping it lost undo history when the container returned (a text under a
mergeable map: `P` to `PX`, the collaborator deletes and re-ensures the map,
undo must give `P`). Only a container cut off at a Map or List edge, with no
mergeable container on the way, counts as gone (`DocState::presence`,
`Presence::{Alive, Hidden, Gone}`, the same classes as the dead-container
cache's `revivable` and `final_deletions`,
[dead-container-cache.md](dead-container-cache.md),
[mergeable-containers.md](mergeable-containers.md)). A step about the node or
element itself (its move, its value) is different: once another peer's op
decides it, rule 1 makes the step dead whether the node is there or not.

"Gone" is only true of a state at the latest version: a state that is behind
(a checkout, detached editing) also lacks the containers created after its
version. So **nothing is judged while the document is detached**; a change
composed then (also a paused or excluded local edit in detached editing)
leaves the stacks due, and they are judged once the document is attached
again (`resume()`, or the next import or undo/redo).

**The judge reuses the undo pipeline.** `dead_steps::dead_step_inverse`
computes what `LoroDoc::undo_internal_with` would apply for the step, from
the same pieces in the same order: the recorded inverse (`LocalInverse::seal`,
`SealedInverse::full_diff`), the remap view, the rebase in `undo::undo` over
the row's recorded changes, rule 1 of the ownership stage
(`ownership::keep_owned`, which `ownership::decide` also starts with), and the
movable-list identity plan (`movable_list::prepare`). The step is dead only if
every entry of the result writes no op: an empty diff, an identity plan with
no edit (`Plan::writes_nothing`), or a container that is gone for good
(above). Map keys are judged by rule 1 alone, not by the rebase: the event of
a container that came back is its whole content, which the rebase takes for a
remote write of every key. It reads the state and two lamports; no history,
no checkout. It is a dry run: no op, event or version, and nothing added to
the dead-container cache: the undo code asks for liveness without that cache
(`DocState::presence`, `DocState::is_deleted_uncached`), so there is no shared
switch that judges on two threads could leave in the wrong position
(`judging_leaves_the_dead_container_cache_alone`,
`concurrent_judges_leave_the_dead_container_cache_usable`). A false "dead"
would lose undo history, so everything undecided keeps the step:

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

When the top is dead it is dropped and the next one judged, until one stays
or the budget runs out.

**Budget.** One remote change (case 1) judges at most
`MAX_JUDGED_STEPS_PER_EVENT` (16) steps and reads at most
`MAX_JUDGED_BYTES_PER_EVENT` (64 KiB) of recorded inverses
(`dead_steps::Budget`):

- The budget is per change **for the whole document**: both stacks of every
  undo manager attached to it share it (`LoroDocInner::dead_step_budget`,
  `dead_steps::EventBudget`, keyed by the change's `state_from` and `to`).
  Managers are served in the order they were created; one that finds the
  budget used up stays due.
- The bytes are checked **before** a step is judged
  (`Budget::take`): a step whose inverse does not fit in what is left is not
  judged by this change and waits. A step over `MAX_JUDGED_INVERSE_BYTES`
  (also 64 KiB) is never judged, here or in an undo: it is kept as undecided
  and costs no bytes. So every step that can be judged fits a fresh budget.
- What a change leaves is continued by the following remote changes **that
  reach the manager as an event**: an import, or a local commit it does not
  record, with a visible change. An import that changes nothing visible emits
  no event and continues nothing; the stack depth stays as it is.
- Cases 2 and 3 have no budget: an undo/redo or `resume()` finishes what is
  due for its own manager before a step is picked (about 1.8 µs per dead
  step).

Without the budget one import judged the whole stack (8.7 ms for 10,000 dead
steps). The watch's first look at a top step (it reads the step's inverse
once, at most 64 KiB) is not part of the budget.

**What `can_undo()` knows.** It is `true` iff the stack is not empty, so it is
exact when the top step has been judged. It can be `true` with only dead
steps left when:

- a budget left dead steps to judge (more than 16 died in one import, or
  their inverses are over 64 KiB together, or other managers used the
  budget), and no remote change with an event came since;
- the watch gave up on the top step: it has more than
  `MAX_WATCHED_CONTAINERS` (32) containers, or other peers changed a
  movable-list element it touched (or the copy of a recreated container) more
  than `MAX_OPAQUE_JUDGES` (64) times without killing it
  (`TopWatch::gave_up`);
- the document is detached, or changes arrived while it was;
- the step cannot be judged (list below), or its container is hidden.

In the first two cases the next `undo()` judges first (`catch_up` runs the
judging that is due, without a budget) and then performs the first step that
has an effect. If none is left it finds the stack empty and returns `false`,
with `can_undo()` `false` from then on
(`an_import_with_no_visible_change_does_not_continue_dropping`). After a
detached period that happens once the document is attached again; an `undo()`
in detached editing consumes a dead step with `false`, like a step that
cannot be judged and a step in a hidden container.

Case 3 also removes a step that never had an effect (a commit whose edits
cancel out, or the redo of an undo that wrote the value a key already had: its
recorded inverse is empty). Such a step is not judged when it is recorded; it
goes when it becomes the top after an undo/redo or when a remote change
touches its containers, and until then `undo()` consumes it with `false`.
A step is judged only while the stacks are in sync with the state
(`in_sync_with` equals the state's version, no `Stack::missed` stretch
pending) and the document is attached; otherwise the stack stays due
(`Stack::judge_due`) until case 1 or 2 finds it in sync and attached.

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
the step's containers became dead, so normally once per step, when it dies. Events on a movable list do not name elements, so the watch keeps, per
element the step touched, the ops that place it and decide its value
(`movable_list::element_marks`), and asks for the judge when an event changed
one of them: other peers' edits elsewhere in the list cost a few lookups.
Such a change that leaves the step alive, and an event on the copy of a
recreated container, may ask at most `MAX_OPAQUE_JUDGES` (64) times per top
step. Steps with more than `MAX_WATCHED_CONTAINERS` (32) containers are not
watched on import. Where the watch gives up, the step is judged before the
next undo/redo picks it. The watch only filters: it can leave a dead step on
the stack, never drop one. Measurements:
`crates/loro/examples/undo_dead_steps_bench.rs` (table below); bounded
tests, which count judge runs instead of timing them:
`a_live_step_is_not_judged_on_every_import`,
`judging_a_movable_list_step_is_bounded`, `a_large_step_is_not_judged`,
`one_import_judges_a_bounded_number_of_steps`
(`src/undo/dead_steps_tests.rs`).

Per import with a manager attached, release build, best of 3, two runs each
(`undo_dead_steps_bench`, 2026-12-01; "main" is 48c1f842, the same file built
there). The no-manager column moved by up to 1.5 µs between the two builds
with no code of this change on its path, so differences of that size are
noise:

| Scenario (a collaborator's small updates, imported one by one) | No manager | Main | With dropping |
| --- | --- | --- | --- |
| Text of 10k chars, 50 typed steps; remote types and deletes all over | 6.3-7.8 µs | 9.2-9.4 µs | 9.9-10.4 µs |
| Text: the top step typed 5000 chars; remote deletes inside it | 4.3 | 7.8-8.2 | 8.5-8.6 |
| List of 100k; the top step inserted 10 items; remote inserts and deletes | 5.1-5.5 | 8.8-8.9 | 9.6-10.4 |
| Text of 1M chars with 10k marks; remote types and deletes | 8.7-9.6 | 9.3-9.6 | 9.6-10.5 |
| Tree of 50k nodes; the top step moved a node; remote moves, creates, deletes | 23-24 | 23.6-24.2 | 24.1-25.3 |
| Map; the top step set 20 keys; remote writes other keys | 2.0 | 3.0 | 3.2 |
| Movable list of 10k; the top step moved an item; remote moves and deletes | 13.3-14.4 | 15.2-15.5 | 15.9-17.6 |
| 10k recreated containers (remaps); remote edits the copies | | 626-642 | 617-622 |
| Import with no visible change, 1.2M-op history | | 162-165 | 175-235 (noisy run) |

So about 1 µs per import where the events touch the top step's containers
(the watch rebases the step's ranges over each event, or looks up the step's
list elements), and nothing measurable elsewhere. The undo after such an
invisible import is unchanged (61-64 µs).

One import that leaves N steps with no effect (N characters typed one step
each, the collaborator deletes them all; median of 7):

| N | Main | Without a budget (09d13dfd) | With the budget | Left on the stack | The undo that finishes |
| --- | --- | --- | --- | --- | --- |
| 100 | 0.06 ms | 0.22-0.51 ms | 0.06-0.18 ms | 85 | 0.17-0.46 ms |
| 1,000 | 0.11 | 1.8-2.6 | 0.09-0.11 | 985 | 1.8 |
| 10,000 | 0.80-0.85 | 18.5-21.2 | 0.94-0.95 | 9,985 | 18 |

The import is back at main's cost. The work that is left, about 1.8 µs per
dead step, is done 16 steps at a time by the following remote changes that
emit an event, or all at once by the next undo/redo or `resume()` (with the
default limit of 100 undo steps that is under 0.5 ms).

**Tests.** `crates/loro/tests/undo_dead_steps.rs`: each kind, partly dead
steps, groups, redo, paused/detached catch-up, two managers, callbacks; steps
under a hidden mergeable map and under a deleted tree node or movable-list
element are kept; the per-import budget, and that an import with no visible
change does not continue it; nothing dropped while detached.
`crates/loro-internal/src/undo/dead_steps_tests.rs`: a manager that drops
against one that keeps every step, on random edits of three peers (same
documents after each "undo until something changes"), once on all kinds and
once mostly on containers that are hidden and come back (treating "hidden" as
"gone" fails it); how often the judge runs; the step and byte budgets, one
per import for all managers; the dead-container cache after judging, also
with two managers judging on two threads. `crates/loro-wasm/tests/undo.test.ts`.

Two things the random test steers around, found while writing it and not
about dropping. A local step that deletes a map key which is already deleted,
or that writes a mergeable map's marker key next to another edit, trips
`LORO_VERIFY_UNDO_LOG`: the step's recorded inverse and its checkout name
different ops for the deleted key (`assert_same_undo_diff`, which compares
the two for one step and does not look at the stacks). And undoing a text
edit inside a movable-list element that a concurrent move revived returns
`OutOfBound`, with dropping on or off: the revival's event is the text's
whole content. Both are listed in [CONTEXT-GAPS.md](CONTEXT-GAPS.md).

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
