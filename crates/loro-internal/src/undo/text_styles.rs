//! Text styles of an undo/redo step, decided per character and style key by
//! the rule (context/undo-log.md, "Which ops an undo may revert"), as one kind
//! of target of `undo::ownership::decide`.
//!
//! How a style follows the undo invariant: the target is one style key on one
//! character, and its winner is the covering style op that wins there. Where
//! another peer's op wins, the step's write of the key is dropped. Where an
//! op of the step wins, it is removed and the remaining covering ops decide:
//! the key gets the latest one outside the step (another peer's concurrent
//! mark that lost, for example), or no style, written as one mark per
//! restored op so each keeps its writer. Inserted and deleted text is not
//! affected.
//!
//! The transformed inverse of a step is positional: it cannot tell which style
//! keys a collaborator changed after the step (import events report a run's
//! whole style set), nor which concurrently inserted text took the step's style
//! (loro-dev/loro#1229, loro-dev/loro#1009). The state knows both: every
//! character keeps the style ops that cover it. See
//! `context/undo-text-styles.md`.

use std::ops::Range;

use loro_common::FxHashMap;
use loro_common::{ContainerID, IdSpan, InternalString, LoroError, LoroResult};
use loro_delta::DeltaItem;
use smallvec::SmallVec;

use super::{ownership::Ownership, remap::resolve as resolve_remap};
use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::{richtext_state::StyleMark, StyleOp},
    },
    cursor::PosType,
    event::{Diff, TextDiff},
    handler::{Handler, TextHandler},
    op::InnerContent,
    txn::{Restores, Transaction},
    undo::DiffBatch,
    LoroDoc,
};

type KeptKeys = SmallVec<[InternalString; 2]>;

/// Ranges refer to the text before the step. Write visible marks before a
/// native list edit can hide their text (#1394). Only marks waiting for a
/// retained parent may cross into the positional phase.
#[derive(Default)]
pub(crate) struct StyleWrites {
    pub(crate) relinquished: loro_common::FxHashSet<loro_common::IdLp>,
    visible: Vec<(ContainerID, Vec<StyleMark>)>,
    deferred: FxHashMap<ContainerID, Vec<StyleMark>>,
}

#[derive(Default)]
pub(crate) struct DeferredStyles(FxHashMap<ContainerID, Vec<StyleMark>>);

impl StyleWrites {
    pub(crate) fn is_empty(&self) -> bool {
        self.visible.is_empty() && self.deferred.is_empty()
    }

    pub(crate) fn apply_visible(
        self,
        doc: &LoroDoc,
        txn: &mut Transaction,
    ) -> LoroResult<DeferredStyles> {
        for (id, marks) in self.visible {
            let Some(Handler::Text(text)) = doc.get_handler(id) else {
                return Err(LoroError::NotFoundError("undo text is missing".into()));
            };
            apply_marks(&text, txn, marks)?;
        }
        Ok(DeferredStyles(self.deferred))
    }
}

impl DeferredStyles {
    /// Called only after the reachability check, before positions change.
    /// An ancestor may still be hidden, in which case its marks stay unwritten.
    pub(crate) fn apply_before_edit(
        &mut self,
        doc: &LoroDoc,
        id: &ContainerID,
        handler: &Handler,
    ) -> LoroResult<()> {
        let Some(marks) = self.0.remove(id) else {
            return Ok(());
        };
        let Handler::Text(text) = handler else {
            unreachable!("style writes target text")
        };
        let mut guard = doc.txn.lock();
        let txn = guard
            .as_mut()
            .ok_or_else(|| LoroError::TransactionError("undo transaction is missing".into()))?;
        apply_marks(text, txn, marks)
    }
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
/// - not [`Ownership::owns_value`]: another peer's op is in effect;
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
    rule: &Ownership,
    view: &mut super::remap::ContainerView,
) -> StyleWrites {
    let mut writes = StyleWrites::default();
    // Per text: the event ranges the diff writes styles on (the rule's
    // "another peer wins" check), and whether any style op of the step marks it.
    let mut texts: Vec<(ContainerID, Vec<Range<usize>>, bool)> = Vec::new();
    let mut index: FxHashMap<ContainerID, usize> = FxHashMap::default();
    if has_style_ops {
        for cid in marked_texts(doc, span) {
            index.insert(cid.clone(), texts.len());
            texts.push((cid, Vec::new(), true));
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
            None => texts.push((cid.clone(), styled, false)),
        }
    }
    if texts.is_empty() {
        return writes;
    }
    let may_revert = |op: &StyleOp| rule.owns_value(op.idlp());
    for (cid, styled, has_step_ops) in texts {
        // The step's style ops may mark a text its diff does not name.
        view.cover(&mut doc.state.lock(), &cid);
        let target = resolve_remap(&view.map, &cid);
        let Some(idx) = doc.arena.id_to_idx(target) else {
            continue;
        };
        let later = rule.later.and_then(|later| {
            later.changes_for_target(target, || doc.state.lock().needs_movable_copy(target))
        });
        let inserted = later_insertions(later);
        let in_step = |op: &StyleOp| rule.effective_style_op(op.idlp(), &inserted);
        let (recovery, overrides) = {
            let mut state = doc.state.lock();
            let recovery = state.recovery(idx);
            if !recovery.keeps_state() {
                continue;
            }
            let overrides = state.with_state_mut(idx, |state| {
                state.as_richtext_state_mut().and_then(|text| {
                    // A style lookup during plain-text undo must not expand
                    // all pages into individual rich-text chunks.
                    if !text.has_styles() {
                        return None;
                    }
                    text.inner_mut().undo_style_overrides(
                        in_step,
                        may_revert,
                        &styled,
                        has_step_ops,
                    )
                })
            });
            (recovery, overrides)
        };
        let Some(overrides) = overrides else {
            continue;
        };
        if let Some(Diff::Text(text)) = diff.cid_to_events.get_mut(&cid) {
            *text = without_kept_keys(text, &overrides.keep);
        }
        if !overrides.marks.is_empty() {
            // Select the source before skipping an equal value. For a
            // reinserted character the current and original anchors can
            // describe different marks, even when both look like a clear.
            let mut marks = overrides.marks;
            marks.retain(|m| {
                if let Some(id) = m.relinquished {
                    writes.relinquished.insert(id);
                    false
                } else {
                    true
                }
            });
            if marks.is_empty() {
                continue;
            }
            if recovery != crate::state::Recovery::Live {
                // The step may restore a style even when its positional diff
                // is empty. Visit the text after the parent in either case.
                if !diff.cid_to_events.contains_key(&cid) {
                    diff.upsert(cid.clone(), Diff::Text(Default::default()));
                }
                writes.deferred.insert(target.clone(), marks);
            } else {
                writes.visible.push((target.clone(), marks));
            }
        }
    }
    writes
}

/// Insertions outside the undo history, in today's event positions.
/// Replacements advance by the inserted length, including UTF-16 on WASM.
fn later_insertions(
    later: Option<&Diff>,
) -> crate::container::richtext::richtext_state::LaterInsertions {
    use generic_btree::rle::HasLength;

    let mut inserted = Vec::new();
    if let Some(Diff::Text(diff)) = later {
        let mut pos = 0;
        for item in diff.iter() {
            match item {
                DeltaItem::Retain { len, .. } => pos += len,
                DeltaItem::Replace { value, .. } => {
                    let end = pos + value.rle_len();
                    if end > pos {
                        inserted.push(pos..end);
                    }
                    pos = end;
                }
            }
        }
    }
    (!inserted.is_empty()).then(|| inserted.into())
}

/// Keep one write per restored op so each style keeps its original writer.
fn apply_marks(text: &TextHandler, txn: &mut Transaction, marks: Vec<StyleMark>) -> LoroResult<()> {
    for m in marks {
        txn.with_restores(Restores::text_style(m.restored, m.key.clone()), |txn| {
            text.mark_with_txn(txn, m.start, m.end, m.key, m.value, PosType::Event)
        })?;
    }
    Ok(())
}

/// The texts the style ops in `span` mark, in first-seen order.
fn marked_texts(doc: &LoroDoc, span: IdSpan) -> Vec<ContainerID> {
    let mut texts: Vec<ContainerID> = Vec::new();
    let mut seen: loro_common::FxHashSet<ContainerIdx> = Default::default();
    let oplog = doc.oplog.lock();
    for op in oplog.iter_ops(span) {
        if !matches!(
            op.op().content,
            InnerContent::List(InnerListOp::StyleStart { .. })
        ) {
            continue;
        }
        if seen.insert(op.container()) {
            if let Some(cid) = doc.arena.get_container_id(op.container()) {
                texts.push(cid);
            }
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
