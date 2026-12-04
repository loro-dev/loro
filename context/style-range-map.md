# StyleRangeMap Level A + Level B Architecture

Verified against code 2026-12-04.

`crates/loro-internal/src/container/richtext/style_range_map.rs` maintains the
active rich-text styles across entity indices without storing O(S) style history
per text leaf.

## Level A: Winning-Only Leaf State (`StyleRangeMap::tree`)

Each `StyleRangeMap` B-tree leaf (`RangeOp`) stores at most **one winning
`Arc<StyleOp>` per `StyleKey`** (the highest `(lamport, peer)` covering that
range), rather than the full `FxHashSet<Arc<StyleOp>>` of every overlapping
mark. Adjacent leaves with identical winning maps merge via
`generic_btree::BTree::update_and_merge` and `merge_with_prev_if_possible`.

Consequences:
- Repeated overlapping marks on the same range keep leaf width O(K) in distinct
  keys instead of O(S) in total marks, making repeated marks, reads, snapshot
  loads, and checkout retreats O(N log N) instead of O(N²).
- `RichtextState::get_richtext_value` merges adjacent display spans using
  zero-allocation `StyleMeta::same_effective_values` (`delta/text.rs`), ignoring
  `LoroValue::Null` unmarks, `lamport`, and `peer`.

## Level B: Active-Range Index (`active_by_key`)

Because Level A discards shadowed marks from tree leaves, deleting or unclosing
a winning style anchor must be able to restore the highest-priority remaining
covering mark (and undo must inspect marks excluding a given peer/lamport).
`StyleRangeMap` therefore maintains a secondary index:

- `active_by_key: FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>>`
  keyed by `(lamport, peer)`. Each `ActiveStyle` tracks `start: StartAnchor`
  (`Leaf(LeafIndex)` into `RichtextState::state` or `Detached(usize)` group id
  when its start anchor was deleted while its end anchor remains) and
  `end_leaf: LeafIndex`.
- `unclosed_starts: FxHashMap<ID, (LeafIndex, Arc<StyleOp>)>` gives O(log N)
  lookup of unclosed style starts for `get_style_start` and `apply_diff`
  (`unclosed_start_entity_and_event_index`).
- `pending_ends` and `detached_groups` handle out-of-order end anchors and
  deleted start anchors cleanly.

Key operations:
- **Insert intersection**: When a new mark arrives at entity range `[start, end)`,
  Level B resolves covering styles and Level A writes the winning style across
  only the affected span.
- **Batched anchor drain (`apply_drained_anchors`)**: When
  `RichtextState::drain_by_entity_index` deletes multiple anchors, affected keys
  are collected once and repainted in descending priority order (gap-fill),
  or reset directly when the text becomes empty (`reset_to_empty`).
- **Snapshot bulk load (`from_bulk_parts`)**: `RichtextStateLoader::into_state`
  builds both Level A and Level B in a single sweep-line pass.
- **Undo queries**: `latest_covering_without` and `active_ranges_matching`
  answer `undo_style_overrides` without scanning dead marks across text leaves.

Debug builds enforce Level A == Level B equivalence on every `check()` call.
