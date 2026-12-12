# Undo/redo history boundaries

Verified against code 2026-11-12. Dead steps checked 2026-12-13.

`crates/loro-internal/src/undo.rs`: `UndoManager::perform` performs at most
one recorded `StackItem` per call to `undo` or `redo` (before it, the call
may skip items that would change nothing: "Dead steps are skipped" below). Grouping and the merge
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
also cannot write an inverse. When that can be proved before the item is
performed, the call skips the item and goes on ("Dead steps are skipped"
below). When it cannot, the item is performed, and its lack of generated
operations must not cause `perform` to pop another item: the next item may
create an unrelated parent container, which would then disappear in the same
undo call (#1183).

A performed no-op still runs the existing `on_pop` and cursor bookkeeping. It
returns `false`, generates no opposite-stack entry, and leaves other items for
later calls. Callers must check `can_undo` / `can_redo` to decide whether history
remains. The public Rust and WASM wrappers share this implementation.

## Dead steps are skipped

**Invariant:** each `undo()`/`redo()` call skips steps that would change
nothing (judged by the ownership rule; undecidable steps are never skipped)
and performs the first step that has an effect; `can_undo()` reports whether
any step remains, which may all be dead.

Decided by the repo owner on 2026-12-03, after a first version that removed
dead steps when the remote change arrived (CodeMirror style). That needed a
per-import budget, an observer of the top step, and a `can_undo()` that was
only exact within those limits. Skipping inside the call needs none of it:
an import does what it did before, and the stacks say what is on them, as in
Yjs and Excalidraw. `can_undo()` may be `true` when every remaining step is
dead; the call then returns `false` and leaves the stack empty.

Code: `crates/loro-internal/src/undo/dead_steps.rs` (module docs state the
same), `UndoManager::skip_dead_steps`, `Stack::drop_dead_top_steps`.

**How.** `UndoManager::perform`, after `catch_up` and before it pops: from
the top of the stack, the step is tried out without being applied
(`dead_steps::dead_step_inverse`). If it would write no op it is dropped and
the next one is tried; the first step that is kept is performed as before,
and the call ends there. There is no bound on how many are dropped (the
default limit is 100 undo steps).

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
| Anything | it never had an effect: a commit whose edits cancel out (its recorded inverse is empty) |

A step with several parts is dead only when all are; a partly dead step is
performed and undoes what is left.

**The judge reuses the undo pipeline.** `dead_step_inverse` computes what
`LoroDoc::undo_internal_with` would apply for the step, from the same pieces
in the same order: the recorded inverse (`LocalInverse::seal`,
`SealedInverse::full_diff`), the remap view, the rebase in `ContainerView::rebase` over
the row's recorded changes, rule 1 of the ownership stage
(`ownership::keep_owned`, which `ownership::decide` also starts with), and the
movable-list identity plan (`movable_list::prepare`). The step is dead only if
every entry of the result writes no op: an empty diff, an identity plan with
no edit (`Plan::writes_nothing`), or a container that is gone for good. In
`StepMode::DryRun`, map keys go directly to the ownership check. A later
edit on an original may leave the copy untouched, so dropping keys during
the transform could hide a real undo. The check reads the state and two
lamports without checking out history.

**The dry run changes nothing**: no op, event or version, and no cache of
the document, so a step that is kept leaves no trace of having been tried.

- Dead-container cache: neither read nor written. The judge shares
  `ownership`, `remap`, `text_styles`, `tree_revive` and `movable_list` with
  the real undo, and all their liveness queries are cache-free
  (`DocState::presence`, `DocState::recovery`, `DocState::is_deleted_uncached`). A cached
  `is_deleted` in `keep_owned_map_keys` used to add the entry of a deleted
  child map during a dry run.
- Arena: nothing registered (`keep_owned_map_keys` keeps the diff's container
  by id instead of registering it). `DocState::get_reachable` and the arena's
  parent lookup only register what is not known yet, and the containers of a
  recorded step were written through this document.
- History: no checkout, no diff calculator, no history cache; the step's two
  lamports come from DAG nodes of ops made in this session.
- State: container states are read, not changed. Like any read, it would
  decode a container that the bounded value cache had evicted.

`the_judge_alone_changes_no_cache` (`undo/dead_steps_tests.rs`) runs only
the judge, on dead, hidden and live steps of every kind, on a document edited
from scratch and on one opened from a snapshot, and compares before and
after: deep value, versions, the dead-container cache (its size and the entry
of every container), registered containers and parent edges, the arena,
history-cache, diff-calculator, DAG, change-cache, state and value-cache
bytes of `memory_stats()`, the diff-calculator count, and the stacks. It
fails when `keep_owned_map_keys` asks the cached `is_deleted` again.

**Undecidable steps are never skipped.** A wrong "dead" would lose undo
history, and skipping on a guess is what #1183 was. Whatever the judge cannot
prove is performed as before: the call consumes that one step, and returns
`false` if it wrote nothing. Undecided:

- no recorded inverse ([undo-log.md](undo-log.md), "Not recorded yet": text
  marks, mixed text edits, deleting a child container, mergeable containers,
  ops interleaved with other peers' ops);
- an inverse over `MAX_JUDGED_INVERSE_BYTES` (64 KiB);
- remaining entries that would write a value the target already has;
- a step inside a container that is **hidden but can come back with its own
  id**: below a deleted tree node or movable-list element (a concurrent move
  with a greater lamport revives it), or below a mergeable map whose key was
  deleted (another peer ensures the same map again). Only a container cut off
  at a Map or List edge, with no mergeable container on the way, counts as
  gone (`DocState::presence`, `Presence::{Alive, Hidden, Gone}`,
  [dead-container-cache.md](dead-container-cache.md),
  [mergeable-containers.md](mergeable-containers.md)). A step about the node
  or element itself (its move, its value) is different: once another peer's
  op decides it, rule 1 makes the step dead whether the node is there or not;
- any step while the document is detached (a checkout, detached editing): a
  state that is behind also lacks the containers created after its version,
  so "gone" cannot be told there. The judge also needs the stacks in sync
  with the state (`in_sync_with`, no `Stack::missed` stretch), which
  `catch_up` has just established.

**What a skip does.** The same as performing the step as a no-op did to its
stack, minus what belongs to the user undoing it: the row's recorded changes
are rebased over the step's inverse (`transform_remote_over_step`, as
`before_diff` does), and the item goes with its metadata. `on_pop` is **not**
called for it, `on_push` is not called, nothing is pushed on the opposite
stack, and `last_popped_selection`, the open group and the merge window are
untouched. `on_pop` fires once, for the step that is performed.

**Cost.** Imports are not touched: with a manager attached they cost what
they do on main (table below, within noise). Each undo/redo call pays one dry
run for the step it performs, and one per dead step it skips.
Measured with `crates/loro/examples/undo_dead_steps_bench.rs` (release,
2026-12-03; "main" is 48c1f842, the same file built there; two runs each).

One `undo()` with N steps on top that would change nothing (N characters
typed one step each, the collaborator deleted them all), and one live step
below:

| N | Main | With skipping |
| --- | --- | --- |
| 100 | 0.03 ms; consumes 1 step, returns `false`, 100 left | 0.48-0.52 ms; skips 100, performs the live step, 0 left |
| 1,000 | 0.03 ms; 1,000 left | 1.8-2.3 ms; 0 left |
| 10,000 | 0.03-0.05 ms; 10,000 left | 17.8-18.2 ms; 0 left |

About 1.8 µs per skipped step in a long run (5 µs for short ones). On main
the same result takes N + 1 calls of about 0.03 ms each.

An undo of a live step pays one dry run before it is performed: 35.5-38.9 µs
on main and 40.6-41.4 µs with skipping on a small history, 62.4-62.6 and
67.2-71.1 µs on a 1.2M-op history ("undo after one" in the benchmark).

Per import with a manager attached, best of 3 (no code of this change runs
on import; the no-manager column moves by up to 1.5 µs between builds):

| Scenario (a collaborator's small updates, imported one by one) | No manager | Main | With skipping |
| --- | --- | --- | --- |
| Text of 10k chars, 50 typed steps; remote types and deletes all over | 8.3-9.0 µs | 9.2-10.1 µs | 9.0-9.1 µs |
| Text: the top step typed 5000 chars; remote deletes inside it | 4.3-4.6 | 8.0 | 7.8-7.9 |
| List of 100k; the top step inserted 10 items; remote inserts and deletes | 5.2-5.9 | 8.9-9.1 | 8.7-8.8 |
| Text of 1M chars with 10k marks; remote types and deletes | 8.5-9.6 | 8.6-9.4 | 9.0 |
| Tree of 50k nodes; the top step moved a node; remote moves, creates, deletes | 22-25 | 22.8-25.7 | 22.9-25.2 |
| Map; the top step set 20 keys; remote writes other keys | 2.1-2.3 | 3.0-3.2 | 3.1 |
| Movable list of 10k; the top step moved an item; remote moves and deletes | 13.0-15.8 | 15.1-15.6 | 15.3-15.5 |
| 10k recreated containers (remaps); remote edits the copies | | 619-629 | 619-635 |
| Import with no visible change, 1.2M-op history | | 162-171 | 164-174 |
| The import that leaves 10,000 steps dead | | 0.76-1.15 ms | 0.43 ms |

**Tests.** `crates/loro/tests/undo_dead_steps.rs`: each kind, partly dead
steps, groups, redo, paused/detached catch-up, two managers, callbacks, all
steps dead (`can_undo` true, the call returns `false`); steps that cannot be
judged and steps in hidden containers are performed alone, not skipped;
nothing is skipped while detached.
`crates/loro-internal/src/undo/dead_steps_tests.rs`: a manager that skips
against one that performs every step, on random edits of three peers (same
documents after each "undo until something changes"), once on all kinds and
once mostly on containers that are hidden and come back; imports judge
nothing; a large step is not skipped; the judge alone changes no cache.
(That comparison cannot tell a skipped
step from one performed as a no-op, which is what a step in a hidden
container is; `a_step_in_a_hidden_container_is_performed_not_skipped` in the
first file checks that one directly.)
`crates/loro-wasm/tests/undo.test.ts`. The #1183 regression
(`undo_noop_keeps_earlier_parent_creation` in
`crates/loro/tests/integration_test/undo_test.rs`) uses a text mark, which
cannot be judged.

Two things the random test steers around, found while writing it and not
about skipping. A local step that deletes a map key which is already deleted,
or that writes a mergeable map's marker key next to another edit, trips
`LORO_VERIFY_UNDO_LOG`: the step's recorded inverse and its checkout name
different ops for the deleted key (`assert_same_undo_diff`, which compares
the two for one step and does not look at the stacks). And undoing a text
edit inside a movable-list element that a concurrent move revived returns
`OutOfBound`, with skipping on or off: the revival's event is the text's
whole content. Both are listed in [CONTEXT-GAPS.md](CONTEXT-GAPS.md).

loro.js does not skip dead steps: `loro-js/src/runtime/undo.ts` performs
every item, with `false` for a no-op (a known difference from Rust since
2026-12-03; the differential suites only undo right after an edit of one
peer, where both agree).
`loro-js/src/runtime/undo.ts`: `UndoManager.undo` and `redo` also consume one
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
  covers a dead item skipped before a scalar edit or parent creation (undo
  and redo), a no-op that cannot be judged kept apart from the parent
  creation before it, subsequent history and convergence.
- `crates/loro-internal/tests/undo.rs`:
  `consecutive_noops_consume_one_item_and_notify_once` covers multiple no-ops
  that cannot be judged and one pop callback per item;
  `dead_items_are_skipped_without_pop_callbacks` the ones that can.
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
