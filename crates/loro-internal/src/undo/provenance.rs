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

use loro_common::FxHashMap;
use loro_common::{HasIdSpan, IdLp, IdSpan, Lamport, PeerID, ID};

use crate::OpLog;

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

/// For each op an undo/redo wrote to restore a value, the op that wrote that
/// value. Shared by all container kinds; op ids are unique across them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Provenance {
    restored_from: FxHashMap<IdLp, IdLp>,
}

impl Provenance {
    pub(super) fn estimated_bytes(&self) -> usize {
        self.restored_from.capacity() * std::mem::size_of::<(IdLp, IdLp)>()
    }

    /// Older links to a plain local write cannot affect a remaining step:
    /// neither op belongs to it and both end at this peer. Never sever a
    /// chain leading to a collaborator, even through another local restore.
    pub(super) fn expire_through(&mut self, lamport: Lamport) {
        let old = std::mem::take(&mut self.restored_from);
        for (&written, &source) in &old {
            if written.lamport > lamport || written.peer != source.peer || old.contains_key(&source)
            {
                self.restored_from.insert(written, source);
            }
        }
    }

    /// `written`, an op an undo/redo step just applied, restored the value
    /// `restored` had written. Only for a new op (the target's winner
    /// changed), which is what the transaction logs ([`Self::record_log`]).
    pub(crate) fn record_restore(&mut self, written: IdLp, restored: IdLp) {
        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        assert!(
            restored.lamport < written.lamport,
            "undo provenance: {written:?} cannot restore the later {restored:?}"
        );
        self.restored_from.insert(written, restored);
    }

    /// Record what a finished step's transaction logged
    /// (`Transaction::take_restore_log`): values in `values`, movable-list and
    /// tree positions in `positions`.
    pub(crate) fn record_log(
        values: &mut Self,
        positions: &mut Self,
        log: Vec<(IdLp, crate::txn::Restores)>,
    ) {
        for (written, restores) in log {
            if let Some(restored) = restores.value {
                values.record_restore(written, restored);
            }
            if let Some(restored) = restores.position {
                positions.record_restore(written, restored);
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
                Some(&from) => op = from,
                None => return op.peer == step.peer,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiring_local_copies_preserves_transitive_remote_writers() {
        let mut p = Provenance::default();
        let remote = IdLp {
            peer: 2,
            lamport: 1,
        };
        let local = |lamport| IdLp { peer: 1, lamport };
        p.record_restore(local(2), remote);
        p.record_restore(local(3), local(2));
        p.record_restore(local(5), local(4));
        p.expire_through(5);
        assert!(!p.is_own_effective_op(&step(1, 6, 7), local(3)));
        assert!(!p.restored_from.contains_key(&local(5)));
    }

    fn step(peer: PeerID, first: Lamport, last: Lamport) -> StepOps {
        StepOps { peer, first, last }
    }

    /// An op an undo/redo step writes while a restore is announced is logged
    /// with it by the transaction; nothing else is.
    #[test]
    fn an_op_written_while_restoring_is_recorded() {
        use crate::txn::Restores;
        let doc = crate::LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        // Restores are only announced while an undo manager is attached.
        let _undo = crate::UndoManager::new(&doc);
        let map = doc.get_map("m");
        map.insert("k", 1).unwrap();
        let theirs = Restores {
            value: Some(IdLp::new(2, 0)),
            position: None,
        };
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
        assert_eq!(log, vec![(IdLp::new(1, 2), theirs)]);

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
