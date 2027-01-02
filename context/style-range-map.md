# StyleRangeMap Level A + Level B Architecture

Verified against code 2026-12-29.

`crates/loro-internal/src/container/richtext/style_range_map.rs` maintains the
active rich-text styles across entity indices without storing O(S) style history
per text leaf. All internal tables (`tree`, `active_by_key`, `active_count`,
`unclosed_starts`, `detached`) and helper types (`StylePriority`, `StartAnchor`,
`ActiveStyle`, `Beneath`, `DetachedGroupId`, `DetachedStarts`) are private to
`style_range_map.rs`; `RichtextState` interacts with it through the narrow
`pub(super) trait EntityTree` interface (`BTree<RichtextTreeTrait>`).

## Level A: Winning-Only Leaf State (`StyleRangeMap::tree`)

Each `StyleRangeMap` B-tree leaf (`Elem`) stores at most **one winning
`Arc<StyleOp>` per `StyleKey`** (the highest `(lamport, peer)` covering that
range), rather than the full `BTreeSet<Arc<StyleOp>>` of every overlapping
mark. Adjacent leaves with identical winning maps merge via
`generic_btree::BTree::update_and_merge` and `merge_with_prev_if_possible`.

Next to the winner, `StyleValue::beneath` names up to `Beneath::MAX` styles that
may lie under it, and becomes `Beneath::Many` past that. It is not part of `==`,
so it never keeps leaves from merging.

Consequences:
- Repeated overlapping marks on the same range keep leaf width O(K) in distinct
  keys instead of O(S) in total marks, making repeated marks, reads, snapshot
  loads, and checkout retreats O(N log N) instead of O(N²).
- `RichtextState::to_text_delta` and `get_richtext_value` merge adjacent display
  spans using zero-allocation `StyleMeta::same_effective_values` (`delta/text.rs`),
  ignoring `LoroValue::Null` unmarks, `lamport`, and `peer`.

## Level B: Active-Range Index (`active_by_key`)

Because Level A discards shadowed marks from tree leaves, deleting or unclosing
a winning style anchor must be able to restore the highest-priority remaining
covering mark (and undo must inspect marks excluding a given peer/lamport).
`StyleRangeMap` therefore maintains a secondary index:

- `active_by_key: FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>>`
  keyed by `(lamport, peer)`. Each `ActiveStyle` tracks `start: StartAnchor`
  (`Leaf(LeafIndex)` into `RichtextState::tree` or `Detached(DetachedGroupId)`
  when its start anchor was deleted mid-diff while its end anchor remains) and
  `end_leaf: LeafIndex`.
- `active_count: usize` tracks total active styles; `has_style()` derives from
  `active_count > 0` (no separate boolean flag), while `has_style_anchors()`
  checks `active_count > 0 || !unclosed_starts.is_empty()`.
- `unclosed_starts: FxHashMap<ID, LeafIndex>` gives O(log N) lookup of unclosed
  style starts for `unclosed_start_entity_and_event_index` and closing anchors
  (`annotate` takes `end_leaf: LeafIndex` directly without a `pending_ends` map).
- `detached: DetachedStarts` tracks positions of start anchors drained earlier
  in the same `apply_diff` before their matching end anchors are drained.

Key operations:
- **Insert intersection**: When a new mark closes at `[start, end)` (`annotate`),
  Level B records the active style and Level A writes the winning style across
  only the affected span. Text insertion between differently-styled leaves
  (`compute_insert_styles`) resolves buried winners via Level B. It checks only the
  styles named by both leaves, and walks all active styles of the key only when
  both are `Beneath::Many`. Without this, a checkout that puts N lines back between
  marked lines (undo of a replaced text) is O(N²).
- **Atomic drain & anchor reconciliation (`apply_drain`)**: Called after
  `RichtextState::drain_by_entity_index` drains the content tree so both trees
  share exact post-drain entity coordinates. Affected keys are collected once
  and repainted in descending priority order (`recompute_key_after_removal`; from
  the leaf's own `beneath` unless it is `Many`), or
  Level A is cleared directly via `reset_to_empty()` when `active_count` drops
  to `0` (preserving `unclosed_starts`).
- **Snapshot bulk load (`from_content_tree`)**: `RichtextStateLoader::into_state`
  builds both Level A and Level B in a single `sweep_content_tree` pass.
- **Undo queries**: `latest_covering_without` and `active_ranges_matching`
  answer `undo_style_overrides` without scanning dead marks across text leaves.

## Critical Invariants

1. **Style anchor `LeafIndex` permanence**: Every `RichtextStateChunk::Style`
   leaf has `rle_len() == 1` and never merges with or splits into neighboring
   leaves (`Mergeable::can_merge` is always `false` for style anchors). Therefore
   `LeafIndex` handles stored in `active_by_key` and `unclosed_starts` remain
   valid until that anchor is explicitly drained. Any whole-tree rebuild
   (such as `state::richtext_state::RichtextState::apply_diff`'s
   `should_fast_apply`) **must** gate on `has_style_anchors()`, not `has_style()`,
   so unclosed starts and anchor `LeafIndex`es are never invalidated.
2. **`StylePriority = (lamport, peer)` uniqueness**: Level B keys active styles
   by `(lamport, peer)` (matching `StyleOp::Ord`), relying on the CRDT Lamport
   invariant that a single peer never emits two distinct `StyleOp`s with the
   same `lamport`.
3. **`recompute_key_after_removal` range-scan completeness**: When
   `!left_has_key && self.detached.is_empty()`, any surviving active style of
   `key` overlapping `[gap_lo, gap_hi)` must have its `Start` anchor inside
   `[gap_lo, gap_hi)` — if its start lay strictly before `gap_lo`, it would
   cover `gap_lo - 1` and `left_has_key` would be `true`. Scanning
   `tree.visit_start_anchors_in_range(gap_lo..gap_hi, key, ...)` is therefore
   exact whenever `(gap_hi - gap_lo) < surviving.len()`.
4. **`StartAnchor::Detached` transience**: `DetachedStarts` is strictly transient
   within a single `apply_diff` (when a `Start` anchor is drained before its
   matching `End` anchor is drained later in the same diff). Debug builds call
   `verify_against_tree` on `check()`, asserting `detached.is_empty()` and exact
   Level A == Level B == full-tree-sweep equivalence.
5. **`beneath` is a superset**: every active style covering any part of a leaf is
   its winner or is named by `beneath`, unless that is `Many`. Names may be stale
   (removed styles, or styles covering only a part of a merged leaf), so callers
   check the span of each. `verify_against_tree` asserts this in the tests of
   `loro-internal`.
