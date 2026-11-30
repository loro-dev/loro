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
    CompactIdLp, ContainerID, HasIdSpan, IdLp, IdSpan, InternalString, Lamport, LoroValue, PeerID,
    ID,
};
use rustc_hash::FxHashMap;

use super::{movable_list, DiffBatch};
use crate::{
    container::{idx::ContainerIdx, list::list_op::InnerListOp},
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

    /// Whether `op`, a later op of this peer, came after all of the step's.
    pub(crate) fn is_before(&self, op: IdLp) -> bool {
        op.peer == self.peer && self.last < op.lamport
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
    /// target's winner changed), never for an existing winner; see
    /// [`Self::record_restore_if_changed`].
    pub(crate) fn record_restore(&mut self, written: IdLp, restored: IdLp) {
        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        assert!(
            restored.lamport < written.lamport,
            "undo provenance: {written:?} cannot restore the later {restored:?}"
        );
        self.restored_from.insert(written, restored);
    }

    /// The step wrote a target whose winner was `before` and is now `after`,
    /// to restore `restored`: record it when the step's write is the new winner.
    pub(crate) fn record_restore_if_changed(
        &mut self,
        before: Option<IdLp>,
        after: IdLp,
        restored: IdLp,
    ) {
        if before != Some(after) {
            self.record_restore(after, restored);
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
    idx: ContainerIdx,
    /// The diff's container.
    diff_idx: ContainerIdx,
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
        let Some(idx) = doc.arena.id_to_idx(resolve_remap(container_remap, cid)) else {
            continue;
        };
        let diff_idx = doc.arena.register_container(cid);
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
                    idx,
                    diff_idx,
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

/// `id` through `container_remap`: the container an earlier undo recreated
/// in its place, if any.
pub(crate) fn resolve_remap<'a>(
    container_remap: &'a FxHashMap<ContainerID, ContainerID>,
    mut id: &'a ContainerID,
) -> &'a ContainerID {
    while let Some(next) = container_remap.get(id) {
        id = next;
    }
    id
}

/// Rule addition 1 (context/undo-log.md, "What undo shows"): for each wanted
/// target (a map key, a movable-list element's value), the highest op of
/// another peer that may have lost to an op of the step.
///
/// Such an op is outside the step's deps, and has a lower lamport than the op
/// it lost to. Each peer's lamports grow with its counters, so per peer these
/// are a prefix of its ops after `deps`: one scan for all targets, which stops
/// at the first op past the step, and skips a peer whose first op after `deps`
/// already is. Nothing is read when no other peer wrote in that window. Only
/// ids are kept during the scan; [`Self::run`] reads each winner's value once.
#[derive(Default)]
pub(crate) struct LoserScan {
    map_keys: FxHashMap<ContainerIdx, FxHashMap<InternalString, usize>>,
    list_elems: FxHashMap<(ContainerIdx, CompactIdLp), usize>,
    list_moves: FxHashMap<(ContainerIdx, CompactIdLp), usize>,
    slots: usize,
}

/// A target's highest losing op and the value it wrote (`None`: a map delete
/// or a movable-list move).
pub(crate) type Loser = Option<(IdLp, Option<LoroValue>)>;

impl LoserScan {
    pub(crate) fn want_map_key(&mut self, idx: ContainerIdx, key: &InternalString) -> usize {
        let slots = &mut self.slots;
        *self
            .map_keys
            .entry(idx)
            .or_default()
            .entry(key.clone())
            .or_insert_with(|| {
                *slots += 1;
                *slots - 1
            })
    }

    pub(crate) fn want_list_elem(&mut self, idx: ContainerIdx, elem: CompactIdLp) -> usize {
        let slots = &mut self.slots;
        *self.list_elems.entry((idx, elem)).or_insert_with(|| {
            *slots += 1;
            *slots - 1
        })
    }

    pub(crate) fn want_list_move(&mut self, idx: ContainerIdx, elem: CompactIdLp) -> usize {
        let slots = &mut self.slots;
        *self.list_moves.entry((idx, elem)).or_insert_with(|| {
            *slots += 1;
            *slots - 1
        })
    }

    fn slot(&self, op: &Op) -> Option<usize> {
        match &op.content {
            InnerContent::Map(set) => self.map_keys.get(&op.container)?.get(&set.key).copied(),
            InnerContent::List(InnerListOp::Set(set)) => self
                .list_elems
                .get(&(op.container, set.elem_id.compact()))
                .copied(),
            InnerContent::List(InnerListOp::Move { elem_id, .. }) => self
                .list_moves
                .get(&(op.container, elem_id.compact()))
                .copied(),
            _ => None,
        }
    }

    fn value(op: &Op) -> Option<LoroValue> {
        match &op.content {
            InnerContent::Map(set) => set.value.clone(),
            InnerContent::List(InnerListOp::Set(set)) => Some(set.value.clone()),
            InnerContent::List(InnerListOp::Move { .. }) => None,
            _ => unreachable!("only map, list set, and list move ops fill a slot"),
        }
    }

    /// The highest losing op per slot, indexed by slot.
    pub(crate) fn run(&self, oplog: &OpLog, step: &StepOps, deps: &Frontiers) -> Vec<Loser> {
        let mut best: Vec<Option<(IdLp, ID)>> = vec![None; self.slots];
        if self.slots == 0 {
            return Vec::new();
        }
        let Some(deps_vv) = oplog.dag().frontiers_to_vv(deps) else {
            return vec![None; self.slots];
        };
        for (&peer, &end) in oplog.vv().iter() {
            let start = deps_vv
                .get(&peer)
                .copied()
                .unwrap_or(0)
                .max(oplog.shallow_since_vv().get(&peer).copied().unwrap_or(0));
            if peer == step.peer
                || start >= end
                || oplog
                    .dag()
                    .get_lamport(&ID::new(peer, start))
                    .is_none_or(|lamport| lamport > step.last)
            {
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
                    let Some(slot) = self.slot(op) else {
                        continue;
                    };
                    let id = IdLp::new(peer, lamport);
                    if best[slot].is_none_or(|(b, _)| id > b) {
                        best[slot] = Some((id, ID::new(peer, op.counter)));
                    }
                }
            }
        }
        best.into_iter()
            .map(|found| {
                let (idlp, id) = found?;
                let change = oplog.get_change_at(id)?;
                let op = change.ops().iter().find(|op| op.counter == id.counter)?;
                Some((idlp, Self::value(op)))
            })
            .collect()
    }
}

/// Rule addition 1 for map keys (and tree metadata) and movable-list values,
/// with one [`LoserScan`] for the whole step: undo removes this peer's winning
/// write and the remaining writes decide, as if the undone write had never
/// happened. The diff (or, for a movable list, its identity inverse) restores
/// the value at the step's deps; a write of another peer that was concurrent
/// with the step and lost to it may outrank that value, and then it wins
/// instead (A writes red, B concurrently blue, red wins; undoing red shows
/// blue).
///
/// A losing map child container comes back as a copy: a map op can only hold
/// the child it creates (the encodings carry a child's type, and its id is the
/// op's id), so the key gets a new child with the loser's current contents,
/// and `container_remap` maps the loser to it, as undo does for a deleted
/// child it recreates. Mergeable children, and child containers as list
/// values, are not restored (the deps value stays).
pub(crate) fn let_remaining_writes_decide(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    writes: &mut [MapWrite],
    lists: &mut [movable_list::Inverse],
    step: &StepOps,
    deps: &Frontiers,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
    element_remap: &movable_list::ElementRemap,
) {
    let mut scan = LoserScan::default();
    let map_slots: Vec<usize> = writes
        .iter()
        .map(|w| scan.want_map_key(w.idx, &w.key))
        .collect();
    let list_slots = movable_list::want_losing_list_ops(
        doc,
        lists,
        container_remap,
        element_remap,
        step,
        &mut scan,
    );
    let found = scan.run(&doc.oplog.lock(), step, deps);
    if found.is_empty() {
        return;
    }
    movable_list::take_losing_list_ops(lists, list_slots, &found);
    let mut copies = Vec::new();
    for (w, slot) in writes.iter_mut().zip(map_slots) {
        let Some((id, value)) = &found[slot] else {
            continue;
        };
        // The deps value (or nothing) outranks the losing write.
        if w.restored.is_some_and(|r| r > *id) {
            continue;
        }
        if let Some(LoroValue::Container(child)) = value {
            if child.is_mergeable() {
                continue;
            }
            copies.push(child.clone());
        }
        let Some(Diff::Map(map)) = doc
            .arena
            .idx_to_id(w.diff_idx)
            .and_then(|cid| diff.cid_to_events.get_mut(&cid))
        else {
            continue;
        };
        map.updated.insert(
            w.key.clone(),
            ResolvedMapValue {
                value: value.clone().map(ValueOrHandler::Value),
                idlp: *id,
            },
        );
        w.restored = Some(*id);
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
        let after = state.with_state(w.idx, |s| {
            s.as_map_state()
                .and_then(|m| m.get_map_value(&w.key))
                .map(|v| v.idlp())
        });
        if let Some(after) = after {
            provenance.record_restore_if_changed(w.before, after, restored);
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
