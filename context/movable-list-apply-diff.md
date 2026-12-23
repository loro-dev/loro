# Movable List `apply_diff` and Undo

Verified against code 2026-12-18.

`MovableListHandler::apply_delta`
(`crates/loro-internal/src/handler/movable_list_apply_delta.rs`) turns a list
delta into local movable-list ops. `LoroDoc::apply_diff`, `revert_to`, and
`UndoManager` undo/redo reach the diff application loop through
`LoroDoc::apply_diff_with_movable_undo`. Public `apply_diff` and `revert_to`
still use value deltas. Undo has a private identity plan for lists that keep
the same container lifetime, as described below.

## Undo identities and anchors

Since 2026-11-17 the snapshots and first anchor candidates are usually recorded
when the op is applied (`RecordedInverse`, [undo-log.md](undo-log.md)); the
checkouts below remain the fallback and the verification reference.

`src/undo/movable_list.rs` derives affected element ids from the span's ops;
delete position ids resolve to their original insertion or move. It captures
those elements during the checkouts already used to calculate its inverse. The
capture includes element ids, position ids, value ids, and values, before
positional transformation can lose them (loro-dev/loro#1185). It captures lists
touched by the span, plus the full-state sources of revived list children.
Other container types keep their existing inverse calculation and transformation.

The private plan reverses spans newest first against the current list. It
deletes inserted elements by identity wherever they moved, restores removed
elements with fresh ids, and issues native moves/sets for surviving elements.
`UndoTables::element_remap` (`ElementRemap`) links removed ids to their recreated
ids so older steps, redo, and saved neighbour references can find them, while
`UndoTables::provenance` (`ProvenancePair`) holds `values` (`ProvenanceCore` +
`text_styles: TextStyleCoverageIndex`) and `positions` (`ProvenanceCore`, for
element and tree-node positions). Moves follow the same provenance rule as values
([undo-log.md](undo-log.md)): a move is undone only when this peer's move op is
currently in effect (`Ownership::owns_position` on `element.position`); if
another peer's
later or concurrent winning move is in effect, undo leaves the element's
position alone. When removing this peer's winning move exposes a losing
concurrent move on the same element (found in the step's single `LoserScan`,
`undo::ownership`, via `want_losing_list_ops` / `take_losing_list_ops`, with
live anchors resolved
without checkouts via `MovableListState::get_list_item_index` in
`resolve_losing_moves`), undo moves the element to that remaining move's
position, and the transaction records that move as restoring it
(`txn::RestoreRecorder`); redo may still
re-apply this peer's own move unless another peer moved the element again after
the undo. A move/set whose element was remotely deleted does not recreate it. A
consumed no-op returns
`false` and leaves other items for later calls, following #1202's
[history boundary rule](undo-history-boundaries.md). Undoing an insertion
whose element moved remotely is now a real identity delete, not a no-op.

Position restoration prefers the nearest surviving original left neighbour;
otherwise it uses the nearest surviving original right neighbour, then index
zero. The left neighbour wins when the old neighbours cross. Restoration goes
in original order, so restored runs anchor each other; right anchors exclude
elements that the same inverse has yet to move. With a surviving left anchor,
remote insertions in that gap follow the restored element. With only a right
anchor, restoration goes immediately before it, after any new prefix.
A removal already made ineffective by a
concurrent move does not insert another copy.

Before snapshots also capture the nearest original neighbours. Their survival
is checked by id in the current state. If a remote deletion removed a
candidate, `complete_anchors` extends only that search in the historical view,
doubling the number of candidates until it finds the nearest survivor. It
does not copy a live-id table or unrelated list values. The ordered model
contains only affected elements and these anchors. Insert/move/set use indexed
lookups; deletion positions older than a shallow root retain the full-state
fallback because their original operations have been trimmed. A full child
revival necessarily retains its full-state source.

`NativePreflight` records actual child creations/removals for the existing
whole-batch unknown-container check. Its private list entry advertises
creations, not a public positional delta; native edits are applied separately.
No native edit runs before the whole batch passes that check. The transaction
guard remains held from capture/preparation through all native edits, which
use the handlers' `*_with_txn` methods. A waiting writer cannot invalidate an
element or anchor in the former unlock/relock window. Stale-plan errors are
returned as `LoroError`, without an `expect` or successful partial-undo log.

Placement is still classified per original
entry; a missing move/set without an insertion value is skipped, never
unwrapped or revived.
Lists whose parent changes their lifetime retain the existing child revival
diff path. The saved full-state source, adjusted for earlier spans of the same
undo group, supplies aliases for the cloned elements after that replay. This
keeps older list steps and their anchors usable after a parent is recreated.
An unaligned recreation retains the previous value-delta path instead of
treating unmapped elements as remotely deleted. No public delta or persisted
encoding changes.

## Remaps are followed lazily

`UndoManager` keeps both remaps of what its earlier steps recreated inside
`UndoManager::tables` (`UndoTables`): `container_remap` (`original container ->
copy`) and `element_remap` (`ElementRemap`, per owning list: `removed element id
-> recreated element id`). A remotely revived original can coexist with its
undo-created replacement: a concurrent move or set brings a removed element back,
removed element back, with its child container and everything below it
(loro-dev/loro#1234). Following `original -> copy` then would treat a later
delete-undo of the original as "already present", anchor moves at the copy, and
undo edits of the original's children on the copy.

A revival does not delete the entry. Each step
decides which ones it follows (`crates/loro-internal/src/undo/remap.rs`). A step
follows `original -> copy` only if all of these hold:

1. **The original is dead now**: `DocState::is_deleted` for a container (it
   walks up, so a child of a revived element or tree node is alive with it); for
   an element, it is not a live element of its list (a deleted list still holds
   its elements in the state, so there only rule 2 counts).
2. **The copy is newer than the step's ops** (`remap::follows`,
   `StepOps::is_before`): a local container's id is its creating op's, and an
   element's id is its insert's lamport. A step recorded after the copy was made
   saw the original alive again, so it means the original, also when that has
   been deleted since: A deletes `x`, undoes (`x -> x'`), a remote move revives
   `x`, A deletes `x` again. Undo of that last step must restore `x`, not find
   `x'` and do nothing (`undo_deleting_revived_original_element_restores_it`).

3. **The copy sits where the original's holder leads** (containers,
   `ContainerView::follows`): in the same container as the original, or in
   a container on the holder's followed copy chain. After repeated undo/redo
   of a deletion, the child's intermediate copy is valid even though its
   holder is not the final copy. This lets older steps reach the newest
   child without following copies outside the chosen holder chain (#1396).
   A copied container's children are
   copies too. When the container itself came back, those belong to its copy:
   a tree node a peer deletes in a revived tree is dead (rule 1 holds), but
   its copy is a node of the *other* tree. Following it made an older step's
   move fail with `TreeNodeNotExist` on every retry, or create a stray node
   (`undo_of_an_old_tree_move_after_the_original_tree_was_revived`). Holders
   are decided first, in a loop (containers can nest deeply).

Where it is decided:

- Containers: `ContainerView` (`undo_internal_with` builds one per step). It
  resolves the ids the step names (`cover_diff`: diff entries, child containers
  in values, tree nodes; `movable_list::cover_remaps`: the inverses' lists and
  element values; the step's styled texts) once, against the state the step
  starts from, into a plain map that the step and `apply_diff` read. So a
  container the step itself deletes or revives does not change where its
  entries go halfway, and the batch that recreates a container always reaches
  its copy. The stored remap is extended only when the step succeeds; a failed
  step leaves it untouched without a clone.
- Elements: `ElementRemap::resolve(state, step, list, containers, id)` at each
  lookup. The ids a step adds are journaled and taken back if it fails
  (`ElementRemap::end_step`).
- Cursors of a popped item: `remap::resolve_live`, with the item's span.
- The rebase of a step's inverse over the later changes its stack recorded uses, for a
  container the step follows, the copy's recorded changes, which start with
  the edits included in the copy ([undo-log.md](undo-log.md),
  "Rebased over what happened to the container the step writes").
  This excludes edits to the hidden original after removal: the new child
  starts with the content at removal. See `DocState::recovery`
  and the `undo_on_copy` cases in `undo_deleted_containers.rs`.

A checkout to an old version with detached editing is the same rule at work:
an original that is alive at that version is not followed, so an edit of it
made there is undone on it
(`undo_in_detached_editing_means_the_original_that_is_alive_there`; with the
pruned form the stale entry sent the undo to a copy that does not exist there).

Until 2026-11-30 the entries were pruned instead: on `Import` events for the
touched lists, by a walk over live parent edges for nested containers, and with
`needs_reconcile` for imports that arrived while the manager was paused or the
document was checked out. That missed revivals no import event names, e.g. a
remote move that revives an element while its list is deleted locally (its tree
node is), followed by a local undo that brings the node back
(`remap_of_an_element_revived_while_its_list_was_deleted_is_not_followed`). It
also cost a per-import scan and a clone of both remaps on every undo step.

One difference to the pruned form: an entry whose original was revived and then
deleted again *by another peer* is followed again by older steps (they reach the
copy; the pruned entry made them no-ops).

`UndoTables` records each copy generation's `(end_counter, last_lamport)` in a
FIFO `copy_cutoffs` queue only when a step actually creates normal container or
element copies (`UndoStepOutcome::new_copies`,
`UndoStepOutcome::created_element_copies`). Once the oldest remaining item on
**both** stacks starts at or after a cutoff's counter,
`UndoManagerInner::reconcile_tables` calls `UndoTables::expire_copies_before`,
which expires normal container copies and element copies through that point and
advances `copy_cutoffs` for any surviving later-generation copies in the same
`retain` pass. A newer step cannot follow expired hops. Derived container ids
have no counter; their entries remain until both stacks are empty.

Value and position provenance live in `ProvenancePair { values, text_styles,
positions }` (`ProvenanceCore` shared by `values` and `positions`;
`TextStyleCoverageIndex` paired only with `values`). Plain local restores are not
stored at all (they always end at this peer). Each recorded restore tracks its
`NonEmptySpan` and target (`ValueRestoreTarget` / `PositionRestoreTarget`):
- Single-winner targets (Map key, MovableList element `Set`/`Move`/`Delete`,
  recreated MovableList elements via `RecreatedMovableElem`, and Tree node
  move/revive — excluding cross-container copies) are indexed by target key
  (`latest_single`). A later restore on the same target (even when restoring a
  newer remote op or reverting to a local value), deleting or recreating a
  MovableList element (superseding the old deleted element id and indexing the
  new `CompactIdLp::new(written.peer, written.lamport)`), or a remote Map import
  overwriting that key transitions the prior `RestoreLink`'s `LinkState` to
  `Superseded { valid_until, pinned_by: None }`.
- Multi-character Text styles are indexed by `(container, style_key)` inside
  `TextStyleCoverageIndex::active_text_styles`. After an undo/redo step writes
  style marks, `UndoManager::perform` calls
  `ProvenancePair::recheck_text_style_coverage`, which queries
  `RichtextState::style_op_coverage` only for `UndoStepOutcome::touched_text_styles`:
  ops that still win on any text character stay active (preserving
  partial-coverage remote authors), while ops that now win on zero text
  characters transition to `LinkState::Superseded`. If an expandable anchor
  still exists in the tree, `recheck_text_style_coverage` checks older live
  steps on that `(container, style_key)` via an O(log M) B-tree range overlap
  query on `StyleRangeMap::active_by_key` against the covered op's live CRDT
  anchor span (never static numeric indices). Only older steps whose CRDT anchor
  span actually overlaps the covered op (or steps with unknown/remapped styles)
  pin it in `pinned_by` until they leave the stacks. Unrelated Map edits, plain
  Text inserts/deletes, other style keys, and disjoint ranges on the same style
  key do not pin it.
- `ProvenanceCore::prune` is gated by `PruneState` (`Idle`, or `Active {
  superseded_count, has_chains, watch: Option<NonEmptySpan> }` where `watch:
  None` means dirty and `Some(w)` is the clean watch hull). It skips chain
  compression when `!has_chains`, compresses restore chains in place past
  intermediate ops that no remaining undo/redo step overlaps (preserving
  `step.contains` for live steps and original remote authors), and drops
  superseded entries once no live step overlaps their expiry window or
  `pinned_by` spans (merged via `merge_spans` and shared via `PinnedPool`).
  Pruning only runs when `PruneState::needs_prune(RemovedSpans)` holds, so
  normal commits perform zero live-span scans and budget eviction defers
  live-span sweeps until `stack_bytes <= max_undo_bytes`. Untouched
  remote-restored targets (`LinkState::Active`) stay intact across unrelated
  edits until both stacks empty.

The byte budget includes `UndoTables` (`remap_bytes`). Emptying both stacks via
`clear_stack`, `clear_all_stacks`, or `pop_front_tracked` + `reconcile_tables`
releases tables, empty-stack capacity, and `last_popped_selection`. A step in
flight can temporarily empty the stacks, so `ProcessingUndoGuard` defers this
reconciliation until `finish()` / `disarm()` or rollback (`Drop`).

`EventTriggerKind::Checkout` and peer-id changes clear `UndoTables` with both
stacks via `clear_all_stacks` when the manager is not paused: no step is left
that could name a recreated id.

## Contract

- An inserted container value that matches a child in a deleted range of the
  same delta is applied as a move, so the child keeps its id and content. The
  lookup follows `container_remap` for children recreated by an earlier
  undo/apply_diff.
- Any other container value creates a new child and records
  `old id -> new id` in `container_remap`. Later diffs in the batch for the old
  id go to the new child.
- An insert with `from_move` whose child still exists elsewhere in the list is
  skipped. Undo transforms can leave such inserts behind.
- Scalars in public value deltas have no identity. Deleting and re-inserting a
  scalar through `apply_diff` is a delete and a new insert, even when `is_move`
  is set. Undo's private plan preserves their identity.

## Algorithm

1. Plan: collect delete ranges in original indices and decide which deleted
   children are claimed by the inserts.
2. Delete unclaimed elements right to left, so original indices stay valid.
3. Walk the delta with a live `cursor`. Each inserted value goes right after
   the previously placed target element. `live[cursor..]` is the unplaced
   claimed children of the current delete gap, followed by the unmoved
   original elements at or after the delta position. A retain skips both. A
   claimed child found before the cursor was left behind by an earlier retain
   and moves to `cursor - 1`.

Claimed children are located with `get_child_index` (O(log n)). Every step
costs O(log n) plus the op itself.

## Pitfalls

- Split-span group composition (#1245/#1228) also affects child revival:
  start with a nested movable list `[7]`, record an earlier push of `8`, then
  group a push of `9`, import an unrelated remote map edit, and delete the
  parent list entry. The inverse now bridges to the next span's dependencies,
  so undo restores `[7, 8]` instead of an empty child. This uses the existing
  parent-revival path; no native identity plan change is needed. Regression:
  `undo_split_group_revives_movable_child_with_earlier_group_edits_removed`
  in `crates/loro/tests/undo_split_spans.rs`.
- `undo_internal` rolls back application errors and returns them; the failed
  item and both identity maps are preserved for retry
  ([undo-atomicity.md](undo-atomicity.md)). A panic on an internal invariant
  still escapes, and in WASM a panic traps. Until 2026-09 this handler deferred all
  deletes and tracked moved slots with index arithmetic. The arithmetic
  underflowed or produced out-of-range `mov` calls behind an `unwrap()`: a
  swap of two children lost one of them, and undo/redo could panic with
  `OutOfBound`. Keep index bookkeeping checked by the random tests below.
- The public `ListDiffItem` → `DeltaRope` conversion merges adjacent deletes,
  so Rust callers never see `delete 1, delete 2`. loro.js walks its public
  delta array item by item and has to handle split deletes itself.
- Moves are not minimal. `delete 3, insert [b, c, a]` moves `b` and `c`
  instead of only `a`. Deltas from `LoroDoc::diff` only move elements that
  really moved, so they produce the minimal number of ops.

## Tests

- `crates/loro/tests/movable_list_apply_diff.rs`: targeted cases, a seeded
  differential test against `LoroDoc::diff`, random deltas with undo/redo
  across every step, and a two-peer no-panic test.
- `crates/loro/tests/movable_list_undo.rs`: #1185's two reproductions,
  equal-valued identities, neighbour motion/deletion, remote deletion, child
  identity, grouped spans, recreated ids/parents, repeated undo/redo, all 144 pairs of
  four-element concurrent moves, convergence and snapshot/update round trips.
- `crates/loro-wasm/tests/movable_list.test.ts`: the JS `applyDiff` cases.
- `crates/loro/tests/perf_movable_list_apply_diff.rs` (ignored): 100k-element
  timings for `apply_diff` and undo.
- `crates/loro/tests/movable_list_undo_random.rs`: three peers, scalar/map
  values, random sync/undo/redo, convergence and snapshot/update round trips;
  `LORO_UNDO_RANDOM_SEEDS=1500` runs the extended corpus, including 203/1340.
- `crates/loro/tests/movable_list_undo_concurrent.rs`: a writer joins the
  transaction wait queue during undo's historical checkout; the same manager
  and document remain usable. `LORO_UNDO_CONCURRENT_ROUNDS=3000` extends it.
- `undo::movable_list::tests::small_edits_keep_snapshot_and_model_sizes_bounded`
  bounds captured/model elements independently of list length, for moves and
  front removals. Revival detection checks length before capturing full state.
- `crates/loro/tests/movable_list_undo_perf.rs`: optimized 10k/100k-element
  single-move undo+redo medians and explicit performance budgets.
