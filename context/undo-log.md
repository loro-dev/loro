# Undo Without Checkouts: Recorded Inverses

Verified against code 2026-11-30.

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
(`LoroDoc::undo_internal_with`, the `calc_diff` closure). A user who never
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

**Rule.** An undo or redo step may revert an op only if this peer wrote it
in the step, and it is in effect now (the winning op of its target). If
another peer's op wins the target, the step leaves the target alone (a no-op
for it, not an error). An op an undo/redo wrote to restore an earlier value
keeps that value's provenance, so later steps still treat another peer's
restored value as that peer's. Decided by the repo owner on 2026-11-30 for
every container kind; loro-dev/loro#1358 implements it for maps, tree
metadata and movable-list values.

**"Own".** The ops of the step's `IdSpan`: the counter span of the peer that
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

**Per container kind:**

| Container | Target | Winner compared ("in effect") | What undo restores |
| --- | --- | --- | --- |
| Map, tree node metadata (a map) | key | `MapState::get_map_value(key).idlp()` (LWW), on the container written (through `container_remap`) | the highest of: the value at the step's deps, and other peers' writes that lost to the step (`let_remaining_writes_decide`) |
| MovableList | element value | the element's `value_id` (last `Set`, or its insert) | the highest of: the value before the step, and other peers' `Set`s that lost to it (`let_remaining_writes_decide`, via `movable_list::want_losing_sets`/`take_losing_sets`) |
| MovableList | element identity/position | element id and its move op; loro-dev/loro#1353 | (#1353) |
| Rich text | style key on each character | the covering style op that wins (`StyleValue::get`), on the text written (through `container_remap`); `undo::text_styles`, loro-dev/loro#1357 | the remaining covering style ops decide (the latest one outside the step, including a concurrent write that lost), one mark per restored op |

**Provenance on restore.** When a step writes a value back (a map key, a
movable-list `Set`, a recreated movable-list element), the new op is recorded
as restoring the op that wrote the value. Without it the second of two undos
saw its own undo's op as the winner: A sets a1, B sets b, A sets a2 (or
deletes the element), A undoes twice, and the second undo wrote the pre-a1
value over B's `b`.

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

### The helper: `undo::provenance` (`crates/loro-internal/src/undo/provenance.rs`)

- `StepOps::new(&OpLog, IdSpan) -> Option<StepOps>` and
  `StepOps::contains(IdLp) -> bool`. A peer's lamports strictly increase with
  its counters, so the step is that peer's lamport range from its first to its
  last op. Two lamport lookups per step, no history scan.
- `Provenance::is_own_effective_op(&self, &StepOps, winner: IdLp) -> bool`:
  the rule. True when `winner`, or an op in its restore chain, is in the step,
  or the chain ends at an op of the step's peer; false when it ends at another
  peer's op. One hash probe per restore in the chain.
- `Provenance::record_restore(&mut self, written: IdLp, restored: IdLp)`: call
  only when the step's write changed the target's winner (a new op). A new op's
  lamport is above everything it restores, so chains descend and terminate;
  anything else is an internal bug and panics.
  `Provenance::record_restore_if_changed(&mut self, before: Option<IdLp>,
  after: IdLp, restored: IdLp)` records only when `after` differs from
  `before` (the target's winner before and after the step's write).
- `resolve_remap(&container_remap, &ContainerID) -> &ContainerID`: the
  container a write lands on, through earlier undos' recreations.
- Map glue in `LoroDoc::undo_internal_with` (`loro.rs`):
  `keep_own_effective_map_writes(doc, &mut diff, &step, &provenance,
  container_remap) -> Vec<MapWrite>` runs on the step's final diff after
  returning to the latest version; it drops a key whose winner fails the rule
  and remembers the rest. `record_map_restores(doc, writes, &mut provenance)`
  runs after the step applied.
- Rule addition 1: `let_remaining_writes_decide(doc, &mut diff, &mut writes,
  &mut movable_inverses, &step, deps)`, called once per step just before
  `movable_list::prepare`. It fills one `LoserScan` with the map keys
  (`want_map_key`) and the movable-list elements whose value a span changed
  or removed (`movable_list::want_losing_sets` → `want_list_elem`), runs one
  scan (`LoserScan::run(&OpLog, &StepOps, deps) -> Vec<Loser>`, the highest
  losing op per slot), then replaces each restored map value, and each
  inverse's starting value (`movable_list::take_losing_sets`), with a loser
  that outranks it. The plan's `Set` or recreating `Place` then writes and
  records that value. Any other target kind should add a `want_*` slot to the
  same scan.
- MovableList: `movable_list::prepare(.., &step)` passes the step to
  `Model::undo`, which checks `is_own_effective_op(step, element.value_id)`
  before a `Set`; `Plan::apply_native` (`Set`, recreating `Place`) and
  `Plan::apply` (recreated lists) call `record_restore`.
- Rich text: `text_styles::restyle_text_diffs(.., &step, &provenance, ..)` runs
  on the step's final diff for every text the step's style ops mark or the
  diff styles, on the container actually written (after `container_remap`).
  A key whose winner fails the rule is left alone; a winner in the step is
  removed and the remaining ops decide (the latest covering op outside the
  step, or no style), written as one mark per range and restored op
  (`apply_style_marks`, so adjacent restores of different writers stay
  separate ops); each mark that writes an op is recorded as restoring its op
  (`record_style_restores`, ids taken when the mark is applied). A winner that is another op of
  this peer keeps the transformed attribute (text an earlier undo/redo
  re-inserted). See [undo-text-styles.md](undo-text-styles.md).
- The `Provenance` lives in `ElementRemap::provenance` (`UndoManager::element_remap`),
  so a failed step rolls it back with the element ids. It grows by one entry
  per restored value, like the element id map.

Movable-list element identity (loro-dev/loro#1353) must use the same
`StepOps` and `Provenance` instead of its own comparisons.

The map check reads the winner on the container the write lands on. When an
earlier undo recreated a deleted child map, the diff names the original and
the write goes to the copy (`container_remap`). Another peer may have written
the copy since, so its winner is what counts. Skipping remapped containers let
an undo of an older edit revert B's value on the copy (also on main before
#1358; `undo_checks_the_winner_on_a_recreated_child_map`). Containers that are
deleted now (a removed child map, a deleted tree node's metadata) are skipped:
the step restores them whole, reverting the deletion it wrote, and the
contents return with it, whoever wrote them
(`undo_of_a_tree_node_deletion_restores_remote_meta`).

**Finding the losing writes.** A write that lost to an op of the step has a
lower lamport than that op, and is not in the step's deps. Each peer's
lamports grow with its counters, so for every other peer these are a prefix of
its ops after `deps`, up to the step's last lamport. `LoserScan::run`
scans those ops once per step for all the step's map keys and movable-list
values (the change store's `iter_changes`; no history cache or diff
calculator is built), skipping a peer whose first op after `deps` is already
past the step. It keeps only the highest id per target while scanning and
reads each winner's value once at the end. A loser is used when it outranks
the deps value. Provenance then
records the restored op as that peer's, so a later undo leaves it alone and
only the redo of this undo puts this peer's value back. Cost
(`crates/loro/examples/undo_concurrent_map_bench.rs`, release, one undo):
nothing is read when no other peer wrote in the window. With 100k other-peer
ops in the window (the worst case) the undo takes 0.86 ms instead of 0.07 ms
(about 8 ns per scanned op). With 100k ops before the step's deps or after the
step, the difference is within noise (at most 0.01 ms).

**A losing child container comes back as a copy.** A map op can only hold the
child it creates: the binary encoding writes a container value as its type
(`encoding/value.rs`, `LoroValue::Container`), every replica derives the
child's id from the writing op's id, and JSON import rejects any other id
(`validate_json_created_container_id`). A new op therefore cannot point a
key at B's original child, and a map's replaced child never becomes its
value again ([dead-container-cache.md](dead-container-cache.md)). So the key
gets a new child holding the loser's current contents
(`DocState::full_states_below`, parents first, appended to the step's
diff), and `container_remap` maps the loser to the copy, as undo does when it
recreates a deleted child (`undo_lets_a_concurrent_losing_child_container_decide`).
Keeping the original id would need a format change.

Limits: mergeable children, and movable-list values that are child
containers, are not restored this way (the deps value stays). And when an
undo's inverse for a key is empty, because the deps value equals the current
one, no diff entry exists for the key and a losing concurrent write is not
consulted.

### The transform still picks the value

Step 3 of `undo::undo` rebases the inverse over what happened after the span
(`DiffBatch::transform_inverse`): later ops between spans, then the stack's
composed remote diff. Text, list and tree inverses take priority there, but a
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

Before 2026-11-26 maps used the same `left_prior = true` as text, so undoing
`set("k")` deleted a peer's later write to `k`, and redo wrote the undone value
back over one.

A concurrent write that lost to the undone op is brought back for maps, tree
metadata and movable-list values (rule addition 1, above). Tests:
`crates/loro/tests/undo_map_remote_overwrite.rs` (cases a, b and c per
container kind, both rule additions) and `undo::provenance::tests`.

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
| Items whose ops are interleaved with other peers' ops (more than one span) | `undo_internal_with` (`spans.len() == 1`) | `undo::undo` transforms each span over the ops between spans, which it reads by checkout |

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
