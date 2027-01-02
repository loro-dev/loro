//! This file contains the methods to maintain the parent-child relationship in Loro.
//! The child-parent relationship is established when the child container is created.
//! It won't be changed. So the depth of a container is fixed.
//!
//!

use loro_common::{ContainerID, FxHashMap, LoroError, LoroValue, ID};
use smallvec::SmallVec;

use crate::{
    arena::SharedArena,
    change::Change,
    container::{idx::ContainerIdx, list::list_op::ListOp, map::MapSet, tree::tree_op::TreeOp},
    op::{InnerContent, ListSlice, Op, RawOp, RawOpContent},
    DocState, OpLog,
};

impl OpLog {
    /// Establish the link between the child container and the parent container.
    /// This relationship will never be broken.
    /// It's used at the entry of creating new ops to ensure all the valid containers
    /// in Loro are properly linked.
    pub(super) fn register_container_and_parent_link(&self, change: &Change) {
        let arena = &self.arena;
        register_container_and_parent_link(arena, change);
        link_meta_of_moved_tree_nodes(arena, change);
    }
}

/// Link the metadata of the nodes that only a `Move` brings into a tree.
///
/// Usually a node's `Create` links it. History from before loro-dev/loro#468 can hold a node
/// that has none, see `context/tree-parent-validation.md`.
fn link_meta_of_moved_tree_nodes(arena: &SharedArena, change: &Change) {
    for op in change.ops.iter() {
        let Some(meta) = meta_of_moved_tree_node(op) else {
            continue;
        };
        let meta = arena.register_container(&meta);
        if arena.get_parent(meta).is_none() {
            arena.link_uncreated_meta(meta, op.container);
        }
    }
}

fn meta_of_moved_tree_node(op: &Op) -> Option<ContainerID> {
    let InnerContent::Tree(tree_op) = &op.content else {
        return None;
    };
    match tree_op.as_ref() {
        TreeOp::Move { target, .. } => Some(target.associated_meta_container()),
        TreeOp::Create { .. } | TreeOp::Delete { .. } => None,
    }
}

pub(super) fn register_container_and_parent_link(arena: &SharedArena, change: &Change) {
    for op in change.ops.iter() {
        op.content.visit_created_children(&mut |c| {
            let idx = arena.register_container(c);
            arena.set_parent(idx, Some(op.container));
        });
    }
}

/// Walk incoming, applied and pending links. Only applied links may be cached.
/// Only `insert_new_change_inner` links incoming children in the live arena.
pub(super) fn validate_parent_links_no_cycle(
    oplog: &OpLog,
    changes: &[Change],
) -> Result<(), LoroError> {
    let arena = &oplog.arena;
    // The op targets have indices, but a child may only acquire one later,
    // when a cold ancestor is resolved. Match by id without registering leaves.
    let mut new_edges: FxHashMap<ContainerID, ContainerIdx> = FxHashMap::default();
    // These only apply to a child that nothing else gives a parent.
    let mut moved_metas: FxHashMap<ContainerID, ContainerIdx> = FxHashMap::default();
    for change in changes {
        for op in change.ops.iter() {
            let parent = op.container;
            op.content.visit_created_children(&mut |c| {
                // A top-level root has no outgoing edge. A mergeable root does.
                if !arena.is_top_level_root(parent) {
                    new_edges.insert(c.clone(), parent);
                }
            });
            if let Some(meta) = meta_of_moved_tree_node(op) {
                if !arena.is_top_level_root(parent) {
                    moved_metas.insert(meta, parent);
                }
            }
        }
    }
    if new_edges.is_empty() && moved_metas.is_empty() {
        return Ok(());
    }

    // Appending to a deep, fully linked chain should not walk the whole
    // chain again. Every ancestor of a node with cached depth has a depth
    // too. Only skip the walk if no incoming edge can change such a path. A parked change can
    // too: it can create a container that a tree `Move` linked, under another parent.
    let parents = || new_edges.values().chain(moved_metas.values()).copied();
    if oplog.pending_changes.is_empty()
        && parents().all(|p| arena.cached_depth(p).is_some())
        && new_edges.keys().all(|id| {
            arena
                .id_to_idx(id)
                .and_then(|c| arena.cached_depth(c))
                .is_none()
        })
    {
        return Ok(());
    }

    // 1 = on current path, 2 = verified acyclic. Every new cycle passes
    // through the parent of an incoming edge, even for a cold child.
    let mut state: FxHashMap<ContainerIdx, u8> = FxHashMap::default();
    let mut path: Vec<ContainerIdx> = Vec::new();
    for start in parents() {
        if state.get(&start) == Some(&2) {
            continue;
        }
        path.clear();
        let mut cur = start;
        loop {
            match state.get(&cur) {
                Some(&2) => break,
                Some(&1) => {
                    let msg = match arena.idx_to_id(cur) {
                        Some(id) => format!("container parent links of {id} form a cycle"),
                        None => "container parent links form a cycle".to_string(),
                    };
                    return Err(LoroError::DecodeError(msg.into_boxed_str()));
                }
                _ => {
                    state.insert(cur, 1);
                    path.push(cur);
                    match preflight_parent(oplog, &new_edges, &moved_metas, cur)? {
                        Some(p) => cur = p,
                        None => break,
                    }
                }
            }
        }
        for node in path.drain(..) {
            state.insert(node, 2);
        }
    }
    Ok(())
}

fn preflight_parent(
    oplog: &OpLog,
    incoming: &FxHashMap<ContainerID, ContainerIdx>,
    moved_metas: &FxHashMap<ContainerID, ContainerIdx>,
    child: ContainerIdx,
) -> Result<Option<ContainerIdx>, LoroError> {
    let arena = &oplog.arena;
    let id = arena.idx_to_id(child).unwrap();
    if let Some(&parent) = incoming.get(&id) {
        return Ok(Some(parent));
    }
    let mut applied = true;
    if let ContainerID::Normal { peer, counter, .. } = id {
        applied = oplog.vv().includes_id(ID::new(peer, counter));
        if !applied {
            // Before the registered parent, which can come from a tree `Move`.
            if let Some(parent) = oplog.pending_changes.parent_of(&id) {
                return Ok(Some(parent));
            }
        }
    }
    if let Some(parent) = arena.get_registered_parent(child) {
        return Ok(parent);
    }
    if !applied {
        // Do not look up unapplied creations in the stores or publish them.
        return Ok(moved_metas.get(&id).copied());
    }

    // Snapshot and fork history can be cold. get_parent consults the state
    // KV and then the creator's block, with no arena lock held. A failed
    // block read looks like a missing parent to infallible callers.
    let parent = arena.get_parent(child);
    oplog.check_history_parsable()?;
    Ok(parent.or_else(|| moved_metas.get(&id).copied()))
}

/// A transaction registers the parent of every container its ops create when it applies them
/// ([`DocState::set_container_parent_by_raw_op`]), before the change is committed. Until then
/// the op log cannot tell the parent, so a container a local op path forgot to link reads as
/// deleted instead of failing (see `SharedArena::get_parent`). Check it on commit.
#[cfg(debug_assertions)]
pub(super) fn assert_local_parent_links_registered(arena: &SharedArena, change: &Change) {
    for op in change.ops.iter() {
        op.content.visit_created_children(&mut |c| {
            let parent = arena
                .id_to_idx(c)
                .and_then(|idx| arena.get_registered_parent(idx));
            assert_eq!(
                parent,
                Some(Some(op.container)),
                "InternalError: local op {} created {c} without registering its parent",
                loro_common::ID::new(change.id.peer, op.counter)
            );
        });
    }
}

impl DocState {
    /// This is used in txn to short cut the process of applying an op to the state.
    /// So the op here has not been registered on the oplog yet.
    pub(super) fn set_container_parent_by_raw_op(&self, raw_op: &RawOp) {
        let container = raw_op.container;
        match &raw_op.content {
            RawOpContent::List(op) => {
                if let ListOp::Insert {
                    slice: ListSlice::RawData(list),
                    ..
                } = op
                {
                    let list = match list {
                        std::borrow::Cow::Borrowed(list) => list.iter(),
                        std::borrow::Cow::Owned(list) => list.iter(),
                    };
                    for value in list {
                        if let LoroValue::Container(c) = value {
                            let idx = self.arena.register_container(c);
                            self.arena.set_parent(idx, Some(container));
                        }
                    }
                }
                if let ListOp::Set {
                    elem_id: _,
                    value: LoroValue::Container(c),
                } = op
                {
                    let idx = self.arena.register_container(c);
                    self.arena.set_parent(idx, Some(container));
                }
            }
            RawOpContent::Map(MapSet { key: _, value }) => {
                if let Some(LoroValue::Container(c)) = value {
                    let idx = self.arena.register_container(c);
                    self.arena.set_parent(idx, Some(container));
                }
            }
            RawOpContent::Tree(tree) => {
                let target = tree.target();
                // create associated metadata container
                // TODO: maybe we could create map container only when setting metadata
                let container_id = target.associated_meta_container();
                let child_idx = self.arena.register_container(&container_id);
                self.arena.set_parent(child_idx, Some(container));
            }
            #[cfg(feature = "counter")]
            RawOpContent::Counter(_) => {}
            RawOpContent::Unknown { .. } => {}
        }
    }

    /// Create store entries for the containers this local op brings alive.
    ///
    /// Full snapshot export no longer walks the alive-container graph, so "every referenced
    /// container has a store entry" must hold by construction: an empty child inserted via
    /// `insert_container` would otherwise only exist inside its parent's value and be skipped
    /// by `flush`.
    ///
    /// Mergeable markers are deliberately NOT handled here: an ensured-but-empty mergeable
    /// child has no independent existence — the parent map's marker is its single source of
    /// truth, and materializing a store entry for it would keep `has_container` true after the
    /// marker is removed (see `loro_get_container_for_deleted_mergeable_children`).
    pub(super) fn ensure_containers_created_by_op(&mut self, op: &Op) {
        let mut to_ensure: SmallVec<[ContainerID; 2]> = SmallVec::new();
        op.content
            .visit_created_children(&mut |c| to_ensure.push(c.clone()));

        for id in to_ensure {
            self.ensure_container(&id);
        }
    }
}

#[cfg(test)]
mod test {
    use loro_common::ID;

    use crate::{arena::SharedArena, LoroDoc, TreeParentId};

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "without registering its parent")]
    fn a_local_op_must_link_the_containers_it_creates() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        doc.get_tree("tree").create(TreeParentId::Root).unwrap();
        doc.commit_then_renew();
        let change = doc.oplog().lock().get_change_at(ID::new(1, 0)).unwrap();
        // An arena that the transaction did not register the node's meta in.
        super::assert_local_parent_links_registered(&SharedArena::new(), &change);
    }
}
