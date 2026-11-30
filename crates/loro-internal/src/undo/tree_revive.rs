//! Undo of tree deletions from recorded inverses, without a checkout
//! (context/undo-tree-revive.md).
//!
//! A deleted node keeps its id, its metadata and its children in the state, so
//! the inverse of a deletion is recorded as one `Create` at the node's place
//! ([`Role::Revive`]) and nothing of the subtree is copied. Undo moves the node
//! back as it is. The move that brings a node back is recorded as a `Delete`
//! again ([`Role::Retire`]), so its redo needs no checkout either.
//!
//! A checkout reports the same step as a `Create` for every node of the
//! subtree and the full state of every container below them. [`Marks::resolve`]
//! builds that form from the state when the recorded inverse is verified, and
//! rejects the few shapes whose checkout form is not modelled.

use loro_common::{ContainerID, ContainerType, HasId, HasIdSpan, IdSpan, Lamport, TreeID};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    container::idx::ContainerIdx,
    delta::{ResolvedMapValue, TreeExternalDiff},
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

/// A step's ops: its id span, and its lamports (a peer's lamports grow with
/// its counters).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Step {
    span: IdSpan,
    start: Lamport,
    end: Lamport,
}

impl Step {
    pub(crate) fn new(doc: &LoroDoc, span: IdSpan) -> Option<Self> {
        let oplog = doc.oplog().lock();
        Some(Self {
            span,
            start: oplog.get_lamport_at(span.id_start())?,
            end: oplog.get_lamport_at(span.id_last())?,
        })
    }

    fn wrote(&self, idlp: loro_common::IdLp) -> bool {
        idlp.peer == self.span.peer && (self.start..=self.end).contains(&idlp.lamport)
    }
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

    /// The metadata maps of the nodes this inverse moves back. They keep the
    /// state they have, and the inverse's entries for them are changes to it.
    pub(crate) fn kept_metas(&self) -> FxHashSet<ContainerID> {
        self.0
            .iter()
            .flat_map(|roles| roles.revive.iter())
            .map(|(_, node)| node.associated_meta_container())
            .collect()
    }

    /// Fits `diff`, a composed inverse with these marks, to the document's
    /// current state. Returns `false` for a shape whose checkout form is not
    /// modelled here; undo then checks out.
    ///
    /// A checkout retreats the step op by op, so its tree items are the
    /// recorded ones in the same order. What differs is what it leaves out and
    /// adds around them:
    ///
    /// - It reports nothing for a container that ends below a deleted node, so
    ///   those entries are dropped: the edits an undo made inside a subtree
    ///   that its redo deletes again, for example.
    /// - It follows the `Create` of a node that comes back with a `Create` for
    ///   every node below it and the full state of every container below them.
    ///   With `expand` (verification, on the state at the step's last op) those
    ///   are added, with the inverse's own entries for such containers applied
    ///   on top. `false` then also means the two cannot be compared.
    pub(crate) fn resolve(
        &self,
        doc: &LoroDoc,
        diff: &mut DiffBatch,
        movable: &[ContainerID],
        expand: Option<Step>,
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

        let Some(step) = expand else {
            return true;
        };
        // The metadata maps of the nodes a checkout creates, in order.
        let mut created_metas: Vec<ContainerID> = Vec::new();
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
            let ends = &moves[*tree_id];
            let mut expanded = Vec::with_capacity(items.len());
            for item in items.drain(..) {
                let target = item.target;
                let revived = revive.contains(&target)
                    && matches!(item.action, TreeExternalDiff::Create { .. });
                expanded.push(item);
                if revived {
                    let from = expanded.len() - 1;
                    tree.push_subtree_creation(target, &mut expanded);
                    created_metas.extend(
                        expanded[from..]
                            .iter()
                            .filter(|item| !ends_deleted(tree, ends, item.target))
                            .map(|item| item.target.associated_meta_container()),
                    );
                }
            }
            items.diff = expanded;
        }
        expand_full_states(state, diff, created_metas, step)
    }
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

/// Adds the full state of `metas` and of every container below them, as a
/// checkout that creates their nodes reports it: the state at the step's deps.
/// An entry `diff` already has for one of them is a change recorded before the
/// node was deleted; it is applied on top of the state they have now.
fn expand_full_states(
    state: &mut DocState,
    diff: &mut DiffBatch,
    metas: Vec<ContainerID>,
    step: Step,
) -> bool {
    let arena = state.arena.clone();
    let mut stack: Vec<ContainerIdx> = metas
        .iter()
        .rev()
        .map(|id| arena.register_container(id))
        .collect();
    let mut seen = FxHashSet::default();
    let mut inserted: Vec<ContainerID> = Vec::new();
    while let Some(idx) = stack.pop() {
        if !seen.insert(idx) {
            continue;
        }
        let cid = arena.idx_to_id(idx).unwrap();
        // A container the step created does not exist at its deps.
        if super::created_in(&cid, step.span) {
            continue;
        }
        let change = diff.cid_to_events.remove(&cid);
        let mut full = if state.is_container_state_empty(idx) {
            None
        } else {
            Some(state.container_full_diff(idx))
        };
        if let Some(Diff::Map(map)) = &full {
            // A key the step wrote and then set back to its old value has no
            // recorded entry, and the state only has the step's own op for it.
            let unknown = map.updated.iter().any(|(key, value)| {
                step.wrote(value.idlp)
                    && !matches!(&change, Some(Diff::Map(c)) if c.updated.contains_key(key))
            });
            if unknown {
                return false;
            }
        }
        if let Some(change) = change {
            match (&mut full, change) {
                (None, Diff::Map(change)) => {
                    let mut map = change;
                    map.updated.retain(|_, v| !is_unset(v));
                    full = Some(Diff::Map(map));
                }
                (Some(Diff::Map(map)), Diff::Map(change)) => {
                    for (key, value) in change.updated {
                        if is_unset(&value) {
                            map.updated.remove(&key);
                        } else {
                            map.updated.insert(key, value);
                        }
                    }
                }
                (None, change @ (Diff::Text(_) | Diff::List(_))) => full = Some(change),
                (Some(full @ Diff::Text(_)), change @ Diff::Text(_))
                | (Some(full @ Diff::List(_)), change @ Diff::List(_)) => full.compose_ref(&change),
                _ => return false,
            }
        }
        let Some(full) = full else {
            continue;
        };
        if full.is_empty() {
            continue;
        }
        let mut children = Vec::new();
        crate::state::trigger_on_new_container(&full, |c| children.push(c), &arena);
        stack.extend(children.into_iter().rev());
        diff.cid_to_events.insert(cid.clone(), full);
        inserted.push(cid);
    }
    // Parents first, after the tree that creates their nodes.
    let moved: FxHashSet<&ContainerID> = inserted.iter().collect();
    diff.order
        .retain(|cid| !moved.contains(cid) && diff.cid_to_events.contains_key(cid));
    diff.order.extend(inserted);
    true
}

fn is_unset(value: &ResolvedMapValue) -> bool {
    value.value.is_none() && value.idlp == ResolvedMapValue::new_unset().idlp
}
