//! Which ops an undo or redo step may revert.
//!
//! A step may revert an op only when this peer wrote it as part of the step
//! and it is still in effect: the winning op of its target (a map key, a
//! movable-list element's value, a text style key on a character, a tree
//! node's metadata key). If another peer's op wins, the step leaves the target
//! alone. An op that an undo/redo wrote to restore an earlier value keeps that
//! value's provenance, so later steps still see another peer's restored value
//! as that peer's. See context/undo-log.md, "Which ops an undo may revert".

use loro_common::{
    ContainerID, HasIdSpan, IdLp, IdSpan, InternalString, Lamport, LoroValue, PeerID, ID,
};
use rustc_hash::FxHashMap;

use super::DiffBatch;
use crate::{
    container::idx::ContainerIdx,
    delta::ResolvedMapValue,
    event::Diff,
    handler::ValueOrHandler,
    op::{InnerContent, Op},
    version::Frontiers,
    LoroDoc, OpLog,
};

/// The ops of one undo/redo step: a counter span of the peer that recorded it.
///
/// A peer's lamports strictly increase with its counters (each op depends on
/// the peer's previous one), so the span's ops are exactly that peer's ops in
/// the lamport range of its first and last op. Membership needs no history
/// lookup, only the two lamports.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StepOps {
    peer: PeerID,
    first: Lamport,
    last: Lamport,
}

impl StepOps {
    /// `None` if the op log does not have the span.
    pub(crate) fn new(oplog: &OpLog, span: IdSpan) -> Option<Self> {
        if span.counter.start >= span.counter.end {
            return None;
        }
        Some(Self {
            peer: span.peer,
            first: oplog.get_lamport_at(ID::new(span.peer, span.counter.start))?,
            last: oplog.get_lamport_at(span.id_last())?,
        })
    }

    pub(crate) fn contains(&self, op: IdLp) -> bool {
        op.peer == self.peer && self.first <= op.lamport && op.lamport <= self.last
    }
}

/// For each op an undo/redo wrote to restore a value, the op that wrote that
/// value. Shared by all container kinds; op ids are unique across them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Provenance {
    restored_from: FxHashMap<IdLp, IdLp>,
}

impl Provenance {
    /// `written`, an op an undo/redo step just applied, restored the value
    /// `restored` had written. Call it only when `written` is a new op (the
    /// target's winner changed), never for an existing winner.
    pub(crate) fn record_restore(&mut self, written: IdLp, restored: IdLp) {
        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        debug_assert!(restored.lamport < written.lamport);
        if restored.lamport < written.lamport {
            self.restored_from.insert(written, restored);
        }
    }

    /// The rule. `winner` is the op currently in effect for the target the
    /// step would write. True when the step may write it: `winner`, or an op
    /// it was restored from, is one of the step's ops, or the chain ends at an
    /// op of the step's peer. False when it ends at another peer's op, also
    /// when this peer's undo wrote it back.
    ///
    /// Why this peer's other ops count: an undo whose inverse changes nothing
    /// visible (a delete of a deleted key, a set to the same value) writes no
    /// op, so its item's op keeps winning after the item was undone, and the
    /// next undo must still revert the target.
    ///
    /// Cost: one hash probe per restore in `winner`'s chain (usually zero or one).
    pub(crate) fn is_own_effective_op(&self, step: &StepOps, winner: IdLp) -> bool {
        let mut op = winner;
        loop {
            if step.contains(op) {
                return true;
            }
            match self.restored_from.get(&op) {
                Some(&from) => op = from,
                None => return op.peer == step.peer,
            }
        }
    }
}

/// A map key an undo/redo step writes (a map container, or a tree node's
/// metadata map), kept by [`keep_own_effective_map_writes`] for
/// [`record_map_restores`].
pub(crate) struct MapWrite {
    /// The container the step writes: the diff's, through `container_remap`.
    cid: ContainerID,
    /// The diff's container id.
    diff_cid: ContainerID,
    key: InternalString,
    /// The op whose value the step writes back; `None` when it unsets the key.
    restored: Option<IdLp>,
    /// The key's winner before the step.
    before: Option<IdLp>,
}

/// Apply the rule to the map entries of a step's final diff: drop each key
/// whose winner is not the step's own effective op. Reads one state entry per
/// key, on the container the write lands on: an earlier step may have
/// recreated the diff's container as a copy (`container_remap`), and another
/// peer may have written the copy since. Containers that are deleted now are
/// restored whole and skipped.
pub(crate) fn keep_own_effective_map_writes(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    step: &StepOps,
    provenance: &Provenance,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
) -> Vec<MapWrite> {
    let mut writes = Vec::new();
    let mut state = doc.state.lock();
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Map(map) = d else {
            continue;
        };
        let mut target = cid;
        while let Some(next) = container_remap.get(target) {
            target = next;
        }
        let Some(idx) = doc.arena.id_to_idx(target) else {
            continue;
        };
        // A deleted container (a removed child map, a deleted tree node's
        // metadata) comes back whole: the step reverts the deletion it wrote,
        // and the contents return with it, whoever wrote them.
        if state.is_deleted(idx) {
            continue;
        }
        state.with_state(idx, |s| {
            let Some(current) = s.as_map_state() else {
                return;
            };
            map.updated.retain(|key, value| {
                let before = current.get_map_value(key).map(|v| v.idlp());
                if before.is_some_and(|w| !provenance.is_own_effective_op(step, w)) {
                    return false;
                }
                let restored = (value.idlp.lamport != Lamport::MAX).then_some(value.idlp);
                writes.push(MapWrite {
                    cid: target.clone(),
                    diff_cid: cid.clone(),
                    key: key.clone(),
                    restored,
                    before,
                });
                true
            });
        });
    }
    writes
}

/// Calls `f` with every op of another peer that may have lost to an op of
/// `step`: outside `deps`, with a lamport up to the step's last. An op that
/// lost to an op of the step has a lower lamport than it, and each peer's
/// lamports grow with its counters, so per peer these are a prefix of its ops
/// after `deps`; the scan stops at the first op past the step. Nothing is read
/// when no other peer wrote in that window. Used for rule addition 1 (the
/// remaining writes decide what undo shows; context/undo-log.md).
pub(crate) fn for_each_possible_loser(
    oplog: &OpLog,
    step: &StepOps,
    deps: &Frontiers,
    mut f: impl FnMut(IdLp, &Op),
) {
    let Some(deps_vv) = oplog.dag().frontiers_to_vv(deps) else {
        return;
    };
    for (&peer, &end) in oplog.vv().iter() {
        let start = deps_vv
            .get(&peer)
            .copied()
            .unwrap_or(0)
            .max(oplog.shallow_since_vv().get(&peer).copied().unwrap_or(0));
        if peer == step.peer || start >= end {
            continue;
        }
        'changes: for change in oplog.iter_changes(IdSpan::new(peer, start, end)) {
            for op in change.ops().iter() {
                if op.counter < start {
                    continue;
                }
                let lamport = change.lamport + (op.counter - change.id.counter) as Lamport;
                if lamport > step.last {
                    break 'changes;
                }
                f(IdLp::new(peer, lamport), op);
            }
        }
    }
}

/// Rule addition 1 for map keys and tree metadata: undo removes this peer's
/// winning write and the remaining writes decide the value, as if the undone
/// write had never happened. The diff restores the value at the step's deps;
/// a write of another peer that was concurrent with the step and lost to it
/// may outrank that value, and then it wins instead (A writes red, B
/// concurrently blue, red wins; undoing red shows blue). One
/// [`for_each_possible_loser`] scan for all keys of the step.
///
/// A losing child container comes back as a copy: a map op can only hold the
/// child it creates (the encodings carry a child's type, and its id is the
/// op's id), so the key gets a new child with the loser's current contents,
/// and `container_remap` maps the loser to it, as undo does for a deleted
/// child it recreates. Mergeable children are not restored (the deps value
/// stays).
pub(crate) fn let_remaining_writes_decide(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    writes: &mut [MapWrite],
    step: &StepOps,
    deps: &Frontiers,
) {
    if writes.is_empty() {
        return;
    }
    let mut wanted: FxHashMap<(ContainerIdx, &InternalString), usize> = FxHashMap::default();
    for (i, w) in writes.iter().enumerate() {
        if let Some(idx) = doc.arena.id_to_idx(&w.cid) {
            wanted.insert((idx, &w.key), i);
        }
    }
    let mut best: FxHashMap<usize, (IdLp, Option<LoroValue>)> = FxHashMap::default();
    for_each_possible_loser(&doc.oplog.lock(), step, deps, |id, op| {
        let InnerContent::Map(set) = &op.content else {
            return;
        };
        let Some(&i) = wanted.get(&(op.container, &set.key)) else {
            return;
        };
        if best.get(&i).is_none_or(|(b, _)| id > *b) {
            best.insert(i, (id, set.value.clone()));
        }
    });
    let mut copies = Vec::new();
    for (i, (id, value)) in best {
        let w = &mut writes[i];
        // The deps value (or nothing) outranks the losing write.
        if w.restored.is_some_and(|r| r > id) {
            continue;
        }
        if let Some(LoroValue::Container(child)) = &value {
            if child.is_mergeable() {
                continue;
            }
            copies.push(child.clone());
        }
        let Some(Diff::Map(map)) = diff.cid_to_events.get_mut(&w.diff_cid) else {
            continue;
        };
        map.updated.insert(
            w.key.clone(),
            ResolvedMapValue {
                value: value.map(ValueOrHandler::Value),
                idlp: id,
            },
        );
        w.restored = Some(id);
    }
    if copies.is_empty() {
        return;
    }
    // The copies' contents, parents first, after the maps that hold them.
    for (idx, child_diff) in doc.state.lock().full_states_below(copies) {
        let cid = doc.arena.idx_to_id(idx).unwrap();
        if diff.cid_to_events.contains_key(&cid) {
            continue;
        }
        diff.cid_to_events.insert(cid.clone(), child_diff);
        diff.order.push(cid);
    }
}

/// After the step applied: each key whose winner changed now holds a new op
/// that restored `restored`; remember it.
pub(crate) fn record_map_restores(
    doc: &LoroDoc,
    writes: Vec<MapWrite>,
    provenance: &mut Provenance,
) {
    if writes.is_empty() {
        return;
    }
    let mut state = doc.state.lock();
    for w in writes {
        let Some(restored) = w.restored else {
            continue;
        };
        let Some(idx) = doc.arena.id_to_idx(&w.cid) else {
            continue;
        };
        let after = state.with_state(idx, |s| {
            s.as_map_state()
                .and_then(|m| m.get_map_value(&w.key))
                .map(|v| v.idlp())
        });
        if let Some(after) = after.filter(|after| Some(*after) != w.before) {
            provenance.record_restore(after, restored);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(peer: PeerID, first: Lamport, last: Lamport) -> StepOps {
        StepOps { peer, first, last }
    }

    #[test]
    fn a_restored_op_counts_as_the_op_it_restored() {
        let mut p = Provenance::default();
        let theirs = IdLp::new(2, 5);
        let mine = IdLp::new(1, 3);
        let undo_write = IdLp::new(1, 9);
        let redo_write = IdLp::new(1, 12);
        p.record_restore(undo_write, theirs);
        p.record_restore(redo_write, undo_write);

        // The step that wrote `mine` no longer owns the target: the undo wrote
        // their value back.
        assert!(!p.is_own_effective_op(&step(1, 3, 3), undo_write));
        // An op of this peer outside the step still counts as its own.
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 7)));
        // The undo step that wrote `undo_write` does (redo reverts it).
        assert!(p.is_own_effective_op(&step(1, 9, 9), undo_write));
        assert!(p.is_own_effective_op(&step(1, 9, 9), redo_write));
        // A restore of my own op is still mine.
        p.record_restore(IdLp::new(1, 20), mine);
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 20)));
        // Another peer's winner is never the step's.
        assert!(!p.is_own_effective_op(&step(1, 0, 100), theirs));
    }
}
