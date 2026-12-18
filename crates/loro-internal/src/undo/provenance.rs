//! Which ops an undo or redo step may revert.
//!
//! A step may revert an op only when this peer wrote it as part of the step
//! and it is still in effect: the winning op of its target (a map key, a
//! movable-list element's value, a text style key on a character, a tree
//! node's metadata key). If another peer's op wins, the step leaves the target
//! alone. An op that an undo/redo wrote to restore an earlier value keeps that
//! value's provenance, so later steps still see another peer's restored value
//! as that peer's. See context/undo-log.md, "Which ops an undo may revert".
//!
//! This module holds the rule's two facts, a step's ops ([`StepOps`]) and
//! what was restored from what ([`Provenance`]). `undo::ownership` applies
//! the rule to a step.

use loro_common::{Counter, FxHashMap, HasIdSpan, IdLp, IdSpan, Lamport, PeerID, ID};
use smallvec::SmallVec;

use crate::{container::idx::ContainerIdx, txn::RestoreTarget, OpLog};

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

    pub(crate) fn is_own_peer(&self, peer: PeerID) -> bool {
        peer == self.peer
    }

    /// Whether an op with `lamport` is too late to have lost to an op of the step.
    pub(crate) fn ends_before(&self, lamport: Lamport) -> bool {
        self.last < lamport
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestoreLink {
    /// The op whose value/position `written` restored. May be path-compressed
    /// past expired intermediate hops that no live or future step can contain.
    source: IdLp,
    /// Counter span `[written_start, written_end)` of `written` (always of this
    /// UndoManager's current peer).
    written_start: Counter,
    written_end: Counter,
    /// Container on which `written` was applied, used to verify that a
    /// superseding restore overwrote the same container rather than a
    /// recreated copy.
    container: Option<ContainerIdx>,
    /// Once a later op in `[_, valid_until)` supersedes `written` in place on
    /// the same single-winner target, `written` can no longer win in live state
    /// and can only be relevant to a step overlapping
    /// `[written_start, valid_until)`.
    valid_until: Option<Counter>,
}

/// Whether the half-open interval `[start, end)` overlaps any interval in
/// `live_spans` (which must be sorted, disjoint, non-empty half-open spans).
#[inline]
fn overlaps_any(live_spans: &[(Counter, Counter)], start: Counter, end: Counter) -> bool {
    let idx = live_spans.partition_point(|&(_, s_end)| s_end <= start);
    idx < live_spans.len() && live_spans[idx].0 < end
}

/// For each op an undo/redo wrote to restore a value, the op that wrote that
/// value. Shared by all container kinds; op ids are unique across them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Provenance {
    restored_from: FxHashMap<IdLp, RestoreLink>,
    /// Number of entries with `valid_until.is_some()`.
    superseded_count: usize,
    /// True when at least one entry may still point to another key in
    /// `restored_from`.
    has_chains: bool,
}

impl Provenance {
    pub(super) fn estimated_bytes(&self) -> usize {
        self.restored_from.capacity() * std::mem::size_of::<(IdLp, RestoreLink)>()
    }

    #[inline]
    pub(super) fn needs_prune(&self) -> bool {
        self.superseded_count > 0 || self.has_chains
    }

    /// Compress restore chains past intermediate hops that no live or future
    /// step can contain, and drop superseded entries whose lifetime
    /// `[written_start, valid_until)` no live step overlaps.
    ///
    /// `live_spans` must be sorted, non-empty, disjoint `[start, end)` counter
    /// spans of every item remaining on `undo_stack` and `redo_stack`.
    ///
    /// Returns `true` if any entry was removed.
    pub(super) fn prune(&mut self, live_spans: &[(Counter, Counter)]) -> bool {
        if self.restored_from.is_empty() || !self.needs_prune() {
            return false;
        }
        debug_assert!(live_spans
            .windows(2)
            .all(|w| w[0].0 < w[0].1 && w[0].1 <= w[1].0 && w[1].0 < w[1].1));

        let mut updates: SmallVec<[(IdLp, IdLp); 8]> = SmallVec::new();
        let mut any_chain_left = false;
        for (&written, link) in &self.restored_from {
            let mut cur = link.source;
            while let Some(next) = self.restored_from.get(&cur) {
                if overlaps_any(live_spans, next.written_start, next.written_end) {
                    any_chain_left = true;
                    break;
                }
                cur = next.source;
            }
            if cur != link.source {
                updates.push((written, cur));
            }
        }
        for (written, new_source) in updates {
            if let Some(link) = self.restored_from.get_mut(&written) {
                link.source = new_source;
            }
        }

        let mut removed = false;
        if self.superseded_count > 0 {
            let superseded_count = &mut self.superseded_count;
            self.restored_from.retain(|_, link| {
                let Some(valid_until) = link.valid_until else {
                    return true;
                };
                if !overlaps_any(live_spans, link.written_start, valid_until) {
                    *superseded_count -= 1;
                    removed = true;
                    false
                } else {
                    true
                }
            });
        }
        self.has_chains = any_chain_left;

        if self.restored_from.is_empty() {
            self.restored_from = FxHashMap::default();
            self.superseded_count = 0;
            self.has_chains = false;
        } else if removed
            && self.restored_from.capacity() > 8
            && self.restored_from.len() * 2 < self.restored_from.capacity()
        {
            self.restored_from.shrink_to_fit();
        }
        removed
    }

    /// `written`, an op an undo/redo step just applied, restored the value
    /// `restored` had written. Only for a new op (the target's winner
    /// changed), which is what the transaction logs ([`Self::record_log`]).
    pub(crate) fn record_restore(
        &mut self,
        written: IdLp,
        written_start: Counter,
        written_end: Counter,
        container: Option<ContainerIdx>,
        restored: RestoreTarget,
    ) {
        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        assert!(
            restored.op.lamport < written.lamport,
            "undo provenance: {written:?} cannot restore the later {:?}",
            restored.op
        );
        let written_end = written_end.max(written_start + 1);
        if let Some(prev) = self.restored_from.get_mut(&restored.op) {
            if restored.supersedes && container.is_some() && prev.container == container {
                let valid_until = written_end.max(prev.written_end);
                let newly_superseded = prev.valid_until.is_none();
                prev.valid_until = Some(
                    prev.valid_until
                        .map_or(valid_until, |existing| existing.min(valid_until)),
                );
                if newly_superseded {
                    self.superseded_count += 1;
                }
            }
            self.has_chains = true;
        } else if restored.op.peer == written.peer {
            // A restore of a plain local op (not itself a restore of another
            // peer) always ends at this peer: `is_own_effective_op` already
            // returns `op.peer == step.peer` without storing an entry.
            return;
        }

        if let Some(replaced) = self.restored_from.insert(
            written,
            RestoreLink {
                source: restored.op,
                written_start,
                written_end,
                container,
                valid_until: None,
            },
        ) {
            if replaced.valid_until.is_some() {
                self.superseded_count -= 1;
            }
        }
    }

    /// Record what a finished step's transaction logged
    /// (`Transaction::take_restore_log`): values in `values`, movable-list and
    /// tree positions in `positions`.
    pub(crate) fn record_log(
        values: &mut Self,
        positions: &mut Self,
        log: Vec<crate::txn::RecordedRestore>,
    ) {
        for entry in log {
            if let Some(restored) = entry.restores.value {
                values.record_restore(
                    entry.written,
                    entry.written_start,
                    entry.written_end,
                    entry.container,
                    restored,
                );
            }
            if let Some(restored) = entry.restores.position {
                positions.record_restore(
                    entry.written,
                    entry.written_start,
                    entry.written_end,
                    entry.container,
                    restored,
                );
            }
        }
    }

    /// Rule 1 (context/undo-log.md, "Which ops an undo may revert"): whether
    /// `step` may revert `winner`, the op in effect now on a target it would
    /// write.
    ///
    /// Walks `winner`'s restore chain: `winner`, the op it was written to
    /// restore, the op that one restored, and so on (the chain descends in
    /// lamport, so it ends).
    ///
    /// - `true` as soon as an op of the chain is one of `step`'s ops;
    /// - otherwise `true` if the chain ends at an op of `step`'s peer (an op
    ///   that restores nothing): this peer's other ops count as in effect;
    /// - `false` if it ends at another peer's op, also when this peer's undo
    ///   or redo wrote that value back.
    ///
    /// Why this peer's other ops count: an undo whose inverse changes nothing
    /// visible (a delete of a deleted key, a set to the same value) writes no
    /// op, so its item's op keeps winning after the item was undone, and the
    /// next undo must still revert the target.
    ///
    /// Cost: one hash probe per restore in the chain (usually zero or one).
    pub(crate) fn is_own_effective_op(&self, step: &StepOps, winner: IdLp) -> bool {
        let mut op = winner;
        loop {
            if step.contains(op) {
                return true;
            }
            match self.restored_from.get(&op) {
                Some(&link) => op = link.source,
                None => return op.peer == step.peer,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::Restores;

    fn target(op: IdLp, supersedes: bool) -> RestoreTarget {
        RestoreTarget { op, supersedes }
    }

    #[test]
    fn pruning_compresses_expired_hops_and_drops_superseded_intermediates() {
        let mut p = Provenance::default();
        let remote = IdLp::new(2, 1);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        let c1 = Some(ContainerIdx::from_index_and_type(
            1,
            loro_common::ContainerType::Map,
        ));

        // Plain local restore is not stored at all.
        p.record_restore(local(5), 4, 5, c0, target(local(4), true));
        assert!(p.restored_from.is_empty());

        // Remote chain on c0: local(2) [1..2) -> remote, local(4) [3..4) -> local(2).
        p.record_restore(local(2), 1, 2, c0, target(remote, true));
        p.record_restore(local(4), 3, 4, c0, target(local(2), true));
        // Separate untouched remote entry on c1 (cross-key / cross-container).
        p.record_restore(local(6), 5, 6, c1, target(remote, true));

        // While [1..2) is still live, local(4) must NOT bypass local(2) so
        // step.contains(local(2)) still matches.
        p.prune(&[(1, 2), (3, 4)]);
        assert!(p.is_own_effective_op(&step(1, 2, 2), local(4)));
        assert!(!p.is_own_effective_op(&step(1, 0, 0), local(4)));
        assert!(p.restored_from.contains_key(&local(2)));

        // Once [1..2) leaves live spans, local(4) compresses directly to remote,
        // while local(2) stays until [1..4) is no longer overlapped by [3..4).
        p.prune(&[(3, 4)]);
        assert_eq!(p.restored_from[&local(4)].source, remote);
        assert!(p.restored_from.contains_key(&local(2)));

        // Once live spans move past [1..4) (even with an older live step [0..1)),
        // superseded local(2) is dropped, while local(4) and untouched local(6) remain.
        assert!(p.prune(&[(0, 1), (4, 5)]));
        assert!(!p.restored_from.contains_key(&local(2)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(4)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(6)));
        assert!(p.is_own_effective_op(&step(1, 6, 6), local(6)));
        assert!(!p.needs_prune());
    }

    #[test]
    fn non_superseding_or_cross_container_restore_keeps_previous_entry() {
        let mut p = Provenance::default();
        let remote = IdLp::new(2, 1);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        let c1 = Some(ContainerIdx::from_index_and_type(
            1,
            loro_common::ContainerType::Map,
        ));

        // Non-superseding (e.g. text style / recreated element):
        p.record_restore(local(2), 1, 2, c0, target(remote, false));
        p.record_restore(local(4), 3, 4, c0, target(local(2), false));
        // Cross-container copy (M1 -> M2):
        p.record_restore(local(6), 5, 6, c0, target(remote, true));
        p.record_restore(local(8), 7, 8, c1, target(local(6), true));

        p.prune(&[(10, 11)]);
        // Chains compress to remote, but neither local(2) nor local(6) is dropped.
        assert_eq!(p.restored_from[&local(4)].source, remote);
        assert_eq!(p.restored_from[&local(8)].source, remote);
        assert!(p.restored_from.contains_key(&local(2)));
        assert!(p.restored_from.contains_key(&local(6)));
        assert!(!p.is_own_effective_op(&step(1, 10, 11), local(2)));
        assert!(!p.is_own_effective_op(&step(1, 10, 11), local(6)));
    }

    fn step(peer: PeerID, first: Lamport, last: Lamport) -> StepOps {
        StepOps { peer, first, last }
    }

    /// An op an undo/redo step writes while a restore is announced is logged
    /// with it by the transaction; nothing else is.
    #[test]
    fn an_op_written_while_restoring_is_recorded() {
        let doc = crate::LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        // Restores are only announced while an undo manager is attached.
        let _undo = crate::UndoManager::new(&doc);
        let map = doc.get_map("m");
        map.insert("k", 1).unwrap();
        let theirs = Restores::value(Some(IdLp::new(2, 0)));
        // Not a recording transaction yet: announcing does nothing.
        doc.with_undo_restores(theirs, || map.insert("k", 2))
            .unwrap();
        doc.txn
            .lock()
            .as_mut()
            .unwrap()
            .record_restores(Default::default());
        doc.with_undo_restores(theirs, || map.insert("k", 3))
            .unwrap();
        // A write that emits no op leaves nothing for the next op to take.
        doc.with_undo_restores(theirs, || Ok(())).unwrap();
        map.insert("j", 4).unwrap();
        let log = doc.txn.lock().as_mut().unwrap().take_restore_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].written, IdLp::new(1, 2));
        assert_eq!(log[0].restores, theirs);

        let mut provenance = (Provenance::default(), Provenance::default());
        Provenance::record_log(&mut provenance.0, &mut provenance.1, log);
        assert!(!provenance
            .0
            .is_own_effective_op(&step(1, 0, 0), IdLp::new(1, 2)));
        assert_eq!(provenance.1, Provenance::default());
    }

    #[test]
    fn a_restored_op_counts_as_the_op_it_restored() {
        let mut p = Provenance::default();
        let theirs = IdLp::new(2, 5);
        let mine = IdLp::new(1, 3);
        let undo_write = IdLp::new(1, 9);
        let redo_write = IdLp::new(1, 12);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        p.record_restore(undo_write, 8, 9, c0, target(theirs, true));
        p.record_restore(redo_write, 11, 12, c0, target(undo_write, true));

        // The step that wrote `mine` no longer owns the target: the undo wrote
        // their value back.
        assert!(!p.is_own_effective_op(&step(1, 3, 3), undo_write));
        // An op of this peer outside the step still counts as its own.
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 7)));
        // The undo step that wrote `undo_write` does (redo reverts it).
        assert!(p.is_own_effective_op(&step(1, 9, 9), undo_write));
        assert!(p.is_own_effective_op(&step(1, 9, 9), redo_write));
        // A restore of my own op is still mine.
        p.record_restore(IdLp::new(1, 20), 19, 20, c0, target(mine, true));
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 20)));
        // Another peer's winner is never the step's.
        assert!(!p.is_own_effective_op(&step(1, 0, 100), theirs));
    }
}
