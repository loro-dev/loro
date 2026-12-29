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
  containers, mixed inserts and deletes, or more than `MAX_RECORDED_DELETION_RUNS`
  scattered deletes in one commit.

Both must report the same. `LocalInverse.seal` applies Rust's two pruning rules to the
whole merged step, so they cannot be applied per commit:

- A map key that holds the same value before and after the step has no entry. A key with
  no earlier write at all always keeps its entry, even if it is absent after the step
  too: undoing "set, then delete" of a new key lets a peer's losing write show, while the
  same step on a key that was deleted before does nothing.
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

A container that comes back has a full-content public diff. If an undo step wrote that,
content would double, so `_diffUndoRange` also reports the actual change (`kept`) and
`UndoManager.#selectChanges` uses it when the target is present now.

A copy of a container copies its children too. `#recordSnapshotCopies` maps every nested
original to its copy, and `recordRecreatedListAliases` maps movable-list elements using
the original list at the step's deps, not its present content.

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

## Equal values

An undo that restores a value another peer also wrote must still hand the target over,
or the next undo sees our own op as the winner and overrides the peer:

- Map keys are written even when the value does not change (`_mapSet(..., evenIfSame)`,
  Rust's `insert_without_skipping`), and the write is recorded as the peer's.
- Style marks are not written again. The old mark is noted as *relinquished*
  (`RelinquishedStyleEntry`), and `resolveRelinquishedMatch` finds the earlier writer of
  the same value on each run. That writer, not the mark on top, decides who owns the run.

## Cost

- `#captureUndoDeletion` makes undoing a delete independent of document size.
- `#reconcileTables` scans the provenance tables only once they have doubled
  (`#provenancePrunedTo`), because a scan per step made a long undo or redo quadratic. With
  `maxUndoBytes` it scans every time, since the entries count towards the limit.
- An undo still costs more than in 0.4.5, which did not check ownership or skip dead steps.

## Expected differences from Rust

`loro-crdt` 1.21.3 writes map keys in hash order and repeats tree moves in `revertTo`. Both
change op counters and lamports, so a later concurrent write can win in one implementation
and lose in the other. Compare the ops of each step before treating such a difference as an
undo bug.

In these cases Rust is wrong (checked with 1.21.3 and 1.21.4) and loro.js does not copy it:

- `revertTo` can leave a tree child that the target version does not have (1.21.3 only),
  and can swap siblings that have the same fractional index.
- One step of several commits that deletes an already deleted key and then sets it: undoing
  it leaves the key deleted, although a peer's concurrent write should decide it. The
  first commit's entry is pruned on its own, so the step's deps writer is lost.
- One step that edits a tree node's data and also moves or deletes the node: when a peer
  deleted the parent, or moved the node, in between, undo/redo leaves the data out.
  loro.js restores it with the node, as 0.4.5 did.
- A nested movable list that an undo recreated: undoing an earlier `set` on it can miss the
  item and bring back one that a peer deleted (found once by random comparison).

Tests: `loro-js/tests/undo-regressions.test.ts` runs on both implementations.
