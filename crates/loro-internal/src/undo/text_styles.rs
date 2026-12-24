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

use generic_btree::rle::HasLength;
use loro_common::{ContainerID, IdSpan, LoroError, LoroResult};
use loro_common::{FxHashMap, InternalString, LoroValue, ID};
use loro_delta::DeltaItem;

use super::{ownership::Ownership, provenance::StepOps, remap::resolve as resolve_remap};
use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::{
            richtext_state::{KeptKeys, RichtextStateChunk, StyleMark, UndoStyleOverrides},
            RichtextState, StyleKey, StyleOp, Styles,
        },
    },
    cursor::PosType,
    event::{Diff, TextDiff, TextMeta},
    handler::{Handler, TextHandler},
    op::InnerContent,
    txn::{Restores, Transaction},
    undo::DiffBatch,
    LoroDoc,
};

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

/// A text the step marked. Copies and later skipped marks can require
/// the step's original per-key decisions.
pub(crate) struct MarkedText {
    cid: ContainerID,
    originals: FxHashMap<InternalString, Vec<OriginalStyle>>,
    /// Current ranges and their starts at step end. Empty means no later edits.
    retained: Vec<RetainedText>,
}

struct RetainedText {
    now: Range<usize>,
    old: usize,
    /// A paused or excluded local write follows the retained text across
    /// imports and deletion undos, even when its character gets another id.
    local: Option<Box<TextMeta>>,
}

struct OriginalStyle {
    written: LoroValue,
    restore: StyleMark,
}

impl MarkedText {
    /// At the existing checkout at the end of the step, use the same winner
    /// and loser selection as on the latest text. Equal adjacent values can
    /// still have different original writers.
    pub(crate) fn capture(&mut self, doc: &LoroDoc, step: &StepOps) {
        let Some(idx) = doc.arena.id_to_idx(&self.cid) else {
            return;
        };
        doc.state.lock().with_state_mut(idx, |state| {
            let Some(text) = state.as_richtext_state_mut() else {
                return;
            };
            if !text.has_styles() {
                return;
            }
            let text = text.inner_mut();
            let Some(plan) =
                text.undo_style_overrides(|op| step.contains(op.idlp()), |_| true, &[], true)
            else {
                return;
            };
            for mark in plan.marks {
                let key = StyleKey::Key(mark.key.clone());
                let entries = self.originals.entry(mark.key.clone()).or_default();
                text.visit_style_runs(mark.start..mark.end, |range, styles| {
                    let written = &styles.get(&key).expect("step winner").winner().value;
                    if let Some(last) = entries.last_mut() {
                        if last.restore.end == range.start
                            && &last.written == written
                            && last.restore.restored == mark.restored
                        {
                            last.restore.end = range.end;
                            return;
                        }
                    }
                    entries.push(OriginalStyle {
                        written: written.clone(),
                        restore: StyleMark {
                            start: range.start,
                            end: range.end,
                            ..mark.clone()
                        },
                    });
                });
            }
        });
    }

    pub(crate) fn has_skipped_marks(&self, later: Option<&DiffBatch>) -> bool {
        later.is_some_and(|later| {
            later.tracks_local_marks && later.cid_to_events.get(&self.cid).is_some_and(has_mark)
        })
    }

    /// A checkout can report every style on a run. Keep a later mark
    /// wherever this step did not write that key. A group can mark
    /// different ranges for each key, so split at the next boundary.
    fn keep_later_marks(
        &self,
        attr: &TextMeta,
        old: Range<usize>,
        now: usize,
        keep: &mut Vec<(Range<usize>, KeptKeys)>,
    ) {
        let mut pos = old.start;
        while pos < old.end {
            let mut end = old.end;
            let mut keys = KeptKeys::new();
            for name in attr.0.keys() {
                let key = InternalString::from(name.as_str());
                if let Some(mark) = self.originals.get(&key).and_then(|entries| {
                    entries.get(entries.partition_point(|s| s.restore.end <= pos))
                }) {
                    if mark.restore.start <= pos {
                        end = end.min(mark.restore.end);
                        continue;
                    }
                    end = end.min(mark.restore.start);
                }
                keys.push((key, None));
            }
            if !keys.is_empty() {
                keep.push((now + (pos - old.start)..now + (end - old.start), keys));
            }
            pos = end;
        }
    }

    pub(crate) fn rebase(
        &mut self,
        doc: &LoroDoc,
        later: &DiffBatch,
        view: &super::remap::ContainerView,
        inverse: &mut DiffBatch,
        may_have_copies: bool,
    ) {
        if self.originals.is_empty() {
            return;
        }
        let target = resolve_remap(&view.map, &self.cid);
        let Some(Diff::Text(changes)) =
            later.changes_for_target(target, || doc.state.lock().needs_movable_copy(target))
        else {
            return;
        };
        // Only positions retained across the later edits can be copies.
        // In particular, the same peer may have typed with undo paused.
        let mut keep = Vec::new();
        let (mut old, mut now) = (0, 0);
        for change in changes.iter() {
            match change {
                DeltaItem::Retain { len, attr } => {
                    if !attr.0.is_empty() {
                        self.keep_later_marks(attr, old..old + len, now, &mut keep);
                    }
                    if may_have_copies {
                        self.retained.push(RetainedText {
                            now: now..now + len,
                            old,
                            local: (later.tracks_local_marks && !attr.0.is_empty())
                                .then(|| Box::new(attr.clone())),
                        });
                    }
                    old += len;
                    now += len;
                }
                DeltaItem::Replace { value, delete, .. } => {
                    old += delete;
                    now += value.rle_len();
                }
            }
        }
        if !keep.is_empty() {
            if let Some(Diff::Text(t)) = inverse.cid_to_events.get_mut(&self.cid) {
                *t = without_kept_keys(t, &keep);
            }
        }
        if !may_have_copies {
            // The captured ranges were only needed for filtering. No
            // character can have a fresh id, so skip the text chunk walk.
            self.originals.clear();
            return;
        }
        self.retained.push(RetainedText {
            now: now..usize::MAX,
            old,
            local: None,
        });
    }

    /// Local runs with new ids at positions that existed at the end of
    /// the step. Return the current range and its original start.
    fn copies<'a>(
        &'a self,
        text: &'a RichtextState,
        span: IdSpan,
        range: Range<usize>,
    ) -> impl Iterator<Item = (Range<usize>, usize, &'a Styles, Option<&'a TextMeta>)> {
        let retained = if self.retained.is_empty() {
            &[RetainedText {
                now: 0..usize::MAX,
                old: 0,
                local: None,
            }][..]
        } else {
            &self.retained
        };
        text_runs(text, range)
            .filter(move |(_, id, _)| id.peer == span.peer && id.counter >= span.counter.end)
            .flat_map(move |(r, _, styles)| {
                let first = retained.partition_point(|t| t.now.end <= r.start);
                retained[first..]
                    .iter()
                    .take_while(move |t| t.now.start < r.end)
                    .map(move |t| {
                        let start = r.start.max(t.now.start);
                        (
                            start..r.end.min(t.now.end),
                            t.old + (start - t.now.start),
                            styles,
                            t.local.as_deref(),
                        )
                    })
            })
    }
}

/// Intersect the original decisions for a key with a retained run, in
/// current coordinates. Adjacent equal values may have different writers.
fn originals_in(
    original: &[OriginalStyle],
    r: Range<usize>,
    old: usize,
) -> impl Iterator<Item = (&LoroValue, StyleMark)> {
    let first = original.partition_point(|s| s.restore.end <= old);
    let end = old + r.len();
    original[first..]
        .iter()
        .take_while(move |s| s.restore.start < end)
        .map(move |s| {
            let m = &s.restore;
            (
                &s.written,
                StyleMark {
                    start: r.start + m.start.saturating_sub(old),
                    end: r.start + (m.end.min(end) - old),
                    ..m.clone()
                },
            )
        })
}

/// Text runs in event coordinates, ignoring zero-width style anchors.
/// A text chunk cannot straddle the step's style ops in id order.
fn text_runs(
    text: &RichtextState,
    range: Range<usize>,
) -> impl Iterator<Item = (Range<usize>, ID, &Styles)> {
    let mut pos = range.start;
    let from = text.event_index_to_index(range.start, PosType::Entity);
    let to = text.event_index_to_index(range.end, PosType::Entity);
    (from < to)
        .then(|| text.iter_range(from..to))
        .into_iter()
        .flatten()
        .filter_map(move |run| {
            let RichtextStateChunk::Text(chunk) = run.chunk else {
                return None;
            };
            let start = pos;
            pos += run.event_len;
            Some((start..pos, chunk.id(), run.styles))
        })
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
///   re-inserted, which the step's ops do not cover) the diff's write stands,
///   unless it repeats the value in effect.
///
/// On re-inserted text, `restore_reinserted_styles` also checks the original
/// range and writer. The copy can be inside different style anchors.
///
/// The texts the step's style ops mark matter even when `diff` has nothing
/// there: a collaborator may have deleted everything the step marked except
/// text they typed inside it. A step served by a recorded inverse has no style
/// ops (marks are never recorded, `txn.rs` `local_op_inverse_diff`);
/// its list of marked texts is empty.
pub(crate) fn restyle_text_diffs(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    span: IdSpan,
    marked: &[MarkedText],
    rule: &Ownership,
    view: &mut super::remap::ContainerView,
) -> StyleWrites {
    let mut writes = StyleWrites::default();
    // Per text: the event ranges the diff writes styles on (the rule's
    // "another peer wins" check), and whether any style op of the step marks it.
    let mut texts = Vec::with_capacity(marked.len());
    let mut index: FxHashMap<ContainerID, usize> = FxHashMap::default();
    for text in marked {
        index.insert(text.cid.clone(), texts.len());
        texts.push((text.cid.clone(), Vec::new(), Some(text)));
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
            None => texts.push((cid.clone(), styled, None)),
        }
    }
    if texts.is_empty() {
        return writes;
    }
    let may_revert = |op: &StyleOp| rule.owns_value(op.idlp());
    for (cid, styled, history) in texts {
        let has_step_ops = history.is_some();
        let history = history.filter(|h| !h.originals.is_empty());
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
                    if !text.has_styles() && history.is_none() {
                        return None;
                    }
                    let text = text.inner_mut();
                    let plan =
                        text.undo_style_overrides(in_step, may_revert, &styled, has_step_ops);
                    let Some(Diff::Text(t)) = diff.cid_to_events.get_mut(&cid) else {
                        return plan;
                    };
                    // Apply the ownership decisions first. There is no need
                    // to look for copies under keys already decided by them.
                    if let Some(plan) = &plan {
                        *t = without_kept_keys(t, &plan.keep);
                    }
                    let Some(history) = history else {
                        return plan;
                    };
                    let mut plan = plan.unwrap_or_default();
                    restore_reinserted_styles(text, &mut plan, history, span, rule, t);
                    Some(plan)
                })
            });
            (recovery, overrides)
        };
        let Some(overrides) = overrides else {
            continue;
        };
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
pub(crate) fn marked_texts(doc: &LoroDoc, span: IdSpan) -> Vec<MarkedText> {
    let mut texts = Vec::new();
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
                texts.push(MarkedText {
                    cid,
                    originals: Default::default(),
                    retained: Vec::new(),
                });
            }
        }
    }
    texts
}

/// The style writes in the text before the step, in event positions.
fn styled_retains(diff: &TextDiff) -> impl Iterator<Item = (Range<usize>, &TextMeta)> {
    let mut pos = 0;
    diff.iter().filter_map(move |item| match item {
        DeltaItem::Retain { len, attr } => {
            let start = pos;
            pos += len;
            (!attr.0.is_empty()).then_some((start..pos, attr))
        }
        DeltaItem::Replace { delete, .. } => {
            pos += delete;
            None
        }
    })
}

pub(super) fn has_mark(diff: &Diff) -> bool {
    matches!(diff, Diff::Text(text) if styled_retains(text).next().is_some())
}

pub(super) fn prior_marks(diff: &Diff) -> Option<Diff> {
    let Diff::Text(text) = diff else { return None };
    styled_retains(text).next()?;
    Some(mark_sources(text, false, None))
}

/// On a private stack delta, true means a skipped local write and false
/// means an observed remote winner. Null leaves the decision to the usual
/// ownership rules. Unrelated keys do not change the stored writer.
/// Read the actual winner before a later deletion loses its identity.
pub(super) fn stack_marks(
    diff: &Diff,
    source: &mut super::ChangeSource,
    idx: ContainerIdx,
) -> Option<Diff> {
    let Diff::Text(delta) = diff else { return None };
    match source {
        super::ChangeSource::Ready => None,
        super::ChangeSource::Skipped => {
            styled_retains(delta).next()?;
            Some(mark_sources(delta, true, None))
        }
        super::ChangeSource::Import(state) => {
            styled_retains(delta).next()?;
            Some(imported_marks(delta, idx, state))
        }
    }
}

pub(super) fn capture_imported_marks(doc: &LoroDoc, events: &mut [crate::DocDiff]) {
    let mut state = doc.state.lock();
    for event in events {
        for item in event.diff.iter_mut().chain(&mut event.hidden_changes) {
            let diff = match &mut item.kept {
                None => &mut item.diff,
                Some(super::KeptChange::Changed(diff)) => diff,
                Some(super::KeptChange::Unchanged) => continue,
            };
            if let Diff::Text(delta) = diff {
                if styled_retains(delta).next().is_some() {
                    *diff = imported_marks(delta, item.idx, &mut state);
                }
            }
        }
    }
}

fn imported_marks(delta: &TextDiff, idx: ContainerIdx, state: &mut crate::state::DocState) -> Diff {
    let peer = state.peer_id();
    state.with_state_mut(idx, |state| {
        let current = state
            .as_richtext_state_mut()
            .filter(|t| t.has_styles())
            .map(|t| (&*t.inner_mut(), peer));
        mark_sources(delta, false, current)
    })
}

fn mark_sources(
    delta: &TextDiff,
    local: bool,
    current: Option<(&RichtextState, loro_common::PeerID)>,
) -> Diff {
    let mut ans = TextDiff::new();
    let mut pos = 0;
    for item in delta.iter() {
        match item {
            DeltaItem::Retain { len, attr } => {
                let end = pos + len;
                let mut attr = attr.clone();
                for value in attr.0.values_mut() {
                    *value = if local {
                        LoroValue::Bool(true)
                    } else {
                        LoroValue::Null
                    };
                }
                if let Some((text, peer)) =
                    current.filter(|(t, _)| !attr.0.is_empty() && end <= t.len_event())
                {
                    text.visit_style_runs(pos..end, |range, styles| {
                        let mut remote = attr.clone();
                        remote.0.retain(|key, source| {
                            let Some(style) = styles.get(&StyleKey::Key(key.as_str().into()))
                            else {
                                return true;
                            };
                            if style.winner().peer == peer {
                                return false;
                            }
                            *source = LoroValue::Bool(false);
                            true
                        });
                        ans.push_retain(range.len(), remote);
                        pos = range.end;
                    });
                }
                ans.push_retain(end - pos, attr);
                pos = end;
            }
            DeltaItem::Replace {
                value,
                attr,
                delete,
            } => {
                ans.push_replace(value.clone(), attr.clone(), *delete);
                pos += value.rle_len();
            }
        }
    }
    Diff::Text(ans)
}

fn styled_ranges(diff: &TextDiff) -> Vec<Range<usize>> {
    let mut ans: Vec<Range<usize>> = Vec::new();
    for (range, _) in styled_retains(diff) {
        match ans.last_mut() {
            Some(last) if last.end == range.start => last.end = range.end,
            _ => ans.push(range),
        }
    }
    ans
}

/// A copy can land inside the step's anchors but outside those which used
/// to determine its value. On a copied character use its original restore,
/// unless the current anchors bring back a collaborator's style.
fn restore_reinserted_styles(
    text: &RichtextState,
    plan: &mut UndoStyleOverrides,
    history: &MarkedText,
    span: IdSpan,
    rule: &Ownership,
    diff: &mut TextDiff,
) {
    let mut keep = Vec::new();
    let mut extra = Vec::new();

    // The current anchors of a step can now also cover copies the step
    // never marked. Replace its decisions on copies only, even outside
    // styled retains. A collaborator's covering op still takes precedence.
    for m in &mut plan.marks {
        let Some(original) = history.originals.get(&m.key) else {
            continue;
        };
        let restores_other_peer = m.restored.is_some_and(|id| !rule.owns_value(id));
        // Without positional changes, an original decision covering the
        // whole mark also covers every copy in it. Avoid a per-chunk walk.
        if history.retained.is_empty() {
            if restores_other_peer {
                continue;
            }
            let first = original.partition_point(|s| s.restore.end <= m.start);
            if original.get(first).is_some_and(|s| {
                s.restore.start <= m.start
                    && m.end <= s.restore.end
                    && s.restore.restored == m.restored
            }) {
                continue;
            }
        }
        for (r, old, _, local) in history.copies(text, span, m.start..m.end) {
            // A copy can inherit this step's color without a fresh mark.
            // Preserve a later remote winner even when the inverse would
            // restore a different collaborator's earlier color.
            let keep_remote = matches!(
                local.and_then(|attr| attr.0.get(m.key.as_str())),
                Some(LoroValue::Bool(false))
            );
            let mut sources = originals_in(original, r.clone(), old).peekable();
            if !keep_remote
                && (restores_other_peer
                    || sources.peek().is_some_and(|(_, s)| {
                        s.start == r.start && s.end == r.end && s.restored == m.restored
                    }))
            {
                continue;
            }
            if m.start < r.start {
                extra.push(StyleMark {
                    end: r.start,
                    ..m.clone()
                });
            }
            if !keep_remote {
                extra.extend(sources.map(|(_, m)| m));
            }
            m.start = r.end;
        }
    }
    plan.marks.retain(|m| m.start < m.end);

    // Outside the step's anchors, the positional diff reaches the copy.
    // Restore only where the value written by the step is still in effect.
    for (range, attr) in styled_retains(diff) {
        for (r, old, styles, local) in history.copies(text, span, range) {
            let mut keys = KeptKeys::new();
            for (k, value) in &attr.0 {
                let key = InternalString::from(k.as_str());
                let Some(original) = history.originals.get(&key) else {
                    continue;
                };
                let winner = styles.get(&StyleKey::Key(key.clone())).map(|s| s.winner());
                if winner
                    .is_some_and(|s| rule.step.contains(s.idlp()) || !rule.owns_value(s.idlp()))
                {
                    continue;
                }
                // Paused or excluded local marks follow the same positional
                // rule on originals and copies. Other local marks may be
                // restoring a collaborator's value with a fresh local id.
                let current = winner.map_or(&LoroValue::Null, |s| &s.value);
                match local.and_then(|attr| attr.0.get(k)) {
                    Some(LoroValue::Bool(true)) => continue,
                    Some(LoroValue::Bool(false)) => {
                        // An observed collaborator still owns this key, even
                        // if its value matches the step's original write.
                        keys.push((key, None));
                        continue;
                    }
                    _ => {}
                }
                keys.push((key, None));
                if value != current {
                    for (written, mark) in originals_in(original, r.clone(), old) {
                        if written == current && &mark.value == value {
                            extra.push(mark);
                        }
                    }
                }
            }
            if !keys.is_empty() {
                keep.push((r, keys));
            }
        }
    }
    if !keep.is_empty() {
        *diff = without_kept_keys(diff, &keep);
    }
    if !extra.is_empty() {
        plan.marks.extend(extra);
        loro_common::compact_sort::sort_by(&mut plan.marks, |a, b| {
            (a.start, &a.key).cmp(&(b.start, &b.key))
        });
    }
}

/// `diff` with the keys of `keep` removed from its retains (those with a value
/// only where the retain writes it). `keep` is sorted, disjoint event ranges of
/// the text `diff` applies to.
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
                    attr.0.retain(|key, value| {
                        !keys.iter().any(|(k, unchanged)| {
                            k.as_str() == key && unchanged.as_ref().is_none_or(|v| v == value)
                        })
                    });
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
    use loro_common::{InternalString, LoroValue};

    fn attrs(pairs: &[(&str, LoroValue)]) -> TextMeta {
        TextMeta(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn keys(names: &[&str]) -> KeptKeys {
        names
            .iter()
            .map(|k| (InternalString::from(*k), None))
            .collect()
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

    #[test]
    fn kept_key_with_a_value_drops_only_that_value() {
        let mut diff = TextDiff::new();
        diff.push_retain(1, attrs(&[("bold", true.into())]));
        diff.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        let mut kept = KeptKeys::new();
        kept.push(("bold".into(), Some(true.into())));
        let ans = without_kept_keys(&diff, &[(0..2, kept)]);
        let mut expected = TextDiff::new();
        expected.push_retain(1, attrs(&[]));
        expected.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        assert_eq!(ans, expected);
    }
}
