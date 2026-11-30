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

use loro_common::{ContainerID, IdSpan, Lamport, LoroResult};
use loro_delta::DeltaItem;
use rustc_hash::{FxHashMap, FxHashSet};

use super::provenance::{Provenance, StepOps};
use crate::{
    container::{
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

/// The style writes a step makes besides its positional diff, from
/// [`restyle_text_diffs`]: applied by [`apply_style_marks`] in the step's
/// transaction, then recorded by [`record_style_restores`].
pub(crate) struct StyleWrites {
    /// Per text (the container actually written, after `container_remap`),
    /// the marks that write values back.
    texts: Vec<(ContainerID, Vec<StyleMark>)>,
    /// Ops at or above this lamport are the step's own new writes.
    next_lamport: Lamport,
}

/// Decide the text styles of `diff`, the undo/redo step of `span` about to be
/// applied to the latest state. Texts looked at: those the step's style ops
/// mark, and those whose diff writes a style. On each, after
/// `container_remap`, per character and style key, with `winner` the key's
/// winning op there:
///
/// - not [`Provenance::is_own_effective_op`]: another peer's op is in effect;
///   the diff's write of the key is dropped;
/// - one of the step's ops: the step's op is removed and the remaining ops
///   decide: the key is set to the latest covering op outside the step, or to
///   no style. That write is a separate mark per restored op (adjacent ranges
///   restoring different peers' ops must stay separate ops, each with its own
///   provenance), and the diff's write of the key is dropped;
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
    container_remap: &FxHashMap<ContainerID, ContainerID>,
) -> StyleWrites {
    let mut writes = StyleWrites {
        texts: Vec::new(),
        next_lamport: Lamport::MAX,
    };
    let mut texts = if has_style_ops {
        marked_texts(doc, span)
    } else {
        Vec::new()
    };
    let styled: FxHashSet<ContainerID> = diff
        .cid_to_events
        .iter()
        .filter(|(_, d)| matches!(d, Diff::Text(t) if writes_styles(t)))
        .map(|(cid, _)| cid.clone())
        .collect();
    for cid in diff.order.iter() {
        if styled.contains(cid) && !texts.contains(cid) {
            texts.push(cid.clone());
        }
    }
    if texts.is_empty() {
        return writes;
    }
    writes.next_lamport = {
        let oplog = doc.oplog.lock();
        oplog.dag.frontiers_to_next_lamport(oplog.frontiers())
    };
    let in_step = |op: &StyleOp| step.contains(op.idlp());
    let may_revert = |op: &StyleOp| provenance.is_own_effective_op(step, op.idlp());
    for cid in texts {
        let mut target = &cid;
        while let Some(next) = container_remap.get(target) {
            target = next;
        }
        let Some(idx) = doc.arena.id_to_idx(target) else {
            continue;
        };
        let overrides = {
            let mut state = doc.state.lock();
            // A deleted text keeps its state, but the step does not touch it.
            if !state.get_reachable(target) {
                continue;
            }
            state.with_state_mut(idx, |state| {
                state.as_richtext_state_mut().and_then(|text| {
                    text.undo_style_overrides(&in_step, &may_revert, styled.contains(&cid))
                })
            })
        };
        let Some(overrides) = overrides else {
            continue;
        };
        if let Some(Diff::Text(text)) = diff.cid_to_events.get_mut(&cid) {
            *text = without_kept_keys(text, &overrides.keep);
        }
        writes.texts.push((target.clone(), overrides.marks));
    }
    writes
}

/// Apply the step's own style writes in its transaction, before its positional
/// diff (marks do not move event positions, so the diff still applies).
pub(crate) fn apply_style_marks(
    doc: &LoroDoc,
    txn: &mut Transaction,
    writes: &StyleWrites,
) -> LoroResult<()> {
    for (cid, marks) in &writes.texts {
        if marks.is_empty() {
            continue;
        }
        let Some(text) = doc
            .get_handler(cid.clone())
            .and_then(|h| h.into_text().ok())
        else {
            continue;
        };
        for m in marks {
            text.mark_with_txn(
                txn,
                m.start,
                m.end,
                m.key.clone(),
                m.value.clone(),
                PosType::Event,
            )?;
        }
    }
    Ok(())
}

/// After the step applied: where a new op of the step now wins a key that one
/// of the step's ops won before, it wrote back the latest op outside the step;
/// remember it. Walks the restyled texts' style ranges, not their text.
pub(crate) fn record_style_restores(
    doc: &LoroDoc,
    writes: StyleWrites,
    step: &StepOps,
    provenance: &mut Provenance,
) {
    let in_step = |op: &StyleOp| step.contains(op.idlp());
    let is_new = |op: &StyleOp| op.lamport >= writes.next_lamport;
    for (cid, marks) in writes.texts {
        if marks.is_empty() {
            continue;
        }
        let Some(idx) = doc.arena.id_to_idx(&cid) else {
            continue;
        };
        let pairs = doc.state.lock().with_state_mut(idx, |state| {
            state
                .as_richtext_state_mut()
                .map(|text| text.restored_style_winners(&in_step, &is_new))
                .unwrap_or_default()
        });
        for (written, restored) in pairs {
            provenance.record_restore(written, restored);
        }
    }
}

/// The texts the style ops in `span` mark, in first-seen order.
fn marked_texts(doc: &LoroDoc, span: IdSpan) -> Vec<ContainerID> {
    let mut texts: Vec<ContainerID> = Vec::new();
    let oplog = doc.oplog.lock();
    for op in oplog.iter_ops(span) {
        if !matches!(
            op.op().content,
            InnerContent::List(InnerListOp::StyleStart { .. })
        ) {
            continue;
        }
        let Some(cid) = doc.arena.get_container_id(op.container()) else {
            continue;
        };
        if !texts.contains(&cid) {
            texts.push(cid);
        }
    }
    texts
}

fn writes_styles(diff: &TextDiff) -> bool {
    diff.iter()
        .any(|item| matches!(item, DeltaItem::Retain { attr, .. } if !attr.0.is_empty()))
}

/// `diff` with the keys of `keep` removed from its retains. `keep` covers the
/// text `diff` applies to, in event lengths.
fn without_kept_keys(diff: &TextDiff, keep: &[(usize, FxHashSet<String>)]) -> TextDiff {
    let mut runs = keep.iter().filter(|(len, _)| *len > 0).peekable();
    let mut ans = TextDiff::new();
    // How much of the front run is used up.
    let mut used = 0;
    for item in diff.iter() {
        let (mut len, attr) = match item {
            DeltaItem::Retain { len, attr } => (*len, Some(attr)),
            DeltaItem::Replace {
                value,
                attr,
                delete,
            } => {
                ans.push_replace(value.clone(), attr.clone(), *delete);
                (*delete, None)
            }
        };
        while len > 0 {
            let Some((run_len, keys)) = runs.peek() else {
                // A diff longer than the text: keep it as it is.
                if let Some(attr) = attr {
                    ans.push_retain(len, attr.clone());
                }
                break;
            };
            let n = (run_len - used).min(len);
            if let Some(attr) = attr {
                let mut attr = attr.clone();
                attr.0.retain(|key, _| !keys.contains(key));
                ans.push_retain(n, attr);
            }
            used += n;
            len -= n;
            if used == *run_len {
                runs.next();
                used = 0;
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

    fn keys(names: &[&str]) -> FxHashSet<String> {
        names.iter().map(|k| k.to_string()).collect()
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
            (2, keys(&[])),
            (1, keys(&[("color")])),
            (1, keys(&[("bold"), ("color")])),
            (3, keys(&[("color")])),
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
