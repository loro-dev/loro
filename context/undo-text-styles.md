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
3. Otherwise (another op of this peer is in effect): the diff's write stands.
   Undo/redo of deletes re-inserts text as new elements: a redo of a mark can
   target such copies, which the original style ops do not cover, and only the
   positional diff knows them (`crates/loro/tests/large_text_time_travel.rs`
   caught this).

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
(`StyleRangeMap::walk_forward_from`). `marked_texts` returns `Vec<ContainerID>`
so `has_step_ops: bool` tells `undo_style_overrides` whether any step style ops
exist on that text. Debug builds compare the windowed answer with the full walk
(`debug_assert_eq!`). Only style ranges with a decision are
converted to event positions (one tree query per boundary). The caller drops
the kept keys from the diff's retains (`without_kept_keys`, over the sparse
ranges) and applies the marks in the step's transaction
(`apply_marks`). A mark that writes an op makes its `StyleStart` the new
winner on its range. That is the first op the mark emits, so it takes the
restore the caller announced (`txn::RestoreRecorder`); a mark that writes
nothing records nothing, and the log reaches `Provenance` only when the step
succeeds. There is no pass after applying. Inserts and deletes of the step are
kept as they are.

A step served by its recorded inverse ([undo-log.md](undo-log.md)) has no
style ops: marks are never recorded (`txn.rs` `local_op_inverse_diff` returns
`None` for them), so such steps skip the history read entirely.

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

`DeltaRope::transform` (`crates/delta`) still ignores retain attributes
(`FIXME: transform the attributes`). Undo does not rely on it; changing it is a
separate, public `loro-delta` change.

## Limits

- A text is only rewritten if one of the step's style ops is still in its
  state (`undo_style_overrides` returns `None` otherwise).
- A collaborator's style op that covers a re-inserted copy but is older than
  the step also wins (rule 1).
- No provenance is recorded for rule 3 (the transformed value's writer is not
  known) or for a write back to no style (nothing to point at).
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
