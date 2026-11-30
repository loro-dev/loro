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

use loro_common::{ContainerID, ContainerType, PeerID, TreeID};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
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

/// The [`Role`]s of a recorded inverse's tree items, by tree. One pointer when
/// there are none, as in most commits.
#[derive(Debug, Clone, Default)]
pub(crate) struct Marks(Option<Box<Roles>>);

#[derive(Debug, Clone, Default)]
struct Roles {
    revive: Vec<(ContainerID, TreeID)>,
    retire: Vec<(ContainerID, TreeID)>,
}

impl Marks {
    pub(crate) fn push(&mut self, tree: ContainerID, role: Role) {
        let roles = self.0.get_or_insert_with(Default::default);
        match role {
            Role::Revive(node) => roles.revive.push((tree, node)),
            Role::Retire(node) => roles.retire.push((tree, node)),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        let Some(other) = &other.0 else {
            return;
        };
        let roles = self.0.get_or_insert_with(Default::default);
        roles.revive.extend(other.revive.iter().cloned());
        roles.retire.extend(other.retire.iter().cloned());
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |roles| {
            std::mem::size_of::<Roles>()
                + (roles.revive.capacity() + roles.retire.capacity())
                    * std::mem::size_of::<(ContainerID, TreeID)>()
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
        let mut revive: FxHashMap<&ContainerID, FxHashSet<TreeID>> = FxHashMap::default();
        for (tree, node) in &roles.revive {
            revive.entry(tree).or_default().insert(*node);
        }
        // Where each node ends after the inverse, for the trees it brings
        // nodes back to or deletes them from again.
        let mut moves: Moves = FxHashMap::default();
        for (tree_id, _) in roles.revive.iter().chain(roles.retire.iter()) {
            if moves.contains_key(tree_id) {
                continue;
            }
            let Some(Diff::Tree(items)) = diff.cid_to_events.get(tree_id) else {
                return false;
            };
            let ends = moves.entry(tree_id.clone()).or_default();
            for item in items.iter() {
                let parent = match &item.action {
                    TreeExternalDiff::Create { parent, .. }
                    | TreeExternalDiff::Move { parent, .. } => *parent,
                    TreeExternalDiff::Delete { .. } => TreeParentId::Deleted,
                };
                ends.insert(item.target, parent);
            }
        }

        let hidden: Vec<ContainerID> = diff
            .cid_to_events
            .keys()
            .filter(|cid| !moves.contains_key(*cid) && ends_hidden(state, cid, &moves))
            .cloned()
            .collect();
        if !hidden.is_empty() {
            for cid in &hidden {
                diff.cid_to_events.remove(cid);
            }
            diff.order
                .retain(|cid| diff.cid_to_events.contains_key(cid));
        }
        // A movable list's identity plan is applied before the tree items, and
        // the other kinds have their own rules for what a checkout reports:
        // they are only recorded where they are visible on both sides.
        if movable
            .iter()
            .any(|cid| ends_hidden(state, cid, &moves) || !state.get_reachable(cid))
        {
            return false;
        }
        for (cid, d) in diff.cid_to_events.iter() {
            if moves.contains_key(cid) || matches!(d, Diff::Map(_) | Diff::Text(_) | Diff::List(_))
            {
                continue;
            }
            if !state.get_reachable(cid) {
                return false;
            }
        }

        if !expand {
            return true;
        }
        for (tree_id, revive) in revive.iter() {
            let Some(idx) = state.arena.id_to_idx(tree_id) else {
                return false;
            };
            let Some(Diff::Tree(items)) = diff.cid_to_events.get_mut(*tree_id) else {
                return false;
            };
            let Some(tree) = state.container_state_mut(idx).as_tree_state() else {
                return false;
            };
            let mut expanded = Vec::with_capacity(items.len());
            for item in items.drain(..) {
                let target = item.target;
                let revived = revive.contains(&target)
                    && matches!(item.action, TreeExternalDiff::Create { .. });
                expanded.push(item);
                if revived {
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
    let remapped = |mut id: ContainerID| {
        while let Some(next) = container_remap.get(&id) {
            id = next.clone();
        }
        id
    };
    let mut emptied = Vec::new();
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Tree(items) = d else {
            continue;
        };
        if !items.iter().any(is_delete) {
            continue;
        }
        let Some(tree) = tree_state(&mut state, &remapped(cid.clone())) else {
            continue;
        };
        // Only a node's first item sees the state as it is now.
        let mut seen = FxHashSet::default();
        items.diff.retain(|item| {
            if !seen.insert(item.target) || !is_delete(item) {
                return true;
            }
            let node = match remapped(item.target.associated_meta_container()) {
                ContainerID::Normal { peer, counter, .. } => TreeID::new(peer, counter),
                ContainerID::Root { .. } => item.target,
            };
            tree.get_last_move_id(&node)
                .is_none_or(|winner| winner.peer == peer)
        });
        if items.is_empty() {
            emptied.push(cid.clone());
        }
    }
    if !emptied.is_empty() {
        for cid in &emptied {
            diff.cid_to_events.remove(cid);
        }
        diff.order
            .retain(|cid| diff.cid_to_events.contains_key(cid));
    }
}

fn is_delete(item: &crate::delta::TreeDiffItem) -> bool {
    matches!(item.action, TreeExternalDiff::Delete { .. })
}

fn tree_state<'a>(state: &'a mut DocState, tree: &ContainerID) -> Option<&'a TreeState> {
    let idx = state.arena.id_to_idx(tree)?;
    state
        .container_state_mut(idx)
        .as_tree_state()
        .map(|tree| &**tree)
}

/// Where the nodes of each tree end after an inverse's tree items.
type Moves = FxHashMap<ContainerID, FxHashMap<TreeID, TreeParentId>>;

/// Whether `node` is deleted, directly or below a deleted node, once the nodes
/// in `ends` are where the inverse puts them.
fn ends_deleted(tree: &TreeState, ends: &FxHashMap<TreeID, TreeParentId>, node: TreeID) -> bool {
    let mut node = node;
    // Bounded like `TreeState::is_node_deleted`, against a cycle.
    let mut remaining = tree.node_count() + ends.len();
    loop {
        let parent = match ends.get(&node) {
            Some(parent) => Some(*parent),
            None => tree.parent(&node),
        };
        match parent {
            Some(TreeParentId::Root) => return false,
            Some(TreeParentId::Node(parent)) => node = parent,
            Some(TreeParentId::Deleted | TreeParentId::Unexist) | None => return true,
        }
        if remaining == 0 {
            return true;
        }
        remaining -= 1;
    }
}

/// Whether `cid` ends below a deleted node of one of the trees in `moves`: in
/// the metadata of such a node, at any depth.
fn ends_hidden(state: &mut DocState, cid: &ContainerID, moves: &Moves) -> bool {
    let Some(mut idx) = state.arena.id_to_idx(cid) else {
        return false;
    };
    while let Some(parent) = state.arena.get_parent(idx) {
        if parent.get_type() == ContainerType::Tree && idx.get_type() == ContainerType::Map {
            let tree_id = state.arena.idx_to_id(parent).unwrap();
            if let (Some(ends), Some(ContainerID::Normal { peer, counter, .. })) =
                (moves.get(&tree_id), state.arena.idx_to_id(idx))
            {
                let node = TreeID::new(peer, counter);
                match state.container_state_mut(parent).as_tree_state() {
                    Some(tree) if !ends_deleted(tree, ends, node) => {}
                    _ => return true,
                }
            }
        }
        idx = parent;
    }
    false
}
