# Tree Parent Validation on Import

Verified against code 2026-12-31 (main `e172e5c1` plus this change).

A tree `Create`/`Move` names its parent as a node id. The import fast path applies
raw ops with the parent check off (`need_check` is false for `DiffMode::Linear` in
`state/tree_state.rs`), and the event conversion unwraps the parent
(`is_node_deleted(..).unwrap()`). An op naming a node that exists in no history
therefore used to panic with the doc locks held (a WASM trap), or, without a
subscriber, left an orphan in the state. The three diff modes also disagreed on it:
`Linear` stored the orphan, `ImportGreaterUpdates` dropped the op silently,
`Checkout`/`Import` replayed it as effective.

## The rule

A tree `Create`/`Move` whose parent is a node (not the root, not the deleted root),
and a `Delete` of a node, is valid only if a `Create` or `Move` on that node, in the
same tree container, is in the op's causal history (an earlier op of the same change
counts). If history was trimmed by a shallow snapshot, a node that is in the shallow
root state (deleted nodes included) is also valid. Anything else is a
`LoroError::DecodeError` and the import rolls back.

Two lookups implement it, cheapest first:

1. By id (`OpLog::resolve_tree_parent`, `is_visible_tree_parent`): the op that has
   the node's id (`peer@counter` of the `TreeID`), when it is a tree op on that node
   in the same tree, plus one vv check. Every node created by a current build
   resolves here, then the shallow root state.
2. By target (`OpLog::is_visible_tree_parent_by_target`), only when (1) fails: every
   `Create`/`Move` on the node in the tree's import cache
   (`ContainerHistoryCache::get_tree`), checked against the op's vv. Building that
   cache parses the whole history once. The lookup by id avoids scanning its entries
   for current-format parent references.

It reads only the op's own causal history, never the importing doc's state, so a peer
that already has a concurrent change creating the parent decides like a peer that
does not, on every import path.

Why (1) usually suffices: a `TreeID` is the id of the `Create` op that first made
the node. Undo/redo and `revert_to` bring a deleted node back with a `Move` of its
old id (`TreeHandler::revive_for_apply_diff`), and `apply_diff` gives a node the
doc never had a fresh id (`__internal__next_tree_id` before
`create_at_with_target_for_apply_diff`), so the original `Create` is in history.

Why (2) exists: before loro-dev/loro#468 (1.0.0-beta.5), `apply_diff` and undo
re-created a node the doc had never seen under the diff's own `TreeID`, by an op
with another id. The encoding stores such an op as a `Move` (a `Create` is only
encoded when the target equals the op id), so that node has no op with its id in
the history, and (1) alone rejected honest children of it.

## Cycles in the author’s version

`OpLog::validate_tree_edge` checks each proposed child-parent edge against the
version immediately before the operation. The DAG node supplies the version of
its dependencies. Setting the author’s exclusive end counter to the operation
counter includes earlier edits in the same change.

Four ways to answer it, cheapest first:

1. A `Create` whose target is its own op id (`is_fresh_create`) under another node
   skips the check only when the node is provably new (`known_new`): absent from
   the live tree at the scope's start version and not touched by an earlier op of
   the import. The id alone is not proof: history from before loro-dev/loro#468 can
   hold a node with that id made by another op, children included
   (`create_reusing_a_legacy_node_id_is_cycle_checked`). Without a usable live state
   such a `Create` gets the full check.
2. Parents set earlier in the same change (`walk_parents_set_in_change`). A
   change's ops come after all of its deps in replay order and each earlier op was
   checked effective, so a parent an earlier op of the change set is current as of
   the op. Walking up from the proposed parent through those parents to the root or
   the deleted root proves no cycle, for any target id (legacy ones included);
   meeting the target proves one. Reaching a node the change did not place leaves
   the op to the next checks. This keeps a non-empty doc's first tree (no live tree
   to read) off the history index
   (`tree_edge_tests::first_tree_in_a_non_empty_doc_is_checked_within_its_change`).
3. Live state plus overlay (`LiveTreeOverlay`). `LoroDoc::import` passes the
   `DocState` to `validate_op_refs_in_import_scope_with_state` when its frontiers
   equal the oplog's before the import, and an attached `import_batch` passes it in
   `BatchImportGuard::finish` (no snapshot bootstrap). It is used only when its
   version equals the scope's start version (`ImportRollback::start_vv`). Every tree op of the imported changes is recorded
   (root moves and deletes too) and replayed, in insertion order, into a per-tree
   map of parents over the live `TreeState`. While each op's version contains the
   live version and every op replayed so far, the live tree plus that map is the
   author's tree, and `TreeState::is_ancestor_with_overlay` answers in `O(depth)`.
   The first op that breaks the chain (a concurrent import, a tree the state does
   not hold) closes that tree's overlay for the rest of the import. Building the
   op's version is `O(peers)`, so two cases skip it: an op that follows the tree's
   last replayed op in the same DAG node (`continue_run`), and the first op of a
   tree whose DAG node depends exactly on the live frontiers with no gap in its
   author's counters (`extend_live`). A change of 10,000 root creates against a doc
   with 1,000 peers spent 155 ms here without them (`main`: 14 ms). It never skips
   a check: an op established only by `check_exists = false` (named node known in
   the change) is still checked. This keeps the common "create a folder and move
   existing nodes into it" change off the history index
   (`tree_edge_tests::sequential_tree_import_checks_cycles_on_live_state`).
4. Otherwise `TreeOpGroup::checkout` moves the tree's import history cache to that
   version through `TreeDiffCalculator::transition_cache`, the same retreat/replay
   that checkout diffs use, and `TreeCacheForDiff::is_ancestor_of` answers. The first
   such check builds the tree op index by parsing the document history (unlike the
   parent lookup by id), so it is only for imports that do not extend the live
   state in one chain. Later checks reuse it. A rejected import frees it with the
   rest of the history cache (`finish_rollback_tail`).

The cache includes the shallow-root tree state and applies concurrent moves in the
same order as a checkout. A placement under the target itself or one of its
descendants returns a decode error before any document state or events are applied,
and the import rolls back. Opposing moves on different branches can each be valid in
their own version; the merge still resolves them by the existing replay order.
`TreeCacheForDiff::is_ancestor_of` treats a node as its own ancestor even before it
exists, so a replayed self-parent op from an older build is never effective.

## Where

- `OpLog::insert_new_change` records a `TreeParentRef` for each such op into the open
  `ImportRollback` (not for local commits). A parent created earlier in the same change
  needs no existence lookup. A create or move naming a node still needs a cycle check.
- `OpLog::validate_tree_parent_refs_in_import_scope` runs with the other op reference
  checks (`validate_op_refs_in_import_scope`), before any state is applied, so it covers
  the same paths as the movable-list and style-end checks: attached and detached
  imports, `import_batch`, JSON updates, unlocked pending changes, and snapshots
  imported into a non-empty doc (they are imported as changes). A multi-blob
  `import_batch` with a batch-wide scope runs it once in `BatchImportGuard::finish`,
  for an attached doc and for a detached doc with a memory budget alike.
- `import_op_can_reject` opens a scope for detached imports of such ops; attached
  imports already open one for every tree op.

## Known gaps

- A snapshot imported into an empty doc installs its history without validating it op
  by op (see `movable-list-op-validation.md`). The tree state in a snapshot cannot hold
  an orphan (its parents are encoded as indices into the node list), but the history
  of a snapshot written by a build without this check can.
- If trees in two containers get the same uncreated node, the first `Move` imported decides
  which one holds its metadata. If ops on that metadata are imported before the `Move`, the
  live state misses them until it is rebuilt. Real history should have neither: a node belongs to
  one tree, and a write to its metadata depends on the op that brought the node in.
- A snapshot written before the change of 2026-12-31 (see the next section) can lack the
  metadata entry of a node that only a `Move` brought in. A doc loaded from it does not
  know that map's parent until another `Move` of the node is imported.

- A target's `Create` need not be the first op on it in replay order: such a `Move`
  is accepted, and a `Create` of the same node can come later in the same history.
  `TreeDiffCalculator::transition_cache` therefore restores whatever parent the node
  had before a retreated `Create`
  (`crates/loro/tests/tree_move_before_create.rs`).

## A node that only a `Move` brings in

A `Move` of a target with no op in history is accepted (see (2) above: it is how old
builds encoded a re-created node). The node is alive, so its metadata map needs a parent
link before the diff is calculated: a container without one has no depth, so its diff is
skipped, and an event that revives it panics in `ContainerWrapper::new`
(loro-dev/loro#1487).

- `parent::link_meta_of_moved_tree_nodes` links the map to the tree of the `Move` when the
  change enters the op log, but only if `SharedArena::get_parent` finds no other parent. A
  `Create`, even in a block that is not parsed yet, wins. Lazily parsed blocks do not link
  it: this lookup cannot run under the change store's lock.
- No resolver finds such a link in the op log, so `ArenaContainers::uncreated_meta_parents`
  remembers it. A failed import's rollback resets these links to its checkpoint.
- `DocState::ensure_containers_created_by_internal_diff` creates the map's state entry, so
  a snapshot records the parent for docs that load the history lazily.
- `parent::validate_parent_links_no_cycle` counts the same edges, so an update is rejected
  if the tree is inside the metadata of the node its `Move` brings in. Changes that an
  import unparks can get past that check. Then the link that an op's creation gives wins,
  and `link_uncreated_meta` or `set_parent` leaves the metadata without a parent.

A metadata map of a node that is in no tree has no path. Like any other container that no op
creates, it stays out of the value, and importing ops on it is not an error.

## Tests

- `crates/loro/tests/tree_parent_invalid_ops.rs` (the same-change reparent and cycle
  pair, concurrent opposing moves, the live-state and history-cache paths).
- `oplog.rs` `tree_edge_tests`: one proposed edge checked at two positions in one change.
- `crates/loro-wasm/tests/tree_parent_invalid_ops.test.ts`.
- `crates/loro/tests/tree_move_unknown_target.rs`: nodes that only a `Move` brings in.
