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

use loro_common::{ContainerID, IdSpan, Lamport, LoroValue};
use loro_delta::DeltaItem;
use rustc_hash::FxHashMap;

use super::provenance::{Provenance, StepOps};
use crate::{
    container::{
        list::list_op::InnerListOp,
        richtext::{richtext_state::UndoStyleOverrides, StyleOp},
    },
    event::{Diff, TextDiff, TextMeta},
    op::InnerContent,
    undo::DiffBatch,
    LoroDoc,
};

/// The texts a step restyles, for [`record_style_restores`].
pub(crate) struct StyleWrites {
    texts: Vec<ContainerID>,
    /// Ops at or above this lamport are the step's own new writes.
    next_lamport: Lamport,
}

/// Correct the text styles of `diff`, the undo/redo step of `span` about to be
/// applied to the latest state. For each text the step's style ops mark, and
/// for each character and style key, with `winner` the key's winning op there:
///
/// - not [`Provenance::is_own_effective_op`]: another peer's op is in effect;
///   the key is left alone;
/// - one of the step's ops: the key gets the value of the latest covering op
///   outside the step, or `Null` if none is left;
/// - otherwise (another op of this peer, e.g. on text an earlier undo/redo
///   re-inserted, which the step's ops do not cover) the transformed attribute
///   stands.
///
/// The texts come from the step's style ops, not from `diff`: when a
/// collaborator deleted everything the step marked except text they typed
/// inside it, the positional diff has nothing left to unstyle.
///
/// A step served by a recorded inverse has no style ops (marks are never
/// recorded, `txn.rs` `local_op_inverse_diff`); `has_style_ops = false` skips
/// reading its history.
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
    if !has_style_ops {
        return writes;
    }
    let texts = marked_texts(doc, span);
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
        let (overrides, reachable) = {
            let mut state = doc.state.lock();
            let reachable = state.get_reachable(target);
            let overrides = state.with_state_mut(idx, |state| {
                state
                    .as_richtext_state_mut()
                    .and_then(|text| text.undo_style_overrides(&in_step, &may_revert))
            });
            (overrides, reachable)
        };
        let Some(runs) = overrides else {
            continue;
        };
        match diff.cid_to_events.get_mut(&cid) {
            Some(Diff::Text(text)) => *text = with_style_overrides(text, runs),
            Some(_) => continue,
            // A deleted text keeps its state, but the step does not touch it.
            None if !reachable => continue,
            None => {
                let text = with_style_overrides(&TextDiff::new(), runs);
                if text.is_empty() {
                    continue;
                }
                diff.cid_to_events.insert(cid.clone(), Diff::Text(text));
                diff.order.push(cid.clone());
            }
        }
        writes.texts.push(target.clone());
    }
    writes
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
    for cid in writes.texts {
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

type Overrides = FxHashMap<String, Option<LoroValue>>;

fn overridden(attr: &TextMeta, overrides: &Overrides) -> TextMeta {
    let mut attr = attr.clone();
    for (key, value) in overrides {
        match value {
            Some(value) => {
                attr.0.insert(key.clone(), value.clone());
            }
            None => {
                attr.0.remove(key);
            }
        }
    }
    attr
}

/// `diff` with `runs` applied to its retains (`Some` sets a key, `None` removes
/// it). `runs` cover the text `diff` applies to; past the end of `diff`, retains
/// are added where a run sets a key.
fn with_style_overrides(diff: &TextDiff, runs: UndoStyleOverrides) -> TextDiff {
    let mut runs = runs.into_iter().filter(|(len, _)| *len > 0).peekable();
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
            let Some((run_len, overrides)) = runs.peek() else {
                // A diff longer than the text: keep it as it is.
                if let Some(attr) = attr {
                    ans.push_retain(len, attr.clone());
                }
                break;
            };
            let n = (run_len - used).min(len);
            if let Some(attr) = attr {
                ans.push_retain(n, overridden(attr, overrides));
            }
            used += n;
            len -= n;
            if used == *run_len {
                runs.next();
                used = 0;
            }
        }
    }
    let empty = TextMeta::default();
    if let Some((run_len, overrides)) = runs.next() {
        ans.push_retain(run_len - used, overridden(&empty, &overrides));
    }
    for (run_len, overrides) in runs {
        ans.push_retain(run_len, overridden(&empty, &overrides));
    }
    ans.chop();
    ans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, LoroValue)]) -> TextMeta {
        TextMeta(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn overrides(pairs: &[(&str, Option<LoroValue>)]) -> Overrides {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn overrides_apply_to_retains_and_past_the_end() {
        let mut diff = TextDiff::new();
        diff.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        diff.push_retain(
            2,
            attrs(&[("bold", LoroValue::Null), ("color", LoroValue::Null)]),
        );
        diff.push_insert("xy".into(), attrs(&[("i", true.into())]));
        diff.push_delete(1);
        let runs = vec![
            (2, overrides(&[("bold", Some(LoroValue::Null))])),
            (2, overrides(&[("color", None)])),
            (3, overrides(&[("color", Some("red".into()))])),
            (2, overrides(&[("color", None)])),
        ];
        let ans = with_style_overrides(&diff, runs);
        let mut expected = TextDiff::new();
        expected.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        expected.push_retain(
            1,
            attrs(&[("bold", LoroValue::Null), ("color", LoroValue::Null)]),
        );
        expected.push_retain(1, attrs(&[("bold", LoroValue::Null)]));
        expected.push_insert("xy".into(), attrs(&[("i", true.into())]));
        expected.push_delete(1);
        expected.push_retain(3, attrs(&[("color", "red".into())]));
        assert_eq!(ans, expected);
    }
}
