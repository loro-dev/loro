# Undo/Redo of Text Styles Next to Collaborators' Edits

Verified against code 2026-11-30.

## Rule

Text styles follow the shared undo rule ([undo-log.md](undo-log.md), "Which
ops an undo may revert": a step reverts only an op of this peer that is in
effect; restored values keep their writer), applied per character and style
key, on each text the step's own style ops mark. With `winner` the key's
winning style op on the character (`StyleValue::get`: highest lamport, then
peer):

1. `!Provenance::is_own_effective_op(step, winner)`: another peer's op is in
   effect, directly or through a value an undo wrote back for it. The key is
   left alone (removed from the step's attributes).
2. `step.contains(winner)`: the key gets the value of the latest covering op
   outside the step, or `null` if none is left, overriding the transformed
   diff. When that op exists and the step's write produces a new winner, the
   new op is recorded as restoring it (`record_style_restores`).
3. Otherwise (another op of this peer is in effect): the transformed
   attribute stands. Undo/redo of deletes re-inserts text as new elements: a
   redo of a mark can target such copies, which the original style ops do not
   cover, and only the positional diff knows them
   (`crates/loro/tests/large_text_time_travel.rs` caught this).

So:

- a collaborator's later mark or unmark of the same key wins over the undo and
  over a redo (loro-dev/loro#1229, both cases);
- text a collaborator inserted, concurrently or later, that took the step's
  style (it lies between the style's anchors, so the step's op wins there)
  loses it with the rest of the range (the undo half of loro-dev/loro#1009),
  also when nothing the step marked is left;
- a collaborator's own style next to the undone range stays;
- a collaborator's value an undo wrote back is theirs: A red, B blue, A red,
  two undos leave blue (`undo_leaves_a_restored_collaborator_style_alone`).

## Where

`LoroDoc::undo_internal_with` (`loro.rs`) calls
`undo::text_styles::restyle_text_diffs` on the transformed step, at the latest
state, before anything is applied. The texts to correct are the containers of
the `StyleStart` ops in the step's spans (`marked_texts`, `OpLog::iter_ops`),
not the texts whose diff has a styled retain: a collaborator may have deleted
everything the step marked except text they typed inside it, which leaves the
positional diff with nothing to unstyle (and `undo()` used to return `false`).
For each such text still reachable it reads
`RichtextState::undo_style_overrides` (`container/richtext/richtext_state.rs`),
which walks the text chunks with the style ranges
(`StyleValue::latest_without`, `style_range_map.rs`), and rewrites the text's
retains, adding a text diff when the step had none. After the step applied,
`record_style_restores` walks those texts' style ranges
(`RichtextState::restored_style_winners`, `StyleValue::restore_by_step`): where
a new op (lamport at or above the op log's next lamport before the step) wins a
key whose previous winner was a step op, it wrote back the latest op outside
the step, the same op the first pass read, so it is recorded as restoring it.
No character positions are needed, so moved text does not matter. Inserts and deletes of the
step are kept as they are.

A step served by its recorded inverse ([undo-log.md](undo-log.md)) has no
style ops: marks are never recorded (`txn.rs` `local_op_inverse_diff` returns
`None` for them), so such steps skip the history read entirely.

## Why not the positional transform

The step's inverse is transformed against the composed remote diff
(`undo::undo`, step 3) with `left_prior = true`, which keeps the inverse's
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
loaded by the checkouts such a step does), walks each marked text's style
ranges once to see if the step's ops are there, then its text chunks once
(one provenance probe per chunk and key), and after applying walks its style
ranges once more: O(ops + chunks + style ranges), on top of the checkouts mark
undo already does. A step served by a recorded inverse (typing) skips all of
it.

Measured 2026-11-30 (release, one undo+redo pair of a 1000-char mark with a
concurrent remote insert, averaged over 40 steps, three runs, same binary with
the restyle switched off for comparison; shared machine, noisy):

| Document | With | Without |
| --- | --- | --- |
| 100k chars / 1k marks, mean per step | 0.90-1.10 ms | 0.76-1.19 ms (noise) |
| 1M chars / 10k marks, mean per step | 3.09-3.69 ms | 1.49-1.69 ms |
| 1M chars / 10k marks, steady step (last) | 1.9-3.2 ms | 0.64-0.72 ms |
| typing undo/redo | 0.007-0.008 ms | 0.007-0.011 ms |

On the 1M-char text the chunk walk is about 1.3 ms and the post-apply style
range walk about 0.4 ms. A first post-apply pass that walked the text and
matched restores per chunk cost 4-6.6 ms per step; walking style ranges only
fixed that. Possible next step: confine both walks to the entity window of the
step's style ops plus the transformed diff's styled retains (rule 1 must still
see the latter).

Tests: `crates/loro/tests/undo_text_style_concurrent.rs`,
`crates/loro-internal/src/undo/text_styles.rs`, and
`crates/loro-wasm/tests/undo_text_styles.test.ts` (UTF-16 positions).
