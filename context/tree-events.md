# Tree Events

Verified against code 2026-12-29.

Tree events (`TreeExternalDiff::{Create, Move, Delete}`) describe only the
alive tree, the nodes reachable from the root. Applied in order, the events of
one batch must turn the alive tree before it into the alive tree after it:

- `Create` for every node that becomes alive, including each node below a
  node that leaves a deleted subtree (the subtree comes back with it);
- `Delete` only for the root of a subtree that stops being alive: it stands
  for the whole subtree, with no `Delete` for the descendants;
- no event for changes inside deleted subtrees;
- every `index` / `old_index` is valid when the events are applied in order.

`trigger_on_new_container` (`crates/loro-internal/src/state.rs`) sends the
metadata map of each `Create` target as a new container, so a revived node's
metadata arrives in map events right after the tree events.

## Two ways to build the events

`TreeState::apply_diff_and_convert`
(`crates/loro-internal/src/state/tree_state.rs`) gets a diff whose shape
depends on the mode returned by `TreeDiffCalculator::calculate_diff`
(`crates/loro-internal/src/diff_calc/tree.rs`):

- `DiffMode::Checkout` (checkouts and concurrent imports): the calculator
  classifies each item against its own cache (`TreeDeltaItem::new`:
  `Create`, `Move`, `Delete`, `MoveInDelete`, `UnCreate`) and follows every
  `Create` with its current subtree (`TreeCacheForDiff::push_children_creation`).
  The state only converts items.
- `DiffMode::Linear` and `DiffMode::ImportGreaterUpdates`: the items are the
  raw ops, sorted by lamport. `TreeInternalDiff::Create` / `Move` only name
  the op type, not what happens to the alive tree. The state classifies each
  op by whether the target is alive before and after it
  (`TreeState::apply_raw_move_and_convert`) and, when a node that existed
  becomes alive, pushes a `Create` for its subtree from the state's children
  lists (`TreeState::push_subtree_creation`). A `Create` or `Move` that leaves
  the node alive where it was produces no event.

Before 2026-09-30 the raw path treated a `Move` that revived a node as a
single `Create` and a `Create` op as a `Create` whenever its parent was
alive, so (loro-dev/loro#1157):

- the nodes below a node moved out of a deleted subtree got no `Create`;
- in `Linear` mode a move of an alive node under a deleted one emitted
  nothing instead of `Delete`;
- in `ImportGreaterUpdates` mode a `Create` op skipped the cycle check that
  `apply_diff` applies, so the state could differ with and without a
  subscriber.

The raw path only runs when the op log has no concurrency with the current
state (`Linear`), or when the new ops all follow the state's version
(`ImportGreaterUpdates`), for example a peer that only receives updates. Two-
or three-peer repros that sync both ways usually take the `Checkout` path.

## Net diffs

`revert_to` and `LoroDoc::diff` (`Recording::is_net`) report how two versions of
a tree differ, not each op between them. `TreeDiffCalculator` then records only
the old placement of the nodes the transition touched (`Record::OldPlacements`)
and `net_items` (`diff_calc/tree/net.rs`) builds the items from the two trees.
Checkout and import events and undo's own checkouts still step through the ops.

Until 2026-12-29 they stepped as well. A node created and deleted between the two
versions came as `Create` + `Delete`, and `revert_to` wrote both as ops. The next
revert had to go back through those too, so the ops doubled with each one
(1, 3, 7, ..., 65535 after 16), even with the document already at the target.

The rules of the events above hold, and in addition:

- A node that is in the same place in both versions has no item, whatever
  happened in between, so its metadata is reported as a plain change.
- Each other node has one item at most. New places come before deletions, and
  parents before children, so no step makes a cycle (a parent and child that trade
  places) or deletes a node that survives elsewhere.
- One exception: a hidden child that the target lacks, below a deleted node that
  the target shows. Moving the parent back brings the child back, so it has a
  `Create` and a `Delete`. The deletion is written once; after it the child is
  deleted by itself and does not come back again.
- `TreeDelta::net` makes the state drop the event of a move that only changes
  which op placed the node.

The order of siblings with the same fractional index (two peers created a node at
the same place) comes from the ops that placed them. A revert writes new ops, so
`revert_to` reads these groups at the target (`tied_tree_siblings`) and places the
siblings that belong behind a rewritten one again
(`TreeHandler::restore_tied_order`). `apply_diff` does not do this.

What does not grow, and was left as it is: undo and redo. A step only covers its own
ops, so a node it creates and deletes costs the same ops each time. Text and map
changes are compared by op rather than by value: reverting to the same version
twice writes the same map value or text again, a constant number of ops.

Tests: `crates/loro/tests/tree_revert_op_count.rs`
(`TREE_REVERT_SEEDS=0..3000` for a wider sweep).

## Re-sent metadata is not a change

A concurrent import's `Checkout` diff retreats every op from the window's
lowest lamport, so a local node created concurrently with the import is
deleted and created again in the same event, and its metadata map and the
containers in it are re-sent with their full state. The node kept its id
and that state, so for an import `DocState::apply_diff` marks the metadata
map of every tree `Create` as kept (`KeptChange`, see
[mergeable-containers.md](mergeable-containers.md)). Subscribers still get
the full state. The undo manager transforms its steps against the actual
change (`ContainerDiff::change`), so the re-sent text no longer shifts a
local step's positions (loro-dev/loro#1310). Checkout diffs that are
applied to the same doc as new ops (`revert_to`, undo; `Recording::changes_only`)
mark those maps as kept as well: the node is moved back with the state it has,
so only what changed between the two versions is applied to it
([undo-tree-revive.md](undo-tree-revive.md)).

## Local events are different

Local tree ops build their events from `EventHint::Tree` in
`crates/loro-internal/src/handler/tree.rs` and do not go through
`apply_diff_and_convert`. The local API allows creating under, moving into and
moving out of deleted nodes, and those hints still use the shapes of alive
nodes (`Create` under a deleted parent, `Move` with a deleted `old_parent`).
The undo manager inverts those events, so changing them is a separate change.
The one exception is `TreeHandler::revive_for_apply_diff` (below): its hint,
`EventHint::TreeRevive`, has a `Create` for each node that comes back and the
full state of their metadata, read with `DocState::full_states_below`.

## Tests

- `crates/loro/tests/tree_revival_events.rs`: a mirror rebuilt only from
  events (children lists and metadata) is compared with the state after
  imports: the repro blobs from the issue, `Linear` and
  `ImportGreaterUpdates` revivals, a move into a deleted subtree, an undone
  delete, and `random_sync_events_rebuild_the_tree` (random tree edits on
  three peers plus two observers that only import; wider sweeps with
  `TREE_EVENT_SEEDS=0..3000 cargo test --release -p loro --test tree_revival_events`).
  Local edits reset the mirror (see above).
- `crates/loro-wasm/tests/tree_revival_events.test.ts`: the two `Linear`
  cases through `loro-crdt`.
- The fuzz `Actor` tracker (`crates/fuzz/src/actor.rs`) does not catch wrong
  events on its own: `assert_value_eq` only logs a mismatch, so only a panic
  inside the tracker fails a run.

## Undo brings deleted nodes back

`Handler::apply_diff` (undo, redo, `revert_to`, `apply_diff`) gets a `Create`
or `Move` for a node that this doc has but that is deleted, directly or under
a deleted ancestor. It moves that node back
(`TreeHandler::revive_for_apply_diff`): one `TreeOp::Move` whose event is a
`Create` for the node and for every node below it
(`TreeState::push_subtree_creation`), as the invariants above require. The
node keeps its id, its metadata map and its children. When the destination
parent is deleted it does nothing, since the node would stay deleted.

A `Create` that brings a deleted node back carries the metadata as a full
state (a checkout sends the whole metadata of each node it creates), but the
map still holds its old state. `Handler::apply_diff` records that map in
`revived_full_state`. `LoroDoc::apply_diff_with_movable_undo` aligns each entry
with the current state (`align_full_state`, as for revived mergeable children)
instead of appending it; a map or kept child with no entry is cleared. The
local event carries the metadata (`EventHint::TreeRevive`), so a doc that
applies the events, which may hold the same deleted node, gets the same state
(`undo_event_of_revived_node_carries_its_data` in
`crates/loro/tests/undo_tree_node_identity.rs`).

A `Move` that brings a deleted node back does not. The inverse of a move
between live parents is only that move (`local_op_inverse_diff` in `txn.rs`);
the metadata never changed, so the batch has no map entry. The map still holds
what the node had when a later remote delete removed it. Treating that missing
entry as an empty full state cleared the map and left the node live with no
data (`crates/loro/tests/undo_tree_empty_node.rs`, loro-dev/loro#1311). The
move keeps the stored metadata.

Before 2026-11-18 it created a new node with a new id and remapped the old
metadata container to it. Apps that key data by `TreeID` then lost it on
undo or redo (loro-dev/loro#938), undo of a move into or out of a deleted
parent left a copy (#1212), and a node deleted by a remote undo came back as
an empty copy (#1311). A node this doc has never seen still gets a new id.

The same holds for every other `Create` of a node this doc has (verified
2026-11-30): the nodes below a node that is moved back are alive again once
their ancestor is, so their `Create` is a no-op move, and the batch still has
the full state of their metadata. `Handler::apply_diff` records those maps in
`revived_full_state` too. Until then their entries were appended to the state
the nodes had kept, so lists doubled and child containers got new ids
(loro-dev/loro#1361). That is how a batch of full states is applied (events,
`LoroDoc::diff`). Undo and `revert_to` apply changes instead and align
nothing: [undo-tree-revive.md](undo-tree-revive.md).
