# Undo of Tree Deletions: Bringing a Subtree Back As It Is

Verified against code 2026-12-12. Issues: loro-dev/loro#1361, #1383.

A deleted tree node is only moved under the deleted root. The state keeps its
id, its metadata map, the containers in it and its children. So undoing a
deletion needs one op, a move back, and nothing has to be restored.

## What went wrong before

Three ways an undo or redo wrote a revived node's data again, or erased it. All
three produced ops, so the damage reached every peer.

1. **Descendants written twice** (the issue's section E). A checkout reports a
   node that comes back as a `Create` for it and for every node below it, each
   with the full state of its metadata. `Handler::apply_diff` moved the root
   back (`TreeHandler::revive_for_apply_diff`) and aligned only the root's
   metadata with that full state. The descendants were alive again by then, so
   their `Create` was a no-op move, and their full states were applied as
   increments on the state they had kept: a list got its content appended
   again (2 entries, then 4, then 8), and a regular child container was
   created again under a new id.
2. **Metadata erased, unloaded leaf.** `local_op_inverse_diff` recorded the
   inverse of a leaf deletion only when the leaf's metadata was empty, and
   read "empty" from `arena.id_to_idx(meta) == None`. In a document opened
   from a snapshot a metadata map is not registered until it is read. Undo then
   took the recorded `Create`, found no entry for the metadata, and cleared it
   ("a revived node's metadata with no entry in the batch is empty").
3. **Metadata erased, move of a deleted node** (loro-dev/loro#1311, also fixed
   by loro-dev/loro#1345 with the same change). A `Move` item for a node that
   is deleted now (another peer deleted it after this peer moved it) revived
   the node and marked its metadata as a full state. A `Move` never carries a
   full state, so the map was cleared.

## The rule in `Handler::apply_diff` (`handler.rs`, the tree arm)

- `Create` of a node this document has, deleted or alive: the batch's entry
  for its metadata is a full state. The node kept its own state, so the entry
  is aligned with it (`revived_full_state`, `align_full_state`), never
  appended. This covers the root that is moved back and every node below it
  that the batch names. A node below it that the batch does not name (another
  peer created it there) comes back untouched.
- `Move` of a node that is deleted now: the node is moved back, and the entry
  for its metadata, if any, is an increment.

That is for batches of full states: events, and `LoroDoc::diff` given to
`apply_diff`. Undo and `revert_to` apply a batch computed on the same document,
which is told apart by the batch itself (`DiffBatch::changes_only`, read as
`DiffBatchMode::Changes` in `apply_diff_with_movable_undo`, which then gives
`Handler::apply_diff` no set to collect those metadata maps in): there a node
that comes back keeps the metadata it has and the batch's entries are changes
to it, see the next two sections.

## The checkout fallback and `revert_to` report changes, not full states

A checkout between two versions of this peer's history cannot see what other
peers wrote later. For a subtree that was deleted in between it is worse: those
writes produced no event either, so the undo stack's remote diff has nothing to
rebase the step over. Aligning a revived node with its full state at the
step's deps therefore wrote the old state over them: A deletes a parent; B, who
has not seen that yet, renames a child and adds a key; A imports that and then
undoes an item that also holds a later edit (two spans, so undo checks out).
The name went back and the key was deleted, on every peer.

`DocState::apply_diff` now treats the metadata map of each tree `Create` as
kept (`creates_tree_meta`, `KeptChange`) for checkouts with
`record_changes_only` too, which is what undo's `checkout_calc_diff` and
`revert_to` use, as it already did for imports. `DiffBatch::from_changes` then
carries what changed in that map and in the containers below it between the
two versions, and nothing when nothing did. Applied to the current state, that
reverts the step's own edits and leaves everyone else's.

For `revert_to` the first of the two versions is the current state, so the
changes are the whole difference and the result is the target state, as
before.

## Rebasing a step on edits made while the node was deleted

When a peer deletes the first character of `abc` while this peer's tree
node is deleted, its text state still changes. The import has no public path
for that text, so the subscriber diff still omits it. Undo needs the actual
change to shift the inverse of typing `X` after `abc`: the node comes back
with the text it has now, not the text it had when the step was recorded.

`DocState::diffs_to_event` keeps hidden changes separately from the public
diff when undo retains the state. `undo_retains_hidden_state` checks the
whole parent chain: every missing edge must be a tree node or mergeable
marker. A removed movable-list element can be revived by a peer, but undo
of its removal creates a fresh copy from the deletion step. A later edit
to the hidden original must not shift positions in that copy.

For retained state, the undo manager includes hidden changes in its local
checkpoint's affected containers and in the later changes it rebases
against, including when catching up from a missed event. It does not add
them to the batch being applied. A permanently removed ordinary map/list
child is still not considered a hidden container.

## Recorded inverses (`txn.rs` `tree_op_inverse`, `undo/tree_revive.rs`)

| Local op | Recorded inverse | Mark |
| --- | --- | --- |
| delete a node (leaf or subtree, any metadata) | `Create` at its parent, index and position | `Role::Revive` |
| the move that brings a node back (`EventHint::TreeRevive`, made by undo/redo) | `Delete` | `Role::Retire` |

Recording is O(1): the node's place. Nothing of the subtree is copied, so a
step's memory does not grow with what it deletes.

Undo applies the recorded `Create` as one move. The nodes it brings back keep
the state they have, and the inverse's other entries for containers in the
subtree (a rename made earlier in the same step) are applied as the increments
they are.

Before applying, `Marks::resolve` fits the composed inverse to the current
state:

- It drops entries of containers that end below a deleted node
  (`Ends::hides`, which follows where the inverse's own tree items put each
  node). Example: undo of "rename a child, delete its parent" writes the old
  name; the redo of that undo deletes the parent again and does not write the
  new name first.
- It returns `false`, and the step checks out, when a movable list, counter,
  nested tree or unknown container of the step is not visible now (it sits in
  the subtree that comes back). Movable-list identity plans run before the
  tree items, and the other kinds have their own checkout forms.

### What it means for collaboration

A step reverts this peer's ops and nothing else (context/undo-log.md, "Which
ops an undo may revert").

- What another peer wrote inside the subtree while it was deleted here (a key,
  list items, a new child node) comes back with it, whether the step uses its
  recorded inverse or checks out
  (`undo_of_a_subtree_deletion_keeps_a_peers_writes_on_both_paths`).
- The step's items for a node (`Delete`, `Create` or `Move`) are applied only
  while the node's winning move is an op the step may revert
  (`ownership::keep_owned_tree_positions`, `TreeState::get_last_move_idlp`,
  `Ownership::owns_position`, run by `ownership::decide` on the step's final
  diff). A deletes a subtree and undoes that; B then moves the node that came
  back. A's redo is "delete it again", but the node is where B put it now, so
  the redo leaves it and everything below it alone
  (`redo_of_a_deletion_leaves_a_node_a_peer_moved_since`). The same holds for
  an undo that would move a node back (`undo_of_a_move_leaves_a_node_a_peer_moved_since`),
  bring it back to its old place after a peer moved it elsewhere
  (`undo_of_a_deletion_leaves_a_node_a_peer_moved_since`), or revive it after a
  peer deleted it (`undo_of_a_move_of_a_node_a_peer_deleted_leaves_it_deleted`;
  a deletion is a move too). This peer's own later moves do not protect a
  node, and neither do a peer's edits of the node's metadata or moves of other
  nodes. All of a node's items in the step go together: its first item sees
  the state as it is now. A tree that is deleted now (the step recreates it
  because its holder was deleted) is not checked: it comes back whole.
- A move that puts a node back restores an earlier op's placement, and is
  recorded as restoring it (context/undo-log.md, "Tree positions"): B moves a
  node to P, A moves it to Q, A undoes that. The node is at P by an op of A,
  but that place is still B's, so A's undo of an earlier move, or of the node's
  creation, leaves it there
  (`undo_leaves_a_position_an_earlier_undo_restored_for_a_peer`,
  `undo_of_a_move_leaves_a_position_an_earlier_undo_restored_for_a_peer`).
  The redo of the undo that restored P is A's own move to Q again.

Until 2026-11-30 only `Delete` items were checked, by the winner's peer id
(`is_own_effective_move`), and a `Create` or `Move` was applied over another
peer's later move or deletion. Undo of a move of a node a peer had deleted
since therefore revived the node (loro-dev/loro#1311 and #1345 are about its
metadata in that case); now the peer's deletion stands. `LoroDoc::apply_diff`
with such a batch still revives it.

## Verification

A checkout retreats a step op by op, so its tree items are the recorded ones
in the same order: `[Create copy, Move copy, Delete copy]` for a group that
creates, moves and deletes a node. After each `Create` of a node that comes
back it adds a `Create` for every node below it. For the containers of those
nodes it reports what the step changed, as the recorded inverse does (previous
section but one), and nothing for a container that ends below a deleted node.

With `verify_recorded_inverses()` on, `undo_internal_with` builds that form
from the recorded inverse while the document is checked out at the step's last
op (`SealedInverse::checkout_form`, `Marks::resolve` with `expand`:
`TreeState::push_subtree_creation` for the nodes). It is compared with the
checkout's diff as before.

One case is not compared (`checkout_form` returns `None`): another peer
changed the subtree's shape after the step, so the state at the step's last op
does not lead to the decision taken on the current state.

## Cost

`crates/loro/examples/undo_tree_bench.rs` ports the issue's scripts: a tree
built 8 wide, a history of renames, opened from a snapshot. Release build,
native, one run on a loaded machine; ms.

| Step (5,000 nodes, 1.2M ops of history) | Before: undo / redo | After: undo / redo |
| --- | --- | --- |
| delete a node with a 392-node subtree | 306 / 298 | 1.3 / 0.01 |
| the same, second round | 3.7 / 2.2 | 0.28 / 0.01 |
| create a node and set its name, delete it | 261 / 1.0 | 0.05 / 0.01 |
| delete a leaf | 0.9 (and cleared its metadata) / 517 | 0.9 / 0.01 |
| delete, undo, delete again | 277 / 1.0 | 0.01 / 0.01 |
| 30,000 nodes, 100k ops: later rounds | 29 / 30 | 0.5 / 0.01 |

Why the checkout cost what it did:

- Its first use parses the whole history, twice. The tree calculator builds
  its op index (`ContainerHistoryCache::ensure_importing_caches_exist`), and
  the first diff with a map in it builds the map index
  (`ensure_all_caches_exist`); both call `init_cache_by_visit_all_change_slow`,
  which decodes every change. An undo of a deletion only had the tree diff, and
  its redo was the first to see map diffs (the metadata the undo had written
  again), so the first undo and then the first redo each grew with the history.
- Every later checkout still cost time in the size of the tree:
  `TreeDiffCalculator::checkout_diff` starts with
  `TreeParentToChildrenCache::init_from_tree_cache`, which walks every node,
  and a fallback step checks out three times.

What a step costs now grows with the subtree it brings back: the event
carries a `Create` and the metadata of each node (`push_subtree_creation`,
`full_states_below`). The first step of a session measured 1.3-2.4 ms at 5,000
nodes and 3-20 ms at 30,000, against 0.3 and 0.5 ms for the same step later;
the extra time is in the first walk over the subtree's children lists and
varied between runs, so it was not traced further.

## Tests

- `crates/loro/tests/undo_tree_subtree_revive.rs`: a peer's writes inside the
  deleted subtree on the recorded and on the checkout path; the redo after a
  peer moved the revived node, and after a peer did other things; one container of each kind,
  regular and mergeable, in a child's and a grandchild's metadata; ids, values
  and op counts over three undo/redo rounds, and on a peer that imports them;
  the checkout fallback (an item split by another peer's change) and
  `revert_to`; the unloaded leaf; the move of a node a peer deleted; a peer's
  writes inside the deleted subtree; ungroup; edit then delete; a group that
  creates and deletes a node.
- The same file's randomized tests (`UNDO_TREE_SEEDS=3000` for a wider sweep):
  one peer, where every undo must return to the state recorded before its step
  and every redo to the one after it (main fails this at seed 0); and two
  peers with undo and redo between syncs, which must converge. The second
  tolerates `CyclicMoveError` from an undo (loro-dev/loro#1359).
- `undo::recorded_inverse_tests::tree_deletions_undo_from_recorded_inverses`
  (`undo.rs`): the same shapes on a snapshot, compared with the checkout, and
  with no diff computed when the comparison is off.
- `crates/loro-wasm/tests/undo_tree_subtree.test.ts`: the issue's script
  through `loro-crdt`.

Run the undo suites with `LORO_VERIFY_UNDO_LOG=1` after changing any of this.
