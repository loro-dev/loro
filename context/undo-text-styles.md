# Undo/Redo of Text Styles Next to Collaborators' Edits

Verified against code 2026-12-24.

## Rule

Text styles follow the shared undo rule ([undo-log.md](undo-log.md), "Which
ops an undo may revert": a step reverts only an op of this peer that is in
effect; restored values keep their writer), applied per character and style
key. They are one kind of target of the single ownership stage
(`undo::ownership::decide`), which calls `text_styles::restyle_text_diffs`;
their losing writes are read from the state instead of the op log. The texts: those the step's own style ops mark, plus those whose
transformed diff writes a style, each checked as the container actually
written (after `container_remap`). With `winner` the key's winning style op
on the character (`StyleValue::winner`: highest lamport, then peer):

1. `!Ownership::owns_value(winner)` (`Provenance::is_own_effective_op`):
   another peer's op is in effect, directly or through a value an undo wrote back for it. The diff's
   write of the key there is dropped.
2. When the step wins directly or through a later local restore, remove the
   step and the later local writes already undone. Set the key to the latest
   remaining covering op, or clear it when none remains. Apply a separate
   mark per range and restored op (`StyleMark`) in the same transaction
   while the text is reachable and drop the diff's write of that key.
   Each mark is applied with its restored op announced to the
   transaction (`Transaction::with_restores`), so the `StyleStart` it writes is
   logged as restoring that op.
3. A checkout can report other keys alongside the one the step changed.
   Leave later marks alone outside the ranges the step wrote for that key.
   Within those ranges, keep the diff's write when it changes the value.
   Skip a repeated value so the new mark cannot extend the range.
   On characters re-inserted by an undo, check which style the step originally
   changed and who wrote the previous value (see below).

The text must be reachable when its marks are written. For live text,
`StyleWrites::apply_visible` consumes the plan before a native movable-list
removal can hide the text. Only `DeferredStyles` can enter the next phase.
For text under a deleted tree node or mergeable marker,
`DocState::recovery` tells `restyle_text_diffs` that the text keeps its
state. It checks the winning op while the text is hidden and defers writes
until the parent returns. `apply_diff_with_movable_undo` checks reachability
again. `DeferredStyles::apply_before_edit` takes the marks once per text
before its positions change, using the same transaction. A fresh copy gets its own full content instead.
See [undo-log.md](undo-log.md), "Which state comes back".

Why rule 2 writes separate marks: the delta rope joins adjacent retains with
equal attributes, so one diff write over two ranges restoring the same value
from different ops (A's blue on `x`, B's blue on `y`) became one op, and a
provenance entry holds one origin: the next undo saw B's writer on A's `x` and
left it (`undo_keeps_writers_of_adjacent_restored_styles_apart`).

**Successive undos.** A marks red, B marks yellow, then A marks green and
blue in separate steps. Undoing blue writes green with a new op id. Leaving
the next undo to the positional diff would show yellow but lose B's identity.
Undoing red could then erase yellow. The diff can also miss a concurrent
style that lost to green.

`Ownership::effective_style_op` first tests whether the step wrote the winner
directly. For a later winner by this peer it follows only the links recorded
by successful undo and redo transactions (`ProvenanceCore::effective_op`).
It stops at the first op in the step, so redo still recognizes its own undo.
If a later winner restored the step, `Decider::range` excludes the step and
the intervening local writes that were undone. Another peer's candidate may
then win. A plain edit that happens to write the same style has no such link.
For instance, an explicit mark applied while tracking was paused can still
protect text inserted inside an older mark of the same color.

**Equal values can have different writers.** B marks the last character
of `ab` red. A marks both red and then changes the last one to yellow.
Undoing twice must leave B's red in effect there. Writing another red mark
to transfer ownership could override B's concurrent clear. Instead,
`Decider::decide` keeps the affected range in the plan. A clear outside
the old anchors can still cover a reinserted character that originally
had a style. Only after selecting the source for each range does
`restyle_text_diffs` suppress unchanged writes. On success, the manager remembers
which local mark was undone and the first Lamport of that step in
`ProvenancePair::relinquished`. The unchanged physical winner still lets
redo recognize the write that undid yellow.

An older step may need different predecessors for different characters of
one such mark. `Decider::range` looks them up at the current style anchors,
ignoring local writes from the relinquished step onwards. An equal predecessor
can itself have been undone. Each lookup then moves strictly farther back.
The records belong to this manager and expire once all older steps are gone.

For example, A extends red from `a` to `ab` and undoes the extension before
receiving B's concurrent yellow on `a`. The extension may still win physically
on `a`. While finding who owned the unchanged red, `Decider::range` skips
different remote values. A local edit of a different value still stops this
lookup. When A undoes the original red, `Decider::decide` considers all
remaining candidates again, so B's yellow or clear can win.

If B already owned the same red, undoing an earlier A step leaves B's
range untouched. The physical red can still hide a late concurrent change
or clear, even one sent by B.

**Characters restored by undo.** Undoing a deletion gives the character a
new id. It can now lie inside a restored mark that never covered the old
character. For example, A extends red from `a` to `ab`, deletes `b` and
turns `a` green. Undoing green and the deletion puts the new `b` under
the restored red. Undoing the extension must clear just `b`.
`Decider::decide_with_copies` leaves newer local characters under a
restored mark to the positional inverse, including when redo wrote the
mark. Resolve each equal-valued predecessor first. For example, after
undoing red on `abc`, red on `bc` may still own the restored `c`. Its
current anchors need the same check, even if the extension made no
visible change on `c`.
The inverse can intentionally leave the copy unchanged. A separate
style key can split such a character into a range with no styled
retains. Check for copies there too.
A character typed while tracking was paused can inherit the restored red
and must lose it with the original mark. Exclude just the positions
inserted by later edits outside this history. For example, appending to
another paragraph between undo cycles must not change which characters
keep their old color. Use event positions (UTF-16 in WASM) in the
current text, after applying any replacements in those later edits.

The range search and the winner check use the same `StyleStepMatch`. Direct
membership queries need only a boolean. See [undo-log.md](undo-log.md),
"Covered text styles", for how repeated restores share entries and how long
the links stay live.

Why the copy is checked: a text an earlier undo recreated is a new container.
The step's style ops are in the old one, so rule 2 never applies there, but the
diff (remapped to the copy) still writes styles; rule 1 keeps a collaborator's
style on the copy (`undo_on_a_recreated_text_keeps_a_style_written_on_the_copy`;
on main this cleared B's blue).

So:

- a collaborator's later mark or unmark of the same key wins over the undo and
  over a redo (loro-dev/loro#1229, both cases);
- text a collaborator inserted, concurrently or later, that took the step's
  style (it lies between the style's anchors, so the step's op wins there)
  loses it with the rest of the range (the undo half of loro-dev/loro#1009),
  also when nothing the step marked is left;
- a collaborator's own style next to the undone range stays;
- a concurrent mark that lost to the undone one decides after the undo (rule
  addition 1, as for maps): A red and B blue concurrently, red wins, undo
  shows blue (`undo_lets_a_concurrent_losing_style_decide`). Text needs no
  history scan for this: `StyleRangeMap`'s Level B active-range index
  (`latest_covering_without`) resolves the highest remaining covering op
  without keeping loser sets per leaf;
- a collaborator's value an undo wrote back is theirs: A red, B blue, A red,
  two undos leave blue (`undo_leaves_a_restored_collaborator_style_alone`);
- redo re-applies this peer's write its undo removed, although that undo wrote
  another peer's value back (B blue, A red, undo, redo: red; the undo's op is
  in the redo step), unless another peer wrote again after the undo (then
  theirs stays): `redo_reapplies_own_style_over_a_value_its_undo_restored`,
  `redo_keeps_a_style_another_peer_wrote_after_the_undo`.

## Where

`undo::ownership::decide` (called once per step by
`LoroDoc::undo_internal_with`, `loro.rs`) calls
`undo::text_styles::restyle_text_diffs` on the transformed step, at the latest
state, before anything is applied. The texts include the containers of the
`StyleStart` ops in the step's spans (`marked_texts`, `OpLog::iter_ops`), not
only the texts whose diff has a styled retain: a collaborator may have deleted
everything the step marked except text they typed inside it, which leaves the
positional diff with nothing to unstyle (and `undo()` used to return `false`).
For each such text that is not deleted (`DocState::is_deleted`, cached) it
reads `RichtextState::undo_style_overrides`
(`container/richtext/richtext_state.rs`). That reads style ranges, not the
text: it starts from the event ranges the diff styles (`styled_ranges`),
converts them to entity ranges, and when `has_step_ops` is true unions them with
the entity ranges of the step's active styles from Level B
(`StyleRangeMap::active_ranges_matching`), then walks those windows forward
(`StyleRangeMap::walk_forward_from`). Each `MarkedText` identifies a text with
step style ops and can also hold its original style decisions for this call.
Debug builds compare the windowed answer with the full walk
(`debug_assert_eq!`). Only style ranges with a decision are
converted to event positions (one tree query per boundary). The caller drops
the kept keys from the diff's retains (`without_kept_keys`, over the sparse
ranges). A key this peer wrote outside the step is dropped only where the diff
writes the value already in effect: that would add a new mark, possibly wider
than the old one, which concurrent text can fall into (loro-dev/loro#1447). The caller applies the marks in the step's transaction
(`apply_marks`). A mark that writes an op makes its `StyleStart` the new
winner on its range. That is the first op the mark emits, so it takes the
restore the caller announced (`txn::RestoreRecorder`); a mark that writes
nothing records nothing, and the log reaches `Provenance` only when the step
succeeds. There is no pass after applying. Inserts and deletes of the step are
kept as they are.

A step served by its recorded inverse ([undo-log.md](undo-log.md)) has no
style ops: marks are never recorded (`txn.rs` `local_op_inverse_diff` returns
`None` for them), so such steps skip the history read entirely.

## Re-inserted characters

Start with `p` on `ab`, remove `p`, delete `b`, then mark `a` with `q`.
Undoing `q` used to write a redundant `p = null` that changed the positions
of the anchors. Without that extra write, undoing the deletion can put the
new `b` inside the unmark and outside the original `p`. Looking only at
the current anchors would restore `p` on `a` alone.

When an older step might touch copies (`UndoTables::last_text_copy` or an
existing container remap) or its row tracks skipped local marks on the text,
`MarkedText::capture` uses the checkout already
made at the end of the step's last run. For each key the step won, it keeps
the written value, the prior value and its writer. `MarkedText::rebase` indexes
the positions retained through the same later edits as the inverse. Later
insertions, including typing while the manager was paused, are excluded.

If a later edit marks a retained range, `keep_later_marks` identifies the
parts where the step did not touch that key. `rebase` drops the inverse
writes there. For example, undoing `q` on `ab` must leave a later skipped
blue `p` alone. If the same group also changed `p` on `b`, only `b` gets its earlier color back.
Check coverage at the end of the step, then filter at the rebased offsets.
With no copies to inspect, discard these decisions before the chunk walk.

`restore_reinserted_styles` checks local characters created after the step.
Where the step's value still applies, it restores the original writer on
the copied portion of the range. A collaborator's current or newly covering
style still wins. Extending `p` over a character already carrying `p` can
require restoring its earlier mark so a second undo/redo cycle works. An
unrelated `q` step has no such claim on `p`. The anchors of a redone mark
may also absorb a copy the redo never touched. In that case the copied
portion is excluded from the mark even if the diff ends before it.

A later local mark made while recording is paused or with an excluded
origin is still a local write (rule 3). Mark `ab` red, delete and restore
`b`, then mark both blue with an excluded origin. Undoing red clears both
letters. Treating every different color on a copy as a remote edit left
`b` blue. Looking up only the blue op's id also fails if a later deletion
undo has re-inserted that letter and its color with fresh ids.

`DiffBatch::record_changes` already composes these edits with imports on
the undo and redo stacks. On the first skipped local mark in a row,
`track_local_marks` switches retained text attributes to per-key ownership
flags. It clears any previous imported attributes, including those in
prefixes for hidden children. New rows above it use the same representation,
so an overwrite in a later row survives folding back into the earlier one.
These flags stay inside the stack. They follow the existing row's lifetime,
memory budget and rollback handling. Public event payloads are unchanged.

A local `EventHint::Mark` names precisely the written key, including a
clear. An import can repeat unrelated keys. For each marked run,
`stack_marks` checks the winning op at the event's target version. A
collaborator's winner clears the local flag even if their edit has the
same color. A local winner on an unrelated key leaves the flag alone.
For example, if B changes A's skipped blue to yellow and back to blue in
a single update, a later undo must still leave B's blue on that character.
B may also have written the same red as A's original step. If A only
skipped a blue mark on the middle letter, its replacement can land inside
A's original red anchors. No fresh mark is needed on that copy. Preserve
B's observed win by excluding the copy from both the planned marks and
the positional inverse, even if the step would otherwise restore a third
peer's earlier green. A key recorded before tracking began or without a
known writer stays undecided.

An import from a subscriber can wait in the observer queue while a
later edit changes the document. If a row needs the style writers and the
state has moved on or a new transaction has started, `Stack::compose_remote_event`
leaves that whole event for catch-up. Reading only its marks later would
risk rebasing the positions twice. A container subscriber can also commit
a new edit before the root callback sees the import. In that order the
manager has already observed a version containing the import and noted
the gap. The late import must not move that version backwards or compose
the same changes again. See
`queued_import_keeps_style_writers_and_rebases_the_undo_once`.

On catch-up, `diff_events_at_target` captures those flags at
the end of each missed stretch, before checkout returns to the live state.
The same offset may now refer to a different letter. All stretches are
read successfully before the manager updates any row. Ordinary imports
read the current winners under the state lock without a checkout.

`MarkedText::rebase` carries the flags on retained ranges. A skipped
local mark on a re-inserted character follows the same positional inverse
as on the original. A collaborator's current winning op still takes
precedence (rule 1).

## Why not the positional transform

The step's inverse is transformed against the composed remote diff
(`DiffBatch::transform_inverse`) with `left_prior = true`, which keeps the inverse's
attributes. Even with priority flipped, a positional delta cannot answer either
question:

- import events report a run's whole style set, not the keys that changed, so
  a remote `{color: blue}` on a run that is also bold comes back as
  `{bold: true, color: blue}`, and dropping its keys drops the undo of bold too;
- a concurrent insert carries the attributes it ended up with; whether they come
  from the undone style or from the inserting peer's own style is only known
  from the ops.

`DeltaRope::transform` (`crates/delta`) preserves each side's own retained
attributes as it shifts positions. The undo stack uses this to carry skipped
local writes. Deciding conflicts between the attributes on the two sides
remains the responsibility of the ownership checks.

## Limits

- A collaborator's style op that covers a re-inserted copy but is older than
  the step also wins (rule 1).
- Plain positional writes and writes back to no style have no known source.
  A deletion inverse carries style values alone. When concurrent writers
  chose the same value and no covering op identifies the other writer on
  the copy, comparing values cannot distinguish the writers.
- Whether a concurrent insert at a style boundary takes the style is decided by
  peer order (anchors are list elements, `tracker/crdt_rope.rs`), not by the
  expand setting; that is merge semantics and is unchanged. See
  loro-dev/loro#1009.

## Cost

A step with style ops reads its own ops once (`iter_ops`, history already
loaded by the checkouts such a step does). Per text: one tree query per
styled-range boundary, a walk over the style ranges in the windows, and one
tree query per decided range. The full walk (O(style ranges)) only runs when
a step op lies outside the windows. A step served by a recorded inverse
(typing) skips all of it.

For potential copies, the existing checkout reads winning style runs
(`RichtextState::visit_style_runs`) without visiting every text chunk.
The latest state drops keys already decided by ownership before checking
for copies in the remaining retains. A planned mark with unchanged
positions and a single matching original restore also skips the chunk walk.
`MarkedText::copies` and `originals_in` each locate the first overlapping
range by binary search and walk just the overlaps. The manager releases
the captured ranges after the step.

Measured 2026-12-24 on one shared machine in release mode. Prepend
ten-character blocks, mark the whole text, delete the middle character
and undo the deletion. Time only the undo of the mark. Redo both edits
and repeat. Each result is the median of 42 timings across six runs,
discarding the first cycle of each run and alternating the build order.

| Blocks | main `b56acd9b` | `d66f397f` | Updated |
| --- | ---: | ---: | ---: |
| 2,000 | 0.30 ms | 0.39 ms | 0.28 ms |
| 20,000 | 2.78 ms | 3.72 ms | 2.75 ms |
| 100,000 | 13.72 ms | 18.69 ms | 12.94 ms |

Measured 2026-11-30 (release, one undo+redo pair of a 1000-char mark with a
concurrent remote insert, averaged over 40 steps, four runs, same binary with
`restyle_text_diffs` switched off for comparison; shared machine, noisy):

| Document | With | Without |
| --- | --- | --- |
| 1M chars / 10k marks, mean per step | 1.55-1.61 ms | 1.52-1.65 ms |
| 1M chars / 10k marks, steady step (last) | 0.81-0.82 ms | 0.64-0.76 ms |
| typing undo/redo | 0.008 ms | 0.008 ms |

History: walking every text chunk and then every style range again after
applying cost +1.5-2.5 ms per step on this document; a per-chunk restore match
cost 4-6.6 ms; reading every style range once (no chunk walk) +0.6 ms.

Tests: `crates/loro/tests/undo_text_style_concurrent.rs`,
`crates/loro-internal/src/undo/text_styles.rs`, and
`crates/loro-wasm/tests/undo_text_styles.test.ts` (UTF-16 positions).
