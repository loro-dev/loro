//! The difference between two versions of a tree, without the history between them.
//!
//! A transition of [`TreeCacheForDiff`] retreats and replays ops one by one, and reporting
//! each step also reports nodes that only existed on the way. Written back as ops
//! (`revert_to`), every such node costs ops, which the next revert steps through as well: the
//! history doubled with each one. See `context/tree-events.md`, "Net diffs".

use fractional_index::FractionalIndex;
use loro_common::{FxHashMap, FxHashSet, IdFull, TreeID};

use super::TreeCacheForDiff;
use crate::{
    delta::{TreeDeltaItem, TreeInternalDiff},
    state::TreeParentId,
};

/// Where a node is, and the op that put it there.
#[derive(Debug, Clone)]
pub(super) struct Placement {
    pub parent: TreeParentId,
    pub position: Option<FractionalIndex>,
    pub id: IdFull,
}

impl Placement {
    fn exists(&self) -> bool {
        !self.parent.is_unexist()
    }
}

struct Changed {
    node: TreeID,
    old: Placement,
    new: Placement,
    was_alive: bool,
    is_alive: bool,
    /// The number of ancestors in the new tree.
    depth: usize,
}

/// The items that lead from the old tree to the one in `cache`. `old` has the old placement
/// of every node an effective op of the transition touched.
///
/// Items are applied one after the other, to a `TreeState` (which derives the events and
/// their indexes) and, through the events, to documents. So at every step:
///
/// - no move makes a cycle: a node is placed after its new ancestors, and those are then in
///   their final place;
/// - the alive part of the state is what the events have described so far.
///
/// A node gets at most one event. The exception is a child of a deleted node that comes back
/// while the child does not: moving the parent back brings the child back, so it needs a
/// `Create` and a `Delete`.
pub(super) fn net_items(
    cache: &TreeCacheForDiff,
    old: FxHashMap<TreeID, Placement>,
) -> Vec<TreeDeltaItem> {
    let was_alive = old_liveness(cache, &old);
    let mut depths = FxHashMap::default();
    let mut changed: Vec<Changed> = old
        .into_iter()
        .filter_map(|(node, old)| {
            let new = cache.placement(node);
            (old.id != new.id).then(|| Changed {
                node,
                was_alive: was_alive[&node],
                is_alive: cache.is_alive(TreeParentId::Node(node)),
                depth: new_depth(cache, node, &mut depths),
                old,
                new,
            })
        })
        .collect();
    // Parents first. Siblings in their order, so that ops written for them in turn keep it
    // even when they share a fractional index.
    loro_common::compact_sort::sort_by(&mut changed, |a, b| {
        let op = |c: &Changed| (c.new.id.lamport, c.new.id.peer);
        (a.depth.cmp(&b.depth))
            .then_with(|| a.new.position.cmp(&b.new.position))
            .then_with(|| op(a).cmp(&op(b)))
            // Nodes that are gone in the new version have no placement there.
            .then_with(|| a.node.cmp(&b.node))
    });
    let changed_nodes: FxHashSet<TreeID> = changed.iter().map(|c| c.node).collect();

    let mut items = Vec::with_capacity(changed.len());
    let mut push = |target, action, id| {
        items.push(TreeDeltaItem {
            target,
            action,
            last_effective_move_op_id: id,
        })
    };
    let deleted = || TreeInternalDiff::MoveInDelete {
        parent: TreeParentId::Deleted,
        position: None,
    };

    // Take the hidden nodes that change out of their hidden parents, which may come back.
    for c in &changed {
        if c.old.exists() && !c.was_alive && !c.old.parent.is_deleted() {
            push(c.node, deleted(), c.old.id);
        }
    }

    // Place the nodes that are alive in the end. None of them dies on the way: everything
    // that dies still is where it was.
    for c in changed.iter().filter(|c| c.is_alive) {
        let parent = c.new.parent;
        let position = c.new.position.clone().unwrap();
        if c.was_alive {
            push(
                c.node,
                TreeInternalDiff::Move { parent, position },
                c.new.id,
            );
            continue;
        }
        push(
            c.node,
            TreeInternalDiff::Create { parent, position },
            c.new.id,
        );
        // The unchanged part of its subtree comes back with it.
        let mut stack = vec![c.node];
        while let Some(parent) = stack.pop() {
            let parent = TreeParentId::Node(parent);
            for (child, position, id) in cache.get_children_with_id(parent) {
                if !changed_nodes.contains(&child) {
                    let position = position.unwrap();
                    push(child, TreeInternalDiff::Create { parent, position }, id);
                    stack.push(child);
                }
            }
        }
    }

    // Delete the roots of the subtrees that die.
    for c in changed.iter().filter(|c| !c.is_alive && c.old.exists()) {
        if !cache.is_alive(c.old.parent) {
            continue;
        }
        if !c.was_alive {
            push(
                c.node,
                TreeInternalDiff::Create {
                    parent: c.old.parent,
                    position: c.old.position.clone().unwrap(),
                },
                c.old.id,
            );
        }
        push(
            c.node,
            TreeInternalDiff::Delete {
                parent: TreeParentId::Deleted,
                position: None,
            },
            c.old.id,
        );
    }

    // Nothing below is visible: the final places of the deleted nodes, then the nodes that
    // the new version does not know.
    for c in changed.iter().filter(|c| !c.is_alive && c.new.exists()) {
        push(
            c.node,
            TreeInternalDiff::MoveInDelete {
                parent: c.new.parent,
                position: c.new.position.clone(),
            },
            c.new.id,
        );
    }
    for c in changed.iter().filter(|c| !c.new.exists()) {
        push(c.node, TreeInternalDiff::UnCreate, c.old.id);
    }

    items
}

impl TreeCacheForDiff {
    pub(super) fn placement(&self, node: TreeID) -> Placement {
        let (parent, position, id) = self.get_parent_with_id(node);
        Placement {
            parent,
            position,
            id,
        }
    }

    fn is_alive(&self, node: TreeParentId) -> bool {
        match node {
            TreeParentId::Root => true,
            TreeParentId::Deleted | TreeParentId::Unexist => false,
            TreeParentId::Node(id) => self
                .effective_parent
                .get(&id)
                .is_some_and(|(_, deleted)| !deleted),
        }
    }
}

/// Which nodes of `old` were alive in the old tree. The other nodes are where they were.
fn old_liveness(
    cache: &TreeCacheForDiff,
    old: &FxHashMap<TreeID, Placement>,
) -> FxHashMap<TreeID, bool> {
    let mut known = FxHashMap::default();
    let mut path = Vec::new();
    for &node in old.keys() {
        let mut at = TreeParentId::Node(node);
        let alive = loop {
            match at {
                TreeParentId::Root => break true,
                TreeParentId::Deleted | TreeParentId::Unexist => break false,
                TreeParentId::Node(id) => {
                    if let Some(&alive) = known.get(&id) {
                        break alive;
                    }
                    path.push(id);
                    at = old
                        .get(&id)
                        .map_or_else(|| cache.get_parent_only(id), |p| p.parent);
                }
            }
        };
        known.extend(path.drain(..).map(|id| (id, alive)));
    }
    known
}

/// The number of ancestors of `node` in the tree of `cache`.
fn new_depth(
    cache: &TreeCacheForDiff,
    node: TreeID,
    known: &mut FxHashMap<TreeID, usize>,
) -> usize {
    let mut path = Vec::new();
    let mut at = TreeParentId::Node(node);
    let mut depth = loop {
        let TreeParentId::Node(id) = at else {
            break 0;
        };
        if let Some(&depth) = known.get(&id) {
            break depth;
        }
        path.push(id);
        at = cache.get_parent_only(id);
    };
    while let Some(id) = path.pop() {
        depth += 1;
        known.insert(id, depth);
    }
    depth
}
