use std::{collections::BTreeSet, ops::RangeInclusive, sync::Arc};

use fractional_index::FractionalIndex;
use loro_common::{ContainerID, IdFull, IdLp, Lamport, PeerID, TreeID, ID};
use rustc_hash::FxHashMap;

use crate::{
    container::{idx::ContainerIdx, tree::tree_op::TreeOp},
    delta::{TreeDelta, TreeDeltaItem, TreeInternalDiff},
    event::InternalDiff,
    state::TreeParentId,
    version::Frontiers,
    OpLog, VersionVector,
};

use super::{DiffCalcVersionInfo, DiffCalculatorTrait, DiffMode};

#[derive(Debug)]
pub(crate) struct TreeDiffCalculator {
    container: ContainerIdx,
    mode: TreeDiffCalculatorMode,
}

#[derive(Debug)]
enum TreeDiffCalculatorMode {
    Crdt,
    Linear(TreeDelta),
    ImportGreaterUpdates(TreeDelta),
}

impl DiffCalculatorTrait for TreeDiffCalculator {
    fn start_tracking(&mut self, _oplog: &OpLog, _vv: &crate::VersionVector, mode: DiffMode) {
        match mode {
            DiffMode::Checkout => {
                self.mode = TreeDiffCalculatorMode::Crdt;
            }
            DiffMode::Import => {
                self.mode = TreeDiffCalculatorMode::Crdt;
            }
            DiffMode::ImportGreaterUpdates => {
                self.mode = TreeDiffCalculatorMode::ImportGreaterUpdates(TreeDelta::default());
            }
            DiffMode::Linear => {
                self.mode = TreeDiffCalculatorMode::Linear(TreeDelta::default());
            }
        }
    }

    fn apply_change(
        &mut self,
        _oplog: &OpLog,
        op: crate::op::RichOp,
        _vv: Option<&crate::VersionVector>,
    ) {
        match &mut self.mode {
            TreeDiffCalculatorMode::Crdt => {}
            TreeDiffCalculatorMode::Linear(ref mut delta)
            | TreeDiffCalculatorMode::ImportGreaterUpdates(ref mut delta) => {
                let id_full = op.id_full();
                let op = op.op();
                let content = op.content.as_tree().unwrap();

                let item: TreeDeltaItem = match &**content {
                    crate::container::tree::tree_op::TreeOp::Create {
                        target,
                        parent,
                        position,
                    } => TreeDeltaItem {
                        target: *target,
                        action: TreeInternalDiff::Create {
                            parent: (*parent).into(),
                            position: position.clone(),
                        },
                        last_effective_move_op_id: id_full,
                    },
                    crate::container::tree::tree_op::TreeOp::Move {
                        target,
                        parent,
                        position,
                    } => TreeDeltaItem {
                        target: *target,
                        action: TreeInternalDiff::Move {
                            parent: (*parent).into(),
                            position: position.clone(),
                        },
                        last_effective_move_op_id: id_full,
                    },
                    crate::container::tree::tree_op::TreeOp::Delete { target } => TreeDeltaItem {
                        target: *target,
                        action: TreeInternalDiff::Delete {
                            parent: TreeParentId::Deleted,
                            position: None,
                        },
                        last_effective_move_op_id: id_full,
                    },
                };

                delta.diff.push(item);
            }
        }
    }

    fn finish_this_round(&mut self) {
        self.mode = TreeDiffCalculatorMode::Crdt;
    }

    fn calculate_diff(
        &mut self,
        _idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        mut on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        match &mut self.mode {
            TreeDiffCalculatorMode::Crdt => {
                let diff = self.diff(oplog, info);
                diff.diff.iter().for_each(|d| {
                    // the metadata could be modified before, so (re)create a node need emit the map container diffs
                    // `Create` here is because maybe in a diff calc uncreate and then create back
                    if matches!(d.action, TreeInternalDiff::Create { .. }) {
                        on_new_container(&d.target.associated_meta_container())
                    }
                });

                (InternalDiff::Tree(diff), DiffMode::Checkout)
            }
            TreeDiffCalculatorMode::Linear(ans) => {
                (InternalDiff::Tree(std::mem::take(ans)), DiffMode::Linear)
            }
            TreeDiffCalculatorMode::ImportGreaterUpdates(ans) => {
                let mut ans = std::mem::take(ans);
                ans.diff.sort_unstable_by(|a, b| {
                    a.last_effective_move_op_id
                        .lamport
                        .cmp(&b.last_effective_move_op_id.lamport)
                        .then_with(|| {
                            a.last_effective_move_op_id
                                .peer
                                .cmp(&b.last_effective_move_op_id.peer)
                        })
                });
                (InternalDiff::Tree(ans), DiffMode::ImportGreaterUpdates)
            }
        }
    }
}

impl TreeDiffCalculator {
    pub(crate) fn new(container: ContainerIdx) -> Self {
        Self {
            container,
            mode: TreeDiffCalculatorMode::Crdt,
        }
    }

    fn diff(&mut self, oplog: &OpLog, info: DiffCalcVersionInfo) -> TreeDelta {
        self.checkout(info.from_vv, info.from_frontiers, oplog);
        self.checkout_diff(info, oplog)
    }

    /// Moves the diff cache to `to` without recording diffs.
    fn checkout(&mut self, to: &VersionVector, to_frontiers: &Frontiers, oplog: &OpLog) {
        oplog.with_history_cache(|h| {
            let mark = h.ensure_importing_caches_exist();
            let tree_ops = h.get_tree(&self.container, mark).unwrap();
            let mut tree_cache = tree_ops.tree().lock();
            tree_cache.init_current_vv(oplog);
            let s = tracing::span!(tracing::Level::INFO, "checkout");
            let _e = s.enter();
            if to == &tree_cache.current_vv {
                return;
            }
            let Some(min_lamport) = min_lamport_of_version_diff(&tree_cache.current_vv, to, oplog)
            else {
                tree_cache.current_vv = to.clone();
                return;
            };

            let ops = tree_ops.ops();
            let retreat = tree_cache.retreat_range(min_lamport);
            for (idlp, op) in retreat.map(|r| ops.range(r)).into_iter().flatten() {
                tree_cache.take(IdFull::new(idlp.peer, op.counter, idlp.lamport), &op.value);
            }
            tree_cache.retreated_from(min_lamport);

            let max_lamport = self
                .get_max_lamport_by_frontiers(to_frontiers, oplog)
                .max(min_lamport);
            for (idlp, op) in
                ops.range(IdLp::new(0, min_lamport)..=IdLp::new(PeerID::MAX, max_lamport))
            {
                if to.includes_id(ID::new(idlp.peer, op.counter)) {
                    tree_cache.apply(MoveLamportAndID {
                        id: IdFull::new(idlp.peer, op.counter, idlp.lamport),
                        op: op.value.clone(),
                        effected: false,
                    });
                }
            }
            tree_cache.current_vv = to.clone();
        });
    }

    fn checkout_diff(&mut self, info: DiffCalcVersionInfo, oplog: &OpLog) -> TreeDelta {
        oplog.with_history_cache(|h| {
            let mark = h.ensure_importing_caches_exist();
            let tree_ops = h.get_tree(&self.container, mark).unwrap();
            let mut tree_cache = tree_ops.tree().lock();
            debug_assert_eq!(&tree_cache.current_vv, info.from_vv);
            let s = tracing::span!(tracing::Level::INFO, "checkout_diff");
            let _e = s.enter();
            // CORRECTNESS: `effected` (the cycle check) of each cached op
            // depends on every op ordered before it, so the cache must always
            // hold ops applied in (lamport, peer) order. Ops below
            // `min_lamport` are the same in `from` and `to`; everything at or
            // above it is retreated from `from` and replayed for `to` in that
            // order. The window is taken from the versions themselves, not
            // from a replay base: in `Checkout` mode `find_replay_base` may
            // return a meet that is not a critical version, and ops concurrent
            // with that meet can have lower lamports than it. See
            // `context/tree-checkout-window.md`.
            let Some(min_lamport) = min_lamport_of_version_diff(info.from_vv, info.to_vv, oplog)
            else {
                tree_cache.current_vv = info.to_vv.clone();
                return TreeDelta::default();
            };
            // `max` keeps the forward range well-formed when `to` only drops ops.
            let to_max_lamport = self
                .get_max_lamport_by_frontiers(info.to_frontiers, oplog)
                .max(min_lamport);
            let ops = tree_ops.ops();

            let mut diffs = vec![];
            // retreat, newest first
            let retreat = tree_cache.retreat_range(min_lamport);
            for (idlp, op) in retreat.map(|r| ops.range(r)).into_iter().flatten().rev() {
                let Some(op) =
                    tree_cache.take(IdFull::new(idlp.peer, op.counter, idlp.lamport), &op.value)
                else {
                    continue;
                };
                if !op.effected {
                    continue;
                }
                let (old_parent, position, last_effective_move_op_id) =
                    tree_cache.get_parent_with_id(op.op.target());
                // we need to know whether old_parent is deleted
                let is_parent_deleted = tree_cache.is_parent_deleted(op.op.parent_id());
                let is_old_parent_deleted = tree_cache.is_parent_deleted(old_parent);
                if op.op.target().id() == op.id.id() {
                    assert_eq!(
                        old_parent,
                        TreeParentId::Unexist,
                        "old_parent = {:?} instead",
                        &old_parent
                    );
                }
                let this_diff = TreeDeltaItem::new(
                    op.op.target(),
                    old_parent,
                    op.op.parent_id(),
                    last_effective_move_op_id,
                    is_old_parent_deleted,
                    is_parent_deleted,
                    position,
                );
                let is_create = matches!(this_diff.action, TreeInternalDiff::Create { .. });
                diffs.push(this_diff);
                if is_create {
                    tree_cache.push_children_creation(op.op.target(), &mut diffs);
                }
            }

            tree_cache.retreated_from(min_lamport);

            // forward, oldest first
            for (idlp, op) in
                ops.range(IdLp::new(0, min_lamport)..=IdLp::new(PeerID::MAX, to_max_lamport))
            {
                let id = ID::new(idlp.peer, op.counter);
                if !info.to_vv.includes_id(id) {
                    continue;
                }
                let op = MoveLamportAndID {
                    id: IdFull {
                        peer: id.peer,
                        lamport: idlp.lamport,
                        counter: id.counter,
                    },
                    op: op.value.clone(),
                    effected: false,
                };
                let old_parent = tree_cache.get_parent_only(op.op.target());
                let is_parent_deleted = tree_cache.is_parent_deleted(op.op.parent_id());
                let is_old_parent_deleted = tree_cache.is_parent_deleted(old_parent);
                let effected = tree_cache.apply(op.clone());
                if effected {
                    let this_diff = TreeDeltaItem::new(
                        op.op.target(),
                        op.op.parent_id(),
                        old_parent,
                        op.id_full(),
                        is_parent_deleted,
                        is_old_parent_deleted,
                        op.op.fractional_index(),
                    );
                    let is_create = matches!(this_diff.action, TreeInternalDiff::Create { .. });
                    diffs.push(this_diff);
                    if is_create {
                        tree_cache.push_children_creation(op.op.target(), &mut diffs);
                    }
                }
            }

            tree_cache.current_vv = info.to_vv.clone();
            TreeDelta { diff: diffs }
        })
    }

    fn get_max_lamport_by_frontiers(&self, frontiers: &Frontiers, oplog: &OpLog) -> Lamport {
        frontiers
            .iter()
            .map(|id| oplog.get_max_lamport_at(id))
            .max()
            .unwrap_or(Lamport::MAX)
    }
}

/// The smallest lamport among the ops that are in exactly one of `a` and `b`,
/// or `None` when both contain the same ops.
///
/// Every tree op below it is in both versions, so moving the diff cache
/// between them only has to retreat and replay the ops at or above it.
fn min_lamport_of_version_diff(
    a: &VersionVector,
    b: &VersionVector,
    oplog: &OpLog,
) -> Option<Lamport> {
    a.sub_iter(b)
        .chain(b.sub_iter(a))
        .map(|span| {
            let id = ID::new(span.peer, span.counter.start);
            oplog
                .dag
                .get_lamport(&id)
                .unwrap_or_else(|| panic!("op {id} of a tree diff version is not in the DAG"))
        })
        .min()
}

/// All information of an operation for diff calculating of movable tree.
#[derive(Debug, Clone)]
pub struct MoveLamportAndID {
    pub(crate) id: IdFull,
    pub(crate) op: Arc<TreeOp>,
    /// Whether this action is applied in the current version.
    /// If this action will cause a circular reference, then this action will not be applied.
    pub(crate) effected: bool,
}

impl MoveLamportAndID {
    fn id_full(&self) -> IdFull {
        self.id
    }
}

impl PartialEq for MoveLamportAndID {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for MoveLamportAndID {}

impl PartialOrd for MoveLamportAndID {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MoveLamportAndID {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.id
            .lamport
            .cmp(&other.id.lamport)
            .then_with(|| self.id.peer.cmp(&other.id.peer))
    }
}

#[derive(Clone, Default)]
pub(crate) struct TreeCacheForDiff {
    tree: FxHashMap<TreeID, BTreeSet<MoveLamportAndID>>,
    /// Persisted parent -> children index, updated incrementally on every
    /// effective parent transition in `apply`, `take`, and shallow-root init.
    parent_to_children: TreeParentToChildrenCache,
    /// Cached effective parent and deleted status per node for O(1)
    /// `is_parent_deleted` and zero-clone parent hops in `is_ancestor_of`.
    effective_parent: FxHashMap<TreeID, (TreeParentId, bool)>,
    current_vv: VersionVector,
    /// `false` until the first transition. In a shallow doc the cache starts
    /// at the shallow root (seeded with its state, or empty when the tree had
    /// no nodes there), which `current_vv` does not express yet.
    current_vv_initialized: bool,
    /// No cached op has a greater lamport. Bounds the retreat so it does not
    /// walk the ops above the cached version, which can be most of the
    /// history when checking out between two old versions.
    max_lamport: Lamport,
}

impl std::fmt::Debug for TreeCacheForDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "TreeCacheForDiff {{ tree: ")?;
        for (id, ops) in self.tree.iter() {
            writeln!(f, "  {} -> {:?}", id, ops)?;
        }
        writeln!(f, "  current_vv: {:?}", self.current_vv)?;
        Ok(())
    }
}

impl TreeCacheForDiff {
    fn sync_effective_parent(
        &mut self,
        target: TreeID,
        old_parent: TreeParentId,
        new_parent: TreeParentId,
    ) {
        if old_parent == new_parent {
            return;
        }
        self.parent_to_children
            .record_change(target, old_parent, new_parent);
        if new_parent.is_unexist() {
            let old_deleted = self
                .effective_parent
                .remove(&target)
                .is_some_and(|(_, d)| d);
            if old_deleted {
                self.propagate_deleted(TreeParentId::Node(target), false);
            }
            return;
        }
        let new_deleted = self.is_parent_deleted(new_parent);
        let old_deleted = self
            .effective_parent
            .insert(target, (new_parent, new_deleted))
            .map(|(_, d)| d);
        if old_deleted.is_some_and(|d| d != new_deleted)
            || (old_deleted.is_none()
                && new_deleted
                && self
                    .parent_to_children
                    .get_children(TreeParentId::Node(target))
                    .is_some())
        {
            self.propagate_deleted(TreeParentId::Node(target), new_deleted);
        }
    }

    fn propagate_deleted(&mut self, root: TreeParentId, deleted: bool) {
        let mut stack = Vec::new();
        if let Some(children) = self.parent_to_children.get_children(root) {
            stack.extend(children.iter().copied());
        }
        while let Some(child) = stack.pop() {
            if let Some((_, d)) = self.effective_parent.get_mut(&child) {
                if *d == deleted {
                    continue;
                }
                *d = deleted;
            }
            if let Some(grandchildren) = self
                .parent_to_children
                .get_children(TreeParentId::Node(child))
            {
                stack.extend(grandchildren.iter().copied());
            }
        }
    }

    /// Removes the op from the cache if it is there, returning it with its
    /// `effected` flag.
    fn take(&mut self, id: IdFull, op: &Arc<TreeOp>) -> Option<MoveLamportAndID> {
        let target = op.target();
        let old_parent = self.get_parent_only(target);
        let removed = self.tree.get_mut(&target)?.take(&MoveLamportAndID {
            id,
            op: op.clone(),
            effected: false,
        })?;
        if removed.effected {
            let new_parent = self.compute_parent_only(target);
            self.sync_effective_parent(target, old_parent, new_parent);
        }
        Some(removed)
    }

    /// The `IdLp` range holding every cached op whose lamport is at least
    /// `min_lamport`, or `None` when there is none.
    fn retreat_range(&self, min_lamport: Lamport) -> Option<RangeInclusive<IdLp>> {
        (self.max_lamport >= min_lamport)
            .then(|| IdLp::new(0, min_lamport)..=IdLp::new(PeerID::MAX, self.max_lamport))
    }

    /// Records that every cached op whose lamport is at least `min_lamport`
    /// has been retreated.
    fn retreated_from(&mut self, min_lamport: Lamport) {
        self.max_lamport = self.max_lamport.min(min_lamport.saturating_sub(1));
    }

    fn init_current_vv(&mut self, oplog: &OpLog) {
        if self.current_vv_initialized {
            return;
        }

        self.current_vv_initialized = true;
        if oplog.is_shallow() {
            self.current_vv = oplog
                .dag
                .frontiers_to_vv(oplog.dag.shallow_since_frontiers())
                .expect("the shallow root version must be in the DAG");
        }
    }

    /// After `target` is (re)created, pushes a `Create` for each node of its
    /// current subtree.
    fn push_children_creation(&self, target: TreeID, diffs: &mut Vec<TreeDeltaItem>) {
        let mut s = vec![target];
        while let Some(t) = s.pop() {
            let children = self.get_children_with_id(TreeParentId::Node(t));
            diffs.extend(children.iter().map(|c| TreeDeltaItem {
                target: c.0,
                action: TreeInternalDiff::Create {
                    parent: TreeParentId::Node(t),
                    position: c.1.clone().unwrap(),
                },
                last_effective_move_op_id: c.2,
            }));
            s.extend(children.iter().map(|c| c.0));
        }
    }

    fn is_ancestor_of(&self, maybe_ancestor: &TreeID, node_id: &TreeParentId) -> bool {
        if !self.tree.contains_key(maybe_ancestor) {
            return false;
        }
        let mut parent = *node_id;
        // One extra hop allows an unknown parent to resolve to Unexist.
        let mut remaining = self.tree.len() + 1;
        loop {
            match parent {
                TreeParentId::Node(id) => {
                    assert!(remaining > 0, "tree diff cache parent cycle");
                    remaining -= 1;
                    if &id == maybe_ancestor {
                        return true;
                    }
                    parent = self.get_parent_only(id);
                }
                TreeParentId::Deleted | TreeParentId::Root | TreeParentId::Unexist => {
                    return false;
                }
            }
        }
    }

    fn apply(&mut self, mut node: MoveLamportAndID) -> bool {
        let target = node.op.target();
        let mut effected = true;
        if self.is_ancestor_of(&target, &node.op.parent_id()) {
            effected = false;
        }
        let old_parent = if effected {
            self.get_parent_only(target)
        } else {
            TreeParentId::Unexist
        };
        node.effected = effected;
        self.max_lamport = self.max_lamport.max(node.id.lamport);
        self.current_vv.set_last(node.id.id());
        self.tree.entry(target).or_default().insert(node);
        if effected {
            let new_parent = self.compute_parent_only(target);
            self.sync_effective_parent(target, old_parent, new_parent);
        }
        effected
    }

    pub(crate) fn init_tree_with_shallow_root_version(&mut self, nodes: Vec<MoveLamportAndID>) {
        if nodes.is_empty() {
            return;
        }

        debug_assert!(self.tree.is_empty());
        for node in nodes.into_iter() {
            let target = node.op.target();
            let parent = node.op.parent_id();
            let effected = node.effected;
            self.max_lamport = self.max_lamport.max(node.id.lamport);
            self.current_vv.extend_to_include_last_id(node.id.id());
            self.current_vv
                .extend_to_include_last_id(node.op.target().id());
            self.tree.entry(target).or_default().insert(node);
            if effected {
                self.parent_to_children
                    .record_change(target, TreeParentId::Unexist, parent);
                self.effective_parent.insert(target, (parent, false));
            }
        }
        // Propagate deleted flags from Deleted root once across the seeded tree.
        self.propagate_deleted(TreeParentId::Deleted, true);
    }

    #[inline]
    fn is_parent_deleted(&self, parent: TreeParentId) -> bool {
        match parent {
            TreeParentId::Deleted => true,
            TreeParentId::Node(id) => self.effective_parent.get(&id).is_some_and(|&(_, d)| d),
            TreeParentId::Root | TreeParentId::Unexist => false,
        }
    }

    #[inline]
    fn get_parent_only(&self, tree_id: TreeID) -> TreeParentId {
        self.effective_parent
            .get(&tree_id)
            .map_or(TreeParentId::Unexist, |&(p, _)| p)
    }

    fn compute_parent_only(&self, tree_id: TreeID) -> TreeParentId {
        if let Some(cache) = self.tree.get(&tree_id) {
            for op in cache.iter().rev() {
                if op.effected {
                    return op.op.parent_id();
                }
            }
        }
        TreeParentId::Unexist
    }

    /// get the parent of the first effected op and its id
    fn get_parent_with_id(
        &self,
        tree_id: TreeID,
    ) -> (TreeParentId, Option<FractionalIndex>, IdFull) {
        let mut ans = (TreeParentId::Unexist, None, IdFull::NONE_ID);
        if let Some(cache) = self.tree.get(&tree_id) {
            for op in cache.iter().rev() {
                if op.effected {
                    ans = (
                        op.op.parent_id(),
                        op.op.fractional_index().clone(),
                        op.id_full(),
                    );
                    break;
                }
            }
        }
        ans
    }

    /// get the parent of the last effected op
    fn get_last_effective_move(&self, tree_id: TreeID) -> Option<&MoveLamportAndID> {
        if TreeID::is_deleted_root(&tree_id) {
            return None;
        }

        let mut ans = None;
        if let Some(set) = self.tree.get(&tree_id) {
            for op in set.iter().rev() {
                if op.effected {
                    ans = Some(op);
                    break;
                }
            }
        }

        ans
    }

    fn get_children_with_id(
        &self,
        parent: TreeParentId,
    ) -> Vec<(TreeID, Option<FractionalIndex>, IdFull)> {
        let Some(children_ids) = self.parent_to_children.get_children(parent) else {
            return vec![];
        };
        let mut ans = Vec::with_capacity(children_ids.len());
        for child in children_ids.iter() {
            let Some(op) = self.get_last_effective_move(*child) else {
                panic!("child {:?} has no last effective move", child);
            };

            assert_eq!(op.op.parent_id(), parent);
            ans.push((*child, op.op.fractional_index().clone(), op.id_full()));
        }
        // The children should be sorted by the position.
        // If the fractional index is the same, then sort by the lamport and peer.
        ans.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then(a.2.lamport.cmp(&b.2.lamport).then(a.2.peer.cmp(&b.2.peer)))
        });
        ans
    }
}

#[derive(Debug, Clone, Default)]
struct TreeParentToChildrenCache {
    cache: FxHashMap<TreeParentId, BTreeSet<TreeID>>,
}

impl TreeParentToChildrenCache {
    fn get_children(&self, parent: TreeParentId) -> Option<&BTreeSet<TreeID>> {
        self.cache.get(&parent)
    }

    fn record_change(
        &mut self,
        target: TreeID,
        old_parent: TreeParentId,
        new_parent: TreeParentId,
    ) {
        if !old_parent.is_unexist() {
            let removed = if let Some(children) = self.cache.get_mut(&old_parent) {
                children.remove(&target)
            } else {
                false
            };

            if !removed {
                let removed = self
                    .cache
                    .values_mut()
                    .any(|children| children.remove(&target));
                assert!(
                    removed,
                    "target {target:?} should be present in TreeParentToChildrenCache before moving from {old_parent:?} to {new_parent:?}",
                );
            }
        }
        self.cache.entry(new_parent).or_default().insert(target);
    }
}

impl TreeDiffCalculator {
    pub(crate) fn estimated_bytes(&self) -> usize {
        let mode_bytes = match &self.mode {
            TreeDiffCalculatorMode::Crdt => 0,
            TreeDiffCalculatorMode::Linear(delta)
            | TreeDiffCalculatorMode::ImportGreaterUpdates(delta) => {
                delta.diff.capacity() * std::mem::size_of::<TreeDeltaItem>()
            }
        };
        std::mem::size_of::<Self>().saturating_add(mode_bytes)
    }
}

#[cfg(test)]
mod test {
    use loro_common::{TreeID, ID};

    use crate::{state::TreeParentId, version::Frontiers, HandlerTrait, LoroDoc};

    fn chain_cache(depth: usize) -> super::TreeCacheForDiff {
        use crate::container::tree::tree_op::TreeOp;
        use loro_common::IdFull;
        use std::sync::Arc;

        let mut cache = super::TreeCacheForDiff::default();
        // Seed a valid chain without exercising the ancestor query while building it.
        cache.init_tree_with_shallow_root_version(
            (0..depth)
                .map(|i| super::MoveLamportAndID {
                    id: IdFull::new(1, i as i32, i as u32),
                    op: Arc::new(TreeOp::Create {
                        target: TreeID::new(1, i as i32),
                        parent: (i > 0).then(|| TreeID::new(1, i as i32 - 1)),
                        position: fractional_index::FractionalIndex::default(),
                    }),
                    effected: true,
                })
                .collect(),
        );
        cache
    }

    #[test]
    fn deep_cache_parent_walks_use_constant_stack() {
        // Overflow aborts, so keep this regression in a subprocess.
        const CHILD: &str = "LORO_TREE_CACHE_DEEP_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "diff_calc::tree::test::deep_cache_parent_walks_use_constant_stack",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let cache = chain_cache(16_000);
                let leaf = TreeParentId::Node(TreeID::new(1, 15_999));
                assert!(!cache.is_parent_deleted(leaf));
                assert!(cache.is_ancestor_of(&TreeID::new(1, 0), &leaf));
                assert!(!cache.is_ancestor_of(
                    &TreeID::new(1, 15_999),
                    &TreeParentId::Node(TreeID::new(1, 15_998))
                ));
                assert!(!cache.is_parent_deleted(TreeParentId::Node(TreeID::new(2, 0))));
                assert!(cache.is_parent_deleted(TreeParentId::Deleted));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn cyclic_cache() -> super::TreeCacheForDiff {
        let mut cache = chain_cache(3);
        let ops = cache.tree.get_mut(&TreeID::new(1, 0)).unwrap();
        let mut op = ops.pop_first().unwrap();
        if let crate::container::tree::tree_op::TreeOp::Create { parent, .. } =
            std::sync::Arc::make_mut(&mut op.op)
        {
            *parent = Some(TreeID::new(1, 1));
        }
        ops.insert(op);
        cache.effective_parent.insert(
            TreeID::new(1, 0),
            (TreeParentId::Node(TreeID::new(1, 1)), false),
        );
        cache
    }

    #[test]
    fn cached_effective_parent_and_deleted_match_walks_across_apply_and_take() {
        let mut cache = chain_cache(4);
        let n = |c: i32| TreeID::new(1, c);
        let assert_cache_matches_walk = |cache: &super::TreeCacheForDiff| {
            for &id in cache.tree.keys() {
                let expected_parent = cache.compute_parent_only(id);
                assert_eq!(cache.get_parent_only(id), expected_parent);
                let mut cur = expected_parent;
                let expected_deleted = loop {
                    match cur {
                        TreeParentId::Deleted => break true,
                        TreeParentId::Root | TreeParentId::Unexist => break false,
                        TreeParentId::Node(p) => cur = cache.compute_parent_only(p),
                    }
                };
                assert_eq!(
                    cache.is_parent_deleted(TreeParentId::Node(id)),
                    expected_deleted,
                    "deleted mismatch for {id:?}"
                );
            }
        };
        assert_cache_matches_walk(&cache);

        let delete_op =
            std::sync::Arc::new(crate::container::tree::tree_op::TreeOp::Delete { target: n(1) });
        let delete_id = loro_common::IdFull::new(1, 10, 10);
        assert!(cache.apply(super::MoveLamportAndID {
            id: delete_id,
            op: delete_op.clone(),
            effected: false,
        }));
        assert_cache_matches_walk(&cache);
        assert!(cache.is_parent_deleted(TreeParentId::Node(n(3))));

        assert!(cache.take(delete_id, &delete_op).is_some());
        assert_cache_matches_walk(&cache);
        assert!(!cache.is_parent_deleted(TreeParentId::Node(n(3))));
    }

    #[test]
    #[should_panic(expected = "tree diff cache parent cycle")]
    fn ancestor_query_rejects_corrupt_parent_cycle() {
        cyclic_cache().is_ancestor_of(&TreeID::new(1, 2), &TreeParentId::Node(TreeID::new(1, 0)));
    }

    /// Checking out between two old versions must retreat only what the cache
    /// holds: `max_lamport` bounds every cached op, and stays at the cached
    /// version instead of the end of the history.
    #[test]
    fn retreat_bound_follows_the_cached_version() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree("tree");
        let nodes: Vec<TreeID> = (0..20)
            .map(|_| tree.create(TreeParentId::Root).unwrap())
            .collect();
        doc.commit_then_renew();
        let mut versions = vec![];
        for i in 0..400 {
            let _ = tree.mov(nodes[i % 20], TreeParentId::Node(nodes[(i * 7 + 3) % 20]));
            doc.commit_then_renew();
            versions.push(doc.oplog_frontiers());
        }

        let (v1, v2) = (&versions[10], &versions[20]);
        let lamport_of = |f: &Frontiers| {
            let id: ID = f.as_single().unwrap();
            doc.oplog().lock().dag.get_lamport(&id).unwrap()
        };
        for v in [v1, v2, v1, v2] {
            doc.checkout(v).unwrap();
            let (cached_max, bound) = doc.oplog().lock().with_history_cache(|h| {
                let mark = h.ensure_importing_caches_exist();
                let cache = h.get_tree(&tree.idx(), mark).unwrap().tree().lock();
                let cached_max = cache
                    .tree
                    .values()
                    .flat_map(|ops| ops.iter().map(|op| op.id.lamport))
                    .max()
                    .unwrap();
                (cached_max, cache.max_lamport)
            });
            assert!(cached_max <= bound);
            assert!(bound <= lamport_of(v));
        }
    }
}
