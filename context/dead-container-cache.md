# Dead Container Cache

Verified against code 2026-12-19; `presence` and `is_deleted_uncached` 2026-12-04.

`DocState::is_deleted` (`crates/loro-internal/src/state/dead_containers_cache.rs`)
answers whether a container is unreachable from a root: it walks the arena
parent chain and asks each parent whether it still holds the child
(`DocState::contains_logical_child`). It runs for every local op
(`Transaction::apply_local_op` rejects ops on deleted containers) and for each
handler's `is_deleted()`.

## What is cached

A deleted answer is cached for the container whose edge is broken and every
container below it on the walked chain, in one of two sets:

- `final_deletions`: the parent that lost the chain is a Map (a key only
  changes to a newer value, so a replaced or deleted child never becomes the
  value again) or a List (deletes are final). While the state is at the
  oplog's latest version, no later version gives these back. While it is
  behind (after `checkout`, or detached while imports arrive), a container
  created after the state's version is also cut at its map or list parent,
  and the next checkout forward brings it in.
- `revivable`: the parent is a Tree or a MovableList. Moving a node, or one of
  its ancestors, out of a deleted subtree revives the node's metadata and
  everything below it (a local `mov`, an imported move, or a concurrent move
  whose lamport is greater than the delete's). A movable-list delete
  concurrent with a move of the same element keeps the element when the move
  has the greater lamport, so importing the move revives it.

Not cached: children behind a mergeable edge (the parent map's marker can come
back) and containers without a parent in the arena (a later op can still
attach them).

The walk does cache what a mergeable container's ID says about its edge
(`DocState::mergeable_edges`, `MergeableEdge` in `state/mergeable.rs`): the
parent map, the key and the marker that activates it, worked out the first
time the container is walked. Each later walk reads the parent map's value at
that key and compares it with the marker, instead of parsing the ID and
computing the marker digest again at every level of every op. An entry depends
only on the ID, and an index always stands for the same ID
([failed-import-arena-indices.md](failed-import-arena-indices.md)), so it needs
no invalidation; `reclaim_auxiliary_caches` drops the table. Debug builds
compare every answer with the uncached resolution.

Release builds return a cached `true` without walking; debug builds always
walk and assert that no cached entry on the chain contradicts the result.

## Invalidation

- `DocState::apply_diff` clears both sets when the direction mode is
  `Checkout` (moving backwards can revive anything) or the diff comes from a
  checkout (`EventTriggerKind::Checkout`). The latter covers forward
  checkouts (`attach`, `checkout_to_latest`, `checkout` to a newer version),
  whose direction mode is `Import`, `Linear`, or `ImportGreaterUpdates`.
  `_checkout_without_emitting_with_event` also explicitly clears both sets
  before applying state, including `import_batch`'s reattach: its public event
  is `Import` to preserve undo/redo history, with origin still `"checkout"`
  for compatibility. Snapshot
  imports into an empty document also use `Import`.
- `DocState::apply_diff` in any other mode clears `revivable` when the batch
  touches a Tree or MovableList container.
- `DocState::apply_local_op` clears `revivable` before a tree `Move`. A local
  op cannot address a deleted movable-list element.
- Resets replace the cache.
- A failed import's rollback clears both sets
  (`DocState::forget_parent_link_caches_after_failed_import`, called by the
  `OpLog` rollback methods): an answer found through a parent link the
  rollback drops is not true of the kept history. See
  [failed-import-arena-indices.md](failed-import-arena-indices.md).

`DeadContainersCache::clear_revivable` replaces the set with a fresh empty set,
releasing its allocation. Its entries are plain `ContainerIdx` values, so this
does not walk the table. The full `clear` replaces both `final_deletions` and
`revivable` with fresh empty sets, releasing both allocations. Reusing a large
table with `HashSet::clear` would scan its peak capacity whenever a deleted-container
query inserts even one entry before the next move, making a loop of queries
and moves quadratic after caching many deleted containers. Empty caches need
no allocation.

Undo, redo, `revert_to`, and `apply_diff` revive a deleted tree node by
moving it back (`TreeHandler::revive_for_apply_diff`, see
[tree-events.md](tree-events.md)), so the node keeps its id, metadata map and
children. Map/list children named in the diff are still recreated with new
IDs. Only a target this doc has never seen gets a new tree node, with its
metadata remapped. Their tree moves go through `apply_local_op`. Mergeable
children keep their IDs, and those are not cached.

Before 2026-09-28 every deletion went into one set that forward transitions
never cleared (`clear_alive` removed nothing, since only deletions were
stored), so after `is_deleted()` a revived container still counted as deleted
in release builds and rejected edits until the document was reloaded. The
same held for a container queried at an older version and brought in by a
forward checkout.

The debug assertion runs while the caller holds the state lock, so a stale
entry aborts the process (the unwinding code locks the poisoned state again),
like any other internal assertion under that lock.

## Tests

- `crates/loro/tests/dead_container_cache.rs`: every revival route. Run it with
  `--release` as well; debug builds recompute the answer.
- Unit tests in `dead_containers_cache.rs` check the cache entries directly,
  so they also fail in debug builds when an invalidation is missing.
- `crates/loro/tests/dead_container_cache_perf.rs`: ignored release-mode
  regression that measures three repeats at 32k and 128k deleted nodes, with
  one deletion query per local tree move and a moves-only control. It asserts
  a median `time(4n)/time(n)` ratio below 8, not a wall-clock limit.

## Asking without caching: `DocState::presence`

`DocState::presence(idx)` does the same walk and answers `Alive`, `Hidden` or
`Gone` (`Presence`), reading and writing no cache. `Gone` is what
`final_deletions` holds (cut at a Map or List edge, no mergeable container on
the chain); `Hidden` is everything else that is unreachable: cut at a Tree or
MovableList edge, a chain through a mergeable container, or an unknown parent.
The undo manager uses it to tell a step whose container can come back with
its own id from one whose container never will
([undo-history-boundaries.md](undo-history-boundaries.md), "Dead steps are
skipped"). Like the cache, `Gone` is only final for a state at the latest
version.

`DocState::is_deleted_uncached(idx)` is `presence(idx) != Alive`: the answer
of `is_deleted` with no cache read or written. Everything in
`crates/loro-internal/src/undo/` asks this way, because an undo/redo call
first tries steps out without applying them (`undo::dead_steps`), and a dry
run of a step that is then kept must not leave cache entries behind
(`the_judge_alone_changes_no_cache`).
