use either::Either;
use enum_as_inner::EnumAsInner;
use fractional_index::FractionalIndex;
use itertools::Itertools;
use loro_common::{
    ContainerID, IdFull, IdLp, LoroError, LoroResult, LoroTreeError, LoroValue, PeerID, TreeID,
    DELETED_TREE_ROOT, ID,
};
use rand::SeedableRng;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::ops::{Deref, DerefMut};
use std::sync::Weak;

use super::{ApplyLocalOpReturn, ContainerState, DiffApplyContext};
use crate::configure::Configure;
use crate::container::idx::ContainerIdx;
use crate::delta::{TreeDiff, TreeDiffItem, TreeExternalDiff};
use crate::diff_calc::DiffMode;
use crate::event::InternalDiff;
use crate::op::Op;
use crate::LoroDocInner;
use crate::{
    container::tree::tree_op::TreeOp,
    delta::TreeInternalDiff,
    event::{Diff, Index},
    op::RawOp,
};

#[derive(Clone, Debug, EnumAsInner)]
pub enum TreeFractionalIndexConfigInner {
    GenerateFractionalIndex {
        jitter: u8,
        rng: Box<rand::rngs::StdRng>,
    },
    MoveDisabled,
}

/// The state of movable tree.
///
/// using flat representation
#[derive(Debug, Clone)]
pub struct TreeState {
    idx: ContainerIdx,
    trees: FxHashMap<TreeID, TreeStateNode>,
    children: TreeChildrenCache,
    fractional_index_config: TreeFractionalIndexConfigInner,
    peer_id: PeerID,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeStateNode {
    pub parent: TreeParentId,
    pub position: Option<FractionalIndex>,
    pub last_move_op: IdFull,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NodePosition {
    pub(crate) position: FractionalIndex,
    // different nodes created by a peer may have the same position
    // when we merge updates that cause cycles.
    // for example [::fuzz::test::test_tree::same_peer_have_same_position()]
    pub(crate) idlp: IdLp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumAsInner, Serialize)]
pub enum TreeParentId {
    Node(TreeID),
    Root,
    Deleted,
    // We use `Unexist` as the old parent of a new node created
    // so we can infer the retreat internal diff is `Uncreate`
    Unexist,
}

impl From<Option<TreeID>> for TreeParentId {
    fn from(id: Option<TreeID>) -> Self {
        match id {
            Some(id) => {
                if TreeID::is_deleted_root(&id) {
                    TreeParentId::Deleted
                } else {
                    TreeParentId::Node(id)
                }
            }
            None => TreeParentId::Root,
        }
    }
}

impl From<TreeID> for TreeParentId {
    fn from(id: TreeID) -> Self {
        if TreeID::is_deleted_root(&id) {
            TreeParentId::Deleted
        } else {
            TreeParentId::Node(id)
        }
    }
}

impl From<&TreeID> for TreeParentId {
    fn from(id: &TreeID) -> Self {
        if TreeID::is_deleted_root(id) {
            TreeParentId::Deleted
        } else {
            TreeParentId::Node(*id)
        }
    }
}

impl TreeParentId {
    pub fn tree_id(&self) -> Option<TreeID> {
        match self {
            TreeParentId::Node(id) => Some(*id),
            TreeParentId::Root => None,
            TreeParentId::Deleted => Some(DELETED_TREE_ROOT),
            TreeParentId::Unexist => unreachable!(),
        }
    }
}

#[derive(Debug, Clone)]
enum NodeChildren {
    Vec(Vec<(NodePosition, TreeID)>),
    BTree(btree::ChildTree),
}

impl Default for NodeChildren {
    fn default() -> Self {
        NodeChildren::Vec(vec![])
    }
}

impl NodeChildren {
    const MAX_SIZE_FOR_ARRAY: usize = 16;
    fn get_index_by_child_id(&self, target: &TreeID) -> Option<usize> {
        match self {
            NodeChildren::Vec(v) => v.iter().position(|(_, id)| id == target),
            NodeChildren::BTree(btree) => btree.id_to_index(target),
        }
    }

    fn get_last_insert_index_by_position(
        &self,
        node_position: &NodePosition,
    ) -> Result<usize, usize> {
        match self {
            NodeChildren::Vec(v) => v.binary_search_by_key(&node_position, |x| &x.0),
            NodeChildren::BTree(btree) => btree.get_index_by_node_position(node_position),
        }
    }

    fn get_node_position_at(&self, pos: usize) -> Option<&NodePosition> {
        match self {
            NodeChildren::Vec(v) => v.get(pos).map(|x| &x.0),
            NodeChildren::BTree(btree) => btree.get_elem_at(pos).map(|x| x.pos.as_ref()),
        }
    }

    fn get_elem_at(&self, pos: usize) -> Option<(&NodePosition, &TreeID)> {
        match self {
            NodeChildren::Vec(v) => v.get(pos).map(|x| (&x.0, &x.1)),
            NodeChildren::BTree(btree) => btree.get_elem_at(pos).map(|x| (x.pos.as_ref(), &x.id)),
        }
    }

    fn generate_fi_at(&self, pos: usize, target: &TreeID) -> FractionalIndexGenResult {
        let mut reset_ids = vec![];
        let mut left = None;
        let mut next_right = None;
        {
            let mut right = None;
            let children_num = self.len();
            if children_num == 0 {
                return FractionalIndexGenResult::Ok(FractionalIndex::default());
            }

            if pos > 0 {
                left = self.get_node_position_at(pos - 1);
            }
            if pos < children_num {
                right = self.get_elem_at(pos);
            }

            let left_fi = left.map(|x| &x.position);
            // if left and right have the same fractional indexes, we need to scan further to
            // find all the ids that need to be reset
            if let Some(left_fi) = left_fi {
                if Some(left_fi) == right.map(|x| &x.0.position) {
                    // TODO: the min length between left and right
                    reset_ids.push(*right.unwrap().1);
                    for i in (pos + 1)..children_num {
                        let this_position =
                            self.get_node_position_at(i).map(|x| &x.position).unwrap();
                        if this_position == left_fi {
                            reset_ids.push(*self.get_elem_at(i).unwrap().1);
                        } else {
                            next_right = Some(this_position.clone());
                            break;
                        }
                    }
                }
            }

            if reset_ids.is_empty() {
                return FractionalIndexGenResult::Ok(
                    FractionalIndex::new(left.map(|x| &x.position), right.map(|x| &x.0.position))
                        .unwrap(),
                );
            }
        }
        let positions = FractionalIndex::generate_n_evenly(
            left.map(|x| &x.position),
            next_right.as_ref(),
            reset_ids.len() + 1,
        )
        .unwrap();
        FractionalIndexGenResult::Rearrange(
            Some(*target)
                .into_iter()
                .chain(reset_ids)
                .zip(positions)
                .collect(),
        )
    }

    fn get_id_at(&self, pos: usize) -> Option<TreeID> {
        match self {
            NodeChildren::Vec(v) => v.get(pos).map(|x| x.1),
            NodeChildren::BTree(btree) => btree.get_elem_at(pos).map(|x| x.id),
        }
    }

    fn delete_child(&mut self, target: &TreeID) {
        match self {
            NodeChildren::Vec(v) => {
                v.retain(|(_, id)| id != target);
            }
            NodeChildren::BTree(v) => {
                v.delete_child(target);
            }
        }
    }

    fn upgrade(&mut self) {
        match self {
            NodeChildren::Vec(v) => {
                let mut btree = btree::ChildTree::new();
                for (pos, id) in v.drain(..) {
                    btree.insert_child(pos, id);
                }

                *self = NodeChildren::BTree(btree);
            }
            NodeChildren::BTree(_) => unreachable!(),
        }
    }

    fn insert_child(&mut self, pos: NodePosition, id: TreeID) {
        match self {
            NodeChildren::Vec(v) => {
                if v.len() >= Self::MAX_SIZE_FOR_ARRAY {
                    self.upgrade();
                    return self.insert_child(pos, id);
                }

                let r = v.binary_search_by(|(target, _)| target.cmp(&pos));
                match r {
                    Ok(_) => unreachable!(),
                    Err(i) => {
                        v.insert(i, (pos, id));
                    }
                }
            }
            NodeChildren::BTree(v) => {
                v.insert_child(pos, id);
            }
        }
    }

    fn push_child_in_order(&mut self, pos: NodePosition, id: TreeID) {
        match self {
            NodeChildren::Vec(v) => {
                if v.len() >= Self::MAX_SIZE_FOR_ARRAY {
                    self.upgrade();
                    return self.push_child_in_order(pos, id);
                }

                if let Some(last) = v.last() {
                    assert!(last.0 < pos);
                }
                v.push((pos, id));
            }
            NodeChildren::BTree(v) => {
                v.push_child_in_order(pos, id);
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            NodeChildren::Vec(v) => v.len(),
            NodeChildren::BTree(v) => v.len(),
        }
    }

    fn has_child(&self, node_position: &NodePosition) -> bool {
        match self {
            NodeChildren::Vec(v) => v
                .binary_search_by(|(target, _)| target.cmp(node_position))
                .is_ok(),
            NodeChildren::BTree(v) => v.has_child(node_position),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&NodePosition, &TreeID)> {
        match self {
            NodeChildren::Vec(v) => Either::Left(v.iter().map(|x| (&x.0, &x.1))),
            NodeChildren::BTree(t) => Either::Right(t.iter()),
        }
    }
}

#[derive(Clone, Default)]
struct TreeChildrenCache(FxHashMap<TreeParentId, NodeChildren>);

mod btree {
    use std::{cmp::Ordering, ops::Range, sync::Arc};

    use generic_btree::{
        rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
        BTree, BTreeTrait, Cursor, FindResult, LeafIndex, LengthFinder, Query, UseLengthFinder,
    };
    use loro_common::TreeID;
    use rustc_hash::FxHashMap;

    use super::NodePosition;

    struct ChildTreeTrait;
    #[derive(Debug, Clone)]
    pub(super) struct ChildTree {
        tree: BTree<ChildTreeTrait>,
        id_to_leaf_index: FxHashMap<TreeID, LeafIndex>,
    }

    impl ChildTree {
        pub(super) fn new() -> Self {
            Self {
                tree: BTree::new(),
                id_to_leaf_index: FxHashMap::default(),
            }
        }

        pub(super) fn insert_child(&mut self, pos: NodePosition, id: TreeID) {
            let (c, _) = self.tree.insert::<KeyQuery>(
                &pos,
                Elem {
                    pos: Arc::new(pos.clone()),
                    id,
                },
            );

            self.id_to_leaf_index.insert(id, c.leaf);
        }

        pub(super) fn push_child_in_order(&mut self, pos: NodePosition, id: TreeID) {
            let c = self.tree.push(Elem {
                pos: Arc::new(pos.clone()),
                id,
            });
            self.id_to_leaf_index.insert(id, c.leaf);
        }

        pub(super) fn delete_child(&mut self, id: &TreeID) {
            if let Some(leaf) = self.id_to_leaf_index.remove(id) {
                self.tree.remove_leaf(Cursor { leaf, offset: 0 });
            }
        }

        pub(super) fn has_child(&self, pos: &NodePosition) -> bool {
            match self.tree.query::<KeyQuery>(pos) {
                Some(r) => r.found,
                None => false,
            }
        }

        pub(super) fn iter(&self) -> impl Iterator<Item = (&NodePosition, &TreeID)> {
            self.tree.iter().map(|x| (&*x.pos, &x.id))
        }

        pub(super) fn len(&self) -> usize {
            self.tree.root_cache().len
        }

        pub(super) fn estimated_heap_bytes(&self) -> usize {
            let tree_len = self.len();
            let leaf_bytes = self.id_to_leaf_index.capacity()
                * (std::mem::size_of::<TreeID>() + std::mem::size_of::<LeafIndex>() + 8);
            let fi_bytes: usize = self
                .tree
                .iter()
                .map(|elem| {
                    std::mem::size_of::<Elem>() + 16 + elem.pos.position.as_bytes().len() + 16
                })
                .sum();
            std::mem::size_of::<Self>()
                .saturating_add(leaf_bytes)
                .saturating_add(fi_bytes.max(tree_len * std::mem::size_of::<Elem>()))
        }

        pub(super) fn shrink_to_fit(&mut self) {
            self.id_to_leaf_index.shrink_to_fit();
        }

        pub(super) fn get_elem_at(&self, pos: usize) -> Option<&Elem> {
            let result = self.tree.query::<LengthFinder>(&pos)?;
            if !result.found {
                return None;
            }
            self.tree.get_elem(result.leaf())
        }

        pub(super) fn id_to_index(&self, id: &TreeID) -> Option<usize> {
            let leaf_index = self.id_to_leaf_index.get(id)?;
            let mut ans = 0;
            self.tree.visit_previous_caches(
                Cursor {
                    leaf: *leaf_index,
                    offset: 0,
                },
                |prev| match prev {
                    generic_btree::PreviousCache::NodeCache(c) => {
                        ans += c.len;
                    }
                    generic_btree::PreviousCache::PrevSiblingElem(_) => {
                        ans += 1;
                    }
                    generic_btree::PreviousCache::ThisElemAndOffset { .. } => {}
                },
            );

            Some(ans)
        }

        pub(super) fn get_index_by_node_position(
            &self,
            node_position: &NodePosition,
        ) -> Result<usize, usize> {
            let Some(res) = self.tree.query::<KeyQuery>(node_position) else {
                return Ok(0);
            };
            let mut ans = 0;
            self.tree
                .visit_previous_caches(res.cursor, |prev| match prev {
                    generic_btree::PreviousCache::NodeCache(c) => {
                        ans += c.len;
                    }
                    generic_btree::PreviousCache::PrevSiblingElem(_) => {
                        ans += 1;
                    }
                    generic_btree::PreviousCache::ThisElemAndOffset { elem: _, offset } => {
                        ans += offset;
                    }
                });
            if res.found {
                Ok(ans)
            } else {
                Err(ans)
            }
        }
    }

    #[derive(Clone, Debug)]
    pub(super) struct Elem {
        pub(super) pos: Arc<NodePosition>,
        pub(super) id: TreeID,
    }

    impl Mergeable for Elem {
        fn can_merge(&self, _rhs: &Self) -> bool {
            false
        }

        fn merge_right(&mut self, _rhs: &Self) {
            unreachable!()
        }

        fn merge_left(&mut self, _left: &Self) {
            unreachable!()
        }
    }

    impl HasLength for Elem {
        fn rle_len(&self) -> usize {
            1
        }
    }

    impl Sliceable for Elem {
        fn _slice(&self, range: std::ops::Range<usize>) -> Self {
            assert!(range.len() == 1);
            self.clone()
        }
    }

    impl CanRemove for Elem {
        fn can_remove(&self) -> bool {
            false
        }
    }

    impl TryInsert for Elem {
        fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self>
        where
            Self: Sized,
        {
            Err(elem)
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct Cache {
        range: Option<Range<Arc<NodePosition>>>,
        len: usize,
    }

    impl BTreeTrait for ChildTreeTrait {
        type Elem = Elem;
        type Cache = Cache;
        type CacheDiff = ();
        const USE_DIFF: bool = false;

        fn calc_cache_internal(
            cache: &mut Self::Cache,
            caches: &[generic_btree::Child<Self>],
        ) -> Self::CacheDiff {
            if caches.is_empty() {
                *cache = Default::default();
                return;
            }

            *cache = Cache {
                range: Some(
                    caches[0].cache.range.as_ref().unwrap().start.clone()
                        ..caches
                            .last()
                            .unwrap()
                            .cache
                            .range
                            .as_ref()
                            .unwrap()
                            .end
                            .clone(),
                ),
                len: caches.iter().map(|x| x.cache.len).sum(),
            };
        }

        fn apply_cache_diff(_cache: &mut Self::Cache, _diff: &Self::CacheDiff) {
            unreachable!()
        }

        fn merge_cache_diff(_diff1: &mut Self::CacheDiff, _diff2: &Self::CacheDiff) {}

        fn get_elem_cache(elem: &Self::Elem) -> Self::Cache {
            Cache {
                range: Some(elem.pos.clone()..elem.pos.clone()),
                len: 1,
            }
        }

        fn new_cache_to_diff(_cache: &Self::Cache) -> Self::CacheDiff {}

        fn sub_cache(_cache_lhs: &Self::Cache, _cache_rhs: &Self::Cache) -> Self::CacheDiff {}
    }

    struct KeyQuery;

    impl Query<ChildTreeTrait> for KeyQuery {
        type QueryArg = NodePosition;

        #[inline(always)]
        fn init(_target: &Self::QueryArg) -> Self {
            KeyQuery
        }

        #[inline]
        fn find_node(
            &mut self,
            target: &Self::QueryArg,
            caches: &[generic_btree::Child<ChildTreeTrait>],
        ) -> FindResult {
            let result = caches.binary_search_by(|x| {
                let range = x.cache.range.as_ref().unwrap();
                if target < &range.start {
                    core::cmp::Ordering::Greater
                } else if target > &range.end {
                    core::cmp::Ordering::Less
                } else {
                    core::cmp::Ordering::Equal
                }
            });

            match result {
                Ok(i) => FindResult::new_found(i, 0),
                Err(i) => FindResult::new_missing(
                    i.min(caches.len() - 1),
                    if i == caches.len() { 1 } else { 0 },
                ),
            }
        }

        #[inline(always)]
        fn confirm_elem(
            &mut self,
            q: &Self::QueryArg,
            elem: &<ChildTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            match q.cmp(&elem.pos) {
                Ordering::Less => (0, false),
                Ordering::Equal => (0, true),
                Ordering::Greater => (1, false),
            }
        }
    }

    impl UseLengthFinder<ChildTreeTrait> for ChildTreeTrait {
        fn get_len(cache: &<ChildTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.len
        }
    }
}

impl Debug for TreeChildrenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "TreeChildrenCache {{")?;
        for (parent, children) in self.0.iter() {
            writeln!(f, "  {:?}:{{", parent)?;
            for (position, id) in children.iter() {
                writeln!(f, "      {:?} -> {:?}", position, id)?;
            }
            writeln!(f, "  }}")?;
        }
        writeln!(f, "}}")
    }
}

impl Deref for TreeChildrenCache {
    type Target = FxHashMap<TreeParentId, NodeChildren>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for TreeChildrenCache {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl NodePosition {
    fn new(position: FractionalIndex, idlp: IdLp) -> Self {
        Self { position, idlp }
    }
}

/// A tree's fractional-index generation setting without its RNG. It is local
/// configuration, not part of the document, so it is carried over by hand when
/// a tree state is replaced (see `DocState::tree_fractional_index_settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FractionalIndexSetting {
    Disabled,
    Jitter(u8),
}

pub(crate) enum FiIfNotConfigured {
    UseJitterZero,
    #[allow(unused)]
    Throw,
    #[allow(unused)]
    Zero,
}

impl TreeState {
    pub fn new(idx: ContainerIdx, peer_id: PeerID) -> Self {
        Self {
            idx,
            trees: FxHashMap::default(),
            children: Default::default(),
            fractional_index_config: TreeFractionalIndexConfigInner::GenerateFractionalIndex {
                jitter: 0,
                // Seed from the peer, as `enable_generate_fractional_index` does, so
                // that enabling jitter later draws different bytes on each peer.
                rng: Box::new(rand::rngs::StdRng::seed_from_u64(peer_id)),
            },
            peer_id,
        }
    }

    pub fn mov(
        &mut self,
        target: TreeID,
        parent: TreeParentId,
        id: IdFull,
        position: Option<FractionalIndex>,
        with_check: bool,
    ) -> Result<(), LoroError> {
        if with_check {
            if let TreeParentId::Node(parent) = parent {
                if !self.trees.contains_key(&parent) {
                    return Err(LoroTreeError::TreeNodeParentNotFound(parent).into());
                }
            }
            if self.is_ancestor_of(&target, &parent) {
                return Err(LoroTreeError::CyclicMoveError.into());
            }
        }
        let old_deleted = self.trees.get(&target).map(|x| x.deleted);
        if let Some(old_parent) = self.trees.get(&target).map(|x| x.parent) {
            // remove old position
            self.try_delete_position_cache(&old_parent, &target);
        }

        let entry = self.children.entry(parent).or_default();
        let node_position = NodePosition::new(position.clone().unwrap_or_default(), id.idlp());
        debug_assert!(!entry.has_child(&node_position));
        entry.insert_child(node_position, target);

        let new_deleted = match parent {
            TreeParentId::Deleted => true,
            TreeParentId::Root => false,
            TreeParentId::Node(p) => self.trees.get(&p).is_some_and(|n| n.deleted),
            TreeParentId::Unexist => false,
        };
        self.trees.insert(
            target,
            TreeStateNode {
                parent,
                position,
                last_move_op: id,
                deleted: new_deleted,
            },
        );
        if old_deleted.is_some_and(|old| old != new_deleted) {
            self.propagate_deleted(TreeParentId::Node(target), new_deleted);
        }

        Ok(())
    }

    fn propagate_deleted(&mut self, root: TreeParentId, deleted: bool) {
        let mut stack = Vec::new();
        if let Some(children) = self.children.get(&root) {
            stack.extend(children.iter().map(|(_, &id)| id));
        }
        while let Some(child) = stack.pop() {
            if let Some(node) = self.trees.get_mut(&child) {
                if node.deleted == deleted {
                    continue;
                }
                node.deleted = deleted;
            }
            if let Some(children) = self.children.get(&TreeParentId::Node(child)) {
                stack.extend(children.iter().map(|(_, &id)| id));
            }
        }
    }

    fn recompute_deleted_flags(&mut self) {
        for node in self.trees.values_mut() {
            node.deleted = false;
        }
        self.propagate_deleted(TreeParentId::Deleted, true);
    }

    fn _init_push_tree_node_in_order(
        &mut self,
        target: TreeID,
        parent: TreeParentId,
        last_move_op: IdFull,
        position: Option<FractionalIndex>,
    ) -> Result<(), LoroError> {
        debug_assert!(!self.trees.contains_key(&target));
        let entry = self.children.entry(parent).or_default();
        let node_position =
            NodePosition::new(position.clone().unwrap_or_default(), last_move_op.idlp());
        debug_assert!(!entry.has_child(&node_position));
        entry.push_child_in_order(node_position, target);
        self.trees.insert(
            target,
            TreeStateNode {
                parent,
                position,
                last_move_op,
                deleted: false,
            },
        );

        Ok(())
    }

    #[inline(never)]
    pub(crate) fn is_ancestor_of(&self, maybe_ancestor: &TreeID, node_id: &TreeParentId) -> bool {
        if !self.trees.contains_key(maybe_ancestor) {
            return false;
        }
        let mut node = *node_id;
        let mut remaining = self.trees.len();
        loop {
            match node {
                TreeParentId::Node(id) => {
                    assert!(remaining > 0, "tree parent cycle");
                    remaining -= 1;
                    if &id == maybe_ancestor {
                        return true;
                    }
                    let parent = self.trees.get(&id).unwrap().parent;
                    assert_ne!(parent, node, "is_ancestor_of loop");
                    node = parent;
                }
                TreeParentId::Deleted | TreeParentId::Root => return false,
                TreeParentId::Unexist => unreachable!(),
            }
        }
    }

    /// Get the parent of the node, if the node does not exist, return None
    pub fn parent(&self, target: &TreeID) -> Option<TreeParentId> {
        self.trees.get(target).map(|x| x.parent)
    }

    /// If the node is unexist, return None. If the node is deleted, return true.
    #[inline]
    pub(crate) fn is_node_deleted(&self, target: &TreeID) -> Option<bool> {
        self.trees.get(target).map(|node| node.deleted)
    }

    /// Every node the tree has, deleted ones included.
    pub(crate) fn node_count(&self) -> usize {
        self.trees.len()
    }

    pub(crate) fn is_node_unexist(&self, target: &TreeID) -> bool {
        !self.trees.contains_key(target)
    }

    // Get all flat tree nodes, excluding deleted nodes.
    pub(crate) fn tree_nodes(&self) -> Vec<TreeNode> {
        self.get_all_tree_nodes_under(TreeParentId::Root)
    }

    // Get all flat deleted nodes: directly deleted ones (parent `Deleted`) and their descendants.
    pub(crate) fn deleted_tree_nodes(&self) -> Vec<TreeNode> {
        self.get_all_tree_nodes_under(TreeParentId::Deleted)
    }

    // Get all flat tree nodes under the parent
    pub(crate) fn get_all_tree_nodes_under(&self, root: TreeParentId) -> Vec<TreeNode> {
        let mut ans = vec![];
        let children = self.children.get(&root);
        let mut q = children
            .map(|x| VecDeque::from_iter(x.iter().enumerate().zip(std::iter::repeat(root))))
            .unwrap_or_default();

        while let Some(((index, (position, &target)), parent)) = q.pop_front() {
            ans.push(TreeNode {
                id: target,
                parent,
                fractional_index: position.position.clone(),
                index,
                last_move_op: self.trees.get(&target).map(|x| x.last_move_op).unwrap(),
            });
            if let Some(children) = self.children.get(&TreeParentId::Node(target)) {
                q.extend(
                    children
                        .iter()
                        .enumerate()
                        .map(|(index, (position, this_target))| {
                            ((index, (position, this_target)), TreeParentId::Node(target))
                        }),
                );
            }
        }
        ans
    }

    pub(crate) fn get_all_hierarchy_nodes_under(
        &self,
        root: TreeParentId,
    ) -> Vec<TreeNodeWithChildren> {
        let mut ans = vec![];
        let mut pending = vec![(root, &mut ans)];
        while let Some((parent, output)) = pending.pop() {
            if let Some(children) = self.children.get(&parent) {
                output.extend(children.iter().enumerate().map(|(index, (position, &id))| {
                    TreeNodeWithChildren {
                        id,
                        parent,
                        fractional_index: position.position.clone(),
                        index,
                        children: Vec::new(),
                    }
                }));
                for node in output.iter_mut().rev() {
                    pending.push((TreeParentId::Node(node.id), &mut node.children));
                }
            }
        }
        ans
    }

    fn bfs_all_alive_nodes_for_fast_snapshot(&self) -> Vec<TreeNode> {
        let mut ans = vec![];
        self._bfs_all_nodes(TreeParentId::Root, &mut ans);
        ans
    }

    fn bfs_all_deleted_nodes_for_fast_snapshot(&self) -> Vec<TreeNode> {
        let mut ans = vec![];
        self._bfs_all_nodes(TreeParentId::Deleted, &mut ans);
        ans
    }

    fn _bfs_all_nodes(&self, root: TreeParentId, ans: &mut Vec<TreeNode>) {
        let mut pending = vec![root];
        while let Some(parent) = pending.pop() {
            let Some(children) = self.children.get(&parent) else {
                continue;
            };
            for (index, (position, target)) in children.iter().enumerate() {
                ans.push(TreeNode {
                    id: *target,
                    parent,
                    fractional_index: position.position.clone(),
                    index,
                    last_move_op: self.trees.get(target).map(|x| x.last_move_op).unwrap(),
                });
            }

            // Preserve the snapshot's existing order: siblings first, followed
            // by each sibling's subtree in sibling order.
            let start = pending.len();
            pending.extend(children.iter().map(|(_, id)| TreeParentId::Node(*id)));
            pending[start..].reverse();
        }
    }

    pub fn nodes(&self) -> Vec<TreeID> {
        self.trees.keys().copied().collect::<Vec<_>>()
    }

    #[cfg(feature = "test_utils")]
    pub fn max_counter(&self) -> i32 {
        self.trees
            .keys()
            .filter(|&k| !self.is_node_deleted(k).unwrap())
            .map(|k| k.counter)
            .max()
            .unwrap_or(0)
    }

    pub fn get_children<'a>(
        &'a self,
        parent: &TreeParentId,
    ) -> Option<impl Iterator<Item = TreeID> + 'a> {
        self.children.get(parent).map(|x| x.iter().map(|x| *x.1))
    }

    pub fn children_num(&self, parent: &TreeParentId) -> Option<usize> {
        self.children.get(parent).map(|x| x.len())
    }

    /// Determine whether the target is the child of the node
    ///
    /// O(1)
    pub fn is_parent(&self, target: &TreeID, parent: &TreeParentId) -> bool {
        self.trees.get(target).is_some_and(|x| x.parent == *parent)
    }

    /// Delete the position cache of the node
    pub(crate) fn try_delete_position_cache(&mut self, parent: &TreeParentId, target: &TreeID) {
        if let Some(x) = self.children.get_mut(parent) {
            x.delete_child(target);
        }
    }

    pub(crate) fn generate_position_at(
        &mut self,
        target: &TreeID,
        parent: &TreeParentId,
        index: usize,
        cfg: FiIfNotConfigured,
    ) -> FractionalIndexGenResult {
        match &mut self.fractional_index_config {
            TreeFractionalIndexConfigInner::GenerateFractionalIndex { jitter, rng } => {
                if *jitter == 0 {
                    self.children
                        .entry(*parent)
                        .or_default()
                        .generate_fi_at(index, target)
                } else {
                    self.children
                        .entry(*parent)
                        .or_default()
                        .generate_fi_at_jitter(index, target, rng.as_mut(), *jitter)
                }
            }
            TreeFractionalIndexConfigInner::MoveDisabled => match cfg {
                FiIfNotConfigured::Throw => FractionalIndexGenResult::NotConfigured,
                FiIfNotConfigured::UseJitterZero => self
                    .children
                    .entry(*parent)
                    .or_default()
                    .generate_fi_at(index, target),
                FiIfNotConfigured::Zero => FractionalIndexGenResult::Ok(FractionalIndex::default()),
            },
        }
    }

    pub(crate) fn is_fractional_index_enabled(&self) -> bool {
        !matches!(
            self.fractional_index_config,
            TreeFractionalIndexConfigInner::MoveDisabled
        )
    }

    pub(crate) fn enable_generate_fractional_index(&mut self, jitter: u8) {
        if let TreeFractionalIndexConfigInner::GenerateFractionalIndex {
            jitter: old_jitter, ..
        } = &mut self.fractional_index_config
        {
            *old_jitter = jitter;
            return;
        }
        self.fractional_index_config = TreeFractionalIndexConfigInner::GenerateFractionalIndex {
            jitter,
            rng: Box::new(rand::rngs::StdRng::seed_from_u64(self.peer_id)),
        };
    }

    pub(crate) fn disable_generate_fractional_index(&mut self) {
        self.fractional_index_config = TreeFractionalIndexConfigInner::MoveDisabled;
    }

    pub(crate) fn fractional_index_setting(&self) -> FractionalIndexSetting {
        match &self.fractional_index_config {
            TreeFractionalIndexConfigInner::GenerateFractionalIndex { jitter, .. } => {
                FractionalIndexSetting::Jitter(*jitter)
            }
            TreeFractionalIndexConfigInner::MoveDisabled => FractionalIndexSetting::Disabled,
        }
    }

    pub(crate) fn set_fractional_index_setting(&mut self, setting: FractionalIndexSetting) {
        match setting {
            FractionalIndexSetting::Disabled => self.disable_generate_fractional_index(),
            FractionalIndexSetting::Jitter(jitter) => self.enable_generate_fractional_index(jitter),
        }
    }

    pub(crate) fn get_position(&self, target: &TreeID) -> Option<FractionalIndex> {
        self.trees.get(target).and_then(|x| x.position.clone())
    }

    pub(crate) fn get_index_by_tree_id(&self, target: &TreeID) -> Option<usize> {
        let parent = self.parent(target)?;
        (!parent.is_deleted())
            .then(|| {
                self.children
                    .get(&parent)
                    .and_then(|x| x.get_index_by_child_id(target))
            })
            .flatten()
    }

    pub(crate) fn get_index_by_position(
        &self,
        parent: &TreeParentId,
        node_position: &NodePosition,
    ) -> Option<usize> {
        self.children.get(parent).map(|c| {
            match c.get_last_insert_index_by_position(node_position) {
                Ok(i) => i,
                Err(i) => i,
            }
        })
    }

    pub(crate) fn get_id_by_index(&self, parent: &TreeParentId, index: usize) -> Option<TreeID> {
        (!parent.is_deleted())
            .then(|| self.children.get(parent).and_then(|x| x.get_id_at(index)))
            .flatten()
    }

    /// Check the consistency between `self.trees` and `self.children`
    ///
    /// It's used for debug and test
    #[allow(unused)]
    pub(crate) fn check_tree_integrity(&self) {
        let mut parent_children_map: FxHashMap<TreeParentId, FxHashSet<TreeID>> =
            FxHashMap::default();
        for (id, node) in self.trees.iter() {
            let parent = node.parent;
            parent_children_map.entry(parent).or_default().insert(*id);
        }

        for (parent, children) in parent_children_map.iter() {
            let cached_children = self.get_children(parent).expect("parent not found");
            let cached_children = cached_children.collect::<FxHashSet<_>>();
            if &cached_children != children {
                panic!(
                    "tree integrity broken: children set of node {:?} is not consistent",
                    parent
                );
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match self.children.get(&TreeParentId::Root) {
            Some(c) => c.len() == 0,
            None => true,
        }
    }

    pub fn get_last_move_id(&self, id: &TreeID) -> Option<ID> {
        self.trees.get(id).map(|x| x.last_move_op.id())
    }

    /// The move that places the node now.
    pub(crate) fn get_last_move_idlp(&self, id: &TreeID) -> Option<IdLp> {
        self.trees.get(id).map(|x| x.last_move_op.idlp())
    }
}

pub(crate) enum FractionalIndexGenResult {
    Ok(FractionalIndex),
    Rearrange(Vec<(TreeID, FractionalIndex)>),
    NotConfigured,
}

impl TreeState {
    /// Applies a raw `Create` or `Move` op (`Linear` and `ImportGreaterUpdates`
    /// modes) and pushes the events that turn the alive tree before it into
    /// the alive tree after it:
    ///
    /// - alive before and after: `Move`, unless nothing visible changed (e.g. a
    ///   `Create` op for a child that the revival of its parent already
    ///   brought back where it is);
    /// - alive before only: `Delete`, which covers the subtree;
    /// - alive after only: `Create` for the node and for every node below it,
    ///   because a node that leaves a deleted subtree brings its subtree back;
    /// - neither: nothing.
    ///
    /// With `with_check`, an op that would create a cycle is skipped, as in
    /// `apply_diff`.
    fn apply_raw_move_and_convert(
        &mut self,
        target: TreeID,
        parent: TreeParentId,
        last_move_op: IdFull,
        position: &FractionalIndex,
        with_check: bool,
        ans: &mut Vec<TreeDiffItem>,
    ) {
        let old = self
            .trees
            .get(&target)
            .map(|node| (node.parent, node.position.as_ref() == Some(position)));
        let old_index = match &old {
            Some(_) if !self.is_node_deleted(&target).unwrap() => {
                Some(self.get_index_by_tree_id(&target).unwrap())
            }
            _ => None,
        };
        let result = self.mov(
            target,
            parent,
            last_move_op,
            Some(position.clone()),
            with_check,
        );
        if with_check {
            if result.is_err() {
                return;
            }
        } else {
            result.unwrap();
        }

        let alive = !self.is_node_deleted(&target).unwrap();
        match (old, old_index) {
            (Some((old_parent, same_position)), Some(old_index)) => {
                if !alive {
                    ans.push(TreeDiffItem {
                        target,
                        action: TreeExternalDiff::Delete {
                            old_parent,
                            old_index,
                        },
                    });
                    return;
                }
                let index = self.get_index_by_tree_id(&target).unwrap();
                if old_parent == parent && old_index == index && same_position {
                    return;
                }
                ans.push(TreeDiffItem {
                    target,
                    action: TreeExternalDiff::Move {
                        parent,
                        index,
                        position: position.clone(),
                        old_parent,
                        old_index,
                    },
                });
            }
            (old, _) => {
                if !alive {
                    return;
                }
                ans.push(TreeDiffItem {
                    target,
                    action: TreeExternalDiff::Create {
                        parent,
                        index: self.get_index_by_tree_id(&target).unwrap(),
                        position: position.clone(),
                    },
                });
                // A node that did not exist has no children yet.
                if old.is_some() {
                    self.push_subtree_creation(target, ans);
                }
            }
        }
    }

    /// Pushes a `Create` for every node below `root`: parents before their
    /// children and siblings in order, so each `index` is valid when the
    /// events are applied in sequence.
    pub(crate) fn push_subtree_creation(&self, root: TreeID, ans: &mut Vec<TreeDiffItem>) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let parent = TreeParentId::Node(node);
            let Some(children) = self.children.get(&parent) else {
                continue;
            };
            for (index, (position, &child)) in children.iter().enumerate() {
                ans.push(TreeDiffItem {
                    target: child,
                    action: TreeExternalDiff::Create {
                        parent,
                        index,
                        position: position.position.clone(),
                    },
                });
                stack.push(child);
            }
        }
    }
}

impl ContainerState for TreeState {
    fn container_idx(&self) -> crate::container::idx::ContainerIdx {
        self.idx
    }

    fn is_state_empty(&self) -> bool {
        self.trees.is_empty()
    }

    // How we apply the diff is coupled with the [DiffMode] we used to calculate the diff.
    // So be careful when you modify this function.
    fn apply_diff_and_convert(
        &mut self,
        diff: crate::event::InternalDiff,
        ctx: DiffApplyContext,
    ) -> Diff {
        let need_check = !matches!(ctx.mode, DiffMode::Checkout | DiffMode::Linear);
        // In `Checkout` mode the items come from `TreeDiffCalculator`, which
        // has already classified them against its cache and follows every
        // `Create` with the node's subtree. In `Linear` and
        // `ImportGreaterUpdates` modes they are the raw ops, so the events are
        // derived from the state. See `context/tree-events.md`.
        let raw_ops = !matches!(ctx.mode, DiffMode::Checkout);
        let mut ans = vec![];
        if let InternalDiff::Tree(tree) = &diff {
            // assert never cause cycle move
            for diff in tree.diff.iter() {
                let last_move_op = diff.last_effective_move_op_id;
                let target = diff.target;
                // create associated metadata container
                match &diff.action {
                    TreeInternalDiff::Create { parent, position }
                    | TreeInternalDiff::Move { parent, position }
                        if raw_ops =>
                    {
                        self.apply_raw_move_and_convert(
                            target,
                            *parent,
                            last_move_op,
                            position,
                            need_check,
                            &mut ans,
                        );
                    }
                    TreeInternalDiff::Create { parent, position } => {
                        self.mov(target, *parent, last_move_op, Some(position.clone()), false)
                            .unwrap();

                        if let TreeParentId::Node(p) = parent {
                            // reuse diff cache, at this time,it's "move in deleted"
                            if self.is_node_deleted(p).unwrap() {
                                continue;
                            }
                        }

                        let index = self.get_index_by_tree_id(&target).unwrap();
                        ans.push(TreeDiffItem {
                            target,
                            action: TreeExternalDiff::Create {
                                parent: *parent,
                                index,
                                position: position.clone(),
                            },
                        });
                    }
                    TreeInternalDiff::Move { parent, position } => {
                        let old_parent = self.trees.get(&target).unwrap().parent;
                        // If this is some, the node is still alive at the moment
                        let old_index = self.get_index_by_tree_id(&target);
                        let was_alive = !self.is_node_deleted(&target).unwrap();
                        self.mov(target, *parent, last_move_op, Some(position.clone()), false)
                            .unwrap();

                        if let TreeParentId::Node(p) = parent {
                            // reuse diff cache, at this time,it's "move in deleted"
                            if self.is_node_deleted(p).unwrap() {
                                continue;
                            }
                        }

                        let index = self.get_index_by_tree_id(&target).unwrap();
                        match was_alive {
                            true => {
                                ans.push(TreeDiffItem {
                                    target,
                                    action: TreeExternalDiff::Move {
                                        parent: *parent,
                                        index,
                                        position: position.clone(),
                                        old_parent,
                                        old_index: old_index.unwrap(),
                                    },
                                });
                            }
                            false => {
                                ans.push(TreeDiffItem {
                                    target,
                                    action: TreeExternalDiff::Create {
                                        parent: *parent,
                                        index,
                                        position: position.clone(),
                                    },
                                });
                            }
                        }
                    }
                    TreeInternalDiff::Delete { parent, position } => {
                        let mut send_event = true;
                        if self.is_node_deleted(&target).unwrap() {
                            send_event = false;
                        }
                        if send_event {
                            ans.push(TreeDiffItem {
                                target,
                                action: TreeExternalDiff::Delete {
                                    old_parent: self.trees.get(&target).unwrap().parent,
                                    old_index: self.get_index_by_tree_id(&target).unwrap(),
                                },
                            });
                        }
                        self.mov(target, *parent, last_move_op, position.clone(), false)
                            .unwrap();
                    }
                    TreeInternalDiff::MoveInDelete { parent, position } => {
                        self.mov(target, *parent, last_move_op, position.clone(), false)
                            .unwrap();
                    }
                    TreeInternalDiff::UnCreate => {
                        // maybe the node created and moved to the parent deleted
                        if !self.is_node_deleted(&target).unwrap() {
                            ans.push(TreeDiffItem {
                                target,
                                action: TreeExternalDiff::Delete {
                                    old_parent: self.trees.get(&target).unwrap().parent,
                                    old_index: self.get_index_by_tree_id(&target).unwrap(),
                                },
                            });
                        }
                        // delete it from state
                        let node = self.trees.remove(&target);
                        if let Some(node) = node {
                            if !node.parent.is_deleted() {
                                self.children
                                    .get_mut(&node.parent)
                                    .unwrap()
                                    .delete_child(&target);
                            }
                        }
                        continue;
                    }
                };
            }
        }

        // self.check_tree_integrity();
        Diff::Tree(TreeDiff { diff: ans })
    }

    // How we apply the diff is coupled with the [DiffMode] we used to calculate the diff.
    // So be careful when you modify this function.
    fn undo_record(&mut self, diff: &InternalDiff) -> super::undo_log::StateUndo {
        let InternalDiff::Tree(tree) = diff else {
            unreachable!()
        };
        // Applying an item changes only its target's record (and the target's
        // entry in the children cache, which follows from the record).
        let mut seen = FxHashSet::default();
        let mut nodes = Vec::new();
        for item in tree.diff.iter() {
            if seen.insert(item.target) {
                nodes.push((item.target, self.trees.get(&item.target).cloned()));
            }
        }
        super::undo_log::StateUndo::Tree(nodes)
    }

    fn apply_undo(&mut self, undo: super::undo_log::StateUndo) {
        let super::undo_log::StateUndo::Tree(nodes) = undo else {
            unreachable!()
        };
        for (target, old) in nodes.into_iter().rev() {
            match old {
                // Its original move op id restores its place among its siblings.
                Some(node) => self
                    .mov(target, node.parent, node.last_move_op, node.position, false)
                    .expect("moving a node back without checks cannot fail"),
                None => {
                    if let Some(node) = self.trees.remove(&target) {
                        self.try_delete_position_cache(&node.parent, &target);
                    }
                }
            }
        }
        self.recompute_deleted_flags();
    }

    fn apply_diff(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> LoroResult<()> {
        if let InternalDiff::Tree(tree) = &diff {
            let need_check = !matches!(ctx.mode, DiffMode::Checkout | DiffMode::Linear);
            // assert never cause cycle move
            for diff in tree.diff.iter() {
                let last_move_op = diff.last_effective_move_op_id;
                let target = diff.target;
                // create associated metadata container
                match &diff.action {
                    TreeInternalDiff::Create { parent, position }
                    | TreeInternalDiff::Move {
                        parent, position, ..
                    } => {
                        if need_check {
                            self.mov(target, *parent, last_move_op, Some(position.clone()), true)
                                .unwrap_or_default();
                        } else {
                            self.mov(target, *parent, last_move_op, Some(position.clone()), false)?;
                        }
                    }
                    TreeInternalDiff::Delete { parent, position } => {
                        self.mov(target, *parent, last_move_op, position.clone(), false)?;
                    }
                    TreeInternalDiff::MoveInDelete { parent, position } => {
                        self.mov(target, *parent, last_move_op, position.clone(), false)?;
                    }
                    TreeInternalDiff::UnCreate => {
                        // delete it from state
                        let parent = self.trees.remove(&target);
                        if let Some(parent) = parent {
                            if !parent.parent.is_deleted() {
                                self.children
                                    .get_mut(&parent.parent)
                                    .unwrap()
                                    .delete_child(&target);
                            }
                        }
                        continue;
                    }
                };
            }
        }
        // self.check_tree_integrity();
        Ok(())
    }

    fn apply_local_op(&mut self, raw_op: &RawOp, _op: &Op) -> LoroResult<ApplyLocalOpReturn> {
        let mut deleted_containers = vec![];
        match &raw_op.content {
            crate::op::RawOpContent::Tree(tree) => match &**tree {
                TreeOp::Create {
                    target,
                    parent,
                    position,
                }
                | TreeOp::Move {
                    target,
                    parent,
                    position,
                } => {
                    let parent = TreeParentId::from(*parent);
                    self.mov(
                        *target,
                        parent,
                        raw_op.id_full(),
                        Some(position.clone()),
                        true,
                    )?;
                }
                TreeOp::Delete { target } => {
                    let parent = TreeParentId::Deleted;
                    deleted_containers.push(ContainerID::new_normal(
                        target.id(),
                        loro_common::ContainerType::Map,
                    ));
                    self.mov(*target, parent, raw_op.id_full(), None, true)?;
                }
            },
            _ => unreachable!(),
        }
        // self.check_tree_integrity();
        Ok(ApplyLocalOpReturn { deleted_containers })
    }

    fn to_diff(&mut self, _doc: &Weak<LoroDocInner>) -> Diff {
        let mut diffs = vec![];
        let Some(roots) = self.children.get(&TreeParentId::Root) else {
            return Diff::Tree(TreeDiff { diff: vec![] });
        };

        let mut q = VecDeque::from_iter(roots.iter());
        let mut index = 0;
        let mut parent = TreeParentId::Root;
        while let Some((position, node)) = q.pop_front() {
            let node_parent = self.trees.get(node).unwrap().parent;
            if node_parent != parent {
                index = 0;
                parent = node_parent;
            }
            let diff = TreeDiffItem {
                target: *node,
                action: TreeExternalDiff::Create {
                    parent: node_parent,
                    index,
                    position: position.position.clone(),
                },
            };
            index += 1;
            diffs.push(diff);
            if let Some(children) = self.children.get(&TreeParentId::Node(*node)) {
                // TODO: Refactor: you can include the index and parent in the q
                // The code will be more robust and easy to understand
                q.extend(children.iter());
            }
        }

        Diff::Tree(TreeDiff { diff: diffs })
    }

    fn get_value(&mut self) -> LoroValue {
        self.get_all_hierarchy_nodes_under(TreeParentId::Root)
            .into_iter()
            .map(|x| x.into_value())
            .collect::<Vec<_>>()
            .into()
    }

    /// Get the index of the child container
    fn get_child_index(&self, id: &ContainerID) -> Option<Index> {
        let id = id.as_normal().unwrap();
        let tree_id = TreeID {
            peer: *id.0,
            counter: *id.1,
        };
        if !self.trees.contains_key(&tree_id) || self.is_node_deleted(&tree_id).unwrap() {
            None
        } else {
            Some(Index::Node(tree_id))
        }
    }

    fn contains_child(&self, id: &ContainerID) -> bool {
        let id = id.as_normal().unwrap();
        let tree_id = TreeID {
            peer: *id.0,
            counter: *id.1,
        };
        self.trees.contains_key(&tree_id) && !self.is_node_deleted(&tree_id).unwrap()
    }

    fn get_child_containers(&self) -> Vec<ContainerID> {
        self.trees
            .keys()
            .map(|n| n.associated_meta_container())
            .collect_vec()
    }

    fn fork(&self, _config: &Configure) -> Self {
        self.clone()
    }
}

#[derive(Debug, Clone)]
pub struct TreeNode {
    pub id: TreeID,
    pub parent: TreeParentId,
    pub fractional_index: FractionalIndex,
    pub index: usize,
    pub last_move_op: IdFull,
}

#[derive(Debug, Clone)]
pub struct TreeNodeWithChildren {
    pub id: TreeID,
    pub parent: TreeParentId,
    pub fractional_index: FractionalIndex,
    pub index: usize,
    pub children: Vec<TreeNodeWithChildren>,
}

impl TreeNodeWithChildren {
    fn into_value(self) -> LoroValue {
        // Finish a node only after its children, without using the call stack.
        let mut pending = vec![(self, None)];
        let mut values = Vec::new();
        while let Some((mut node, child_count)) = pending.pop() {
            if let Some(child_count) = child_count {
                let children = values.split_off(values.len() - child_count);
                values.push(node.into_value_with_children(children));
            } else {
                let children = std::mem::take(&mut node.children);
                pending.push((node, Some(children.len())));
                pending.extend(children.into_iter().rev().map(|node| (node, None)));
            }
        }
        values.pop().unwrap()
    }

    fn into_value_with_children(self, children: Vec<LoroValue>) -> LoroValue {
        let mut t = FxHashMap::default();
        t.insert("id".to_string(), self.id.to_string().into());
        let p = self
            .parent
            .tree_id()
            .map(|p| p.to_string().into())
            .unwrap_or(LoroValue::Null);
        t.insert("parent".to_string(), p);
        t.insert(
            "meta".to_string(),
            self.id.associated_meta_container().into(),
        );
        t.insert("index".to_string(), (self.index as i64).into());
        t.insert(
            "fractional_index".to_string(),
            self.fractional_index.to_string().into(),
        );
        t.insert("children".to_string(), children.into());
        t.into()
    }
}

impl Drop for TreeNodeWithChildren {
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.children);
        while let Some(mut node) = pending.pop() {
            pending.append(&mut node.children);
        }
    }
}

impl TreeState {
    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        let tree_map_bytes = self.trees.capacity()
            * (std::mem::size_of::<TreeID>() + std::mem::size_of::<TreeStateNode>() + 8)
            + self
                .trees
                .values()
                .map(|n| n.position.as_ref().map_or(0, |p| p.as_bytes().len()))
                .sum::<usize>();
        let children_map_bytes = self.children.0.capacity()
            * (std::mem::size_of::<TreeParentId>() + std::mem::size_of::<NodeChildren>() + 8)
            + self
                .children
                .0
                .values()
                .map(|nc| match nc {
                    NodeChildren::Vec(v) => {
                        v.capacity() * std::mem::size_of::<(NodePosition, TreeID)>()
                            + v.iter()
                                .map(|(p, _)| p.position.as_bytes().len())
                                .sum::<usize>()
                    }
                    NodeChildren::BTree(bt) => bt.estimated_heap_bytes(),
                })
                .sum::<usize>();
        std::mem::size_of::<Self>()
            .saturating_add(tree_map_bytes)
            .saturating_add(children_map_bytes)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        self.trees.shrink_to_fit();
        self.children.0.retain(|_, v| v.len() > 0);
        for children in self.children.0.values_mut() {
            match children {
                NodeChildren::Vec(v) => v.shrink_to_fit(),
                NodeChildren::BTree(bt) => bt.shrink_to_fit(),
            }
        }
        self.children.0.shrink_to_fit();
    }
}

#[cfg(test)]
mod traversal_tests {
    use super::*;
    use loro_common::ContainerType;

    fn cyclic_parents() -> TreeState {
        let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
        let mut tree = TreeState::new(idx, 1);
        for counter in 0..3 {
            tree._init_push_tree_node_in_order(
                TreeID::new(1, counter),
                TreeParentId::Root,
                IdFull::new(1, counter, counter as u32),
                Some(FractionalIndex::default()),
            )
            .unwrap();
        }
        tree.trees.get_mut(&TreeID::new(1, 0)).unwrap().parent = TreeID::new(1, 1).into();
        tree.trees.get_mut(&TreeID::new(1, 1)).unwrap().parent = TreeID::new(1, 0).into();
        tree
    }

    #[test]
    #[should_panic(expected = "tree parent cycle")]
    fn ancestor_walk_fails_fast_on_an_internal_cycle() {
        cyclic_parents().is_ancestor_of(&TreeID::new(1, 2), &TreeID::new(1, 0).into());
    }

    #[test]
    fn cached_deleted_flags_match_parent_walk_across_moves_deletes_and_revives() {
        let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
        let mut tree = TreeState::new(idx, 1);
        let n = |c: i32| TreeID::new(1, c);
        for (counter, parent) in [
            (0, TreeParentId::Root),
            (1, TreeParentId::Node(n(0))),
            (2, TreeParentId::Node(n(1))),
            (3, TreeParentId::Root),
        ] {
            tree._init_push_tree_node_in_order(
                n(counter),
                parent,
                IdFull::new(1, counter, counter as u32),
                Some(FractionalIndex::default()),
            )
            .unwrap();
        }
        let assert_all_match_walk = |tree: &TreeState| {
            for (&id, node) in &tree.trees {
                let mut cur = id;
                let walked = loop {
                    match tree.trees[&cur].parent {
                        TreeParentId::Deleted => break true,
                        TreeParentId::Root => break false,
                        TreeParentId::Node(p) => cur = p,
                        TreeParentId::Unexist => unreachable!(),
                    }
                };
                assert_eq!(node.deleted, walked, "mismatch for {id:?}");
            }
        };
        assert_all_match_walk(&tree);

        // Delete root 0 -> entire subtree (0, 1, 2) becomes deleted.
        tree.mov(
            n(0),
            TreeParentId::Deleted,
            IdFull::new(1, 4, 4),
            None,
            true,
        )
        .unwrap();
        assert_all_match_walk(&tree);
        assert_eq!(tree.is_node_deleted(&n(2)), Some(true));

        // Move node 1 under live node 3 -> 1 and 2 revive while 0 stays deleted.
        tree.mov(
            n(1),
            TreeParentId::Node(n(3)),
            IdFull::new(1, 5, 5),
            Some(FractionalIndex::default()),
            true,
        )
        .unwrap();
        assert_all_match_walk(&tree);
        assert_eq!(tree.is_node_deleted(&n(0)), Some(true));
        assert_eq!(tree.is_node_deleted(&n(1)), Some(false));
        assert_eq!(tree.is_node_deleted(&n(2)), Some(false));

        // Move node 3 under deleted node 0 -> 3, 1, 2 all become deleted again.
        tree.mov(
            n(3),
            TreeParentId::Node(n(0)),
            IdFull::new(1, 6, 6),
            Some(FractionalIndex::default()),
            true,
        )
        .unwrap();
        assert_all_match_walk(&tree);
        assert_eq!(tree.is_node_deleted(&n(2)), Some(true));

        // Recomputing from scratch matches incremental propagation.
        tree.recompute_deleted_flags();
        assert_all_match_walk(&tree);
    }

    #[test]
    fn iterative_walks_keep_hierarchy_and_snapshot_order() {
        let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
        let mut tree = TreeState::new(idx, 1);
        // Two roots, with a branching subtree under each root.
        for (counter, parent) in [
            (0, None),
            (1, None),
            (2, Some(0)),
            (3, Some(0)),
            (4, Some(2)),
            (5, Some(1)),
        ] {
            tree._init_push_tree_node_in_order(
                TreeID::new(1, counter),
                parent.map(|counter| TreeID::new(1, counter)).into(),
                IdFull::new(1, counter, counter as u32),
                Some(FractionalIndex::default()),
            )
            .unwrap();
        }
        let hierarchy = tree.get_all_hierarchy_nodes_under(TreeParentId::Root);
        let mut pending = hierarchy.iter().rev().collect::<Vec<_>>();
        let mut preorder = Vec::new();
        while let Some(node) = pending.pop() {
            assert_eq!(tree.parent(&node.id), Some(node.parent));
            assert_eq!(tree.get_index_by_tree_id(&node.id), Some(node.index));
            assert_eq!(
                tree.get_position(&node.id),
                Some(node.fractional_index.clone())
            );
            preorder.push(node.id.counter);
            pending.extend(node.children.iter().rev());
        }
        assert_eq!(preorder, vec![0, 2, 4, 3, 1, 5]);
        let snapshot_order = tree.bfs_all_alive_nodes_for_fast_snapshot();
        assert_eq!(
            snapshot_order
                .iter()
                .map(|node| node.id.counter)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
        let root = TreeID::new(1, 0);
        tree.mov(
            root,
            TreeParentId::Deleted,
            IdFull::new(1, 6, 6),
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            tree.bfs_all_deleted_nodes_for_fast_snapshot()
                .iter()
                .map(|node| node.id.counter)
                .collect::<Vec<_>>(),
            vec![0, 2, 3, 4]
        );
    }

    #[test]
    fn deep_hierarchy_can_be_dropped_on_a_small_stack() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
                let mut tree = TreeState::new(idx, 1);
                for counter in 0..4_000 {
                    let parent = (counter > 0).then(|| TreeID::new(1, counter - 1));
                    tree._init_push_tree_node_in_order(
                        TreeID::new(1, counter),
                        parent.into(),
                        IdFull::new(1, counter, counter as u32),
                        Some(FractionalIndex::default()),
                    )
                    .unwrap();
                }
                let hierarchy = tree.get_all_hierarchy_nodes_under(TreeParentId::Root);
                let mut nodes = &hierarchy;
                let mut depth = 0;
                while let Some(node) = nodes.first() {
                    depth += 1;
                    nodes = &node.children;
                }
                assert_eq!(depth, 4_000);
                drop(hierarchy);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

mod jitter {
    use super::{FractionalIndexGenResult, NodeChildren};
    use fractional_index::FractionalIndex;
    use loro_common::TreeID;
    use rand::Rng;

    impl NodeChildren {
        pub(super) fn generate_fi_at_jitter(
            &self,
            pos: usize,
            target: &TreeID,
            rng: &mut impl Rng,
            jitter: u8,
        ) -> FractionalIndexGenResult {
            let mut reset_ids = vec![];
            let mut left = None;
            let mut next_right = None;
            {
                let mut right = None;
                let children_num = self.len();
                if children_num == 0 {
                    return FractionalIndexGenResult::Ok(FractionalIndex::jitter_default(
                        rng, jitter,
                    ));
                }

                if pos > 0 {
                    left = self.get_node_position_at(pos - 1);
                }
                if pos < children_num {
                    right = self.get_elem_at(pos);
                }

                let left_fi = left.map(|x| &x.position);
                // if left and right have the same fractional indexes, we need to scan further to
                // find all the ids that need to be reset
                if let Some(left_fi) = left_fi {
                    if Some(left_fi) == right.map(|x| &x.0.position) {
                        // TODO: the min length between left and right
                        reset_ids.push(*right.unwrap().1);
                        for i in (pos + 1)..children_num {
                            let this_position = &self.get_node_position_at(i).unwrap().position;
                            if this_position == left_fi {
                                reset_ids.push(*self.get_elem_at(i).unwrap().1);
                            } else {
                                next_right = Some(this_position.clone());
                                break;
                            }
                        }
                    }
                }

                if reset_ids.is_empty() {
                    return FractionalIndexGenResult::Ok(
                        FractionalIndex::new_jitter(
                            left.map(|x| &x.position),
                            right.map(|x| &x.0.position),
                            rng,
                            jitter,
                        )
                        .unwrap(),
                    );
                }
            }
            let positions = FractionalIndex::generate_n_evenly_jitter(
                left.map(|x| &x.position),
                next_right.as_ref(),
                reset_ids.len() + 1,
                rng,
                jitter,
            )
            .unwrap();
            FractionalIndexGenResult::Rearrange(
                Some(*target)
                    .into_iter()
                    .chain(reset_ids)
                    .zip(positions)
                    .collect(),
            )
        }
    }
}

mod snapshot {
    use std::{borrow::Cow, collections::BTreeSet};

    use fractional_index::FractionalIndex;
    use loro_common::{IdFull, PeerID, TreeID};
    use rustc_hash::{FxHashMap, FxHashSet};

    use serde_columnar::columnar;

    use crate::{
        encoding::{arena::PositionArena, value_register::ValueRegister},
        state::{
            decode_counter, decode_lamport_from_delta, decode_peer_from_table, decode_peer_table,
            state_decode_error, FastStateSnapshot,
        },
    };

    use super::{NodePosition, TreeNode, TreeParentId, TreeState};
    #[columnar(vec, ser, de, iterable)]
    #[derive(Debug, Clone)]
    struct EncodedTreeNodeId {
        #[columnar(strategy = "DeltaRle")]
        peer_idx: usize,
        #[columnar(strategy = "DeltaRle")]
        counter: i32,
    }

    #[columnar(vec, ser, de, iterable)]
    #[derive(Debug, Clone)]
    struct EncodedTreeNode {
        /// If this field is 0, it means none, its parent is root
        /// If this field is 1, its parent is the deleted root
        #[columnar(strategy = "DeltaRle")]
        parent_idx_plus_two: usize,
        #[columnar(strategy = "DeltaRle")]
        last_set_peer_idx: usize,
        #[columnar(strategy = "DeltaRle")]
        last_set_counter: i32,
        #[columnar(strategy = "DeltaRle")]
        last_set_lamport_sub_counter: i32,
        fractional_index_idx: usize,
    }

    #[columnar(ser, de)]
    struct EncodedTree<'a> {
        #[columnar(class = "vec", iter = "EncodedTreeNodeId")]
        node_ids: Vec<EncodedTreeNodeId>,
        #[columnar(class = "vec", iter = "EncodedTreeNode")]
        nodes: Vec<EncodedTreeNode>,
        #[columnar(borrow)]
        fractional_indexes: Cow<'a, [u8]>,
        #[columnar(borrow)]
        reserved_has_effect_bool_rle: Cow<'a, [u8]>,
    }

    fn encode(
        state: &TreeState,
        input: Vec<TreeNode>,
        deleted_nodes: Vec<TreeNode>,
    ) -> (ValueRegister<PeerID>, EncodedTree<'_>) {
        let mut peers: ValueRegister<PeerID> = ValueRegister::new();
        let mut position_set = BTreeSet::default();
        let mut nodes = Vec::with_capacity(input.len());
        let mut node_ids = Vec::with_capacity(input.len());
        let mut position_register = ValueRegister::new();
        let mut id_to_idx = FxHashMap::default();
        for node in input.iter().chain(deleted_nodes.iter()) {
            position_set.insert(node.fractional_index.clone());
            let idx = node_ids.len();
            node_ids.push(EncodedTreeNodeId {
                peer_idx: peers.register(&node.id.peer),
                counter: node.id.counter,
            });
            id_to_idx.insert(node.id, idx);
        }

        for p in position_set {
            position_register.register(&p);
        }

        for node in input {
            let n = state.trees.get(&node.id).unwrap();
            let last_set_id = n.last_move_op;
            nodes.push(EncodedTreeNode {
                parent_idx_plus_two: match node.parent {
                    TreeParentId::Deleted => 1,
                    TreeParentId::Root => 0,
                    TreeParentId::Node(id) => id_to_idx.get(&id).unwrap() + 2,
                    TreeParentId::Unexist => unreachable!(),
                },
                last_set_peer_idx: peers.register(&last_set_id.peer),
                last_set_counter: last_set_id.counter,
                last_set_lamport_sub_counter: last_set_id.lamport as i32 - last_set_id.counter,
                fractional_index_idx: position_register.register(&node.fractional_index),
            })
        }

        for node in deleted_nodes {
            let n = state.trees.get(&node.id).unwrap();
            let last_set_id = n.last_move_op;
            nodes.push(EncodedTreeNode {
                parent_idx_plus_two: match node.parent {
                    TreeParentId::Deleted => 1,
                    TreeParentId::Root => 0,
                    TreeParentId::Node(id) => id_to_idx.get(&id).unwrap() + 2,
                    TreeParentId::Unexist => unreachable!(),
                },
                last_set_peer_idx: peers.register(&last_set_id.peer),
                last_set_counter: last_set_id.counter,
                last_set_lamport_sub_counter: last_set_id.lamport as i32 - last_set_id.counter,
                fractional_index_idx: position_register.register(&node.fractional_index),
            })
        }

        let position_vec = position_register.unwrap_vec();
        let positions = PositionArena::from_positions(position_vec.iter().map(|p| p.as_bytes()));
        (
            peers,
            EncodedTree {
                node_ids,
                nodes,
                fractional_indexes: positions.encode().into(),
                reserved_has_effect_bool_rle: vec![].into(),
            },
        )
    }

    struct DecodedTreeNode {
        id: TreeID,
        parent: TreeParentId,
        last_move_op: IdFull,
        node_position: NodePosition,
    }

    /// Returns whether every parent's children appear in strictly increasing
    /// [`NodePosition`] order. Two siblings with the same position and idlp cannot
    /// be produced by any valid history, so they are rejected.
    fn siblings_in_order(nodes: &[DecodedTreeNode]) -> loro_common::LoroResult<bool> {
        let mut last_child: FxHashMap<TreeParentId, &NodePosition> = FxHashMap::default();
        let mut in_order = true;
        for node in nodes {
            if let Some(prev) = last_child.insert(node.parent, &node.node_position) {
                match prev.cmp(&node.node_position) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => {
                        return Err(state_decode_error(
                            "Decode tree state failed: duplicate sibling position",
                        ));
                    }
                    std::cmp::Ordering::Greater => in_order = false,
                }
            }
        }
        Ok(in_order)
    }

    impl FastStateSnapshot for TreeState {
        /// Encodes the TreeState into a compact binary format for efficient serialization.
        ///
        /// The encoding schema:
        /// 1. Encodes all nodes using a breadth-first search traversal, ensuring a consistent order.
        /// 2. Uses a ValueRegister to deduplicate and index PeerIDs and TreeIDs, reducing redundancy.
        ///    - PeerIDs are stored once and referenced by index.
        ///    - TreeIDs are decomposed into peer index and counter for compact representation.
        /// 3. Encodes fractional indexes using a PositionArena for space efficiency
        /// 4. Utilizes delta encoding and run-length encoding for further size reduction:
        ///    - Delta encoding stores differences between consecutive values.
        ///    - Run-length encoding compresses sequences of repeated values.
        /// 5. Stores parent relationships using indices, with special values for root and deleted nodes.
        /// 6. Encodes last move operation details (peer_idx, counter[Delta], lamport clock[Delta]) for each node.
        fn encode_snapshot_fast<W: std::io::prelude::Write>(&mut self, mut w: W) {
            let all_alive_nodes = self.bfs_all_alive_nodes_for_fast_snapshot();
            let all_deleted_nodes = self.bfs_all_deleted_nodes_for_fast_snapshot();
            let (peers, encoded) = encode(self, all_alive_nodes, all_deleted_nodes);
            let peers = peers.unwrap_vec();
            leb128::write::unsigned(&mut w, peers.len() as u64).unwrap();
            for peer in peers {
                w.write_all(&peer.to_le_bytes()).unwrap();
            }

            let vec = serde_columnar::to_vec(&encoded).unwrap();
            w.write_all(&vec).unwrap();
        }

        fn decode_value(_: &[u8]) -> loro_common::LoroResult<(loro_common::LoroValue, &[u8])> {
            unreachable!()
        }

        fn decode_snapshot_fast(
            idx: crate::container::idx::ContainerIdx,
            (_, mut bytes): (loro_common::LoroValue, &[u8]),
            ctx: crate::state::ContainerCreationContext,
        ) -> loro_common::LoroResult<Self>
        where
            Self: Sized,
        {
            let peers = decode_peer_table(&mut bytes, "Decode tree state failed")?;

            let mut tree = TreeState::new(idx, ctx.peer);
            let encoded: EncodedTree = serde_columnar::from_bytes(bytes).map_err(|err| {
                state_decode_error(format!("Decode tree state failed: invalid metadata: {err}"))
            })?;
            let fractional_indexes =
                PositionArena::decode(&encoded.fractional_indexes)?.try_parse_to_positions()?;
            if encoded.node_ids.len() != encoded.nodes.len() {
                return Err(state_decode_error(
                    "Decode tree state failed: node id/node length mismatch",
                ));
            }
            let node_ids = encoded
                .node_ids
                .iter()
                .map(|x| {
                    Ok(TreeID::new(
                        decode_peer_from_table(&peers, x.peer_idx, "Decode tree state failed")?,
                        decode_counter(x.counter, "Decode tree state failed")?,
                    ))
                })
                .collect::<loro_common::LoroResult<Vec<_>>>()?;
            let mut decoded = Vec::with_capacity(node_ids.len());
            let mut seen_ids =
                FxHashSet::with_capacity_and_hasher(node_ids.len(), Default::default());
            for (node_id, node) in node_ids.iter().zip(encoded.nodes) {
                if !seen_ids.insert(*node_id) {
                    return Err(state_decode_error(
                        "Decode tree state failed: duplicate node id",
                    ));
                }
                let parent = match node.parent_idx_plus_two {
                    0 => TreeParentId::Root,
                    1 => TreeParentId::Deleted,
                    n => {
                        let id = *node_ids.get(n - 2).ok_or_else(|| {
                            state_decode_error(
                                "Decode tree state failed: parent index out of range",
                            )
                        })?;
                        TreeParentId::from(Some(id))
                    }
                };
                let last_move_op = IdFull::new(
                    decode_peer_from_table(
                        &peers,
                        node.last_set_peer_idx,
                        "Decode tree state failed",
                    )?,
                    node.last_set_counter,
                    decode_lamport_from_delta(
                        node.last_set_counter,
                        node.last_set_lamport_sub_counter,
                        "Decode tree state failed",
                    )?,
                );
                let position = FractionalIndex::from_bytes(
                    fractional_indexes
                        .get(node.fractional_index_idx)
                        .ok_or_else(|| {
                            state_decode_error(
                                "Decode tree state failed: fractional index out of range",
                            )
                        })?
                        .clone(),
                );
                decoded.push(DecodedTreeNode {
                    id: *node_id,
                    parent,
                    last_move_op,
                    node_position: NodePosition::new(position, last_move_op.idlp()),
                });
            }

            // Sibling order is fully determined by each node's (fractional index, idlp),
            // so the encoded order carries no information. Rust always writes siblings in
            // that order, but other encoders (loro.js <= 0.2.0, loro-dev/loro#1088) may
            // not; sort instead of tripping `push_child_in_order` on the first read.
            if !siblings_in_order(&decoded)? {
                decoded.sort_by(|a, b| a.node_position.cmp(&b.node_position));
                // Out-of-order duplicates only become adjacent after sorting.
                let sorted = siblings_in_order(&decoded)?;
                debug_assert!(sorted);
            }

            for node in decoded {
                let DecodedTreeNode {
                    id,
                    parent,
                    last_move_op,
                    node_position,
                } = node;
                // PERF: we don't need to mov the deleted node, instead we can cache them
                tree._init_push_tree_node_in_order(
                    id,
                    parent,
                    last_move_op,
                    Some(node_position.position),
                )
                .map_err(|err| {
                    state_decode_error(format!("Decode tree state failed: invalid node: {err}"))
                })?;
            }
            tree.recompute_deleted_flags();
            Ok(tree)
        }
    }

    #[cfg(test)]
    mod tests {
        use loro_common::{ContainerType, LoroValue};

        use crate::{container::idx::ContainerIdx, state::ContainerCreationContext};

        use super::*;

        #[test]
        fn tree_fast_snapshot_rejects_corrupt_state_metadata() {
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };

            assert!(TreeState::decode_snapshot_fast(idx, (LoroValue::Null, &[1]), ctx).is_err());
        }

        #[test]
        fn tree_fast_snapshot_rejects_negative_node_counter() {
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };

            let position = fractional_index::FractionalIndex::default();
            let positions = PositionArena::from_positions([position.as_bytes()]);
            let encoded = EncodedTree {
                node_ids: vec![EncodedTreeNodeId {
                    peer_idx: 0,
                    counter: -1,
                }],
                nodes: vec![EncodedTreeNode {
                    parent_idx_plus_two: 0,
                    last_set_peer_idx: 0,
                    last_set_counter: 0,
                    last_set_lamport_sub_counter: 0,
                    fractional_index_idx: 0,
                }],
                fractional_indexes: positions.encode().into(),
                reserved_has_effect_bool_rle: vec![].into(),
            };

            let mut bytes = Vec::new();
            leb128::write::unsigned(&mut bytes, 1).unwrap();
            bytes.extend_from_slice(&1_u64.to_le_bytes());
            bytes.extend_from_slice(&serde_columnar::to_vec(&encoded).unwrap());

            assert!(TreeState::decode_snapshot_fast(idx, (LoroValue::Null, &bytes), ctx).is_err());
        }

        /// Encodes `(counter, parent_idx_plus_two, last_set_counter, position_idx)` nodes of
        /// peer 1, with lamport == counter for every last-set op.
        fn encode_nodes(
            nodes: &[(i32, usize, i32, usize)],
            positions: &[FractionalIndex],
        ) -> Vec<u8> {
            let arena = PositionArena::from_positions(positions.iter().map(|p| p.as_bytes()));
            let encoded = EncodedTree {
                node_ids: nodes
                    .iter()
                    .map(|&(counter, ..)| EncodedTreeNodeId {
                        peer_idx: 0,
                        counter,
                    })
                    .collect(),
                nodes: nodes
                    .iter()
                    .map(
                        |&(_, parent_idx_plus_two, last_set_counter, fractional_index_idx)| {
                            EncodedTreeNode {
                                parent_idx_plus_two,
                                last_set_peer_idx: 0,
                                last_set_counter,
                                last_set_lamport_sub_counter: 0,
                                fractional_index_idx,
                            }
                        },
                    )
                    .collect(),
                fractional_indexes: arena.encode().into(),
                reserved_has_effect_bool_rle: vec![].into(),
            };
            let mut bytes = Vec::new();
            leb128::write::unsigned(&mut bytes, 1).unwrap();
            bytes.extend_from_slice(&1_u64.to_le_bytes());
            bytes.extend_from_slice(&serde_columnar::to_vec(&encoded).unwrap());
            bytes
        }

        fn decode(bytes: &[u8]) -> loro_common::LoroResult<TreeState> {
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Tree);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };
            TreeState::decode_snapshot_fast(idx, (LoroValue::Null, bytes), ctx)
        }

        fn children_of(tree: &TreeState, parent: TreeParentId) -> Vec<i32> {
            tree.get_children(&parent)
                .unwrap()
                .map(|id| id.counter)
                .collect()
        }

        /// loro-dev/loro#1088: loro.js <= 0.2.0 wrote siblings in creation order.
        #[test]
        fn tree_fast_snapshot_sorts_unordered_siblings() {
            // Cover both the Vec and the BTree representation of `NodeChildren`.
            for n in [3, super::super::NodeChildren::MAX_SIZE_FOR_ARRAY as i32 + 5] {
                let positions = FractionalIndex::generate_n_evenly(None, None, n as usize).unwrap();
                // Root node 0 has children 1..=n. Child i takes the (n - i)th position, so
                // the encoded order is exactly the reverse of the sibling order. Node n + 1
                // is a child of node 1, and the deleted node n + 2 is encoded between alive
                // nodes instead of after them.
                let mut nodes = vec![(0, 0, 0, 0)];
                nodes.push((n + 2, 1, n + 2, 0));
                for i in 1..=n {
                    nodes.push((i, 2, i, (n - i) as usize));
                }
                nodes.push((n + 1, 4, n + 1, 0));
                let tree = decode(&encode_nodes(&nodes, &positions)).unwrap();

                assert_eq!(children_of(&tree, TreeParentId::Root), vec![0]);
                let root = TreeID::new(1, 0);
                assert_eq!(
                    children_of(&tree, TreeParentId::Node(root)),
                    (1..=n).rev().collect::<Vec<_>>()
                );
                assert_eq!(
                    children_of(&tree, TreeParentId::Node(TreeID::new(1, 1))),
                    vec![n + 1]
                );
                assert_eq!(children_of(&tree, TreeParentId::Deleted), vec![n + 2]);
                assert_eq!(tree.is_node_deleted(&TreeID::new(1, n + 2)), Some(true));
            }
        }

        #[test]
        fn tree_fast_snapshot_orders_same_position_siblings_by_idlp() {
            let positions = vec![FractionalIndex::default()];
            // Same fractional index: lamport (== last-set counter here) breaks the tie.
            let nodes = [(0, 0, 0, 0), (1, 2, 5, 0), (2, 2, 3, 0), (3, 2, 4, 0)];
            let tree = decode(&encode_nodes(&nodes, &positions)).unwrap();
            assert_eq!(
                children_of(&tree, TreeParentId::Node(TreeID::new(1, 0))),
                vec![2, 3, 1]
            );
        }

        #[test]
        fn tree_fast_snapshot_rejects_duplicate_nodes_and_sibling_positions() {
            let positions = FractionalIndex::generate_n_evenly(None, None, 2).unwrap();
            // The same node id twice.
            let duplicate_id = [(0, 0, 0, 0), (0, 0, 1, 1)];
            assert!(decode(&encode_nodes(&duplicate_id, &positions)).is_err());
            // Two siblings with the same position and last-set idlp, adjacent in the input.
            let adjacent = [(0, 0, 0, 0), (1, 0, 0, 0)];
            assert!(decode(&encode_nodes(&adjacent, &positions)).is_err());
            // ... and only adjacent once the out-of-order input is sorted.
            let unordered = [(0, 0, 0, 1), (1, 0, 3, 0), (2, 0, 0, 1)];
            assert!(decode(&encode_nodes(&unordered, &positions)).is_err());
        }
    }
}
