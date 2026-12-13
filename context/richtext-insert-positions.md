# Rich-Text Insert Positions and Delete IDs

Verified against code 2026-12-13 (style boundaries, legacy marks, and local
inserts from displayed neighbours).

## Selections inside a Unicode scalar

An emoji such as `😀` takes two UTF-16 units and four UTF-8 bytes.
`RichtextState::split_code_point` returns its enclosing range when an offset
falls inside it. Insert and delete reject that offset. Marks and unmarks
expand the selection to include the whole scalar (#1370).

Align in `TextHandler::prepare_mark_params` while holding the text state.
Both the operation and the event use that selection (`MarkRange`). Doing
this in `mark` alone misses `applyDelta`, which calls `mark_with_txn`
directly. Rounding both ends to the same position can turn a nonempty
selection into a zero-length style.

### Reading legacy empty marks

Older writers turned `mark_utf16(2..3)` in `a😀b` into a mark at `2..2`.
The writer's text stayed plain. Its internal sequence became
`a 😀 [start] [end] b`. An insert before the anchors then puts `b` at
entity index 5. Dropping the anchors would break a later delete at 5.
Expanding the old mark would change the recorded formatting.

Replay both anchors with their original IDs. The first insertion shifts the
end position by one, so equal recorded positions produce adjacent anchors.
The [decoder rule](internal-encoding.md#legacy-empty-text-marks) applies to
stored operations only. Keep rejecting empty selections in
`TextHandler::validate_mark_args`. See `legacy_split_character_mark_preserves_later_edits`
in `crates/loro/tests/text_invalid_ops.rs`.

## Where local text goes next to style anchors

`RichtextState` (`crates/loro-internal/src/container/richtext/richtext_state.rs`)
keeps every style's start and end anchors in the text. An anchor has entity
length 1 and length 0 in bytes, Unicode, UTF-16, and event indexes, so one user
position can name several entity positions: the gaps of the run of anchors
between the two displayed neighbours (`locate_insert_gap`).

### Local text inserts (loro-dev/loro#1240)

`TextHandler::insert` (attached, through `insert_with_txn_and_attr`, and
detached) uses `get_entity_index_for_local_text_insert`. The rule is stated on
what the user sees, not on anchors. Per style key, with L and R the displayed
neighbours and their resolved values (`resolve_styles`: greatest
`(lamport, peer)`, null means absent), the new text should get
(`desired_insert_styles`):

1. the value L and R share;
2. else L's value if the style op it comes from expands after;
3. else R's value if its op expands before;
4. else nothing.

So nothing comes from a style no displayed character carries (an unmark leaves
no value, and a deleted character is not a neighbour), and two documents that
display the same styles give the same result whatever their hidden anchors.

`plan_insert_in_anchor_run` walks the run's gaps, keeping the styles that cover
each (L's styles, plus a start anchor's style, minus an end anchor's), and
picks a gap whose resolved values equal the desired ones, the one nearest the
legacy pick below (ties go left).

- `StyleRangeMap` leaves keep only each key's winner
  ([style-range-map.md](style-range-map.md)). When the run closes L's winner of
  a key, the planner asks the active-range index for the next covering op
  (`StyleRangeMap::highest_covering_below`), and stops at the first op the run
  does not close: that op covers every gap, so lower ones never win.
- Cost (loro-dev/loro#1420 review). Fast path: when the first anchor is one
  new text stays in front of (the legacy pick is gap 0) and the left
  neighbour's resolved styles already equal the desired ones, gap 0 wins
  without walking the run; the right neighbour comes from one Unicode query
  (`right_neighbour_after_anchors`). This is typing at the end of a style.
  Mirror: when the legacy pick is gap `n` and the right neighbour's styles
  already equal the desired ones, gap `n` wins after the pointer walk that
  finds the legacy pick (O(n), as `find_best_insert_pos`), with no Level B
  lookups. Otherwise the run is walked once with `GapCover`: per key, the ops
  started in the run (by priority) and the left neighbour's highest op the run
  has not closed, so each anchor updates one key's winner and the mismatch
  count. The chosen gap is replayed to build the fixes. A run of `n` anchors
  costs O(n log n), plus the Level B lookups when the run closes a left
  winner: `highest_covering_below` can scan every lower-priority op of that
  key, wherever it lies, so that term depends on how many ops of the key
  exist, not on `n` (the mirror fast path avoids it for typing after a
  one-character style next to many marks of the same key elsewhere).
  Recomputing every gap's whole cover made one keystroke after `n` marks of
  one key Θ(n²) (69 ms at n = 4000 in release). Checks:
  `local_insert_planner_work_is_not_quadratic_in_the_anchor_run` (work
  counter, which also counts Level B candidates),
  `perf_typing_next_to_many_anchors` (ignored benchmark; prints the first
  keystroke separately, since later ones usually leave the run), and the
  loro.js timing test in `richtext-insert-styles.test.ts`. loro.js
  `#localInsertPlan` has the gap-0 fast path and the incremental walk; it
  reads the left neighbour's lower ops from the element's style history, so it
  needs no Level B lookups.
- A start anchor whose end is not in this version (op-level frontiers,
  loro-dev/loro#1165; `StyleRangeMap::unclosed_start_leaf`) adds nothing to
  the cover: the style applies to nothing yet. It still counts as an entity
  position. loro.js checks that the end anchor (`counter + 1`) is in the
  sequence, since `forkAt` an op-level version rebuilds history with no
  `_styleVersion` to filter by.
- A gap between the start and end anchor of one style that both lie in the
  run is never chosen. Such a style covers no displayed character; typing into
  it would revive it, and a shallow snapshot may have redacted its value
  ([shallow-snapshot-style-redaction.md](shallow-snapshot-style-redaction.md)),
  so full and shallow replicas would render the new text differently. Gaps
  `0` and `n` are never inside such a pair. If no gap matches (concurrent anchors in an
unlucky order, e.g. `bold` start before `sup` start where only `sup` is
wanted), it takes the gap with the fewest wrong keys and returns
`InsertStyleFix`es: after the insert op, the handler writes a mark (the
desired op's value and expand flag) or an unmark (the wrong op's flag,
`to_delete`) over exactly the new text (`mark_with_txn_and_flag`). Each
mark adds two anchors, so every fix resolves its entity range again from the
caller's position and length (`prepare_mark_params`, which also skips a mark
that changes nothing); a range computed once goes stale after the first fix. An insert
with attributes (`apply_delta`) sets every key itself and writes no fixes.
`PosType::Entity` names one exact position and keeps the legacy rule.

Why the old anchor-only rule was wrong (all four shapes of #1240): it used one
stop for every key, so an anchor of one key carried the text past another
key's anchor; it treated anchors of unmarked or deleted styles like live ones,
and an unmark is a style with the expand reversed (`ExpandType::reverse`), so
after unmarking a both-expanding style the scan stopped inside the original
pair; and two adjacent marks with one value leave a gap between the first's
end and the second's start that one mark does not have.

### Legacy rule (mark endpoints, `PosType::Entity`, tie-break)

`find_best_insert_pos` picks one gap by anchors alone:

1. Scan the anchors after the previous character from left to right. Stop at
   the first anchor that new text stays in front of
   (`insert_stays_before_anchor`): the start of an unmark (null or false
   value), or an anchor that prefers inserts before it
   (`TextStyleInfoFlag::prefer_insert_before`: a start anchor that does not
   expand before, an end anchor that expands after).
   Insert in front of it, or after the run when no anchor stops the scan.

Both ends of `TextHandler::mark` go through `get_entity_index_for_text_insert`,
which applies this rule. loro.js mirrors both: `LoroText.#insertPosition`
(legacy) and `LoroText.#localInsertPlan` (local inserts).

## The insert cursor cache

`get_entity_index_for_text_insert` first tries the cursor left by the previous
lookup or insert (`try_get_cached_cursor`), so consecutive typing skips the
tree query. The cache is only used where the anchor rules cannot move the
insert (`anchor_rules_may_move_insert`):

- the text has no style;
- the cursor is inside a text chunk, between two text chunks, or at the start
  or end of the text;
- the cursor is at the end of a text chunk and the next element is an anchor
  that new text stays in front of. The scan stops at that anchor, so the answer
  is the cursor itself; this is typing at the end of a bold range.

A cursor on an anchor, or at the start of a text chunk right after an anchor,
falls back to `find_best_insert_pos`. Local text inserts
(`get_entity_index_for_local_text_insert`) use the cache only inside text,
between text chunks, or at a text end; at the end of a text chunk followed by
anchors they plan from that run directly, without the tree query. Typing continues from the end of the new
text, which is usually followed by text or by an anchor the text stays in front
of, so typically only the first keystroke next to an anchor pays for the query.
Before loro-dev/loro#1135 the cache was trusted at
every chunk boundary, so the side of an anchor that text landed on depended on
the previous lookup (a no-op `unmark` could move the next insert into a style).

The cache stores one surviving leaf and five inline prefix indexes. A read
miss preserves the cache. A partial single-leaf text deletion reuses the
leaf and records its event-coordinate and entity prefixes. A removed leaf,
a style anchor deletion, or a multi-leaf delete clears the cache. A later
insert still checks the anchor rules before using the cached cursor.

For plain text, validated event offsets are entity offsets if all three lengths
(events, Unicode scalars and entities) agree. Checking just events against
entities is insufficient. In WASM, two astral characters add two UTF-16 units
and a single mark adds two entities, so the totals could agree by accident.
In this case `short_text.test.ts` checks that the normal conversion still runs.

When offsets do agree, `TextHandler::insert_with_txn_and_attr` can leave locating the
leaf to the insertion itself. `RichtextState::text_ranges_for_delete` uses the
leaf on the right at a boundary, takes the deleted ID from that leaf and saves
the cursor for `drain_by_entity_index`. Multi-leaf deletes still walk each
span and split by ID. Debug builds check the ranges against the general lookup.

- Test: `richtext_state/insert_pos_cache_test.rs` compares every cached answer
  with a cold lookup for all five `PosType`s on random documents (all expand
  types, overlapping styles, null/false values, adjacent and empty anchor
  pairs, astral/ZWJ/flag text). It also compares randomized UTF-16 replacements
  with a cold cursor and a new document replayed from full updates.
  `LORO_INSERT_CACHE_SEEDS=<n>` runs more seeds for the position lookup test.
- Benchmark: `crates/loro/examples/richtext_typing_bench.rs` (typing next to
  and away from anchors; see its header for how to run it).

## Delete op IDs

A text delete op records its position and the ID of its first deleted character
(`start_id`). `get_text_entity_ranges` splits a local delete into runs that are
contiguous in both entity position and ID, and the handler writes them last run
first. Up to `loro-crdt` 1.16.3 the WASM build tested ID contiguity with the
UTF-16 length, so after an astral character a delete could record a `start_id`
that names other characters (fixed in loro-dev/loro#1135).

Replaying a delete by position (`Tracker::delete`) gives the right text, but
some readers trust `start_id`: placeholders from a shallow snapshot take their
real IDs from it (`CrdtRope::delete`), so a shallow import can end with other
text than a full import, and a cursor on a deleted character that no delete op
names does not resolve. Histories that already contain such deletes are tracked
in loro-dev/loro#1149.

### Existing histories (loro-dev/loro#1149)

Not repaired in code: the op bytes are immutable history, and the readers that go
wrong have nothing but `start_id` to go on. A shallow import's placeholders stand
for trimmed history whose IDs are unknown, and a cursor on a character that no
delete names has no op to follow. Deriving IDs from positions there would mean
seeding the shallow tracker from the root state's per-character IDs, a large
change to diff calculation for a narrow legacy case. Advice for affected
documents (edited with WASM `loro-crdt` ≤ 1.16.3, astral characters, deletes
spanning several insert runs):

- Full imports, full snapshots, and checkouts replay deletes by position and are
  correct.
- Take shallow snapshots at the latest frontiers, or at any version after the
  last delete written by an affected build. The root state then comes from a
  positional replay, and the bad `start_id`s lie before the root.
- Re-create cursors on text that such a delete removed (`getCursor` after
  loading) instead of resolving stored ones, or store positions for these
  documents.

## Static delta reads versus incremental events (#1241)

Verified against code 2026-12-04.

`state::richtext_state::RichtextState::get_delta` and the detached branch of
`TextHandler::get_delta` both delegate to `container::richtext::RichtextState::to_text_delta`,
which compares neighboring runs via zero-allocation
`StyleMeta::same_effective_values` (ignoring `LoroValue::Null`, `lamport`, and
`peer`) and calls `StyleMeta::to_option_map_without_null_value` once per merged
run. A removed style and an absent style represent the same static state.
`get_richtext_value` merges runs the same way before emitting
`StyleMeta::to_value`. Keep the null-valued anchors in the document, and keep
`to_option_map` in incremental diff/event conversion: a retain with
`{ bold: null }` tells the consumer to remove bold. Regression coverage lives in
`tests/richtext_unmark_runs.rs` and WASM `tests/richtext.test.ts`.

## Editing a long pasted chunk

Verified against code 2026-12-04.

A single paste can occupy one `TextChunk` in the rich-text B-tree. A tree
lookup finds the chunk, then the edit must locate a byte boundary inside it.
`TextChunk` stores the byte, Unicode scalar and UTF-16 lengths. `byte_offset`
uses a forward bulk skip or, when the suffix is known to be shorter in bytes,
counts whole scalars back from the end. In valid UTF-8 each leading byte at or above
`0xf0` adds one extra UTF-16 unit to the scalar count.

`TextChunk::encoded_range` locates the end relative to the start it just
found. Splitting or deleting in the middle derives the surviving suffix's
lengths from the original totals. Its first op ID advances by the original
number of scalars up to the end of the deletion. A WASM deletion reports the
removed range in UTF-16 units. At an offset inside a multi-byte character or
surrogate pair the conversion functions return the containing scalar in
`Err`. The editing APIs reject these offsets.

Repeated backspaces at the end of a chunk visit just the removed characters
inside that chunk. A first edit in the middle of a large mixed-width chunk can
still scan to the boundary. The chunk tests check each boundary against Rust
strings, including the IDs of both sides after a middle deletion.

On arm64 macOS, five alternating release-build runs compared this change with
`48c1f8427943d43bede61527951df20d5c1e7ba0`. Each run pasted 65,536 scalars of
repeated `aé文😀`, committed, then deleted one scalar per commit 256 times.
The table gives the median time for the paste and all 256 edits together.

| API and starting position | Baseline | With this change | Speedup |
| --- | ---: | ---: | ---: |
| Node/WASM, end | 466.51 ms | 2.68 ms | 174× |
| Rust `delete_utf16`, end | 133.70 ms | 0.79 ms | 169× |
| Rust `delete`, end (scalar offsets) | 16.24 ms | 0.69 ms | 23× |
| Node/WASM, middle | 131.89 ms | 4.46 ms | 30× |

The native B4 real-world editing trace, which commits once after replaying the
whole recording, took 46.98 ms on the baseline and 45.35 ms with this change.
Both WASM builds also reproduced the recording's reference final text.

Run the benchmarks from the repository root. The backspace benchmarks also
report the paste and edit times separately and check the entire final text.
The `char_at` benchmark samples the front, middle and end of one large chunk.

```sh
cargo test --release -p loro --test perf_large_text perf_backspace_after_paste -- --ignored --nocapture
node crates/loro-wasm/scripts/bench-text-backspace.cjs # after building the Node package
cargo test --release -p loro --test text_slice_scaling char_at_within_a_large_paste -- --ignored --nocapture
cargo run --release -p examples --example b4_bench -- edit 2
```
