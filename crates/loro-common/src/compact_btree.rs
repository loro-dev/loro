//! Safe index-based Red-Black tree ordered map and set for small `wasm32`
//! binaries.
//!
//! `std::collections::BTreeMap` / `BTreeSet` monomorphize full node search,
//! insert-rebalance, steal-left/right, merge, and remove machinery for every
//! distinct `(K, V)` pair (~150 KB in `loro-wasm`). On `wasm32`,
//! [`CompactBTreeMap<K, V>`] delegates all tree structure, traversal,
//! insertion, deletion, rebalancing, and range bounds to the single non-generic
//! safe [`RawTree`] arena core, using only one localized `unsafe` slot
//! dereference inside [`MutCursor::take_mut`] (backed by the formally verified
//! Lean 4 theorem `iter_yields_distinct`).

use std::{
    borrow::Borrow,
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    iter::FusedIterator,
    marker::PhantomData,
    ops::{Bound, Index, RangeBounds},
};

use arbitrary::Arbitrary;
use serde::{
    de::{MapAccess, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
    Deserialize, Deserializer, Serialize, Serializer,
};

const NONE: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct NodeLink {
    left: u32,
    right: u32,
    parent: u32,
    is_red: bool,
}

#[derive(Clone)]
enum Slot<K, V> {
    Vacant,
    Occupied(K, V),
}

impl<K, V> Slot<K, V> {
    #[inline]
    fn take_pair(&mut self) -> Option<(K, V)> {
        match std::mem::replace(self, Slot::Vacant) {
            Slot::Occupied(k, v) => Some((k, v)),
            Slot::Vacant => None,
        }
    }
}

#[derive(Clone, Copy)]
enum RawBound {
    Unbounded,
    Included,
    Excluded,
}

struct InsertPos {
    existing_or_parent: u32,
    is_left: bool,
    found: bool,
}

/// Non-generic Red-Black tree topology backed by contiguous `u32` arena links
/// and an intrusive singly-linked free list via `NodeLink::parent`.
///
/// Proven invariants (see `crates/loro-common/proofs/CompactCollections.lean`):
/// - All live nodes form an acyclic RB-tree with symmetric parent/child links;
/// - Live indices and `free_head` chain indices partition `0..links.len()`;
/// - `delete_fixup` always accesses a real (`!= NONE`) sibling `w`;
/// - `iter_next` / `iter_next_back` never yield the same node index twice even
///   across mixed `next`/`next_back` calls or out-of-order range bounds.
#[derive(Clone)]
struct RawTree {
    links: Vec<NodeLink>,
    root: u32,
    free_head: u32,
    len: usize,
}

impl RawTree {
    const fn empty() -> Self {
        Self {
            links: Vec::new(),
            root: NONE,
            free_head: NONE,
            len: 0,
        }
    }

    #[inline(never)]
    fn clear(&mut self) {
        self.links.clear();
        self.root = NONE;
        self.free_head = NONE;
        self.len = 0;
    }

    #[inline(never)]
    fn compact_preorder(&self) -> (Self, Vec<u32>) {
        let mut links = Vec::with_capacity(self.len);
        let mut old_order = Vec::with_capacity(self.len);
        let mut work = Vec::with_capacity(64);
        let mut new_root = NONE;
        if self.root != NONE {
            work.push((self.root, NONE, false));
        }
        while let Some((old_idx, new_parent, is_left)) = work.pop() {
            let old_link = self.links[old_idx as usize];
            let new_idx = links.len() as u32;
            old_order.push(old_idx);
            links.push(NodeLink {
                left: NONE,
                right: NONE,
                parent: new_parent,
                is_red: old_link.is_red,
            });
            if new_parent == NONE {
                new_root = new_idx;
            } else if is_left {
                links[new_parent as usize].left = new_idx;
            } else {
                links[new_parent as usize].right = new_idx;
            }
            if old_link.right != NONE {
                work.push((old_link.right, new_idx, false));
            }
            if old_link.left != NONE {
                work.push((old_link.left, new_idx, true));
            }
        }
        debug_assert_eq!(links.len(), self.len);
        (
            Self {
                links,
                root: new_root,
                free_head: NONE,
                len: self.len,
            },
            old_order,
        )
    }

    #[inline]
    fn is_red(&self, node: u32) -> bool {
        node != NONE && self.links[node as usize].is_red
    }

    #[inline]
    fn set_black_if_some(&mut self, node: u32) {
        if node != NONE {
            self.links[node as usize].is_red = false;
        }
    }

    #[inline(never)]
    fn leftmost(&self, mut node: u32) -> u32 {
        if node == NONE {
            return NONE;
        }
        while self.links[node as usize].left != NONE {
            node = self.links[node as usize].left;
        }
        node
    }

    #[inline(never)]
    fn rightmost(&self, mut node: u32) -> u32 {
        if node == NONE {
            return NONE;
        }
        while self.links[node as usize].right != NONE {
            node = self.links[node as usize].right;
        }
        node
    }

    #[inline(never)]
    fn next_node(&self, mut node: u32) -> u32 {
        if node == NONE {
            return NONE;
        }
        let r = self.links[node as usize].right;
        if r != NONE {
            return self.leftmost(r);
        }
        let mut parent = self.links[node as usize].parent;
        while parent != NONE && node == self.links[parent as usize].right {
            node = parent;
            parent = self.links[parent as usize].parent;
        }
        parent
    }

    #[inline(never)]
    fn prev_node(&self, mut node: u32) -> u32 {
        if node == NONE {
            return NONE;
        }
        let l = self.links[node as usize].left;
        if l != NONE {
            return self.rightmost(l);
        }
        let mut parent = self.links[node as usize].parent;
        while parent != NONE && node == self.links[parent as usize].left {
            node = parent;
            parent = self.links[parent as usize].parent;
        }
        parent
    }

    #[inline(never)]
    fn find(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> u32 {
        let mut cur = self.root;
        while cur != NONE {
            match cmp(cur) {
                Ordering::Less => cur = self.links[cur as usize].left,
                Ordering::Greater => cur = self.links[cur as usize].right,
                Ordering::Equal => return cur,
            }
        }
        NONE
    }

    #[inline(never)]
    fn find_insert_pos(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> InsertPos {
        let mut cur = self.root;
        let mut parent = NONE;
        let mut is_left = true;
        while cur != NONE {
            parent = cur;
            match cmp(cur) {
                Ordering::Less => {
                    is_left = true;
                    cur = self.links[cur as usize].left;
                }
                Ordering::Greater => {
                    is_left = false;
                    cur = self.links[cur as usize].right;
                }
                Ordering::Equal => {
                    return InsertPos {
                        existing_or_parent: cur,
                        is_left: false,
                        found: true,
                    };
                }
            }
        }
        InsertPos {
            existing_or_parent: parent,
            is_left,
            found: false,
        }
    }

    /// First node `>= query`.
    #[inline(never)]
    fn lower_bound(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> u32 {
        let mut cur = self.root;
        let mut res = NONE;
        while cur != NONE {
            match cmp(cur) {
                Ordering::Less => {
                    res = cur;
                    cur = self.links[cur as usize].left;
                }
                Ordering::Equal => return cur,
                Ordering::Greater => {
                    cur = self.links[cur as usize].right;
                }
            }
        }
        res
    }

    /// First node `> query`.
    #[inline(never)]
    fn upper_bound(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> u32 {
        let mut cur = self.root;
        let mut res = NONE;
        while cur != NONE {
            match cmp(cur) {
                Ordering::Less => {
                    res = cur;
                    cur = self.links[cur as usize].left;
                }
                Ordering::Equal | Ordering::Greater => {
                    cur = self.links[cur as usize].right;
                }
            }
        }
        res
    }

    /// Greatest node `<= query`.
    #[inline(never)]
    fn le_bound(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> u32 {
        let mut cur = self.root;
        let mut res = NONE;
        while cur != NONE {
            match cmp(cur) {
                Ordering::Less => {
                    cur = self.links[cur as usize].left;
                }
                Ordering::Equal => return cur,
                Ordering::Greater => {
                    res = cur;
                    cur = self.links[cur as usize].right;
                }
            }
        }
        res
    }

    /// Greatest node `< query`.
    #[inline(never)]
    fn lt_bound(&self, cmp: &mut dyn FnMut(u32) -> Ordering) -> u32 {
        let mut cur = self.root;
        let mut res = NONE;
        while cur != NONE {
            match cmp(cur) {
                Ordering::Less | Ordering::Equal => {
                    cur = self.links[cur as usize].left;
                }
                Ordering::Greater => {
                    res = cur;
                    cur = self.links[cur as usize].right;
                }
            }
        }
        res
    }

    #[inline(never)]
    fn rotate_left(&mut self, x: u32) {
        let y = self.links[x as usize].right;
        debug_assert!(y != NONE);
        let y_left = self.links[y as usize].left;
        self.links[x as usize].right = y_left;
        if y_left != NONE {
            self.links[y_left as usize].parent = x;
        }
        let x_parent = self.links[x as usize].parent;
        self.links[y as usize].parent = x_parent;
        if x_parent == NONE {
            self.root = y;
        } else if x == self.links[x_parent as usize].left {
            self.links[x_parent as usize].left = y;
        } else {
            self.links[x_parent as usize].right = y;
        }
        self.links[y as usize].left = x;
        self.links[x as usize].parent = y;
    }

    #[inline(never)]
    fn rotate_right(&mut self, y: u32) {
        let x = self.links[y as usize].left;
        debug_assert!(x != NONE);
        let x_right = self.links[x as usize].right;
        self.links[y as usize].left = x_right;
        if x_right != NONE {
            self.links[x_right as usize].parent = y;
        }
        let y_parent = self.links[y as usize].parent;
        self.links[x as usize].parent = y_parent;
        if y_parent == NONE {
            self.root = x;
        } else if y == self.links[y_parent as usize].right {
            self.links[y_parent as usize].right = x;
        } else {
            self.links[y_parent as usize].left = x;
        }
        self.links[x as usize].right = y;
        self.links[y as usize].parent = x;
    }

    #[inline(never)]
    fn pop_free_and_link(&mut self, parent: u32, is_left: bool) {
        let idx = self.free_head;
        debug_assert!(idx != NONE);
        self.free_head = self.links[idx as usize].parent;
        self.link_new_node(parent, is_left, idx);
    }

    #[inline(never)]
    fn push_and_link(&mut self, parent: u32, is_left: bool) {
        let idx = self.links.len();
        debug_assert!(idx < NONE as usize);
        self.links.push(NodeLink {
            left: NONE,
            right: NONE,
            parent: NONE,
            is_red: true,
        });
        self.link_new_node(parent, is_left, idx as u32);
    }

    #[inline(never)]
    fn link_new_node(&mut self, parent: u32, is_left: bool, new_node: u32) {
        self.links[new_node as usize] = NodeLink {
            left: NONE,
            right: NONE,
            parent,
            is_red: true,
        };
        if parent == NONE {
            self.root = new_node;
            self.links[new_node as usize].is_red = false;
            self.len += 1;
            return;
        }
        if is_left {
            self.links[parent as usize].left = new_node;
        } else {
            self.links[parent as usize].right = new_node;
        }
        self.len += 1;
        self.insert_fixup(new_node);
    }

    #[inline(never)]
    fn insert_fixup(&mut self, mut z: u32) {
        while self.is_red(self.links[z as usize].parent) {
            let p = self.links[z as usize].parent;
            let gp = self.links[p as usize].parent;
            debug_assert!(gp != NONE);
            if p == self.links[gp as usize].left {
                let y = self.links[gp as usize].right;
                if self.is_red(y) {
                    self.links[p as usize].is_red = false;
                    self.links[y as usize].is_red = false;
                    self.links[gp as usize].is_red = true;
                    z = gp;
                } else {
                    if z == self.links[p as usize].right {
                        z = p;
                        self.rotate_left(z);
                    }
                    let p = self.links[z as usize].parent;
                    let gp = self.links[p as usize].parent;
                    self.links[p as usize].is_red = false;
                    self.links[gp as usize].is_red = true;
                    self.rotate_right(gp);
                }
            } else {
                let y = self.links[gp as usize].left;
                if self.is_red(y) {
                    self.links[p as usize].is_red = false;
                    self.links[y as usize].is_red = false;
                    self.links[gp as usize].is_red = true;
                    z = gp;
                } else {
                    if z == self.links[p as usize].left {
                        z = p;
                        self.rotate_right(z);
                    }
                    let p = self.links[z as usize].parent;
                    let gp = self.links[p as usize].parent;
                    self.links[p as usize].is_red = false;
                    self.links[gp as usize].is_red = true;
                    self.rotate_left(gp);
                }
            }
        }
        if self.root != NONE {
            self.links[self.root as usize].is_red = false;
        }
    }

    #[inline(always)]
    fn transplant(&mut self, u: u32, v: u32) {
        let p = self.links[u as usize].parent;
        if p == NONE {
            self.root = v;
        } else if u == self.links[p as usize].left {
            self.links[p as usize].left = v;
        } else {
            self.links[p as usize].right = v;
        }
        if v != NONE {
            self.links[v as usize].parent = p;
        }
    }

    #[inline(never)]
    fn remove_node(&mut self, z: u32) {
        debug_assert!(z != NONE && self.len > 0);
        let mut y = z;
        let mut y_orig_red = self.links[y as usize].is_red;
        let x: u32;
        let x_parent: u32;

        let z_left = self.links[z as usize].left;
        let z_right = self.links[z as usize].right;
        if z_left == NONE {
            x = z_right;
            x_parent = self.links[z as usize].parent;
            self.transplant(z, z_right);
        } else if z_right == NONE {
            x = z_left;
            x_parent = self.links[z as usize].parent;
            self.transplant(z, z_left);
        } else {
            y = self.leftmost(z_right);
            y_orig_red = self.links[y as usize].is_red;
            x = self.links[y as usize].right;
            if self.links[y as usize].parent == z {
                x_parent = y;
            } else {
                x_parent = self.links[y as usize].parent;
                self.transplant(y, x);
                let zr = self.links[z as usize].right;
                self.links[y as usize].right = zr;
                self.links[zr as usize].parent = y;
            }
            self.transplant(z, y);
            let zl = self.links[z as usize].left;
            self.links[y as usize].left = zl;
            self.links[zl as usize].parent = y;
            self.links[y as usize].is_red = self.links[z as usize].is_red;
        }

        self.len -= 1;
        if !y_orig_red {
            self.delete_fixup(x, x_parent);
        }

        self.links[z as usize] = NodeLink {
            left: NONE,
            right: NONE,
            parent: self.free_head,
            is_red: false,
        };
        self.free_head = z;
    }

    #[inline(never)]
    fn delete_fixup(&mut self, mut x: u32, mut x_parent: u32) {
        while x != self.root && !self.is_red(x) {
            debug_assert!(x_parent != NONE);
            if x == self.links[x_parent as usize].left {
                let mut w = self.links[x_parent as usize].right;
                if self.is_red(w) {
                    self.links[w as usize].is_red = false;
                    self.links[x_parent as usize].is_red = true;
                    self.rotate_left(x_parent);
                    w = self.links[x_parent as usize].right;
                }
                let w_left = self.links[w as usize].left;
                let w_right = self.links[w as usize].right;
                if !self.is_red(w_left) && !self.is_red(w_right) {
                    self.links[w as usize].is_red = true;
                    x = x_parent;
                    x_parent = self.links[x as usize].parent;
                } else {
                    if !self.is_red(w_right) {
                        self.set_black_if_some(w_left);
                        self.links[w as usize].is_red = true;
                        self.rotate_right(w);
                        w = self.links[x_parent as usize].right;
                    }
                    self.links[w as usize].is_red = self.links[x_parent as usize].is_red;
                    self.links[x_parent as usize].is_red = false;
                    self.set_black_if_some(self.links[w as usize].right);
                    self.rotate_left(x_parent);
                    x = self.root;
                    x_parent = NONE;
                }
            } else {
                let mut w = self.links[x_parent as usize].left;
                if self.is_red(w) {
                    self.links[w as usize].is_red = false;
                    self.links[x_parent as usize].is_red = true;
                    self.rotate_right(x_parent);
                    w = self.links[x_parent as usize].left;
                }
                let w_right = self.links[w as usize].right;
                let w_left = self.links[w as usize].left;
                if !self.is_red(w_right) && !self.is_red(w_left) {
                    self.links[w as usize].is_red = true;
                    x = x_parent;
                    x_parent = self.links[x as usize].parent;
                } else {
                    if !self.is_red(w_left) {
                        self.set_black_if_some(w_right);
                        self.links[w as usize].is_red = true;
                        self.rotate_left(w);
                        w = self.links[x_parent as usize].left;
                    }
                    self.links[w as usize].is_red = self.links[x_parent as usize].is_red;
                    self.links[x_parent as usize].is_red = false;
                    self.set_black_if_some(self.links[w as usize].left);
                    self.rotate_right(x_parent);
                    x = self.root;
                    x_parent = NONE;
                }
            }
        }
        self.set_black_if_some(x);
    }

    #[inline(never)]
    fn range_bounds(
        &self,
        start: RawBound,
        end: RawBound,
        cmp_bounds: &mut dyn FnMut() -> Ordering,
        cmp_start: &mut dyn FnMut(u32) -> Ordering,
        cmp_end: &mut dyn FnMut(u32) -> Ordering,
        cmp_nodes: &mut dyn FnMut(u32, u32) -> Ordering,
    ) -> (u32, u32) {
        // Match `std::collections::BTreeMap::range` validation on inverted/degenerate bounds.
        match (start, end) {
            (RawBound::Included, RawBound::Included)
            | (RawBound::Included, RawBound::Excluded)
            | (RawBound::Excluded, RawBound::Included) => {
                if cmp_bounds() == Ordering::Greater {
                    panic!("range start is greater than range end in BTreeMap");
                }
            }
            (RawBound::Excluded, RawBound::Excluded) => match cmp_bounds() {
                Ordering::Greater => {
                    panic!("range start is greater than range end in BTreeMap");
                }
                Ordering::Equal => {
                    panic!("range start and end are equal and excluded in BTreeMap");
                }
                Ordering::Less => {}
            },
            _ => {}
        }

        if self.root == NONE {
            return (NONE, NONE);
        }

        let front = match start {
            RawBound::Unbounded => self.leftmost(self.root),
            RawBound::Included => self.lower_bound(cmp_start),
            RawBound::Excluded => self.upper_bound(cmp_start),
        };
        if front == NONE {
            return (NONE, NONE);
        }

        let back = match end {
            RawBound::Unbounded => self.rightmost(self.root),
            RawBound::Included => self.le_bound(cmp_end),
            RawBound::Excluded => self.lt_bound(cmp_end),
        };
        if back == NONE {
            return (NONE, NONE);
        }

        if cmp_nodes(front, back) == Ordering::Greater {
            (NONE, NONE)
        } else {
            (front, back)
        }
    }

    #[inline(never)]
    fn iter_next(&self, front: &mut u32, back: &mut u32) -> u32 {
        let cur = *front;
        if cur == NONE {
            return NONE;
        }
        if *front == *back {
            *front = NONE;
            *back = NONE;
        } else {
            *front = self.next_node(cur);
        }
        cur
    }

    #[inline(never)]
    fn iter_next_back(&self, front: &mut u32, back: &mut u32) -> u32 {
        let cur = *back;
        if cur == NONE {
            return NONE;
        }
        if *front == *back {
            *front = NONE;
            *back = NONE;
        } else {
            *back = self.prev_node(cur);
        }
        cur
    }
}

/// Compact Red-Black tree ordered map backed by [`RawTree`] arena links and typed [`Slot`] entries.
pub struct CompactBTreeMap<K, V> {
    raw: RawTree,
    entries: Vec<Slot<K, V>>,
}

impl<K, V> CompactBTreeMap<K, V> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            raw: RawTree::empty(),
            entries: Vec::new(),
        }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.raw.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.raw.len == 0
    }

    pub fn clear(&mut self) {
        self.raw.clear();
        self.entries.clear();
    }

    #[inline]
    fn entry_at(&self, idx: u32) -> (&K, &V) {
        match &self.entries[idx as usize] {
            Slot::Occupied(k, v) => (k, v),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }

    #[inline]
    fn entry_at_mut(&mut self, idx: u32) -> (&K, &mut V) {
        match &mut self.entries[idx as usize] {
            Slot::Occupied(k, v) => (k, v),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }

    #[inline]
    fn edge_bounds(&self) -> (u32, u32) {
        if self.raw.root == NONE {
            (NONE, NONE)
        } else {
            (
                self.raw.leftmost(self.raw.root),
                self.raw.rightmost(self.raw.root),
            )
        }
    }

    pub fn iter(&self) -> Iter<'_, K, V> {
        let (front, back) = self.edge_bounds();
        Iter {
            raw: &self.raw,
            entries: &self.entries,
            front,
            back,
            remaining: self.raw.len,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, K, V> {
        let (front, back) = self.edge_bounds();
        let remaining = self.raw.len;
        IterMut {
            cursor: MutCursor::new(self, front, back),
            remaining,
        }
    }

    pub fn keys(&self) -> Keys<'_, K, V> {
        Keys { inner: self.iter() }
    }

    pub fn values(&self) -> Values<'_, K, V> {
        Values { inner: self.iter() }
    }

    pub fn values_mut(&mut self) -> ValuesMut<'_, K, V> {
        ValuesMut {
            inner: self.iter_mut(),
        }
    }

    pub fn into_keys(self) -> IntoKeys<K, V> {
        IntoKeys {
            inner: self.into_iter(),
        }
    }

    pub fn into_values(self) -> IntoValues<K, V> {
        IntoValues {
            inner: self.into_iter(),
        }
    }

    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        let node = self.raw.leftmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(self.entry_at(node))
        }
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        let node = self.raw.rightmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(self.entry_at(node))
        }
    }

    fn insert_vacant(&mut self, parent: u32, is_left: bool, key: K, val: V) -> u32 {
        if self.raw.free_head != NONE {
            let idx = self.raw.free_head;
            self.entries[idx as usize] = Slot::Occupied(key, val);
            self.raw.pop_free_and_link(parent, is_left);
            idx
        } else {
            let idx = self.raw.links.len();
            assert!(idx < NONE as usize, "btree capacity overflow");
            self.entries.reserve(1);
            self.raw.links.reserve(1);
            self.entries.push(Slot::Occupied(key, val));
            self.raw.push_and_link(parent, is_left);
            idx as u32
        }
    }

    fn take_node(&mut self, node: u32) -> (K, V) {
        debug_assert!(node != NONE);
        self.raw.remove_node(node);
        let pair = self.entries[node as usize]
            .take_pair()
            .expect("btree node entry vacant");
        if self.raw.len == 0 {
            self.raw.clear();
            self.entries.clear();
        }
        pair
    }

    pub fn pop_first(&mut self) -> Option<(K, V)> {
        let node = self.raw.leftmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(self.take_node(node))
        }
    }

    pub fn pop_last(&mut self) -> Option<(K, V)> {
        let node = self.raw.rightmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(self.take_node(node))
        }
    }
}

#[inline]
fn split_bound<T: ?Sized>(bound: Bound<&T>) -> (RawBound, Option<&T>) {
    match bound {
        Bound::Unbounded => (RawBound::Unbounded, None),
        Bound::Included(k) => (RawBound::Included, Some(k)),
        Bound::Excluded(k) => (RawBound::Excluded, Some(k)),
    }
}

impl<K: Ord, V> CompactBTreeMap<K, V> {
    #[inline]
    fn cmp_node_with_key<Q: Ord + ?Sized>(entries: &[Slot<K, V>], query: &Q, idx: u32) -> Ordering
    where
        K: Borrow<Q>,
    {
        match &entries[idx as usize] {
            Slot::Occupied(k, _) => query.cmp(k.borrow()),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }

    #[inline]
    fn find_node<Q: Ord + ?Sized>(&self, key: &Q) -> u32
    where
        K: Borrow<Q>,
    {
        self.raw
            .find(&mut |idx| Self::cmp_node_with_key(&self.entries, key, idx))
    }

    #[inline]
    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node == NONE {
            None
        } else {
            Some(self.entry_at(node).1)
        }
    }

    #[inline]
    pub fn get_key_value<Q: Ord + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node == NONE {
            None
        } else {
            Some(self.entry_at(node))
        }
    }

    #[inline]
    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node == NONE {
            None
        } else {
            Some(self.entry_at_mut(node).1)
        }
    }

    #[inline]
    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.find_node(key) != NONE
    }

    pub fn first_entry(&mut self) -> Option<OccupiedEntry<'_, K, V>> {
        let node = self.raw.leftmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(OccupiedEntry { map: self, node })
        }
    }

    pub fn last_entry(&mut self) -> Option<OccupiedEntry<'_, K, V>> {
        let node = self.raw.rightmost(self.raw.root);
        if node == NONE {
            None
        } else {
            Some(OccupiedEntry { map: self, node })
        }
    }

    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        let pos = self
            .raw
            .find_insert_pos(&mut |idx| Self::cmp_node_with_key(&self.entries, &key, idx));
        if pos.found {
            let old = std::mem::replace(self.entry_at_mut(pos.existing_or_parent).1, val);
            drop(key);
            return Some(old);
        }
        self.insert_vacant(pos.existing_or_parent, pos.is_left, key, val);
        None
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.remove_entry(key).map(|(k, v)| {
            // Drop `k` before moving `v` into the return slot so a panic in `K::drop` drops `v`.
            drop(k);
            v
        })
    }

    pub fn remove_entry<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node == NONE {
            None
        } else {
            Some(self.take_node(node))
        }
    }

    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        let pos = self
            .raw
            .find_insert_pos(&mut |idx| Self::cmp_node_with_key(&self.entries, &key, idx));
        if pos.found {
            Entry::Occupied(OccupiedEntry {
                map: self,
                node: pos.existing_or_parent,
            })
        } else {
            Entry::Vacant(VacantEntry {
                map: self,
                key,
                parent: pos.existing_or_parent,
                is_left: pos.is_left,
            })
        }
    }

    #[inline]
    fn raw_range_bounds<T, R>(&self, range: R) -> (u32, u32)
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        let (start_kind, start_ref) = split_bound(range.start_bound());
        let (end_kind, end_ref) = split_bound(range.end_bound());
        self.raw.range_bounds(
            start_kind,
            end_kind,
            &mut || match (start_ref, end_ref) {
                (Some(s), Some(e)) => s.cmp(e),
                _ => unreachable!(),
            },
            &mut |idx| Self::cmp_node_with_key(&self.entries, start_ref.unwrap(), idx),
            &mut |idx| Self::cmp_node_with_key(&self.entries, end_ref.unwrap(), idx),
            &mut |f_idx, b_idx| self.entry_at(f_idx).0.cmp(self.entry_at(b_idx).0),
        )
    }

    pub fn range<T, R>(&self, range: R) -> Range<'_, K, V>
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        let (front, back) = self.raw_range_bounds(range);
        Range {
            raw: &self.raw,
            entries: &self.entries,
            front,
            back,
        }
    }

    pub fn range_mut<T, R>(&mut self, range: R) -> RangeMut<'_, K, V>
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        let (front, back) = self.raw_range_bounds(range);
        RangeMut {
            cursor: MutCursor::new(self, front, back),
        }
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        let mut cur = self.raw.leftmost(self.raw.root);
        while cur != NONE {
            let next = self.raw.next_node(cur);
            let (k, v) = self.entry_at_mut(cur);
            if !f(k, v) {
                drop(self.take_node(cur));
            }
            cur = next;
        }
    }

    pub fn append(&mut self, other: &mut Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            std::mem::swap(self, other);
            return;
        }
        while let Some((k, v)) = other.pop_first() {
            self.insert(k, v);
        }
    }

    pub fn split_off<Q: Ord + ?Sized>(&mut self, key: &Q) -> Self
    where
        K: Borrow<Q>,
    {
        let mut right = Self::new();
        let mut cur = self
            .raw
            .lower_bound(&mut |idx| Self::cmp_node_with_key(&self.entries, key, idx));
        while cur != NONE {
            let next = self.raw.next_node(cur);
            let (k, v) = self.take_node(cur);
            right.insert(k, v);
            cur = next;
        }
        right
    }
}

impl<K, V> Default for CompactBTreeMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Clone, V: Clone> Clone for CompactBTreeMap<K, V> {
    fn clone(&self) -> Self {
        if self.is_empty() {
            return Self::new();
        }
        if self.entries.len() > self.len().saturating_mul(2) {
            let (raw, old_order) = self.raw.compact_preorder();
            let mut entries = Vec::with_capacity(old_order.len());
            for old_idx in old_order {
                let (k, v) = self.entry_at(old_idx);
                entries.push(Slot::Occupied(k.clone(), v.clone()));
            }
            return Self { raw, entries };
        }
        Self {
            raw: self.raw.clone(),
            entries: self.entries.clone(),
        }
    }
}

impl<K: PartialEq, V: PartialEq> PartialEq for CompactBTreeMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().zip(other.iter()).all(|(a, b)| a == b)
    }
}

impl<K: Eq, V: Eq> Eq for CompactBTreeMap<K, V> {}

impl<K: PartialOrd, V: PartialOrd> PartialOrd for CompactBTreeMap<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.iter().partial_cmp(other.iter())
    }
}

impl<K: Ord, V: Ord> Ord for CompactBTreeMap<K, V> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.iter().cmp(other.iter())
    }
}

impl<K: Hash, V: Hash> Hash for CompactBTreeMap<K, V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for item in self.iter() {
            item.hash(state);
        }
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for CompactBTreeMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K, Q, V> Index<&Q> for CompactBTreeMap<K, V>
where
    K: Ord + Borrow<Q>,
    Q: Ord + ?Sized,
{
    type Output = V;

    #[inline]
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

impl<K: Ord, V> Extend<(K, V)> for CompactBTreeMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<K: Ord, V> FromIterator<(K, V)> for CompactBTreeMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::new();
        map.extend(iter);
        map
    }
}

impl<K: Ord, V, const N: usize> From<[(K, V); N]> for CompactBTreeMap<K, V> {
    fn from(arr: [(K, V); N]) -> Self {
        Self::from_iter(arr)
    }
}

pub enum Entry<'a, K: 'a, V: 'a> {
    Occupied(OccupiedEntry<'a, K, V>),
    Vacant(VacantEntry<'a, K, V>),
}

pub struct OccupiedEntry<'a, K: 'a, V: 'a> {
    map: &'a mut CompactBTreeMap<K, V>,
    node: u32,
}

pub struct VacantEntry<'a, K: 'a, V: 'a> {
    map: &'a mut CompactBTreeMap<K, V>,
    key: K,
    parent: u32,
    is_left: bool,
}

impl<'a, K: Ord, V> Entry<'a, K, V> {
    #[inline]
    pub fn or_insert(self, default: V) -> &'a mut V {
        match self {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(default),
        }
    }

    #[inline]
    pub fn or_insert_with<F: FnOnce() -> V>(self, default: F) -> &'a mut V {
        match self {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(default()),
        }
    }

    #[inline]
    pub fn or_insert_with_key<F: FnOnce(&K) -> V>(self, default: F) -> &'a mut V {
        match self {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let value = default(entry.key());
                entry.insert(value)
            }
        }
    }

    #[inline]
    pub fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        match self {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(Default::default()),
        }
    }

    #[inline]
    pub fn and_modify<F: FnOnce(&mut V)>(mut self, f: F) -> Self {
        if let Entry::Occupied(ref mut entry) = self {
            f(entry.get_mut());
        }
        self
    }

    #[inline]
    pub fn key(&self) -> &K {
        match self {
            Entry::Occupied(entry) => entry.key(),
            Entry::Vacant(entry) => entry.key(),
        }
    }
}

impl<'a, K, V> OccupiedEntry<'a, K, V> {
    #[inline]
    pub fn key(&self) -> &K {
        self.map.entry_at(self.node).0
    }

    #[inline]
    pub fn get(&self) -> &V {
        self.map.entry_at(self.node).1
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut V {
        self.map.entry_at_mut(self.node).1
    }

    #[inline]
    pub fn into_mut(self) -> &'a mut V {
        self.map.entry_at_mut(self.node).1
    }

    #[inline]
    pub fn insert(&mut self, value: V) -> V {
        std::mem::replace(self.get_mut(), value)
    }

    #[inline]
    pub fn remove_entry(self) -> (K, V) {
        self.map.take_node(self.node)
    }

    #[inline]
    pub fn remove(self) -> V {
        let (k, v) = self.remove_entry();
        drop(k);
        v
    }
}

impl<'a, K, V> VacantEntry<'a, K, V> {
    #[inline]
    pub fn key(&self) -> &K {
        &self.key
    }

    #[inline]
    pub fn into_key(self) -> K {
        self.key
    }

    pub fn insert(self, val: V) -> &'a mut V {
        let idx = self
            .map
            .insert_vacant(self.parent, self.is_left, self.key, val);
        self.map.entry_at_mut(idx).1
    }
}

struct MutCursor<'a, K: 'a, V: 'a> {
    raw: &'a RawTree,
    entries_ptr: *mut Slot<K, V>,
    entries_len: usize,
    front: u32,
    back: u32,
    _marker: PhantomData<&'a mut [Slot<K, V>]>,
}

// SAFETY: `MutCursor` yields `&K` (requires `K: Sync`) and exclusive `&mut V` (requires `V: Send`).
unsafe impl<K: Sync, V: Send> Send for MutCursor<'_, K, V> {}
// SAFETY: `&MutCursor` exposes no interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for MutCursor<'_, K, V> {}

impl<'a, K, V> MutCursor<'a, K, V> {
    #[inline]
    fn new(map: &'a mut CompactBTreeMap<K, V>, front: u32, back: u32) -> Self {
        Self {
            raw: &map.raw,
            entries_ptr: map.entries.as_mut_ptr(),
            entries_len: map.entries.len(),
            front,
            back,
            _marker: PhantomData,
        }
    }

    #[inline]
    fn take_mut(&mut self, idx: u32) -> (&'a K, &'a mut V) {
        let slot = idx as usize;
        assert!(slot < self.entries_len, "btree cursor index out of bounds");
        // SAFETY: `self.raw` (`RawTree`) is immutably borrowed for `'a`, keeping the
        // tree topology frozen; `entries_ptr` holds unique mutable provenance over
        // `map.entries[0..entries_len]`; and Lean 4 theorem `iter_yields_distinct`
        // (`crates/loro-common/proofs/CompactCollections.lean`) proves `iter_next` /
        // `iter_next_back` never emit the same live node index twice for `'a`.
        let entry = unsafe { &mut *self.entries_ptr.add(slot) };
        match entry {
            Slot::Occupied(k, v) => (k, v),
            Slot::Vacant => unreachable!("btree cursor points to vacant slot"),
        }
    }

    #[inline]
    fn next(&mut self) -> Option<(&'a K, &'a mut V)> {
        let idx = self.raw.iter_next(&mut self.front, &mut self.back);
        if idx == NONE {
            None
        } else {
            Some(self.take_mut(idx))
        }
    }

    #[inline]
    fn next_back(&mut self) -> Option<(&'a K, &'a mut V)> {
        let idx = self.raw.iter_next_back(&mut self.front, &mut self.back);
        if idx == NONE {
            None
        } else {
            Some(self.take_mut(idx))
        }
    }
}

pub struct Iter<'a, K: 'a, V: 'a> {
    raw: &'a RawTree,
    entries: &'a [Slot<K, V>],
    front: u32,
    back: u32,
    remaining: usize,
}

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw,
            entries: self.entries,
            front: self.front,
            back: self.back,
            remaining: self.remaining,
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.raw.iter_next(&mut self.front, &mut self.back);
        if node == NONE {
            return None;
        }
        self.remaining -= 1;
        match &self.entries[node as usize] {
            Slot::Occupied(k, v) => Some((k, v)),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a, K, V> DoubleEndedIterator for Iter<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = self.raw.iter_next_back(&mut self.front, &mut self.back);
        if node == NONE {
            return None;
        }
        self.remaining -= 1;
        match &self.entries[node as usize] {
            Slot::Occupied(k, v) => Some((k, v)),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> FusedIterator for Iter<'_, K, V> {}

pub struct IterMut<'a, K: 'a, V: 'a> {
    cursor: MutCursor<'a, K, V>,
    remaining: usize,
}

impl<'a, K, V> Iterator for IterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.cursor.next()?;
        self.remaining -= 1;
        Some(item)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a, K, V> DoubleEndedIterator for IterMut<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let item = self.cursor.next_back()?;
        self.remaining -= 1;
        Some(item)
    }
}

impl<K, V> ExactSizeIterator for IterMut<'_, K, V> {}
impl<K, V> FusedIterator for IterMut<'_, K, V> {}

pub struct Range<'a, K: 'a, V: 'a> {
    raw: &'a RawTree,
    entries: &'a [Slot<K, V>],
    front: u32,
    back: u32,
}

impl<K, V> Clone for Range<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw,
            entries: self.entries,
            front: self.front,
            back: self.back,
        }
    }
}

impl<'a, K, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.raw.iter_next(&mut self.front, &mut self.back);
        if node == NONE {
            return None;
        }
        match &self.entries[node as usize] {
            Slot::Occupied(k, v) => Some((k, v)),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }
}

impl<'a, K, V> DoubleEndedIterator for Range<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = self.raw.iter_next_back(&mut self.front, &mut self.back);
        if node == NONE {
            return None;
        }
        match &self.entries[node as usize] {
            Slot::Occupied(k, v) => Some((k, v)),
            Slot::Vacant => unreachable!("btree node entry vacant"),
        }
    }
}

impl<K, V> FusedIterator for Range<'_, K, V> {}

pub struct RangeMut<'a, K: 'a, V: 'a> {
    cursor: MutCursor<'a, K, V>,
}

impl<'a, K, V> Iterator for RangeMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.cursor.next()
    }
}

impl<'a, K, V> DoubleEndedIterator for RangeMut<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.cursor.next_back()
    }
}

impl<K, V> FusedIterator for RangeMut<'_, K, V> {}

pub struct IntoIter<K, V> {
    map: CompactBTreeMap<K, V>,
}

impl<K, V> Iterator for IntoIter<K, V> {
    type Item = (K, V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.map.pop_first()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.map.len(), Some(self.map.len()))
    }
}

impl<K, V> DoubleEndedIterator for IntoIter<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.map.pop_last()
    }
}

impl<K, V> ExactSizeIterator for IntoIter<K, V> {}
impl<K, V> FusedIterator for IntoIter<K, V> {}

pub struct Keys<'a, K: 'a, V: 'a> {
    inner: Iter<'a, K, V>,
}

impl<K, V> Clone for Keys<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<'a, K, V> Iterator for Keys<'a, K, V> {
    type Item = &'a K;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(k, _)| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a, K, V> DoubleEndedIterator for Keys<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(k, _)| k)
    }
}

impl<K, V> ExactSizeIterator for Keys<'_, K, V> {}
impl<K, V> FusedIterator for Keys<'_, K, V> {}

pub struct Values<'a, K: 'a, V: 'a> {
    inner: Iter<'a, K, V>,
}

impl<K, V> Clone for Values<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<'a, K, V> Iterator for Values<'a, K, V> {
    type Item = &'a V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a, K, V> DoubleEndedIterator for Values<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(_, v)| v)
    }
}

impl<K, V> ExactSizeIterator for Values<'_, K, V> {}
impl<K, V> FusedIterator for Values<'_, K, V> {}

pub struct ValuesMut<'a, K: 'a, V: 'a> {
    inner: IterMut<'a, K, V>,
}

impl<'a, K, V> Iterator for ValuesMut<'a, K, V> {
    type Item = &'a mut V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a, K, V> DoubleEndedIterator for ValuesMut<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(_, v)| v)
    }
}

impl<K, V> ExactSizeIterator for ValuesMut<'_, K, V> {}
impl<K, V> FusedIterator for ValuesMut<'_, K, V> {}

pub struct IntoKeys<K, V> {
    inner: IntoIter<K, V>,
}

impl<K, V> Iterator for IntoKeys<K, V> {
    type Item = K;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(k, v)| {
            drop(v);
            k
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<K, V> DoubleEndedIterator for IntoKeys<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(k, v)| {
            drop(v);
            k
        })
    }
}

impl<K, V> ExactSizeIterator for IntoKeys<K, V> {}
impl<K, V> FusedIterator for IntoKeys<K, V> {}

pub struct IntoValues<K, V> {
    inner: IntoIter<K, V>,
}

impl<K, V> Iterator for IntoValues<K, V> {
    type Item = V;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(k, v)| {
            drop(k);
            v
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<K, V> DoubleEndedIterator for IntoValues<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(k, v)| {
            drop(k);
            v
        })
    }
}

impl<K, V> ExactSizeIterator for IntoValues<K, V> {}
impl<K, V> FusedIterator for IntoValues<K, V> {}

impl<K, V> IntoIterator for CompactBTreeMap<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;

    fn into_iter(self) -> Self::IntoIter {
        IntoIter { map: self }
    }
}

impl<'a, K, V> IntoIterator for &'a CompactBTreeMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, K, V> IntoIterator for &'a mut CompactBTreeMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = IterMut<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<K: Ord + Serialize, V: Serialize> Serialize for CompactBTreeMap<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (k, v) in self.iter() {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de, K: Ord + Deserialize<'de>, V: Deserialize<'de>> Deserialize<'de>
    for CompactBTreeMap<K, V>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor<K, V>(PhantomData<(K, V)>);
        impl<'de, K: Ord + Deserialize<'de>, V: Deserialize<'de>> Visitor<'de> for MapVisitor<K, V> {
            type Value = CompactBTreeMap<K, V>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut map = CompactBTreeMap::new();
                while let Some((k, v)) = access.next_entry()? {
                    map.insert(k, v);
                }
                Ok(map)
            }
        }
        deserializer.deserialize_map(MapVisitor(PhantomData))
    }
}

impl<'a, K: Ord + Arbitrary<'a>, V: Arbitrary<'a>> Arbitrary<'a> for CompactBTreeMap<K, V> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let pairs: Vec<(K, V)> = Arbitrary::arbitrary(u)?;
        Ok(pairs.into_iter().collect())
    }
}

/// Compact Red-Black tree ordered set backed by [`CompactBTreeMap<T, ()>`].
pub struct CompactBTreeSet<T>(CompactBTreeMap<T, ()>);

impl<T: Clone> Clone for CompactBTreeSet<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: PartialEq> PartialEq for CompactBTreeSet<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Eq> Eq for CompactBTreeSet<T> {}

impl<T: PartialOrd> PartialOrd for CompactBTreeSet<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.0.partial_cmp(&other.0)
    }
}

impl<T: Ord> Ord for CompactBTreeSet<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl<T: Hash> Hash for CompactBTreeSet<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<T> CompactBTreeSet<T> {
    #[inline]
    pub const fn new() -> Self {
        Self(CompactBTreeMap::new())
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    #[inline]
    pub fn iter(&self) -> SetIter<'_, T> {
        SetIter {
            inner: self.0.keys(),
        }
    }

    #[inline]
    pub fn first(&self) -> Option<&T> {
        self.0.first_key_value().map(|(k, _)| k)
    }

    #[inline]
    pub fn last(&self) -> Option<&T> {
        self.0.last_key_value().map(|(k, _)| k)
    }

    #[inline]
    pub fn pop_first(&mut self) -> Option<T> {
        self.0.pop_first().map(|(k, _)| k)
    }

    #[inline]
    pub fn pop_last(&mut self) -> Option<T> {
        self.0.pop_last().map(|(k, _)| k)
    }
}

impl<T: Ord> CompactBTreeSet<T> {
    #[inline]
    pub fn contains<Q: Ord + ?Sized>(&self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.contains_key(value)
    }

    #[inline]
    pub fn get<Q: Ord + ?Sized>(&self, value: &Q) -> Option<&T>
    where
        T: Borrow<Q>,
    {
        self.0.get_key_value(value).map(|(k, _)| k)
    }

    #[inline]
    pub fn insert(&mut self, value: T) -> bool {
        self.0.insert(value, ()).is_none()
    }

    pub fn replace(&mut self, value: T) -> Option<T> {
        let pos = self.0.raw.find_insert_pos(&mut |idx| {
            CompactBTreeMap::<T, ()>::cmp_node_with_key(&self.0.entries, &value, idx)
        });
        if pos.found {
            match &mut self.0.entries[pos.existing_or_parent as usize] {
                Slot::Occupied(k, _) => return Some(std::mem::replace(k, value)),
                Slot::Vacant => unreachable!("btree node entry vacant"),
            }
        }
        self.0
            .insert_vacant(pos.existing_or_parent, pos.is_left, value, ());
        None
    }

    #[inline]
    pub fn remove<Q: Ord + ?Sized>(&mut self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.remove(value).is_some()
    }

    #[inline]
    pub fn take<Q: Ord + ?Sized>(&mut self, value: &Q) -> Option<T>
    where
        T: Borrow<Q>,
    {
        self.0.remove_entry(value).map(|(k, _)| k)
    }

    #[inline]
    pub fn range<K, R>(&self, range: R) -> SetRange<'_, T>
    where
        K: Ord + ?Sized,
        T: Borrow<K>,
        R: RangeBounds<K>,
    {
        SetRange {
            inner: self.0.range(range),
        }
    }

    #[inline]
    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&T) -> bool,
    {
        self.0.retain(|k, _| f(k));
    }

    #[inline]
    pub fn split_off<K: Ord + ?Sized>(&mut self, key: &K) -> Self
    where
        T: Borrow<K>,
    {
        Self(self.0.split_off(key))
    }

    #[inline]
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }
}

impl<T> Default for CompactBTreeSet<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for CompactBTreeSet<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<T: Ord> Extend<T> for CompactBTreeSet<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        for v in iter {
            self.insert(v);
        }
    }
}

impl<T: Ord> FromIterator<T> for CompactBTreeSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut set = Self::new();
        set.extend(iter);
        set
    }
}

impl<T: Ord, const N: usize> From<[T; N]> for CompactBTreeSet<T> {
    fn from(arr: [T; N]) -> Self {
        Self::from_iter(arr)
    }
}

pub struct SetIter<'a, T: 'a> {
    inner: Keys<'a, T, ()>,
}

impl<T> Clone for SetIter<'_, T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<'a, T> Iterator for SetIter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a, T> DoubleEndedIterator for SetIter<'a, T> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back()
    }
}

impl<T> ExactSizeIterator for SetIter<'_, T> {}
impl<T> FusedIterator for SetIter<'_, T> {}

pub struct SetRange<'a, T: 'a> {
    inner: Range<'a, T, ()>,
}

impl<T> Clone for SetRange<'_, T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<'a, T> Iterator for SetRange<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(k, _)| k)
    }
}

impl<'a, T> DoubleEndedIterator for SetRange<'a, T> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(k, _)| k)
    }
}

impl<T> FusedIterator for SetRange<'_, T> {}

pub struct SetIntoIter<T> {
    inner: IntoKeys<T, ()>,
}

impl<T> Iterator for SetIntoIter<T> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<T> DoubleEndedIterator for SetIntoIter<T> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back()
    }
}

impl<T> ExactSizeIterator for SetIntoIter<T> {}
impl<T> FusedIterator for SetIntoIter<T> {}

impl<T> IntoIterator for CompactBTreeSet<T> {
    type Item = T;
    type IntoIter = SetIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        SetIntoIter {
            inner: self.0.into_keys(),
        }
    }
}

impl<'a, T> IntoIterator for &'a CompactBTreeSet<T> {
    type Item = &'a T;
    type IntoIter = SetIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: Ord + Serialize> Serialize for CompactBTreeSet<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for v in self.iter() {
            seq.serialize_element(v)?;
        }
        seq.end()
    }
}

impl<'de, T: Ord + Deserialize<'de>> Deserialize<'de> for CompactBTreeSet<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SetVisitor<T>(PhantomData<T>);
        impl<'de, T: Ord + Deserialize<'de>> Visitor<'de> for SetVisitor<T> {
            type Value = CompactBTreeSet<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a set")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut set = CompactBTreeSet::new();
                while let Some(v) = access.next_element()? {
                    set.insert(v);
                }
                Ok(set)
            }
        }
        deserializer.deserialize_seq(SetVisitor(PhantomData))
    }
}

impl<'a, T: Ord + Arbitrary<'a>> Arbitrary<'a> for CompactBTreeSet<T> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let elems: Vec<T> = Arbitrary::arbitrary(u)?;
        Ok(elems.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;

    impl<K: Ord, V> CompactBTreeMap<K, V> {
        fn verify_rb_invariants(&self) {
            let n = self.raw.links.len();
            assert_eq!(n, self.entries.len(), "links/entries length mismatch");
            let mut seen_live = vec![false; n];
            let mut seen_free = vec![false; n];

            fn walk<K: Ord, V>(
                map: &CompactBTreeMap<K, V>,
                node: u32,
                parent: u32,
                min_key: Option<&K>,
                max_key: Option<&K>,
                seen_live: &mut [bool],
            ) -> (usize, usize) {
                if node == NONE {
                    return (0, 1);
                }
                let idx = node as usize;
                assert!(!seen_live[idx], "cycle/shared node in tree at {idx}");
                seen_live[idx] = true;
                let link = map.raw.links[idx];
                assert_eq!(link.parent, parent, "parent index mismatch at {idx}");
                let Slot::Occupied(ref k, _) = map.entries[idx] else {
                    panic!("live tree node {idx} has Vacant slot");
                };
                if let Some(min) = min_key {
                    assert!(k > min, "BST lower invariant violated");
                }
                if let Some(max) = max_key {
                    assert!(k < max, "BST upper invariant violated");
                }
                if link.is_red {
                    assert!(!map.raw.is_red(link.left), "red-left-red violation");
                    assert!(!map.raw.is_red(link.right), "red-right-red violation");
                }
                let (lc, lb) = walk(map, link.left, node, min_key, Some(k), seen_live);
                let (rc, rb) = walk(map, link.right, node, Some(k), max_key, seen_live);
                assert_eq!(lb, rb, "black-height mismatch");
                let bh = lb + usize::from(!link.is_red);
                (1 + lc + rc, bh)
            }

            let live_count = if self.raw.root == NONE {
                assert_eq!(self.raw.len, 0);
                0
            } else {
                assert!(
                    !self.raw.links[self.raw.root as usize].is_red,
                    "root must be black"
                );
                let (count, _) = walk(self, self.raw.root, NONE, None, None, &mut seen_live);
                assert_eq!(count, self.raw.len);
                count
            };

            let mut free_count = 0usize;
            let mut f = self.raw.free_head;
            while f != NONE {
                let idx = f as usize;
                assert!(!seen_live[idx], "free node {idx} also in live tree");
                assert!(!seen_free[idx], "cycle in free list at {idx}");
                assert!(
                    matches!(self.entries[idx], Slot::Vacant),
                    "free node {idx} still Occupied"
                );
                seen_free[idx] = true;
                free_count += 1;
                f = self.raw.links[idx].parent;
            }
            assert_eq!(live_count + free_count, n, "live + free partition mismatch");
        }
    }

    #[test]
    fn rb_differential_fuzz_against_std() {
        let mut compact = CompactBTreeMap::new();
        let mut std_map = BTreeMap::new();
        let mut rng = 0x1234_5678_9abc_def0u64;

        for step in 0..6000 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let k = ((rng >> 32) % 180) as i32;
            let op = (rng >> 16) % 7;
            match op {
                0..=2 => {
                    assert_eq!(compact.insert(k, step), std_map.insert(k, step));
                }
                3..=4 => {
                    assert_eq!(compact.remove_entry(&k), std_map.remove_entry(&k));
                }
                5 => {
                    let e1 = compact.entry(k).and_modify(|v| *v += 1).or_insert(step);
                    let e2 = std_map.entry(k).and_modify(|v| *v += 1).or_insert(step);
                    assert_eq!(e1, e2);
                }
                _ => {
                    assert_eq!(compact.pop_first(), std_map.pop_first());
                    assert_eq!(compact.pop_last(), std_map.pop_last());
                }
            }
            if step % 25 == 0 {
                compact.verify_rb_invariants();
                assert_eq!(compact.len(), std_map.len());
                assert_eq!(compact.first_key_value(), std_map.first_key_value());
                assert_eq!(compact.last_key_value(), std_map.last_key_value());
                let a = ((rng >> 8) % 190) as i32;
                let b = ((rng >> 40) % 190) as i32;
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let r1: Vec<_> = compact.range(lo..hi).map(|(&k, &v)| (k, v)).collect();
                let r2: Vec<_> = std_map.range(lo..hi).map(|(&k, &v)| (k, v)).collect();
                assert_eq!(r1, r2);
                let r1_rev: Vec<_> = compact
                    .range(lo..=hi)
                    .rev()
                    .map(|(&k, &v)| (k, v))
                    .collect();
                let r2_rev: Vec<_> = std_map
                    .range(lo..=hi)
                    .rev()
                    .map(|(&k, &v)| (k, v))
                    .collect();
                assert_eq!(r1_rev, r2_rev);
            }
        }
        compact.verify_rb_invariants();

        // Mixed next / next_back on range & iter
        let mut c_it = compact.range(20..120);
        let mut s_it = std_map.range(20..120);
        loop {
            assert_eq!(c_it.next(), s_it.next());
            let nb1 = c_it.next_back();
            let nb2 = s_it.next_back();
            assert_eq!(nb1, nb2);
            if nb1.is_none() {
                break;
            }
        }

        // retain, clone, split_off
        let mut c2 = compact.clone();
        c2.verify_rb_invariants();
        assert_eq!(compact, c2);
        let right1 = compact.split_off(&90);
        let right2 = std_map.split_off(&90);
        compact.verify_rb_invariants();
        right1.verify_rb_invariants();
        assert_eq!(
            compact.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>(),
            std_map.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>()
        );
        assert_eq!(
            right1.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>(),
            right2.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>()
        );
        c2.retain(|k, _| k % 3 == 0);
        c2.verify_rb_invariants();
    }

    #[test]
    fn drop_accounting_and_range_edges() {
        struct DropCounter(Arc<AtomicUsize>, #[allow(dead_code)] i32);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, AtomicOrdering::Relaxed);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        {
            let mut m = CompactBTreeMap::new();
            for i in 0..100 {
                m.insert(i, DropCounter(drops.clone(), i));
            }
            // Empty range edge cases matching std
            assert_eq!(m.range(50..50).count(), 0);
            assert_eq!(
                m.range((Bound::Excluded(50), Bound::Included(50))).count(),
                0
            );
            assert_eq!(m.range(200..300).count(), 0);
            assert_eq!(m.range(-10..0).count(), 0);

            let mut it = m.into_iter();
            drop(it.next().unwrap());
            drop(it.next_back().unwrap());
            assert_eq!(drops.load(AtomicOrdering::Relaxed), 2);
            drop(it);
        }
        assert_eq!(drops.load(AtomicOrdering::Relaxed), 100);
    }

    #[test]
    #[should_panic(expected = "range start is greater than range end")]
    fn inverted_range_panics_like_std() {
        let mut m = CompactBTreeMap::new();
        m.insert(1, 1);
        #[allow(clippy::reversed_empty_ranges)]
        let _ = m.range(5..2);
    }

    #[test]
    fn miri_clear_and_drop_panic_no_leak() {
        struct PanicOnDropBox {
            armed: Arc<std::sync::atomic::AtomicBool>,
            _payload: Box<[u8; 24]>,
        }
        impl Drop for PanicOnDropBox {
            fn drop(&mut self) {
                if self
                    .armed
                    .compare_exchange(true, false, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
                    .is_ok()
                {
                    panic!("panic inside btree node drop");
                }
            }
        }

        let armed1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut m1 = CompactBTreeMap::new();
        for i in 0..16i32 {
            m1.insert(
                i,
                PanicOnDropBox {
                    armed: armed1.clone(),
                    _payload: Box::new([i as u8; 24]),
                },
            );
        }
        armed1.store(true, AtomicOrdering::SeqCst);
        let res1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            m1.clear();
        }));
        assert!(res1.is_err());
        m1.verify_rb_invariants();
        m1.insert(
            999,
            PanicOnDropBox {
                armed: armed1,
                _payload: Box::new([1; 24]),
            },
        );
        m1.verify_rb_invariants();

        let armed2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut m2 = CompactBTreeMap::new();
        for i in 0..16i32 {
            m2.insert(
                i,
                PanicOnDropBox {
                    armed: armed2.clone(),
                    _payload: Box::new([i as u8; 24]),
                },
            );
        }
        armed2.store(true, AtomicOrdering::SeqCst);
        let res2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(m2);
        }));
        assert!(res2.is_err());
    }

    #[test]
    fn miri_iter_mut_and_range_mut_simultaneous_borrows() {
        let mut map = CompactBTreeMap::new();
        for i in 0..30i32 {
            map.insert(i, Box::new(i * 10));
        }

        // Mix next and next_back while keeping ALL yielded `(&K, &mut V)` live simultaneously.
        let mut held: Vec<(&i32, &mut Box<i32>)> = Vec::new();
        {
            let mut it = map.iter_mut();
            loop {
                match it.next() {
                    Some(x) => held.push(x),
                    None => break,
                }
                if let Some(y) = it.next_back() {
                    held.push(y);
                }
            }
            assert!(it.next().is_none());
            assert!(it.next_back().is_none());
        }
        assert_eq!(held.len(), 30);
        for (k, v) in held.iter_mut().rev() {
            ***v += *k;
        }
        drop(held);

        let mut held_range: Vec<(&i32, &mut Box<i32>)> = Vec::new();
        {
            let mut r = map.range_mut(5..25);
            while let Some(back) = r.next_back() {
                held_range.push(back);
                if let Some(front) = r.next() {
                    held_range.push(front);
                }
            }
            assert!(r.next().is_none());
            assert!(r.next_back().is_none());
        }
        assert_eq!(held_range.len(), 20);
        for (_, v) in held_range.into_iter().rev() {
            **v += 1000;
        }
        for i in 0..30i32 {
            let expected = i * 11 + if (5..25).contains(&i) { 1000 } else { 0 };
            assert_eq!(**map.get(&i).unwrap(), expected);
        }
    }

    #[test]
    fn miri_broken_ord_range_mut_disjoint_borrows() {
        use std::cell::Cell;

        #[derive(Clone, Copy, Eq, PartialEq)]
        enum Role {
            Node,
            Lo,
            Hi,
        }

        #[derive(Eq, PartialEq)]
        struct WeirdKey {
            val: i32,
            role: Role,
            cross: Cell<bool>,
        }
        impl PartialOrd for WeirdKey {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for WeirdKey {
            fn cmp(&self, other: &Self) -> Ordering {
                match (self.role, other.role) {
                    (Role::Lo, Role::Hi) => Ordering::Less,
                    (Role::Hi, Role::Lo) => Ordering::Greater,
                    (Role::Node, Role::Node) if self.cross.get() || other.cross.get() => {
                        self.val.cmp(&other.val).reverse()
                    }
                    _ => self.val.cmp(&other.val),
                }
            }
        }

        let mut map = CompactBTreeMap::new();
        for i in 0..15 {
            map.insert(
                WeirdKey {
                    val: i,
                    role: Role::Node,
                    cross: Cell::new(false),
                },
                Box::new(i),
            );
        }
        // Enable `cross` after insertion so `range_bounds(&lo..=&hi)` resolves
        // `front = rank 11` and `back = rank 4` with `cmp_nodes(front, back) == Less`.
        for k in map.keys() {
            k.cross.set(true);
        }
        let lo = WeirdKey {
            val: 11,
            role: Role::Lo,
            cross: Cell::new(false),
        };
        let hi = WeirdKey {
            val: 4,
            role: Role::Hi,
            cross: Cell::new(false),
        };
        let mut refs: Vec<(&WeirdKey, &mut Box<i32>)> = Vec::new();
        {
            let mut rm = map.range_mut(&lo..=&hi);
            loop {
                let mut progressed = false;
                if let Some(pair) = rm.next() {
                    refs.push(pair);
                    progressed = true;
                }
                if let Some(pair) = rm.next_back() {
                    refs.push(pair);
                    progressed = true;
                }
                if !progressed {
                    break;
                }
            }
            assert!(rm.next().is_none());
            assert!(rm.next_back().is_none());
        }
        let visited: Vec<i32> = refs.iter().map(|(k, _)| k.val).collect();
        assert_eq!(visited, vec![11, 4, 12, 3, 13, 2, 14, 1, 0]);
        for (_, v) in refs.into_iter().rev() {
            **v += 7;
        }
        for k in map.keys() {
            k.cross.set(false);
        }
        for i in 0..15 {
            let expected = i + if !(5..=10).contains(&i) { 7 } else { 0 };
            let probe = WeirdKey {
                val: i,
                role: Role::Node,
                cross: Cell::new(false),
            };
            assert_eq!(**map.get(&probe).unwrap(), expected);
        }
    }

    #[test]
    fn miri_entry_replace_split_off_retain_append() {
        let mut a = CompactBTreeMap::new();
        for i in 0..20i32 {
            assert!(a.insert(i, Box::new(i * 2)).is_none());
        }
        *a.get_mut(&10).unwrap() = Box::new(1000);
        if let Some(mut first) = a.first_entry() {
            let old = first.insert(Box::new(-1));
            assert_eq!(*old, 0);
            assert_eq!(*first.into_mut(), Box::new(-1));
        }
        if let Some(last) = a.last_entry() {
            let (k, v) = last.remove_entry();
            assert_eq!((k, *v), (19, 38));
        }
        match a.entry(100) {
            Entry::Vacant(v) => {
                let r = v.insert(Box::new(500));
                **r += 1;
            }
            Entry::Occupied(_) => unreachable!(),
        }
        a.verify_rb_invariants();

        let mut b = a.split_off(&10);
        a.verify_rb_invariants();
        b.verify_rb_invariants();
        b.retain(|k, v| *k % 2 == 0 && **v > 0);
        b.verify_rb_invariants();
        a.append(&mut b);
        assert!(b.is_empty());
        a.verify_rb_invariants();

        let mut it = a.into_iter();
        assert!(it.next().is_some());
        assert!(it.next_back().is_some());
        drop(it);

        let mut set = CompactBTreeSet::new();
        assert!(set.replace(Box::new(5)).is_none());
        assert_eq!(set.replace(Box::new(5)).as_deref(), Some(&5));
    }

    #[test]
    fn miri_zst_overaligned_and_dropck() {
        use std::cell::Cell;

        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(align(64))]
        struct Align64Zst;

        #[derive(Debug, Clone, PartialEq, Eq)]
        #[repr(align(128))]
        struct Align128Val(u64, Box<u64>);

        struct BorrowedDrop<'a>(&'a Cell<usize>);
        impl Drop for BorrowedDrop<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Cell::new(0usize);
        {
            let mut m = CompactBTreeMap::new();
            m.insert((), (Box::new(1u8), BorrowedDrop(&drops)));
            m.verify_rb_invariants();

            let mut aligned = CompactBTreeMap::new();
            aligned.insert(Align64Zst, Align128Val(7, Box::new(14)));
            for (k, v) in aligned.iter_mut() {
                assert_eq!((k as *const Align64Zst as usize) % 64, 0);
                assert_eq!((v as *const Align128Val as usize) % 128, 0);
                *v.1 += 1;
            }
            aligned.verify_rb_invariants();
        }
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn miri_btree_insert_overwrite_key_drop_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PanicDropKey {
            id: i32,
            arm_panic: Rc<Cell<bool>>,
        }
        impl PartialEq for PanicDropKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicDropKey {}
        impl PartialOrd for PanicDropKey {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for PanicDropKey {
            fn cmp(&self, other: &Self) -> Ordering {
                self.id.cmp(&other.id)
            }
        }
        impl Drop for PanicDropKey {
            fn drop(&mut self) {
                if self.arm_panic.replace(false) {
                    panic!("panic dropping duplicate btree key");
                }
            }
        }

        let arm = Rc::new(Cell::new(false));
        let mut map = CompactBTreeMap::new();
        map.insert(
            PanicDropKey {
                id: 1,
                arm_panic: arm.clone(),
            },
            Box::new(10i32),
        );
        arm.set(true);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.insert(
                PanicDropKey {
                    id: 1,
                    arm_panic: arm.clone(),
                },
                Box::new(20i32),
            )
        }));
        assert!(res.is_err());
        map.verify_rb_invariants();
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn miri_btree_return_slot_drop_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        assert_send::<IterMut<'static, i32, Cell<i32>>>();
        assert_sync::<IterMut<'static, i32, i32>>();
        assert_send::<RangeMut<'static, i32, Cell<i32>>>();
        assert_sync::<RangeMut<'static, i32, i32>>();
        assert_send::<ValuesMut<'static, i32, Cell<i32>>>();
        assert_sync::<ValuesMut<'static, i32, i32>>();

        struct PanicDropKey {
            id: i32,
            arm: Rc<Cell<bool>>,
        }
        impl PartialEq for PanicDropKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicDropKey {}
        impl PartialOrd for PanicDropKey {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for PanicDropKey {
            fn cmp(&self, other: &Self) -> Ordering {
                self.id.cmp(&other.id)
            }
        }
        impl Drop for PanicDropKey {
            fn drop(&mut self) {
                if self.arm.replace(false) {
                    panic!("panic in PanicDropKey::drop");
                }
            }
        }

        struct PanicDropVal(Rc<Cell<bool>>);
        impl Drop for PanicDropVal {
            fn drop(&mut self) {
                if self.0.replace(false) {
                    panic!("panic in PanicDropVal::drop");
                }
            }
        }

        let arm = Rc::new(Cell::new(false));
        let mut map = CompactBTreeMap::new();
        map.insert(
            PanicDropKey {
                id: 1,
                arm: arm.clone(),
            },
            Box::new(111i32),
        );
        arm.set(true);
        let r1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.remove(&PanicDropKey {
                id: 1,
                arm: Rc::new(Cell::new(false)),
            })
        }));
        assert!(r1.is_err());
        map.verify_rb_invariants();

        map.insert(
            PanicDropKey {
                id: 2,
                arm: arm.clone(),
            },
            Box::new(222i32),
        );
        let entry = match map.entry(PanicDropKey {
            id: 2,
            arm: Rc::new(Cell::new(false)),
        }) {
            Entry::Occupied(o) => o,
            Entry::Vacant(_) => unreachable!(),
        };
        arm.set(true);
        let r2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || entry.remove()));
        assert!(r2.is_err());
        map.verify_rb_invariants();

        let mut map_v = CompactBTreeMap::new();
        map_v.insert(
            PanicDropKey {
                id: 3,
                arm: arm.clone(),
            },
            Box::new(333i32),
        );
        map_v.insert(
            PanicDropKey {
                id: 4,
                arm: arm.clone(),
            },
            Box::new(444i32),
        );
        let mut iv = map_v.into_values();
        arm.set(true);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| iv.next()));
        arm.set(true);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| iv.next_back()));

        let mut map_k = CompactBTreeMap::new();
        map_k.insert(Box::new(555i32), PanicDropVal(arm.clone()));
        map_k.insert(Box::new(666i32), PanicDropVal(arm.clone()));
        let mut ik = map_k.into_keys();
        arm.set(true);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ik.next()));
        arm.set(true);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ik.next_back()));
    }

    #[test]
    fn miri_btree_clone_compacts_sparse_arena() {
        use std::cell::Cell;
        use std::rc::Rc;

        let mut map = CompactBTreeMap::new();
        for i in 0..128i32 {
            map.insert(i, Box::new(i * 3));
        }
        for i in 0..124i32 {
            assert_eq!(*map.remove(&i).unwrap(), i * 3);
        }
        assert_eq!(map.len(), 4);
        assert_eq!(map.entries.len(), 128);

        let compacted = map.clone();
        assert_eq!(compacted.entries.len(), 4);
        assert_eq!(compacted.raw.links.len(), 4);
        assert_eq!(compacted.raw.free_head, NONE);
        compacted.verify_rb_invariants();
        let items: Vec<(i32, i32)> = compacted.iter().map(|(&k, v)| (k, **v)).collect();
        assert_eq!(items, vec![(124, 372), (125, 375), (126, 378), (127, 381)]);

        // Unwind safety when `K::clone` panics mid-`clone_compacted`.
        struct PanicKey {
            id: i32,
            countdown: Rc<Cell<usize>>,
        }
        impl PartialEq for PanicKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicKey {}
        impl PartialOrd for PanicKey {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for PanicKey {
            fn cmp(&self, other: &Self) -> Ordering {
                self.id.cmp(&other.id)
            }
        }
        impl Clone for PanicKey {
            fn clone(&self) -> Self {
                let rem = self.countdown.get();
                if rem == 0 {
                    panic!("panic in PanicKey::clone");
                }
                self.countdown.set(rem - 1);
                Self {
                    id: self.id,
                    countdown: self.countdown.clone(),
                }
            }
        }

        let countdown = Rc::new(Cell::new(usize::MAX));
        let mut trap = CompactBTreeMap::new();
        for i in 0..20i32 {
            trap.insert(
                PanicKey {
                    id: i,
                    countdown: countdown.clone(),
                },
                Box::new(i * 10),
            );
        }
        for i in 0..15i32 {
            trap.remove(&PanicKey {
                id: i,
                countdown: countdown.clone(),
            });
        }
        assert!(trap.entries.len() > trap.len() * 2);
        countdown.set(2);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| trap.clone()));
        assert!(res.is_err());
        trap.verify_rb_invariants();
    }
}
