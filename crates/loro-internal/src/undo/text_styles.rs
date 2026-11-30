//! Text styles of an undo/redo step, decided per character and style key by
//! the rule in `undo::provenance` (context/undo-log.md, "Which ops an undo may
//! revert").
//!
//! The transformed inverse of a step is positional: it cannot tell which style
//! keys a collaborator changed after the step (import events report a run's
//! whole style set), nor which concurrently inserted text took the step's style
//! (loro-dev/loro#1229, loro-dev/loro#1009). The state knows both: every
//! character keeps the style ops that cover it. See
//! `context/undo-text-styles.md`.

use std::ops::Range;

use loro_common::{ContainerID, IdLp, IdSpan, InternalString, LoroResult};
use loro_delta::DeltaItem;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::provenance::{resolve_remap, Provenance, StepOps};
use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::{richtext_state::StyleMark, StyleOp},
    },
    cursor::PosType,
    event::{Diff, TextDiff},
    op::InnerContent,
    txn::Transaction,
    undo::DiffBatch,
    LoroDoc,
};

type KeptKeys = SmallVec<[InternalString; 2]>;

/// The style writes a step makes besides its positional diff, from
/// [`restyle_text_diffs`]: applied by [`apply_style_marks`] in the step's
/// transaction, then recorded by [`record_style_restores`].
#[derive(Default)]
pub(crate) struct StyleWrites {
    /// Per text (the container actually written, after `container_remap`),
    /// the marks that write values back.
    texts: Vec<(ContainerID, Vec<StyleMark>)>,
    /// `(new op, restored op)` for each mark that wrote an op, filled by
    /// [`apply_style_marks`].
    restores: Vec<(IdLp, IdLp)>,
}

/// Decide the text styles of `diff`, the undo/redo step of `span` about to be
/// applied to the latest state. Texts looked at: those the step's style ops
/// mark, and those whose diff writes a style. On each, after
/// `container_remap`, per character and style key, with `winner` the key's
/// winning op there:
///
/// - one of the step's ops: the step's op is removed and the remaining ops
///   decide: the key is set to the latest covering op outside the step, or to
///   no style. That write is a separate mark per restored op (adjacent ranges
///   restoring different peers' ops must stay separate ops, each with its own
///   provenance), and the diff's write of the key is dropped;
/// - not [`Provenance::is_own_effective_op`]: another peer's op is in effect;
///   the diff's write of the key is dropped;
/// - otherwise (another op of this peer, e.g. on text an earlier undo/redo
///   re-inserted, which the step's ops do not cover) the diff's write stands.
///
/// The texts the step's style ops mark matter even when `diff` has nothing
/// there: a collaborator may have deleted everything the step marked except
/// text they typed inside it. A step served by a recorded inverse has no style
/// ops (marks are never recorded, `txn.rs` `local_op_inverse_diff`);
/// `has_style_ops = false` skips reading its history.
pub(crate) fn restyle_text_diffs(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    span: IdSpan,
    has_style_ops: bool,
    step: &StepOps,
    provenance: &Provenance,
    view: &mut super::remap::ContainerView,
) -> StyleWrites {
    let mut writes = StyleWrites::default();
    // Per text: the event ranges the diff writes styles on (the rule's
    // "another peer wins" check), and how many style ops of the step mark it.
    let mut texts: Vec<(ContainerID, Vec<Range<usize>>, usize)> = Vec::new();
    let mut index: FxHashMap<ContainerID, usize> = FxHashMap::default();
    if has_style_ops {
        for (cid, n) in marked_texts(doc, span) {
            index.insert(cid.clone(), texts.len());
            texts.push((cid, Vec::new(), n));
        }
    }
    for cid in diff.order.iter() {
        let Some(Diff::Text(t)) = diff.cid_to_events.get(cid) else {
            continue;
        };
        let styled = styled_ranges(t);
        if styled.is_empty() {
            continue;
        }
        match index.get(cid) {
            Some(&i) => texts[i].1 = styled,
            None => texts.push((cid.clone(), styled, 0)),
        }
    }
    if texts.is_empty() {
        return writes;
    }
    let in_step = |op: &StyleOp| step.contains(op.idlp());
    let may_revert = |op: &StyleOp| provenance.is_own_effective_op(step, op.idlp());
    let mut kept = Vec::new();
    for (cid, styled, step_ops) in texts {
        // The step's style ops may mark a text its diff does not name.
        view.cover(&mut doc.state.lock(), &cid);
        let target = resolve_remap(&view.map, &cid);
        let Some(idx) = doc.arena.id_to_idx(target) else {
            continue;
        };
        let overrides = {
            let mut state = doc.state.lock();
            // A deleted text keeps its state, but the step does not touch it.
            if state.is_deleted(idx) {
                continue;
            }
            state.with_state_mut(idx, |state| {
                state.as_richtext_state_mut().and_then(|text| {
                    text.undo_style_overrides(in_step, may_revert, &styled, step_ops)
                })
            })
        };
        let Some(overrides) = overrides else {
            continue;
        };
        kept.push((cid.clone(), overrides.keep));
        if !overrides.marks.is_empty() {
            writes.texts.push((target.clone(), overrides.marks));
        }
    }
    for (cid, keep) in kept {
        if let Some(Diff::Text(text)) = diff.cid_to_events.get_mut(&cid) {
            *text = without_kept_keys(text, &keep);
        }
    }
    writes
}

/// Apply the step's own style writes in its transaction, before its positional
/// diff (marks do not move event positions, so the diff still applies). A mark
/// that writes an op makes it the winner of its key on its range; remember
/// which op it restored.
pub(crate) fn apply_style_marks(
    doc: &LoroDoc,
    txn: &mut Transaction,
    writes: &mut StyleWrites,
) -> LoroResult<()> {
    for (cid, marks) in &writes.texts {
        let Some(text) = doc
            .get_handler(cid.clone())
            .and_then(|h| h.into_text().ok())
        else {
            continue;
        };
        for m in marks {
            let lamport = txn.next_lamport();
            text.mark_with_txn(
                txn,
                m.start,
                m.end,
                m.key.clone(),
                m.value.clone(),
                PosType::Event,
            )?;
            // A mark's first op is its `StyleStart`, the style's op id.
            if let Some(restored) = m.restored.filter(|_| txn.next_lamport() > lamport) {
                writes
                    .restores
                    .push((IdLp::new(*txn.peer(), lamport), restored));
            }
        }
    }
    Ok(())
}

/// After the step applied: each op the step's marks wrote restored a value's
/// op; remember it.
pub(crate) fn record_style_restores(writes: StyleWrites, provenance: &mut Provenance) {
    for (written, restored) in writes.restores {
        provenance.record_restore(written, restored);
    }
}

/// The texts the style ops in `span` mark, in first-seen order, each with how
/// many style ops of the span mark it.
fn marked_texts(doc: &LoroDoc, span: IdSpan) -> Vec<(ContainerID, usize)> {
    let mut texts: Vec<(ContainerID, usize)> = Vec::new();
    let mut seen: FxHashMap<ContainerIdx, usize> = FxHashMap::default();
    let oplog = doc.oplog.lock();
    for op in oplog.iter_ops(span) {
        if !matches!(
            op.op().content,
            InnerContent::List(InnerListOp::StyleStart { .. })
        ) {
            continue;
        }
        if let Some(&i) = seen.get(&op.container()) {
            texts[i].1 += 1;
        } else if let Some(cid) = doc.arena.get_container_id(op.container()) {
            seen.insert(op.container(), texts.len());
            texts.push((cid, 1));
        }
    }
    texts
}

/// The event ranges (in the text before the step) whose retains in `diff`
/// write a style.
fn styled_ranges(diff: &TextDiff) -> Vec<Range<usize>> {
    let mut ans: Vec<Range<usize>> = Vec::new();
    let mut pos = 0;
    for item in diff.iter() {
        match item {
            DeltaItem::Retain { len, attr } => {
                if !attr.0.is_empty() {
                    match ans.last_mut() {
                        Some(last) if last.end == pos => last.end = pos + len,
                        _ => ans.push(pos..pos + len),
                    }
                }
                pos += len;
            }
            DeltaItem::Replace { delete, .. } => pos += delete,
        }
    }
    ans
}

/// `diff` with the keys of `keep` removed from its retains. `keep` is sorted,
/// disjoint event ranges of the text `diff` applies to.
fn without_kept_keys(diff: &TextDiff, keep: &[(Range<usize>, KeptKeys)]) -> TextDiff {
    let mut ans = TextDiff::new();
    let mut ranges = keep.iter().peekable();
    // Position in the text before the step (retains and deletes advance it).
    let mut pos = 0;
    for item in diff.iter() {
        let (len, attr) = match item {
            DeltaItem::Retain { len, attr } => (*len, attr),
            DeltaItem::Replace {
                value,
                attr,
                delete,
            } => {
                ans.push_replace(value.clone(), attr.clone(), *delete);
                pos += delete;
                continue;
            }
        };
        let end = pos + len;
        while pos < end {
            while ranges.peek().is_some_and(|(r, _)| r.end <= pos) {
                ranges.next();
            }
            match ranges.peek() {
                Some((r, keys)) if r.start <= pos => {
                    let n = r.end.min(end) - pos;
                    let mut attr = attr.clone();
                    attr.0
                        .retain(|key, _| !keys.iter().any(|k| k.as_str() == key));
                    ans.push_retain(n, attr);
                    pos += n;
                }
                next => {
                    let n = next.map_or(end, |(r, _)| r.start.min(end)) - pos;
                    ans.push_retain(n, attr.clone());
                    pos += n;
                }
            }
        }
    }
    ans.chop();
    ans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::TextMeta;
    use loro_common::LoroValue;

    fn attrs(pairs: &[(&str, LoroValue)]) -> TextMeta {
        TextMeta(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn keys(names: &[&str]) -> KeptKeys {
        names.iter().map(|k| InternalString::from(*k)).collect()
    }

    #[test]
    fn kept_keys_are_dropped_from_retains_only() {
        let mut diff = TextDiff::new();
        diff.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        diff.push_retain(
            2,
            attrs(&[("bold", LoroValue::Null), ("color", LoroValue::Null)]),
        );
        diff.push_insert("xy".into(), attrs(&[("color", true.into())]));
        diff.push_delete(1);
        let keep = vec![
            (2..3, keys(&["color"])),
            (3..4, keys(&["bold", "color"])),
            (4..7, keys(&["color"])),
        ];
        let ans = without_kept_keys(&diff, &keep);
        let mut expected = TextDiff::new();
        expected.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        expected.push_retain(
            1,
            attrs(&[("bold", LoroValue::Null), ("color", LoroValue::Null)]),
        );
        expected.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        expected.push_insert("xy".into(), attrs(&[("color", true.into())]));
        expected.push_delete(1);
        assert_eq!(ans, expected);
    }
}
