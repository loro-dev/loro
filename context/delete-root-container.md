# Purging a root container (`delete_root_container`)

Verified against code 2026-12-13 (port of loro-dev/loro#1116, review fixes in #1419).

`LoroDoc::try_delete_root_container` (`crates/loro-internal/src/loro.rs`) empties
a root and everything nested in it with ordinary deletion ops, and adds the root
to `Configure::deleted_root_containers` so the value and snapshots hide it.
`delete_root_container` keeps its old `()` signature: it ignores a non-root
`cid` and `NotFoundError` (as before) and logs every other error with
`tracing::warn!`, including the `ArgErr` of a nested unknown container.
loro-crdt `deleteRootContainer` calls the lenient one, so in JS those failures
are not thrown.

Hiding is local: `deleted_root_containers` is neither synced nor stored. Peers
see the deletion ops; a root whose state still has to be exported (below) shows
up empty on importers. Public docs (`crates/loro/src/lib.rs`, the WASM binding
and the changeset) must not promise that a purge erases everything.

## Why a purge scope

A mergeable root whose owning tree node was deleted is unreachable, so
`Transaction::apply_local_op` rejected its clear ops with `ContainerDeleted`
(main only printed that with `eprintln!`), and the content stayed in the state,
in `state_only` exports and in shallow snapshots. `PurgeScope` (`txn.rs`) admits
local ops on exactly the containers being purged while it lives, and resets on
drop, also while unwinding. The purge holds the transaction lock from start to
end, so no other writer sees the exemption: concurrent writes to the deleted
containers still fail with `ContainerDeleted`.

The emitted ops are ordinary CRDT deletions, so a peer that never purges
converges when it imports them.

## What is reached

`DocState::container_and_descendants` walks, parents first and each container
once: the children in each container's current state (a tree's are the
metadata maps of all its nodes, deleted ones too), and every stored mergeable
container whose id encodes a visited map as its parent, also when the parent map
no longer holds its marker. The scan for mergeables (`existing_retention_roots`)
runs only if the walk visits a map.

Not reached: the old child container of an overwritten normal map value, and
children of deleted list elements. Their content can remain in `state_only`
exports (shallow snapshots do not carry it).

`TreeHandler::clear_with_txn` deletes descendants before their parents.

## All or nothing

The purge opens the `apply_diff` rollback scope on the transaction it holds
(`begin_apply_diff_scope_with_txn`), and on failure
`rollback_transaction_scope` removes its ops while keeping the edits the
transaction held before; see [apply-diff-atomicity.md](apply-diff-atomicity.md).
Everything that changes the doc happens inside that scope, after the
transaction (and so writability: a detached doc fails with
`AutoCommitNotStarted`) is checked: resolving the root materializes a plain
root's state (`resolve_and_ensure_container`), and the rollback drops it again.
A failure restores the root's membership in `deleted_root_containers` as it was
(a root an earlier purge deleted stays deleted).

If another batch's scope is already open on the transaction (another thread
inside `apply_diff` between two of its ops), the purge returns
`DuplicatedTransactionError` before changing anything. Its ops would otherwise
fall into that batch's scope: they could not be rolled back on their own, and
that batch's own rollback refuses to drop another thread's ops.

A container of a type this version does not know cannot be emptied
(`Handler::clear_with_txn` returns `ArgErr`), so a purge that reaches one fails
as a whole ([unknown-containers.md](unknown-containers.md)).

## What a snapshot keeps of a purged root

`InnerStore::flush` leaves a deleted root's state out of the store, and so out
of snapshots, when `ContainerWrapper::is_deleted_root_value_cleared` holds: the
value is cleared and, for a text, no style anchors are left (a text loaded
lazily is always kept). Text op positions are entity indexes and every anchor
counts as one, so a replica that lost them failed to import the next edit
("text diff retains 1 items but state only has 0") or misplaced it; a
both-expand mark keeps its anchors after its text is deleted. Same rule as
[shallow-snapshot-style-redaction.md](shallow-snapshot-style-redaction.md):
anchors stay. Such a root is then visible (empty) on an importer, which does
not know it was deleted. Before #1419 this also broke plain roots on main.

Maps and trees keep the old rule: tests show replicas from full and shallow
snapshots follow an undo that writes the map's keys again or moves the deleted
tree nodes back.

## What stays

- A full `ExportMode::Snapshot` still carries the original insert ops in its
  history; removing them needs history redaction and is out of scope.
- The value of a both-expand mark stays in the state of a purged text that
  snapshots keep: a root text with anchors (above) or a mergeable text (shallow
  snapshots retain hidden mergeable state, see
  [mergeable-containers.md](mergeable-containers.md)). An empty both-expand pair
  still captures inserts, so its value is live data and shallow redaction never
  nulls it ([shallow-snapshot-style-redaction.md](shallow-snapshot-style-redaction.md),
  invariant 2). A normal child text is unreachable after the purge and is left
  out of shallow snapshots. The characters are gone in every case. Test:
  `purge_keeps_both_expand_mark_values_of_kept_texts`.
- The old child of an overwritten normal map value (see above).

## Undo

- The purge is a local step for an `UndoManager`. For an unreachable root the
  undo has nothing it may write to: that `undo()` call changes nothing and
  returns `false`, and `can_undo()` stays true. The next call undoes the earlier
  delete of the owning tree node, which brings the owner back with the (now
  empty) mergeable container.

## Tests

`crates/loro/tests/deleted_container_purge.rs`; unwind safety:
`txn::tests::purge_scope_resets_when_the_purge_panics`; scope refusal and
membership/materialization rollback: `loro::test::purge_is_refused_while_another_rollback_scope_is_open`,
`failed_purge_restores_deleted_membership_and_materialized_root`.
