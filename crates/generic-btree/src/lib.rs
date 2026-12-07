#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

use core::{fmt::Debug, ops::Range};
use std::collections::VecDeque;
use std::ops::AddAssign;
use std::{cmp::Ordering, mem::take, ops::RangeBounds};

pub(crate) use heapless::Vec as HeaplessVec;
use itertools::Itertools;
use rle::{CanRemove, TryInsert};
use thunderdome::Arena;
use thunderdome::Index as RawArenaIndex;

pub use generic_impl::*;

use crate::rle::{HasLength, Mergeable, Sliceable};

mod generic_impl;
pub mod iter;

pub mod rle;

#[cfg(target_arch = "wasm32")]
mod compact_sort {
    use core::cmp::Ordering;

    #[inline(never)]
    fn heapsort_impl(len: usize, op: &mut dyn FnMut(usize, usize, bool) -> Ordering) {
        if len <= 1 {
            return;
        }
        if len <= 16 {
            for i in 1..len {
                let mut j = i;
                while j > 0 && op(j - 1, j, false) == Ordering::Greater {
                    op(j - 1, j, true);
                    j -= 1;
                }
            }
            return;
        }
        fn sift_down(
            mut root: usize,
            end: usize,
            op: &mut dyn FnMut(usize, usize, bool) -> Ordering,
        ) {
            loop {
                let left = root * 2 + 1;
                if left >= end {
                    break;
                }
                let mut largest = root;
                if op(largest, left, false) == Ordering::Less {
                    largest = left;
                }
                let right = left + 1;
                if right < end && op(largest, right, false) == Ordering::Less {
                    largest = right;
                }
                if largest == root {
                    break;
                }
                op(root, largest, true);
                root = largest;
            }
        }
        for start in (0..len / 2).rev() {
            sift_down(start, len, op);
        }
        for end in (1..len).rev() {
            op(0, end, true);
            sift_down(0, end, op);
        }
    }

    #[inline]
    pub fn sort_unstable_by_key<T, K: Ord, F>(slice: &mut [T], mut f: F)
    where
        F: FnMut(&T) -> K,
    {
        heapsort_impl(slice.len(), &mut |i, j, swap| {
            if swap {
                slice.swap(i, j);
                Ordering::Equal
            } else {
                f(&slice[i]).cmp(&f(&slice[j]))
            }
        });
    }
}

#[inline]
fn sort_by_key_compact<T, K: Ord, F>(slice: &mut [T], f: F)
where
    F: FnMut(&T) -> K,
{
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_by_key(f);
    #[cfg(target_arch = "wasm32")]
    compact_sort::sort_unstable_by_key(slice, f);
}

#[inline]
fn sort_unstable_by_key_compact<T, K: Ord, F>(slice: &mut [T], f: F)
where
    F: FnMut(&T) -> K,
{
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_unstable_by_key(f);
    #[cfg(target_arch = "wasm32")]
    compact_sort::sort_unstable_by_key(slice, f);
}

pub type HeapVec<T> = Vec<T>;

const MAX_CHILDREN_NUM: usize = 12;

/// `Elem` should has length. `offset` in search result should always >= `Elem.rle_len()`
pub trait BTreeTrait {
    /// Sometime an [Elem] with length of 0, but it's not empty.
    ///
    /// The empty [Elem]s are the ones that can be safely ignored.
    type Elem: Debug + HasLength + Sliceable + Mergeable + TryInsert + CanRemove;
    type Cache: Debug + Default + Clone + Eq;
    type CacheDiff: Debug + Default + CanRemove;
    // Whether we should use cache diff by default
    const USE_DIFF: bool = true;

    /// If diff.is_some, return value should be some too
    fn calc_cache_internal(cache: &mut Self::Cache, caches: &[Child<Self>]) -> Self::CacheDiff;
    fn apply_cache_diff(cache: &mut Self::Cache, diff: &Self::CacheDiff);
    fn merge_cache_diff(diff1: &mut Self::CacheDiff, diff2: &Self::CacheDiff);
    fn get_elem_cache(elem: &Self::Elem) -> Self::Cache;
    fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff;
    fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff;
}

pub trait Query<B: BTreeTrait> {
    type QueryArg: Clone;

    fn init(target: &Self::QueryArg) -> Self;

    fn find_node(&mut self, target: &Self::QueryArg, child_caches: &[Child<B>]) -> FindResult;

    /// Confirm the search result and returns (offset, found)
    ///
    /// If elem is not target, `found=false`
    fn confirm_elem(&mut self, q: &Self::QueryArg, elem: &B::Elem) -> (usize, bool);
}

struct InternalTree<C> {
    /// internal nodes
    in_nodes: Arena<RawNode<C>>,
    /// root is always a internal node
    /// TODO: we may use a constant as root index
    root: ArenaIndex,
    root_cache: C,
}

impl<C: Clone> Clone for InternalTree<C> {
    fn clone(&self) -> Self {
        Self {
            in_nodes: self.in_nodes.clone(),
            root: self.root,
            root_cache: self.root_cache.clone(),
        }
    }
}

pub struct BTree<B: BTreeTrait> {
    internal: InternalTree<B::Cache>,
    /// leaf nodes
    leaf_nodes: Arena<LeafNode<B::Elem>>,
}

impl<Elem: Clone, B: BTreeTrait<Elem = Elem>> Clone for BTree<B> {
    fn clone(&self) -> Self {
        Self {
            internal: self.internal.clone(),
            leaf_nodes: self.leaf_nodes.clone(),
        }
    }
}

pub struct FindResult {
    pub index: usize,
    pub offset: usize,
    pub found: bool,
}

impl FindResult {
    pub fn new_found(index: usize, offset: usize) -> Self {
        Self {
            index,
            offset,
            found: true,
        }
    }

    pub fn new_missing(index: usize, offset: usize) -> Self {
        Self {
            index,
            offset,
            found: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Idx {
    pub arena: ArenaIndex,
    pub arr: u8,
}

impl Idx {
    pub fn new(arena: ArenaIndex, arr: u8) -> Self {
        Self { arena, arr }
    }
}

type NodePath = HeaplessVec<Idx, 10>;

#[derive(Debug, Clone, PartialEq, Eq, Copy, Hash)]
pub struct Cursor {
    pub leaf: LeafIndex,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub struct QueryResult {
    pub cursor: Cursor,
    pub found: bool,
}

/// Exposed arena index
///
/// Only exposed arena index of leaf node.
///
///
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct LeafIndex(RawArenaIndex);

impl LeafIndex {
    pub fn inner(&self) -> RawArenaIndex {
        self.0
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum ArenaIndex {
    Leaf(RawArenaIndex),
    Internal(RawArenaIndex),
}

impl ArenaIndex {
    fn unwrap(self) -> RawArenaIndex {
        match self {
            ArenaIndex::Leaf(x) => x,
            ArenaIndex::Internal(x) => x,
        }
    }

    pub fn unwrap_leaf(self) -> RawArenaIndex {
        match self {
            ArenaIndex::Leaf(x) => x,
            ArenaIndex::Internal(_) => panic!("unwrap_leaf on internal node"),
        }
    }

    pub fn unwrap_internal(self) -> RawArenaIndex {
        match self {
            ArenaIndex::Leaf(_) => panic!("unwrap_internal on leaf node"),
            ArenaIndex::Internal(x) => x,
        }
    }
}

impl From<LeafIndex> for ArenaIndex {
    fn from(value: LeafIndex) -> Self {
        Self::Leaf(value.0)
    }
}

impl From<RawArenaIndex> for LeafIndex {
    fn from(value: RawArenaIndex) -> Self {
        Self(value)
    }
}

/// A slice of element
///
/// - `start` is Some(start_offset) when it's first element of the given range.
/// - `end` is Some(end_offset) when it's last element of the given range.
#[derive(Debug)]
pub struct ElemSlice<'a, Elem> {
    cursor: Cursor,
    pub elem: &'a Elem,
    pub start: Option<usize>,
    pub end: Option<usize>,
}

impl<'a, Elem> ElemSlice<'a, Elem> {
    pub fn cursor(&self) -> &Cursor {
        &self.cursor
    }
}

impl QueryResult {
    pub fn elem<'b, Elem: Debug, B: BTreeTrait<Elem = Elem>>(
        &self,
        tree: &'b BTree<B>,
    ) -> Option<&'b Elem> {
        tree.leaf_nodes.get(self.cursor().leaf.0).map(|x| &x.elem)
    }

    #[inline(always)]
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    #[inline(always)]
    pub fn leaf(&self) -> LeafIndex {
        self.cursor().leaf
    }

    #[inline(always)]
    pub fn offset(&self) -> usize {
        self.cursor().offset
    }

    #[inline(always)]
    pub fn found(&self) -> bool {
        self.found
    }

    #[inline(always)]
    pub fn arena(&self) -> RawArenaIndex {
        self.cursor.leaf.0
    }
}

#[derive(Debug, Clone)]
pub struct LeafNode<Elem> {
    elem: Elem,
    parent: RawArenaIndex,
}

impl<T> LeafNode<T> {
    pub fn parent(&self) -> ArenaIndex {
        ArenaIndex::Internal(self.parent)
    }

    pub fn elem(&self) -> &T {
        &self.elem
    }
}

impl<T: Sliceable> LeafNode<T> {
    fn split(&mut self, offset: usize) -> Self {
        let new_elem = self.elem.split(offset);
        Self {
            elem: new_elem,
            parent: self.parent,
        }
    }
}

pub struct RawNode<C> {
    parent: Option<ArenaIndex>,
    parent_slot: u8,
    children: HeaplessVec<RawChild<C>, MAX_CHILDREN_NUM>,
}

#[allow(type_alias_bounds)]
pub type Node<B: BTreeTrait> = RawNode<<B as BTreeTrait>::Cache>;

#[repr(transparent)]
#[derive(Debug, Default, Clone)]
pub struct SplittedLeaves {
    pub arr: HeaplessVec<LeafIndex, 2>,
}

#[cold]
#[inline(never)]
fn btree_cap_overflow() -> ! {
    panic!("btree capacity exceeded")
}

#[inline]
fn push_cap<T, const N: usize>(v: &mut HeaplessVec<T, N>, item: T) {
    if v.push(item).is_err() {
        btree_cap_overflow();
    }
}

#[inline]
fn insert_cap<T, const N: usize>(v: &mut HeaplessVec<T, N>, index: usize, item: T) {
    if v.insert(index, item).is_err() {
        btree_cap_overflow();
    }
}

#[inline]
fn from_slice_cap<T: Clone, const N: usize>(slice: &[T]) -> HeaplessVec<T, N> {
    HeaplessVec::from_slice(slice).unwrap_or_else(|_| btree_cap_overflow())
}

#[inline]
fn extend_from_slice_cap<T: Clone, const N: usize>(v: &mut HeaplessVec<T, N>, slice: &[T]) {
    if v.extend_from_slice(slice).is_err() {
        btree_cap_overflow();
    }
}

impl SplittedLeaves {
    #[inline]
    fn push_option(&mut self, leaf: Option<ArenaIndex>) {
        if let Some(leaf) = leaf {
            push_cap(&mut self.arr, leaf.unwrap().into());
        }
    }

    #[inline]
    fn push(&mut self, leaf: ArenaIndex) {
        push_cap(&mut self.arr, leaf.unwrap().into());
    }

    #[inline(never)]
    fn remove_dead(&mut self, dead: LeafIndex) {
        let mut i = 0;
        while i < self.arr.len() {
            if self.arr[i] == dead {
                self.arr.remove(i);
            } else {
                i += 1;
            }
        }
    }
}

impl<Cache: Debug, Elem: Debug, B: BTreeTrait<Elem = Elem, Cache = Cache>> Debug for BTree<B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        fn fmt_node<Cache: Debug, Elem: Debug, B: BTreeTrait<Elem = Elem>>(
            tree: &BTree<B>,
            node_idx: ArenaIndex,
            f: &mut core::fmt::Formatter<'_>,
            indent_size: usize,
        ) -> core::fmt::Result {
            match node_idx {
                ArenaIndex::Leaf(_) => {}
                ArenaIndex::Internal(_) => {
                    let node = tree.get_internal(node_idx);
                    for child in node.children.iter() {
                        indent(f, indent_size)?;
                        if child.is_internal() {
                            let child_node = tree.get_internal(child.arena);
                            f.write_fmt(format_args!(
                                "{} Arena({:?}) Cache: {:?}\n",
                                child_node.parent_slot, &child.arena, &child.cache
                            ))?;
                            fmt_node::<Cache, Elem, B>(tree, child.arena, f, indent_size + 1)?;
                        } else {
                            let node = tree.get_leaf(child.arena);
                            f.write_fmt(format_args!(
                                "Leaf({:?}) Arena({:?}) Parent({:?}) Cache: {:?}\n",
                                &node.elem, child.arena, node.parent, &child.cache
                            ))?;
                        }
                    }
                }
            }

            Ok(())
        }

        fn indent(f: &mut core::fmt::Formatter<'_>, indent: usize) -> core::fmt::Result {
            for _ in 0..indent {
                f.write_str("    ")?;
            }
            Ok(())
        }

        f.write_str("BTree\n")?;
        indent(f, 1)?;
        f.write_fmt(format_args!(
            "Root Arena({:?}) Cache: {:?}\n",
            &self.internal.root, &self.internal.root_cache
        ))?;
        fmt_node::<Cache, Elem, B>(self, self.internal.root, f, 1)
    }
}

impl<C: Debug> Debug for RawNode<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Node")
            .field("children", &self.children)
            .finish()
    }
}

impl<C: Debug> Debug for RawChild<C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Child")
            .field("index", &self.arena)
            .field("cache", &self.cache)
            .finish()
    }
}

impl<C: Clone> Clone for RawNode<C> {
    fn clone(&self) -> Self {
        Self {
            parent: self.parent,
            parent_slot: self.parent_slot,
            children: self.children.clone(),
        }
    }
}

pub struct RawChild<C> {
    pub arena: ArenaIndex,
    pub cache: C,
}

#[allow(type_alias_bounds)]
pub type Child<B: ?Sized + BTreeTrait> = RawChild<<B as BTreeTrait>::Cache>;

impl<C> RawChild<C> {
    #[inline]
    fn is_internal(&self) -> bool {
        matches!(self.arena, ArenaIndex::Internal(_))
    }

    #[inline]
    #[allow(unused)]
    fn is_leaf(&self) -> bool {
        matches!(self.arena, ArenaIndex::Leaf(_))
    }

    pub fn cache(&self) -> &C {
        &self.cache
    }

    fn new(arena: ArenaIndex, cache: C) -> Self {
        Self { arena, cache }
    }
}

impl<C: Clone> Clone for RawChild<C> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena,
            cache: self.cache.clone(),
        }
    }
}

impl<C> RawNode<C> {
    #[inline(always)]
    pub fn new() -> Self {
        Self {
            parent: None,
            parent_slot: u8::MAX,
            children: HeaplessVec::new(),
        }
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.children.len() >= MAX_CHILDREN_NUM
    }

    #[inline(always)]
    pub fn is_lack(&self) -> bool {
        self.children.len() < MAX_CHILDREN_NUM / 2
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.children.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_child_leaf(&self) -> bool {
        if self.children.is_empty() {
            return true;
        }

        self.children[0].is_leaf()
    }
}

impl<C> Default for RawNode<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: Default> InternalTree<C> {
    fn new() -> Self {
        let mut arena = Arena::new();
        let root = arena.insert(RawNode::new());
        Self {
            in_nodes: arena,
            root: ArenaIndex::Internal(root),
            root_cache: C::default(),
        }
    }

    #[inline]
    fn get_internal_mut(&mut self, index: ArenaIndex) -> &mut RawNode<C> {
        self.in_nodes.get_mut(index.unwrap_internal()).unwrap()
    }

    #[inline]
    fn get_internal(&self, index: ArenaIndex) -> &RawNode<C> {
        self.in_nodes.get(index.unwrap_internal()).unwrap()
    }

    #[inline]
    fn get2_mut(&mut self, a: ArenaIndex, b: ArenaIndex) -> (&mut RawNode<C>, &mut RawNode<C>) {
        let (a, b) = self
            .in_nodes
            .get2_mut(a.unwrap_internal(), b.unwrap_internal());
        (a.unwrap(), b.unwrap())
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn get_leaf_slot(leaf_arena_index: RawArenaIndex, parent: &RawNode<C>) -> usize {
        parent
            .children
            .iter()
            .position(|x| x.arena.unwrap_leaf() == leaf_arena_index)
            .unwrap()
    }
}

trait InternalNodeOps {
    fn root(&self) -> ArenaIndex;
    fn is_node_empty(&self, node: ArenaIndex) -> bool;
    fn is_node_lack(&self, node: ArenaIndex) -> bool;
    fn is_node_full(&self, node: ArenaIndex) -> bool;
    fn is_child_leaf(&self, node: ArenaIndex) -> bool;
    fn children_len(&self, node: ArenaIndex) -> usize;
    fn child_arena(&self, node: ArenaIndex, slot: usize) -> ArenaIndex;
    fn children_arenas(&self, node: ArenaIndex) -> HeaplessVec<ArenaIndex, MAX_CHILDREN_NUM>;
    #[cfg(target_arch = "wasm32")]
    fn first_child_arena(&self, node: ArenaIndex) -> Option<ArenaIndex>;
    #[cfg(target_arch = "wasm32")]
    fn last_child_arena(&self, node: ArenaIndex) -> Option<ArenaIndex>;
    fn parent(&self, node: ArenaIndex) -> Option<ArenaIndex>;
    fn parent_slot(&self, node: ArenaIndex) -> u8;
    fn set_internal_parent_and_slot(
        &mut self,
        node: ArenaIndex,
        parent: Option<ArenaIndex>,
        slot: u8,
    );
    fn set_leaf_parent(&mut self, leaf: RawArenaIndex, parent: RawArenaIndex);
    fn set_internal_parent_slot(&mut self, node: ArenaIndex, slot: u8);
    #[cfg(target_arch = "wasm32")]
    fn find_leaf_slot(&self, parent: ArenaIndex, leaf: RawArenaIndex) -> usize;
    #[cfg(target_arch = "wasm32")]
    fn alloc_empty_internal(&mut self) -> RawArenaIndex;
    fn remove_internal_and_take_children(
        &mut self,
        node: RawArenaIndex,
        out: &mut Vec<ArenaIndex>,
    );
    fn remove_internal_get_parent(&mut self, node: RawArenaIndex) -> Option<(Option<ArenaIndex>, u8)>;
    fn remove_leaf_if_present(&mut self, leaf: RawArenaIndex);
    fn remove_child(&mut self, parent: ArenaIndex, slot: usize);
    fn split_children_into(
        &mut self,
        node_idx: ArenaIndex,
        at: Option<usize>,
    ) -> (Option<ArenaIndex>, u8, RawArenaIndex);
    fn move_children_b_head_to_a_tail(&mut self, a: ArenaIndex, b: ArenaIndex, move_len: usize);
    fn move_children_a_tail_to_b_head(&mut self, a: ArenaIndex, b: ArenaIndex, move_len: usize);
    fn merge_children(&mut self, a: ArenaIndex, b: ArenaIndex, keep_in_b: bool);
    fn retain_existing_children(&mut self, node: ArenaIndex);
    fn promote_child_to_root(&mut self, child_arena: RawArenaIndex);
    fn split_root_setup(
        &mut self,
        right: ArenaIndex,
    ) -> (RawArenaIndex, HeaplessVec<ArenaIndex, MAX_CHILDREN_NUM>);
    fn insert_recalculated_internal_child(&mut self, parent: ArenaIndex, at: usize, child: ArenaIndex);
    #[cfg(target_arch = "wasm32")]
    fn push_recalculated_internal_child(&mut self, parent: RawArenaIndex, child: RawArenaIndex);
    fn recalc_child_cache(&mut self, parent: ArenaIndex, slot: usize);
    #[cfg(target_arch = "wasm32")]
    fn recalc_node_as_root(&mut self, new_root: ArenaIndex);
    #[cfg(target_arch = "wasm32")]
    fn recalc_root_cache(&mut self);
    #[cfg(target_arch = "wasm32")]
    fn swap_root_remove_old(&mut self, new_root: RawArenaIndex);
}

impl<B: BTreeTrait> InternalNodeOps for BTree<B> {
    fn root(&self) -> ArenaIndex {
        self.internal.root
    }

    fn is_node_empty(&self, node: ArenaIndex) -> bool {
        self.internal.get_internal(node).is_empty()
    }

    fn is_node_lack(&self, node: ArenaIndex) -> bool {
        self.internal.get_internal(node).is_lack()
    }

    fn is_node_full(&self, node: ArenaIndex) -> bool {
        self.internal.get_internal(node).is_full()
    }

    fn is_child_leaf(&self, node: ArenaIndex) -> bool {
        self.internal.get_internal(node).is_child_leaf()
    }

    fn children_len(&self, node: ArenaIndex) -> usize {
        self.internal.get_internal(node).len()
    }

    fn child_arena(&self, node: ArenaIndex, slot: usize) -> ArenaIndex {
        self.internal.get_internal(node).children[slot].arena
    }

    fn children_arenas(&self, node: ArenaIndex) -> HeaplessVec<ArenaIndex, MAX_CHILDREN_NUM> {
        self.internal
            .get_internal(node)
            .children
            .iter()
            .map(|c| c.arena)
            .collect()
    }

    #[cfg(target_arch = "wasm32")]
    fn first_child_arena(&self, node: ArenaIndex) -> Option<ArenaIndex> {
        self.internal
            .get_internal(node)
            .children
            .first()
            .map(|c| c.arena)
    }

    #[cfg(target_arch = "wasm32")]
    fn last_child_arena(&self, node: ArenaIndex) -> Option<ArenaIndex> {
        self.internal
            .get_internal(node)
            .children
            .last()
            .map(|c| c.arena)
    }

    fn parent(&self, node: ArenaIndex) -> Option<ArenaIndex> {
        match node {
            ArenaIndex::Leaf(leaf) => Some(self.leaf_nodes.get(leaf).unwrap().parent()),
            ArenaIndex::Internal(i) => self.internal.in_nodes.get(i).unwrap().parent,
        }
    }

    fn parent_slot(&self, node: ArenaIndex) -> u8 {
        self.internal.get_internal(node).parent_slot
    }

    fn set_internal_parent_and_slot(
        &mut self,
        node: ArenaIndex,
        parent: Option<ArenaIndex>,
        slot: u8,
    ) {
        let n = self.internal.get_internal_mut(node);
        n.parent = parent;
        n.parent_slot = slot;
    }

    fn set_leaf_parent(&mut self, leaf: RawArenaIndex, parent: RawArenaIndex) {
        self.leaf_nodes.get_mut(leaf).unwrap().parent = parent;
    }

    fn set_internal_parent_slot(&mut self, node: ArenaIndex, slot: u8) {
        self.internal.get_internal_mut(node).parent_slot = slot;
    }

    #[cfg(target_arch = "wasm32")]
    fn find_leaf_slot(&self, parent: ArenaIndex, leaf: RawArenaIndex) -> usize {
        InternalTree::<B::Cache>::get_leaf_slot(leaf, self.internal.get_internal(parent))
    }

    #[cfg(target_arch = "wasm32")]
    fn alloc_empty_internal(&mut self) -> RawArenaIndex {
        self.internal.in_nodes.insert(Default::default())
    }

    fn remove_internal_and_take_children(
        &mut self,
        node: RawArenaIndex,
        out: &mut Vec<ArenaIndex>,
    ) {
        let Some(removed) = self.internal.in_nodes.remove(node) else {
            return;
        };
        for child in removed.children.iter() {
            out.push(child.arena);
        }
    }

    fn remove_internal_get_parent(
        &mut self,
        node: RawArenaIndex,
    ) -> Option<(Option<ArenaIndex>, u8)> {
        self.internal
            .in_nodes
            .remove(node)
            .map(|n| (n.parent, n.parent_slot))
    }

    fn remove_leaf_if_present(&mut self, leaf: RawArenaIndex) {
        self.leaf_nodes.remove(leaf);
    }

    fn remove_child(&mut self, parent: ArenaIndex, slot: usize) {
        self.internal.get_internal_mut(parent).children.remove(slot);
    }

    fn split_children_into(
        &mut self,
        node_idx: ArenaIndex,
        at: Option<usize>,
    ) -> (Option<ArenaIndex>, u8, RawArenaIndex) {
        let node = self.internal.get_internal_mut(node_idx);
        let node_parent = node.parent;
        let node_parent_slot = node.parent_slot;
        let split = at.unwrap_or(node.children.len() / 2);
        let right_children = from_slice_cap(&node.children[split..]);
        delete_range(&mut node.children, split..);
        let right = RawNode {
            parent: node_parent,
            parent_slot: u8::MAX,
            children: right_children,
        };
        let right_arena_idx = self.internal.in_nodes.insert(right);
        (node_parent, node_parent_slot, right_arena_idx)
    }

    fn move_children_b_head_to_a_tail(&mut self, a: ArenaIndex, b: ArenaIndex, move_len: usize) {
        let (a_node, b_node) = self.internal.get2_mut(a, b);
        extend_from_slice_cap(&mut a_node.children, &b_node.children[..move_len]);
        delete_range(&mut b_node.children, ..move_len);
    }

    fn move_children_a_tail_to_b_head(&mut self, a: ArenaIndex, b: ArenaIndex, move_len: usize) {
        let (a_node, b_node) = self.internal.get2_mut(a, b);
        let split = a_node.children.len() - move_len;
        let mut b_children = from_slice_cap(&a_node.children[split..]);
        for child in take(&mut b_node.children) {
            push_cap(&mut b_children, child);
        }
        b_node.children = b_children;
        delete_range(&mut a_node.children, split..);
    }

    fn merge_children(&mut self, a: ArenaIndex, b: ArenaIndex, keep_in_b: bool) {
        let (a_node, b_node) = self.internal.get2_mut(a, b);
        for child in take(&mut b_node.children) {
            push_cap(&mut a_node.children, child);
        }
        if keep_in_b {
            b_node.children = take(&mut a_node.children);
        }
    }

    fn retain_existing_children(&mut self, node: ArenaIndex) {
        let idx = node.unwrap_internal();
        let in_node = self.internal.in_nodes.get_mut(idx).unwrap();
        let mut children = take(&mut in_node.children);
        let leaf_nodes = &self.leaf_nodes;
        let in_nodes = &self.internal.in_nodes;
        children.retain(|x| match x.arena {
            ArenaIndex::Leaf(leaf) => leaf_nodes.contains(leaf),
            ArenaIndex::Internal(index) => in_nodes.contains(index),
        });
        self.internal.in_nodes.get_mut(idx).unwrap().children = children;
    }

    fn promote_child_to_root(&mut self, child_arena: RawArenaIndex) {
        let child = self.internal.in_nodes.remove(child_arena).unwrap();
        let root = self.internal.get_internal_mut(self.internal.root);
        let _ = core::mem::replace(root, child);
    }

    fn split_root_setup(
        &mut self,
        right: ArenaIndex,
    ) -> (RawArenaIndex, HeaplessVec<ArenaIndex, MAX_CHILDREN_NUM>) {
        let root_idx = self.internal.root;
        let right_node = self.internal.get_internal_mut(right);
        right_node.parent_slot = 1;
        right_node.parent = Some(root_idx);
        let mut right_cache = B::Cache::default();
        B::calc_cache_internal(&mut right_cache, &right_node.children);

        let root = self.internal.get_internal_mut(root_idx);
        let mut left_node: RawNode<B::Cache> = core::mem::replace(
            root,
            RawNode {
                parent: None,
                parent_slot: 0,
                children: Default::default(),
            },
        );
        left_node.parent_slot = 0;
        left_node.parent = Some(root_idx);

        let left_arenas: HeaplessVec<ArenaIndex, MAX_CHILDREN_NUM> =
            left_node.children.iter().map(|c| c.arena).collect();
        let mut left_cache = B::Cache::default();
        B::calc_cache_internal(&mut left_cache, &left_node.children);
        let left_arena = self.internal.in_nodes.insert(left_node);

        let left = RawChild::new(ArenaIndex::Internal(left_arena), left_cache);
        let right = RawChild::new(right, right_cache);
        let mut cache = core::mem::take(&mut self.internal.root_cache);
        let root = self.internal.get_internal_mut(root_idx);
        push_cap(&mut root.children, left);
        push_cap(&mut root.children, right);
        B::calc_cache_internal(&mut cache, &root.children);
        self.internal.root_cache = cache;
        (left_arena, left_arenas)
    }

    fn insert_recalculated_internal_child(&mut self, parent: ArenaIndex, at: usize, child: ArenaIndex) {
        let child_node = self.internal.get_internal(child);
        let mut cache = B::Cache::default();
        B::calc_cache_internal(&mut cache, &child_node.children);
        insert_cap(
            &mut self.internal.get_internal_mut(parent).children,
            at,
            RawChild::new(child, cache),
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn push_recalculated_internal_child(&mut self, parent: RawArenaIndex, child: RawArenaIndex) {
        let child_node = self.internal.in_nodes.get(child).unwrap();
        let mut cache = B::Cache::default();
        B::calc_cache_internal(&mut cache, &child_node.children);
        push_cap(
            &mut self.internal.in_nodes.get_mut(parent).unwrap().children,
            RawChild::new(ArenaIndex::Internal(child), cache),
        );
    }

    fn recalc_child_cache(&mut self, parent: ArenaIndex, slot: usize) {
        let child_idx = self.internal.get_internal(parent).children[slot].arena;
        let (p, c) = self.internal.get2_mut(parent, child_idx);
        B::calc_cache_internal(&mut p.children[slot].cache, &c.children);
    }

    #[cfg(target_arch = "wasm32")]
    fn recalc_node_as_root(&mut self, new_root: ArenaIndex) {
        let mut cache = B::Cache::default();
        B::calc_cache_internal(&mut cache, &self.internal.get_internal(new_root).children);
        self.internal.root_cache = cache;
    }

    #[cfg(target_arch = "wasm32")]
    fn recalc_root_cache(&mut self) {
        let mut root_cache = core::mem::take(&mut self.internal.root_cache);
        let root = self.internal.get_internal(self.internal.root);
        B::calc_cache_internal(&mut root_cache, &root.children);
        self.internal.root_cache = root_cache;
    }

    #[cfg(target_arch = "wasm32")]
    fn swap_root_remove_old(&mut self, new_root: RawArenaIndex) {
        let old = self.internal.root.unwrap_internal();
        if old != new_root {
            self.internal.in_nodes.remove(old);
            self.internal.root = ArenaIndex::Internal(new_root);
        }
    }
}

#[inline(never)]
fn sync_children_parent_slots(ops: &mut dyn InternalNodeOps, parent: ArenaIndex) {
    let parent_arena = parent.unwrap_internal();
    let arenas = ops.children_arenas(parent);
    for (i, &child) in arenas.iter().enumerate() {
        match child {
            ArenaIndex::Leaf(leaf) => ops.set_leaf_parent(leaf, parent_arena),
            ArenaIndex::Internal(_) => {
                ops.set_internal_parent_and_slot(child, Some(parent), i as u8)
            }
        }
    }
}

#[inline(never)]
fn split_at_dyn(ops: &mut dyn InternalNodeOps, node_idx: ArenaIndex, at: Option<usize>) {
    let (node_parent, node_parent_slot, right_arena_idx) = split_node_dyn(ops, node_idx, at);
    inner_insert_node_dyn(
        ops,
        node_parent,
        node_parent_slot as usize,
        ArenaIndex::Internal(right_arena_idx),
    );
}

#[inline(never)]
fn split_node_dyn(
    ops: &mut dyn InternalNodeOps,
    node_idx: ArenaIndex,
    at: Option<usize>,
) -> (Option<ArenaIndex>, u8, RawArenaIndex) {
    let (node_parent, node_parent_slot, right_arena_idx) = ops.split_children_into(node_idx, at);
    let right_idx = ArenaIndex::Internal(right_arena_idx);
    sync_children_parent_slots(ops, right_idx);
    (node_parent, node_parent_slot, right_arena_idx)
}

#[inline(never)]
fn inner_insert_node_dyn(
    ops: &mut dyn InternalNodeOps,
    parent_idx: Option<ArenaIndex>,
    index: usize,
    right_node: ArenaIndex,
) {
    if let Some(parent_idx) = parent_idx {
        ops.recalc_child_cache(parent_idx, index);
        ops.insert_recalculated_internal_child(parent_idx, index + 1, right_node);
        let is_full = ops.is_node_full(parent_idx);
        update_children_parent_slot_from_dyn(ops, parent_idx, index + 1);
        if is_full {
            split_at_dyn(ops, parent_idx, None);
        }
    } else {
        split_root_dyn(ops, right_node);
    }
}

#[inline(never)]
fn update_children_parent_slot_from_dyn(
    ops: &mut dyn InternalNodeOps,
    parent_idx: ArenaIndex,
    index: usize,
) {
    if ops.children_len(parent_idx) <= index || ops.is_child_leaf(parent_idx) {
        return;
    }
    let arenas = ops.children_arenas(parent_idx);
    for (i, &child) in arenas[index..].iter().enumerate() {
        ops.set_internal_parent_slot(child, (index + i) as u8);
    }
}

#[inline(never)]
fn split_root_dyn(ops: &mut dyn InternalNodeOps, right: ArenaIndex) {
    let (left_arena, left_arenas) = ops.split_root_setup(right);
    let left_idx = ArenaIndex::Internal(left_arena);
    for (i, &child) in left_arenas.iter().enumerate() {
        match child {
            ArenaIndex::Leaf(leaf) => ops.set_leaf_parent(leaf, left_arena),
            ArenaIndex::Internal(_) => {
                ops.set_internal_parent_and_slot(child, Some(left_idx), i as u8)
            }
        }
    }
}

#[inline(never)]
fn handle_lack_recursively_dyn(ops: &mut dyn InternalNodeOps, node_idx: ArenaIndex) {
    let mut lack_info = handle_lack_single_layer_dyn(ops, node_idx);
    while let Some(parent) = lack_info.parent_lack {
        lack_info = handle_lack_single_layer_dyn(ops, parent);
    }
}

#[inline(never)]
fn handle_lack_single_layer_dyn(
    ops: &mut dyn InternalNodeOps,
    node_idx: ArenaIndex,
) -> LackInfo {
    if ops.root() == node_idx {
        try_reduce_levels_dyn(ops);
        return LackInfo { parent_lack: None };
    }

    let parent_idx = ops.parent(node_idx).unwrap();
    let slot = ops.parent_slot(node_idx) as usize;
    debug_assert_eq!(ops.child_arena(parent_idx, slot), node_idx);
    if ops.is_node_empty(node_idx) {
        ops.remove_child(parent_idx, slot);
        ops.remove_internal_get_parent(node_idx.unwrap_internal());
        update_children_parent_slot_from_dyn(ops, parent_idx, slot);
        return LackInfo {
            parent_lack: Some(parent_idx),
        };
    }

    let Some((a_idx, b_idx)) = pair_neighbor_dyn(ops, node_idx) else {
        return LackInfo {
            parent_lack: Some(parent_idx),
        };
    };

    let a_len = ops.children_len(a_idx.arena);
    let b_len = ops.children_len(b_idx.arena);
    let is_parent_lack = if a_len + b_len >= MAX_CHILDREN_NUM {
        if a_len < b_len {
            let move_len = (b_len - a_len) / 2;
            ops.move_children_b_head_to_a_tail(a_idx.arena, b_idx.arena, move_len);
        } else {
            let move_len = (a_len - b_len) / 2;
            ops.move_children_a_tail_to_b_head(a_idx.arena, b_idx.arena, move_len);
        }
        ops.recalc_child_cache(parent_idx, a_idx.arr as usize);
        ops.recalc_child_cache(parent_idx, b_idx.arr as usize);
        sync_children_parent_slots(ops, a_idx.arena);
        sync_children_parent_slots(ops, b_idx.arena);
        ops.is_node_lack(parent_idx)
    } else {
        let keep_in_b = node_idx != a_idx.arena;
        let (keep_idx, drop_idx) = if !keep_in_b {
            (a_idx, b_idx)
        } else {
            (b_idx, a_idx)
        };
        ops.merge_children(a_idx.arena, b_idx.arena, keep_in_b);
        ops.recalc_child_cache(parent_idx, keep_idx.arr as usize);
        ops.remove_child(parent_idx, drop_idx.arr as usize);
        let is_lack = ops.is_node_lack(parent_idx);
        purge_dyn(ops, drop_idx.arena);
        update_children_parent_slot_from_dyn(ops, parent_idx, drop_idx.arr as usize);
        sync_children_parent_slots(ops, keep_idx.arena);
        is_lack
    };

    LackInfo {
        parent_lack: is_parent_lack.then_some(parent_idx),
    }
}

#[inline(never)]
fn remove_internal_node_dyn(ops: &mut dyn InternalNodeOps, node: RawArenaIndex) {
    if node == ops.root().unwrap() {
        return;
    }

    let (parent_opt, parent_slot) = ops.remove_internal_get_parent(node).unwrap();
    if let Some(parent_idx) = parent_opt {
        let slot = parent_slot as usize;
        ops.remove_child(parent_idx, slot);
        let is_lack = ops.is_node_lack(parent_idx);
        let is_empty = ops.is_node_empty(parent_idx);
        update_children_parent_slot_from_dyn(ops, parent_idx, slot);
        if is_empty {
            remove_internal_node_dyn(ops, parent_idx.unwrap_internal());
        } else if is_lack {
            handle_lack_recursively_dyn(ops, parent_idx);
        }
    } else {
        unreachable!()
    }
}

#[inline(never)]
fn try_reduce_levels_dyn(ops: &mut dyn InternalNodeOps) {
    let root = ops.root();
    let mut reduced = false;
    while ops.children_len(root) == 1 && !ops.is_child_leaf(root) {
        let child_arena = ops.child_arena(root, 0).unwrap_internal();
        ops.promote_child_to_root(child_arena);
        reduced = true;
    }
    if reduced {
        ops.set_internal_parent_and_slot(root, None, u8::MAX);
        reset_children_parent_pointer_dyn(ops, root);
    }
}

#[inline(never)]
fn reset_children_parent_pointer_dyn(ops: &mut dyn InternalNodeOps, parent_idx: ArenaIndex) {
    let parent_arena = parent_idx.unwrap_internal();
    let children = ops.children_arenas(parent_idx);
    for child in children {
        match child {
            ArenaIndex::Leaf(leaf) => ops.set_leaf_parent(leaf, parent_arena),
            ArenaIndex::Internal(_) => {
                let slot = ops.parent_slot(child);
                ops.set_internal_parent_and_slot(child, Some(parent_idx), slot);
            }
        }
    }
}

#[inline(never)]
fn pair_neighbor_dyn(ops: &dyn InternalNodeOps, this: ArenaIndex) -> Option<(Idx, Idx)> {
    let arr = ops.parent_slot(this) as usize;
    let parent = ops.parent(this).unwrap();
    let len = ops.children_len(parent);

    if arr == 0 {
        if len > 1 {
            let right = ops.child_arena(parent, 1);
            Some((Idx::new(this, 0), Idx::new(right, 1)))
        } else {
            None
        }
    } else if arr - 1 < len {
        let left = ops.child_arena(parent, arr - 1);
        Some((Idx::new(left, arr as u8 - 1), Idx::new(this, arr as u8)))
    } else {
        None
    }
}

#[inline(never)]
fn purge_dyn(ops: &mut dyn InternalNodeOps, index: ArenaIndex) {
    let mut stack = vec![index];
    while let Some(x) = stack.pop() {
        if let ArenaIndex::Leaf(leaf) = x {
            ops.remove_leaf_if_present(leaf);
            continue;
        }
        ops.remove_internal_and_take_children(x.unwrap(), &mut stack);
    }
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn next_sibling_dyn(ops: &dyn InternalNodeOps, path: &mut [Idx]) -> bool {
    if path.len() <= 1 {
        return false;
    }

    let depth = path.len();
    let parent_idx = path[depth - 2];
    let this_idx = path[depth - 1];
    let next_slot = this_idx.arr as usize + 1;
    if next_slot < ops.children_len(parent_idx.arena) {
        let next = ops.child_arena(parent_idx.arena, next_slot);
        path[depth - 1] = Idx::new(next, this_idx.arr + 1);
    } else {
        if !next_sibling_dyn(ops, &mut path[..depth - 1]) {
            return false;
        }
        let first = ops.child_arena(path[depth - 2].arena, 0);
        path[depth - 1] = Idx::new(first, 0);
    }
    true
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn adjacent_same_level_in_node_dyn(
    ops: &dyn InternalNodeOps,
    node_idx: ArenaIndex,
    back: bool,
) -> Option<ArenaIndex> {
    let (parent_idx, slot) = match node_idx {
        ArenaIndex::Leaf(leaf_idx) => {
            let parent_idx = ops.parent(node_idx).unwrap();
            let slot = ops.find_leaf_slot(parent_idx, leaf_idx);
            (parent_idx, slot)
        }
        ArenaIndex::Internal(_) => {
            let parent_idx = ops.parent(node_idx)?;
            (parent_idx, ops.parent_slot(node_idx) as usize)
        }
    };
    let len = ops.children_len(parent_idx);
    let sibling_slot = if back {
        slot.checked_sub(1)
    } else {
        (slot + 1 < len).then_some(slot + 1)
    };
    if let Some(s) = sibling_slot {
        return Some(ops.child_arena(parent_idx, s));
    }
    let parent_adj = adjacent_same_level_in_node_dyn(ops, parent_idx, back)?;
    if back {
        ops.last_child_arena(parent_adj)
    } else {
        ops.first_child_arena(parent_adj)
    }
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn get_path_dyn(ops: &dyn InternalNodeOps, idx: ArenaIndex) -> NodePath {
    let mut path = NodePath::new();
    let mut node_idx = idx;
    let root = ops.root();
    while node_idx != root {
        match node_idx {
            ArenaIndex::Leaf(leaf_idx) => {
                let parent_idx = ops.parent(node_idx).unwrap();
                let index = ops.find_leaf_slot(parent_idx, leaf_idx);
                push_cap(&mut path, Idx::new(node_idx, index as u8));
                node_idx = parent_idx;
            }
            ArenaIndex::Internal(_) => {
                let parent_slot = ops.parent_slot(node_idx);
                push_cap(&mut path, Idx::new(node_idx, parent_slot));
                node_idx = ops.parent(node_idx).unwrap();
            }
        }
    }
    push_cap(&mut path, Idx::new(root, 0));
    path.reverse();
    path
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn edge_path_dyn(ops: &dyn InternalNodeOps, back: bool) -> Option<NodePath> {
    let mut index = ops.root();
    if ops.is_node_empty(index) {
        return None;
    }

    let mut path = NodePath::new();
    let mut pos_in_parent = 0;
    loop {
        push_cap(&mut path, Idx::new(index, pos_in_parent));
        match index {
            ArenaIndex::Leaf(_) => break,
            ArenaIndex::Internal(_) => {
                let child_pos = if back {
                    ops.children_len(index) - 1
                } else {
                    0
                };
                pos_in_parent = child_pos as u8;
                index = ops.child_arena(index, child_pos);
            }
        }
    }

    Some(path)
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn edge_leaf_dyn(ops: &dyn InternalNodeOps, back: bool) -> Option<LeafIndex> {
    let mut cur = ops.root();
    loop {
        let child = if back {
            ops.last_child_arena(cur)?
        } else {
            ops.first_child_arena(cur)?
        };
        match child {
            ArenaIndex::Leaf(leaf) => return Some(leaf.into()),
            ArenaIndex::Internal(_) => cur = child,
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn recalc_cache_upwards_dyn(ops: &mut dyn InternalNodeOps, node_idx: ArenaIndex) {
    let mut this_idx = node_idx;
    let mut this_arr = ops.parent_slot(this_idx);
    while let Some(parent_idx) = ops.parent(this_idx) {
        ops.recalc_child_cache(parent_idx, this_arr as usize);
        this_idx = parent_idx;
        this_arr = ops.parent_slot(this_idx);
    }
    ops.recalc_root_cache();
}

#[inline]
fn arena_sort_key(idx: ArenaIndex) -> (bool, u64) {
    match idx {
        ArenaIndex::Leaf(i) => (false, i.to_bits()),
        ArenaIndex::Internal(i) => (true, i.to_bits()),
    }
}

fn coalesce_dirty<D>(entries: &mut Vec<(ArenaIndex, D)>, mut merge: impl FnMut(&mut D, &D)) {
    if entries.len() <= 1 {
        return;
    }
    sort_unstable_by_key_compact(entries, |(idx, _)| arena_sort_key(*idx));
    let mut write = 0usize;
    for read in 1..entries.len() {
        if entries[read].0 == entries[write].0 {
            let (head, tail) = entries.split_at_mut(read);
            merge(&mut head[write].1, &tail[0].1);
        } else {
            write += 1;
            if write != read {
                entries.swap(write, read);
            }
        }
    }
    entries.truncate(write + 1);
}

/// Whether the parent node is lack of children
#[repr(transparent)]
struct LackInfo {
    /// if Some, the parent node is lack
    parent_lack: Option<ArenaIndex>,
}

impl<B: BTreeTrait> BTree<B> {
    pub fn new() -> Self {
        Self {
            internal: InternalTree::new(),
            leaf_nodes: Arena::new(),
        }
    }

    /// Get the number of nodes in the tree.
    /// It includes all the internal nodes and the leaf nodes.
    #[inline(always)]
    pub fn node_len(&self) -> usize {
        self.internal.in_nodes.len() + self.leaf_nodes.len()
    }

    /// Insert new element to the tree.
    ///
    /// Returns (insert_pos, splitted_leaves)
    pub fn insert<Q>(&mut self, q: &Q::QueryArg, data: B::Elem) -> (Cursor, SplittedLeaves)
    where
        Q: Query<B>,
    {
        let Some(result) = self.query::<Q>(q) else {
            return (self.push(data), Default::default());
        };

        self.insert_by_path(result.cursor, data)
    }
}

/// Controls which half of a split leaf retains the original [`LeafIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitBias {
    /// Always keep the original [`LeafIndex`] on the left half (default).
    KeepLeft,
    /// Keep the original [`LeafIndex`] on the larger half and allocate the new
    /// [`LeafIndex`] for the smaller half. Safe only when callers do not rely on
    /// `cursor.leaf` remaining the left half.
    KeepLarger,
}

impl<B: BTreeTrait> BTree<B> {
    pub fn insert_by_path(&mut self, cursor: Cursor, data: B::Elem) -> (Cursor, SplittedLeaves) {
        self.insert_by_path_with(cursor, data, SplitBias::KeepLeft)
    }

    /// Like [`Self::insert_by_path`], with explicit [`SplitBias`] for leaf splits.
    pub fn insert_by_path_with(
        &mut self,
        cursor: Cursor,
        data: B::Elem,
        bias: SplitBias,
    ) -> (Cursor, SplittedLeaves) {
        let index = cursor.leaf;
        let leaf = self.leaf_nodes.get_mut(index.0).unwrap();
        let mut parent_idx = leaf.parent();
        let cache_diff = if B::USE_DIFF {
            Some(B::new_cache_to_diff(&B::get_elem_cache(&data)))
        } else {
            None
        };

        let mut is_full = false;
        let mut splitted: SplittedLeaves = Default::default();
        let ans = match leaf.elem.try_insert(cursor.offset, data) {
            Ok(_) => cursor,
            Err(data) => {
                // Try to merge
                if cursor.offset == 0 && data.can_merge(&leaf.elem) {
                    leaf.elem.merge_left(&data);
                    Cursor {
                        leaf: index,
                        offset: 0,
                    }
                } else if cursor.offset == leaf.elem.rle_len() && leaf.elem.can_merge(&data) {
                    let offset = leaf.elem.rle_len();
                    leaf.elem.merge_right(&data);
                    Cursor {
                        leaf: index,
                        offset,
                    }
                } else {
                    // Insert new leaf node
                    let SplitInfo {
                        parent_idx: parent_index,
                        insert_slot: insert_index,
                        new_leaf,
                        ..
                    } = self.split_leaf_if_needed_inner(cursor, bias);
                    parent_idx = ArenaIndex::Internal(parent_index);
                    let child = self.alloc_leaf_child(data, parent_index);
                    let ans = child.arena;
                    splitted.push_option(new_leaf);
                    let parent = self.internal.in_nodes.get_mut(parent_index).unwrap();
                    insert_cap(&mut parent.children, insert_index, child);
                    is_full = parent.is_full();
                    Cursor {
                        leaf: ans.unwrap().into(),
                        offset: 0,
                    }
                }
            }
        };

        self.recursive_update_cache(cursor.leaf.into(), B::USE_DIFF, cache_diff);
        if is_full {
            self.split(parent_idx);
        }

        (ans, splitted)
    }

    fn alloc_leaf_child(
        &mut self,
        data: <B as BTreeTrait>::Elem,
        parent_index: RawArenaIndex,
    ) -> Child<B> {
        let elem_cache = B::get_elem_cache(&data);
        let new_leaf_index = self.alloc_new_leaf(LeafNode {
            elem: data,
            parent: parent_index,
        });
        RawChild {
            arena: new_leaf_index,
            cache: elem_cache,
        }
    }

    /// Split a leaf node at offset if it's not the start/end of the leaf node.
    ///
    /// This method should be called when inserting at target pos.
    fn split_leaf_if_needed(&mut self, pos: Cursor) -> SplitInfo {
        self.split_leaf_if_needed_inner(pos, SplitBias::KeepLeft)
    }

    /// Split a leaf node at offset if it's not the start/end of the leaf node.
    ///
    /// Under [`SplitBias::KeepLarger`], the larger side retains `pos.leaf` and the
    /// smaller side receives the newly allocated `LeafIndex` reported in `new_leaf`,
    /// bounding per-element `LeafIndex` churn to O(log L) across repeated splits.
    fn split_leaf_if_needed_inner(&mut self, pos: Cursor, bias: SplitBias) -> SplitInfo {
        let leaf = self.leaf_nodes.get_mut(pos.leaf.0).unwrap();
        let parent_idx = leaf.parent;
        let parent = self.internal.in_nodes.get_mut(leaf.parent).unwrap();
        let mut new_pos = Some(pos);
        let mut rt_new_leaf = None;
        let leaf_slot = parent
            .children
            .iter()
            .position(|x| x.arena.unwrap() == pos.leaf.0)
            .unwrap();
        let insert_pos = if pos.offset == 0 {
            leaf_slot
        } else if pos.offset == leaf.elem.rle_len() {
            if leaf_slot + 1 < parent.children.len() {
                new_pos = Some(Cursor {
                    leaf: parent.children[leaf_slot + 1].arena.unwrap().into(),
                    offset: 0,
                });
            } else {
                new_pos = self.next_elem(pos);
            }
            leaf_slot + 1
        } else {
            let total_len = leaf.elem.rle_len();
            #[cfg(target_arch = "wasm32")]
            assert!(
                pos.offset < total_len,
                "elem.rle_len={} but pos.offset={}",
                total_len,
                pos.offset,
            );
            #[cfg(not(target_arch = "wasm32"))]
            assert!(
                pos.offset < total_len,
                "elem.rle_len={} but pos.offset={} Elem:{:?}",
                total_len,
                pos.offset,
                &leaf.elem
            );

            if parent.children.len() + 1 >= MAX_CHILDREN_NUM {
                self.split(ArenaIndex::Internal(parent_idx));
                // parent may be changed because of splitting
                return self.split_leaf_if_needed_inner(pos, bias);
            }

            let right_leaf = leaf.split(pos.offset);
            let keep_right = bias == SplitBias::KeepLarger && pos.offset < total_len - pos.offset;
            let (new_leaf_node, insert_slot) = if keep_right {
                (std::mem::replace(leaf, right_leaf), leaf_slot)
            } else {
                (right_leaf, leaf_slot + 1)
            };
            let kept_cache = B::get_elem_cache(&leaf.elem);
            let new_cache = B::get_elem_cache(&new_leaf_node.elem);
            let new_arena_index = ArenaIndex::Leaf(self.leaf_nodes.insert(new_leaf_node));
            let new_leaf_idx: LeafIndex = new_arena_index.unwrap().into();
            rt_new_leaf = Some(new_arena_index);
            if keep_right {
                new_pos = Some(Cursor {
                    leaf: pos.leaf,
                    offset: 0,
                });
            } else {
                new_pos = Some(Cursor {
                    leaf: new_leaf_idx,
                    offset: 0,
                });
            }
            parent.children[leaf_slot].cache = kept_cache;
            insert_cap(
                &mut parent.children,
                insert_slot,
                RawChild {
                    arena: new_arena_index,
                    cache: new_cache,
                },
            );
            leaf_slot + 1
        };

        SplitInfo {
            new_pos,
            parent_idx,
            insert_slot: insert_pos,
            new_leaf: rt_new_leaf,
        }
    }

    fn alloc_new_leaf(&mut self, leaf: LeafNode<B::Elem>) -> ArenaIndex {
        let arena_index = self.leaf_nodes.insert(leaf);
        ArenaIndex::Leaf(arena_index)
    }

    /// Insert many elements into the tree at once.
    pub fn insert_many_by_cursor(
        &mut self,
        cursor: Option<Cursor>,
        data_iter: impl Iterator<Item = B::Elem>,
    ) {
        let Some(mut pos) = cursor else {
            for elem in data_iter {
                self.push(elem);
            }
            return;
        };
        let batch: Vec<_> = data_iter.collect();
        for item in batch.into_iter().rev() {
            pos = self.insert_by_path(pos, item).0;
        }
    }

    /// Shift by offset 1.
    ///
    /// It will not stay on empty spans but scan forward
    pub fn shift_path_by_one_offset(&self, mut path: Cursor) -> Option<Cursor>
    where
        B::Elem: rle::HasLength,
    {
        let leaf = self.leaf_nodes.get(path.leaf.0).unwrap();
        if path.offset + 1 < leaf.elem.rle_len() {
            path.offset += 1;
            return Some(path);
        }

        let mut parent_idx = leaf.parent;
        let mut parent = self.internal.in_nodes.get(leaf.parent).unwrap();
        let mut elem_slot_index = Self::get_leaf_slot(path.leaf.0, parent);
        path.offset += 1;
        loop {
            if elem_slot_index == parent.children.len() {
                if let Some(next) = self.next_same_level_in_node(ArenaIndex::Internal(parent_idx)) {
                    elem_slot_index = 0;
                    path.offset = 0;
                    parent_idx = next.unwrap_internal();
                    parent = self.internal.in_nodes.get(parent_idx).unwrap();
                } else {
                    return None;
                }
            }

            let elem = &parent.children[elem_slot_index];
            let leaf = self.leaf_nodes.get(elem.arena.unwrap()).unwrap();
            // skip empty span
            if leaf.elem.rle_len() <= path.offset {
                path.offset -= leaf.elem.rle_len();
                elem_slot_index += 1;
            } else {
                path.leaf = elem.arena.unwrap_leaf().into();
                break;
            }
        }

        Some(path)
    }

    #[inline]
    fn get_leaf_slot(leaf_arena_index: RawArenaIndex, parent: &Node<B>) -> usize {
        InternalTree::<B::Cache>::get_leaf_slot(leaf_arena_index, parent)
    }

    #[inline]
    fn calc_node_cache(
        node: &Node<B>,
        cache: &mut B::Cache,
        diff: Option<B::CacheDiff>,
    ) -> B::CacheDiff {
        match diff {
            Some(inner) => {
                B::apply_cache_diff(cache, &inner);
                inner
            }
            None => B::calc_cache_internal(cache, &node.children),
        }
    }

    /// Query the tree by custom query type
    ///
    /// Return None if the tree is empty
    pub fn query<Q>(&self, query: &Q::QueryArg) -> Option<QueryResult>
    where
        Q: Query<B>,
    {
        self.query_with_finder_return::<Q>(query).0
    }

    pub fn query_with_finder_return<Q>(&self, query: &Q::QueryArg) -> (Option<QueryResult>, Q)
    where
        Q: Query<B>,
    {
        let mut finder = Q::init(query);
        if self.is_empty() {
            return (None, finder);
        }

        let mut node = self
            .internal
            .in_nodes
            .get(self.internal.root.unwrap())
            .unwrap();
        let mut index;
        let mut found = true;
        loop {
            let result = finder.find_node(query, &node.children);
            debug_assert!(!node.children.is_empty());
            let i = result.index;
            found = found && result.found;
            index = node.children[i].arena;
            match index {
                ArenaIndex::Internal(index) => {
                    node = self.internal.in_nodes.get(index).unwrap();
                }
                ArenaIndex::Leaf(_) => {
                    let (offset, leaf_found) = finder.confirm_elem(
                        query,
                        &self.leaf_nodes.get(index.unwrap_leaf()).unwrap().elem,
                    );
                    return (
                        Some(QueryResult {
                            cursor: Cursor {
                                leaf: index.unwrap_leaf().into(),
                                offset,
                            },
                            found: found && leaf_found,
                        }),
                        finder,
                    );
                }
            }
        }
    }

    pub fn get_elem_mut(&mut self, leaf: LeafIndex) -> Option<&mut B::Elem> {
        let node = self.leaf_nodes.get_mut(leaf.0)?;
        Some(&mut node.elem)
    }

    pub fn get_elem(&self, leaf: LeafIndex) -> Option<&<B as BTreeTrait>::Elem> {
        self.leaf_nodes.get(leaf.0).map(|x| &x.elem)
    }

    /// Remove leaf node from the tree
    ///
    /// If it's already removed, this method will return None
    pub fn remove_leaf(&mut self, path: Cursor) -> Option<B::Elem> {
        let leaf = self.leaf_nodes.get_mut(path.leaf.0)?;
        let parent_idx = leaf.parent();
        let parent = self.internal.in_nodes.get_mut(leaf.parent).unwrap();
        let index = Self::get_leaf_slot(path.leaf.0, parent);
        let child = parent.children.remove(index);
        let is_lack = parent.is_lack();
        let is_empty = parent.is_empty();
        debug_assert_eq!(child.arena.unwrap(), path.leaf.0);
        let elem = self.leaf_nodes.remove(child.arena.unwrap()).unwrap().elem;

        self.recursive_update_cache(parent_idx, B::USE_DIFF, None);
        if is_empty {
            self.remove_internal_node(parent_idx.unwrap());
        } else if is_lack {
            self.handle_lack_recursively(parent_idx);
        }

        Some(elem)
    }

    fn remove_internal_node(&mut self, node: RawArenaIndex) {
        remove_internal_node_dyn(self, node);
    }

    /// Update the elements in place.
    ///
    /// If the range.start or range.end is in the middle of a leaf node, the leaf node
    /// will be splitted into two leaf nodes. The new leaf nodes will be returned.
    ///
    /// F should returns `Some(cache_diff)` if cache needs to be updated. Otherwise, returns None.
    ///
    /// If the given range has zero length, f will still be called, and the slice will
    /// have same `start` and `end` field
    ///
    /// TODO: need better test coverage
    pub fn update<F>(&mut self, range: Range<Cursor>, f: &mut F) -> SplittedLeaves
    where
        F: FnMut(&mut B::Elem) -> Option<B::CacheDiff>,
    {
        self.update_inner::<false, F>(range, f)
    }

    /// Like [`Self::update`], and merges any adjacent leaves in or bordering the
    /// updated range that satisfy [`Mergeable::can_merge`].
    pub fn update_and_merge<F>(&mut self, range: Range<Cursor>, f: &mut F) -> SplittedLeaves
    where
        F: FnMut(&mut B::Elem) -> Option<B::CacheDiff>,
    {
        self.update_inner::<true, F>(range, f)
    }

    #[cfg(target_arch = "wasm32")]
    #[inline(never)]
    fn update_inner_dyn<const MERGE: bool>(
        &mut self,
        range: Range<Cursor>,
        f: &mut dyn FnMut(&mut B::Elem) -> Option<B::CacheDiff>,
    ) -> SplittedLeaves {
        self.update_inner_impl::<MERGE, _>(range, f)
    }

    fn update_inner<const MERGE: bool, F>(
        &mut self,
        range: Range<Cursor>,
        f: &mut F,
    ) -> SplittedLeaves
    where
        F: FnMut(&mut B::Elem) -> Option<B::CacheDiff>,
    {
        #[cfg(target_arch = "wasm32")]
        {
            self.update_inner_dyn::<MERGE>(range, f)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.update_inner_impl::<MERGE, _>(range, f)
        }
    }

    fn update_inner_impl<const MERGE: bool, F>(
        &mut self,
        range: Range<Cursor>,
        mut f: F,
    ) -> SplittedLeaves
    where
        F: FnMut(&mut B::Elem) -> Option<B::CacheDiff>,
    {
        let mut splitted = SplittedLeaves::default();
        let start = range.start;
        let SplitInfo {
            new_pos: end,
            new_leaf,
            ..
        } = self.split_leaf_if_needed(range.end);
        splitted.push_option(new_leaf);
        let SplitInfo {
            new_pos: start,
            new_leaf,
            ..
        } = self.split_leaf_if_needed(start);
        splitted.push_option(new_leaf);
        let Some(start) = start else {
            return splitted;
        };
        let start_leaf = start.leaf;
        let mut candidates: Vec<LeafIndex> = Vec::new();
        if MERGE {
            if let Some(prev) = self.prev_elem(start).map(|c| c.leaf) {
                candidates.push(prev);
            }
        }
        let mut path = self.get_path(start_leaf.into());
        let mut dirty_entries: Vec<(ArenaIndex, B::CacheDiff)> = Vec::new();
        let mut to_remove = Vec::default();

        loop {
            let current_leaf = path.last().unwrap();
            if let Some(end) = end {
                if current_leaf.arena.unwrap_leaf() == end.leaf.0 {
                    break;
                }
            }

            let leaf_idx = LeafIndex(current_leaf.arena.unwrap_leaf());
            let (can_remove, cache_diff) = {
                let node = self.leaf_nodes.get_mut(leaf_idx.0).unwrap();
                let diff = f(&mut node.elem);
                (node.elem.can_remove(), diff)
            };
            if can_remove {
                to_remove.push(current_leaf.arena);
            } else {
                if let Some(diff) = cache_diff {
                    dirty_entries.push((current_leaf.arena, diff));
                }
                if MERGE && candidates.last().copied() != Some(leaf_idx) {
                    candidates.push(leaf_idx);
                }
            }

            if !self.next_sibling(&mut path) {
                break;
            }
        }

        if MERGE {
            if let Some(end_c) = end {
                if candidates.last().copied() != Some(end_c.leaf) {
                    candidates.push(end_c.leaf);
                }
            }
        }

        if !dirty_entries.is_empty() {
            self.update_dirty_cache_map(dirty_entries);
        } else {
            self.update_root_cache();
        }

        for leaf in to_remove {
            let leaf_idx: LeafIndex = leaf.unwrap().into();
            self.remove_leaf(Cursor {
                leaf: leaf_idx,
                offset: 0,
            });
            splitted.remove_dead(leaf_idx);
        }

        if MERGE {
            // Re-check `can_merge` against the live, already-merged target before absorbing
            // each subsequent leaf so bounded-capacity leaves never overflow on batch merges.
            let mut cur_target: Option<LeafIndex> = None;
            let mut dirty_target = false;
            for cand in candidates {
                if let Some(target) = cur_target {
                    if self.try_absorb_leaf(target, cand) {
                        splitted.remove_dead(cand);
                        dirty_target = true;
                        continue;
                    }
                    if dirty_target {
                        self.recursive_update_cache(target.into(), B::USE_DIFF, None);
                        dirty_target = false;
                    }
                }
                cur_target = Some(cand);
            }
            if dirty_target {
                if let Some(target) = cur_target {
                    self.recursive_update_cache(target.into(), B::USE_DIFF, None);
                }
            }
        }
        splitted
    }

    /// If `target != absorbed` and `target.can_merge(absorbed)`, removes `absorbed`
    /// and merges it into `target` (caller is responsible for refreshing `target`'s cache).
    fn try_absorb_leaf(&mut self, target: LeafIndex, absorbed: LeafIndex) -> bool {
        if target == absorbed {
            return false;
        }
        let can_merge = match (
            self.leaf_nodes.get(target.0),
            self.leaf_nodes.get(absorbed.0),
        ) {
            (Some(t), Some(a)) => t.elem.can_merge(&a.elem),
            _ => false,
        };
        if !can_merge {
            return false;
        }
        let absorbed_elem = self
            .remove_leaf(Cursor {
                leaf: absorbed,
                offset: 0,
            })
            .unwrap();
        self.leaf_nodes
            .get_mut(target.0)
            .unwrap()
            .elem
            .merge_right(&absorbed_elem);
        true
    }

    /// Merge `leaf` into its immediately preceding leaf if they satisfy
    /// [`Mergeable::can_merge`].
    pub fn merge_with_prev_if_possible(&mut self, leaf: LeafIndex) {
        let Some(prev) = self.prev_elem(Cursor { leaf, offset: 0 }).map(|c| c.leaf) else {
            return;
        };
        if self.try_absorb_leaf(prev, leaf) {
            self.recursive_update_cache(prev.into(), B::USE_DIFF, None);
        }
    }

    /// Prefer begin of the next leaf node than end of the current leaf node
    ///
    /// When path.offset == leaf.rle_len(), this method will return
    /// the next leaf node with offset 0
    #[allow(unused)]
    pub fn prefer_right(&self, path: Cursor) -> Option<Cursor> {
        if path.offset == 0 {
            return Some(path);
        }

        let leaf = self.leaf_nodes.get(path.leaf.0).unwrap();
        if path.offset == leaf.elem.rle_len() {
            self.next_elem(path)
        } else {
            Some(path)
        }
    }

    /// Prefer end of the previous leaf node than begin of the current leaf node
    ///
    /// When path.offset == 0, this method will return
    /// the previous leaf node with offset leaf.rle_len()
    #[allow(unused)]
    pub fn prefer_left(&self, path: Cursor) -> Option<Cursor> {
        if path.offset != 0 {
            return Some(path);
        }

        let elem = self.prev_elem(path);
        if let Some(elem) = elem {
            let leaf = self.leaf_nodes.get(elem.leaf.0).unwrap();
            Some(Cursor {
                leaf: elem.leaf,
                offset: leaf.elem.rle_len(),
            })
        } else {
            None
        }
    }

    /// Update leaf node's elements.
    /// Update leaf node's elements, return true if cache need to be updated
    ///
    /// `f` returns (is_cache_updated, cache_diff, new_insert_1, new_insert2)
    ///
    /// - If leaf_node.can_remove(), it will be removed from the tree.
    ///
    /// Returns true if the node_idx is still valid. (If the leaf node is removed, it will return false).
    pub fn update_leaf(
        &mut self,
        node_idx: LeafIndex,
        f: impl FnOnce(&mut B::Elem) -> (bool, Option<B::Elem>, Option<B::Elem>),
    ) -> (bool, SplittedLeaves) {
        let node = self.leaf_nodes.get_mut(node_idx.0).unwrap();
        let (need_update_cache, new_insert_1, new_insert_2) = f(&mut node.elem);
        self.finish_update_leaf(node_idx, need_update_cache, new_insert_1, new_insert_2)
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    fn finish_update_leaf(
        &mut self,
        node_idx: LeafIndex,
        need_update_cache: bool,
        mut new_insert_1: Option<B::Elem>,
        mut new_insert_2: Option<B::Elem>,
    ) -> (bool, SplittedLeaves) {
        let mut splitted = SplittedLeaves::default();
        let node = self.leaf_nodes.get_mut(node_idx.0).unwrap();
        let mut parent_idx = node.parent();
        {
            // Normalize returned values
            //
            // If the node can be removed, then both new_insert_1 & new_insert_2 should be None
            // The priority is node.elem > new_insert_1 > new_insert_2
            //
            // And new_insert_1 and new_insert_2 should not match `can_remove` condition
            if let Some(ref new_1) = new_insert_1 {
                if new_1.can_remove() {
                    new_insert_1 = new_insert_2.take();
                    if let Some(ref new_1) = new_insert_1 {
                        if new_1.can_remove() {
                            new_insert_1 = None;
                        }
                    }
                }
            }

            if let Some(ref new_2) = new_insert_2 {
                if new_2.can_remove() {
                    new_insert_2 = None;
                } else if new_insert_1.is_none() {
                    std::mem::swap(&mut new_insert_1, &mut new_insert_2);
                }
            }

            if node.elem.can_remove() {
                if let Some(new_1) = new_insert_1 {
                    node.elem = new_1;
                    new_insert_1 = new_insert_2.take();
                }
            }
        }

        let deleted = node.elem.can_remove();

        if need_update_cache {
            self.recursive_update_cache(node_idx.into(), B::USE_DIFF, None);
        }

        if deleted {
            debug_assert!(new_insert_1.is_none());
            debug_assert!(new_insert_2.is_none());
            self.leaf_nodes.remove(node_idx.0).unwrap();
            let parent = self.internal.in_nodes.get_mut(parent_idx.unwrap()).unwrap();
            let slot = Self::get_leaf_slot(node_idx.0, parent);
            parent.children.remove(slot);
            let is_lack = parent.is_lack();
            if is_lack {
                self.handle_lack_recursively(parent_idx);
            }

            (false, splitted)
        } else if new_insert_1.is_none() {
            debug_assert!(new_insert_2.is_none());
            (true, splitted)
        } else {
            if let (Some(new), None) = (&new_insert_1, &new_insert_2) {
                // try merge new insert to next element
                let parent = self.internal.in_nodes.get_mut(parent_idx.unwrap()).unwrap();
                let slot = Self::get_leaf_slot(node_idx.0, parent);
                if slot + 1 < parent.children.len() {
                    let next_idx = parent.children[slot + 1].arena.unwrap().into();
                    let next = self.get_elem_mut(next_idx).unwrap();
                    if new.can_merge(next) {
                        next.merge_left(new);
                        self.recursive_update_cache(next_idx.into(), B::USE_DIFF, None);
                        splitted.push(next_idx.into());
                        return (true, splitted);
                    }
                }
            }

            let count = if new_insert_1.is_some() { 1 } else { 0 }
                + if new_insert_2.is_some() { 1 } else { 0 };
            if self
                .internal
                .in_nodes
                .get(parent_idx.unwrap())
                .unwrap()
                .children
                .len()
                + count
                >= MAX_CHILDREN_NUM
            {
                self.split(parent_idx);
                let node = self.leaf_nodes.get(node_idx.0).unwrap();
                parent_idx = node.parent();
            }

            let parent_index = parent_idx.unwrap();
            let c1 = new_insert_1.map(|e| self.alloc_leaf_child(e, parent_index));
            let c2 = new_insert_2.map(|e| self.alloc_leaf_child(e, parent_index));
            let parent = self.internal.in_nodes.get_mut(parent_index).unwrap();
            let base_slot = Self::get_leaf_slot(node_idx.0, parent) + 1;
            for (i, child) in [c1, c2].into_iter().flatten().enumerate() {
                splitted.push(child.arena);
                insert_cap(&mut parent.children, base_slot + i, child);
            }

            assert!(!parent.is_full());
            self.recursive_update_cache(parent_idx, B::USE_DIFF, None);
            (true, splitted)
        }
    }

    /// Update the given leaves with the given function in the given range.
    ///
    /// - The range descibes the range inside the leaf node.
    /// - There can be multiple ranges in the same leaf node.
    /// - The cahce will be recalculated for each affected node
    /// - It doesn't guarantee the applying order
    ///
    /// Uses a sweep-line over the ranges per leaf in O(m log m + active_segments) time.
    pub fn update_leaves_with_arg_in_ranges<A: Debug>(
        &mut self,
        mut args: Vec<(LeafIndex, Range<usize>, A)>,
        mut f: impl FnMut(&mut B::Elem, &A),
    ) -> Vec<LeafIndex> {
        sort_by_key_compact(&mut args, |x| x.0);
        let mut new_leaves = Vec::new();
        let mut dirty_entries: Vec<(ArenaIndex, B::CacheDiff)> = Vec::new();
        let mut new_elems_at_cursor: Vec<(Cursor, Vec<B::Elem>)> = Vec::new();
        for (leaf, group) in &args.into_iter().group_by(|x| x.0) {
            // This loop doesn't change the shape of the tree.  It only changes each leaf element.
            // A leaf element may be splitted into several parts. The first part stay in the tree,
            // while the rest of them are inserted into `new_elem_at_cursor`, which will be inserted
            // into the tree later.
            let leaf_node = self.leaf_nodes.get_mut(leaf.0).unwrap();
            let len = leaf_node.elem().rle_len();
            // PERF we can avoid this alloc and `group_by`
            let group: Vec<_> = group.into_iter().collect();
            let mut split_at = Vec::with_capacity(group.len() * 2);
            for (_, range, _) in group.iter() {
                if range.start != 0 && range.start != len {
                    split_at.push(range.start);
                }
                if range.end != 0 && range.end != len {
                    split_at.push(range.end);
                }
            }
            sort_unstable_by_key_compact(&mut split_at, |&x| x);
            split_at.dedup();

            // leaf_node.elem is the first elem
            let old_cache = B::get_elem_cache(&leaf_node.elem);
            if split_at.is_empty() {
                // doesn't need to split
                for (_, range, a) in group.iter() {
                    assert_eq!(range.start, 0);
                    assert_eq!(range.end, len);
                    f(&mut leaf_node.elem, a);
                }
            } else {
                let mut new_elems = Vec::with_capacity(split_at.len());

                // Sweep-line in O(m log m + total_overlap) instead of O(m^2):
                // sort ranges by start and maintain only the ranges currently
                // overlapping each elementary split interval.
                let mut group = group;
                sort_unstable_by_key_compact(&mut group, |(_, r, _)| r.start);
                let mut next_range_idx = 0usize;
                let mut active: Vec<usize> = Vec::new();
                let advance_active =
                    |seg_start: usize,
                     next_range_idx: &mut usize,
                     active: &mut Vec<usize>,
                     group: &[(LeafIndex, Range<usize>, A)]| {
                        active.retain(|&idx| group[idx].1.end > seg_start);
                        while *next_range_idx < group.len()
                            && group[*next_range_idx].1.start <= seg_start
                        {
                            if group[*next_range_idx].1.end > seg_start {
                                active.push(*next_range_idx);
                            }
                            *next_range_idx += 1;
                        }
                    };

                let first_split = split_at.first().copied().unwrap();

                // handle first element [0, first_split)
                let mut elem = leaf_node.elem.split(first_split);
                advance_active(0, &mut next_range_idx, &mut active, &group);
                for &idx in &active {
                    f(&mut leaf_node.elem, &group[idx].2);
                }

                // handle elements in the middle [last_index, index)
                let mut last_index = first_split;
                for &index in split_at.iter().skip(1) {
                    let next_elem = elem.split(index - last_index);
                    advance_active(last_index, &mut next_range_idx, &mut active, &group);
                    for &idx in &active {
                        f(&mut elem, &group[idx].2);
                    }

                    new_elems.push(elem);
                    elem = next_elem;
                    last_index = index;
                }

                // handle the last element [last_index, len)
                advance_active(last_index, &mut next_range_idx, &mut active, &group);
                for &idx in &active {
                    f(&mut elem, &group[idx].2);
                }

                new_elems.push(elem);
                new_elems_at_cursor.push((
                    Cursor {
                        leaf,
                        offset: leaf_node.elem().rle_len(),
                    },
                    new_elems,
                ));
            }

            let new_cache = B::get_elem_cache(&leaf_node.elem);
            let diff = B::sub_cache(&new_cache, &old_cache);
            dirty_entries.push((leaf.into(), diff));
        }

        // update cache
        self.update_dirty_cache_map(dirty_entries);

        // PERF we can use batch insert to optimize this
        // insert the new leaf nodes
        for (mut cursor, elems) in new_elems_at_cursor {
            for elem in elems.into_iter() {
                // PERF can use insert many to optimize when it's supported
                let result = self.insert_by_path(cursor, elem);
                let len = self.get_elem(result.0.leaf).unwrap().rle_len();
                new_leaves.push(result.0.leaf);
                debug_assert_eq!(result.1.arr.len(), 0);
                cursor = Cursor {
                    leaf: result.0.leaf,
                    offset: len,
                };
            }
        }

        new_leaves
    }

    fn update_root_cache(&mut self) {
        let root = self
            .internal
            .in_nodes
            .get(self.internal.root.unwrap_internal())
            .unwrap();
        Self::calc_node_cache(root, &mut self.internal.root_cache, None);
    }

    fn update_dirty_cache_map(&mut self, mut level: Vec<(ArenaIndex, B::CacheDiff)>) {
        // Leaves are all at the same depth, so bottom-up coalescence touches each level once.
        while !level.is_empty() {
            coalesce_dirty(&mut level, B::merge_cache_diff);
            let mut next_level: Vec<(ArenaIndex, B::CacheDiff)> = Vec::new();
            for (child_idx, child_diff) in level {
                match child_idx {
                    ArenaIndex::Leaf(leaf_idx) => {
                        let node = self.leaf_nodes.get(leaf_idx).unwrap();
                        let parent_idx = node.parent;
                        let parent = self.internal.in_nodes.get_mut(parent_idx).unwrap();
                        for child in parent.children.iter_mut() {
                            if child.arena == child_idx {
                                B::apply_cache_diff(&mut child.cache, &child_diff);
                                break;
                            }
                        }
                        next_level.push((ArenaIndex::Internal(parent_idx), child_diff));
                    }
                    ArenaIndex::Internal(inner_idx) => {
                        let node = self.internal.in_nodes.get(inner_idx).unwrap();
                        let Some(parent_idx) = node.parent else {
                            continue;
                        };
                        let (child, parent) = self.internal.get2_mut(child_idx, parent_idx);
                        let cache_diff = Self::calc_node_cache(
                            child,
                            &mut parent.children[child.parent_slot as usize].cache,
                            Some(child_diff),
                        );
                        next_level.push((parent_idx, cache_diff));
                    }
                }
            }
            level = next_level;
        }

        self.update_root_cache();
    }

    /// Removed deleted children. `deleted` means they are removed from the arena.
    fn filter_deleted_children(&mut self, internal_node: ArenaIndex) {
        self.retain_existing_children(internal_node);
    }

    pub fn iter(&self) -> impl Iterator<Item = &B::Elem> + '_ {
        let mut path = self.first_path().unwrap_or_default();
        path.pop();
        let idx = path
            .last()
            .copied()
            .unwrap_or(Idx::new(self.internal.root, 0));
        debug_assert!(matches!(idx.arena, ArenaIndex::Internal(_)));
        let node = self.get_internal(idx.arena);
        let mut iter = node.children.iter();
        core::iter::from_fn(move || loop {
            if path.is_empty() {
                return None;
            }

            match iter.next() {
                None => {
                    if !self.next_sibling(&mut path) {
                        return None;
                    }

                    let idx = *path.last().unwrap();
                    debug_assert!(matches!(idx.arena, ArenaIndex::Internal(_)));
                    let node = self.get_internal(idx.arena);
                    iter = node.children.iter();
                }
                Some(elem) => {
                    let leaf = self.leaf_nodes.get(elem.arena.unwrap_leaf()).unwrap();
                    return Some(&leaf.elem);
                }
            }
        })
    }

    pub fn drain(&mut self, range: Range<QueryResult>) -> iter::Drain<'_, B> {
        iter::Drain::new(self, Some(range.start), Some(range.end))
    }

    pub fn drain_by_query<Q: Query<B>>(&mut self, range: Range<Q::QueryArg>) -> iter::Drain<'_, B> {
        let start = self.query::<Q>(&range.start);
        let end = self.query::<Q>(&range.end);
        iter::Drain::new(self, start, end)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn edge_path(&self, back: bool) -> Option<NodePath> {
        let mut index = self.internal.root;
        if self.internal.get_internal(index).is_empty() {
            return None;
        }

        let mut path = NodePath::new();
        let mut pos_in_parent = 0;
        loop {
            push_cap(&mut path, Idx::new(index, pos_in_parent));
            match index {
                ArenaIndex::Leaf(_) => break,
                ArenaIndex::Internal(_) => {
                    let node = self.internal.get_internal(index);
                    let child_pos = if back { node.children.len() - 1 } else { 0 };
                    pos_in_parent = child_pos as u8;
                    index = node.children[child_pos].arena;
                }
            }
        }
        Some(path)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn edge_leaf(&self, back: bool) -> Option<LeafIndex> {
        let mut cur = self.internal.root;
        loop {
            let children = &self.internal.get_internal(cur).children;
            let child = if back {
                children.last()?.arena
            } else {
                children.first()?.arena
            };
            match child {
                ArenaIndex::Leaf(leaf) => return Some(leaf.into()),
                ArenaIndex::Internal(_) => cur = child,
            }
        }
    }

    fn first_path(&self) -> Option<NodePath> {
        #[cfg(target_arch = "wasm32")]
        return edge_path_dyn(self, false);
        #[cfg(not(target_arch = "wasm32"))]
        return self.edge_path(false);
    }

    fn last_path(&self) -> Option<NodePath> {
        #[cfg(target_arch = "wasm32")]
        return edge_path_dyn(self, true);
        #[cfg(not(target_arch = "wasm32"))]
        return self.edge_path(true);
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    pub fn first_leaf(&self) -> Option<LeafIndex> {
        #[cfg(target_arch = "wasm32")]
        return edge_leaf_dyn(self, false);
        #[cfg(not(target_arch = "wasm32"))]
        return self.edge_leaf(false);
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    pub fn last_leaf(&self) -> Option<LeafIndex> {
        #[cfg(target_arch = "wasm32")]
        return edge_leaf_dyn(self, true);
        #[cfg(not(target_arch = "wasm32"))]
        return self.edge_leaf(true);
    }

    pub fn range<Q>(&self, range: Range<Q::QueryArg>) -> Option<Range<QueryResult>>
    where
        Q: Query<B>,
    {
        if self.is_empty() {
            return None;
        }

        Some(self.query::<Q>(&range.start).unwrap()..self.query::<Q>(&range.end).unwrap())
    }

    pub fn iter_range(
        &self,
        range: impl RangeBounds<Cursor>,
    ) -> impl Iterator<Item = ElemSlice<'_, B::Elem>> + '_ {
        let start = match range.start_bound() {
            std::ops::Bound::Included(start) => *start,
            std::ops::Bound::Excluded(_) => unreachable!(),
            std::ops::Bound::Unbounded => self.start_cursor().unwrap(),
        };
        let (inclusive, end) = match range.end_bound() {
            std::ops::Bound::Included(end) => (true, *end),
            std::ops::Bound::Excluded(end) => (false, *end),
            std::ops::Bound::Unbounded => (true, self.end_cursor().unwrap()),
        };
        self._iter_range(start, end, inclusive)
    }

    fn _iter_range(
        &self,
        start: Cursor,
        end: Cursor,
        inclusive_end: bool,
    ) -> impl Iterator<Item = ElemSlice<'_, B::Elem>> + '_ {
        let node_iter = iter::Iter::new(
            self,
            self.get_path(start.leaf.into()),
            self.get_path(end.leaf.into()),
        );
        node_iter.filter_map(move |(path, node)| {
            let leaf = LeafIndex(path.last().unwrap().arena.unwrap_leaf());
            if end.leaf == leaf && end.offset == 0 && !inclusive_end {
                return None;
            }

            Some(ElemSlice {
                cursor: Cursor { leaf, offset: 0 },
                elem: &node.elem,
                start: if start.leaf == leaf {
                    Some(start.offset)
                } else {
                    None
                },
                end: if end.leaf == leaf {
                    Some(end.offset)
                } else {
                    None
                },
            })
        })
    }

    pub fn start_cursor(&self) -> Option<Cursor> {
        Some(Cursor {
            leaf: self.first_leaf()?,
            offset: 0,
        })
    }

    pub fn end_cursor(&self) -> Option<Cursor> {
        let leaf = self.last_leaf()?;
        let node = self.get_leaf(leaf.into());
        Some(Cursor {
            leaf,
            offset: node.elem.rle_len(),
        })
    }

    /// Split the internal node at path into two nodes recursively upwards.
    ///
    // at call site the cache at path can be out-of-date.
    // the cache will be up-to-date after this method
    fn split(&mut self, node_idx: ArenaIndex) {
        self.split_at(node_idx, None)
    }

    fn split_at(&mut self, node_idx: ArenaIndex, at: Option<usize>) {
        split_at_dyn(self, node_idx, at);
    }

    fn split_node(
        &mut self,
        node_idx: ArenaIndex,
        at: Option<usize>,
    ) -> (Option<ArenaIndex>, u8, <B as BTreeTrait>::Cache, Child<B>) {
        let (node_parent, node_parent_slot, right_arena_idx) =
            split_node_dyn(self, node_idx, at);
        let mut this_cache = B::Cache::default();
        B::calc_cache_internal(
            &mut this_cache,
            &self.internal.get_internal(node_idx).children,
        );
        let mut right_cache = B::Cache::default();
        B::calc_cache_internal(
            &mut right_cache,
            &self
                .internal
                .in_nodes
                .get(right_arena_idx)
                .unwrap()
                .children,
        );
        let right_child = RawChild {
            arena: ArenaIndex::Internal(right_arena_idx),
            cache: right_cache,
        };
        (node_parent, node_parent_slot, this_cache, right_child)
    }

    /// Update the `parent_slot` fields in `children[index..]`
    fn update_children_parent_slot_from(&mut self, parent_idx: ArenaIndex, index: usize) {
        update_children_parent_slot_from_dyn(self, parent_idx, index);
    }

    /// right's cache should be up-to-date
    fn split_root(&mut self, _new_cache: B::Cache, right: Child<B>) {
        split_root_dyn(self, right.arena);
    }

    #[inline]
    pub fn get_internal_mut(&mut self, index: ArenaIndex) -> &mut Node<B> {
        self.internal.get_internal_mut(index)
    }

    #[inline]
    pub fn get_leaf_mut(&mut self, index: ArenaIndex) -> &mut LeafNode<B::Elem> {
        self.leaf_nodes.get_mut(index.unwrap_leaf()).unwrap()
    }

    #[inline]
    fn get2_mut(&mut self, a: ArenaIndex, b: ArenaIndex) -> (&mut Node<B>, &mut Node<B>) {
        self.internal.get2_mut(a, b)
    }

    /// # Panic
    ///
    /// If the given index is not valid or deleted
    #[inline]
    pub fn get_internal(&self, index: ArenaIndex) -> &Node<B> {
        self.internal.get_internal(index)
    }

    #[inline]
    pub fn get_leaf(&self, index: ArenaIndex) -> &LeafNode<B::Elem> {
        self.leaf_nodes.get(index.unwrap_leaf()).unwrap()
    }

    fn handle_lack_recursively(&mut self, node_idx: ArenaIndex) {
        handle_lack_recursively_dyn(self, node_idx);
    }

    fn handle_lack_single_layer(&mut self, node_idx: ArenaIndex) -> LackInfo {
        handle_lack_single_layer_dyn(self, node_idx)
    }

    fn try_reduce_levels(&mut self) {
        try_reduce_levels_dyn(self);
    }

    #[inline]
    fn propagate_cache_diff(&mut self, mut node_idx: ArenaIndex, diff: &B::CacheDiff) {
        loop {
            let node = self.internal.get_internal(node_idx);
            let Some(parent_idx) = node.parent else {
                break;
            };
            let this_arr = node.parent_slot;
            let parent = self.internal.get_internal_mut(parent_idx);
            B::apply_cache_diff(&mut parent.children[this_arr as usize].cache, diff);
            node_idx = parent_idx;
        }
        B::apply_cache_diff(&mut self.internal.root_cache, diff);
    }

    /// Sometimes we cannot use diff because no only the given node is changed, but also its siblings.
    /// For example, after delete a range of nodes, we cannot use the diff from child to infer the diff of parent.
    pub fn recursive_update_cache(
        &mut self,
        mut node_idx: ArenaIndex,
        can_use_diff: bool,
        cache_diff: Option<B::CacheDiff>,
    ) {
        if let ArenaIndex::Leaf(index) = node_idx {
            let leaf = self.leaf_nodes.get(index).unwrap();
            let cache = B::get_elem_cache(&leaf.elem);
            node_idx = leaf.parent();
            let node = self.get_internal_mut(node_idx);
            node.children
                .iter_mut()
                .find(|x| x.arena.unwrap_leaf() == index)
                .unwrap()
                .cache = cache;
        }

        if can_use_diff {
            if let Some(diff) = cache_diff {
                self.propagate_cache_diff(node_idx, &diff);
                return;
            }
            let node = self.get_internal_mut(node_idx);
            let this_arr = node.parent_slot;
            if let Some(parent_idx) = node.parent {
                let (parent, this) = self.internal.get2_mut(parent_idx, node_idx);
                let diff = B::calc_cache_internal(
                    &mut parent.children[this_arr as usize].cache,
                    &this.children,
                );
                self.propagate_cache_diff(parent_idx, &diff);
                return;
            }
        }

        #[cfg(target_arch = "wasm32")]
        recalc_cache_upwards_dyn(self, node_idx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut this_idx = node_idx;
            loop {
                let node = self.internal.get_internal(this_idx);
                let Some(parent_idx) = node.parent else {
                    break;
                };
                let this_arr = node.parent_slot as usize;
                let (parent, child) = self.internal.get2_mut(parent_idx, this_idx);
                B::calc_cache_internal(&mut parent.children[this_arr].cache, &child.children);
                this_idx = parent_idx;
            }
            let mut root_cache = core::mem::take(&mut self.internal.root_cache);
            let root = self.internal.get_internal(self.internal.root);
            B::calc_cache_internal(&mut root_cache, &root.children);
            self.internal.root_cache = root_cache;
        }
    }

    fn purge(&mut self, index: ArenaIndex) {
        purge_dyn(self, index);
    }

    /// find the next sibling at the same level
    ///
    /// return false if there is no next sibling
    #[must_use]
    #[cfg_attr(not(target_arch = "wasm32"), inline)]
    fn next_sibling(&self, path: &mut [Idx]) -> bool {
        #[cfg(target_arch = "wasm32")]
        return next_sibling_dyn(self, path);
        #[cfg(not(target_arch = "wasm32"))]
        {
            if path.len() <= 1 {
                return false;
            }
            let depth = path.len();
            let parent_idx = path[depth - 2];
            let this_idx = path[depth - 1];
            let next_slot = this_idx.arr as usize + 1;
            let parent = self.internal.get_internal(parent_idx.arena);
            if next_slot < parent.children.len() {
                let next = parent.children[next_slot].arena;
                path[depth - 1] = Idx::new(next, this_idx.arr + 1);
            } else {
                if !self.next_sibling(&mut path[..depth - 1]) {
                    return false;
                }
                let first = self.internal.get_internal(path[depth - 2].arena).children[0].arena;
                path[depth - 1] = Idx::new(first, 0);
            }
            true
        }
    }

    fn next_same_level_in_node(&self, node_idx: ArenaIndex) -> Option<ArenaIndex> {
        self.adjacent_same_level_in_node(node_idx, false)
    }

    fn prev_same_level_in_node(&self, node_idx: ArenaIndex) -> Option<ArenaIndex> {
        self.adjacent_same_level_in_node(node_idx, true)
    }

    fn adjacent_same_level_in_node(&self, node_idx: ArenaIndex, back: bool) -> Option<ArenaIndex> {
        #[cfg(target_arch = "wasm32")]
        {
            adjacent_same_level_in_node_dyn(self, node_idx, back)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (parent_idx, slot) = match node_idx {
                ArenaIndex::Leaf(leaf_idx) => {
                    let parent_idx = self.leaf_nodes.get(leaf_idx).unwrap().parent();
                    let parent = self.internal.get_internal(parent_idx);
                    let slot = InternalTree::<B::Cache>::get_leaf_slot(leaf_idx, parent);
                    (parent_idx, slot)
                }
                ArenaIndex::Internal(_) => {
                    let node = self.internal.get_internal(node_idx);
                    let parent_idx = node.parent?;
                    (parent_idx, node.parent_slot as usize)
                }
            };
            let parent = self.internal.get_internal(parent_idx);
            let sibling_slot = if back {
                slot.checked_sub(1)
            } else {
                (slot + 1 < parent.children.len()).then_some(slot + 1)
            };
            if let Some(s) = sibling_slot {
                return Some(parent.children[s].arena);
            }
            let parent_adj = self.adjacent_same_level_in_node(parent_idx, back)?;
            let adj_node = self.internal.get_internal(parent_adj);
            if back {
                adj_node.children.last().map(|c| c.arena)
            } else {
                adj_node.children.first().map(|c| c.arena)
            }
        }
    }

    /// find the next element in the tree
    pub fn next_elem(&self, path: Cursor) -> Option<Cursor> {
        self.next_same_level_in_node(path.leaf.into())
            .map(|x| Cursor {
                leaf: x.unwrap_leaf().into(),
                offset: 0,
            })
    }

    pub fn prev_elem(&self, path: Cursor) -> Option<Cursor> {
        self.prev_same_level_in_node(path.leaf.into())
            .map(|x| Cursor {
                leaf: x.unwrap_leaf().into(),
                offset: 0,
            })
    }

    #[inline(always)]
    pub fn root_cache(&self) -> &B::Cache {
        &self.internal.root_cache
    }

    /// This method will release the memory back to OS.
    /// Currently, it's just `*self = Self::new()`
    #[inline]
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.get_internal(self.internal.root).is_empty()
    }

    fn get_path(&self, idx: ArenaIndex) -> NodePath {
        #[cfg(target_arch = "wasm32")]
        {
            get_path_dyn(self, idx)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut path = NodePath::new();
            let mut node_idx = idx;
            let root = self.internal.root;
            while node_idx != root {
                match node_idx {
                    ArenaIndex::Leaf(leaf_idx) => {
                        let parent_idx = self.leaf_nodes.get(leaf_idx).unwrap().parent();
                        let parent = self.internal.get_internal(parent_idx);
                        let index = InternalTree::<B::Cache>::get_leaf_slot(leaf_idx, parent);
                        push_cap(&mut path, Idx::new(node_idx, index as u8));
                        node_idx = parent_idx;
                    }
                    ArenaIndex::Internal(_) => {
                        let node = self.internal.get_internal(node_idx);
                        push_cap(&mut path, Idx::new(node_idx, node.parent_slot));
                        node_idx = node.parent.unwrap();
                    }
                }
            }
            push_cap(&mut path, Idx::new(root, 0));
            path.reverse();
            path
        }
    }

    pub fn push(&mut self, elem: B::Elem) -> Cursor {
        let mut is_full = false;
        let mut parent_idx = self.internal.root;
        let mut update_cache_idx = parent_idx;
        let cache = B::get_elem_cache(&elem);
        let ans = if self.is_empty() {
            let data = self.alloc_leaf_child(elem, parent_idx.unwrap());
            let parent = self.internal.in_nodes.get_mut(parent_idx.unwrap()).unwrap();
            let ans = data.arena;
            push_cap(&mut parent.children, data);
            Cursor {
                leaf: ans.unwrap().into(),
                offset: 0,
            }
        } else {
            let leaf_idx = self.last_leaf().unwrap();
            let leaf = self.leaf_nodes.get_mut(leaf_idx.0).unwrap();
            parent_idx = leaf.parent();
            if leaf.elem.can_merge(&elem) {
                update_cache_idx = leaf_idx.into();
                let offset = leaf.elem.rle_len();
                leaf.elem.merge_right(&elem);
                Cursor {
                    leaf: leaf_idx,
                    offset,
                }
            } else {
                let data = self.alloc_leaf_child(elem, parent_idx.unwrap());
                let parent = self.internal.in_nodes.get_mut(parent_idx.unwrap()).unwrap();
                let ans = data.arena;
                update_cache_idx = parent_idx;
                push_cap(&mut parent.children, data);
                is_full = parent.is_full();
                Cursor {
                    leaf: ans.unwrap().into(),
                    offset: 0,
                }
            }
        };

        self.recursive_update_cache(
            update_cache_idx,
            B::USE_DIFF,
            if B::USE_DIFF {
                Some(B::new_cache_to_diff(&cache))
            } else {
                None
            },
        );
        if is_full {
            self.split(parent_idx);
        }

        ans
    }

    /// Returns (path, splitted_leaves), if it is still valid after this method.
    /// (If the leaf node is removed, the path will be None)
    pub fn update_leaf_by_search<Q: Query<B>>(
        &mut self,
        q: &Q::QueryArg,
        f: impl FnOnce(
            &mut B::Elem,
            QueryResult,
        ) -> Option<(B::CacheDiff, Option<B::Elem>, Option<B::Elem>)>,
    ) -> (Option<Cursor>, SplittedLeaves) {
        if self.is_empty() {
            panic!("update_leaf_by_search called on empty tree");
        }

        let mut finder = Q::init(q);
        let mut path = NodePath::default();
        let mut node_idx = self.internal.root;
        let mut child_arr_pos = 0;
        while let ArenaIndex::Internal(node_idx_inner) = node_idx {
            path.push(Idx {
                arena: ArenaIndex::Internal(node_idx_inner),
                arr: child_arr_pos,
            })
            .unwrap();
            let node = self.internal.in_nodes.get(node_idx_inner).unwrap();
            let result = finder.find_node(q, &node.children);
            child_arr_pos = result.index as u8;
            node_idx = node.children[result.index].arena;
        }

        let leaf = self.get_leaf_mut(node_idx);
        let (offset, found) = finder.confirm_elem(q, &leaf.elem);
        let ans = QueryResult {
            cursor: Cursor {
                leaf: node_idx.unwrap_leaf().into(),
                offset,
            },
            found,
        };
        let Some((diff, new_insert_1, new_insert_2)) = f(&mut leaf.elem, ans) else {
            return (Some(ans.cursor), SplittedLeaves::default());
        };

        self.finish_update_leaf_by_search(
            ans,
            path,
            node_idx,
            child_arr_pos,
            diff,
            new_insert_1,
            new_insert_2,
        )
    }

    #[cfg_attr(target_arch = "wasm32", inline(never))]
    #[allow(clippy::too_many_arguments)]
    fn finish_update_leaf_by_search(
        &mut self,
        ans: QueryResult,
        mut path: NodePath,
        node_idx: ArenaIndex,
        mut child_arr_pos: u8,
        diff: B::CacheDiff,
        new_insert_1: Option<B::Elem>,
        new_insert_2: Option<B::Elem>,
    ) -> (Option<Cursor>, SplittedLeaves) {
        let mut splitted = SplittedLeaves::default();
        if new_insert_2.is_some() {
            unimplemented!()
        }

        if self.leaf_nodes.get(node_idx.unwrap()).unwrap().elem.can_remove() {
            assert!(new_insert_1.is_none());
            assert!(new_insert_2.is_none());
            self.leaf_nodes.remove(node_idx.unwrap()).unwrap();
            let mut is_first = true;
            let mut is_child_lack = false;
            let mut child_idx = node_idx;

            while let Some(Idx {
                arena: parent_idx,
                arr: parent_arr_pos,
            }) = path.pop()
            {
                let parent = self.get_internal_mut(parent_idx);
                if is_first {
                    parent.children.remove(child_arr_pos as usize);
                    is_first = false;
                } else {
                    B::apply_cache_diff(&mut parent.children[child_arr_pos as usize].cache, &diff);
                }

                let is_lack = parent.is_lack();

                if is_child_lack {
                    self.handle_lack_single_layer(child_idx);
                }

                is_child_lack = is_lack;
                child_idx = parent_idx;
                child_arr_pos = parent_arr_pos;
            }

            B::apply_cache_diff(&mut self.internal.root_cache, &diff);

            if is_child_lack {
                let root = self.get_internal_mut(self.internal.root);
                if root.children.len() == 1 && !root.is_child_leaf() {
                    self.try_reduce_levels();
                }
            }

            return (None, splitted);
        }

        let mut new_cache_and_child = None;
        if let Some(new_insert_1) = new_insert_1 {
            let cache = B::get_elem_cache(&self.leaf_nodes.get(node_idx.unwrap()).unwrap().elem);
            let child = self.alloc_leaf_child(new_insert_1, path.last().unwrap().arena.unwrap());
            splitted.push(child.arena);
            new_cache_and_child = Some((cache, child));
        }

        while let Some(Idx {
            arena: parent_idx,
            arr: parent_arr_pos,
        }) = path.pop()
        {
            let parent = self.get_internal_mut(parent_idx);
            match take(&mut new_cache_and_child) {
                Some((cache, child)) => {
                    parent.children[child_arr_pos as usize].cache = cache;
                    insert_cap(&mut parent.children, child_arr_pos as usize + 1, child);
                    let is_full = parent.is_full();
                    if !parent.is_child_leaf() {
                        self.update_children_parent_slot_from(
                            parent_idx,
                            child_arr_pos as usize + 1,
                        );
                    }
                    if is_full {
                        let (_, _, this_cache, right_child) = self.split_node(parent_idx, None);
                        new_cache_and_child = Some((this_cache, right_child));
                    }
                }
                None => {
                    B::apply_cache_diff(&mut parent.children[child_arr_pos as usize].cache, &diff);
                }
            }

            child_arr_pos = parent_arr_pos;
        }

        if let Some((cache, child)) = new_cache_and_child {
            self.split_root(cache, child);
        } else {
            B::apply_cache_diff(&mut self.internal.root_cache, &diff);
        }

        (Some(ans.cursor), splitted)
    }

    pub fn diagnose_balance(&self) {
        fn count_lengths(iter: impl Iterator<Item = usize>) -> Vec<(usize, usize)> {
            let mut counts: Vec<(usize, usize)> = Vec::new();
            for len in iter {
                match counts.binary_search_by_key(&len, |(k, _)| *k) {
                    Ok(idx) => counts[idx].1 += 1,
                    Err(idx) => counts.insert(idx, (len, 1)),
                }
            }
            counts
        }

        let size_counter =
            count_lengths(self.internal.in_nodes.iter().map(|(_, n)| n.children.len()));
        dbg!(size_counter);

        let size_counter = count_lengths(self.leaf_nodes.iter().map(|(_, n)| n.elem.rle_len()));
        dbg!(size_counter);
    }

    pub fn internal_avg_children_num(&self) -> f64 {
        let mut sum = 0;
        for (_, node) in self.internal.in_nodes.iter() {
            sum += node.children.len();
        }
        sum as f64 / self.internal.in_nodes.len() as f64
    }

    pub fn prepend(&mut self, elem: B::Elem) -> Cursor {
        let Some(leaf_idx) = self.first_leaf() else {
            let parent_idx = self.internal.root;
            let data = self.alloc_leaf_child(elem, parent_idx.unwrap());
            let parent = self.internal.in_nodes.get_mut(parent_idx.unwrap()).unwrap();
            let ans = data.arena;
            push_cap(&mut parent.children, data);
            return Cursor {
                leaf: ans.unwrap().into(),
                offset: 0,
            };
        };
        let leaf = self.leaf_nodes.get_mut(leaf_idx.0).unwrap();
        let parent_idx = leaf.parent();
        let mut is_full = false;
        let ans = if elem.can_merge(&leaf.elem) {
            leaf.elem.merge_left(&elem);
            Cursor {
                leaf: leaf_idx,
                offset: 0,
            }
        } else {
            let parent_idx = leaf.parent;
            let data = self.alloc_leaf_child(elem, parent_idx);
            let parent = self.internal.in_nodes.get_mut(parent_idx).unwrap();
            let ans = data.arena;
            insert_cap(&mut parent.children, 0, data);
            is_full = parent.is_full();
            Cursor {
                leaf: ans.unwrap().into(),
                offset: 0,
            }
        };

        self.recursive_update_cache(leaf_idx.into(), B::USE_DIFF, None);
        if is_full {
            self.split(parent_idx);
        }

        ans
    }

    /// compare the position of a and b
    pub fn compare_pos(&self, a: Cursor, b: Cursor) -> Ordering {
        if a.leaf == b.leaf {
            return a.offset.cmp(&b.offset);
        }

        let leaf_a = self.leaf_nodes.get(a.leaf.0).unwrap();
        let leaf_b = self.leaf_nodes.get(b.leaf.0).unwrap();
        let mut node_a = self.get_internal(leaf_a.parent());
        if leaf_a.parent == leaf_b.parent {
            for child in node_a.children.iter() {
                if child.arena.unwrap() == a.leaf.0 {
                    return Ordering::Less;
                }
                if child.arena.unwrap() == b.leaf.0 {
                    return Ordering::Greater;
                }
            }
        }

        let mut node_b = self.get_internal(leaf_b.parent());
        while node_a.parent != node_b.parent {
            node_a = self.get_internal(node_a.parent.unwrap());
            node_b = self.get_internal(node_b.parent.unwrap());
        }

        node_a.parent_slot.cmp(&node_b.parent_slot)
    }

    /// Iterate the caches of previous nodes/elements.
    /// This method will visit as less caches as possible.
    /// For example, if all nodes in a subtree need to be visited, we will only visit the root cache.
    ///
    /// f: (node_cache, previous_sibling_elem, (this_elem, offset))
    #[allow(unused_mut)]
    pub fn visit_previous_caches<F>(&self, cursor: Cursor, mut f: F)
    where
        F: FnMut(PreviousCache<'_, B>),
    {
        #[cfg(target_arch = "wasm32")]
        {
            self.visit_previous_caches_dyn(cursor, &mut f);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.visit_previous_caches_impl(cursor, f);
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[inline(never)]
    fn visit_previous_caches_dyn(&self, cursor: Cursor, f: &mut dyn FnMut(PreviousCache<'_, B>)) {
        self.visit_previous_caches_impl(cursor, f);
    }

    fn visit_previous_caches_impl<F>(&self, cursor: Cursor, mut f: F)
    where
        F: FnMut(PreviousCache<'_, B>),
    {
        // the last index of path points to the leaf element
        let path = self.get_path(cursor.leaf.into());
        let mut path_index = 0;
        let mut child_index = 0;
        let mut node = self.get_internal(path[path_index].arena);
        'outer: loop {
            if path_index + 1 >= path.len() {
                break;
            }

            while child_index == path.get(path_index + 1).map(|x| x.arr).unwrap() {
                path_index += 1;
                if path_index + 1 < path.len() {
                    node = self.get_internal(path[path_index].arena);
                    child_index = 0;
                } else {
                    break 'outer;
                }
            }

            f(PreviousCache::NodeCache(
                &node.children[child_index as usize].cache,
            ));
            child_index += 1;
        }

        let node = self.leaf_nodes.get(cursor.leaf.0).unwrap();
        f(PreviousCache::ThisElemAndOffset {
            elem: &node.elem,
            offset: cursor.offset,
        });
    }

    /// Iterate over the leaf elements in the tree if the filter returns true for all its ancestors' caches, including its own cache.
    pub fn iter_with_filter<'a, R: Default + Copy + AddAssign + 'a>(
        &'a self,
        mut f: impl FnMut(&B::Cache) -> (bool, R) + 'a,
    ) -> impl Iterator<Item = (R, &'a B::Elem)> + 'a {
        let mut queue = VecDeque::new();
        queue.push_back((self.internal.root, R::default()));
        std::iter::from_fn(move || {
            while let Some((node_idx, mut r)) = queue.pop_front() {
                match node_idx {
                    ArenaIndex::Leaf(leaf) => {
                        let node = self.leaf_nodes.get(leaf).unwrap();
                        return Some((r, &node.elem));
                    }
                    ArenaIndex::Internal(idx) => {
                        let node = self.internal.in_nodes.get(idx).unwrap();
                        for child in node.children.iter() {
                            let (drill, new_r) = f(&child.cache);
                            if drill {
                                queue.push_back((child.arena, r));
                            }
                            r += new_r;
                        }
                    }
                }
            }

            None
        })
    }

    /// This method allows users to update the caches and the elements with a filter.
    ///
    /// If `f` returns true for a node, it will drill down into the subtree whose root is the node.
    ///
    /// It's the caller's responsibility to ensure the invariance of caches being up to date.
    pub fn update_cache_and_elem_with_filter<'a>(
        &'a mut self,
        mut f: impl FnMut(&mut B::Cache) -> bool + 'a,
        mut g: impl FnMut(&mut B::Elem) + 'a,
    ) {
        let mut stack = vec![self.internal.root];
        while let Some(node_idx) = stack.pop() {
            match node_idx {
                ArenaIndex::Leaf(leaf) => {
                    let node = self.leaf_nodes.get_mut(leaf).unwrap();
                    g(&mut node.elem);
                }
                ArenaIndex::Internal(idx) => {
                    let node = self.internal.in_nodes.get_mut(idx).unwrap();
                    for child in node.children.iter_mut() {
                        if f(&mut child.cache) {
                            stack.push(child.arena);
                        }
                    }
                }
            }
        }
    }

    pub fn depth(&self) -> usize {
        let mut depth = 0;
        let mut index = self.internal.root;
        let mut node = self
            .internal
            .in_nodes
            .get(index.unwrap_internal())
            .unwrap();
        loop {
            depth += 1;
            index = node.children.first().unwrap().arena;
            match index {
                ArenaIndex::Leaf(_) => return depth,
                ArenaIndex::Internal(index) => {
                    node = self.internal.in_nodes.get(index).unwrap();
                }
            }
        }
    }
}

pub enum PreviousCache<'a, B: BTreeTrait> {
    NodeCache(&'a B::Cache),
    PrevSiblingElem(&'a B::Elem),
    ThisElemAndOffset { elem: &'a B::Elem, offset: usize },
}

impl<B: BTreeTrait> BTree<B> {
    pub fn check(&self) {
        // check cache
        let mut leaf_level = None;
        for (index, node) in self.internal.in_nodes.iter() {
            if index != self.internal.root.unwrap() {
                assert!(!node.is_empty());
            }

            for (i, child_info) in node.children.iter().enumerate() {
                if matches!(child_info.arena, ArenaIndex::Internal(_)) {
                    assert!(!node.is_child_leaf());
                    let child = self.get_internal(child_info.arena);
                    let mut cache = Default::default();
                    Self::calc_node_cache(child, &mut cache, None);
                    assert_eq!(child.parent_slot, i as u8);
                    assert_eq!(child.parent, Some(ArenaIndex::Internal(index)));
                    assert_eq!(
                        cache, child_info.cache,
                        "index={:?} child_index={:?}",
                        index, child_info.arena
                    );
                }
            }

            if let Some(parent) = node.parent {
                let parent = self.get_internal(parent);
                assert_eq!(
                    parent.children[node.parent_slot as usize].arena,
                    ArenaIndex::Internal(index)
                );
                self.get_path(ArenaIndex::Internal(index));
            } else {
                assert_eq!(index, self.internal.root.unwrap_internal())
            }
        }

        let root = self.get_internal(self.internal.root);
        let mut root_cache = Default::default();
        Self::calc_node_cache(root, &mut root_cache, None);
        assert_eq!(&self.internal.root_cache, &root_cache);

        for (leaf_index, leaf_node) in self.leaf_nodes.iter() {
            let mut length = 1;
            let mut node_idx = leaf_node.parent;
            while node_idx != self.internal.root.unwrap() {
                let node = self.get_internal(ArenaIndex::Internal(node_idx));
                length += 1;
                node_idx = node.parent.unwrap().unwrap();
            }
            match leaf_level {
                Some(expected) => {
                    if length != expected {
                        dbg!(leaf_index, leaf_node);
                        assert_eq!(length, expected);
                    }
                }
                None => {
                    leaf_level = Some(length);
                }
            }

            let cache = B::get_elem_cache(&leaf_node.elem);
            let parent = self.get_internal(leaf_node.parent());
            assert_eq!(
                parent
                    .children
                    .iter()
                    .find(|x| x.arena.unwrap_leaf() == leaf_index)
                    .unwrap()
                    .cache,
                cache
            );
            self.get_path(ArenaIndex::Leaf(leaf_index));
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[inline(never)]
fn finish_from_iter_dyn(
    ops: &mut dyn InternalNodeOps,
    mut level_nodes: Vec<RawArenaIndex>,
    max_child_size: usize,
) {
    // Recursively create internal nodes at higher levels until we reach root.
    while level_nodes.len() > 1 {
        let parent_num = level_nodes.len().div_ceil(max_child_size);
        let children = core::mem::replace(&mut level_nodes, Vec::with_capacity(parent_num));
        level_nodes.push(ops.alloc_empty_internal());

        let mut parent_slot = 0usize;
        for child_arena in children {
            let cur_parent = *level_nodes.last().unwrap();
            if ops.children_len(ArenaIndex::Internal(cur_parent)) >= max_child_size {
                level_nodes.push(ops.alloc_empty_internal());
            }
            let parent_arena = *level_nodes.last().unwrap();
            ops.set_internal_parent_and_slot(
                ArenaIndex::Internal(child_arena),
                Some(ArenaIndex::Internal(parent_arena)),
                parent_slot as u8,
            );
            parent_slot = (parent_slot + 1) % max_child_size;
            ops.push_recalculated_internal_child(parent_arena, child_arena);
        }

        debug_assert_eq!(parent_num, level_nodes.len());
    }

    debug_assert_eq!(level_nodes.len(), 1);
    let root_arena = level_nodes[0];
    ops.recalc_node_as_root(ArenaIndex::Internal(root_arena));
    ops.swap_root_remove_old(root_arena);
}

#[cfg(not(target_arch = "wasm32"))]
fn finish_from_iter_direct<B: BTreeTrait>(
    tree: &mut BTree<B>,
    mut level_nodes: Vec<RawArenaIndex>,
    max_child_size: usize,
) {
    while level_nodes.len() > 1 {
        let parent_num = level_nodes.len().div_ceil(max_child_size);
        let children = core::mem::replace(&mut level_nodes, Vec::with_capacity(parent_num));
        let mut parent_arena = tree.internal.in_nodes.insert(Default::default());
        level_nodes.push(parent_arena);
        let mut parent_children: HeaplessVec<RawChild<B::Cache>, MAX_CHILDREN_NUM> =
            HeaplessVec::new();

        for child_arena in children {
            if parent_children.len() >= max_child_size {
                tree.internal
                    .in_nodes
                    .get_mut(parent_arena)
                    .unwrap()
                    .children = core::mem::take(&mut parent_children);
                parent_arena = tree.internal.in_nodes.insert(Default::default());
                level_nodes.push(parent_arena);
            }
            let parent_slot = parent_children.len() as u8;
            let child_node = tree.internal.in_nodes.get_mut(child_arena).unwrap();
            child_node.parent = Some(ArenaIndex::Internal(parent_arena));
            child_node.parent_slot = parent_slot;
            let mut cache = B::Cache::default();
            B::calc_cache_internal(&mut cache, &child_node.children);
            push_cap(
                &mut parent_children,
                RawChild::new(ArenaIndex::Internal(child_arena), cache),
            );
        }
        tree.internal
            .in_nodes
            .get_mut(parent_arena)
            .unwrap()
            .children = parent_children;

        debug_assert_eq!(parent_num, level_nodes.len());
    }

    debug_assert_eq!(level_nodes.len(), 1);
    let root_arena = level_nodes[0];
    let mut root_cache = B::Cache::default();
    B::calc_cache_internal(
        &mut root_cache,
        &tree.internal.in_nodes.get(root_arena).unwrap().children,
    );
    tree.internal.root_cache = root_cache;
    let old = tree.internal.root.unwrap_internal();
    if old != root_arena {
        tree.internal.in_nodes.remove(old);
        tree.internal.root = ArenaIndex::Internal(root_arena);
    }
}

impl<B: BTreeTrait, T: Into<B::Elem>> FromIterator<T> for BTree<B> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut tree = Self::new();
        let iter = iter.into_iter();
        let min_size = iter.size_hint().0;
        tree.leaf_nodes.reserve(min_size);
        let max_child_size = MAX_CHILDREN_NUM - 2;

        let parent_num = min_size.div_ceil(max_child_size);
        let mut cur_parent = tree.internal.in_nodes.insert(Default::default());
        let mut level_nodes: Vec<RawArenaIndex> = Vec::with_capacity(parent_num.max(1));
        level_nodes.push(cur_parent);
        let mut cur_children: HeaplessVec<RawChild<B::Cache>, MAX_CHILDREN_NUM> =
            HeaplessVec::new();

        // Create all leaf nodes and buffer each direct internal parent's child list locally.
        for elem in iter {
            if cur_children.len() >= max_child_size {
                tree.internal
                    .in_nodes
                    .get_mut(cur_parent)
                    .unwrap()
                    .children = core::mem::take(&mut cur_children);
                cur_parent = tree.internal.in_nodes.insert(Default::default());
                level_nodes.push(cur_parent);
            }
            let leaf = LeafNode {
                elem: elem.into(),
                parent: cur_parent,
            };
            let cache = B::get_elem_cache(&leaf.elem);
            let leaf_index = tree.leaf_nodes.insert(leaf);
            push_cap(
                &mut cur_children,
                RawChild {
                    arena: ArenaIndex::Leaf(leaf_index),
                    cache,
                },
            );
        }
        tree.internal
            .in_nodes
            .get_mut(cur_parent)
            .unwrap()
            .children = cur_children;

        #[cfg(target_arch = "wasm32")]
        finish_from_iter_dyn(&mut tree, level_nodes, max_child_size);
        #[cfg(not(target_arch = "wasm32"))]
        finish_from_iter_direct(&mut tree, level_nodes, max_child_size);
        tree
    }
}

struct SplitInfo {
    new_pos: Option<Cursor>,
    parent_idx: RawArenaIndex,
    insert_slot: usize,
    new_leaf: Option<ArenaIndex>,
}

impl<B: BTreeTrait> Default for BTree<B> {
    fn default() -> Self {
        Self::new()
    }
}

fn delete_range<T: Clone, const N: usize>(
    arr: &mut heapless::Vec<T, N>,
    range: impl RangeBounds<usize>,
) {
    let Range { start, end } = rle::resolve_range_bounds(range, arr.len());

    if start == end {
        return;
    }

    if end - start == 1 {
        arr.remove(start);
        return;
    }

    let mut ans = from_slice_cap(&arr[..start]);
    extend_from_slice_cap(&mut ans, &arr[end..]);
    *arr = ans;
}
