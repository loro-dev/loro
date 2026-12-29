use std::{collections::VecDeque, sync::Arc};

use fractional_index::FractionalIndex;
use loro_common::FxHashMap;
use loro_common::{
    ContainerID, Counter, IdFull, IdLp, LoroError, LoroResult, LoroTreeError, LoroValue, PeerID,
    TreeID, ID,
};

use crate::{
    container::tree::tree_op::TreeOp,
    delta::{TreeDiffItem, TreeExternalDiff},
    state::{
        FiIfNotConfigured, FractionalIndexGenResult, NodePosition, TreeNode, TreeNodeWithChildren,
        TreeParentId, TreeState,
    },
    txn::{EventHint, Transaction},
    BasicHandler, HandlerTrait, MapHandler,
};

use super::{create_handler, MaybeDetached};

#[derive(Clone)]
pub struct TreeHandler {
    pub(super) inner: MaybeDetached<TreeInner>,
}

#[derive(Clone)]
pub(super) struct TreeInner {
    next_counter: Counter,
    map: FxHashMap<TreeID, MapHandler>,
    parent_links: FxHashMap<TreeID, Option<TreeID>>,
    children_links: FxHashMap<Option<TreeID>, Vec<TreeID>>,
}

impl TreeInner {
    fn new() -> Self {
        TreeInner {
            next_counter: 0,
            map: FxHashMap::default(),
            parent_links: FxHashMap::default(),
            children_links: FxHashMap::default(),
        }
    }

    fn create(&mut self, parent: Option<TreeID>, index: usize) -> TreeID {
        let id = TreeID::new(PeerID::MAX, self.next_counter);
        self.next_counter += 1;
        self.map.insert(id, MapHandler::new_detached());
        self.parent_links.insert(id, parent);
        let children = self.children_links.entry(parent).or_default();
        children.insert(index, id);
        id
    }

    fn mov(&mut self, target: TreeID, new_parent: Option<TreeID>, index: usize) -> LoroResult<()> {
        let old_parent = self
            .parent_links
            .get_mut(&target)
            .ok_or(LoroTreeError::TreeNodeNotExist(target))?;
        let children = self.children_links.get_mut(old_parent).unwrap();
        children.retain(|x| x != &target);
        self.parent_links.insert(target, new_parent);
        let children = self.children_links.entry(new_parent).or_default();
        children.insert(index, target);
        Ok(())
    }

    fn delete(&mut self, id: TreeID) -> LoroResult<()> {
        self.map.remove(&id);
        let parent = self
            .parent_links
            .remove(&id)
            .ok_or(LoroTreeError::TreeNodeNotExist(id))?;
        let children = self.children_links.get_mut(&parent).unwrap();
        children.retain(|x| x != &id);
        self.children_links.remove(&Some(id));
        Ok(())
    }

    fn get_id_by_index(&self, parent: &Option<TreeID>, index: usize) -> Option<TreeID> {
        self.children_links
            .get(parent)
            .and_then(|x| x.get(index).cloned())
    }

    fn get_parent(&self, id: &TreeID) -> Option<Option<TreeID>> {
        self.parent_links.get(id).cloned()
    }

    fn get_children(&self, parent: Option<TreeID>) -> Option<Vec<TreeID>> {
        self.children_links.get(&parent).cloned()
    }

    fn children_num(&self, parent: Option<TreeID>) -> Option<usize> {
        self.children_links.get(&parent).map(|x| x.len())
    }

    fn is_parent(&self, target: &TreeID, parent: &Option<TreeID>) -> bool {
        self.parent_links.get(target) == Some(parent)
    }

    fn get_index_by_tree_id(&self, target: &TreeID) -> Option<usize> {
        self.parent_links
            .get(target)
            .and_then(|parent| self.children_links.get(parent))
            .and_then(|children| children.iter().position(|x| x == target))
    }

    fn bfs_under<P: Clone, E>(
        &self,
        root: Option<TreeID>,
        root_parent: P,
        mut visit: impl FnMut(usize, TreeID, P) -> Result<P, E>,
    ) -> Result<(), E> {
        let mut q = VecDeque::new();
        if let Some(children) = self.children_links.get(&root) {
            q.extend(
                children
                    .iter()
                    .enumerate()
                    .map(|(idx, &id)| (idx, id, root_parent.clone())),
            );
        }

        while let Some((idx, target, parent)) = q.pop_front() {
            let child_parent = visit(idx, target, parent)?;
            if let Some(children) = self.children_links.get(&Some(target)) {
                q.extend(
                    children
                        .iter()
                        .enumerate()
                        .map(|(idx, &child)| (idx, child, child_parent.clone())),
                );
            }
        }
        Ok(())
    }

    fn get_value(&self, deep: bool) -> LoroValue {
        let mut ans = vec![];
        self.bfs_under::<Option<TreeID>, std::convert::Infallible>(
            None,
            None,
            |idx, target, parent| {
                let map = self.map.get(&target).unwrap();
                let mut loro_map_value = FxHashMap::default();
                loro_map_value.insert("id".to_string(), target.to_string().into());
                let parent = parent
                    .map(|p| p.to_string().into())
                    .unwrap_or(LoroValue::Null);
                loro_map_value.insert("parent".to_string(), parent);
                loro_map_value.insert(
                    "meta".to_string(),
                    if deep {
                        map.get_deep_value()
                    } else {
                        String::from("UnResolved").into()
                    },
                );
                loro_map_value.insert("index".to_string(), (idx as i64).into());
                ans.push(loro_map_value);
                Ok(Some(target))
            },
        )
        .unwrap();
        ans.into()
    }

    fn get_nodes_under(&self, root: TreeParentId) -> Vec<TreeNode> {
        let mut ans = vec![];
        self.bfs_under::<_, std::convert::Infallible>(
            root.tree_id(),
            root,
            |index, target, parent| {
                ans.push(TreeNode {
                    id: target,
                    parent,
                    fractional_index: FractionalIndex::default(),
                    index,
                    last_move_op: IdFull {
                        peer: target.peer,
                        lamport: 0,
                        counter: target.counter,
                    },
                });
                Ok(TreeParentId::Node(target))
            },
        )
        .unwrap();
        ans
    }
}

impl HandlerTrait for TreeHandler {
    impl_handler_trait_common!(Tree);

    fn attach(
        &self,
        txn: &mut Transaction,
        parent: &BasicHandler,
        self_id: ContainerID,
    ) -> LoroResult<Self> {
        match &self.inner {
            MaybeDetached::Detached(t) => {
                let mut t = t.lock();
                let inner = create_handler(parent, self_id);
                let tree = inner.into_tree().unwrap();

                t.value
                    .bfs_under(None, TreeParentId::Root, |idx, target, parent| {
                        let real_id = tree.create_with_txn(
                            txn,
                            parent,
                            idx,
                            FiIfNotConfigured::UseJitterZero,
                        )?;
                        let map = t.value.map.get(&target).unwrap();
                        map.attach(
                            txn,
                            tree.inner.try_attached_state()?,
                            real_id.associated_meta_container(),
                        )?;
                        Ok::<_, LoroError>(TreeParentId::Node(real_id))
                    })?;
                t.attached = tree.attached_handler().cloned();
                Ok(tree)
            }
            MaybeDetached::Attached(a) => {
                let new_inner = create_handler(a, self_id);
                let ans = new_inner.into_tree().unwrap();

                let mut pending = self
                    .get_all_hierarchy_nodes_under(TreeParentId::Root)
                    .into_iter()
                    .rev()
                    .map(|node| (TreeParentId::Root, node))
                    .collect::<Vec<_>>();
                while let Some((parent, mut node)) = pending.pop() {
                    let real_id = ans.create_with_txn(
                        txn,
                        parent,
                        node.index,
                        FiIfNotConfigured::UseJitterZero,
                    )?;
                    self.get_meta(node.id)?.attach(
                        txn,
                        ans.inner.try_attached_state()?,
                        real_id.associated_meta_container(),
                    )?;
                    pending.extend(
                        std::mem::take(&mut node.children)
                            .into_iter()
                            .rev()
                            .map(|child| (TreeParentId::Node(real_id), child)),
                    );
                }
                Ok(ans)
            }
        }
    }

    fn get_value(&self) -> LoroValue {
        match &self.inner {
            MaybeDetached::Detached(t) => t.lock().value.get_value(false),
            MaybeDetached::Attached(a) => a.get_value(),
        }
    }

    fn get_deep_value(&self) -> LoroValue {
        match &self.inner {
            MaybeDetached::Detached(t) => t.lock().value.get_value(true),
            MaybeDetached::Attached(a) => a.get_deep_value(),
        }
    }
}

impl_detached_debug!(TreeHandler, "TreeHandler");

fn apply_tree_op(
    inner: &BasicHandler,
    txn: &mut Transaction,
    op: TreeOp,
    target: TreeID,
    action: TreeExternalDiff,
) -> LoroResult<()> {
    txn.apply_local_op(
        inner.container_idx,
        crate::op::RawOpContent::Tree(Arc::new(op)),
        EventHint::tree(TreeDiffItem { target, action }),
        &inner.doc,
    )
}

impl TreeHandler {
    fn with_tree_state<R>(
        &self,
        on_detached: impl FnOnce(&TreeInner) -> R,
        on_attached: impl FnOnce(&TreeState) -> R,
    ) -> R {
        match &self.inner {
            MaybeDetached::Detached(t) => on_detached(&t.lock().value),
            MaybeDetached::Attached(a) => {
                a.with_state(|state| on_attached(state.as_tree_state().unwrap()))
            }
        }
    }

    fn with_tree_state_mut<R>(
        &self,
        on_detached: impl FnOnce() -> R,
        on_attached: impl FnOnce(&mut TreeState) -> R,
    ) -> R {
        match &self.inner {
            MaybeDetached::Detached(_) => on_detached(),
            MaybeDetached::Attached(a) => {
                a.with_state_mut(|state| on_attached(state.as_tree_state_mut().unwrap()))
            }
        }
    }

    fn with_attached_tree_state<R>(&self, f: impl FnOnce(&TreeState) -> R) -> R {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!()
        };
        a.with_state(|state| f(state.as_tree_state().unwrap()))
    }

    /// Create a new container that is detached from the document.
    ///
    /// The edits on a detached container will not be persisted/synced.
    /// To attach the container to the document, please insert it into an attached
    /// container.
    pub fn new_detached() -> Self {
        Self {
            inner: MaybeDetached::new_detached(TreeInner::new()),
        }
    }

    /// Meta maps of a detached tree's nodes; empty when the tree is attached.
    pub(super) fn detached_meta_maps(&self) -> Vec<MapHandler> {
        match &self.inner {
            MaybeDetached::Detached(t) => t.lock().value.map.values().cloned().collect(),
            MaybeDetached::Attached(_) => Vec::new(),
        }
    }

    /// Get the deep value of the tree with its container id, as a
    /// `{ cid, value }` map. Each node in `value` carries the deep value of its
    /// associated meta map under the `meta` field.
    pub fn get_deep_value_with_id(&self) -> LoroResult<LoroValue> {
        self.inner.get_deep_value_with_id()
    }

    pub fn delete(&self, target: TreeID) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |t| t.delete(target),
            |txn| self.delete_with_txn(txn, target),
        )
    }

    /// Deletes every live node, descendants before their parents: once a parent
    /// is deleted, its children no longer have a live index to delete them at.
    pub(crate) fn clear_with_txn(&self, txn: &mut Transaction) -> LoroResult<()> {
        for node in self.get_nodes_under(TreeParentId::Root).into_iter().rev() {
            self.delete_with_txn(txn, node.id)?;
        }
        Ok(())
    }

    pub(crate) fn delete_with_txn(&self, txn: &mut Transaction, target: TreeID) -> LoroResult<()> {
        let inner = self.inner.try_attached_state()?;
        let index = self
            .get_index_by_tree_id(&target)
            .ok_or(LoroTreeError::TreeNodeDeletedOrNotExist(target))?;
        apply_tree_op(
            inner,
            txn,
            TreeOp::Delete { target },
            target,
            TreeExternalDiff::Delete {
                old_parent: self
                    .get_node_parent(&target)
                    .ok_or(LoroTreeError::TreeNodeDeletedOrNotExist(target))?,
                old_index: index,
            },
        )
    }

    fn create_inner(
        &self,
        parent: TreeParentId,
        index: Option<usize>,
        cfg: FiIfNotConfigured,
    ) -> LoroResult<TreeID> {
        if matches!(parent, TreeParentId::Deleted | TreeParentId::Unexist) {
            return Err(LoroTreeError::InvalidParent.into());
        }
        let children_len = self.children_num(&parent).unwrap_or(0);
        let index = match index {
            Some(i) if i > children_len => {
                return Err(LoroTreeError::IndexOutOfBound {
                    len: children_len,
                    index: i,
                }
                .into());
            }
            Some(i) => i,
            None => children_len,
        };
        self.inner.edit_with_txn(
            |t| Ok(t.create(parent.tree_id(), index)),
            |txn| self.create_with_txn(txn, parent, index, cfg),
        )
    }

    pub fn create(&self, parent: TreeParentId) -> LoroResult<TreeID> {
        self.create_inner(parent, None, FiIfNotConfigured::Zero)
    }

    pub fn create_at(&self, parent: TreeParentId, index: usize) -> LoroResult<TreeID> {
        self.create_inner(parent, Some(index), FiIfNotConfigured::Throw)
    }

    fn is_parent_alive(&self, parent: &TreeParentId) -> LoroResult<bool> {
        Ok(match parent.tree_id() {
            Some(p) => !self.is_node_deleted(&p)?,
            None => true,
        })
    }

    fn index_for_position(&self, parent: &TreeParentId, position: &FractionalIndex) -> usize {
        self.get_index_by_fractional_index(
            parent,
            &NodePosition {
                position: position.clone(),
                idlp: self.next_idlp(),
            },
        )
        .unwrap_or(0)
    }

    /// For undo/redo, Specify the TreeID of the created node
    pub(crate) fn create_at_with_target_for_apply_diff(
        &self,
        parent: TreeParentId,
        position: FractionalIndex,
        target: TreeID,
    ) -> LoroResult<bool> {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!();
        };

        if let Some(p) = self.get_node_parent(&target) {
            if p == parent {
                return Ok(false);
                // If parent is deleted, we need to create the node, so this op from move_apply_diff
            }
            match p {
                TreeParentId::Node(p) => {
                    if !self.is_node_unexist(&target) && !self.is_node_deleted(&p)? {
                        return self.move_at_with_target_for_apply_diff(parent, position, target);
                    }
                }
                TreeParentId::Root => {
                    return self.move_at_with_target_for_apply_diff(parent, position, target);
                }
                TreeParentId::Deleted | TreeParentId::Unexist => {}
            }
        }

        // A diff made for another version of the doc can name a parent this doc
        // doesn't have: an error, which `apply_diff` rolls back.
        if !self.is_parent_alive(&parent)? {
            return Ok(false);
        }

        let index = self.index_for_position(&parent, &position);
        let children = a.with_txn(|txn| {
            self.create_with_position(a, txn, target, parent, index, position.clone())?;
            Ok(self
                .children(&TreeParentId::Node(target))
                .unwrap_or_default())
        })?;
        for child in children {
            let position = self.get_position_by_tree_id(&child).unwrap();
            self.create_at_with_target_for_apply_diff(TreeParentId::Node(target), position, child)?;
        }
        Ok(true)
    }

    /// For undo/redo, Specify the TreeID of the created node
    /// Brings a deleted node back under `parent` with a move, so undo, redo and
    /// `revert_to` keep the node's id, metadata and children (see
    /// `context/tree-events.md`, "Undo brings deleted nodes back"). The event
    /// is a `Create` for the node and every node below it. Returns `false` and
    /// does nothing when `parent` is deleted.
    pub(crate) fn revive_for_apply_diff(
        &self,
        parent: TreeParentId,
        position: FractionalIndex,
        target: TreeID,
    ) -> LoroResult<bool> {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!();
        };
        if !self.is_parent_alive(&parent)? {
            return Ok(false);
        }
        let index = self.index_for_position(&parent, &position);
        let mut items = vec![TreeDiffItem {
            target,
            action: TreeExternalDiff::Create {
                parent,
                index,
                position: position.clone(),
            },
        }];
        a.with_state(|state| {
            state
                .as_tree_state()
                .unwrap()
                .push_subtree_creation(target, &mut items)
        });
        // The nodes keep their metadata, so the event carries it, as an import's does.
        let metas: Vec<_> = items
            .iter()
            .map(|item| item.target.associated_meta_container())
            .collect();
        let contents = a.with_doc_state(|state| state.full_states_below(metas));
        a.with_txn(|txn| {
            txn.apply_local_op(
                a.container_idx,
                crate::op::RawOpContent::Tree(Arc::new(TreeOp::Move {
                    target,
                    parent: parent.tree_id(),
                    position: position.clone(),
                })),
                EventHint::tree_revive(items, contents),
                &a.doc,
            )
        })?;
        Ok(true)
    }

    pub(crate) fn move_at_with_target_for_apply_diff(
        &self,
        parent: TreeParentId,
        position: FractionalIndex,
        target: TreeID,
    ) -> LoroResult<bool> {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!();
        };

        if let (Some(p), Some(fi)) = (
            self.get_node_parent(&target),
            self.get_position_by_tree_id(&target),
        ) {
            if p == parent && position == fi {
                return Ok(false);
            }
        }

        let old_parent = self.get_node_parent(&target).unwrap();
        let old_index = self.get_index_by_tree_id(&target).unwrap();
        let mut index = self.index_for_position(&parent, &position);
        if old_parent == parent && old_index < index {
            index -= 1;
        }
        if !self.is_parent_alive(&parent)? {
            return Ok(false);
        }

        // A concurrent move may have put the new parent under the target. The
        // move can never succeed then, and failing would make undo retry this
        // item forever, so skip it (see context/undo-atomicity.md).
        let is_cyclic = a.with_state(|state| {
            state
                .as_tree_state()
                .unwrap()
                .is_ancestor_of(&target, &parent)
        });
        if is_cyclic {
            return Ok(false);
        }

        a.with_txn(|txn| {
            self.mov_with_position_inner(
                a,
                txn,
                target,
                parent,
                index,
                position.clone(),
                old_parent,
                old_index,
            )
        })?;
        Ok(true)
    }

    /// Puts `siblings`, which share a parent and a fractional index, in this order.
    ///
    /// The ops that placed them decide it, so a node that was moved back comes after the
    /// others. Those that belong behind it are placed again where they are.
    pub(crate) fn restore_tied_order(&self, siblings: &[TreeID]) -> LoroResult<()> {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!();
        };
        let mut last = None;
        let mut rewrite = false;
        for &target in siblings {
            let placed_by =
                a.with_state(|s| s.as_tree_state().unwrap().get_last_move_idlp(&target));
            rewrite |= placed_by <= last;
            last = placed_by;
            if !rewrite {
                continue;
            }
            let (Some(parent), Some(position), Some(old_index)) = (
                self.get_node_parent(&target),
                self.get_position_by_tree_id(&target),
                self.get_index_by_tree_id(&target),
            ) else {
                return Err(LoroTreeError::TreeNodeDeletedOrNotExist(target).into());
            };
            // It leaves its old place first.
            let index = self.index_for_position(&parent, &position) - 1;
            a.with_txn(|txn| {
                self.mov_with_position(a, txn, target, parent, index, position, old_index)
            })?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_generated_position(
        &self,
        inner: &BasicHandler,
        txn: &mut Transaction,
        target: TreeID,
        parent: TreeParentId,
        index: usize,
        cfg: FiIfNotConfigured,
        rearrange_old_index: Option<usize>,
        first: impl FnOnce(&mut Transaction, TreeID, FractionalIndex) -> LoroResult<()>,
    ) -> LoroResult<()> {
        match self.generate_position_at(&target, &parent, index, cfg) {
            FractionalIndexGenResult::Ok(position) => first(txn, target, position),
            FractionalIndexGenResult::Rearrange(ids) => {
                let mut iter = ids.into_iter().enumerate();
                if let Some((_, (id, position))) = iter.next() {
                    first(txn, id, position)?;
                }
                for (i, (id, position)) in iter {
                    let old_idx = rearrange_old_index.unwrap_or(index + i);
                    self.mov_with_position(inner, txn, id, parent, index + i, position, old_idx)?;
                }
                Ok(())
            }
            FractionalIndexGenResult::NotConfigured => {
                Err(LoroTreeError::FractionalIndexNotEnabled.into())
            }
        }
    }

    pub(crate) fn create_with_txn(
        &self,
        txn: &mut Transaction,
        parent: TreeParentId,
        index: usize,
        cfg: FiIfNotConfigured,
    ) -> LoroResult<TreeID> {
        let inner = self.inner.try_attached_state()?;
        let target = TreeID::from_id(txn.next_id());
        self.apply_generated_position(
            inner,
            txn,
            target,
            parent,
            index,
            cfg,
            None,
            |txn, id, position| self.create_with_position(inner, txn, id, parent, index, position),
        )?;
        Ok(target)
    }

    pub fn mov(&self, target: TreeID, parent: TreeParentId) -> LoroResult<()> {
        let mut index = self.children_num(&parent).unwrap_or(0);
        if self.is_parent(&target, &parent) {
            index -= 1;
        }
        match &self.inner {
            MaybeDetached::Detached(_) => self.move_to(target, parent, index),
            MaybeDetached::Attached(a) => a.with_txn(|txn| {
                self.mov_with_txn(txn, target, parent, index, FiIfNotConfigured::Zero)
            }),
        }
    }

    fn mov_relative(&self, target: TreeID, other: TreeID, after: bool) -> LoroResult<()> {
        let parent = self
            .get_node_parent(&other)
            .ok_or(LoroTreeError::TreeNodeNotExist(other))?;
        let mut index = self
            .get_index_by_tree_id(&other)
            .ok_or(LoroTreeError::TreeNodeDeletedOrNotExist(other))?
            + usize::from(after);
        if self.is_parent(&target, &parent) {
            if let Some(target_index) = self.get_index_by_tree_id(&target) {
                if target_index < index {
                    index -= 1;
                }
            }
        }
        self.move_to(target, parent, index)
    }

    pub fn mov_after(&self, target: TreeID, other: TreeID) -> LoroResult<()> {
        self.mov_relative(target, other, true)
    }

    pub fn mov_before(&self, target: TreeID, other: TreeID) -> LoroResult<()> {
        self.mov_relative(target, other, false)
    }

    pub fn move_to(&self, target: TreeID, parent: TreeParentId, index: usize) -> LoroResult<()> {
        self.inner.edit_with_txn(
            |t| t.mov(target, parent.tree_id(), index),
            |txn| self.mov_with_txn(txn, target, parent, index, FiIfNotConfigured::Throw),
        )
    }

    pub(crate) fn mov_with_txn(
        &self,
        txn: &mut Transaction,
        target: TreeID,
        parent: TreeParentId,
        index: usize,
        cfg: FiIfNotConfigured,
    ) -> LoroResult<()> {
        let inner = self.inner.try_attached_state()?;
        let mut children_len = self.children_num(&parent).unwrap_or(0);
        let mut already_in_parent = false;
        // check the input is valid
        if self.is_parent(&target, &parent) {
            // If the position after moving is same as the current position , do nothing
            if let Some(current_index) = self.get_index_by_tree_id(&target) {
                if current_index == index {
                    return Ok(());
                }
                // move out first, we cannot delete the position here
                // If throw error, the tree will be in a inconsistent state
                children_len -= 1;
                already_in_parent = true;
            }
        };
        if index > children_len {
            return Err(LoroTreeError::IndexOutOfBound {
                len: children_len,
                index,
            }
            .into());
        }
        let Some(old_index) = self.get_index_by_tree_id(&target) else {
            return Err(LoroError::TreeError(
                LoroTreeError::TreeNodeDeletedOrNotExist(target),
            ));
        };

        if already_in_parent {
            self.delete_position(&parent, &target);
        }

        self.apply_generated_position(
            inner,
            txn,
            target,
            parent,
            index,
            cfg,
            Some(old_index),
            |txn, id, position| {
                self.mov_with_position(inner, txn, id, parent, index, position, old_index)
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_with_position(
        &self,
        inner: &BasicHandler,
        txn: &mut Transaction,
        tree_id: TreeID,
        parent: TreeParentId,
        index: usize,
        position: FractionalIndex,
    ) -> LoroResult<()> {
        apply_tree_op(
            inner,
            txn,
            TreeOp::Create {
                target: tree_id,
                parent: parent.tree_id(),
                position: position.clone(),
            },
            tree_id,
            TreeExternalDiff::Create {
                parent,
                index,
                position,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn mov_with_position(
        &self,
        inner: &BasicHandler,
        txn: &mut Transaction,
        target: TreeID,
        parent: TreeParentId,
        index: usize,
        position: FractionalIndex,
        old_index: usize,
    ) -> LoroResult<()> {
        let old_parent = self
            .get_node_parent(&target)
            .ok_or(LoroTreeError::TreeNodeDeletedOrNotExist(target))?;
        self.mov_with_position_inner(
            inner, txn, target, parent, index, position, old_parent, old_index,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn mov_with_position_inner(
        &self,
        inner: &BasicHandler,
        txn: &mut Transaction,
        target: TreeID,
        parent: TreeParentId,
        index: usize,
        position: FractionalIndex,
        old_parent: TreeParentId,
        old_index: usize,
    ) -> LoroResult<()> {
        apply_tree_op(
            inner,
            txn,
            TreeOp::Move {
                target,
                parent: parent.tree_id(),
                position: position.clone(),
            },
            target,
            TreeExternalDiff::Move {
                parent,
                index,
                position,
                old_parent,
                old_index,
            },
        )
    }

    pub fn get_meta(&self, target: TreeID) -> LoroResult<MapHandler> {
        if matches!(&self.inner, MaybeDetached::Attached(_)) && self.is_node_unexist(&target) {
            return Err(LoroTreeError::TreeNodeNotExist(target).into());
        }
        self.get_meta_for_existing_node(target)
    }

    /// Return the metadata [`MapHandler`] for a node known to already exist in this tree
    /// (for example, one returned by [`Self::get_all_hierarchy_nodes_under`]), avoiding a
    /// redundant `DocState` lock to re-verify node existence.
    pub fn get_meta_for_existing_node(&self, target: TreeID) -> LoroResult<MapHandler> {
        match &self.inner {
            MaybeDetached::Detached(d) => {
                let d = d.lock();
                d.value
                    .map
                    .get(&target)
                    .cloned()
                    .ok_or(LoroTreeError::TreeNodeNotExist(target).into())
            }
            MaybeDetached::Attached(a) => {
                let map_container_id = target.associated_meta_container();
                let handler = create_handler(a, map_container_id);
                handler.into_map().map_err(|_| {
                    LoroError::DecodeError(
                        "Tree node's associated meta container is not a map".into(),
                    )
                })
            }
        }
    }

    pub fn is_node_unexist(&self, target: &TreeID) -> bool {
        self.with_tree_state(
            |d| !d.map.contains_key(target),
            |a| a.is_node_unexist(target),
        )
    }

    pub fn is_node_deleted(&self, target: &TreeID) -> LoroResult<bool> {
        self.with_tree_state(
            |d| {
                d.map
                    .get(target)
                    .and(Some(true))
                    .ok_or(LoroTreeError::TreeNodeNotExist(*target).into())
            },
            |a| {
                a.is_node_deleted(target)
                    .ok_or(LoroTreeError::TreeNodeNotExist(*target).into())
            },
        )
    }

    /// Get the parent of the node, if the node does not exist, return None
    pub fn get_node_parent(&self, target: &TreeID) -> Option<TreeParentId> {
        self.with_tree_state(
            |d| d.get_parent(target).map(TreeParentId::from),
            |a| a.parent(target),
        )
    }

    // TODO: iterator
    pub fn children(&self, parent: &TreeParentId) -> Option<Vec<TreeID>> {
        self.with_tree_state(
            |d| d.get_children(parent.tree_id()),
            |a| a.get_children(parent).map(|x| x.collect()),
        )
    }

    pub fn children_num(&self, parent: &TreeParentId) -> Option<usize> {
        self.with_tree_state(
            |d| d.children_num(parent.tree_id()),
            |a| a.children_num(parent),
        )
    }

    /// Check if the node is exist. include deleted node.
    pub fn contains(&self, target: TreeID) -> bool {
        !self.is_node_unexist(&target)
    }

    pub fn get_child_at(&self, parent: &TreeParentId, index: usize) -> Option<TreeID> {
        self.with_tree_state(
            |d| d.get_id_by_index(&parent.tree_id(), index),
            |a| a.get_id_by_index(parent, index),
        )
    }

    pub fn is_parent(&self, target: &TreeID, parent: &TreeParentId) -> bool {
        self.with_tree_state(
            |d| d.is_parent(target, &parent.tree_id()),
            |a| a.is_parent(target, parent),
        )
    }

    /// Get all nodes in the tree, including deleted nodes
    pub fn nodes(&self) -> Vec<TreeID> {
        self.with_tree_state(|d| d.map.keys().cloned().collect(), TreeState::nodes)
    }

    pub fn get_nodes_under(&self, parent: TreeParentId) -> Vec<TreeNode> {
        self.with_tree_state(
            |d| d.get_nodes_under(parent),
            |a| a.get_all_tree_nodes_under(parent),
        )
    }

    pub fn roots(&self) -> Vec<TreeID> {
        self.children(&TreeParentId::Root).unwrap_or_default()
    }

    pub fn get_all_hierarchy_nodes_under(&self, parent: TreeParentId) -> Vec<TreeNodeWithChildren> {
        self.with_attached_tree_state(|a| a.get_all_hierarchy_nodes_under(parent))
    }

    #[allow(non_snake_case)]
    pub fn __internal__next_tree_id(&self) -> TreeID {
        match &self.inner {
            MaybeDetached::Detached(d) => TreeID::new(PeerID::MAX, d.lock().value.next_counter),
            MaybeDetached::Attached(a) => a
                .with_txn(|txn| Ok(TreeID::from_id(txn.next_id())))
                .unwrap(),
        }
    }

    fn generate_position_at(
        &self,
        target: &TreeID,
        parent: &TreeParentId,
        index: usize,
        cfg: FiIfNotConfigured,
    ) -> FractionalIndexGenResult {
        self.with_tree_state_mut(
            || unreachable!(),
            |a| a.generate_position_at(target, parent, index, cfg),
        )
    }

    /// Get the index of the target node in the parent node
    ///
    /// O(logN)
    pub fn get_index_by_tree_id(&self, target: &TreeID) -> Option<usize> {
        self.with_tree_state(
            |d| d.get_index_by_tree_id(target),
            |a| a.get_index_by_tree_id(target),
        )
    }

    pub fn get_position_by_tree_id(&self, target: &TreeID) -> Option<FractionalIndex> {
        self.with_tree_state(
            |d| {
                d.parent_links
                    .contains_key(target)
                    .then(FractionalIndex::default)
            },
            |a| a.get_position(target),
        )
    }

    fn delete_position(&self, parent: &TreeParentId, target: &TreeID) {
        self.with_tree_state_mut(
            || unreachable!(),
            |a| a.try_delete_position_cache(parent, target),
        )
    }

    // use for apply diff
    pub(crate) fn get_index_by_fractional_index(
        &self,
        parent: &TreeParentId,
        node_position: &NodePosition,
    ) -> Option<usize> {
        self.with_attached_tree_state(|a| a.get_index_by_position(parent, node_position))
    }

    pub(crate) fn next_idlp(&self) -> IdLp {
        let MaybeDetached::Attached(a) = &self.inner else {
            unreachable!()
        };
        a.with_txn(|txn| Ok(txn.next_idlp())).unwrap()
    }

    pub fn is_fractional_index_enabled(&self) -> bool {
        self.with_tree_state(|_| true, TreeState::is_fractional_index_enabled)
    }

    /// Set whether to generate fractional index for Tree Position. The LoroDoc is set to use jitter 0 by default.
    ///
    /// The jitter is used to avoid conflicts when multiple users are creating the node at the same position.
    /// value 0 is default, which means no jitter, any value larger than 0 will enable jitter.
    ///
    /// Generally speaking, jitter will affect the growth rate of document size.
    /// [Read more about it](https://www.loro.dev/blog/movable-tree#implementation-and-encoding-size)
    pub fn enable_fractional_index(&self, jitter: u8) {
        // No-op on detached trees
        self.with_tree_state_mut(|| {}, |a| a.enable_generate_fractional_index(jitter));
    }

    /// Disable the fractional index generation for Tree Position when
    /// you don't need the Tree's siblings to be sorted. The fractional index will be always default.
    ///
    /// The LoroDoc is set to disable fractional index by default.
    pub fn disable_fractional_index(&self) {
        // No-op on detached trees
        self.with_tree_state_mut(|| {}, TreeState::disable_generate_fractional_index);
    }

    pub fn is_deleted(&self) -> bool {
        self.inner.is_deleted()
    }

    pub fn is_empty(&self) -> bool {
        self.with_tree_state(|d| d.map.is_empty(), TreeState::is_empty)
    }

    pub fn get_last_move_id(&self, target: &TreeID) -> Option<ID> {
        self.with_tree_state(|_| None, |a| a.get_last_move_id(target))
    }

    pub fn clear(&self) -> LoroResult<()> {
        match &self.inner {
            MaybeDetached::Detached(t) => {
                let mut t = t.lock();
                t.value.map.clear();
                t.value.children_links.clear();
                t.value.parent_links.clear();
                Ok(())
            }
            MaybeDetached::Attached(a) => a.with_txn(|txn| self.clear_with_txn(txn)),
        }
    }
}
