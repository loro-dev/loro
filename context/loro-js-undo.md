# loro.js undo and redo

Verified against code 2026-12-29.

The rules are Rust's: [undo-log.md](undo-log.md) states which ops an undo may revert,
[undo-history-boundaries.md](undo-history-boundaries.md) when a step begins and is
skipped. This article covers what the TypeScript port (`loro-js/src/runtime/undo.ts`,
`undo-diff.ts`, `undo-ownership.ts`, `movable-list-undo.ts`, and the undo parts of
`document.ts`) has to keep in mind.

## Where a step's inverse comes from

- **Recorded** (`LocalInverse`, `#finalizePendingLocalInverse`): the previous map values,
  tree placements, inserted ranges and deleted content, read before each local op.
- **Checkout** (`_diffUndoRange`): everything else, such as styles, deleted child
  containers, commits that both insert and delete other content, or more than `MAX_RECORDED_DELETION_RUNS`
  scattered deletes in one commit.

Both must report the same. `LocalInverse.seal` applies Rust's two pruning rules to the
whole merged step, so they cannot be applied per commit:

- A map key that holds the same value before and after the step has no entry. A key with
  no earlier write at all always keeps its entry, even if it is absent after the step
  too: undoing "set, then delete" of a new key lets a peer's losing write show, while the
  same step on a key that was deleted before does nothing.
- A commit that deletes only what it inserted itself counts as a plain insertion
  (`deletesOwnInsertion`). If nothing is left, the step is dead and `undo()` skips it.
- Containers that the step created have no entry. Removing them undoes their content.

"The writer before the step" (`#previousMapOperation(..., included)`,
`TreeMoves.placementAt(node, deps)`) means before it in the step's causal history. The op
just before it in lamport order can be a peer's concurrent write, which an undo gives way
to instead of treating as its own past.

## Delta order

`pushTextItem` and `pushListItem` keep inserts before a delete at the same position, like
Rust's `DeltaRope`. `transformTextDelta` and `transformListDelta` depend on it: with the
delete first, text that an undo restores at the end of a replaced range lands before the
peer's replacement.

An insert next to restored text is a tie. Both implementations put the restored text
first: `abcDEfg`, A deletes `DE`, B inserts `X` after `c`, A undoes: `abcDEXfg`.

## Hidden containers and copies

`#containerRecovery` says how a container that is not visible could come back; the most
restrictive link up to its root decides (Rust's `state::Recovery`):

| Missing link | Comes back as | Edits while hidden |
| --- | --- | --- |
| Mergeable map child, tree node | itself | recorded |
| Movable-list item | itself if a peer's move revives it, a copy if an undo does | recorded, original only |
| List item, map value | a copy | dropped |

So a movable-list child can have two histories. `UndoDiffBatch.beforeHidden` keeps what the
container received before it was hidden: a copy starts from that, the original from
everything. A return without edits (`returned`) ends the interval.

An undo step edits a mergeable child even when its key shows another container at the
step's deps (`event_target` in Rust): the key can show the child again, with the state left
there. Such edits are written before the map entry hides the child (`#orderBeforeHiding`).
The same holds for everything below a tree node that the undo deletes again, if it existed
at the step's deps (`#keepsEditsWhileHidden`): after "delete a node, `revertTo` an older
version", two undos must show the node as it was before the deletion. Rust 1.21.4 shows
the older content there.

A container that comes back has a full-content public diff. If an undo step wrote that,
content would double, so `_diffUndoRange` also reports the actual change (`kept`) and
`UndoManager.#selectChanges` uses it when the target is present now. A target that only a
copy can stand for (`_needsCopy`) keeps the full content.

A copy of a container copies its children too. `#recordSnapshotCopies` maps every nested
original to its copy, and `recordRecreatedListAliases` maps movable-list elements using
the original list at the step's deps, not its present content. A mergeable child of a copied
map has another id than the original's child, so it is recorded as a copy too.

**Nodes of a copied tree get new ids.** A `tree-create` op's target is the op's own id, so
reusing the old one corrupts the history: the next full import throws "Every op id should
be unique". The remap goes through the metadata containers, as in Rust (`treeMetaCid`,
`treeNodeOfMeta`): later items, parents, and later steps find the copy of a node from the
copy of its data. A copy can lack a node that was deleted when it was made;
`#copyTreeNodeFromOriginal` then brings the node, its data, and its subtree over.

What decides an item of a tree that is `"gone"`: nothing. `keepOwnedTreePositions` keeps all
items of such a tree, as `keepOwnedMapKeys` does. Comparing them with the hidden original
finds every node in place and drops its `create`.

**Order.** `_applyUndoStep` applies movable-list plans first, but a plan whose list is hidden
waits until the tree and map entries have brought its host back.
An entry that hides something (a tree entry that deletes a node, a map entry that replaces a
mergeable child) runs after the edits of what it hides, including what still waits:
that can fill a copy below the hidden node. An entry whose container
is not there yet is deferred in the same way, and dropped if nothing brings it back.

`_captureContainerSnapshot` reads containers that may be unreachable, such as a peer's write
that lost. Use records and `_ensureHydrated()`, never node handles: `node.isDeleted()` is
true for every node of an unreachable tree.

A restored child container's provenance belongs to the op that places it, not to the last
op that filled it.

## Tree moves and deleted parents

An undone move that would put the node below a deleted node, or below itself, leaves the
node where it is (`keepOwnedTreePositions`; Rust's `move_at_with_target_for_apply_diff`).
"Deleted" means the node or any ancestor. The dry run keeps such an item, so the step is
used up and `undo()` returns `false`; it is not skipped.

The other direction: a node that was hidden before the step and is visible after it gets a
delete as its inverse, not a move below the deleted parent (`#treeInverseItems`). A node
hidden at both ends keeps its placement, because an earlier step may revive the parent.

The public diff reports a node that moves below a revived parent as a delete and a create.
The last item of a node says what it is.

## Rows and merging

The items on a stack row are older than the row's remote diff, which their undo crosses. A
new item therefore never joins a row that has one. Doing so shifted its positions twice and
undid a peer's text. Only a merge into an open group may go on, if the remote diff does not
touch the group.

`#relevantChanges` drops remote changes to containers that no step touches, as Rust's
`compose_remote_event` does. Otherwise an unrelated remote edit splits the user's next edit
into a step of its own.

## Checkouts

A checkout clears the stacks if it changes what the document shows. `#emit` does not tell undo
managers about one that changes nothing, such as `detach()` with `attach()`. Rust also clears
them for a round trip to a version with equal content but other hidden or replaced
containers; loro.js keeps them, since the steps still fit.

## When a step throws

`_applyUndoStep` runs in a rollback scope, so the document and both stacks stay as they
were, and the step stays on its stack for a retry (Rust: [undo-atomicity.md](undo-atomicity.md)).
Unlike Rust, a step that throws twice on the same version of the document is given up:
it cannot succeed there, and the steps before it would be out of reach. Its edits stay, and
`#giveUpStep` rebases the earlier steps over them. A step that would recreate an unknown
container is given up at once, as in Rust.
Tests: `loro-js/tests/undo-failure.test.ts`.

## Equal values

An undo that restores a value another peer also wrote must still hand the target over,
or the next undo sees our own op as the winner and overrides the peer:

- Map keys are written even when the value does not change (`_mapSet(..., evenIfSame)`,
  Rust's `insert_without_skipping`), and the write is recorded as the peer's.
- Style marks are not written again. The old mark is noted as *relinquished*
  (`RelinquishedStyleEntry`), and `resolveRelinquishedMatch` finds the earlier writer of
  the same value on each run. That writer, not the mark on top, decides who owns the run.

## Cost

- `StepInverse` holds the inverse of a step that commits are merged into. It combines
  neighbours that stand for equally many commits, so n merged commits take O(n log n).
  Adding each commit to one combined inverse copied all of it every time.
- The containers that a step names by an older id are followed through `#containerRemap`.
  `#expireCopiesBefore` forgets a copy once every step is newer than it, when the table has
  doubled, or at once with `maxUndoBytes`. Copies of mergeable children have no counter and
  stay until the stacks are empty, as in Rust.
- A step whose commits have a peer's changes between them is undone with one checkout per
  run of commits. Each costs time in proportion to the history it crosses, so 400 such
  commits in one step take about a second (Rust 40 ms). An open group or a merge interval
  gets there only if the peer's changes are in containers the steps do not touch.
- `DeletedRun` collects the deletions of a commit in two stacks. Copying the deleted values on
  every deletion made many `list.delete(0, 1)` calls in one commit quadratic.
- `#captureUndoDeletion` makes undoing a delete independent of document size.
- `#reconcileTables` scans the provenance tables only once they have doubled
  (`#provenancePrunedTo`), because a scan per step made a long undo or redo quadratic. With
  `maxUndoBytes` it scans every time, since the entries count towards the limit.
- An undo still costs more than in 0.4.5, which did not check ownership or skip dead steps.

## Expected differences from Rust

`loro-crdt` writes map keys and containers in hash order, and 1.21.3 repeats tree moves in
`revertTo`. Both change op counters and lamports, so a later concurrent write can win in one implementation
and lose in the other. Compare the ops of each step before treating such a difference as an
undo bug.

In these cases Rust is wrong (checked with 1.21.3 and 1.21.4) and loro.js does not copy it:

- `revertTo` can leave a tree child that the target version does not have (1.21.3 only).
- `diff()` with `applyDiff()` doubles the content of a mergeable child in the data of a node
  that comes back, and keeps nodes of a mergeable tree that the target version does not
  have. loro.js aligns such a child with its state in the batch (`#alignFullState`).
  In both, a plain `applyDiff()` adds to a hidden mergeable child of a map that was visible
  all the time: `diff()` lists its whole state. Pass `fullState: true` to replace it.
- `diff()` with `applyDiff()` can swap siblings that have the same fractional index. Peers 1
  and 2 each create a first root, `x` and `y`, and sync: the order is `x y`, both at `80`.
  Move `x` below `y`, then apply the diff back: Rust gives `y x`, because `x` returns to `80`
  with a later lamport. loro.js places `x` at `7F80`. `undo()` gives `y x` in both, and in
  0.4.5. `revertTo` was not seen to swap in 44,000 random runs on 1.21.4.
- An undo that recreates a child container can bring it back without some of its content or
  node data. Seen on 1.21.4 in random runs without a peer, where loro.js restores it.
- In a few of 34,400 random runs, with and without a peer, an undo threw (`TreeID ...
  doesn't exist`, `Index out of bound`). The causes were not traced.
- One step of several commits that deletes an already deleted key and then sets it: undoing
  it leaves the key deleted, although a peer's concurrent write should decide it. The
  first commit's entry is pruned on its own, so the step's deps writer is lost.
- One step that edits a tree node's data and also moves or deletes the node: when a peer
  deleted the parent, or moved the node, in between, undo/redo leaves the data out.
  loro.js restores it with the node, as 0.4.5 did.
- A nested movable list that an undo recreated: undoing an earlier `set` on it can miss the
  item and bring back one that a peer deleted (found once by random comparison).

Steps differ in one more way: a step whose changes cancel out in a Counter, or in a Tree
within one commit, is skipped. Rust writes it back and returns `true` with no visible
effect. The rule in the root `AGENTS.md` asks for the skip.

Tests: `loro-js/tests/undo-regressions.test.ts` and `undo-children.test.ts` run on both
implementations. `undo-children-fuzz.test.ts` needs no reference: without a peer, each undo
must lead to a state the document had before. Half of its shapes also call `revertTo`,
`applyDiff`, `detach`, and `checkout` between the steps. That oracle also finds Rust's errors.
`FUZZ_UNDO_SEEDS=<from>,<count>` runs more seeds.
