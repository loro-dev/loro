use itertools::Itertools;
use loro_delta::{array_vec::ArrayVec, DeltaRope, DeltaRopeBuilder};
use serde_columnar::columnar;
use std::sync::Weak;
use tracing::{instrument, warn};

use generic_btree::BTree;
use loro_common::{
    CompactIdLp, ContainerID, IdFull, IdLp, LoroError, LoroResult, LoroValue, PeerID, ID,
};
use rustc_hash::FxHashMap;

use crate::{
    configure::Configure,
    container::{idx::ContainerIdx, list::list_op::ListOp},
    delta::DeltaItem,
    diff_calc::DiffMode,
    event::{Diff, Index, InternalDiff, ListDeltaMeta},
    handler::ValueOrHandler,
    op::{ListSlice, Op, RawOp},
    ListDiff, LoroDocInner,
};

use self::{
    inner::{InnerState, UpdateResultFromPosChange},
    list_item_tree::{MovableListTreeTrait, OpLenQuery, UserLenQuery},
};

use super::{ApplyLocalOpReturn, ContainerState, DiffApplyContext};

#[derive(Debug, Clone)]
pub struct MovableListState {
    idx: ContainerIdx,
    inner: InnerState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pointed_by: Option<CompactIdLp>,
    pub(crate) id: IdFull,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Element {
    pub(crate) value: LoroValue,
    pub(crate) value_id: IdLp,
    pub(crate) pos: IdLp,
}

impl Element {
    pub(crate) fn value(&self) -> &LoroValue {
        &self.value
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexType {
    /// This includes the ones that are not being pointed at, which may not be visible to users
    ForOp,
    /// This only includes the ones that are being pointed at, which means visible to users
    ForUser,
}

mod list_item_tree {
    use std::{
        iter::Sum,
        ops::{Add, AddAssign, Sub},
    };

    use generic_btree::{
        rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
        BTreeTrait,
    };

    use crate::utils::query_by_len::{IndexQuery, QueryByLen};

    use super::ListItem;

    impl HasLength for ListItem {
        fn rle_len(&self) -> usize {
            1
        }
    }

    impl Mergeable for ListItem {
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

    impl Sliceable for ListItem {
        fn _slice(&self, range: std::ops::Range<usize>) -> Self {
            assert_eq!(range.len(), 1);
            self.clone()
        }
    }

    impl CanRemove for ListItem {
        fn can_remove(&self) -> bool {
            false
        }
    }

    impl TryInsert for ListItem {
        fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self>
        where
            Self: Sized,
        {
            Err(elem)
        }
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Cache {
        /// This length info include the ones that were deleted.
        /// It's used in op and diff calculation.
        pub include_dead_len: i32,
        /// This length info does not include the ones that were deleted.
        /// So it's facing the users.
        pub user_len: i32,
    }

    impl Add for Cache {
        type Output = Self;

        fn add(self, rhs: Self) -> Self::Output {
            Self {
                include_dead_len: self.include_dead_len + rhs.include_dead_len,
                user_len: self.user_len + rhs.user_len,
            }
        }
    }

    impl AddAssign for Cache {
        fn add_assign(&mut self, rhs: Self) {
            *self = *self + rhs;
        }
    }

    impl Sub for Cache {
        type Output = Self;

        fn sub(self, rhs: Self) -> Self::Output {
            Self {
                include_dead_len: self.include_dead_len - rhs.include_dead_len,
                user_len: self.user_len - rhs.user_len,
            }
        }
    }

    impl Sum for Cache {
        fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
            iter.fold(Self::default(), |acc, x| acc + x)
        }
    }

    impl CanRemove for Cache {
        fn can_remove(&self) -> bool {
            self.include_dead_len == 0
        }
    }

    pub(super) struct MovableListTreeTrait;

    impl BTreeTrait for MovableListTreeTrait {
        type Elem = ListItem;

        type Cache = Cache;

        type CacheDiff = Cache;

        fn calc_cache_internal(
            cache: &mut Self::Cache,
            caches: &[generic_btree::Child<Self>],
        ) -> Self::CacheDiff {
            let new: Cache = caches.iter().map(|x| *x.cache()).sum();
            let diff = new - *cache;
            *cache = new;
            diff
        }

        fn apply_cache_diff(cache: &mut Self::Cache, diff: &Self::CacheDiff) {
            *cache += *diff;
        }

        fn merge_cache_diff(diff1: &mut Self::CacheDiff, diff2: &Self::CacheDiff) {
            *diff1 += *diff2;
        }

        fn get_elem_cache(elem: &Self::Elem) -> Self::Cache {
            if elem.pointed_by.is_some() {
                Cache {
                    include_dead_len: 1,
                    user_len: 1,
                }
            } else {
                Cache {
                    include_dead_len: 1,
                    user_len: 0,
                }
            }
        }

        fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff {
            *cache
        }

        fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff {
            *cache_lhs - *cache_rhs
        }
    }

    pub(crate) struct UserLenQueryT;
    pub(crate) type UserLenQuery = IndexQuery<UserLenQueryT, MovableListTreeTrait>;

    impl QueryByLen<MovableListTreeTrait> for UserLenQueryT {
        fn get_cache_len(cache: &<MovableListTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.user_len as usize
        }

        fn get_elem_len(elem: &<MovableListTreeTrait as BTreeTrait>::Elem) -> usize {
            if elem.pointed_by.is_some() {
                1
            } else {
                0
            }
        }

        fn get_offset_and_found(
            left: usize,
            elem: &<MovableListTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            if left == 0 && elem.pointed_by.is_some() {
                (0, true)
            } else {
                (1, false)
            }
        }

        fn get_cache_entity_len(cache: &<MovableListTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.user_len as usize
        }
    }

    pub(crate) struct IncludeDeadLenQueryT;
    pub(crate) type OpLenQuery = IndexQuery<IncludeDeadLenQueryT, MovableListTreeTrait>;

    impl QueryByLen<MovableListTreeTrait> for IncludeDeadLenQueryT {
        fn get_cache_len(cache: &<MovableListTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.include_dead_len as usize
        }

        fn get_elem_len(_elem: &<MovableListTreeTrait as BTreeTrait>::Elem) -> usize {
            1
        }

        fn get_offset_and_found(
            left: usize,
            _elem: &<MovableListTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            if left == 0 {
                return (0, true);
            }

            (1, false)
        }

        fn get_cache_entity_len(cache: &<MovableListTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.include_dead_len as usize
        }
    }
}

/// What the import undo log (`state/undo_log.rs`) records for a movable list:
/// the inverse of every primitive change of [`inner::InnerState`], in the order
/// they were made. Undone in reverse, each step meets the exact state it was
/// recorded in. Items are found by id, since leaf indices are not stable
/// across removal and reinsertion.
#[derive(Debug, Default)]
pub(crate) struct MovableListUndo(Vec<MovableListUndoStep>);

#[derive(Debug)]
enum MovableListUndoStep {
    /// A list item was inserted.
    ListInserted(IdLp),
    /// A list item was removed from op index `pos`.
    ListRemoved { pos: usize, item: ListItem },
    /// The list item's `pointed_by` was `old`.
    PointedBy {
        item: IdLp,
        old: Option<CompactIdLp>,
    },
    /// The element was `old` (`None`: absent).
    Element {
        elem_id: CompactIdLp,
        old: Option<Element>,
    },
    /// The child-container map entry was `old` (`None`: absent).
    ChildMap {
        container: ContainerID,
        old: Option<CompactIdLp>,
    },
}

/// The inner state of the list.
///
/// The operations inside this mod need to ensure certain invariants.
///
/// - list items' `pointed_by` must be consistent with the `elements`' `pos`.
/// - `id_to_list_leaf` must be consistent with the list.
/// - `child_container_to_elem` must be consistent with the element.
mod inner {
    use generic_btree::{BTree, Cursor, LeafIndex, Query};
    use loro_common::{CompactIdLp, ContainerID, IdFull, IdLp, LoroValue, PeerID};
    use rustc_hash::{FxHashMap, FxHashSet};
    use tracing::error;

    use super::{
        list_item_tree::{MovableListTreeTrait, OpLenQuery, UserLenQuery},
        Element, IndexType, ListItem, MovableListUndoStep as Step,
    };

    #[derive(Debug, Clone)]
    pub(super) struct InnerState {
        list: BTree<MovableListTreeTrait>,
        id_to_list_leaf: FxHashMap<IdLp, LeafIndex>,
        elements: FxHashMap<CompactIdLp, Element>,
        /// This mapping may be out of date when elem is removed/updated.
        /// But it's guaranteed that if there is a ContainerID in the actual list,
        /// it will be mapped correctly.
        child_container_to_elem: FxHashMap<ContainerID, CompactIdLp>,
        /// Recording for the import undo log; see [`super::MovableListUndo`].
        undo: UndoSlot,
    }

    /// A clone does not continue another state's recording.
    #[derive(Debug, Default)]
    struct UndoSlot(Option<Vec<Step>>);

    impl Clone for UndoSlot {
        fn clone(&self) -> Self {
            Self(None)
        }
    }

    impl PartialEq for InnerState {
        fn eq(&self, other: &Self) -> bool {
            let v = self.id_to_list_leaf == other.id_to_list_leaf
                && self.elements == other.elements
                && self.child_container_to_elem == other.child_container_to_elem;
            if !v {
                false
            } else {
                self.list.iter().zip(other.list.iter()).all(|(a, b)| a == b)
            }
        }
    }

    fn eq<T: PartialEq>(a: T, b: T) -> Result<(), ()> {
        if a == b {
            Ok(())
        } else {
            Err(())
        }
    }

    impl InnerState {
        pub fn new() -> Self {
            Self {
                list: BTree::new(),
                id_to_list_leaf: FxHashMap::default(),
                elements: FxHashMap::default(),
                child_container_to_elem: FxHashMap::default(),
                undo: UndoSlot(None),
            }
        }

        pub fn start_undo(&mut self) {
            self.undo.0 = Some(Vec::new());
        }

        pub fn take_undo(&mut self) -> Vec<Step> {
            self.undo.0.take().unwrap_or_default()
        }

        #[inline]
        fn rec(&mut self, step: impl FnOnce(&Self) -> Step) {
            if self.undo.0.is_some() {
                let step = step(self);
                if let Some(undo) = &mut self.undo.0 {
                    undo.push(step);
                }
            }
        }

        #[inline]
        fn rec_elem(&mut self, elem_id: CompactIdLp) {
            self.rec(|s| Step::Element {
                elem_id,
                old: s.elements.get(&elem_id).cloned(),
            });
        }

        #[inline]
        fn rec_child(&mut self, container: &ContainerID) {
            self.rec(|s| Step::ChildMap {
                container: container.clone(),
                old: s.child_container_to_elem.get(container).copied(),
            });
        }

        /// Undo steps recorded by [`Self::start_undo`], in reverse.
        pub fn apply_undo(&mut self, steps: Vec<Step>) {
            debug_assert!(self.undo.0.is_none());
            for step in steps.into_iter().rev() {
                match step {
                    Step::ListInserted(id) => {
                        let leaf = self.id_to_list_leaf.remove(&id).unwrap();
                        self.list.remove_leaf(Cursor { leaf, offset: 0 }).unwrap();
                    }
                    Step::ListRemoved { pos, item } => {
                        let id = item.id.idlp();
                        let c = self.list.insert::<OpLenQuery>(&pos, item).0;
                        self.id_to_list_leaf.insert(id, c.leaf);
                    }
                    Step::PointedBy { item, old } => {
                        let leaf = *self.id_to_list_leaf.get(&item).unwrap();
                        self.list.update_leaf(leaf, |list_item| {
                            list_item.pointed_by = old;
                            (true, None, None)
                        });
                    }
                    Step::Element { elem_id, old } => match old {
                        Some(elem) => {
                            self.elements.insert(elem_id, elem);
                        }
                        None => {
                            self.elements.remove(&elem_id);
                        }
                    },
                    Step::ChildMap { container, old } => match old {
                        Some(elem_id) => {
                            self.child_container_to_elem.insert(container, elem_id);
                        }
                        None => {
                            self.child_container_to_elem.remove(&container);
                        }
                    },
                }
            }
        }

        #[inline]
        pub fn child_container_to_elem(&self) -> &FxHashMap<ContainerID, CompactIdLp> {
            &self.child_container_to_elem
        }

        #[inline]
        pub fn elements(&self) -> &FxHashMap<CompactIdLp, Element> {
            &self.elements
        }

        #[inline]
        pub fn list(&self) -> &BTree<MovableListTreeTrait> {
            &self.list
        }

        pub fn remove_elem_by_id(&mut self, elem_id: &CompactIdLp) {
            self.rec_elem(*elem_id);
            self.elements.remove(elem_id);
        }

        pub(crate) fn estimated_heap_bytes(&self) -> usize {
            let elem_overhead =
                std::mem::size_of::<CompactIdLp>() + std::mem::size_of::<Element>() + 8;
            let elements_bytes = self.elements.capacity() * elem_overhead
                + self
                    .elements
                    .values()
                    .map(|elem| {
                        elem.value
                            .estimated_heap_bytes()
                            .saturating_sub(std::mem::size_of::<LoroValue>())
                    })
                    .sum::<usize>();
            let list_len = self.list.root_cache().include_dead_len.max(0) as usize;
            let leaf_bytes = self.id_to_list_leaf.capacity()
                * (std::mem::size_of::<IdLp>() + std::mem::size_of::<LeafIndex>() + 8);
            let child_bytes = self.child_container_to_elem.capacity()
                * (std::mem::size_of::<ContainerID>() + std::mem::size_of::<CompactIdLp>() + 8);
            std::mem::size_of::<super::MovableListState>()
                .saturating_add(list_len * (std::mem::size_of::<ListItem>() + 16))
                .saturating_add(elements_bytes)
                .saturating_add(leaf_bytes)
                .saturating_add(child_bytes)
        }

        #[allow(dead_code)]
        pub fn check_consistency(&self) {
            if !cfg!(debug_assertions) {
                return;
            }

            let mut failed = false;
            if self.check_list_item_consistency().is_err() {
                error!("list item consistency check failed, self={:#?}", self);
                failed = true;
            }

            if self.check_child_container_to_elem_consistency().is_err() {
                error!(
                    "child container to elem consistency check failed, self={:#?}",
                    self
                );
                failed = true;
            }

            if failed {
                panic!("consistency check failed");
            }
        }

        fn check_list_item_consistency(&self) -> Result<(), ()> {
            let mut visited_ids = FxHashSet::default();
            for list_item in self.list.iter() {
                {
                    if visited_ids.contains(&list_item.id.idlp()) {
                        error!("duplicate list item id");
                        return Err(());
                    }
                    visited_ids.insert(list_item.id.idlp());
                }
                let leaf = self.id_to_list_leaf.get(&list_item.id.idlp()).unwrap();
                let list_item_found = self.list.get_elem(*leaf).unwrap();
                eq(list_item_found, list_item)?;
                if let Some(pointed_by) = list_item_found.pointed_by {
                    let elem = self.elements.get(&pointed_by).unwrap();
                    eq(elem.pos, list_item.id.idlp())?;
                }
            }

            for (elem_id, elem) in self.elements.iter() {
                if let Some(item) = self.get_list_item_by_id(elem.pos) {
                    eq(item.pointed_by, Some(*elem_id))?;
                }
            }

            Ok(())
        }

        fn check_child_container_to_elem_consistency(&self) -> Result<(), ()> {
            for (elem_id, elem) in self.elements.iter() {
                if let LoroValue::Container(c) = &elem.value {
                    eq(self.child_container_to_elem.get(c), Some(elem_id))?;
                }
            }

            Ok(())
        }

        pub fn get_list_item_index(&self, id: IdLp, kind: IndexType) -> Option<usize> {
            self.id_to_list_leaf
                .get(&id)
                .map(|leaf| self.get_index_of(*leaf, kind) as usize)
        }

        pub fn get_index_of(&self, leaf: LeafIndex, kind: IndexType) -> i32 {
            let mut ans = 0;
            self.list
                .visit_previous_caches(Cursor { leaf, offset: 0 }, |cache| match cache {
                    generic_btree::PreviousCache::NodeCache(c) => {
                        if matches!(kind, IndexType::ForUser) {
                            ans += c.user_len;
                        } else {
                            ans += c.include_dead_len;
                        }
                    }
                    generic_btree::PreviousCache::PrevSiblingElem(p) => {
                        if matches!(kind, IndexType::ForUser) {
                            ans += if p.pointed_by.is_some() { 1 } else { 0 };
                        } else {
                            ans += 1;
                        }
                    }
                    generic_btree::PreviousCache::ThisElemAndOffset { .. } => {}
                });
            ans
        }

        /// Visits the visible elements from user index `start` towards
        /// `direction` (-1 or 1), with their user index, until `f` returns
        /// `false`. One B-tree query, then neighbouring leaves.
        pub fn walk_user(
            &self,
            start: usize,
            direction: isize,
            mut f: impl FnMut(usize, CompactIdLp, &Element) -> bool,
        ) {
            let Some(found) = self.list.query::<UserLenQuery>(&start) else {
                return;
            };
            // The query may land on a dead item (no element) just before the
            // visible one at `start`; the first visible item from there is it.
            let mut c = found.cursor;
            while self.list.get_elem(c.leaf).unwrap().pointed_by.is_none() {
                match self.list.next_elem(c) {
                    Some(next) => c = next,
                    None => return,
                }
            }
            let mut index = start as isize;
            let mut cursor = Some(c);
            while let Some(c) = cursor {
                if let Some(elem_id) = self.list.get_elem(c.leaf).unwrap().pointed_by {
                    if !f(index as usize, elem_id, &self.elements[&elem_id]) {
                        return;
                    }
                    index += direction;
                    if index < 0 {
                        return;
                    }
                }
                cursor = if direction > 0 {
                    self.list.next_elem(c)
                } else {
                    self.list.prev_elem(c)
                };
            }
        }

        #[inline]
        pub fn get_list_item_at(&self, pos: usize, index_type: IndexType) -> Option<&ListItem> {
            let index = match index_type {
                IndexType::ForUser => self.list.query::<UserLenQuery>(&pos)?,
                IndexType::ForOp => self.list.query::<OpLenQuery>(&pos)?,
            };
            self.list.get_elem(index.leaf())
        }

        pub fn get_child_index(&self, id: &ContainerID, index_type: IndexType) -> Option<usize> {
            let ans = self.child_container_to_elem.get(id).and_then(|eid| {
                let this = &self;
                let elem_id = eid.to_id().compact();
                let elem = this.elements.get(&elem_id)?;
                if elem.value.as_container() != Some(id) {
                    // TODO: may be better to find a way clean up these invalid elements?
                    return None;
                }
                if let Some(leaf) = self.id_to_list_leaf.get(&elem.pos) {
                    let list_item = self.list.get_elem(*leaf)?;
                    assert_eq!(list_item.pointed_by, Some(elem_id));
                } else {
                    return None;
                }
                this.get_list_item_index(elem.pos, index_type)
            });

            ans
        }

        pub fn contains_child_container(&self, id: &ContainerID) -> bool {
            self.get_child_index(id, IndexType::ForUser).is_some()
        }

        #[inline]
        pub fn get_list_item_by_id(&self, id: IdLp) -> Option<&ListItem> {
            self.id_to_list_leaf
                .get(&id)
                .map(|&leaf| self.list.get_elem(leaf).unwrap())
        }

        pub fn len_kind(&self, kind: IndexType) -> usize {
            match kind {
                IndexType::ForUser => self.list.root_cache().user_len as usize,
                IndexType::ForOp => self.list.root_cache().include_dead_len as usize,
            }
        }

        /// Insert a new list item at the given position (op index).
        /// Return the value if the insertion activated an element.
        pub fn insert_list_item(&mut self, pos: usize, list_item_id: IdFull) {
            let c = self
                .list
                .insert::<OpLenQuery>(
                    &pos,
                    ListItem {
                        pointed_by: None,
                        id: list_item_id,
                    },
                )
                .0;
            self.id_to_list_leaf.insert(list_item_id.idlp(), c.leaf);
            self.rec(|_| Step::ListInserted(list_item_id.idlp()));
        }

        /// Drain the list items in the given range (op index).
        ///
        /// We also remove the elements that are pointed by the list items.
        pub fn list_drain(
            &mut self,
            range: std::ops::Range<usize>,
            mut on_elem_id: impl FnMut(CompactIdLp, &Element),
        ) {
            let start = range.start;
            for item in Self::drain_by_query::<OpLenQuery>(&mut self.list, range) {
                self.id_to_list_leaf.remove(&item.id.idlp());
                // Each drained item was at `start` once the ones before it were
                // gone, so reinserting them at `start` in reverse restores them.
                if let Some(undo) = &mut self.undo.0 {
                    undo.push(Step::ListRemoved {
                        pos: start,
                        item: item.clone(),
                    });
                    if let Some(elem_id) = &item.pointed_by {
                        undo.push(Step::Element {
                            elem_id: *elem_id,
                            old: self.elements.get(elem_id).cloned(),
                        });
                    }
                }
                if let Some(elem_id) = &item.pointed_by {
                    let elem = self.elements.get(elem_id).unwrap();
                    on_elem_id(*elem_id, elem);
                    self.elements.remove(elem_id);
                }
            }
        }

        fn drain_by_query<Q: Query<MovableListTreeTrait>>(
            list: &mut BTree<MovableListTreeTrait>,
            range: std::ops::Range<Q::QueryArg>,
        ) -> generic_btree::iter::Drain<'_, MovableListTreeTrait> {
            let start = list.query::<Q>(&range.start);
            let end = list.query::<Q>(&range.end);
            generic_btree::iter::Drain::new(list, start, end)
        }

        /// Update the pos pointer of an element and the corresponding list items.
        ///
        /// The old list item will be removed if `remove_old` is true; Otherwise,
        /// it will be updated with its `pointed_by` removed.
        ///
        #[must_use]
        pub fn update_pos(
            &mut self,
            elem_id: CompactIdLp,
            new_pos: IdLp,
            remove_old: bool,
        ) -> UpdateResultFromPosChange {
            let mut old_item_id = None;
            if self.elements.get(&elem_id).is_none_or(|e| e.pos != new_pos) {
                self.rec_elem(elem_id);
            }
            if let Some(element) = self.elements.get_mut(&elem_id) {
                if element.pos != new_pos {
                    old_item_id = Some(element.pos);
                    element.pos = new_pos;
                } else {
                    return UpdateResultFromPosChange {
                        activate_new_list_item: false,
                        new_list_item_leaf: None,
                        removed_old_list_item_leaf: None,
                    };
                }
            } else {
                self.elements.insert(
                    elem_id,
                    Element {
                        value: LoroValue::Null,
                        value_id: IdLp::NONE_ID,
                        pos: new_pos,
                    },
                );
            }

            let mut ans = UpdateResultFromPosChange {
                activate_new_list_item: true,
                new_list_item_leaf: None,
                removed_old_list_item_leaf: None,
            };
            if let Some(&leaf) = self.id_to_list_leaf.get(&new_pos) {
                self.rec(|s| Step::PointedBy {
                    item: new_pos,
                    old: s.list.get_elem(leaf).unwrap().pointed_by,
                });
            }
            if let Some(leaf) = self.id_to_list_leaf.get(&new_pos) {
                ans.new_list_item_leaf = Some(*leaf);
                self.list.update_leaf(*leaf, |list_item| {
                    debug_assert!(
                        list_item.pointed_by.is_none(),
                        "list_item was pointed by {:?} but need to be changed to {:?}",
                        list_item.pointed_by,
                        elem_id
                    );
                    ans.activate_new_list_item = list_item.pointed_by.is_none();
                    list_item.pointed_by = Some(elem_id);
                    (true, None, None)
                });
            } else {
                ans.activate_new_list_item = false;
            }

            if let Some(old) = old_item_id {
                if old.is_none() || old == new_pos {
                    return ans;
                }

                if remove_old {
                    let leaf = self.id_to_list_leaf.remove(&old).unwrap();
                    let pos = if self.undo.0.is_some() {
                        self.get_index_of(leaf, IndexType::ForOp) as usize
                    } else {
                        0
                    };
                    let elem = self.list.remove_leaf(Cursor { leaf, offset: 0 }).unwrap();
                    assert_eq!(elem.pointed_by, Some(elem_id));
                    self.rec(|_| Step::ListRemoved { pos, item: elem });
                } else if let Some(leaf) = self.id_to_list_leaf.get(&old) {
                    let leaf = *leaf;
                    self.rec(|s| Step::PointedBy {
                        item: old,
                        old: s.list.get_elem(leaf).unwrap().pointed_by,
                    });
                    let leaf = &leaf;
                    ans.removed_old_list_item_leaf = Some(*leaf);
                    let (still_valid, split) = self.list.update_leaf(*leaf, |item| {
                        item.pointed_by = None;
                        (true, None, None)
                    });
                    assert!(still_valid);
                    assert!(split.arr.is_empty());
                }
            }

            ans
        }

        /// The update can reflected on an event exposed to users. This method calculates the
        /// corresponding event position information.
        pub fn convert_update_to_event_pos(
            &self,
            update: UpdateResultFromPosChange,
        ) -> EventPosInfo {
            if update.activate_new_list_item {
                let new = update.new_list_item_leaf.unwrap();
                if let Some(del) = update.removed_old_list_item_leaf {
                    let mut insert_pos = self.get_index_of(new, IndexType::ForUser) as usize;
                    let del_pos = self.get_index_of(del, IndexType::ForUser) as usize;
                    if insert_pos > del_pos {
                        insert_pos += 1;
                    }
                    EventPosInfo {
                        activate_new_list_item: update.activate_new_list_item,
                        insert: Some(insert_pos),
                        delete: Some(del_pos),
                    }
                } else {
                    EventPosInfo {
                        activate_new_list_item: update.activate_new_list_item,
                        insert: Some(self.get_index_of(new, IndexType::ForUser) as usize),
                        delete: None,
                    }
                }
            } else if let Some(del) = update.removed_old_list_item_leaf {
                EventPosInfo {
                    activate_new_list_item: update.activate_new_list_item,
                    insert: None,
                    delete: Some(self.get_index_of(del, IndexType::ForUser) as usize),
                }
            } else {
                EventPosInfo {
                    activate_new_list_item: update.activate_new_list_item,
                    insert: None,
                    delete: None,
                }
            }
        }

        pub fn update_value(
            &mut self,
            elem_id: CompactIdLp,
            new_value: LoroValue,
            value_id: IdLp,
        ) -> Option<LoroValue> {
            debug_assert!(elem_id.peer != PeerID::MAX);
            debug_assert!(!value_id.is_none());
            if let LoroValue::Container(c) = &new_value {
                self.rec_child(c);
                self.child_container_to_elem.insert(c.clone(), elem_id);
            }

            self.rec_elem(elem_id);
            let old_child = match self.elements.get(&elem_id) {
                Some(Element {
                    value: LoroValue::Container(c),
                    ..
                }) if self.undo.0.is_some() && LoroValue::Container(c.clone()) != new_value => {
                    Some(c.clone())
                }
                _ => None,
            };
            if let Some(c) = old_child {
                self.rec_child(&c);
            }
            if let Some(element) = self.elements.get_mut(&elem_id) {
                if let LoroValue::Container(c) = &element.value {
                    if element.value != new_value {
                        self.child_container_to_elem.remove(c);
                    }
                }
                let old_value = std::mem::replace(&mut element.value, new_value);
                element.value_id = value_id;
                Some(old_value)
            } else {
                self.elements.insert(
                    elem_id,
                    Element {
                        value: new_value,
                        value_id,
                        pos: IdLp::NONE_ID,
                    },
                );
                None
            }
        }

        /// push a new elem into the list
        pub fn push_inner(&mut self, list_item_id: IdFull, elem: Option<PushElemInfo>) {
            let pointed_by = elem.as_ref().map(|x| x.elem_id);
            if let Some(elem) = elem {
                if let LoroValue::Container(c) = &elem.value {
                    self.rec_child(c);
                    self.child_container_to_elem.insert(c.clone(), elem.elem_id);
                }
                self.rec_elem(elem.elem_id);
                debug_assert!(!elem.last_set_id.is_none());
                self.elements.insert(
                    elem.elem_id,
                    Element {
                        value: elem.value,
                        value_id: elem.last_set_id,
                        pos: list_item_id.idlp(),
                    },
                );
            }
            let cursor = self.list.push(ListItem {
                pointed_by,
                id: list_item_id,
            });
            self.id_to_list_leaf
                .insert(list_item_id.idlp(), cursor.leaf);
            self.rec(|_| Step::ListInserted(list_item_id.idlp()));
        }
    }

    pub(super) struct PushElemInfo {
        pub elem_id: CompactIdLp,
        pub value: LoroValue,
        pub last_set_id: IdLp,
    }

    pub(super) struct UpdateResultFromPosChange {
        /// Whether the list item is activated by this change.
        /// If so, the length of the list will be increased by 1 from the users' perspective.
        pub activate_new_list_item: bool,
        pub new_list_item_leaf: Option<LeafIndex>,
        /// Remove from the users' perspective. But they are still in the state.
        pub removed_old_list_item_leaf: Option<LeafIndex>,
    }

    /// This struct assumes we apply insert first and then delete.
    pub(super) struct EventPosInfo {
        pub activate_new_list_item: bool,
        pub insert: Option<usize>,
        pub delete: Option<usize>,
    }
}

impl MovableListState {
    pub fn new(idx: ContainerIdx) -> Self {
        Self {
            idx,
            inner: InnerState::new(),
        }
    }

    #[inline]
    fn list(&self) -> &BTree<MovableListTreeTrait> {
        self.inner.list()
    }

    #[inline]
    pub(crate) fn elements(&self) -> &FxHashMap<CompactIdLp, Element> {
        self.inner.elements()
    }

    /// Return whether the list item is activated by this change.
    ///
    /// If so, the length of the list will be increased by 1 from the users' perspective.
    ///
    /// It's false when the list item is already activated or deleted.
    #[must_use]
    fn create_new_elem(
        &mut self,
        elem_id: CompactIdLp,
        new_pos: IdLp,
        new_value: LoroValue,
        value_id: IdLp,
    ) -> UpdateResultFromPosChange {
        self.inner.update_value(elem_id, new_value, value_id);
        self.inner.update_pos(elem_id, new_pos, false)
    }

    /// Return the values that are activated by the insertions of the list items, and their elem ids.
    ///
    /// The activation means there were elements that already points to the list items
    /// inserted by this op.
    fn list_insert_batch(&mut self, index: usize, items: impl Iterator<Item = IdFull>) {
        for (i, item) in items.enumerate() {
            self.inner.insert_list_item(index + i, item);
        }
    }

    /// Get the length defined by op, where the length includes the ones that are not being pointed at (moved, invisible to users).
    #[allow(unused)]
    fn op_len(&self) -> usize {
        self.inner.list().root_cache().include_dead_len as usize
    }

    fn mov(
        &mut self,
        from_index: usize,
        to_index: usize,
        elem_id: IdLp,
        new_pos_id: IdFull,
        kind: IndexType,
    ) {
        // PERF: can be optimized by inlining try update
        if cfg!(debug_assertions) {
            let item = self.inner.get_list_item_at(from_index, kind).unwrap();
            assert_eq!(item.pointed_by, Some(elem_id.compact()));
        }

        self.inner.insert_list_item(
            if to_index > from_index {
                to_index + 1
            } else {
                to_index
            },
            new_pos_id,
        );
        let _ = self
            .inner
            .update_pos(elem_id.compact(), new_pos_id.idlp(), true);
    }

    pub(crate) fn get(&self, index: usize, kind: IndexType) -> Option<&LoroValue> {
        if index >= self.len() {
            return None;
        }

        let item = self.inner.get_list_item_at(index, kind)?;
        let elem = item.pointed_by?;
        self.inner.elements().get(&elem).map(|x| &x.value)
    }

    /// See `InnerState::walk_user`.
    pub(crate) fn walk_user(
        &self,
        start: usize,
        direction: isize,
        f: impl FnMut(usize, CompactIdLp, &Element) -> bool,
    ) {
        self.inner.walk_user(start, direction, f)
    }

    pub(crate) fn get_list_item_index(&self, id: IdLp, kind: IndexType) -> Option<usize> {
        self.inner.get_list_item_index(id, kind)
    }

    pub(crate) fn get_elem_at_given_pos(
        &self,
        index: usize,
        kind: IndexType,
    ) -> Option<(CompactIdLp, &Element)> {
        self.inner.get_list_item_at(index, kind).and_then(|x| {
            x.pointed_by
                .map(|pointed_by| (pointed_by, self.inner.elements().get(&pointed_by).unwrap()))
        })
    }

    pub(crate) fn get_list_id_at(&self, index: usize, kind: IndexType) -> Option<ID> {
        self.inner.get_list_item_at(index, kind).map(|x| x.id.id())
    }

    pub(crate) fn get_elem_id_at(&self, index: usize, kind: IndexType) -> Option<CompactIdLp> {
        self.inner
            .get_list_item_at(index, kind)
            .and_then(|x| x.pointed_by)
    }

    pub(crate) fn convert_index(
        &self,
        index: usize,
        from: IndexType,
        to: IndexType,
    ) -> Option<usize> {
        let len = self.inner.len_kind(from);
        if index == len {
            return Some(self.inner.len_kind(to));
        }

        if index > len {
            return None;
        }

        let c = match from {
            IndexType::ForOp => self.inner.list().query::<OpLenQuery>(&index).unwrap(),
            IndexType::ForUser => self.inner.list().query::<UserLenQuery>(&index).unwrap(),
        };

        Some(self.inner.get_index_of(c.cursor.leaf, to) as usize)
    }

    pub(crate) fn get_list_item(&self, id: IdLp) -> Option<&ListItem> {
        self.inner.get_list_item_by_id(id)
    }

    /// Get the user index of elem
    ///
    /// If we cannot find the list item in the list, we will return None.
    pub(crate) fn get_index_of_elem(&self, elem_id: CompactIdLp) -> Option<usize> {
        let elem = self.inner.elements().get(&elem_id)?;
        self.inner.get_list_item_index(elem.pos, IndexType::ForUser)
    }

    /// Debug check the consistency between the list and the elements
    ///
    /// We need to ensure that:
    /// - Every element's pos is in the list, and it has a `pointed_by` value that points
    ///   back to the element
    /// - Every list item's `pointed_by` value points to an element in the elements, and
    ///   the element has the correct `pos` value
    #[cfg(any(debug_assertions, test))]
    #[allow(unused)]
    pub(crate) fn check_consistency(&self) {
        for (id, elem) in self.inner.elements().iter() {
            let item = self
                .get_list_item(id.to_id())
                .expect("Elem's pos should be in the list");
            assert_eq!(item.pointed_by.unwrap(), *id);
        }

        for item in self.inner.list().iter() {
            if let Some(elem_id) = item.pointed_by {
                let elem = self.inner.elements().get(&elem_id).unwrap();
                assert_eq!(elem.pos, item.id.idlp());
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &LoroValue> {
        self.inner.list().iter().filter_map(|list_item| {
            list_item
                .pointed_by
                .as_ref()
                .map(|elem_id| &self.inner.elements().get(elem_id).unwrap().value)
        })
    }

    pub fn iter_with_last_move_id_and_elem_id(
        &self,
    ) -> impl Iterator<Item = (IdFull, CompactIdLp, &LoroValue)> {
        self.inner.list().iter().filter_map(|list_item| {
            if let Some(elem_id) = list_item.pointed_by.as_ref() {
                let elem = self.inner.elements().get(elem_id).unwrap();
                Some((list_item.id, *elem_id, &elem.value))
            } else {
                None
            }
        })
    }

    pub fn len(&self) -> usize {
        self.inner.list().root_cache().user_len as usize
    }

    fn to_vec(&self) -> Vec<LoroValue> {
        self.iter().cloned().collect_vec()
    }

    pub(crate) fn get_index_of_id(&self, id: ID) -> Option<usize> {
        let mut user_index = 0;
        for item in self.list().iter() {
            if item.id.peer == id.peer && item.id.counter == id.counter {
                return Some(user_index);
            }

            user_index += if item.pointed_by.is_some() { 1 } else { 0 };
        }
        None
    }

    fn get_value_inner(&self) -> Vec<LoroValue> {
        let list = self
            .inner
            .list()
            .iter_with_filter(|x| (x.user_len > 0, 0))
            .filter_map(|(_, item)| {
                item.pointed_by
                    .map(|eid| self.elements()[&eid].value.clone())
            })
            .collect();
        list
    }

    pub(crate) fn get_list_item_id_at(&self, pos: usize) -> Option<IdFull> {
        let item = self.inner.get_list_item_at(pos, IndexType::ForUser);
        item.map(|x| x.id)
    }

    #[allow(unused)]
    fn check_get_child_index_correctly(&mut self) {
        let value = self.get_value();
        let list = value.into_list().unwrap();
        for (i, item) in list.iter().enumerate() {
            if let LoroValue::Container(c) = item {
                let child_index = self.get_child_index(c).expect("cannot find child index");
                assert_eq!(child_index.into_seq().unwrap(), i);
            }
        }
    }

    pub fn get_creator_at(&self, pos: usize) -> Option<PeerID> {
        self.inner
            .get_list_item_at(pos, IndexType::ForUser)
            .and_then(|x| x.pointed_by.map(|x| x.peer))
    }

    pub fn get_last_mover_at(&self, pos: usize) -> Option<PeerID> {
        self.inner
            .get_list_item_at(pos, IndexType::ForUser)
            .map(|x| x.id.peer)
    }

    pub fn get_last_editor_at(&self, pos: usize) -> Option<PeerID> {
        self.inner
            .get_list_item_at(pos, IndexType::ForUser)
            .and_then(|x| {
                x.pointed_by
                    .and_then(|x| self.inner.elements().get(&x).map(|x| x.value_id.peer))
            })
    }
}

impl MovableListState {
    /// Whether a forward (Linear/ImportGreaterUpdates) diff moves or sets an element
    /// that is not in this state.
    ///
    /// Such diffs only carry the fields an op touched and take the rest from the
    /// current element. If the element was deleted, its untouched fields must
    /// instead come from history via a Checkout-mode diff. This also protects
    /// against a diff mode/cache regression on honest concurrent moves (#1046),
    /// as well as forged ops targeting deleted elements.
    /// See `context/movable-list-op-validation.md`.
    pub(crate) fn references_absent_elem(
        &self,
        diff: &crate::delta::MovableListInnerDelta,
    ) -> bool {
        diff.elements.iter().any(|(elem_id, elem)| {
            (elem.pos.is_none() || elem.value_id.is_none())
                && !self.inner.elements().contains_key(elem_id)
        })
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        self.inner.estimated_heap_bytes()
    }
}

impl ContainerState for MovableListState {
    fn container_idx(&self) -> ContainerIdx {
        self.idx
    }

    fn is_state_empty(&self) -> bool {
        self.list().is_empty() && self.elements().is_empty()
    }

    fn validate_diff(&self, diff: &InternalDiff) -> LoroResult<()> {
        let InternalDiff::MovableList(diff) = diff else {
            unreachable!()
        };

        // List items are addressed by op index (dead items included).
        let mut cursor = 0usize;
        let mut projected = self.inner.len_kind(IndexType::ForOp);
        for item in diff.list.iter() {
            match item {
                DeltaItem::Retain { retain, .. } => {
                    cursor += retain;
                    if cursor > projected {
                        return Err(LoroError::DecodeError(
                            format!("movable list diff retains {cursor} items but state only has {projected}")
                                .into_boxed_str(),
                        ));
                    }
                }
                DeltaItem::Insert { insert, .. } => {
                    if cursor > projected {
                        return Err(LoroError::DecodeError(
                            format!("movable list diff inserts at {cursor} but state only has {projected}")
                                .into_boxed_str(),
                        ));
                    }
                    cursor += insert.len();
                    projected += insert.len();
                }
                DeltaItem::Delete { delete, .. } => {
                    if cursor + delete > projected {
                        return Err(LoroError::DecodeError(
                            format!("movable list diff deletes {delete} at {cursor} but state only has {projected}")
                                .into_boxed_str(),
                        ));
                    }
                    projected -= delete;
                }
            }
        }

        // Import callers recompute such diffs in Checkout mode first
        // (`DocState::needs_checkout_diff`); reaching here means that was skipped.
        if self.references_absent_elem(diff) {
            return Err(LoroError::internal(
                "movable list diff lacks the value or position of an element absent from state",
            ));
        }

        Ok(())
    }

    // How we apply the diff is coupled with the [DiffMode] we used to calculate the diff.
    // So be careful when you modify this function.
    #[instrument(skip_all)]
    fn apply_diff_and_convert(
        &mut self,
        diff: InternalDiff,
        DiffApplyContext { doc, mode }: DiffApplyContext,
    ) -> Diff {
        let InternalDiff::MovableList(mut diff) = diff else {
            unreachable!()
        };

        // let start_value = self.get_value();
        if cfg!(debug_assertions) {
            self.inner.check_consistency();
        }

        let mut event: ListDiff = DeltaRope::new();
        let mut maybe_moved: FxHashMap<CompactIdLp, (usize, LoroValue)> = FxHashMap::default();
        let need_compare = matches!(mode, DiffMode::Import);

        {
            // apply deletions and calculate `maybe_moved`
            let mut index = 0;
            for delta_item in diff.list.iter() {
                match delta_item {
                    DeltaItem::Retain {
                        retain,
                        attributes: _,
                    } => {
                        index += retain;
                    }
                    DeltaItem::Insert { .. } => {}
                    DeltaItem::Delete {
                        delete,
                        attributes: _,
                    } => {
                        let mut user_index = self
                            .convert_index(index, IndexType::ForOp, IndexType::ForUser)
                            .unwrap();
                        let user_index_end = self
                            .convert_index(index + delete, IndexType::ForOp, IndexType::ForUser)
                            .unwrap();
                        event.compose(
                            &DeltaRopeBuilder::new()
                                .retain(user_index, Default::default())
                                .delete(user_index_end - user_index)
                                .build(),
                        );
                        self.inner
                            .list_drain(index..index + delete, |elem_id, elem| {
                                maybe_moved.insert(elem_id, (user_index, elem.value.clone()));
                                if !matches!(mode, DiffMode::Checkout) {
                                    if let Some(new_elem) = diff.elements.get_mut(&elem_id) {
                                        if new_elem.value_id.is_none() {
                                            new_elem.value = elem.value.clone();
                                            new_elem.value_id = Some(elem.value_id);
                                            new_elem.value_updated = false;
                                        }

                                        if new_elem.pos.is_none() {
                                            new_elem.pos = Some(elem.pos);
                                        }
                                    }
                                }

                                user_index += 1;
                            });
                        assert_eq!(user_index, user_index_end);
                    }
                }
            }
        }

        {
            // apply list item changes
            let mut index = 0;
            for delta_item in diff.list.into_iter() {
                match delta_item {
                    DeltaItem::Retain {
                        retain,
                        attributes: _,
                    } => {
                        index += retain;
                    }
                    DeltaItem::Insert {
                        insert,
                        attributes: _,
                    } => {
                        let len = insert.len();
                        self.list_insert_batch(index, insert.into_iter());
                        index += len;
                    }
                    DeltaItem::Delete { .. } => {}
                }
            }
        }

        {
            let doc = &doc.upgrade().unwrap();
            // Apply element changes
            //
            // In this block, we need to handle the events generated from the following sources:
            //
            // - The change of elem's pos that activated the list item. This creates an insert event.
            // - The change of elem's value. This create a deletion and an insert event.
            //
            // It doesn't need to worry about the deletion of the list item, because it's handled by the list diff.

            for (elem_id, delta_item) in diff.elements.into_iter() {
                let crate::delta::ElementDelta {
                    pos,
                    value,
                    value_updated,
                    value_id,
                } = delta_item;
                // Element may be dropped after snapshot encoding,
                // so we need to check which kind of update we need to do

                match self.inner.elements().get(&elem_id).cloned() {
                    Some(elem) => {
                        // Update value if needed
                        if let Some(value_id) =
                            value_id.filter(|value_id| !need_compare || elem.value_id < *value_id)
                        {
                            if elem.value == value {
                                // Only the winning set op may have changed (e.g. a
                                // checkout past a later set of the same value):
                                // keep the value id accurate without an event, as
                                // for maps.
                                if elem.value_id != value_id {
                                    self.inner.update_value(elem_id, value, value_id);
                                }
                            } else {
                                maybe_moved.remove(&elem_id);
                                self.inner.update_value(elem_id, value.clone(), value_id);
                                let index = self.get_index_of_elem(elem_id);
                                if let Some(index) = index {
                                    event.compose(
                                        &DeltaRopeBuilder::new()
                                            .retain(index, Default::default())
                                            .delete(1)
                                            .insert(
                                                ArrayVec::from([ValueOrHandler::from_value(
                                                    value, doc,
                                                )]),
                                                ListDeltaMeta { from_move: false },
                                            )
                                            .build(),
                                    )
                                }
                            }
                        }

                        // Update pos if needed
                        if let Some(pos) = pos {
                            if elem.pos != pos && (!need_compare || elem.pos < pos) {
                                // don't need to update old list item, because it's handled by list diff already
                                let result = self.inner.update_pos(elem_id, pos, false);
                                let result = self.inner.convert_update_to_event_pos(result);
                                if let Some(new_index) = result.insert {
                                    let new_value =
                                        self.elements().get(&elem_id).unwrap().value.clone();
                                    let from_delete = if let Some((_elem_index, elem_old_value)) =
                                        maybe_moved.remove(&elem_id)
                                    {
                                        elem_old_value == new_value
                                    } else {
                                        false
                                    };
                                    let new_delta: ListDiff = DeltaRopeBuilder::new()
                                        .retain(new_index, Default::default())
                                        .insert(
                                            ArrayVec::from([ValueOrHandler::from_value(
                                                new_value, doc,
                                            )]),
                                            ListDeltaMeta {
                                                from_move: (result.delete.is_some()
                                                    && !value_updated)
                                                    || from_delete,
                                            },
                                        )
                                        .build();
                                    event.compose(&new_delta);
                                }
                                if let Some(del_index) = result.delete {
                                    event.compose(
                                        &DeltaRopeBuilder::new()
                                            .retain(del_index, Default::default())
                                            .delete(1)
                                            .build(),
                                    );
                                }
                                if !result.activate_new_list_item {
                                    // not matched list item found, remove directly
                                    self.inner.remove_elem_by_id(&elem_id);
                                }
                            }
                        }
                    }
                    None => {
                        // validate_diff rejects incomplete absent-element deltas.
                        // For elements drained above, the deletion phase preserves
                        // untouched fields before removing their state entry.
                        let result = self.create_new_elem(
                            elem_id,
                            pos.expect("validated new movable-list element must have a position"),
                            value.clone(),
                            value_id
                                .expect("validated new movable-list element must have a value id"),
                        );
                        // Composing events
                        let result = self.inner.convert_update_to_event_pos(result);
                        // Create event for pos change and value change
                        if let Some(index) = result.insert {
                            let from_delete = if let Some((_elem_index, elem_old_value)) =
                                maybe_moved.remove(&elem_id)
                            {
                                elem_old_value == value
                            } else {
                                false
                            };
                            event.compose(
                                &DeltaRopeBuilder::new()
                                    .retain(index, Default::default())
                                    .insert(
                                        ArrayVec::from([ValueOrHandler::from_value(value, doc)]),
                                        ListDeltaMeta {
                                            from_move: (result.delete.is_some() && !value_updated)
                                                || from_delete,
                                        },
                                    )
                                    .build(),
                            )
                        }
                        if let Some(index) = result.delete {
                            event.compose(
                                &DeltaRopeBuilder::new()
                                    .retain(index, Default::default())
                                    .delete(1)
                                    .build(),
                            );
                        }
                        if !result.activate_new_list_item {
                            // not matched list item found, remove directly
                            self.inner.remove_elem_by_id(&elem_id);
                        }
                    }
                }
            }
        }

        {
            // Remove redundant elements

            // We now know that the elements inside `maybe_moved` are actually deleted.
            // So we can safely remove them.
            let redundant = maybe_moved;
            for (elem_id, _) in redundant.iter() {
                self.inner.remove_elem_by_id(elem_id);
            }
        }

        // if cfg!(debug_assertions) {
        //     self.inner.check_consistency();
        //     let mut end_value = start_value.clone();
        //     end_value.apply_diff_shallow(&[Diff::List(event.clone())]);
        //     let cur_value = self.get_value();
        //     assert_eq!(
        //         end_value, cur_value,
        //         "start_value={:#?} event={:#?} new_state={:#?} but the end_value={:#?}",
        //         start_value, event, cur_value, end_value
        //     );
        //     self.check_get_child_index_correctly();
        // }

        Diff::List(event)
    }

    // How we apply the diff is coupled with the [DiffMode] we used to calculate the diff.
    // So be careful when you modify this function.
    fn undo_record(&mut self, _diff: &InternalDiff) -> super::undo_log::StateUndo {
        // Recorded while the diff is applied; see `finish_undo_record`.
        self.inner.start_undo();
        super::undo_log::StateUndo::MovableList(MovableListUndo::default())
    }

    fn finish_undo_record(&mut self, undo: &mut super::undo_log::StateUndo) {
        if let super::undo_log::StateUndo::MovableList(record) = undo {
            record.0 = self.inner.take_undo();
        }
    }

    fn apply_undo(&mut self, undo: super::undo_log::StateUndo) {
        let super::undo_log::StateUndo::MovableList(record) = undo else {
            unreachable!()
        };
        self.inner.apply_undo(record.0);
        if cfg!(debug_assertions) {
            self.inner.check_consistency();
        }
    }

    fn apply_diff(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> LoroResult<()> {
        let InternalDiff::MovableList(mut diff) = diff else {
            unreachable!()
        };
        let mode = ctx.mode;
        if cfg!(debug_assertions) {
            self.inner.check_consistency();
        }
        let mut maybe_moved: rustc_hash::FxHashSet<CompactIdLp> = Default::default();
        let need_compare = matches!(mode, DiffMode::Import);

        {
            let mut index = 0;
            for delta_item in diff.list.iter() {
                match delta_item {
                    DeltaItem::Retain { retain, .. } => index += retain,
                    DeltaItem::Insert { .. } => {}
                    DeltaItem::Delete { delete, .. } => {
                        self.inner
                            .list_drain(index..index + delete, |elem_id, elem| {
                                maybe_moved.insert(elem_id);
                                if !matches!(mode, DiffMode::Checkout) {
                                    if let Some(new_elem) = diff.elements.get_mut(&elem_id) {
                                        if new_elem.value_id.is_none() {
                                            new_elem.value = elem.value.clone();
                                            new_elem.value_id = Some(elem.value_id);
                                            new_elem.value_updated = false;
                                        }
                                        if new_elem.pos.is_none() {
                                            new_elem.pos = Some(elem.pos);
                                        }
                                    }
                                }
                            });
                    }
                }
            }
        }

        {
            let mut index = 0;
            for delta_item in diff.list.into_iter() {
                match delta_item {
                    DeltaItem::Retain { retain, .. } => index += retain,
                    DeltaItem::Insert { insert, .. } => {
                        let len = insert.len();
                        self.list_insert_batch(index, insert.into_iter());
                        index += len;
                    }
                    DeltaItem::Delete { .. } => {}
                }
            }
        }

        for (elem_id, delta_item) in diff.elements.into_iter() {
            let crate::delta::ElementDelta {
                pos,
                value,
                value_updated: _,
                value_id,
            } = delta_item;
            match self.inner.elements().get(&elem_id).cloned() {
                Some(elem) => {
                    if let Some(value_id) =
                        value_id.filter(|value_id| !need_compare || elem.value_id < *value_id)
                    {
                        if elem.value == value {
                            if elem.value_id != value_id {
                                self.inner.update_value(elem_id, value, value_id);
                            }
                        } else {
                            maybe_moved.remove(&elem_id);
                            self.inner.update_value(elem_id, value, value_id);
                        }
                    }

                    if let Some(pos) = pos {
                        if elem.pos != pos && (!need_compare || elem.pos < pos) {
                            let result = self.inner.update_pos(elem_id, pos, false);
                            if result.new_list_item_leaf.is_some() {
                                maybe_moved.remove(&elem_id);
                            }
                            if !result.activate_new_list_item {
                                self.inner.remove_elem_by_id(&elem_id);
                            }
                        }
                    }
                }
                None => {
                    let result = self.create_new_elem(
                        elem_id,
                        pos.expect("validated new movable-list element must have a position"),
                        value,
                        value_id.expect("validated new movable-list element must have a value id"),
                    );
                    if result.new_list_item_leaf.is_some() {
                        maybe_moved.remove(&elem_id);
                    }
                    if !result.activate_new_list_item {
                        self.inner.remove_elem_by_id(&elem_id);
                    }
                }
            }
        }

        for elem_id in maybe_moved.iter() {
            self.inner.remove_elem_by_id(elem_id);
        }

        Ok(())
    }

    #[instrument(skip_all)]
    fn apply_local_op(&mut self, op: &RawOp, _: &Op) -> LoroResult<ApplyLocalOpReturn> {
        let mut ans: ApplyLocalOpReturn = Default::default();
        match op.content.as_list().unwrap() {
            ListOp::Insert { slice, pos } => match slice {
                ListSlice::RawData(list) => {
                    for (i, x) in list.as_ref().iter().enumerate() {
                        let elem_id = op.idlp().inc(i as i32).try_into().unwrap();
                        let pos_id = op.id_full().inc(i as i32);
                        self.inner.insert_list_item(*pos + i, pos_id);
                        let _ = self.create_new_elem(
                            elem_id,
                            pos_id.idlp(),
                            x.clone(),
                            elem_id.to_id(),
                        );
                    }
                }
                _ => unreachable!(),
            },
            ListOp::Delete(span) => {
                self.inner
                    .list_drain(span.start() as usize..span.end() as usize, |_, elem| {
                        if let Some(c) = elem.value.as_container() {
                            ans.deleted_containers.push(c.clone());
                        }
                    });
            }
            ListOp::Move { from, to, elem_id } => {
                self.mov(
                    *from as usize,
                    *to as usize,
                    *elem_id,
                    op.id_full(),
                    IndexType::ForOp,
                );
            }
            ListOp::Set { elem_id, value } => {
                let old_value =
                    self.inner
                        .update_value(elem_id.compact(), value.clone(), op.idlp());
                if let Some(LoroValue::Container(c)) = old_value {
                    ans.deleted_containers.push(c);
                }
            }
            ListOp::StyleStart { .. } | ListOp::StyleEnd => unreachable!(),
        }

        Ok(ans)
    }

    fn to_diff(&mut self, doc: &Weak<LoroDocInner>) -> Diff {
        let doc = &doc.upgrade().unwrap();
        Diff::List(
            DeltaRopeBuilder::new()
                .insert_many(
                    self.to_vec()
                        .into_iter()
                        .map(|v| ValueOrHandler::from_value(v, doc)),
                    Default::default(),
                )
                .build(),
        )
    }

    fn get_value(&mut self) -> LoroValue {
        let list = self.get_value_inner();
        LoroValue::List(list.into())
    }

    /// Get the index of the child container
    fn get_child_index(&self, id: &ContainerID) -> Option<Index> {
        self.inner
            .get_child_index(id, IndexType::ForUser)
            .map(Index::Seq)
    }

    fn contains_child(&self, id: &ContainerID) -> bool {
        self.inner.contains_child_container(id)
    }

    #[allow(unused)]
    fn get_child_containers(&self) -> Vec<ContainerID> {
        self.inner
            .child_container_to_elem()
            .iter()
            .filter_map(|(c, elem_id)| {
                let elem = self.elements().get(elem_id)?;
                if elem.value.as_container() != Some(c) {
                    None
                } else {
                    Some(c.clone())
                }
            })
            .collect_vec()
    }

    fn fork(&self, _config: &Configure) -> Self {
        self.clone()
    }
}

#[columnar(vec, ser, de, iterable)]
#[derive(Debug, Clone)]
struct EncodedId {
    #[columnar(strategy = "DeltaRle")]
    peer_idx: usize,
    #[columnar(strategy = "DeltaRle")]
    lamport: u32,
}

#[columnar(vec, ser, de, iterable)]
#[derive(Debug, Clone, Copy)]
struct EncodedItemForFastSnapshot {
    #[columnar(strategy = "DeltaRle")]
    invisible_list_item: usize,
    #[columnar(strategy = "BoolRle")]
    pos_id_eq_elem_id: bool,
    #[columnar(strategy = "BoolRle")]
    elem_id_eq_last_set_id: bool,
}

#[columnar(vec, ser, de, iterable)]
#[derive(Debug, Clone)]
struct EncodedIdFull {
    #[columnar(strategy = "DeltaRle")]
    peer_idx: usize,
    #[columnar(strategy = "DeltaRle")]
    counter: i32,
    #[columnar(strategy = "DeltaRle")]
    lamport_sub_counter: i32,
}

#[columnar(ser, de)]
struct EncodedFastSnapshot {
    #[columnar(class = "vec", iter = "EncodedItemForFastSnapshot")]
    items: Vec<EncodedItemForFastSnapshot>,
    #[columnar(class = "vec", iter = "EncodedIdFull")]
    list_item_ids: Vec<EncodedIdFull>,
    #[columnar(class = "vec", iter = "EncodedId")]
    elem_ids: Vec<EncodedId>,
    #[columnar(class = "vec", iter = "EncodedId")]
    last_set_ids: Vec<EncodedId>,
}

mod snapshot {
    use loro_common::{IdFull, IdLp, PeerID};

    use crate::{
        encoding::value_register::ValueRegister,
        state::{
            decode_lamport_from_delta, decode_peer_from_table, decode_peer_table,
            state_decode_error, ContainerCreationContext, ContainerState, FastStateSnapshot,
        },
    };

    use super::{
        inner::PushElemInfo, EncodedFastSnapshot, EncodedId, EncodedIdFull,
        EncodedItemForFastSnapshot, MovableListState,
    };

    impl FastStateSnapshot for MovableListState {
        /// Encodes the MovableListState into a compact binary format for fast snapshot storage and retrieval.
        ///
        /// The encoding format consists of:
        /// 1. The full value of the MovableListState, encoded using postcard serialization.
        /// 2. A series of EncodedItemForFastSnapshot structs representing each visible list item:
        ///    - invisible_list_item: Count of invisible items before this item (RLE encoded)
        ///    - pos_id_eq_elem_id: Boolean indicating if position ID equals element ID (RLE encoded)
        ///    - elem_id_eq_last_set_id: Boolean indicating if element ID equals last set ID (RLE encoded)
        /// 3. A series of EncodedIdFull structs for list item IDs:
        ///    - peer_idx: Index of the peer ID in a value register (delta-RLE encoded)
        ///    - counter: Operation counter (delta-RLE encoded)
        ///    - lamport: Lamport timestamp (delta-RLE encoded)
        /// 4. EncodedId structs for element IDs (when different from position ID)
        /// 5. EncodedId structs for last set IDs (when different from element ID)
        /// 6. A list of unique peer IDs used in the encoding
        fn encode_snapshot_fast<W: std::io::prelude::Write>(&mut self, mut w: W) {
            let value = self.get_value().into_list().unwrap();
            crate::state::value_decode::encode_list(&value, &mut w).unwrap();
            let mut peers: ValueRegister<PeerID> = ValueRegister::new();
            let len = self.len();
            let mut items = Vec::with_capacity(len);
            // starts with a sentinel value. The num of `invisible_list_item` may be updated later
            items.push(EncodedItemForFastSnapshot {
                pos_id_eq_elem_id: true,
                invisible_list_item: 0,
                elem_id_eq_last_set_id: true,
            });

            let mut list_item_ids = Vec::with_capacity(self.len());
            let mut elem_ids = Vec::new();
            let mut last_set_ids = Vec::new();
            for item in self.list().iter() {
                if let Some(elem_id) = item.pointed_by {
                    let elem = self.elements().get(&elem_id).unwrap();
                    let elem_eq_list_item = elem_id.to_id() == item.id.idlp();
                    let elem_id_eq_last_set_id = elem.value_id.compact() == elem_id;
                    items.push(EncodedItemForFastSnapshot {
                        invisible_list_item: 0,
                        pos_id_eq_elem_id: elem_eq_list_item,
                        elem_id_eq_last_set_id,
                    });

                    list_item_ids.push(super::EncodedIdFull {
                        peer_idx: peers.register(&item.id.peer),
                        counter: item.id.counter,
                        lamport_sub_counter: (item.id.lamport as i32 - item.id.counter),
                    });
                    if !elem_eq_list_item {
                        elem_ids.push(super::EncodedId {
                            peer_idx: peers.register(&elem_id.peer),
                            lamport: elem_id.lamport.get(),
                        })
                    }
                    if !elem_id_eq_last_set_id {
                        last_set_ids.push(super::EncodedId {
                            peer_idx: peers.register(&elem.value_id.peer),
                            lamport: elem.value_id.lamport,
                        })
                    }
                } else {
                    items.last_mut().unwrap().invisible_list_item += 1;
                    list_item_ids.push(super::EncodedIdFull {
                        peer_idx: peers.register(&item.id.peer),
                        counter: item.id.counter,
                        lamport_sub_counter: (item.id.lamport as i32 - item.id.counter),
                    });
                }
            }

            let peers = peers.unwrap_vec();
            leb128::write::unsigned(&mut w, peers.len() as u64).unwrap();
            for peer in peers {
                w.write_all(&peer.to_le_bytes()).unwrap();
            }

            let v = serde_columnar::to_vec(&EncodedFastSnapshot {
                items,
                list_item_ids,
                elem_ids,
                last_set_ids,
            })
            .unwrap();
            w.write_all(&v).unwrap();
        }

        fn decode_value(bytes: &[u8]) -> loro_common::LoroResult<(loro_common::LoroValue, &[u8])> {
            crate::state::value_decode::decode_collection(bytes, false)
        }

        fn decode_snapshot_fast(
            idx: crate::container::idx::ContainerIdx,
            (list_value, mut bytes): (loro_common::LoroValue, &[u8]),
            _ctx: ContainerCreationContext,
        ) -> loro_common::LoroResult<Self>
        where
            Self: Sized,
        {
            let peers = decode_peer_table(&mut bytes, "Decode movable list state failed")?;

            let mut ans = MovableListState::new(idx);

            let iters =
                serde_columnar::iter_from_bytes::<EncodedFastSnapshot>(bytes).map_err(|err| {
                    state_decode_error(format!(
                        "Decode movable list state failed: invalid metadata: {err}"
                    ))
                })?;
            let mut elem_iter = iters.elem_ids;
            let item_iter = iters.items;
            let mut list_item_id_iter = iters.list_item_ids;
            let mut last_set_id_iter = iters.last_set_ids;
            let mut is_first = true;

            let list_value = list_value.into_list().map_err(|_| {
                state_decode_error("Decode movable list state failed: value is not a list")
            })?;
            let mut list_value_iter = list_value.iter();
            for item in item_iter {
                let EncodedItemForFastSnapshot {
                    invisible_list_item,
                    pos_id_eq_elem_id,
                    elem_id_eq_last_set_id,
                } = item.map_err(|err| {
                    state_decode_error(format!(
                        "Decode movable list state failed: invalid item: {err}"
                    ))
                })?;

                if !is_first {
                    let EncodedIdFull {
                        peer_idx,
                        counter,
                        lamport_sub_counter,
                    } = list_item_id_iter
                        .next()
                        .ok_or_else(|| {
                            state_decode_error(
                                "Decode movable list state failed: missing list item id",
                            )
                        })?
                        .map_err(|err| {
                            state_decode_error(format!(
                                "Decode movable list state failed: invalid list item id: {err}"
                            ))
                        })?;
                    let peer = decode_peer_from_table(
                        &peers,
                        peer_idx,
                        "Decode movable list state failed",
                    )?;
                    let id_full = IdFull::new(
                        peer,
                        counter,
                        decode_lamport_from_delta(
                            counter,
                            lamport_sub_counter,
                            "Decode movable list state failed",
                        )?,
                    );
                    let elem_id = if pos_id_eq_elem_id {
                        id_full.idlp()
                    } else {
                        let EncodedId { peer_idx, lamport } = elem_iter
                            .next()
                            .ok_or_else(|| {
                                state_decode_error(
                                    "Decode movable list state failed: missing element id",
                                )
                            })?
                            .map_err(|err| {
                                state_decode_error(format!(
                                    "Decode movable list state failed: invalid element id: {err}"
                                ))
                            })?;
                        IdLp::new(
                            decode_peer_from_table(
                                &peers,
                                peer_idx,
                                "Decode movable list state failed",
                            )?,
                            lamport,
                        )
                    };

                    let last_set_id = if elem_id_eq_last_set_id {
                        elem_id
                    } else {
                        let EncodedId { peer_idx, lamport } = last_set_id_iter
                            .next()
                            .ok_or_else(|| {
                                state_decode_error(
                                    "Decode movable list state failed: missing last set id",
                                )
                            })?
                            .map_err(|err| {
                                state_decode_error(format!(
                                    "Decode movable list state failed: invalid last set id: {err}"
                                ))
                            })?;
                        IdLp::new(
                            decode_peer_from_table(
                                &peers,
                                peer_idx,
                                "Decode movable list state failed",
                            )?,
                            lamport,
                        )
                    };

                    let value = list_value_iter.next().ok_or_else(|| {
                        state_decode_error("Decode movable list state failed: missing list value")
                    })?;
                    ans.inner.push_inner(
                        id_full,
                        Some(PushElemInfo {
                            elem_id: elem_id.compact(),
                            value: value.clone(),
                            last_set_id,
                        }),
                    )
                }

                is_first = false;
                for _ in 0..invisible_list_item {
                    let EncodedIdFull {
                        peer_idx,
                        counter,
                        lamport_sub_counter,
                    } = list_item_id_iter
                        .next()
                        .ok_or_else(|| {
                            state_decode_error(
                                "Decode movable list state failed: missing invisible list item id",
                            )
                        })?
                        .map_err(|err| {
                            state_decode_error(format!(
                                "Decode movable list state failed: invalid invisible list item id: {err}"
                            ))
                        })?;
                    let peer = decode_peer_from_table(
                        &peers,
                        peer_idx,
                        "Decode movable list state failed",
                    )?;
                    let id_full = IdFull::new(
                        peer,
                        counter,
                        decode_lamport_from_delta(
                            counter,
                            lamport_sub_counter,
                            "Decode movable list state failed",
                        )?,
                    );
                    ans.inner.push_inner(id_full, None);
                }
            }

            if is_first {
                return Err(state_decode_error(
                    "Decode movable list state failed: missing sentinel item",
                ));
            }
            if elem_iter
                .next()
                .transpose()
                .map_err(|err| {
                    state_decode_error(format!(
                        "Decode movable list state failed: invalid extra element id: {err}"
                    ))
                })?
                .is_some()
            {
                return Err(state_decode_error(
                    "Decode movable list state failed: unused element id",
                ));
            }
            if list_item_id_iter
                .next()
                .transpose()
                .map_err(|err| {
                    state_decode_error(format!(
                        "Decode movable list state failed: invalid extra list item id: {err}"
                    ))
                })?
                .is_some()
            {
                return Err(state_decode_error(
                    "Decode movable list state failed: unused list item id",
                ));
            }
            if last_set_id_iter
                .next()
                .transpose()
                .map_err(|err| {
                    state_decode_error(format!(
                        "Decode movable list state failed: invalid extra last set id: {err}"
                    ))
                })?
                .is_some()
            {
                return Err(state_decode_error(
                    "Decode movable list state failed: unused last set id",
                ));
            }
            if list_value_iter.next().is_some() {
                return Err(state_decode_error(
                    "Decode movable list state failed: unused list value",
                ));
            }

            Ok(ans)
        }
    }

    #[cfg(test)]
    mod test {

        use loro_common::{CompactIdLp, ContainerID, LoroValue, ID};

        use crate::container::idx::ContainerIdx;

        use super::*;

        #[test]
        fn test_movable_list_snapshot() {
            let mut list = MovableListState::new(ContainerIdx::from_index_and_type(
                0,
                loro_common::ContainerType::MovableList,
            ));

            list.inner.insert_list_item(0, IdFull::new(9, 9, 9));
            list.inner.insert_list_item(1, IdFull::new(0, 0, 0));
            let _ = list.create_new_elem(
                CompactIdLp::new(10, 10),
                IdLp {
                    lamport: 0,
                    peer: 0,
                },
                LoroValue::Container(ContainerID::new_normal(
                    ID::new(10, 10),
                    loro_common::ContainerType::Text,
                )),
                IdLp {
                    lamport: 1,
                    peer: 2,
                },
            );
            list.inner.insert_list_item(2, IdFull::new(1, 1, 1));
            list.inner.insert_list_item(3, IdFull::new(2, 2, 2));
            list.inner.insert_list_item(4, IdFull::new(3, 3, 3));
            let _ = list.create_new_elem(
                CompactIdLp::new(3, 8),
                IdLp {
                    lamport: 3,
                    peer: 3,
                },
                LoroValue::String("abc".into()),
                IdLp {
                    lamport: 4,
                    peer: 5,
                },
            );

            let mut bytes = Vec::new();
            list.encode_snapshot_fast(&mut bytes);
            assert!(bytes.len() <= 117, "{}", bytes.len());

            let (v, bytes) = MovableListState::decode_value(&bytes).unwrap();
            assert_eq!(
                v,
                vec![
                    LoroValue::Container(ContainerID::new_normal(
                        ID::new(10, 10),
                        loro_common::ContainerType::Text,
                    )),
                    LoroValue::String("abc".into()),
                ]
                .into()
            );
            let mut list2 = MovableListState::decode_snapshot_fast(
                ContainerIdx::from_index_and_type(0, loro_common::ContainerType::MovableList),
                (v.clone(), bytes),
                ContainerCreationContext {
                    configure: &Default::default(),
                    peer: 0,
                },
            )
            .unwrap();
            assert_eq!(&list2.get_value(), &v);
            assert_eq!(&list.inner, &list2.inner);
        }

        #[test]
        fn test_movable_list_snapshot_size() {
            let mut list = MovableListState::new(ContainerIdx::from_index_and_type(
                0,
                loro_common::ContainerType::MovableList,
            ));

            list.inner.insert_list_item(0, IdFull::new(0, 0, 0));
            let _ = list.create_new_elem(
                CompactIdLp::new(0, 0),
                IdLp {
                    lamport: 0,
                    peer: 0,
                },
                LoroValue::I64(0),
                IdLp {
                    lamport: 0,
                    peer: 0,
                },
            );

            list.inner.insert_list_item(1, IdFull::new(0, 1, 1));
            let _ = list.create_new_elem(
                CompactIdLp::new(0, 1),
                IdLp {
                    peer: 0,
                    lamport: 1,
                },
                LoroValue::I64(0),
                IdLp {
                    peer: 0,
                    lamport: 1,
                },
            );

            let mut bytes = Vec::new();
            list.encode_snapshot_fast(&mut bytes);
            assert!(bytes.len() <= 42, "{}", bytes.len());

            list.inner.insert_list_item(2, IdFull::new(0, 1, 2));
            let _ = list.create_new_elem(
                CompactIdLp::new(0, 2),
                IdLp {
                    peer: 0,
                    lamport: 2,
                },
                LoroValue::I64(0),
                IdLp {
                    peer: 0,
                    lamport: 2,
                },
            );
            let mut bytes = Vec::new();
            list.encode_snapshot_fast(&mut bytes);
            assert!(bytes.len() <= 47, "{}", bytes.len());
        }

        #[test]
        fn movable_list_fast_snapshot_rejects_corrupt_state_metadata() {
            let idx = ContainerIdx::from_index_and_type(0, loro_common::ContainerType::MovableList);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };

            assert!(MovableListState::decode_snapshot_fast(
                idx,
                (Vec::<LoroValue>::new().into(), &[1]),
                ctx,
            )
            .is_err());

            let mut list = MovableListState::new(idx);
            let mut bytes = Vec::new();
            list.encode_snapshot_fast(&mut bytes);
            let (_, state_bytes) = MovableListState::decode_value(&bytes).unwrap();
            assert!(MovableListState::decode_snapshot_fast(
                idx,
                (vec![LoroValue::I64(1)].into(), state_bytes),
                ctx,
            )
            .is_err());
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{loro::ExportMode, HandlerTrait, LoroDoc, ToJson};
    use serde_json::json;

    #[test]
    fn missing_element_fields_require_checkout_diff() {
        let list = MovableListState::new(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::MovableList,
        ));
        let id = IdLp::new(1, 0);
        for pos in [None, Some(id)] {
            for value_id in [None, Some(id)] {
                let diff = crate::delta::MovableListInnerDelta {
                    list: Default::default(),
                    elements: [(
                        id.compact(),
                        crate::delta::ElementDelta {
                            pos,
                            value: LoroValue::Null,
                            value_updated: true,
                            value_id,
                        },
                    )]
                    .into_iter()
                    .collect(),
                };
                let incomplete = pos.is_none() || value_id.is_none();
                assert_eq!(list.references_absent_elem(&diff), incomplete);
                assert_eq!(
                    list.validate_diff(&InternalDiff::MovableList(diff))
                        .is_err(),
                    incomplete
                );
            }
        }
    }

    #[test]
    fn partial_element_diff_requires_retained_element_state() {
        let mut list = MovableListState::new(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::MovableList,
        ));
        let id = IdFull::new(1, 0, 0);
        list.inner.insert_list_item(0, id);
        let _ = list.create_new_elem(id.idlp().compact(), id.idlp(), LoroValue::Null, id.idlp());
        for (pos, value_id) in [(Some(IdLp::new(2, 1)), None), (None, Some(IdLp::new(2, 1)))] {
            let diff = crate::delta::MovableListInnerDelta {
                list: Default::default(),
                elements: [(
                    id.idlp().compact(),
                    crate::delta::ElementDelta {
                        pos,
                        value: LoroValue::Null,
                        value_updated: value_id.is_some(),
                        value_id,
                    },
                )]
                .into_iter()
                .collect(),
            };
            assert!(!list.references_absent_elem(&diff));
            list.validate_diff(&InternalDiff::MovableList(diff))
                .unwrap();
        }
    }

    /// `walk_user` from every index, both ways, matches indexed lookups,
    /// including with dead items (left by moves) between elements.
    #[test]
    fn walk_user_matches_indexed_lookup_with_dead_items() {
        let doc = crate::LoroDoc::new_auto_commit();
        let list = doc.get_movable_list("list");
        for i in 0..12 {
            list.push(LoroValue::I64(i)).unwrap();
        }
        for (from, to) in [(0, 5), (7, 1), (11, 0), (3, 9), (6, 6)] {
            list.mov(from, to).unwrap();
        }
        doc.commit_then_renew();
        let state = doc.app_state();
        let mut state = state.lock();
        let idx = list.idx();
        state.with_state(idx, |s| {
            let s = s.as_movable_list_state().unwrap();
            let n = s.len();
            for start in 0..n {
                for direction in [-1isize, 1] {
                    let mut walked = Vec::new();
                    s.walk_user(start, direction, |i, id, _| {
                        walked.push((i, id));
                        true
                    });
                    let expected: Vec<_> = if direction > 0 {
                        (start..n).collect()
                    } else {
                        (0..=start).rev().collect()
                    };
                    let expected: Vec<_> = expected
                        .into_iter()
                        .map(|i| (i, s.get_elem_id_at(i, IndexType::ForUser).unwrap()))
                        .collect();
                    assert_eq!(walked, expected, "start {start} direction {direction}");
                }
            }
        });
    }

    #[test]
    fn basic_handler_ops() {
        let doc = LoroDoc::new_auto_commit();
        let list = doc.get_movable_list("list");
        list.insert(0, 0).unwrap();
        list.insert(1, 1).unwrap();
        list.insert(2, 2).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([0, 1, 2]));
        list.mov(0, 1).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([1, 0, 2]));
        list.mov(2, 0).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([2, 1, 0]));
        list.delete(0, 2).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([0]));
        list.insert(0, 9).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([9, 0]));
        list.delete(0, 2).unwrap();
        assert_eq!(list.get_value().to_json_value(), json!([]));
    }

    #[test]
    fn basic_sync() {
        let doc = LoroDoc::new_auto_commit();
        let list = doc.get_movable_list("list");
        list.insert(0, 1).unwrap();
        list.insert(1, 0).unwrap();
        list.mov(0, 1).unwrap();
        {
            let doc_b = LoroDoc::new_auto_commit();
            doc_b
                .import(&doc.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            assert_eq!(
                doc_b.get_deep_value().to_json_value(),
                json!({
                    "list": [0, 1]
                })
            );
        }
        list.mov(1, 0).unwrap();
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": [1, 0]
            })
        );
        {
            let doc_b = LoroDoc::new_auto_commit();
            doc_b
                .import(&doc.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            assert_eq!(
                doc_b.get_deep_value().to_json_value(),
                json!({
                    "list": [1, 0]
                })
            );
        }
        list.mov(0, 1).unwrap();
        list.insert(2, 3).unwrap();
        list.set(2, 2).unwrap();
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": [0, 1, 2]
            })
        );
        {
            let doc_b = LoroDoc::new_auto_commit();
            doc_b
                .import(&doc.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            assert_eq!(
                doc_b.get_deep_value().to_json_value(),
                json!({
                    "list": [0, 1, 2]
                })
            );
        }
        {
            let doc_b = LoroDoc::new_auto_commit();
            doc_b
                .import(&doc.export(ExportMode::Snapshot).unwrap())
                .unwrap();
            assert_eq!(
                doc_b.get_deep_value().to_json_value(),
                json!({
                    "list": [0, 1, 2]
                })
            );
        }
    }
}
