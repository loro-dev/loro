//! Type-erased Red-Black tree ordered map and set for small `wasm32` binaries.
//!
//! `std::collections::BTreeMap` / `BTreeSet` monomorphize full node search,
//! insert-rebalance, steal-left/right, merge, and remove machinery for every
//! distinct `(K, V)` pair (~150 KB in `loro-wasm`). On `wasm32`,
//! [`CompactBTreeMap<K, V>`] delegates tree structure, traversal, insertion,
//! deletion, rebalancing, and range bounds to a single non-generic [`RawTree`]
//! core using intrusive [`NodeHeader`] allocations.

use std::{
    alloc::{alloc, dealloc, handle_alloc_error, Layout},
    borrow::Borrow,
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    iter::FusedIterator,
    marker::PhantomData,
    mem::{align_of, size_of, MaybeUninit},
    ops::{Bound, Index, RangeBounds},
    ptr,
};

use arbitrary::Arbitrary;
use serde::{
    de::{MapAccess, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
    Deserialize, Deserializer, Serialize, Serializer,
};

#[repr(C)]
struct EntryPair<K, V> {
    key: K,
    val: V,
}

#[repr(C)]
struct NodeHeader {
    left: *mut NodeHeader,
    right: *mut NodeHeader,
    parent: *mut NodeHeader,
    is_red: bool,
}

struct TreeOps {
    val_offset: usize,
    total_size: usize,
    total_align: usize,
    drop_entry: Option<unsafe fn(*mut u8)>,
}

const fn compute_node_layout(val_size: usize, val_align: usize) -> (usize, usize, usize) {
    let hdr_size = size_of::<NodeHeader>();
    let hdr_align = align_of::<NodeHeader>();
    let align = if hdr_align > val_align {
        hdr_align
    } else {
        val_align
    };
    let val_offset = (hdr_size + val_align - 1) & !(val_align - 1);
    let unpadded = val_offset + val_size;
    let total_size = (unpadded + align - 1) & !(align - 1);
    (val_offset, total_size, align)
}

#[inline]
unsafe fn is_red_ptr(node: *mut NodeHeader) -> bool {
    !node.is_null() && unsafe { (*node).is_red }
}

#[inline]
unsafe fn set_black_if_nonnull(node: *mut NodeHeader) {
    if !node.is_null() {
        unsafe { (*node).is_red = false };
    }
}

struct InsertPos {
    existing_or_parent: *mut NodeHeader,
    is_left: bool,
    found: bool,
}

struct RawTree {
    root: *mut NodeHeader,
    len: usize,
}

impl RawTree {
    const fn empty() -> Self {
        Self {
            root: ptr::null_mut(),
            len: 0,
        }
    }

    #[inline(never)]
    unsafe fn alloc_node(ops: &TreeOps) -> *mut NodeHeader {
        let layout = Layout::from_size_align(ops.total_size, ops.total_align)
            .expect("btree node layout overflow");
        // SAFETY: `NodeHeader` makes `ops.total_size > 0` and `ops.total_align` power of two.
        let raw = unsafe { alloc(layout) };
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        let node = raw.cast::<NodeHeader>();
        // SAFETY: `raw` is properly aligned for `NodeHeader`.
        unsafe {
            ptr::write(
                node,
                NodeHeader {
                    left: ptr::null_mut(),
                    right: ptr::null_mut(),
                    parent: ptr::null_mut(),
                    is_red: true,
                },
            );
        }
        node
    }

    #[inline(never)]
    unsafe fn dealloc_node(ops: &TreeOps, node: *mut NodeHeader) {
        let layout = unsafe { Layout::from_size_align_unchecked(ops.total_size, ops.total_align) };
        unsafe { dealloc(node.cast::<u8>(), layout) };
    }

    #[inline(always)]
    unsafe fn payload(val_offset: usize, node: *mut NodeHeader) -> *mut u8 {
        unsafe { node.cast::<u8>().add(val_offset) }
    }

    #[inline(never)]
    fn leftmost(mut node: *mut NodeHeader) -> *mut NodeHeader {
        if node.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: all non-null pointers in tree nodes remain valid until removed.
        while !unsafe { (*node).left }.is_null() {
            node = unsafe { (*node).left };
        }
        node
    }

    #[inline(never)]
    fn rightmost(mut node: *mut NodeHeader) -> *mut NodeHeader {
        if node.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: all non-null pointers in tree nodes remain valid until removed.
        while !unsafe { (*node).right }.is_null() {
            node = unsafe { (*node).right };
        }
        node
    }

    #[inline(never)]
    fn next_node(mut node: *mut NodeHeader) -> *mut NodeHeader {
        if node.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `node` is a valid node in the tree.
        unsafe {
            if !(*node).right.is_null() {
                return Self::leftmost((*node).right);
            }
            let mut parent = (*node).parent;
            while !parent.is_null() && node == (*parent).right {
                node = parent;
                parent = (*parent).parent;
            }
            parent
        }
    }

    #[inline(never)]
    fn prev_node(mut node: *mut NodeHeader) -> *mut NodeHeader {
        if node.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: `node` is a valid node in the tree.
        unsafe {
            if !(*node).left.is_null() {
                return Self::rightmost((*node).left);
            }
            let mut parent = (*node).parent;
            while !parent.is_null() && node == (*parent).left {
                node = parent;
                parent = (*parent).parent;
            }
            parent
        }
    }

    #[inline(never)]
    unsafe fn find(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> *mut NodeHeader {
        let mut cur = self.root;
        while !cur.is_null() {
            // SAFETY: `cur` is an initialized node in `self`.
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less => cur = unsafe { (*cur).left },
                Ordering::Greater => cur = unsafe { (*cur).right },
                Ordering::Equal => return cur,
            }
        }
        ptr::null_mut()
    }

    #[inline(never)]
    unsafe fn find_insert_pos(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> InsertPos {
        let mut cur = self.root;
        let mut parent = ptr::null_mut();
        let mut is_left = true;
        while !cur.is_null() {
            parent = cur;
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less => {
                    is_left = true;
                    cur = unsafe { (*cur).left };
                }
                Ordering::Greater => {
                    is_left = false;
                    cur = unsafe { (*cur).right };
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
    unsafe fn lower_bound(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> *mut NodeHeader {
        let mut cur = self.root;
        let mut res = ptr::null_mut();
        while !cur.is_null() {
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less => {
                    res = cur;
                    cur = unsafe { (*cur).left };
                }
                Ordering::Equal => return cur,
                Ordering::Greater => {
                    cur = unsafe { (*cur).right };
                }
            }
        }
        res
    }

    /// First node `> query`.
    #[inline(never)]
    unsafe fn upper_bound(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> *mut NodeHeader {
        let mut cur = self.root;
        let mut res = ptr::null_mut();
        while !cur.is_null() {
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less => {
                    res = cur;
                    cur = unsafe { (*cur).left };
                }
                Ordering::Equal | Ordering::Greater => {
                    cur = unsafe { (*cur).right };
                }
            }
        }
        res
    }

    /// Greatest node `<= query`.
    #[inline(never)]
    unsafe fn le_bound(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> *mut NodeHeader {
        let mut cur = self.root;
        let mut res = ptr::null_mut();
        while !cur.is_null() {
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less => {
                    cur = unsafe { (*cur).left };
                }
                Ordering::Equal => return cur,
                Ordering::Greater => {
                    res = cur;
                    cur = unsafe { (*cur).right };
                }
            }
        }
        res
    }

    /// Greatest node `< query`.
    #[inline(never)]
    unsafe fn lt_bound(
        &self,
        val_offset: usize,
        query: *const u8,
        cmp: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> *mut NodeHeader {
        let mut cur = self.root;
        let mut res = ptr::null_mut();
        while !cur.is_null() {
            let payload = unsafe { Self::payload(val_offset, cur) };
            match unsafe { cmp(query, payload) } {
                Ordering::Less | Ordering::Equal => {
                    cur = unsafe { (*cur).left };
                }
                Ordering::Greater => {
                    res = cur;
                    cur = unsafe { (*cur).right };
                }
            }
        }
        res
    }

    #[inline(never)]
    unsafe fn rotate_left(&mut self, x: *mut NodeHeader) {
        // SAFETY: caller guarantees `x` and `(*x).right` are valid non-null nodes.
        unsafe {
            let y = (*x).right;
            (*x).right = (*y).left;
            if !(*y).left.is_null() {
                (*(*y).left).parent = x;
            }
            (*y).parent = (*x).parent;
            if (*x).parent.is_null() {
                self.root = y;
            } else if x == (*(*x).parent).left {
                (*(*x).parent).left = y;
            } else {
                (*(*x).parent).right = y;
            }
            (*y).left = x;
            (*x).parent = y;
        }
    }

    #[inline(never)]
    unsafe fn rotate_right(&mut self, y: *mut NodeHeader) {
        // SAFETY: caller guarantees `y` and `(*y).left` are valid non-null nodes.
        unsafe {
            let x = (*y).left;
            (*y).left = (*x).right;
            if !(*x).right.is_null() {
                (*(*x).right).parent = y;
            }
            (*x).parent = (*y).parent;
            if (*y).parent.is_null() {
                self.root = x;
            } else if y == (*(*y).parent).right {
                (*(*y).parent).right = x;
            } else {
                (*(*y).parent).left = x;
            }
            (*x).right = y;
            (*y).parent = x;
        }
    }

    #[inline(never)]
    unsafe fn link_new_node(
        &mut self,
        parent: *mut NodeHeader,
        is_left: bool,
        new_node: *mut NodeHeader,
    ) {
        // SAFETY: `new_node` is freshly allocated and `parent` is either null (empty tree) or a valid leaf/one-child slot.
        unsafe {
            (*new_node).left = ptr::null_mut();
            (*new_node).right = ptr::null_mut();
            (*new_node).parent = parent;
            (*new_node).is_red = true;
            if parent.is_null() {
                self.root = new_node;
                (*new_node).is_red = false;
                self.len += 1;
                return;
            }
            if is_left {
                (*parent).left = new_node;
            } else {
                (*parent).right = new_node;
            }
            self.len += 1;
            self.insert_fixup(new_node);
        }
    }

    #[inline(never)]
    unsafe fn insert_fixup(&mut self, mut z: *mut NodeHeader) {
        // SAFETY: all reachable ancestors exist while fixing red-red violations.
        unsafe {
            while is_red_ptr((*z).parent) {
                let p = (*z).parent;
                let gp = (*p).parent;
                debug_assert!(!gp.is_null());
                if p == (*gp).left {
                    let y = (*gp).right;
                    if is_red_ptr(y) {
                        (*p).is_red = false;
                        (*y).is_red = false;
                        (*gp).is_red = true;
                        z = gp;
                    } else {
                        if z == (*p).right {
                            z = p;
                            self.rotate_left(z);
                        }
                        let p = (*z).parent;
                        let gp = (*p).parent;
                        (*p).is_red = false;
                        (*gp).is_red = true;
                        self.rotate_right(gp);
                    }
                } else {
                    let y = (*gp).left;
                    if is_red_ptr(y) {
                        (*p).is_red = false;
                        (*y).is_red = false;
                        (*gp).is_red = true;
                        z = gp;
                    } else {
                        if z == (*p).left {
                            z = p;
                            self.rotate_right(z);
                        }
                        let p = (*z).parent;
                        let gp = (*p).parent;
                        (*p).is_red = false;
                        (*gp).is_red = true;
                        self.rotate_left(gp);
                    }
                }
            }
            if !self.root.is_null() {
                (*self.root).is_red = false;
            }
        }
    }

    #[inline(always)]
    unsafe fn transplant(&mut self, u: *mut NodeHeader, v: *mut NodeHeader) {
        // SAFETY: `u` is a valid non-null node in `self`; `v` may be null.
        unsafe {
            let p = (*u).parent;
            if p.is_null() {
                self.root = v;
            } else if u == (*p).left {
                (*p).left = v;
            } else {
                (*p).right = v;
            }
            if !v.is_null() {
                (*v).parent = p;
            }
        }
    }

    #[inline(never)]
    unsafe fn remove_node(&mut self, z: *mut NodeHeader) {
        debug_assert!(!z.is_null() && self.len > 0);
        // SAFETY: standard CLRS RB deletion using pointer relinking (never copies payload bytes).
        unsafe {
            let mut y = z;
            let mut y_orig_red = (*y).is_red;
            let x: *mut NodeHeader;
            let x_parent: *mut NodeHeader;

            if (*z).left.is_null() {
                x = (*z).right;
                x_parent = (*z).parent;
                self.transplant(z, (*z).right);
            } else if (*z).right.is_null() {
                x = (*z).left;
                x_parent = (*z).parent;
                self.transplant(z, (*z).left);
            } else {
                y = Self::leftmost((*z).right);
                y_orig_red = (*y).is_red;
                x = (*y).right;
                if (*y).parent == z {
                    x_parent = y;
                } else {
                    x_parent = (*y).parent;
                    self.transplant(y, (*y).right);
                    (*y).right = (*z).right;
                    (*(*y).right).parent = y;
                }
                self.transplant(z, y);
                (*y).left = (*z).left;
                (*(*y).left).parent = y;
                (*y).is_red = (*z).is_red;
            }

            self.len -= 1;
            if !y_orig_red {
                self.delete_fixup(x, x_parent);
            }
        }
    }

    #[inline(never)]
    unsafe fn delete_fixup(&mut self, mut x: *mut NodeHeader, mut x_parent: *mut NodeHeader) {
        // SAFETY: restores RB properties across `x` (possibly null, parent tracked explicitly).
        unsafe {
            while x != self.root && !is_red_ptr(x) {
                debug_assert!(!x_parent.is_null());
                if x == (*x_parent).left {
                    let mut w = (*x_parent).right;
                    if is_red_ptr(w) {
                        (*w).is_red = false;
                        (*x_parent).is_red = true;
                        self.rotate_left(x_parent);
                        w = (*x_parent).right;
                    }
                    if !is_red_ptr((*w).left) && !is_red_ptr((*w).right) {
                        (*w).is_red = true;
                        x = x_parent;
                        x_parent = (*x).parent;
                    } else {
                        if !is_red_ptr((*w).right) {
                            set_black_if_nonnull((*w).left);
                            (*w).is_red = true;
                            self.rotate_right(w);
                            w = (*x_parent).right;
                        }
                        (*w).is_red = (*x_parent).is_red;
                        (*x_parent).is_red = false;
                        set_black_if_nonnull((*w).right);
                        self.rotate_left(x_parent);
                        x = self.root;
                        x_parent = ptr::null_mut();
                    }
                } else {
                    let mut w = (*x_parent).left;
                    if is_red_ptr(w) {
                        (*w).is_red = false;
                        (*x_parent).is_red = true;
                        self.rotate_right(x_parent);
                        w = (*x_parent).left;
                    }
                    if !is_red_ptr((*w).right) && !is_red_ptr((*w).left) {
                        (*w).is_red = true;
                        x = x_parent;
                        x_parent = (*x).parent;
                    } else {
                        if !is_red_ptr((*w).left) {
                            set_black_if_nonnull((*w).right);
                            (*w).is_red = true;
                            self.rotate_left(w);
                            w = (*x_parent).left;
                        }
                        (*w).is_red = (*x_parent).is_red;
                        (*x_parent).is_red = false;
                        set_black_if_nonnull((*w).left);
                        self.rotate_right(x_parent);
                        x = self.root;
                        x_parent = ptr::null_mut();
                    }
                }
            }
            set_black_if_nonnull(x);
        }
    }

    #[inline(never)]
    unsafe fn drop_all(&mut self, ops: &TreeOps) {
        let mut cur = self.root;
        self.root = ptr::null_mut();
        self.len = 0;
        // Iterative parent-pointer post-order teardown: O(1) space, zero recursion.
        while !cur.is_null() {
            // SAFETY: parent child pointers are cleared before descending, so each node is freed once.
            unsafe {
                if !(*cur).left.is_null() {
                    let next = (*cur).left;
                    (*cur).left = ptr::null_mut();
                    cur = next;
                } else if !(*cur).right.is_null() {
                    let next = (*cur).right;
                    (*cur).right = ptr::null_mut();
                    cur = next;
                } else {
                    let parent = (*cur).parent;
                    if let Some(drop_fn) = ops.drop_entry {
                        drop_fn(Self::payload(ops.val_offset, cur));
                    }
                    Self::dealloc_node(ops, cur);
                    cur = parent;
                }
            }
        }
    }

    #[inline(never)]
    unsafe fn range_bounds(
        &self,
        val_offset: usize,
        start: Bound<*const u8>,
        end: Bound<*const u8>,
        cmp_query_entry: unsafe fn(*const u8, *const u8) -> Ordering,
        cmp_queries: unsafe fn(*const u8, *const u8) -> Ordering,
        cmp_entries: unsafe fn(*const u8, *const u8) -> Ordering,
    ) -> (*mut NodeHeader, *mut NodeHeader) {
        // Match `std::collections::BTreeMap::range` validation on inverted/degenerate bounds.
        match (start, end) {
            (Bound::Included(s), Bound::Included(e)) => {
                if unsafe { cmp_queries(s, e) } == Ordering::Greater {
                    panic!("range start is greater than range end in BTreeMap");
                }
            }
            (Bound::Included(s), Bound::Excluded(e))
            | (Bound::Excluded(s), Bound::Included(e)) => {
                if unsafe { cmp_queries(s, e) } == Ordering::Greater {
                    panic!("range start is greater than range end in BTreeMap");
                }
            }
            (Bound::Excluded(s), Bound::Excluded(e)) => {
                match unsafe { cmp_queries(s, e) } {
                    Ordering::Greater => {
                        panic!("range start is greater than range end in BTreeMap");
                    }
                    Ordering::Equal => {
                        panic!("range start and end are equal and excluded in BTreeMap");
                    }
                    Ordering::Less => {}
                }
            }
            _ => {}
        }

        if self.root.is_null() {
            return (ptr::null_mut(), ptr::null_mut());
        }

        let front = match start {
            Bound::Unbounded => Self::leftmost(self.root),
            Bound::Included(q) => unsafe { self.lower_bound(val_offset, q, cmp_query_entry) },
            Bound::Excluded(q) => unsafe { self.upper_bound(val_offset, q, cmp_query_entry) },
        };
        if front.is_null() {
            return (ptr::null_mut(), ptr::null_mut());
        }

        let back = match end {
            Bound::Unbounded => Self::rightmost(self.root),
            Bound::Included(q) => unsafe { self.le_bound(val_offset, q, cmp_query_entry) },
            Bound::Excluded(q) => unsafe { self.lt_bound(val_offset, q, cmp_query_entry) },
        };
        if back.is_null() {
            return (ptr::null_mut(), ptr::null_mut());
        }

        let fp = unsafe { Self::payload(val_offset, front) };
        let bp = unsafe { Self::payload(val_offset, back) };
        if unsafe { cmp_entries(fp, bp) } == Ordering::Greater {
            (ptr::null_mut(), ptr::null_mut())
        } else {
            (front, back)
        }
    }

    #[inline(never)]
    fn iter_next(front: &mut *mut NodeHeader, back: &mut *mut NodeHeader) -> *mut NodeHeader {
        let cur = *front;
        if cur.is_null() {
            return ptr::null_mut();
        }
        if *front == *back {
            *front = ptr::null_mut();
            *back = ptr::null_mut();
        } else {
            *front = Self::next_node(cur);
        }
        cur
    }

    #[inline(never)]
    fn iter_next_back(front: &mut *mut NodeHeader, back: &mut *mut NodeHeader) -> *mut NodeHeader {
        let cur = *back;
        if cur.is_null() {
            return ptr::null_mut();
        }
        if *front == *back {
            *front = ptr::null_mut();
            *back = ptr::null_mut();
        } else {
            *back = Self::prev_node(cur);
        }
        cur
    }
}

/// Compact Red-Black tree ordered map backed by type-erased [`RawTree`] nodes.
pub struct CompactBTreeMap<K, V> {
    raw: RawTree,
    _marker: PhantomData<(K, V)>,
}

// SAFETY: `CompactBTreeMap<K, V>` owns its keys and values just like `std::collections::BTreeMap<K, V>`.
unsafe impl<K: Send, V: Send> Send for CompactBTreeMap<K, V> {}
// SAFETY: Shared references expose no interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for CompactBTreeMap<K, V> {}

impl<K, V> CompactBTreeMap<K, V> {
    const LAYOUT: (usize, usize, usize) = compute_node_layout(
        size_of::<EntryPair<K, V>>(),
        align_of::<EntryPair<K, V>>(),
    );

    const OPS: TreeOps = TreeOps {
        val_offset: Self::LAYOUT.0,
        total_size: Self::LAYOUT.1,
        total_align: Self::LAYOUT.2,
        drop_entry: if std::mem::needs_drop::<EntryPair<K, V>>() {
            Some(Self::drop_entry_raw)
        } else {
            None
        },
    };

    unsafe fn drop_entry_raw(ptr: *mut u8) {
        unsafe { ptr::drop_in_place(ptr.cast::<EntryPair<K, V>>()) };
    }

    #[inline(always)]
    unsafe fn entry_of<'a>(node: *mut NodeHeader) -> &'a EntryPair<K, V> {
        unsafe { &*RawTree::payload(Self::OPS.val_offset, node).cast::<EntryPair<K, V>>() }
    }

    #[inline(always)]
    unsafe fn entry_of_mut<'a>(node: *mut NodeHeader) -> &'a mut EntryPair<K, V> {
        unsafe { &mut *RawTree::payload(Self::OPS.val_offset, node).cast::<EntryPair<K, V>>() }
    }

    #[inline]
    pub const fn new() -> Self {
        Self {
            raw: RawTree::empty(),
            _marker: PhantomData,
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
        // SAFETY: `Self::OPS` matches `EntryPair<K, V>`.
        unsafe { self.raw.drop_all(&Self::OPS) };
    }

    pub fn iter(&self) -> Iter<'_, K, V> {
        let (front, back) = if self.raw.root.is_null() {
            (ptr::null_mut(), ptr::null_mut())
        } else {
            (
                RawTree::leftmost(self.raw.root),
                RawTree::rightmost(self.raw.root),
            )
        };
        Iter {
            front,
            back,
            remaining: self.raw.len,
            _marker: PhantomData,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, K, V> {
        let (front, back) = if self.raw.root.is_null() {
            (ptr::null_mut(), ptr::null_mut())
        } else {
            (
                RawTree::leftmost(self.raw.root),
                RawTree::rightmost(self.raw.root),
            )
        };
        IterMut {
            front,
            back,
            remaining: self.raw.len,
            _marker: PhantomData,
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
        let node = RawTree::leftmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`.
            let pair = unsafe { Self::entry_of(node) };
            Some((&pair.key, &pair.val))
        }
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        let node = RawTree::rightmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`.
            let pair = unsafe { Self::entry_of(node) };
            Some((&pair.key, &pair.val))
        }
    }

    unsafe fn take_node(&mut self, node: *mut NodeHeader) -> (K, V) {
        debug_assert!(!node.is_null());
        unsafe {
            self.raw.remove_node(node);
            let pair = ptr::read(RawTree::payload(Self::OPS.val_offset, node).cast::<EntryPair<K, V>>());
            RawTree::dealloc_node(&Self::OPS, node);
            (pair.key, pair.val)
        }
    }

    pub fn pop_first(&mut self) -> Option<(K, V)> {
        let node = RawTree::leftmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` is the leftmost node in `self`.
            Some(unsafe { self.take_node(node) })
        }
    }

    pub fn pop_last(&mut self) -> Option<(K, V)> {
        let node = RawTree::rightmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` is the rightmost node in `self`.
            Some(unsafe { self.take_node(node) })
        }
    }
}

#[inline]
fn bound_to_ptr<'a, T: ?Sized>(bound: Bound<&'a T>, slot: &mut MaybeUninit<&'a T>) -> Bound<*const u8> {
    match bound {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(k) => Bound::Included((slot.write(k) as *const &T).cast::<u8>()),
        Bound::Excluded(k) => Bound::Excluded((slot.write(k) as *const &T).cast::<u8>()),
    }
}

impl<K: Ord, V> CompactBTreeMap<K, V> {
    unsafe fn cmp_borrowed<Q: Ord + ?Sized>(q_ptr: *const u8, entry_ptr: *const u8) -> Ordering
    where
        K: Borrow<Q>,
    {
        let q: &Q = unsafe { *q_ptr.cast::<&Q>() };
        let pair = unsafe { &*entry_ptr.cast::<EntryPair<K, V>>() };
        q.cmp(pair.key.borrow())
    }

    unsafe fn cmp_queries<Q: Ord + ?Sized>(a_ptr: *const u8, b_ptr: *const u8) -> Ordering {
        let a: &Q = unsafe { *a_ptr.cast::<&Q>() };
        let b: &Q = unsafe { *b_ptr.cast::<&Q>() };
        a.cmp(b)
    }

    unsafe fn cmp_entries(a_ptr: *const u8, b_ptr: *const u8) -> Ordering {
        let a = unsafe { &*a_ptr.cast::<EntryPair<K, V>>() };
        let b = unsafe { &*b_ptr.cast::<EntryPair<K, V>>() };
        a.key.cmp(&b.key)
    }

    #[inline]
    fn find_node<Q: Ord + ?Sized>(&self, key: &Q) -> *mut NodeHeader
    where
        K: Borrow<Q>,
    {
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: `q_ptr` points to `&Q` on stack.
        unsafe {
            self.raw
                .find(Self::OPS.val_offset, q_ptr, Self::cmp_borrowed::<Q>)
        }
    }

    #[inline]
    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`.
            Some(unsafe { &Self::entry_of(node).val })
        }
    }

    #[inline]
    pub fn get_key_value<Q: Ord + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`.
            let pair = unsafe { Self::entry_of(node) };
            Some((&pair.key, &pair.val))
        }
    }

    #[inline]
    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`, uniquely borrowed via `&mut self`.
            Some(unsafe { &mut Self::entry_of_mut(node).val })
        }
    }

    #[inline]
    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        !self.find_node(key).is_null()
    }

    pub fn first_entry(&mut self) -> Option<OccupiedEntry<'_, K, V>> {
        let node = RawTree::leftmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            Some(OccupiedEntry { map: self, node })
        }
    }

    pub fn last_entry(&mut self) -> Option<OccupiedEntry<'_, K, V>> {
        let node = RawTree::rightmost(self.raw.root);
        if node.is_null() {
            None
        } else {
            Some(OccupiedEntry { map: self, node })
        }
    }

    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        let k_ref: &K = &key;
        let k_ptr: *const u8 = (&k_ref as *const &K).cast();
        // SAFETY: `k_ptr` points to `&K`.
        let pos = unsafe {
            self.raw
                .find_insert_pos(Self::OPS.val_offset, k_ptr, Self::cmp_borrowed::<K>)
        };
        if pos.found {
            // SAFETY: `pos.existing_or_parent` is an existing node in `self`.
            let pair = unsafe { Self::entry_of_mut(pos.existing_or_parent) };
            return Some(std::mem::replace(&mut pair.val, val));
        }
        // SAFETY: allocate node, initialize `EntryPair`, and link into RB tree.
        unsafe {
            let node = RawTree::alloc_node(&Self::OPS);
            let dst = RawTree::payload(Self::OPS.val_offset, node).cast::<EntryPair<K, V>>();
            ptr::write(dst, EntryPair { key, val });
            self.raw
                .link_new_node(pos.existing_or_parent, pos.is_left, node);
        }
        None
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.remove_entry(key).map(|(_, v)| v)
    }

    pub fn remove_entry<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let node = self.find_node(key);
        if node.is_null() {
            None
        } else {
            // SAFETY: `node` belongs to `self`.
            Some(unsafe { self.take_node(node) })
        }
    }

    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        let k_ref: &K = &key;
        let k_ptr: *const u8 = (&k_ref as *const &K).cast();
        // SAFETY: `k_ptr` points to `&K`.
        let pos = unsafe {
            self.raw
                .find_insert_pos(Self::OPS.val_offset, k_ptr, Self::cmp_borrowed::<K>)
        };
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
    fn raw_range_bounds<T, R>(&self, range: R) -> (*mut NodeHeader, *mut NodeHeader)
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        // Keep both bound references in outer-scope slots so their addresses stay
        // live and distinct across the `raw.range_bounds` call under LLVM optimizations.
        let mut s_slot = MaybeUninit::<&T>::uninit();
        let mut e_slot = MaybeUninit::<&T>::uninit();
        let start = bound_to_ptr(range.start_bound(), &mut s_slot);
        let end = bound_to_ptr(range.end_bound(), &mut e_slot);
        // SAFETY: initialized slots in `s_slot` and `e_slot` remain live until this function returns.
        unsafe {
            self.raw.range_bounds(
                Self::OPS.val_offset,
                start,
                end,
                Self::cmp_borrowed::<T>,
                Self::cmp_queries::<T>,
                Self::cmp_entries,
            )
        }
    }

    pub fn range<T, R>(&self, range: R) -> Range<'_, K, V>
    where
        T: Ord + ?Sized,
        K: Borrow<T>,
        R: RangeBounds<T>,
    {
        let (front, back) = self.raw_range_bounds(range);
        Range {
            front,
            back,
            _marker: PhantomData,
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
            front,
            back,
            _marker: PhantomData,
        }
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        let mut cur = RawTree::leftmost(self.raw.root);
        while !cur.is_null() {
            let next = RawTree::next_node(cur);
            // SAFETY: `cur` belongs to `self`, and `next` is saved before any unlink/drop of `cur`.
            let keep = unsafe {
                let pair = Self::entry_of_mut(cur);
                f(&pair.key, &mut pair.val)
            };
            if !keep {
                // SAFETY: `cur` is unlinked and deallocated cleanly without invalidating `next`.
                unsafe { drop(self.take_node(cur)) };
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
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: `q_ptr` points to `&Q`.
        let mut cur = unsafe {
            self.raw
                .lower_bound(Self::OPS.val_offset, q_ptr, Self::cmp_borrowed::<Q>)
        };
        while !cur.is_null() {
            let next = RawTree::next_node(cur);
            // SAFETY: `cur` belongs to `self` and is moved into `right` preserving `(K, V)`.
            unsafe {
                let (k, v) = self.take_node(cur);
                right.insert(k, v);
            }
            cur = next;
        }
        right
    }
}

impl<K, V> Drop for CompactBTreeMap<K, V> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<K, V> Default for CompactBTreeMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone, V: Clone> Clone for CompactBTreeMap<K, V> {
    fn clone(&self) -> Self {
        let mut out = Self::new();
        for (k, v) in self.iter() {
            // Note: keys are already sorted ascending, so append-right via `rightmost` would
            // work too, and `insert` keeps `clone` tiny with zero extra helper code.
            out.insert(k.clone(), v.clone());
        }
        out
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
        #[cfg(all(target_arch = "wasm32", feature = "min"))]
        return f.write_str("");
        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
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
    node: *mut NodeHeader,
}

pub struct VacantEntry<'a, K: 'a, V: 'a> {
    map: &'a mut CompactBTreeMap<K, V>,
    key: K,
    parent: *mut NodeHeader,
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
        // SAFETY: `self.node` belongs to `self.map`.
        unsafe { &CompactBTreeMap::<K, V>::entry_of(self.node).key }
    }

    #[inline]
    pub fn get(&self) -> &V {
        // SAFETY: `self.node` belongs to `self.map`.
        unsafe { &CompactBTreeMap::<K, V>::entry_of(self.node).val }
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut V {
        // SAFETY: `self.node` belongs to `self.map`.
        unsafe { &mut CompactBTreeMap::<K, V>::entry_of_mut(self.node).val }
    }

    #[inline]
    pub fn into_mut(self) -> &'a mut V {
        // SAFETY: `self.node` lives for `'a`.
        unsafe { &mut CompactBTreeMap::<K, V>::entry_of_mut(self.node).val }
    }

    #[inline]
    pub fn insert(&mut self, value: V) -> V {
        std::mem::replace(self.get_mut(), value)
    }

    #[inline]
    pub fn remove_entry(self) -> (K, V) {
        // SAFETY: `self.node` is an occupied node in `self.map`.
        unsafe { self.map.take_node(self.node) }
    }

    #[inline]
    pub fn remove(self) -> V {
        self.remove_entry().1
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
        // SAFETY: allocate node, write `EntryPair`, link at prepared `(parent, is_left)`.
        unsafe {
            let node = RawTree::alloc_node(&CompactBTreeMap::<K, V>::OPS);
            let dst = RawTree::payload(CompactBTreeMap::<K, V>::OPS.val_offset, node)
                .cast::<EntryPair<K, V>>();
            ptr::write(dst, EntryPair { key: self.key, val });
            self.map.raw.link_new_node(self.parent, self.is_left, node);
            &mut (*dst).val
        }
    }
}

pub struct Iter<'a, K: 'a, V: 'a> {
    front: *mut NodeHeader,
    back: *mut NodeHeader,
    remaining: usize,
    _marker: PhantomData<&'a EntryPair<K, V>>,
}

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            front: self.front,
            back: self.back,
            remaining: self.remaining,
            _marker: PhantomData,
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: `node` lives for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of(node) };
        Some((&pair.key, &pair.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a, K, V> DoubleEndedIterator for Iter<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next_back(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: `node` lives for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of(node) };
        Some((&pair.key, &pair.val))
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> FusedIterator for Iter<'_, K, V> {}

pub struct IterMut<'a, K: 'a, V: 'a> {
    front: *mut NodeHeader,
    back: *mut NodeHeader,
    remaining: usize,
    _marker: PhantomData<&'a mut EntryPair<K, V>>,
}

impl<'a, K, V> Iterator for IterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: each node is yielded at most once for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of_mut(node) };
        Some((&pair.key, &mut pair.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<'a, K, V> DoubleEndedIterator for IterMut<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next_back(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: each node is yielded at most once for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of_mut(node) };
        Some((&pair.key, &mut pair.val))
    }
}

impl<K, V> ExactSizeIterator for IterMut<'_, K, V> {}
impl<K, V> FusedIterator for IterMut<'_, K, V> {}

pub struct Range<'a, K: 'a, V: 'a> {
    front: *mut NodeHeader,
    back: *mut NodeHeader,
    _marker: PhantomData<&'a EntryPair<K, V>>,
}

impl<K, V> Clone for Range<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            front: self.front,
            back: self.back,
            _marker: PhantomData,
        }
    }
}

impl<'a, K, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        // SAFETY: `node` lives for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of(node) };
        Some((&pair.key, &pair.val))
    }
}

impl<'a, K, V> DoubleEndedIterator for Range<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next_back(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        // SAFETY: `node` lives for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of(node) };
        Some((&pair.key, &pair.val))
    }
}

impl<K, V> FusedIterator for Range<'_, K, V> {}

pub struct RangeMut<'a, K: 'a, V: 'a> {
    front: *mut NodeHeader,
    back: *mut NodeHeader,
    _marker: PhantomData<&'a mut EntryPair<K, V>>,
}

impl<'a, K, V> Iterator for RangeMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        // SAFETY: each node is yielded at most once for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of_mut(node) };
        Some((&pair.key, &mut pair.val))
    }
}

impl<'a, K, V> DoubleEndedIterator for RangeMut<'a, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let node = RawTree::iter_next_back(&mut self.front, &mut self.back);
        if node.is_null() {
            return None;
        }
        // SAFETY: each node is yielded at most once for `'a`.
        let pair = unsafe { CompactBTreeMap::<K, V>::entry_of_mut(node) };
        Some((&pair.key, &mut pair.val))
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
        self.inner.next().map(|(k, _)| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<K, V> DoubleEndedIterator for IntoKeys<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(k, _)| k)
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
        self.inner.next().map(|(_, v)| v)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<K, V> DoubleEndedIterator for IntoValues<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back().map(|(_, v)| v)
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

impl<T: Ord + Clone> Clone for CompactBTreeSet<T> {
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
        let k_ref: &T = &value;
        let k_ptr: *const u8 = (&k_ref as *const &T).cast();
        let pos = unsafe {
            self.0.raw.find_insert_pos(
                CompactBTreeMap::<T, ()>::OPS.val_offset,
                k_ptr,
                CompactBTreeMap::<T, ()>::cmp_borrowed::<T>,
            )
        };
        if pos.found {
            let pair = unsafe { CompactBTreeMap::<T, ()>::entry_of_mut(pos.existing_or_parent) };
            return Some(std::mem::replace(&mut pair.key, value));
        }
        unsafe {
            let node = RawTree::alloc_node(&CompactBTreeMap::<T, ()>::OPS);
            let dst = RawTree::payload(CompactBTreeMap::<T, ()>::OPS.val_offset, node)
                .cast::<EntryPair<T, ()>>();
            ptr::write(dst, EntryPair { key: value, val: () });
            self.0
                .raw
                .link_new_node(pos.existing_or_parent, pos.is_left, node);
        }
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
        #[cfg(all(target_arch = "wasm32", feature = "min"))]
        return f.write_str("");
        #[cfg(not(all(target_arch = "wasm32", feature = "min")))]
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
            unsafe fn walk<K: Ord, V>(
                node: *mut NodeHeader,
                parent: *mut NodeHeader,
                min_key: Option<&K>,
                max_key: Option<&K>,
            ) -> (usize, usize) {
                if node.is_null() {
                    return (0, 1);
                }
                assert_eq!((*node).parent, parent, "parent pointer mismatch");
                let k = &CompactBTreeMap::<K, V>::entry_of(node).key;
                if let Some(min) = min_key {
                    assert!(k > min, "BST lower invariant violated");
                }
                if let Some(max) = max_key {
                    assert!(k < max, "BST upper invariant violated");
                }
                if (*node).is_red {
                    assert!(!is_red_ptr((*node).left), "red-left-red violation");
                    assert!(!is_red_ptr((*node).right), "red-right-red violation");
                }
                let (lc, lb) = walk::<K, V>((*node).left, node, min_key, Some(k));
                let (rc, rb) = walk::<K, V>((*node).right, node, Some(k), max_key);
                assert_eq!(lb, rb, "black-height mismatch");
                let bh = lb + if (*node).is_red { 0 } else { 1 };
                (1 + lc + rc, bh)
            }

            if self.raw.root.is_null() {
                assert_eq!(self.raw.len, 0);
                return;
            }
            unsafe {
                assert!(!(*self.raw.root).is_red, "root must be black");
                let (count, _) = walk::<K, V>(self.raw.root, ptr::null_mut(), None, None);
                assert_eq!(count, self.raw.len);
            }
        }
    }

    #[test]
    fn rb_differential_fuzz_against_std() {
        let mut compact = CompactBTreeMap::new();
        let mut std_map = BTreeMap::new();
        let mut rng = 0x1234_5678_9abc_def0u64;

        for step in 0..6000 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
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
                let r1_rev: Vec<_> = compact.range(lo..=hi).rev().map(|(&k, &v)| (k, v)).collect();
                let r2_rev: Vec<_> = std_map.range(lo..=hi).rev().map(|(&k, &v)| (k, v)).collect();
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
            assert_eq!(m.range((Bound::Excluded(50), Bound::Included(50))).count(), 0);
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
}
