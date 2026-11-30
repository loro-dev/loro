//! Undo of tree deletions from recorded inverses, without a checkout
//! (context/undo-tree-revive.md).
//!
//! A deleted node keeps its id, its metadata and its children in the state, so
//! the inverse of a deletion is recorded as one `Create` at the node's place
//! ([`Role::Revive`]) and nothing of the subtree is copied. Undo moves the node
//! back as it is. The move that brings a node back is recorded as a `Delete`
//! again ([`Role::Retire`]), so its redo needs no checkout either.
//!
//! A checkout reports the same step with a `Create` for every node of the
//! subtree as well, and nothing for containers that end below a deleted node.
//! [`Marks::resolve`] brings the recorded inverse to that form.

use loro_common::{ContainerID, ContainerType, IdLp, PeerID, TreeID};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    container::idx::ContainerIdx,
    delta::{TreeDiffItem, TreeExternalDiff},
    event::Diff,
    loro::resolve_container_remap,
    state::{DocState, TreeParentId, TreeState},
    LoroDoc,
};

use super::DiffBatch;

/// What a recorded tree item does to a node that exists on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// The inverse of a deletion: a `Create` that moves the node back.
    Revive(TreeID),
    /// The inverse of such a move: a `Delete` of the node.
    Retire(TreeID),
}

/// The [`Role`]s of a recorded inverse's tree items, with their trees. One
/// pointer when there are none, as in most commits: a commit's record is kept
/// for every undo step and counted in the undo byte budget.
#[derive(Debug, Clone, Default)]
#[allow(clippy::box_collection)]
pub(crate) struct Marks(Option<Box<Vec<(ContainerID, Role)>>>);

impl Marks {
    pub(crate) fn push(&mut self, tree: ContainerID, role: Role) {
        self.0
            .get_or_insert_with(Default::default)
            .push((tree, role));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        if let Some(other) = &other.0 {
            self.0
                .get_or_insert_with(Default::default)
                .extend(other.iter().cloned());
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |roles| {
            std::mem::size_of::<Vec<(ContainerID, Role)>>()
                + roles.capacity() * std::mem::size_of::<(ContainerID, Role)>()
        })
    }

    /// Fits `diff`, a composed inverse with these marks, to the document's
    /// current state. Returns `false` for a shape whose checkout form is not
    /// modelled here; undo then checks out.
    ///
    /// A checkout retreats the step op by op, so its tree items are the
    /// recorded ones in the same order, and for a node that kept its state it
    /// reports what the step changed in its metadata, as the recorded inverse
    /// does (`DocState::apply_diff`, `record_changes_only`). Two things differ:
    ///
    /// - It reports nothing for a container that ends below a deleted node, so
    ///   those entries are dropped: the edits an undo made inside a subtree
    ///   that its redo deletes again, for example.
    /// - It follows the `Create` of a node that comes back with a `Create` for
    ///   every node below it. With `expand` (verification, on the state at the
    ///   step's last op) those are added. Applying them changes nothing: the
    ///   nodes come back with their ancestor.
    pub(crate) fn resolve(
        &self,
        doc: &LoroDoc,
        diff: &mut DiffBatch,
        movable: &[ContainerID],
        expand: bool,
    ) -> bool {
        let Some(roles) = &self.0 else {
            return true;
        };
        let mut state = doc.app_state().lock();
        let state = &mut *state;
        // Where each node ends after the inverse, for the trees it brings
        // nodes back to or deletes them from again.
        let mut ends = Ends::default();
        for (tree_id, _) in roles.iter() {
            let Some(tree) = state.arena.id_to_idx(tree_id) else {
                return false;
            };
            if ends.moved.contains_key(&tree) {
                continue;
            }
            let Some(Diff::Tree(items)) = diff.cid_to_events.get(tree_id) else {
                return false;
            };
            let moved = ends.moved.entry(tree).or_default();
            for item in items.iter() {
                let parent = match &item.action {
                    TreeExternalDiff::Create { parent, .. }
                    | TreeExternalDiff::Move { parent, .. } => *parent,
                    TreeExternalDiff::Delete { .. } => TreeParentId::Deleted,
                };
                moved.insert(item.target, parent);
            }
        }

        let hidden: Vec<ContainerID> = diff
            .cid_to_events
            .keys()
            .filter(|cid| !ends.is_tree(state, cid) && ends.hides(state, cid))
            .cloned()
            .collect();
        diff.remove_containers(&hidden);
        // A movable list's identity plan is applied before the tree items, and
        // the other kinds have their own rules for what a checkout reports:
        // they are only recorded where they are visible on both sides.
        if movable
            .iter()
            .any(|cid| ends.hides(state, cid) || is_deleted(state, cid))
        {
            return false;
        }
        for (cid, d) in diff.cid_to_events.iter() {
            if ends.is_tree(state, cid) || matches!(d, Diff::Map(_) | Diff::Text(_) | Diff::List(_))
            {
                continue;
            }
            if is_deleted(state, cid) {
                return false;
            }
        }

        if !expand {
            return true;
        }
        let mut revived: FxHashMap<&ContainerID, FxHashSet<TreeID>> = FxHashMap::default();
        for (tree, role) in roles.iter() {
            if let Role::Revive(node) = role {
                revived.entry(tree).or_default().insert(*node);
            }
        }
        for (tree_id, revived) in revived {
            let Some(Diff::Tree(items)) = diff.cid_to_events.get_mut(tree_id) else {
                return false;
            };
            let Some(tree) = tree_state(state, tree_id) else {
                return false;
            };
            let mut expanded = Vec::with_capacity(items.len());
            for item in items.drain(..) {
                let target = item.target;
                let comes_back = revived.contains(&target)
                    && matches!(item.action, TreeExternalDiff::Create { .. });
                expanded.push(item);
                if comes_back {
                    tree.push_subtree_creation(target, &mut expanded);
                }
            }
            items.diff = expanded;
        }
        true
    }
}

/// Drops each `Delete` of a node whose winning move is another peer's: an undo
/// or redo may revert an op only while it is in effect (context/undo-log.md,
/// "Which ops an undo may revert"). A deleted a subtree and undid that; B then
/// moved the node that came back. A's redo is "delete the node again", but the
/// node is where B put it now, so the redo leaves it, and everything below it,
/// alone. This peer's own later moves do not protect a node.
pub(crate) fn keep_own_effective_deletes(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    peer: PeerID,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
) {
    if !diff
        .cid_to_events
        .values()
        .any(|d| matches!(d, Diff::Tree(items) if items.iter().any(is_delete)))
    {
        return;
    }
    let mut state = doc.app_state().lock();
    let mut emptied = Vec::new();
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Tree(items) = d else {
            continue;
        };
        if !items.iter().any(is_delete) {
            continue;
        }
        let (tree_id, _) = resolve_container_remap(cid.clone(), container_remap);
        let Some(tree) = tree_state(&mut state, &tree_id) else {
            continue;
        };
        // Only a node's first item sees the state as it is now.
        let mut seen = FxHashSet::default();
        items.diff.retain(|item| {
            if !seen.insert(item.target) || !is_delete(item) {
                return true;
            }
            let (meta, _) =
                resolve_container_remap(item.target.associated_meta_container(), container_remap);
            let node = TreeID::from_meta_container(&meta).unwrap_or(item.target);
            tree.get_last_move_idlp(&node)
                .is_none_or(|winner| is_own_effective_move(peer, winner))
        });
        if items.is_empty() {
            emptied.push(cid.clone());
        }
    }
    diff.remove_containers(&emptied);
}

/// Whether `winner`, the move that places a node now, is one an undo or redo
/// step of `peer` may revert.
// TODO(loro-dev/loro#1358): take that PR's `StepOps` and `Provenance` instead
// of `peer` and return `provenance.is_own_effective_op(step, winner)`. That
// also follows a move this peer's undo wrote back to the peer whose placement
// it restored.
fn is_own_effective_move(peer: PeerID, winner: IdLp) -> bool {
    winner.peer == peer
}

fn is_delete(item: &TreeDiffItem) -> bool {
    matches!(item.action, TreeExternalDiff::Delete { .. })
}

fn tree_state<'a>(state: &'a mut DocState, tree: &ContainerID) -> Option<&'a TreeState> {
    let idx = state.arena.id_to_idx(tree)?;
    state
        .container_state_mut(idx)
        .as_tree_state()
        .map(|tree| &**tree)
}

/// Whether `cid` is deleted, by the cached check when the container is
/// registered.
fn is_deleted(state: &mut DocState, cid: &ContainerID) -> bool {
    match state.arena.id_to_idx(cid) {
        Some(idx) => state.is_deleted(idx),
        None => !state.get_reachable(cid),
    }
}

/// Where the nodes of each tree end after an inverse's tree items, and which
/// nodes are deleted then.
#[derive(Default)]
struct Ends {
    moved: FxHashMap<ContainerIdx, FxHashMap<TreeID, TreeParentId>>,
    /// Answers of [`Self::deleted`]: several entries of a batch are usually
    /// below the same node.
    deleted: FxHashMap<(ContainerIdx, TreeID), bool>,
}

impl Ends {
    fn is_tree(&self, state: &DocState, cid: &ContainerID) -> bool {
        state
            .arena
            .id_to_idx(cid)
            .is_some_and(|idx| self.moved.contains_key(&idx))
    }

    /// Whether `node` is deleted, directly or below a deleted node, once the
    /// moved nodes are where the inverse puts them.
    fn deleted(&mut self, state: &mut DocState, tree_idx: ContainerIdx, node: TreeID) -> bool {
        if let Some(&known) = self.deleted.get(&(tree_idx, node)) {
            return known;
        }
        let Some(moved) = self.moved.get(&tree_idx) else {
            return false;
        };
        let ans = match state.container_state_mut(tree_idx).as_tree_state() {
            None => true,
            Some(tree) => {
                let mut at = node;
                // Bounded like `TreeState::is_node_deleted`, against a cycle.
                let mut remaining = tree.node_count() + moved.len();
                loop {
                    let parent = match moved.get(&at) {
                        Some(parent) => Some(*parent),
                        None => tree.parent(&at),
                    };
                    match parent {
                        Some(TreeParentId::Root) => break false,
                        Some(TreeParentId::Node(parent)) => at = parent,
                        Some(TreeParentId::Deleted | TreeParentId::Unexist) | None => break true,
                    }
                    if remaining == 0 {
                        break true;
                    }
                    remaining -= 1;
                }
            }
        };
        self.deleted.insert((tree_idx, node), ans);
        ans
    }

    /// Whether `cid` ends below a deleted node of one of the trees: in the
    /// metadata of such a node, at any depth.
    fn hides(&mut self, state: &mut DocState, cid: &ContainerID) -> bool {
        let Some(mut idx) = state.arena.id_to_idx(cid) else {
            return false;
        };
        while let Some(parent) = state.arena.get_parent(idx) {
            if parent.get_type() == ContainerType::Tree
                && idx.get_type() == ContainerType::Map
                && self.moved.contains_key(&parent)
            {
                let node = state
                    .arena
                    .idx_to_id(idx)
                    .and_then(|meta| TreeID::from_meta_container(&meta));
                if node.is_some_and(|node| self.deleted(state, parent, node)) {
                    return true;
                }
            }
            idx = parent;
        }
        false
    }
}
