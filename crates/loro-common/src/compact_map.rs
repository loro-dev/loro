//! Type-erased open-addressing hash map and set for small `wasm32` binaries.
//!
//! `rustc_hash::FxHashMap` (`hashbrown::HashMap`) monomorphizes full SwissTable
//! probing, rehash, grow, drop, and iteration logic for every distinct `(K, V)`
//! pair (~160 instantiations in `loro-wasm`). On `wasm32`, `CompactHashMap<K, V>`
//! delegates every allocation, probe, rehash, removal, retain, clear, and drop
//! to a single non-generic [`RawMap`] core parameterized by a tiny static
//! [`MapOps`] descriptor.

use std::{
    alloc::{alloc, alloc_zeroed, dealloc, handle_alloc_error, Layout},
    borrow::Borrow,
    fmt,
    hash::{Hash, Hasher},
    iter::FusedIterator,
    marker::PhantomData,
    mem::{align_of, size_of, ManuallyDrop, MaybeUninit},
    ops::Index,
    ptr,
};

use arbitrary::Arbitrary;
use rustc_hash::{FxBuildHasher, FxHasher};
use serde::{
    de::{MapAccess, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq},
    Deserialize, Deserializer, Serialize, Serializer,
};

const EMPTY: u8 = 0x00;
const DELETED: u8 = 0x01;
const MIN_CAP: usize = 4;
const MAX_CAP: usize = 1 << (usize::BITS - 2);

#[cfg(any(target_pointer_width = "32", test))]
#[inline]
const fn h2_32(hash: u64) -> u8 {
    (((hash >> 25) ^ (hash >> 57)) as u8) | 0x80
}

#[inline]
const fn h2(hash: u64) -> u8 {
    // On 32-bit targets (including `wasm32`), `rustc_hash::FxHasher` only
    // populates the low 32 bits (`usize as u64`), leaving `hash >> 57 == 0`.
    // Mix bits `25..32` so `h2` stays independent of the low-bit bucket
    // index `h1 = hash as usize & mask` while preserving full 64-bit mixing.
    #[cfg(target_pointer_width = "32")]
    {
        h2_32(hash)
    }
    #[cfg(not(target_pointer_width = "32"))]
    {
        ((hash >> 57) as u8) | 0x80
    }
}

#[inline]
const fn max_load(cap: usize) -> usize {
    if cap == 0 {
        0
    } else if cap <= MIN_CAP {
        cap - 1
    } else {
        cap - (cap >> 3)
    }
}

#[inline]
fn cap_for_len(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    if len < MIN_CAP {
        return MIN_CAP;
    }
    if len > max_load(MAX_CAP) {
        panic!("hash map capacity overflow");
    }
    // Exact identity: ceil(8 * len / 7) == len + ceil(len / 7), overflow-free for len <= max_load(MAX_CAP).
    let min_buckets = len + len.div_ceil(7);
    min_buckets.next_power_of_two()
}

#[inline]
fn hash_val<Q: Hash + ?Sized>(val: &Q) -> u64 {
    let mut hasher = FxHasher::default();
    val.hash(&mut hasher);
    hasher.finish()
}

#[repr(C)]
struct EntryPair<K, V> {
    key: K,
    val: V,
}

struct MapOps {
    slot_size: usize,
    slot_align: usize,
    val_offset: usize,
    val_size: usize,
    hash_entry: unsafe fn(*const u8) -> u64,
    drop_entry: Option<unsafe fn(*mut u8)>,
}

struct RawMap {
    ctrl: *mut u8,
    data: *mut u8,
    cap: usize,
    len: usize,
    growth_left: usize,
}

impl RawMap {
    const fn empty() -> Self {
        Self {
            ctrl: ptr::null_mut(),
            data: ptr::null_mut(),
            cap: 0,
            len: 0,
            growth_left: 0,
        }
    }

    #[inline(never)]
    fn dangling_data(slot_align: usize) -> *mut u8 {
        std::ptr::without_provenance_mut(slot_align)
    }

    #[inline(never)]
    unsafe fn alloc_table(ops: &MapOps, cap: usize) -> (*mut u8, *mut u8) {
        debug_assert!(cap >= MIN_CAP && cap.is_power_of_two());
        let ctrl_layout = Layout::from_size_align(cap, 1).expect("ctrl layout overflow");
        let data_layout = if ops.slot_size == 0 {
            None
        } else {
            let data_bytes = ops
                .slot_size
                .checked_mul(cap)
                .expect("hash map capacity overflow");
            Some(
                Layout::from_size_align(data_bytes, ops.slot_align)
                    .expect("hash map layout overflow"),
            )
        };

        // SAFETY: `cap >= MIN_CAP > 0`.
        let ctrl = unsafe { alloc_zeroed(ctrl_layout) };
        if ctrl.is_null() {
            handle_alloc_error(ctrl_layout);
        }

        let Some(data_layout) = data_layout else {
            return (ctrl, Self::dangling_data(ops.slot_align));
        };

        // SAFETY: `data_layout.size() > 0` and `ops.slot_align` is a non-zero power of two.
        let data = unsafe { alloc(data_layout) };
        if data.is_null() {
            // SAFETY: `ctrl` was just allocated with `ctrl_layout`.
            unsafe { dealloc(ctrl, ctrl_layout) };
            handle_alloc_error(data_layout);
        }
        (ctrl, data)
    }

    #[inline(never)]
    unsafe fn dealloc_table(ops: &MapOps, ctrl: *mut u8, data: *mut u8, cap: usize) {
        if cap == 0 {
            return;
        }
        let ctrl_layout = Layout::from_size_align_unchecked(cap, 1);
        // SAFETY: `ctrl` was allocated with `ctrl_layout`.
        unsafe { dealloc(ctrl, ctrl_layout) };
        if ops.slot_size > 0 {
            let data_bytes = ops.slot_size * cap;
            let data_layout = Layout::from_size_align_unchecked(data_bytes, ops.slot_align);
            // SAFETY: `data` was allocated with `data_layout`.
            unsafe { dealloc(data, data_layout) };
        }
    }

    #[inline]
    unsafe fn find_slot(
        &self,
        slot_size: usize,
        hash: u64,
        key: *const u8,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let mask = self.cap - 1;
        let tag = h2(hash);
        let mut idx = (hash as usize) & mask;
        loop {
            // SAFETY: `idx < self.cap`, so `ctrl.add(idx)` is in bounds.
            let c = unsafe { *self.ctrl.add(idx) };
            if c == tag {
                // SAFETY: `c & 0x80 != 0` marks an initialized slot within `self.cap`.
                let entry = unsafe { self.data.add(idx * slot_size) };
                if unsafe { eq(key, entry) } {
                    return Some(idx);
                }
            } else if c == EMPTY {
                return None;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline(never)]
    unsafe fn find_val_ptr(
        &self,
        ops: &MapOps,
        hash: u64,
        key: *const u8,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> *mut u8 {
        let Some(slot) = (unsafe { self.find_slot(ops.slot_size, hash, key, eq) }) else {
            return ptr::null_mut();
        };
        // SAFETY: `slot < self.cap` is occupied and `ops.val_offset <= ops.slot_size`, so
        // `data.add(slot * ops.slot_size + ops.val_offset)` stays within the allocated array
        // and is non-null (since `alloc_table` initializes `data` as non-null/aligned).
        unsafe { self.data.add(slot * ops.slot_size + ops.val_offset) }
    }

    /// Inserts or overwrites by raw bytes. Returns `true` when an existing key was
    /// overwritten (moving its old value bytes into `old_val_out` and overwriting the slot
    /// with `new_pair + ops.val_offset`; caller still drops its unused incoming key and forgets
    /// its moved value) or `false` when freshly inserted (caller forgets all of `new_pair`).
    #[inline(never)]
    unsafe fn insert_raw(
        &mut self,
        ops: &MapOps,
        hash: u64,
        key_ptr: *const u8,
        eq: unsafe fn(*const u8, *const u8) -> bool,
        new_pair: *const u8,
        old_val_out: *mut u8,
    ) -> bool {
        let (slot, already_present, was_empty) =
            unsafe { self.prepare_insert_slot(ops, hash, key_ptr, eq) };
        if already_present {
            if ops.val_size > 0 {
                // SAFETY: `slot` is an occupied `EntryPair` in `self.data`, and
                // `old_val_out` points to uninitialized storage of `ops.val_size` bytes.
                unsafe {
                    let dst_val = self.data.add(slot * ops.slot_size + ops.val_offset);
                    let src_val = new_pair.add(ops.val_offset);
                    ptr::copy_nonoverlapping(dst_val, old_val_out, ops.val_size);
                    ptr::copy_nonoverlapping(src_val, dst_val, ops.val_size);
                }
            }
            return true;
        }
        if ops.slot_size > 0 {
            // SAFETY: `slot` is vacant (`EMPTY` or `DELETED`) within `self.cap`.
            unsafe {
                let dst = self.data.add(slot * ops.slot_size);
                ptr::copy_nonoverlapping(new_pair, dst, ops.slot_size);
            }
        }
        // SAFETY: `dst` now holds the moved bytes of `new_pair`.
        unsafe { self.commit_insert(slot, hash, was_empty) };
        false
    }

    #[inline(never)]
    fn next_entry_ptr(&self, idx: &mut usize, remaining: &mut usize, slot_size: usize) -> *mut u8 {
        let Some(slot) = self.next_occupied(idx) else {
            return ptr::null_mut();
        };
        *remaining -= 1;
        // SAFETY: `slot < self.cap` is an occupied slot, so `slot * slot_size <= self.cap * slot_size`.
        unsafe { self.data.add(slot * slot_size) }
    }

    #[inline(never)]
    fn take_next_ptr(&mut self, idx: &mut usize, slot_size: usize) -> *mut u8 {
        let Some(slot) = self.next_occupied(idx) else {
            return ptr::null_mut();
        };
        // SAFETY: `slot < self.cap` is occupied; mark `EMPTY` so `Drop` will not double-drop it.
        // When `slot_size == 0`, `alloc_table` leaves `self.data` non-null and `slot_align`-aligned.
        unsafe {
            *self.ctrl.add(slot) = EMPTY;
            self.len -= 1;
            if slot_size == 0 {
                self.data
            } else {
                self.data.add(slot * slot_size)
            }
        }
    }

    #[inline(never)]
    fn drain_next_ptr(
        &mut self,
        idx: &mut usize,
        remaining: &mut usize,
        slot_size: usize,
    ) -> *mut u8 {
        let Some(slot) = self.next_occupied(idx) else {
            return ptr::null_mut();
        };
        *remaining -= 1;
        // SAFETY: `slot < self.cap` is occupied; mark `DELETED` so tombstones remain valid.
        unsafe {
            *self.ctrl.add(slot) = DELETED;
            self.len -= 1;
            if slot_size == 0 {
                self.data
            } else {
                self.data.add(slot * slot_size)
            }
        }
    }

    #[inline(never)]
    unsafe fn rehash(&mut self, ops: &MapOps, new_cap: usize) {
        debug_assert!(new_cap >= MIN_CAP && new_cap.is_power_of_two());
        debug_assert!(self.len <= max_load(new_cap));
        let (new_ctrl, new_data) = unsafe { Self::alloc_table(ops, new_cap) };
        let old_ctrl = self.ctrl;
        let old_data = self.data;
        let old_cap = self.cap;

        if old_cap > 0 && self.len > 0 {
            let mask = new_cap - 1;
            let slot_size = ops.slot_size;
            for i in 0..old_cap {
                // SAFETY: `i < old_cap`, so `old_ctrl.add(i)` is valid.
                if unsafe { *old_ctrl.add(i) } & 0x80 != 0 {
                    // SAFETY: slot `i` is occupied in the old table.
                    let src = unsafe { old_data.add(i * slot_size) };
                    let hash = unsafe { (ops.hash_entry)(src) };
                    let mut idx = (hash as usize) & mask;
                    // SAFETY: `new_cap` has free `EMPTY` slots (`len < new_cap`).
                    while unsafe { *new_ctrl.add(idx) } != EMPTY {
                        idx = (idx + 1) & mask;
                    }
                    // SAFETY: `idx < new_cap` is empty; moving raw bytes transfers ownership.
                    unsafe {
                        *new_ctrl.add(idx) = h2(hash);
                        if slot_size > 0 {
                            let dst = new_data.add(idx * slot_size);
                            ptr::copy_nonoverlapping(src, dst, slot_size);
                        }
                    }
                }
            }
        }

        self.ctrl = new_ctrl;
        self.data = new_data;
        self.cap = new_cap;
        self.growth_left = max_load(new_cap) - self.len;
        if old_cap > 0 {
            // SAFETY: all occupied entries were moved out of `(old_ctrl, old_data)`.
            unsafe { Self::dealloc_table(ops, old_ctrl, old_data, old_cap) };
        }
    }

    #[inline(never)]
    unsafe fn reserve(&mut self, ops: &MapOps, additional: usize) {
        let needed_len = self.len.checked_add(additional).expect("hash map overflow");
        if needed_len == 0 {
            return;
        }
        let target_cap = cap_for_len(needed_len);
        if self.cap == 0 || target_cap > self.cap {
            unsafe { self.rehash(ops, target_cap.max(MIN_CAP)) };
        } else if additional > self.growth_left {
            // Clearing tombstones at the same `cap` frees enough `EMPTY` slots
            // because `cap_for_len(needed_len) <= self.cap`.
            unsafe { self.rehash(ops, self.cap) };
        }
    }

    /// Returns `(slot, already_present, was_empty)`.
    ///
    /// When `already_present` is `false`, `ctrl[slot]` is still `EMPTY` or `DELETED`
    /// so caller panics before [`Self::commit_insert`] cannot leave uninitialized
    /// occupied slots.
    #[inline(never)]
    unsafe fn prepare_insert_slot(
        &mut self,
        ops: &MapOps,
        hash: u64,
        key: *const u8,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> (usize, bool, bool) {
        // Match `hashbrown::HashMap::insert` (which checks `growth_left == 0`
        // before probing): rehash in place if < 5/8 full, else grow 2x.
        // This keeps existing-key overwrites at exact capacity boundaries
        // (3, 7, 14, 28, ...) in exact bucket-order parity with `reserve(1)`.
        if self.cap == 0 || self.growth_left == 0 {
            let new_cap = if self.cap == 0 {
                MIN_CAP
            } else if self.len.saturating_mul(8) < self.cap.saturating_mul(5) {
                self.cap
            } else {
                self.cap.checked_mul(2).expect("hash map capacity overflow")
            };
            unsafe { self.rehash(ops, new_cap) };
        }

        let mask = self.cap - 1;
        let tag = h2(hash);
        let mut idx = (hash as usize) & mask;
        let mut first_deleted: Option<usize> = None;
        loop {
            let c = unsafe { *self.ctrl.add(idx) };
            if c == tag {
                let entry = unsafe { self.data.add(idx * ops.slot_size) };
                if unsafe { eq(key, entry) } {
                    return (idx, true, false);
                }
            } else if c == DELETED {
                if first_deleted.is_none() {
                    first_deleted = Some(idx);
                }
            } else if c == EMPTY {
                if let Some(del_slot) = first_deleted {
                    return (del_slot, false, false);
                }
                return (idx, false, true);
            }
            idx = (idx + 1) & mask;
        }
    }

    #[inline(never)]
    unsafe fn commit_insert(&mut self, slot: usize, hash: u64, was_empty: bool) {
        debug_assert!(slot < self.cap);
        unsafe {
            *self.ctrl.add(slot) = h2(hash);
        }
        self.len += 1;
        if was_empty {
            debug_assert!(self.growth_left > 0);
            self.growth_left -= 1;
        }
    }

    #[inline(never)]
    unsafe fn remove_slot(&mut self, ops: &MapOps, slot: usize, out: *mut u8) {
        debug_assert!(slot < self.cap);
        debug_assert!(unsafe { *self.ctrl.add(slot) } & 0x80 != 0);
        if ops.slot_size > 0 {
            let src = unsafe { self.data.add(slot * ops.slot_size) };
            unsafe { ptr::copy_nonoverlapping(src, out, ops.slot_size) };
        }
        unsafe { *self.ctrl.add(slot) = DELETED };
        self.len -= 1;
    }

    #[inline(never)]
    unsafe fn remove_entry_raw(
        &mut self,
        ops: &MapOps,
        hash: u64,
        key: *const u8,
        eq: unsafe fn(*const u8, *const u8) -> bool,
        out: *mut u8,
    ) -> bool {
        let Some(slot) = (unsafe { self.find_slot(ops.slot_size, hash, key, eq) }) else {
            return false;
        };
        // SAFETY: `slot` is an occupied slot matching `ops`.
        unsafe { self.remove_slot(ops, slot, out) };
        true
    }

    #[inline(never)]
    unsafe fn clear(&mut self, ops: &MapOps) {
        if self.cap == 0 {
            return;
        }
        if self.len > 0 {
            if let Some(drop_fn) = ops.drop_entry {
                for i in 0..self.cap {
                    if unsafe { *self.ctrl.add(i) } & 0x80 != 0 {
                        let p = unsafe { self.data.add(i * ops.slot_size) };
                        unsafe {
                            *self.ctrl.add(i) = DELETED;
                            self.len -= 1;
                            drop_fn(p);
                        }
                    }
                }
            } else {
                self.len = 0;
            }
        }
        // Reset any tombstones (`DELETED`) back to `EMPTY` as well.
        unsafe { ptr::write_bytes(self.ctrl, EMPTY, self.cap) };
        self.growth_left = max_load(self.cap);
    }

    #[inline(never)]
    unsafe fn shrink_to_fit(&mut self, ops: &MapOps) {
        if self.len == 0 {
            if self.cap > 0 {
                unsafe { Self::dealloc_table(ops, self.ctrl, self.data, self.cap) };
                *self = Self::empty();
            }
            return;
        }
        let target_cap = cap_for_len(self.len).max(MIN_CAP);
        if target_cap < self.cap {
            unsafe { self.rehash(ops, target_cap) };
        }
    }

    #[inline(never)]
    unsafe fn drop_all(&mut self, ops: &MapOps) {
        if self.cap == 0 {
            return;
        }
        if self.len > 0 {
            if let Some(drop_fn) = ops.drop_entry {
                for i in 0..self.cap {
                    if unsafe { *self.ctrl.add(i) } & 0x80 != 0 {
                        let p = unsafe { self.data.add(i * ops.slot_size) };
                        unsafe {
                            *self.ctrl.add(i) = EMPTY;
                            drop_fn(p);
                        }
                    }
                }
            }
            self.len = 0;
        }
        let cap = self.cap;
        let ctrl = self.ctrl;
        let data = self.data;
        *self = Self::empty();
        unsafe { Self::dealloc_table(ops, ctrl, data, cap) };
    }

    #[inline(never)]
    fn next_occupied(&self, idx: &mut usize) -> Option<usize> {
        while *idx < self.cap {
            let i = *idx;
            *idx += 1;
            // SAFETY: `i < self.cap`.
            if unsafe { *self.ctrl.add(i) } & 0x80 != 0 {
                return Some(i);
            }
        }
        None
    }

    #[inline(never)]
    unsafe fn retain(&mut self, ops: &MapOps, pred: &mut dyn FnMut(*mut u8) -> bool) {
        if self.len == 0 {
            return;
        }
        for i in 0..self.cap {
            if unsafe { *self.ctrl.add(i) } & 0x80 != 0 {
                let entry = unsafe { self.data.add(i * ops.slot_size) };
                if !pred(entry) {
                    unsafe {
                        *self.ctrl.add(i) = DELETED;
                        self.len -= 1;
                        if let Some(drop_fn) = ops.drop_entry {
                            drop_fn(entry);
                        }
                    }
                }
            }
        }
    }

    #[inline(never)]
    unsafe fn clone_with(&self, ops: &MapOps, clone_entry: unsafe fn(*const u8, *mut u8)) -> Self {
        if self.len == 0 {
            return Self::empty();
        }
        let new_cap = cap_for_len(self.len).max(MIN_CAP);
        let mut out = Self::empty();
        let (ctrl, data) = unsafe { Self::alloc_table(ops, new_cap) };
        out.ctrl = ctrl;
        out.data = data;
        out.cap = new_cap;
        out.growth_left = max_load(new_cap);

        struct Guard<'a> {
            raw: &'a mut RawMap,
            ops: &'a MapOps,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                unsafe { self.raw.drop_all(self.ops) };
            }
        }

        let guard = Guard { raw: &mut out, ops };
        let mask = new_cap - 1;
        for i in 0..self.cap {
            let tag = unsafe { *self.ctrl.add(i) };
            if tag & 0x80 != 0 {
                let src = unsafe { self.data.add(i * ops.slot_size) };
                let hash = unsafe { (ops.hash_entry)(src) };
                let mut idx = (hash as usize) & mask;
                while unsafe { *guard.raw.ctrl.add(idx) } != EMPTY {
                    idx = (idx + 1) & mask;
                }
                let dst = unsafe { guard.raw.data.add(idx * ops.slot_size) };
                unsafe { clone_entry(src, dst) };
                unsafe { *guard.raw.ctrl.add(idx) = tag };
                guard.raw.len += 1;
                guard.raw.growth_left -= 1;
            }
        }
        std::mem::forget(guard);
        out
    }
}

/// Compact open-addressing hash map backed by type-erased [`RawMap`] storage.
pub struct CompactHashMap<K, V> {
    raw: RawMap,
    _marker: PhantomData<(K, V)>,
}

// SAFETY: `CompactHashMap<K, V>` owns its keys and values just like `std::collections::HashMap<K, V>`.
unsafe impl<K: Send, V: Send> Send for CompactHashMap<K, V> {}
// SAFETY: Shared references only allow shared access to keys and values.
unsafe impl<K: Sync, V: Sync> Sync for CompactHashMap<K, V> {}

impl<K, V> CompactHashMap<K, V> {
    const fn base_ops(hash_entry: unsafe fn(*const u8) -> u64) -> MapOps {
        MapOps {
            slot_size: size_of::<EntryPair<K, V>>(),
            slot_align: align_of::<EntryPair<K, V>>(),
            val_offset: std::mem::offset_of!(EntryPair<K, V>, val),
            val_size: size_of::<V>(),
            hash_entry,
            drop_entry: if std::mem::needs_drop::<EntryPair<K, V>>() {
                Some(Self::drop_entry_raw)
            } else {
                None
            },
        }
    }

    unsafe fn drop_entry_raw(ptr: *mut u8) {
        unsafe { ptr::drop_in_place(ptr.cast::<EntryPair<K, V>>()) };
    }

    /// Creates an empty `CompactHashMap` without allocating.
    #[inline]
    pub const fn new() -> Self {
        Self {
            raw: RawMap::empty(),
            _marker: PhantomData,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.raw.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.raw.len == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        max_load(self.raw.cap)
    }

    #[inline]
    unsafe fn entry_at(&self, slot: usize) -> &EntryPair<K, V> {
        unsafe { &*self.raw.data.cast::<EntryPair<K, V>>().add(slot) }
    }

    #[inline]
    unsafe fn entry_at_mut(&mut self, slot: usize) -> &mut EntryPair<K, V> {
        unsafe { &mut *self.raw.data.cast::<EntryPair<K, V>>().add(slot) }
    }

    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            raw: &self.raw,
            idx: 0,
            remaining: self.raw.len,
            _marker: PhantomData,
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, K, V> {
        let remaining = self.raw.len;
        IterMut {
            raw: &mut self.raw,
            idx: 0,
            remaining,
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
}

impl<K: Eq + Hash, V> CompactHashMap<K, V> {
    const OPS: MapOps = Self::base_ops(Self::hash_entry_raw);

    unsafe fn hash_entry_raw(ptr: *const u8) -> u64 {
        let entry = unsafe { &*ptr.cast::<EntryPair<K, V>>() };
        hash_val(&entry.key)
    }

    unsafe fn eq_borrowed<Q: Eq + ?Sized>(q_ptr: *const u8, entry_ptr: *const u8) -> bool
    where
        K: Borrow<Q>,
    {
        let q: &Q = unsafe { *q_ptr.cast::<&Q>() };
        let entry = unsafe { &*entry_ptr.cast::<EntryPair<K, V>>() };
        entry.key.borrow() == q
    }

    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        let mut map = Self::new();
        map.reserve(capacity);
        map
    }

    #[inline]
    pub fn with_capacity_and_hasher(capacity: usize, _hasher: FxBuildHasher) -> Self {
        Self::with_capacity(capacity)
    }

    #[inline]
    pub fn with_hasher(_hasher: FxBuildHasher) -> Self {
        Self::new()
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        if additional == 0 {
            return;
        }
        // SAFETY: `Self::OPS` matches `(K, V)`.
        unsafe { self.raw.reserve(&Self::OPS, additional) };
    }

    #[inline]
    pub fn shrink_to_fit(&mut self) {
        // SAFETY: `Self::OPS` matches `(K, V)`.
        unsafe { self.raw.shrink_to_fit(&Self::OPS) };
    }

    #[inline]
    pub fn clear(&mut self) {
        // SAFETY: `Self::OPS` matches `(K, V)`.
        unsafe { self.raw.clear(&Self::OPS) };
    }

    #[inline]
    fn find_slot<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
    {
        let hash = hash_val(key);
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: `q_ptr` points to `&Q` on the stack for the duration of the call.
        unsafe {
            self.raw.find_slot(
                size_of::<EntryPair<K, V>>(),
                hash,
                q_ptr,
                Self::eq_borrowed::<Q>,
            )
        }
    }

    #[inline]
    pub fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: `q_ptr` points to `&Q` on stack; non-null return from `find_val_ptr`
        // points to an occupied entry's `V` field (aligned and in bounds, even for ZSTs).
        let val_ptr = unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ptr, Self::eq_borrowed::<Q>)
        };
        if val_ptr.is_null() {
            None
        } else {
            // SAFETY: `val_ptr` is aligned to `align_of::<V>()` inside `self.raw.data`.
            Some(unsafe { &*val_ptr.cast::<V>() })
        }
    }

    #[inline]
    pub fn get_key_value<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
    {
        let slot = self.find_slot(key)?;
        // SAFETY: `slot` is an occupied index in `self.raw`.
        let entry = unsafe { self.entry_at(slot) };
        Some((&entry.key, &entry.val))
    }

    #[inline]
    pub fn get_mut<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: same as `get`, and exclusive `&mut self` grants `&mut V`.
        let val_ptr = unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ptr, Self::eq_borrowed::<Q>)
        };
        if val_ptr.is_null() {
            None
        } else {
            // SAFETY: `val_ptr` is uniquely borrowed via `&mut self`.
            Some(unsafe { &mut *val_ptr.cast::<V>() })
        }
    }

    #[inline]
    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        // SAFETY: `find_val_ptr` returns non-null iff the key is present.
        !unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ptr, Self::eq_borrowed::<Q>)
        }
        .is_null()
    }

    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        let hash = hash_val(&key);
        let mut pair = ManuallyDrop::new(EntryPair { key, val });
        let mut old_val = MaybeUninit::<V>::uninit();
        let replaced = {
            let pair_ptr: *const EntryPair<K, V> = &*pair;
            // SAFETY: `pair_ptr` points to live `pair` for the duration of `insert_raw`.
            let key_ref: &K = unsafe { &(*pair_ptr).key };
            let key_ptr: *const u8 = (&key_ref as *const &K).cast();
            // SAFETY: `insert_raw` either moves `pair.val` out and writes the previous `V`
            // into `old_val` (returning `true`, leaving `pair.key` to drop below), or moves all
            // of `pair` into a vacant table slot (returning `false`).
            unsafe {
                self.raw.insert_raw(
                    &Self::OPS,
                    hash,
                    key_ptr,
                    Self::eq_borrowed::<K>,
                    pair_ptr.cast(),
                    old_val.as_mut_ptr().cast(),
                )
            }
        };
        if replaced {
            // SAFETY: on overwrite `insert_raw` left `pair.key` untouched while moving `pair.val`.
            unsafe { ptr::drop_in_place(&mut pair.key) };
            // SAFETY: `old_val` was initialized from the slot's replaced `V`.
            Some(unsafe { old_val.assume_init() })
        } else {
            None
        }
    }

    pub fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.remove_entry(key).map(|(_, v)| v)
    }

    pub fn remove_entry<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let hash = hash_val(key);
        let q_ptr: *const u8 = (&key as *const &Q).cast();
        let mut out = MaybeUninit::<EntryPair<K, V>>::uninit();
        // SAFETY: `q_ptr` points to `&Q` on the stack; on `true`, `remove_entry_raw`
        // copies one occupied `EntryPair<K, V>` into `out` and marks its slot `DELETED`.
        let found = unsafe {
            self.raw.remove_entry_raw(
                &Self::OPS,
                hash,
                q_ptr,
                Self::eq_borrowed::<Q>,
                out.as_mut_ptr().cast(),
            )
        };
        if found {
            let pair = unsafe { out.assume_init() };
            Some((pair.key, pair.val))
        } else {
            None
        }
    }

    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        let hash = hash_val(&key);
        let key_ref: &K = &key;
        let key_ptr: *const u8 = (&key_ref as *const &K).cast();
        // SAFETY: `Self::OPS` matches `(K, V)` and `key_ptr` is `&K`.
        let (slot, already_present, was_empty) = unsafe {
            self.raw
                .prepare_insert_slot(&Self::OPS, hash, key_ptr, Self::eq_borrowed::<K>)
        };
        if already_present {
            Entry::Occupied(OccupiedEntry { map: self, slot })
        } else {
            Entry::Vacant(VacantEntry {
                map: self,
                key,
                slot,
                hash,
                was_empty,
            })
        }
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        // SAFETY: every pointer passed by `RawMap::retain` points to an occupied `EntryPair<K, V>`.
        unsafe {
            self.raw.retain(&Self::OPS, &mut |ptr| {
                let entry = &mut *ptr.cast::<EntryPair<K, V>>();
                f(&entry.key, &mut entry.val)
            });
        }
    }

    pub fn drain(&mut self) -> Drain<'_, K, V> {
        let remaining = self.raw.len;
        Drain {
            raw: &mut self.raw,
            idx: 0,
            remaining,
            _marker: PhantomData,
        }
    }
}

impl<K, V> Drop for CompactHashMap<K, V> {
    fn drop(&mut self) {
        let ops = Self::base_ops(unreachable_hash);
        // SAFETY: `ops` has the exact layout and `drop_entry` of `EntryPair<K, V>`;
        // `drop_all` never invokes `hash_entry`.
        unsafe { self.raw.drop_all(&ops) };
    }
}

unsafe fn unreachable_hash(_: *const u8) -> u64 {
    unreachable!("drop_all must never hash entries")
}

impl<K, V> Default for CompactHashMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Clone for CompactHashMap<K, V> {
    fn clone(&self) -> Self {
        unsafe fn clone_pair<K: Clone, V: Clone>(src: *const u8, dst: *mut u8) {
            let pair = unsafe { &*src.cast::<EntryPair<K, V>>() };
            unsafe {
                ptr::write(
                    dst.cast::<EntryPair<K, V>>(),
                    EntryPair {
                        key: pair.key.clone(),
                        val: pair.val.clone(),
                    },
                );
            }
        }
        // SAFETY: `Self::OPS` and `clone_pair` match `(K, V)`.
        let raw = unsafe { self.raw.clone_with(&Self::OPS, clone_pair::<K, V>) };
        Self {
            raw,
            _marker: PhantomData,
        }
    }
}

impl<K: Eq + Hash, V: PartialEq> PartialEq for CompactHashMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        self.iter()
            .all(|(key, value)| other.get(key).is_some_and(|v| *value == *v))
    }
}

impl<K: Eq + Hash, V: Eq> Eq for CompactHashMap<K, V> {}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for CompactHashMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K, Q, V> Index<&Q> for CompactHashMap<K, V>
where
    K: Eq + Hash + Borrow<Q>,
    Q: Eq + Hash + ?Sized,
{
    type Output = V;

    #[inline]
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

impl<K: Eq + Hash, V> Extend<(K, V)> for CompactHashMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        if self.is_empty() && lower > 0 {
            self.reserve(lower);
        }
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<K: Eq + Hash, V> FromIterator<(K, V)> for CompactHashMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut map = Self::new();
        map.extend(iter);
        map
    }
}

impl<K: Eq + Hash, V, const N: usize> From<[(K, V); N]> for CompactHashMap<K, V> {
    fn from(arr: [(K, V); N]) -> Self {
        Self::from_iter(arr)
    }
}

pub enum Entry<'a, K: 'a, V: 'a> {
    Occupied(OccupiedEntry<'a, K, V>),
    Vacant(VacantEntry<'a, K, V>),
}

pub struct OccupiedEntry<'a, K: 'a, V: 'a> {
    map: &'a mut CompactHashMap<K, V>,
    slot: usize,
}

pub struct VacantEntry<'a, K: 'a, V: 'a> {
    map: &'a mut CompactHashMap<K, V>,
    key: K,
    slot: usize,
    hash: u64,
    was_empty: bool,
}

impl<'a, K: Eq + Hash, V> Entry<'a, K, V> {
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
        // SAFETY: `self.slot` points to an occupied slot.
        unsafe { &self.map.entry_at(self.slot).key }
    }

    #[inline]
    pub fn get(&self) -> &V {
        // SAFETY: `self.slot` points to an occupied slot.
        unsafe { &self.map.entry_at(self.slot).val }
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut V {
        // SAFETY: `self.slot` points to an occupied slot.
        unsafe { &mut self.map.entry_at_mut(self.slot).val }
    }

    #[inline]
    pub fn into_mut(self) -> &'a mut V {
        // SAFETY: `self.slot` points to an occupied slot for lifetime `'a`.
        unsafe { &mut self.map.entry_at_mut(self.slot).val }
    }

    #[inline]
    pub fn insert(&mut self, value: V) -> V {
        std::mem::replace(self.get_mut(), value)
    }
}

impl<'a, K: Eq + Hash, V> OccupiedEntry<'a, K, V> {
    #[inline]
    pub fn remove_entry(self) -> (K, V) {
        let mut out = MaybeUninit::<EntryPair<K, V>>::uninit();
        // SAFETY: `self.slot` is an occupied slot in `self.map.raw`.
        unsafe {
            self.map.raw.remove_slot(
                &CompactHashMap::<K, V>::OPS,
                self.slot,
                out.as_mut_ptr().cast(),
            );
            let pair = out.assume_init();
            (pair.key, pair.val)
        }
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

    #[inline]
    pub fn insert(self, val: V) -> &'a mut V {
        // SAFETY: `self.slot` was prepared by `prepare_insert_slot` as vacant.
        unsafe {
            let dst = self.map.raw.data.cast::<EntryPair<K, V>>().add(self.slot);
            ptr::write(dst, EntryPair { key: self.key, val });
            self.map
                .raw
                .commit_insert(self.slot, self.hash, self.was_empty);
            &mut (*dst).val
        }
    }
}

pub struct Iter<'a, K: 'a, V: 'a> {
    raw: &'a RawMap,
    idx: usize,
    remaining: usize,
    _marker: PhantomData<&'a EntryPair<K, V>>,
}

impl<K, V> Clone for Iter<'_, K, V> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw,
            idx: self.idx,
            remaining: self.remaining,
            _marker: PhantomData,
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let ptr = self.raw.next_entry_ptr(
            &mut self.idx,
            &mut self.remaining,
            size_of::<EntryPair<K, V>>(),
        );
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to an occupied `EntryPair<K, V>` valid for `'a`.
        let entry = unsafe { &*ptr.cast::<EntryPair<K, V>>() };
        Some((&entry.key, &entry.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> FusedIterator for Iter<'_, K, V> {}

pub struct IterMut<'a, K: 'a, V: 'a> {
    raw: &'a mut RawMap,
    idx: usize,
    remaining: usize,
    _marker: PhantomData<&'a mut EntryPair<K, V>>,
}

impl<'a, K, V> Iterator for IterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let ptr = self.raw.next_entry_ptr(
            &mut self.idx,
            &mut self.remaining,
            size_of::<EntryPair<K, V>>(),
        );
        if ptr.is_null() {
            return None;
        }
        // SAFETY: each occupied slot is yielded at most once for `'a`.
        let entry = unsafe { &mut *ptr.cast::<EntryPair<K, V>>() };
        Some((&entry.key, &mut entry.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for IterMut<'_, K, V> {}
impl<K, V> FusedIterator for IterMut<'_, K, V> {}

pub struct IntoIter<K, V> {
    raw: RawMap,
    idx: usize,
    _marker: PhantomData<(K, V)>,
}

// SAFETY: `IntoIter` exclusively owns its remaining `(K, V)` entries.
unsafe impl<K: Send, V: Send> Send for IntoIter<K, V> {}
// SAFETY: Shared references have no API exposing interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for IntoIter<K, V> {}

impl<K, V> Iterator for IntoIter<K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<Self::Item> {
        let ptr = self
            .raw
            .take_next_ptr(&mut self.idx, size_of::<EntryPair<K, V>>());
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to a detached slot already marked `EMPTY` by `take_next_ptr`.
        let entry = unsafe { ptr::read(ptr.cast::<EntryPair<K, V>>()) };
        Some((entry.key, entry.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.raw.len, Some(self.raw.len))
    }
}

impl<K, V> ExactSizeIterator for IntoIter<K, V> {}
impl<K, V> FusedIterator for IntoIter<K, V> {}

impl<K, V> Drop for IntoIter<K, V> {
    fn drop(&mut self) {
        let ops = CompactHashMap::<K, V>::base_ops(unreachable_hash);
        // SAFETY: `ops` matches `(K, V)`, and yielded slots were marked `EMPTY`.
        unsafe { self.raw.drop_all(&ops) };
    }
}

pub struct Drain<'a, K: 'a, V: 'a> {
    raw: &'a mut RawMap,
    idx: usize,
    remaining: usize,
    _marker: PhantomData<&'a mut EntryPair<K, V>>,
}

impl<K, V> Iterator for Drain<'_, K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<Self::Item> {
        let ptr = self.raw.drain_next_ptr(
            &mut self.idx,
            &mut self.remaining,
            size_of::<EntryPair<K, V>>(),
        );
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to a detached slot already marked `DELETED` by `drain_next_ptr`.
        let entry = unsafe { ptr::read(ptr.cast::<EntryPair<K, V>>()) };
        Some((entry.key, entry.val))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for Drain<'_, K, V> {}
impl<K, V> FusedIterator for Drain<'_, K, V> {}

impl<K, V> Drop for Drain<'_, K, V> {
    fn drop(&mut self) {
        let ops = CompactHashMap::<K, V>::base_ops(unreachable_hash);
        // SAFETY: clears any un-yielded entries and resets tombstones cleanly.
        unsafe { self.raw.clear(&ops) };
    }
}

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

impl<K, V> ExactSizeIterator for IntoValues<K, V> {}
impl<K, V> FusedIterator for IntoValues<K, V> {}

impl<K, V> IntoIterator for CompactHashMap<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;

    fn into_iter(mut self) -> Self::IntoIter {
        let raw = std::mem::replace(&mut self.raw, RawMap::empty());
        std::mem::forget(self);
        IntoIter {
            raw,
            idx: 0,
            _marker: PhantomData,
        }
    }
}

impl<'a, K, V> IntoIterator for &'a CompactHashMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Iter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, K, V> IntoIterator for &'a mut CompactHashMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = IterMut<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<K: Eq + Hash + Serialize, V: Serialize> Serialize for CompactHashMap<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (k, v) in self.iter() {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de, K, V> Deserialize<'de> for CompactHashMap<K, V>
where
    K: Eq + Hash + Deserialize<'de>,
    V: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor<K, V>(PhantomData<(K, V)>);
        impl<'de, K, V> Visitor<'de> for MapVisitor<K, V>
        where
            K: Eq + Hash + Deserialize<'de>,
            V: Deserialize<'de>,
        {
            type Value = CompactHashMap<K, V>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut map =
                    CompactHashMap::with_capacity(access.size_hint().unwrap_or(0).min(4096));
                while let Some((k, v)) = access.next_entry()? {
                    map.insert(k, v);
                }
                Ok(map)
            }
        }
        deserializer.deserialize_map(MapVisitor(PhantomData))
    }
}

impl<'a, K, V> Arbitrary<'a> for CompactHashMap<K, V>
where
    K: Eq + Hash + Arbitrary<'a>,
    V: Arbitrary<'a>,
{
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let pairs: Vec<(K, V)> = Arbitrary::arbitrary(u)?;
        Ok(pairs.into_iter().collect())
    }
}

/// Compact open-addressing hash set backed by [`CompactHashMap<T, ()>`].
pub struct CompactHashSet<T>(CompactHashMap<T, ()>);

impl<T: Eq + Hash + Clone> Clone for CompactHashSet<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Eq + Hash> PartialEq for CompactHashSet<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Eq + Hash> Eq for CompactHashSet<T> {}

impl<T> CompactHashSet<T> {
    #[inline]
    pub const fn new() -> Self {
        Self(CompactHashMap::new())
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    #[inline]
    pub fn iter(&self) -> SetIter<'_, T> {
        SetIter {
            inner: self.0.keys(),
        }
    }
}

impl<T: Eq + Hash> CompactHashSet<T> {
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(CompactHashMap::with_capacity(capacity))
    }

    #[inline]
    pub fn with_capacity_and_hasher(capacity: usize, _hasher: FxBuildHasher) -> Self {
        Self::with_capacity(capacity)
    }

    #[inline]
    pub fn with_hasher(_hasher: FxBuildHasher) -> Self {
        Self::new()
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }

    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.0.shrink_to_fit();
    }

    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    #[inline]
    pub fn contains<Q: Hash + Eq + ?Sized>(&self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.contains_key(value)
    }

    #[inline]
    pub fn get<Q: Hash + Eq + ?Sized>(&self, value: &Q) -> Option<&T>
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
        let hash = hash_val(&value);
        let key_ref: &T = &value;
        let key_ptr: *const u8 = (&key_ref as *const &T).cast();
        // SAFETY: `CompactHashMap::<T, ()>::OPS` matches `(T, ())`.
        let (slot, already_present, was_empty) = unsafe {
            self.0.raw.prepare_insert_slot(
                &CompactHashMap::<T, ()>::OPS,
                hash,
                key_ptr,
                CompactHashMap::<T, ()>::eq_borrowed::<T>,
            )
        };
        if already_present {
            // SAFETY: `slot` is an occupied slot.
            let entry = unsafe { self.0.entry_at_mut(slot) };
            return Some(std::mem::replace(&mut entry.key, value));
        }
        // SAFETY: `slot` is vacant (`EMPTY` or `DELETED`).
        unsafe {
            let dst = self.0.raw.data.cast::<EntryPair<T, ()>>().add(slot);
            ptr::write(
                dst,
                EntryPair {
                    key: value,
                    val: (),
                },
            );
            self.0.raw.commit_insert(slot, hash, was_empty);
        }
        None
    }

    #[inline]
    pub fn remove<Q: Hash + Eq + ?Sized>(&mut self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.remove(value).is_some()
    }

    #[inline]
    pub fn take<Q: Hash + Eq + ?Sized>(&mut self, value: &Q) -> Option<T>
    where
        T: Borrow<Q>,
    {
        self.0.remove_entry(value).map(|(k, _)| k)
    }

    pub fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(&T) -> bool,
    {
        self.0.retain(|k, _| f(k));
    }

    pub fn drain(&mut self) -> SetDrain<'_, T> {
        SetDrain {
            inner: self.0.drain(),
        }
    }

    pub fn is_subset(&self, other: &Self) -> bool {
        self.len() <= other.len() && self.iter().all(|v| other.contains(v))
    }

    pub fn is_superset(&self, other: &Self) -> bool {
        other.is_subset(self)
    }

    pub fn is_disjoint(&self, other: &Self) -> bool {
        if self.len() <= other.len() {
            !self.iter().any(|v| other.contains(v))
        } else {
            !other.iter().any(|v| self.contains(v))
        }
    }

    pub fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a T> {
        self.iter().filter(|v| !other.contains(*v))
    }

    pub fn intersection<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a T> {
        let (smaller, larger) = if self.len() <= other.len() {
            (self, other)
        } else {
            (other, self)
        };
        smaller.iter().filter(|v| larger.contains(*v))
    }

    pub fn union<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a T> {
        self.iter()
            .chain(other.iter().filter(|v| !self.contains(*v)))
    }
}

impl<T> Default for CompactHashSet<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for CompactHashSet<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<T: Eq + Hash> Extend<T> for CompactHashSet<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        let iter = iter.into_iter();
        let (lower, _) = iter.size_hint();
        if self.is_empty() && lower > 0 {
            self.reserve(lower);
        }
        for v in iter {
            self.insert(v);
        }
    }
}

impl<T: Eq + Hash> FromIterator<T> for CompactHashSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut set = Self::new();
        set.extend(iter);
        set
    }
}

impl<T: Eq + Hash, const N: usize> From<[T; N]> for CompactHashSet<T> {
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

impl<T> ExactSizeIterator for SetIter<'_, T> {}
impl<T> FusedIterator for SetIter<'_, T> {}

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

impl<T> ExactSizeIterator for SetIntoIter<T> {}
impl<T> FusedIterator for SetIntoIter<T> {}

pub struct SetDrain<'a, T: 'a> {
    inner: Drain<'a, T, ()>,
}

impl<T> Iterator for SetDrain<'_, T> {
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|(k, _)| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<T> ExactSizeIterator for SetDrain<'_, T> {}
impl<T> FusedIterator for SetDrain<'_, T> {}

impl<T> IntoIterator for CompactHashSet<T> {
    type Item = T;
    type IntoIter = SetIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        SetIntoIter {
            inner: self.0.into_keys(),
        }
    }
}

impl<'a, T> IntoIterator for &'a CompactHashSet<T> {
    type Item = &'a T;
    type IntoIter = SetIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: Eq + Hash + Serialize> Serialize for CompactHashSet<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for v in self.iter() {
            seq.serialize_element(v)?;
        }
        seq.end()
    }
}

impl<'de, T: Eq + Hash + Deserialize<'de>> Deserialize<'de> for CompactHashSet<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SetVisitor<T>(PhantomData<T>);
        impl<'de, T: Eq + Hash + Deserialize<'de>> Visitor<'de> for SetVisitor<T> {
            type Value = CompactHashSet<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a set")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut set =
                    CompactHashSet::with_capacity(access.size_hint().unwrap_or(0).min(4096));
                while let Some(v) = access.next_element()? {
                    set.insert(v);
                }
                Ok(set)
            }
        }
        deserializer.deserialize_seq(SetVisitor(PhantomData))
    }
}

impl<'a, T: Eq + Hash + Arbitrary<'a>> Arbitrary<'a> for CompactHashSet<T> {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        let elems: Vec<T> = Arbitrary::arbitrary(u)?;
        Ok(elems.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn replace_works_correctly() {
        #[derive(Eq)]
        struct TaggedKey {
            id: u32,
            tag: u32,
        }
        impl PartialEq for TaggedKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Hash for TaggedKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }

        let mut set = CompactHashSet::new();
        assert!(set.replace(TaggedKey { id: 1, tag: 10 }).is_none());
        let old = set.replace(TaggedKey { id: 1, tag: 20 }).unwrap();
        assert_eq!(old.tag, 10);
        assert_eq!(set.get(&TaggedKey { id: 1, tag: 0 }).unwrap().tag, 20);
    }

    #[test]
    fn differential_insert_remove_churn() {
        let mut compact = CompactHashMap::new();
        let mut std_map = HashMap::new();
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for step in 0..5000 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let k = ((rng >> 32) % 250) as u32;
            let op = (rng >> 16) % 5;
            match op {
                0..=2 => {
                    assert_eq!(compact.insert(k, step), std_map.insert(k, step));
                }
                3 => {
                    assert_eq!(compact.remove_entry(&k), std_map.remove_entry(&k));
                }
                _ => {
                    let e1 = compact.entry(k).and_modify(|v| *v += 1).or_insert(step);
                    let e2 = std_map.entry(k).and_modify(|v| *v += 1).or_insert(step);
                    assert_eq!(e1, e2);
                }
            }
            assert_eq!(compact.len(), std_map.len());
            assert_eq!(compact.get(&k), std_map.get(&k));
        }

        for k in 0..250u32 {
            assert_eq!(compact.get(&k), std_map.get(&k));
        }
        compact.retain(|k, v| (*k + *v as u32).is_multiple_of(2));
        std_map.retain(|k, v| (*k + *v as u32).is_multiple_of(2));
        assert_eq!(compact.len(), std_map.len());
        let cloned = compact.clone();
        assert_eq!(compact, cloned);
        assert_eq!(compact.drain().count(), std_map.len());
        assert!(compact.is_empty());
        assert_eq!(cloned.len(), std_map.len());
    }

    #[test]
    fn exact_capacity_matches_hashbrown_boundaries() {
        for len in 0..=512usize {
            let map = CompactHashMap::<u32, u32>::with_capacity(len);
            let expected_exact =
                len == 3 || (len >= 7 && len.is_multiple_of(7) && (len / 7).is_power_of_two());
            assert_eq!(
                map.capacity() == len && len > 0,
                expected_exact,
                "len={len}, cap={}",
                map.capacity()
            );
        }
    }

    #[test]
    fn existing_key_insert_matches_reserve_at_exact_capacity_boundaries() {
        for &len in &[1usize, 2, 3, 4, 6, 7, 8, 14, 15, 28, 56, 112] {
            let mut a = CompactHashMap::<String, i64>::with_capacity(len);
            let mut b = CompactHashMap::<String, i64>::with_capacity(len);
            for i in 0..len {
                let key = if i == len / 2 {
                    "child".to_string()
                } else {
                    format!("k_{i:03}")
                };
                a.insert(key.clone(), i as i64);
                b.insert(key, i as i64);
            }
            a.insert("child".to_string(), -1);
            if b.len() == b.capacity() {
                b.reserve(1);
            }
            let a_keys: Vec<&str> = a.keys().map(String::as_str).collect();
            let b_keys: Vec<&str> = b.keys().map(String::as_str).collect();
            assert_eq!(a_keys, b_keys, "key order mismatch at len={len}");
        }
    }

    #[test]
    fn drop_accounting_and_zst_and_borrowed() {
        struct DropCounter(Arc<AtomicUsize>, u32);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        {
            let mut m = CompactHashMap::new();
            for i in 0..50u32 {
                m.insert(format!("key_{i}"), DropCounter(drops.clone(), i));
            }
            assert_eq!(m.get("key_12").unwrap().1, 12);
            m.insert("key_12".to_string(), DropCounter(drops.clone(), 999));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(m.remove("key_0").unwrap().1, 0);
            assert_eq!(drops.load(Ordering::Relaxed), 2);
            m.retain(|k, _| !k.ends_with('5'));
            assert_eq!(drops.load(Ordering::Relaxed), 7); // 5, 15, 25, 35, 45
            let mut it = m.into_iter();
            let _kept = it.next().unwrap();
            let _kept2 = it.next().unwrap();
            drop(_kept);
            drop(_kept2);
            drop(it);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 51);

        let mut zst_map = CompactHashMap::new();
        assert_eq!(zst_map.insert((), ()), None);
        assert_eq!(zst_map.insert((), ()), Some(()));
        assert_eq!(zst_map.len(), 1);
        assert_eq!(zst_map.remove(&()), Some(()));
        assert!(zst_map.is_empty());

        // Non-ZST dropping key with ZST value overwrite exercises `insert_raw`'s key drop path.
        struct KeyDrop(Arc<AtomicUsize>, u32);
        impl Eq for KeyDrop {}
        impl PartialEq for KeyDrop {
            fn eq(&self, other: &Self) -> bool {
                self.1 == other.1
            }
        }
        impl Hash for KeyDrop {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.1.hash(state);
            }
        }
        impl Drop for KeyDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let key_drops = Arc::new(AtomicUsize::new(0));
        {
            let mut set_map = CompactHashMap::new();
            assert_eq!(set_map.insert(KeyDrop(key_drops.clone(), 7), ()), None);
            assert_eq!(set_map.insert(KeyDrop(key_drops.clone(), 7), ()), Some(()));
            assert_eq!(key_drops.load(Ordering::Relaxed), 1);
            assert_eq!(set_map.len(), 1);
        }
        assert_eq!(key_drops.load(Ordering::Relaxed), 2);

        let mut set: CompactHashSet<i32> = [1, 2, 3].into_iter().collect();
        let other: HashSet<i32> = [2, 3, 4].into_iter().collect();
        assert_eq!(set.take(&2), Some(2));
        assert!(!set.contains(&2));
        assert!(other.contains(&2));
    }

    #[cfg(feature = "serde_json")]
    #[test]
    fn serde_roundtrip() {
        let mut map = CompactHashMap::new();
        map.insert("alpha".to_string(), 10i32);
        map.insert("beta".to_string(), 20i32);
        let bytes = serde_json::to_vec(&map).unwrap();
        let decoded: CompactHashMap<String, i32> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(map, decoded);
    }

    #[test]
    fn with_capacity_and_reserve_overflow_panic_fast() {
        let res =
            std::panic::catch_unwind(|| CompactHashMap::<u64, u64>::with_capacity(usize::MAX));
        assert!(res.is_err());

        let mut set = CompactHashSet::<u8>::new();
        set.insert(1);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            set.reserve(usize::MAX - 1);
        }));
        assert!(res.is_err());
        assert!(set.contains(&1));
    }

    #[test]
    fn clear_drop_panic_preserves_map_invariants() {
        struct Bomb {
            id: usize,
            panic_on: usize,
        }
        impl Drop for Bomb {
            fn drop(&mut self) {
                if self.id == self.panic_on {
                    panic!("boom in drop");
                }
            }
        }

        let mut map = CompactHashMap::new();
        for i in 0..8usize {
            map.insert(i, Bomb { id: i, panic_on: 3 });
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.clear();
        }));
        assert!(res.is_err());
        assert_eq!(map.len(), map.iter().count());
        let remaining: Vec<usize> = map.keys().copied().collect();
        for k in &remaining {
            assert_eq!(map.get(k).unwrap().id, *k);
            // Re-inserting an already-present key must overwrite, never duplicate.
            assert!(map
                .insert(
                    *k,
                    Bomb {
                        id: *k,
                        panic_on: usize::MAX
                    }
                )
                .is_some());
        }
        assert_eq!(map.len(), map.iter().count());
        // Disable panic on remaining drops before cleanup.
        for v in map.values_mut() {
            v.panic_on = usize::MAX;
        }
    }

    #[test]
    fn h2_32_produces_diverse_fingerprints_for_32bit_truncated_fxhash() {
        let mut seen = [false; 128];
        let mut distinct = 0usize;
        for i in 0..256u32 {
            let key = format!("id-{i}");
            let truncated = hash_val(&key) & 0xffff_ffff;
            let fp = h2_32(truncated);
            assert!(fp >= 0x80);
            let slot = (fp - 0x80) as usize;
            if !seen[slot] {
                seen[slot] = true;
                distinct += 1;
            }
        }
        assert!(
            distinct >= 64,
            "expected diverse 7-bit h2 fingerprints on 32-bit hashes, got {distinct}"
        );
    }
}
