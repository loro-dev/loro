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
//!
//! How a tree follows the undo invariant (context/undo-log.md, "Which ops an
//! undo may revert"; the check is `ownership::keep_owned_tree_positions`): the
//! target is a node's position, and its winner is the node's last effective
//! move, which a deletion is too. A step's `Delete`, `Create` and `Move`
//! items for a node are applied only while that winner is this peer's own
//! effective op. So an undo or redo does not move a node from where another
//! peer put it, does not delete a node another peer moved since, and does not
//! revives a node another peer deleted. A move that puts a node back is
//! recorded as restoring the op that had placed it there ([`Note::placed_by`]),
//! so that place stays its writer's. Another peer's concurrent move that lost
//! to an undone move is not replayed: the node goes back to its place at the
//! step's deps.

use loro_common::{ContainerID, ContainerType, IdLp, TreeID};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    container::idx::ContainerIdx,
    delta::TreeExternalDiff,
    event::Diff,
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

/// What recording a tree op notes besides its inverse item.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Note {
    pub(crate) role: Option<Role>,
    /// The item's node, and for an item that puts it back where it was the
    /// op that had placed it there (the node's winning move before the op):
    /// the undo's move restores that op's placement (context/undo-log.md,
    /// "Provenance on restore"). `None` inside for an item that deletes the
    /// node: it was not there before the op.
    pub(crate) placed_by: Option<(TreeID, Option<IdLp>)>,
}

#[derive(Debug, Clone, Default)]
struct MarksInner {
    roles: Vec<(ContainerID, Role)>,
    /// In op order, oldest first.
    placed_by: Vec<(ContainerID, TreeID, Option<IdLp>)>,
}

/// The [`Note`]s of a recorded inverse's tree items, with their trees. One
/// pointer when there are none, as in most commits: a commit's record is kept
/// for every undo step and counted in the undo byte budget.
#[derive(Debug, Clone, Default)]
pub(crate) struct Marks(Option<Box<MarksInner>>);

/// Per tree and node an inverse puts back: the op that placed the node at the
/// step's deps.
pub(crate) type Placements = FxHashMap<(ContainerID, TreeID), IdLp>;

impl Marks {
    pub(crate) fn push(&mut self, tree: ContainerID, note: Note) {
        if note.role.is_none() && note.placed_by.is_none() {
            return;
        }
        let inner = self.0.get_or_insert_with(Default::default);
        if let Some((node, by)) = note.placed_by {
            inner.placed_by.push((tree.clone(), node, by));
        }
        if let Some(role) = note.role {
            inner.roles.push((tree, role));
        }
    }

    /// No item moves a deleted node back or deletes it again: nothing for
    /// [`Self::resolve`] to fit.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(|m| m.roles.is_empty())
    }

    /// Adds the marks of `other`, a later commit.
    pub(crate) fn extend(&mut self, other: &Self) {
        if let Some(other) = &other.0 {
            let inner = self.0.get_or_insert_with(Default::default);
            inner.roles.extend(other.roles.iter().cloned());
            inner.placed_by.extend(other.placed_by.iter().cloned());
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |m| {
            std::mem::size_of::<MarksInner>()
                + m.roles.capacity() * std::mem::size_of::<(ContainerID, Role)>()
                + m.placed_by.capacity()
                    * std::mem::size_of::<(ContainerID, TreeID, Option<IdLp>)>()
        })
    }

    /// The op that placed each node before the span's first op on it: what
    /// the inverse's last item for the node restores. Nodes that were not
    /// there before the span (it created them, or brought them back) have
    /// none.
    pub(crate) fn placements(&self) -> Placements {
        let mut first: FxHashMap<(&ContainerID, TreeID), Option<IdLp>> = FxHashMap::default();
        for (tree, node, by) in self.0.iter().flat_map(|m| m.placed_by.iter()) {
            first.entry((tree, *node)).or_insert(*by);
        }
        first
            .into_iter()
            .filter_map(|((tree, node), by)| Some(((tree.clone(), node), by?)))
            .collect()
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
        let Some(roles) = self.0.as_ref().map(|m| &m.roles).filter(|r| !r.is_empty()) else {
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
        Some(idx) => state.is_deleted_uncached(idx),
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
