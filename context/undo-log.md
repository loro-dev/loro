# Undo Without Checkouts: Recorded Inverses

Verified against code 2026-12-24.

The hot-path optimization stores a text or list insertion run's inverse as
container ID, event position and length (`CommitInverse::compact_insert`), and
materializes the delta during `LocalInverse::seal`. Continuous runs are coalesced
within a transaction and in place across grouped commits (`LocalInverse::chain`).
Mixed text inverses containing both insertions and deletions fall back to checkout;
other operations retain the composition described below.
The general delta composer excludes zero-output deletion fragments beyond the
end of a deletion and coalesces adjacent deletion leaves across leaf boundaries,
preventing repeated scans of an already-deleted prefix or suffix in
mixed-container groups and list undo/redo. This applies below undo recording;
it does not broaden the set of recorded inverse shapes.
See [hot-path prototypes](hot-path-prototypes.md) for its representation and
validation boundaries.

## Why

`UndoManager` used to compute each step's inverse by checking the whole
document out at the step's last op and then at its deps
(now the fallback in `UndoCheckout::inverse`). A user who never
checks out has no history caches, parsed history or diff trackers; the first
undo built them and they stayed resident. Measured on documents opened from a
snapshot (`crates/loro/examples/undo_cold_bench.rs`, before this change):

| Document | First undo | Second undo | Resident memory added |
| --- | --- | --- | --- |
| 1M-char text | 0.28 ms | 0.06 ms | +1.2 MB (diff calculator) |
| 10k child maps | 6.5 ms | 0.04 ms | +5.5 MB (history cache, parsed history) |
| 10k-node tree | 11 ms | 4.8 ms | +5.6 MB |
| 40k-node tree | 81 ms | 62 ms | +22.7 MB (the document doubled) |

## How

1. `Transaction::apply_local_op` (`txn.rs`) records, for each op, the
   event-level diff that undoes it, read from the state before the op is
   applied (`local_op_inverse`), but only while an undo manager is attached
   (`LocalInverseRecorder`). Text deletes read the deleted text and its styles
   (`slice_delta` by entity range); list deletes the values; map writes the
   previous `MapValue`; counters negate. Trees: a new node's creation becomes a
   `Delete` at its parent and index; a move between live parents a `Move` back
   with the node's previous fractional index; deleting a node, with or without
   children and metadata, a `Create` at its previous place, and the move that
   brings a deleted node back a `Delete`
   ([undo-tree-revive.md](undo-tree-revive.md)). Movable lists: see below.
2. On commit, `build_local_inverse` composes them, newest op first, into a
   `crate::undo::CommitInverse`, wrapped in a `LocalInverse { span, deps,
   commits }` attached to the commit's `InternalDocDiff`/`DocDiff`
   (`local_inverse`).
3. Events merging several commits, merged undo items, and an undo/redo's own
   commits (captured while `processing_undo` in `processing_inverses` for the
   opposite stack's item) chain them with `LocalInverse::chain`, only when each
   continues right after the previous. Chaining appends the shared commits
   (`Arc::make_mut`, usually in place), so an item merged from n commits costs
   O(n), not O(n²). `UndoManagerInner::record_checkpoint_at` stores it on the
   stack item when its span is exactly the item's.
4. `undo_internal_with` seals it (`LocalInverse::seal`: compose the commits,
   newest first, and apply the rules below once to the whole span) and uses
   the result instead of the two checkouts when the item is one run
   (`split_span_based_on_deps` gives one span) and its span and deps match.
   A recorded inverse that brings tree nodes back is first fitted to the
   current state (`SealedInverse::full_diff`, `tree_revive::Marks::resolve`);
   when it does not fit, the step checks out.
   The movable-list scopes then come from the records
   (`movable_list::scopes_from_records`) instead of reading the deleted
   elements' history (`movable_list::scopes`). The rest (the transform
   against the stack's composed remote diff, applying it as new ops) is
   unchanged. No checkout happens, so none is undone afterwards.
   Text styles of a step are then decided per character and style key by
   the rule below ([undo-text-styles.md](undo-text-styles.md)); a recorded
   step has no style ops and skips this.

Sealing borrows stored commit diffs. Only a container's first diff is cloned into
the result; later diffs compose by reference. Compact text insertion inverses
apply their deletion to the accumulated delta directly after the first entry,
avoiding a temporary tree and batch for every grouped commit.

The inverse must equal what the checkout reports. Rules found by that check:

- Containers created inside the span do not exist at its deps; their entries
  are dropped (`drop_containers_created_in`, `created_in`).
- A checkout reports a map key only when its value changes; entries that
  restore the value the key has after the span are dropped
  (`prune_unchanged_map_entries`, using `LocalInverse::map_values_after`).
  Unset entries (the key did not exist) always stay.
- Deltas are normalized (`normalize_deltas`): adjacent items merged and
  same-attribute text inserts joined.
- A checkout retreats tree ops one by one, so composed tree items stay as
  they are, in order. After a node that comes back it adds a `Create` for each
  node below it, which the recorded inverse does not carry. For the metadata
  of those nodes both have what the step changed, not full states
  ([undo-tree-revive.md](undo-tree-revive.md)).
- Counter increments are kept as they are (`CommitInverse::counter_ops`) and
  summed when sealed as the checkout's counter calculator does: from 0,
  subtracting each in op order (`counter_inverses`). Float addition is not
  associative: composing per-op negations newest first turned
  `[1e16, -1e16, 1]` into an undo that changed nothing.

## Which ops an undo may revert

**Undo/redo invariant:** the result is as if this peer's undone writes never
happened — only this peer's writes that are still in effect are reverted, the
remaining writes (including other peers' concurrent ones) re-decide each
target, nothing another peer's op currently decides is overwritten, deleted or
revived, and a value an undo restored keeps its original writer. One
exception: a tree node's losing concurrent move is not replayed; the node
returns to its place at the step's deps. Each `undo()`/`redo()` call skips
steps that would change nothing (judged by the ownership rule; undecidable
steps are never skipped) and performs the first step that has an effect;
`can_undo()` reports whether any step remains, which may all be dead
(`undo/dead_steps.rs`,
[undo-history-boundaries.md](undo-history-boundaries.md), "Dead steps are
skipped").

`undo()`/`redo()` return `false` when no local op was generated. A step of
which nothing is still this peer's to revert is skipped by the call when that
can be decided without reading history (`dead_steps::dead_step_inverse`, which
runs rule 1 below through `ownership::keep_owned`), and the call goes on to
the next step. So `false` means that only such steps were left, or that the
step performed is one that cannot be judged that way, or one whose restore is
already there (a delete of a key that is already deleted, a set to the value
the target already has).

**Rule.** An undo or redo step may revert an op only if this peer wrote it
and it is in effect now (the winning op of its target). Any op of this peer
counts, not only the ops of the step, unless its restore chain ends at another
peer's op (an undo/redo wrote it to put another peer's value back). If
another peer's op wins the target, the step leaves the target alone (a no-op
for it, not an error). An op an undo/redo wrote to restore an earlier value
keeps that value's provenance, so later steps still treat another peer's
restored value as that peer's. Decided by the repo owner on 2026-11-30 for
every container kind. It is applied in one place, the ownership stage
(`crates/loro-internal/src/undo/ownership.rs`, below), whose module docs state
the same invariant, rules and per-kind table.

**The step's ops.** The ops of the step's `IdSpan`: the counter span of the peer that
recorded the item (`UndoManager::peer` at record time). Changing the peer id
clears both stacks (`subscribe_peer_id_change` in `UndoManager::new`), so a
step never mixes peers; ops written under an older peer id are another peer's
from then on (`own_ops_are_those_of_the_peer_that_recorded_the_step`).

**What undo shows** (rule addition 1, owner-approved 2026-11-30). Undo
removes this peer's winning write and lets the remaining writes re-decide the
value, as if the undone write had never happened: A writes red, B
concurrently writes blue, red wins; A undoes and sees blue, not the value
before red (`undo_lets_a_concurrent_losing_write_decide`, `..._delete_decide`,
`undo_lets_concurrent_losing_tree_meta_decide`).

**Redo exception** (rule addition 2, owner-approved 2026-11-30). Redo may
re-apply this peer's write that the matching undo removed, even though that
undo restored another peer's value: B blue, A red, A undoes (blue), A redoes
(red). The undo wrote blue back with a new op inside its own commit, and the
redo of that undo is the only step containing that op, so the general check
already allows it and nothing else does. If another peer writes again after
the undo, that write wins and the redo leaves it alone
(`redo_reapplies_my_write_its_undo_removed`,
`redo_leaves_a_write_another_peer_made_after_the_undo`).

**Per kind of target** (the table at the top of `undo/ownership.rs`):

| Kind | Winner compared ("in effect") | What undo restores | Losing writes read from |
| --- | --- | --- | --- |
| Map key, tree node metadata (a map) | `MapState::get_map_value(key).idlp()` (LWW), on the container written (through the remap) | the highest of: the value at the step's deps, and other peers' writes that lost to the step | history (the one `LoserScan`) |
| MovableList element value | the element's `value_id` (last `Set`, or its insert) | the highest of: the value before the step, and other peers' `Set`s that lost to it | history (the same scan) |
| MovableList element position | the element's `pos` (its last move, or its insert) | the position before the step, or a losing concurrent move that outranks it | history (the same scan) |
| Tree node position (`Delete`, `Create` and `Move` items) | `TreeState::get_last_move_idlp` (a deletion is a move too) | the place at the step's deps | none: a losing move is not replayed |
| Rich text style key on each character | the covering style op that wins (`StyleValue::get`), on the text written (through the remap) | the remaining covering style ops decide, one mark per restored op | the state: each character keeps its covering style ops |

**Provenance on restore.** When a step writes a value back (a map key, a
movable-list `Set`, a recreated movable-list element, a text style mark, a
move of a tree node or list element), the new op is recorded as restoring the
op that wrote the value. Without it the second of two undos saw its own undo's
op as the winner: A sets a1, B sets b, A sets a2 (or deletes the element), A
undoes twice, and the second undo wrote the pre-a1 value over B's `b`. For
trees: B moves a node to P, A moves it to Q, A undoes that (the node is at P
again, by an op of A), and A's undo of the node's creation deleted it
(`undo_leaves_a_position_an_earlier_undo_restored_for_a_peer`).

**This peer's other ops count as in effect.** An undo whose inverse changes
nothing visible (a delete of a deleted key, a set to the value the key already
has) writes no op, so the undone item's op keeps winning. An identity-only
check ("the winner is in the step") then made the next undo a no-op, and
dropped a redo item (`local_edit_fast_path::randomized_grouped_undo_redo_matches_oracle_without_checkout_regression`
with `counter`; `undo_after_an_undo_that_changed_nothing_still_reverts_my_earlier_write`,
`undo_of_a_delete_over_a_tombstone_still_records_a_step`). So the winner's
restore chain is followed to its end: the step may write when an op of the
chain is in the step, or the chain ends at an op of the step's peer. It may
not when the chain ends at another peer's op, including when this peer's undo
wrote that value back. Paused and excluded-origin local edits are composed into
the stacks as remote changes, so the map rebase below still leaves them alone.

### The ownership stage: `undo::ownership`

`LoroDoc::undo_internal_with` (`loro.rs`) holds a step to the rule with one
call, `ownership::decide`, on the step's final diff and movable-list inverses,
at the latest version, before anything is applied:

```text
undo_internal_with
├─ remap::ContainerView          which recreated containers the step follows
├─ ContainerView::rebase         inverse of the step, rebased over the later
│                                changes of the containers it writes
├─ movable_list::complete_anchors
├─ ownership::decide             the rule, once
│   ├─ rule 1 (ownership::keep_owned), per kind:
│   │       text_styles::restyle_text_diffs,
│   │       keep_owned_map_keys, keep_owned_tree_positions
│   ├─ rule 3: one LoserScan (for_each_possible_loser) for map keys,
│   │          list values and list positions; losers replace what the
│   │          diff / the inverses restore
│   └─ losing child containers are appended as copies
├─ movable_list::prepare         identity plans (Model::undo asks the same
│                                Ownership for each element it follows)
├─ apply (visible marks, native list plans, then apply_diff with deferred marks)
│   └─ Transaction::apply_local_op logs (new op, restored op)   rules 2 and 4
└─ on success: remaps and Provenance are written; on failure nothing is
```

`ownership::keep_owned` is rule 1 alone. `dead_steps::dead_step_inverse` calls
it (and `movable_list::prepare`) on a step's rebased inverse without applying
anything, to tell whether the step would still write: a second use of the same
stage, not a second rule
([undo-history-boundaries.md](undo-history-boundaries.md), "Dead steps are
skipped").

The pieces:

- `provenance::StepOps::new(&OpLog, IdSpan) -> Option<StepOps>` and
  `StepOps::contains(IdLp) -> bool`. A peer's lamports strictly increase with
  its counters, so the step is that peer's lamport range from its first to its
  last op. Two lamport lookups per step, no history scan.
- `provenance::ProvenanceCore::is_own_effective_op(&self, &StepOps, winner: IdLp)
  -> bool`: the rule. True when `winner`, or an op in its restore chain, is in
  the step, or the chain ends at an op of the step's peer; false when it ends
  at another peer's op. Each hop probes the restore table. A miss also checks
  the compacted text-style runs, if any, with a binary search.
- `ownership::Ownership { step, values, positions }`: the rule for one step.
  `owns_value(winner)` for map keys, list values and text styles;
  `owns_position(winner)` for list elements and tree nodes. Two `ProvenanceCore`
  tables inside `ProvenancePair { values, text_styles, positions }` because
  one movable-list insert is both an element's first value and its first
  position (while `text_styles: TextStyleCoverageIndex` only pairs with `values`).
  Op ids are unique across containers, so one table serves all containers of a kind.
- `ownership::Target::match_loser(&Op) -> Option<Target>`: the target a history
  op writes (`MapKey`, `ListValue`, `ListPosition`), and
  `ownership::for_each_possible_loser(oplog, step, deps, f)`: the ops that may
  have lost to the step. `LoserScan::want(Target) -> slot` and
  `LoserScan::run(..) -> Vec<Loser>` keep the highest losing op per wanted
  target in one pass. A new kind adds a `Target` variant and a `want` call.
- Recording (rule 2): the writer announces what its next op restores, and
  `Transaction::apply_local_op` logs `(new op, Restores { value, position })`
  (typed via `ValueRestoreTarget` / `PositionRestoreTarget`) for the op that is
  emitted (`txn::RestoreRecorder`). A write that emits no op (the value is
  already there) records nothing; a rolled-back scope drops its records.
  Announcing: `Transaction::with_restores` where the step holds the transaction
  (`movable_list::Plan::apply_native`, `text_styles::apply_marks`),
  `LoroDoc::with_undo_restores` from handler code (the map arm of
  `Handler::apply_diff`, with the diff entry's `idlp`),
  `LoroDoc::with_undo_tree_restores` in the tree arm (a tree diff item does
  not carry the op it restores, so the stage hands the transaction a table per
  node, `Transaction::record_restores`). Elements of a list recreated through a
  diff are read back and pushed (`LoroDoc::push_undo_restores`). After the step
  succeeded, `ProvenancePair::record_log` stores the log. Until 2026-11-30 each
  kind read the state after applying and compared winners before and after.
- Every value a step restores is logged, also inside a container the step
  recreates: one entry per restored map key, list element, and tree node. The
  winner check skips containers recreated from full contents. A hidden
  container that keeps its state still has winners to check.
- `ProvenancePair { values, text_styles, positions }` lives in
  `UndoManager::tables` (`UndoTables`), is counted in `undo_bytes`
  (`UndoManager::used_bytes()`), and is bounded/pruned via `PruneState` /
  `LinkState` during `UndoManagerInner::reconcile_tables` (and cleared when both
  stacks empty, on checkout while not paused, or on peer-id change). A text
  style records even a plain local source so later steps can distinguish
  an actual restore from another write of the same value. Other targets omit
  plain local restores unless chained. Single-winner targets supersede prior
  entries in O(1). Undoing and
  redoing a large recreated container still logs entries for the live restore
  chain while those steps remain on the stacks, subject to `max_undo_bytes`
  eviction.

**Covered text styles.** A restore can stop winning on every character and
still decide the style of a future insertion between its anchors. Repeated
undo/redo can leave many such restores of the same remote mark pinned by one
older undo step. Discarding all but the newest would lose the writer when a
late insertion lands inside an older pair of anchors.

`ProvenancePair::recheck_text_style_coverage` checks which older steps still
need that link. For a local winner a step needs it only if that step wrote
one of the ops in the restore chain. A remote winner must stay protected
from all older steps with overlapping anchors. Unknown steps and remapped
containers retain the conservative check.

After chain compression, `ProvenanceCore::compact_pinned_styles` shares a link
only for restores whose own counter windows have expired, which point directly
to the same original op and depend on identical still-live pins. These pins
can only expire. A `PinnedStyleRun` records the first and last Lamport and the exact
spacing between writes by one peer. Only ids actually added to the run match.
Gaps of a different size start a new run. Unpaired and out-of-order writes keep
ordinary links. The first link owns the pins and expires with the run. A new
restore referencing a compacted op copies its source directly so it survives
the old pins' eviction.

When several writers alternate on adjacent characters, their repeated writes
can form interleaved runs. `ProvenanceCore` stores up to four lists, each
sorted and disjoint internally. Four accommodates three writers and a second
pin set for one of them while bounding a lookup after a hash miss to four
binary searches. Each list can remember one unpaired id. If all lists are
busy, the least recently extended list forgets that pairing candidate.
Its hash entry and all existing runs remain intact. Replacement only affects
compression. Out-of-order ids, changing gaps, or more than four interleaved
sources can still require space proportional to the number of pinned restores.
Both list and run capacity count toward `max_undo_bytes`.

**Tree positions.** A tree diff item says where a node goes, not which op put
it there before. So the op that placed a node is noted when the inverse is
made: `txn.rs` `tree_op_inverse` reads `TreeState::get_last_move_idlp` before
the op (O(1), kept in `tree_revive::Marks`), and a step that checks out reads
it at the span's deps (`UndoCheckout::placed_at_deps`); verification
compares the two. The last item of a node in a step's diff is the one that
puts it where it was at the step's deps, and gets that op as what it restores.
For a step of several spans the oldest span's deps are used. The stage hands
the transaction a table per node as the diff names it
(`ownership::TreeRestores`, `Transaction::record_restores`), and the tree arm
of `Handler::apply_diff` announces it for the node's move, revival or creation.

A tree recreated under a fresh id comes back whole, like a recreated map.
Every node is included, whoever placed it
(`undo_of_deleting_a_tree_container_keeps_other_peers_nodes`). Its nodes are
made anew, by this peer's ops; each is recorded as restoring the placement the
dead original still has in the state, so a peer's place stays theirs through
the recreation (`undo_keeps_a_peers_position_inside_a_recreated_tree`).

The map check reads the winner on the container the write lands on. When an
earlier undo recreated a deleted child map, the diff names the original and
the write goes to the copy (`remap::ContainerView`,
[movable-list-apply-diff.md](movable-list-apply-diff.md), "Remaps are followed
lazily"). Another peer may have written the copy since, so its winner is what
counts. Skipping remapped containers let an undo of an older edit revert B's
value on the copy (also on main before #1358;
`undo_checks_the_winner_on_a_recreated_child_map`). Containers that are
deleted now (a removed child map, a deleted tree node's metadata) are skipped:
the step restores them whole, reverting the deletion it wrote, and the
contents return with it, whoever wrote them
(`undo_of_a_tree_node_deletion_restores_remote_meta`).

**Finding the losing writes.** A write that lost to an op of the step has a
lower lamport than that op, and is not in the step's deps. Each peer's
lamports grow with its counters, so for every other peer these are a prefix of
its ops after `deps`, up to the step's last lamport. `for_each_possible_loser`
visits those ops once per step for all the step's targets (the change store's
`iter_changes`; no history cache or diff calculator is built), skipping a peer
whose first op after `deps` is already past the step. The scan keeps only the
highest id per target and reads each found op's value once at the end. A loser
is used when it outranks the deps value. Provenance then records the restored
op as that peer's, so a later undo leaves it alone and only the redo of this
undo puts this peer's value back. Cost
(`crates/loro/examples/undo_concurrent_map_bench.rs`, release, one undo):
nothing is read when no other peer wrote in the window. With 100k other-peer
ops in the window (the worst case) the undo takes about 1 ms instead of
0.07 ms (about 8 ns per scanned op). With 100k ops before the step's deps or
after the step, the difference is within noise (at most 0.01 ms).

**A losing child container comes back as a copy.** A map or movable-list op
can only hold the child it creates: the binary encoding writes a container
value as its type (`encoding/value.rs`, `LoroValue::Container`), every replica
derives the child's id from the writing op's id, and JSON import rejects any
other id (`validate_json_created_container_id`). A new op therefore cannot
point a key or an element at B's original child, and a replaced child never
becomes a value again ([dead-container-cache.md](dead-container-cache.md)). So
the target gets a new child holding the loser's current contents
(`ownership::append_copies`, `DocState::full_states_below`, parents first,
appended to the step's diff), and the remap maps the loser to the copy, as
undo does when it recreates a deleted child. "Current" includes what the
loser's writer added after losing, as far as this peer has imported it
(`undo_lets_a_concurrent_losing_child_container_decide`,
`undo_lets_a_concurrent_losing_list_child_container_decide`,
`a_losing_child_container_comes_back_with_its_writers_later_edits`). Edits
made to the original after the copy exists stay in the dead original. Keeping
the original id would need a format change (an op that names an existing
container).

Limits: mergeable children are not restored this way (the deps value stays).
When an undo's inverse for a key is empty, because the deps value equals the
current one, no diff entry exists for the key and a losing concurrent write is
not consulted. A tree node's losing concurrent move is not replayed. For a
step of several spans the tree placement of the oldest span's deps is recorded
for every move of the node in the step.

### The transform still picks the value

`DiffBatch::transform_inverse` adjusts positions and values for later edits.
`UndoCheckout::fold` handles the edits between runs. `ContainerView::rebase`
handles the final changes for both recorded and replayed steps. Text, list and tree inverses take priority there, but a
map inverse drops every key the later diff wrote. The helper decides *whether*
a key is written; this rebase decides *which value*. In a grouped item where B
wrote `k` between two of A's spans and the second span wrote `k` again,
undoing the item must restore B's value, which only the rebase provides. The
rebase of the stack's remote diff over a step just applied
(`transform_remote_over_step`) keeps map keys: `before_diff` passes the step's
untransformed inverse, and dropping a key both wrote let the next item in the
same stack row clobber the remote value. Paused and excluded-origin local
edits are composed into the stacks as remote changes, so for maps every case
known so far is also caught by the rebase. The helper is the authoritative
check, and the provenance record is what later steps need.

**Which state comes back.** A child disappearing from public events says
nothing about whether its contents still exist. `state::Recovery::child`
classifies a missing parent link. `DocState::recovery` checks the chain up to
the root. A recreated ancestor also gives its descendants new identities.

| Missing link | What undo uses | Changes used for positions |
| --- | --- | --- |
| Tree node or mergeable key | Same child, including edits made while hidden | All actual changes |
| Ordinary map or list child | Fresh child with the content at removal | Changes included in the copy |
| Movable-list child | Same original if a move revived it, otherwise a fresh copy | Original and copy have separate histories |

A public event supplies full content when a child returns. `KeptChange`
says how much of it actually changed. A peer can move a list item back
without inserting a single character into its text. Both direct events
and catch-up after detachment must record that return even if the text
did not change (`DocDiff::changes_for_undo`, `DiffBatch::record_changes`).

**When to choose the target.** `UndoCheckout::inverse` reads each run at
its historical version with `Recording::History`. Collect list identities
and tree placements there. Fold runs as they arrive until a revival needs
the current state. `LoroDoc::with_undo_history` restores the version and
attachment state on success and error. Only then may
`UndoCheckout::select_changes` ask which container the step writes.
If an earlier undo already made a live copy, that copy has the text.
Applying its full contents again duplicates the text. Resolve through
the same `ContainerView` as the final transform.

**Rebased over what happened to the container the step writes.** When a
step follows a copy, `ContainerView::rebase` uses the
copy's history for the last transform. `ContainerView::onto_copies` also
re-keys the inverse used to adjust older rows. The step that made a copy
excludes its full content from that adjustment (`recreated` in
`undo_internal_with`).

For example, a peer adds P before removal and Q while the movable-list
child is hidden. The original holds both P and Q. Undo of the removal
creates a child with only P. `DiffBatch::before_hidden` saves the row's
changes up to removal on the first hidden edit. `changes_for_target` supplies
that prefix both when building the copy and when initializing its history
(`Stack::copy_recorded_changes`). Omitting the first check can drop a
restored map key that a peer edited on the hidden original. Omitting the
second can shift the next undo to the wrong character. The original keeps
the whole row in case a move brings it back.

A peer can bring the original back between two local deletions. On undo
of the second deletion, the copy includes edits from the first hidden
interval. All older rows on the performing stack predate this deletion.
Only the row being undone can have later edits to exclude. Test both a
single row and a row break, with direct import and detached catch-up
(`undo_an_older_removal_after_the_revived_item_was_copied`).
See `undo_deleted_containers.rs` and
[movable-list-apply-diff.md](movable-list-apply-diff.md).

**Changes that reached the state without an event.** The stacks learn of
changes from events: local commits and imports. The state can also move with
no such event. An import into a detached document (`detach()`, or a checkout
to an old version) emits none and shows up when the document is attached
again, in a checkout event that an unpaused manager answers by clearing its
stacks and a paused one ignores (composing a way there and a way back would
not cancel out).

So the manager does not rely on any entry point to report this. It keeps the
state version its stacks are in sync with (`UndoManagerInner::in_sync_with`):
each local-commit and import event moves it (`UndoManagerInner::observe`), and
it is compared with where the state actually is

- when an event arrives that starts from another version (its `state_from`,
  see "Where an event starts" below), and
- before every undo/redo and on `resume()` (`UndoManager::catch_up`).

If the state is *ahead* of it (it holds everything it held then), the stretch
in between was missed, and it is read from history once
(`LoroDoc::diff_events(from, to)`, a checkout there and back) and composed
onto the stack row that was current when it happened:

- found before an undo/redo or on resume, that is the last row, and it is
  composed right away;
- found when an event arrives, the event must not be recorded before it, but
  history cannot be read inside an event callback. Both stacks note the stretch
  and close their last row (`Stack::seal_missed_changes`, `Stack::missed`), so
  the event and what follows go to a new row, and `catch_up` composes the
  stretch onto the closed row later.

Two separate periods away are two stretches; each distinct one is read once.

An open transaction's ops are already in the state, but they are not such a
stretch: their commit reaches the manager as a local event, recorded or (while
paused) composed. So `catch_up` measures the state only up to where the open
transaction began (`Transaction::frontiers`); reading the ops there as well
composed them twice, and a later undo reverted the wrong positions
(`resume_with_an_open_transaction_does_not_read_its_ops_as_missed`,
`tests/undo_catch_up.rs`). Nor does it read any stretch while a transaction
is open: `diff_events` commits it first, so its ops would be recorded while
`in_sync_with` is set to where it began. The stretches stay noted for the next
undo/redo, which commits before catching up
(`resume_with_an_open_transaction_and_a_stretch_to_read`).

The read checks the document out and back, so it runs under the writer gate
(`LoroMutex::lock_exclusive`, [undo-atomicity.md](undo-atomicity.md)): an
undo/redo holds it already, and `resume()` takes it for the catch-up. Without
it two managers resumed on two threads could leave the document detached (the
second `diff_events` started between the first one's release of the
transaction lock and its re-attaching, and took the document for a detached
one); `concurrent_resumes_leave_the_document_attached`
(`undo/dead_steps_tests.rs`) runs that.

When a read fails (a manual transaction is open: `diff_events` returns
`DuplicatedTransactionError`), nothing is lost. A stretch found by `catch_up`
itself is not noted and `in_sync_with` stays, so the next call finds it again.
A stretch an event had queued in `Stack::missed` stays queued. An undo/redo
returns the error; `resume()` ignores it and leaves the stretch for the next
undo/redo to retry.

**An import that changes nothing visible is not a missed stretch.** In
ordinary online collaboration an import can move the state's version and
change nothing: every op in it loses (a concurrent move by the peer that loses
the tie, a map write below the current one). Its diff is empty, so no event
is emitted, and the version comparison alone would take it for a stretch to
read from history on every such import, at a cost that grows with the history
(measured before this was handled: 5 ms per undo at 1.2M ops, 10 ms at 2.4M).

`DocState` therefore remembers the versions of the last run of moves whose
diff was empty (`DocState::unreported_moves`, noted in `apply_diff` and
`commit_txn`; a run goes on while the next such move starts where the last one
ended, and keeps at most 32 versions). The state was at each of those
versions, with the same content. When the manager finds its version behind, it
first asks whether its version and the state's are both versions of that run,
in that order (`DocState::moved_without_visible_change`). If so there is
nothing between them, and it is in sync again without reading anything.

The run keeps the last 32 versions (`UNREPORTED_MOVES`, `state.rs`). After
more than 32 consecutive imports that change nothing visible, with no undo/redo
and no event for the manager in between, the manager's version has left the
window: the check fails and the next undo/redo reads the stretch from history
once. The stretch is short, so that undo takes about 0.1 ms instead of
0.065 ms on a 1.2M-op history (75-85 µs instead of 36-40 µs on an empty one;
`crates/loro/examples/undo_dead_steps_bench.rs`, "undo after 40 in a row").
The result is still correct, and the read brings the manager back in sync, so
the following undo reads nothing.

Only exact versions of the run count. A version that merely lies between two
of them is not one: A inserts `X` (the manager is in sync at `XPab`), pauses
and checks out the older `Pab`; B deletes `X`; A reconnects. The checkout
back goes from `Pab` to `Pab` with an empty diff, and `XPab` lies between
those two versions, but the state was never there in that move. The stretch
from `XPab` to now holds B's deletion and has to be read; skipping it made the
undo delete `P`
(`undo_catches_up_when_the_state_returns_to_content_it_had_before`).

**Where a local commit ends.** The state version passed to
`DocState::commit_txn` is the commit's last op. `UndoManager` selects that
peer's head from `DocDiff::to`. A detached editor may have other heads in
the log that its state has not seen. A queued event may arrive after a
subscriber has already checked out a preview. Taking that preview as the
commit version would make catch-up count the intervening import twice.
See `queued_local_commit_keeps_its_version_across_a_preview`.

**Where an event starts.** A stretch that was missed before an event has to
be noted when the event arrives, so the manager compares its version with the
state's version *right before the event's first change*
(`DocDiff::state_from`: the version before the applied diff, or a
transaction's start). `DocDiff::from` is not that: it is the version after the
previous recorded event, so a silent move in between (the empty checkout
above) left it equal to the manager's version, and a local or remote edit
right after a reconnect hid the stretch for good.

Tests: `undo_after_an_import_with_no_visible_change_reads_no_history` (the
diff calculator stays untouched), the ignored timing guard
`undo_after_an_import_with_no_visible_change_on_a_large_history`
(`movable_list_undo_perf.rs`: under 1 ms and flat from 0 to 2.4M history ops),
and `crates/loro/tests/undo_catch_up.rs`: the case above with nothing, a
remote edit, a paused local edit or a recorded local edit after the
reconnect, and `two_managers_catch_up_each_on_its_own` (two managers on one
document, one resumed and undoing before the other; with
`LORO_VERIFY_UNDO_LOG` every undo also checks the document out and back, which
adds versions to the run).

Why a step is not rebased over a plain version diff from its last op to the
current version instead: that diff also holds this peer's own later undo/redo
pairs, and a deletion followed by its re-insertion does not cancel in a
positional diff (`undo_sub_sub_container` then redid a deletion as nothing).
A row holds the changes after its items that are not this manager's own
steps: import events, local commits it does not record (paused, or an excluded
origin), and caught-up stretches. It is rebased over own undo/redo steps one
by one.

Tests: `undo_of_an_old_child_edit_reaches_the_copy_after_the_original_came_and_went`
(scalar, map, nested map, mergeable map), `..._old_text_edit_...`,
`undo_on_a_copy_is_rebased_over_changes_that_arrived_while_paused_and_detached`
(text, list, movable list; grouped; attached and paused+detached),
`undo_on_a_copy_is_rebased_over_changes_made_to_the_original_before_it_was_copied`,
`undo_is_rebased_over_changes_that_arrived_while_paused_and_detached`,
`undo_catches_up_with_changes_it_got_no_event_for` (`detach()` and checkout,
`resume` before and after attaching),
`undo_in_detached_editing_ignores_an_import_that_did_not_reach_the_state`.

Before 2026-11-26 maps used the same `left_prior = true` as text, so undoing
`set("k")` deleted a peer's later write to `k`, and redo wrote the undone value
back over one.

A concurrent write that lost to the undone op is brought back for maps, tree
metadata, movable-list values and positions, and text styles (rule addition 1,
above). Tests: `crates/loro/tests/undo_map_remote_overwrite.rs` (cases a, b
and c per container kind, both rule additions),
`crates/loro/tests/undo_tree_subtree_revive.rs` (tree positions),
`undo::provenance::tests` and `undo::ownership::tests`.

## Movable lists

Movable-list undo keeps its identity plan (`undo/movable_list.rs`,
[movable-list-apply-diff.md](movable-list-apply-diff.md)): removed elements are
recreated with fresh ids (restoring the original id would need a `Move` whose
`from` names a live item, which a step after the deletion cannot have; the
tracker would delete another element's item). What changed is where the plan's
inputs come from. `RecordedInverse` (`undo/movable_list.rs`) reads, while the op
is applied, the element snapshots `Snapshot::capture_span` took by checkout
before and after the span, and the first `RECORDED_CANDIDATES` (2) anchor
candidates on each side (`MovableListState::walk_user`: one query, then
neighbouring leaves). `complete_anchors` still extends a search through history
when none of them survives. `RecordedInverse::to_inverse` gives the same
`Inverse` the checkout produced; `positional_diff` builds the positional list
diff only when the step is undone.

Each record keeps one pair of anchor searches (`sides`; the targets are one
contiguous range), expanded to one pair per target in `to_inverse`, as the
checkout's capture has them.

Recorded: one insert, delete (at most `MAX_RECORDED_DELETE` = 64 elements),
move or set per list per step; several inserts; one deletion the list split into
several ops (dead items between), joined into the original range
(`merge_deletes`). A list created by the span itself is marked not alive before
it, as the checkout saw it. Other combinations, and deleting or setting a child
container, still check out.

One intended difference: on a shallow document a checkout rebuilds an element's
value id from the retained history, and a set trimmed before the shallow root
leaves it with another op's id; the identity plan then issued a set that changed
only the value id. The recorded snapshot reads the live state, so that set is
gone. The verification skips value ids on shallow documents
(`assert_same_inverses`).

## Cost

`crates/loro/examples/undo_cold_bench.rs` (first undo after opening from a
snapshot): 1M-char text 0.29 -> 0.06 ms and +1.2 MB -> +221 bytes resident;
10k child maps 6.5 -> 0.04 ms and +5.5 MB -> +484 bytes; 10k-node tree
10.6 -> 0.06 ms and +5.6 MB -> +451 bytes; 40k-node tree 70-81 -> 0.10 ms and
+22.7 MB -> +451 bytes; 100k-element movable list 0.30-0.33 -> 0.09 ms and
+2.4 MB -> +432 bytes. Recording while an undo manager is
attached (`undo_edit_overhead_bench`, one commit per op): typing about
+0.4 us/op, deleting about +1 us/op (reading the deleted text and styles), map
writes about the same, movable-list moves and deletes about +1.2 us/op.
Nothing is recorded without an undo manager.

What a record keeps counts: an item's inverse, the values it restores and the
map values it compares against included, is part of `undo_bytes` (so
`max_undo_bytes` evicts it), and the inverses of an open transaction are part of
`uncommitted_txn_bytes` (`crates/loro/tests/undo_recorded_inverses.rs`).

## Not recorded yet (undo checks out, as before)

Each of these makes the step's first use pay for the whole history
([undo-tree-revive.md](undo-tree-revive.md), "Cost"). By shape, with where the
decision is taken:

| Shape | Where | Why it is not recorded |
| --- | --- | --- |
| A text with both inserted and deleted text in one step, also composed across a group | `DiffBatch::has_mixed_text_edits` in `build_local_inverse` and `LocalInverse::seal` | The composed delta is correct but a checkout may split it differently around styles; the comparison is not modelled |
| Text marks and unmarks | `local_op_inverse` has no arm for `EventHint::Mark` | The inverse is the previous style of each character in the range, per style key |
| Movable list: several kinds of op on one list in a step, more than `MAX_RECORDED_DELETE` (64) deleted elements, deleting or setting a child container, a list edited by two commits of a merged item | `movable_list_op_inverse`, `build_local_inverse`, `LocalInverse::seal` | The identity plan's snapshots are taken around one op |
| Deleting a map key or list item that holds a child container | `plain_op_inverse_diff` (`Container`/`Binary` values) | The undo would revive the child with its full state; unlike a tree node, a regular child is recreated under a new id |
| Anything touching a mergeable container, or a mergeable marker | `build_local_inverse`, `build_compact_local_inverse` | Whether a checkout reports a mergeable child depends on its parent's marker |
| A tree move into or out of a deleted parent | `tree_op_inverse` | The node is deleted or revived by the move; its event shape differs from a move |
| A movable list, counter, nested tree or unknown container edited inside a subtree that the same step deletes | `tree_revive::Marks::resolve` | See undo-tree-revive.md |
| Rolled-back transaction batches | `Transaction` rollback sets `LocalInverseRecorder::Off` | The recorded ops no longer match the committed ones |
| Items whose ops are interleaved with other peers' ops (more than one span) | `undo_internal_with` (`spans.len() == 1`) | `UndoCheckout::fold` transforms each span over the ops between spans, which it reads by checkout |

## Verification

`crate::undo::verify_recorded_inverses()` is on in this crate's tests and in debug
builds with `LORO_VERIFY_UNDO_LOG` set. Then the movable-list scopes are read from
history and must match the records (`records_match_scopes`; when they do not,
as for deletes trimmed by a shallow root, the step checks out), and every undo
that uses a recorded inverse also checks out and asserts both diffs mean the
same changes
(`assert_same_undo_diff`: checkouts split inserted text at chunk boundaries and
may keep a delete apart from the insert after it, which apply and transform the
same). Run the undo suites in `crates/loro/tests`, `crates/loro-internal/tests/undo.rs`
and `crates/fuzz/tests/undo.rs` with it set after changing any of the above.
