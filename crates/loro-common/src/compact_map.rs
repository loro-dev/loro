//! Type-erased open-addressing hash map and set for small `wasm32` binaries.
//!
//! `rustc_hash::FxHashMap` (`hashbrown::HashMap`) monomorphizes full SwissTable
//! probing, rehash, grow, drop, and iteration logic for every distinct `(K, V)`
//! pair (~160 instantiations in `loro-wasm`). On `wasm32`, `CompactHashMap<K, V>`
//! stores control bytes in a safe `Vec<u8>` and delegates allocation, probing,
//! rehash, removal, retain, clear, and drop to a single non-generic [`RawMap`]
//! core parameterized by a tiny static [`MapOps`] descriptor.

use std::{
    alloc::{alloc, dealloc, handle_alloc_error, Layout},
    borrow::Borrow,
    fmt,
    hash::{Hash, Hasher},
    iter::FusedIterator,
    marker::PhantomData,
    mem::{align_of, size_of, MaybeUninit},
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
const fn should_rehash_in_place_with_max(len: usize, cap: usize, max_cap: usize) -> bool {
    // Exact overflow-free equivalent of `len < 5/8 * cap` for all powers of two `cap >= 4`.
    len < cap - (cap >> 2) - (cap >> 3) || (cap == max_cap && len < max_load(max_cap))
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

#[repr(transparent)]
#[derive(Clone, Copy)]
struct ErasedRef<'stack> {
    ptr: *const u8,
    _marker: PhantomData<&'stack ()>,
}

impl<'stack> ErasedRef<'stack> {
    #[inline(always)]
    fn from_ref<Q: ?Sized>(slot: &'stack &Q) -> Self {
        Self {
            ptr: (slot as *const &Q).cast(),
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    fn as_ptr(self) -> *const u8 {
        self.ptr
    }
}

struct MapOps {
    slot_size: usize,
    slot_align: usize,
    val_offset: usize,
    hash_entry: unsafe fn(*const u8) -> u64,
    drop_entry: Option<unsafe fn(*mut u8)>,
}

/// Non-generic open-addressing core with safe `Vec<u8>` control metadata and
/// a type-erased aligned entry slab `data`.
///
/// Proven metadata invariants (`crates/loro-common/proofs/CompactCollections.lean`):
/// - `ctrl.len() == 0` or (`ctrl.len() >= MIN_CAP` is a power of two `<= MAX_CAP`);
/// - `len` equals the count of `ctrl[i] >= 0x80` slots, matching initialized `EntryPair<K, V>` slots;
/// - `empty_count == (cap - max_load(cap)) + growth_left >= 1` when `cap > 0`, bounding linear probes to `< cap`.
struct RawMap {
    ctrl: Vec<u8>,
    data: *mut u8,
    len: usize,
    growth_left: usize,
}

struct DataDeallocGuard<'a> {
    ops: &'a MapOps,
    data: *mut u8,
    cap: usize,
}

impl Drop for DataDeallocGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.data` was allocated via `RawMap::alloc_data(self.ops, self.cap)`
        // and no ownership was transferred into `self.data` before this guard unwinds.
        unsafe { RawMap::dealloc_data(self.ops, self.data, self.cap) };
    }
}

struct DropTableGuard<'a> {
    ctrl: Vec<u8>,
    data: *mut u8,
    cap: usize,
    ops: &'a MapOps,
    next_idx: usize,
}

impl DropTableGuard<'_> {
    unsafe fn drain_remaining(&mut self) {
        if let Some(drop_fn) = self.ops.drop_entry {
            while self.next_idx < self.cap {
                let i = self.next_idx;
                self.next_idx += 1;
                if self.ctrl[i] & 0x80 != 0 {
                    // Mark `EMPTY` and advance `next_idx` before invoking `drop_fn` so
                    // unwind recovery resumes after `i` and frees `data` and `ctrl`.
                    self.ctrl[i] = EMPTY;
                    // SAFETY: `i < self.cap` was occupied with a live `EntryPair`.
                    let p = unsafe { self.data.add(i * self.ops.slot_size) };
                    unsafe { drop_fn(p) };
                }
            }
        }
    }
}

impl Drop for DropTableGuard<'_> {
    fn drop(&mut self) {
        // Install `_dealloc` before resuming drops so a panic in an element destructor
        // still deallocates `self.data` and `self.ctrl`.
        let _dealloc = DataDeallocGuard {
            ops: self.ops,
            data: self.data,
            cap: self.cap,
        };
        unsafe { self.drain_remaining() };
    }
}

impl RawMap {
    const fn empty() -> Self {
        Self {
            ctrl: Vec::new(),
            data: ptr::null_mut(),
            len: 0,
            growth_left: 0,
        }
    }

    #[inline]
    fn cap(&self) -> usize {
        self.ctrl.len()
    }

    #[inline(never)]
    fn dangling_data(slot_align: usize) -> *mut u8 {
        std::ptr::without_provenance_mut(slot_align)
    }

    #[inline(never)]
    unsafe fn alloc_data(ops: &MapOps, cap: usize) -> *mut u8 {
        debug_assert!(cap >= MIN_CAP && cap.is_power_of_two());
        if ops.slot_size == 0 {
            return Self::dangling_data(ops.slot_align);
        }
        let data_bytes = ops
            .slot_size
            .checked_mul(cap)
            .expect("hash map capacity overflow");
        let data_layout =
            Layout::from_size_align(data_bytes, ops.slot_align).expect("hash map layout overflow");
        // SAFETY: `data_layout.size() > 0` and `ops.slot_align` is a non-zero power of two.
        let data = unsafe { alloc(data_layout) };
        if data.is_null() {
            handle_alloc_error(data_layout);
        }
        data
    }

    #[inline(never)]
    unsafe fn dealloc_data(ops: &MapOps, data: *mut u8, cap: usize) {
        if cap > 0 && ops.slot_size > 0 {
            let data_bytes = ops.slot_size * cap;
            let data_layout =
                unsafe { Layout::from_size_align_unchecked(data_bytes, ops.slot_align) };
            // SAFETY: `data` was allocated with `data_layout`.
            unsafe { dealloc(data, data_layout) };
        }
    }

    #[inline]
    unsafe fn find_slot(
        &self,
        slot_size: usize,
        hash: u64,
        key: ErasedRef<'_>,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let cap = self.ctrl.len();
        let mask = cap - 1;
        let tag = h2(hash);
        let mut idx = (hash as usize) & mask;
        for _ in 0..cap {
            let c = self.ctrl[idx];
            if c == tag {
                // SAFETY: `c & 0x80 != 0` marks an initialized slot within `cap`.
                let entry = unsafe { self.data.add(idx * slot_size) };
                if unsafe { eq(key.as_ptr(), entry) } {
                    return Some(idx);
                }
            } else if c == EMPTY {
                return None;
            }
            idx = (idx + 1) & mask;
        }
        None
    }

    #[inline(never)]
    unsafe fn find_val_ptr(
        &self,
        ops: &MapOps,
        hash: u64,
        key: ErasedRef<'_>,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> *mut u8 {
        let Some(slot) = (unsafe { self.find_slot(ops.slot_size, hash, key, eq) }) else {
            return ptr::null_mut();
        };
        // SAFETY: `slot < cap` is occupied and `ops.val_offset <= ops.slot_size`.
        unsafe { self.data.add(slot * ops.slot_size + ops.val_offset) }
    }

    #[inline(never)]
    fn next_entry_ptr(&self, idx: &mut usize, remaining: &mut usize, slot_size: usize) -> *mut u8 {
        let Some(slot) = self.next_occupied(idx) else {
            return ptr::null_mut();
        };
        *remaining -= 1;
        // SAFETY: `slot < cap` is an occupied slot.
        unsafe { self.data.add(slot * slot_size) }
    }

    #[inline(never)]
    fn take_next_ptr(&mut self, idx: &mut usize, slot_size: usize) -> *mut u8 {
        let Some(slot) = self.next_occupied(idx) else {
            return ptr::null_mut();
        };
        self.ctrl[slot] = EMPTY;
        self.len -= 1;
        // SAFETY: `slot < cap` holds an occupied entry being moved out by `IntoIter`.
        unsafe { self.data.add(slot * slot_size) }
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
        self.ctrl[slot] = DELETED;
        self.len -= 1;
        // SAFETY: `slot < cap` holds an occupied entry being moved out by `Drain`.
        unsafe { self.data.add(slot * slot_size) }
    }

    #[inline(never)]
    unsafe fn rehash(&mut self, ops: &MapOps, new_cap: usize) {
        debug_assert!(new_cap >= MIN_CAP && new_cap.is_power_of_two() && new_cap <= MAX_CAP);
        debug_assert!(self.len <= max_load(new_cap));
        let mut new_ctrl = vec![EMPTY; new_cap];
        let new_data = unsafe { Self::alloc_data(ops, new_cap) };
        let guard = DataDeallocGuard {
            ops,
            data: new_data,
            cap: new_cap,
        };
        let old_cap = self.cap();

        if old_cap > 0 && self.len > 0 {
            let mask = new_cap - 1;
            let slot_size = ops.slot_size;
            for i in 0..old_cap {
                if self.ctrl[i] & 0x80 != 0 {
                    // SAFETY: slot `i` is occupied in `self.data`, which still owns all entries
                    // until `guard` is forgotten; if `hash_entry` panics, `guard` only frees
                    // `new_data` without dropping bitwise copies, keeping `self` intact.
                    let src = unsafe { self.data.add(i * slot_size) };
                    let hash = unsafe { (ops.hash_entry)(src) };
                    let mut idx = (hash as usize) & mask;
                    while new_ctrl[idx] != EMPTY {
                        idx = (idx + 1) & mask;
                    }
                    new_ctrl[idx] = h2(hash);
                    if slot_size > 0 {
                        // SAFETY: `idx < new_cap` is freshly allocated.
                        let dst = unsafe { new_data.add(idx * slot_size) };
                        unsafe { ptr::copy_nonoverlapping(src, dst, slot_size) };
                    }
                }
            }
        }

        std::mem::forget(guard);
        let old_data = self.data;
        self.ctrl = new_ctrl;
        self.data = new_data;
        self.growth_left = max_load(new_cap) - self.len;
        if old_cap > 0 {
            // SAFETY: ownership of all occupied entries transferred to `(new_ctrl, new_data)`.
            unsafe { Self::dealloc_data(ops, old_data, old_cap) };
        }
    }

    #[inline(never)]
    unsafe fn reserve(&mut self, ops: &MapOps, additional: usize) {
        let needed_len = self.len.checked_add(additional).expect("hash map overflow");
        if needed_len == 0 {
            return;
        }
        let target_cap = cap_for_len(needed_len);
        let cap = self.cap();
        if cap == 0 || target_cap > cap {
            unsafe { self.rehash(ops, target_cap.max(MIN_CAP)) };
        } else if additional > self.growth_left {
            // Reclaim tombstones in place when strictly below 5/8 load (or already at MAX_CAP),
            // and double below MAX_CAP once live density reaches 5/8 (matching `prepare_insert_slot`).
            let new_cap =
                if cap < MAX_CAP && !should_rehash_in_place_with_max(self.len, cap, MAX_CAP) {
                    cap * 2
                } else {
                    cap
                };
            unsafe { self.rehash(ops, new_cap) };
        }
    }

    /// Returns `(slot, already_present, was_empty)`.
    ///
    /// When `already_present` is `false`, `ctrl[slot]` remains `EMPTY` or `DELETED`
    /// until [`Self::commit_insert`] is called after initializing `data[slot]`.
    #[inline(never)]
    unsafe fn prepare_insert_slot(
        &mut self,
        ops: &MapOps,
        hash: u64,
        key: ErasedRef<'_>,
        eq: unsafe fn(*const u8, *const u8) -> bool,
    ) -> (usize, bool, bool) {
        // Match `hashbrown::HashMap::insert` load-factor boundaries (`3, 7, 14, 28, ...`).
        if self.ctrl.is_empty() || self.growth_left == 0 {
            let cap = self.ctrl.len();
            let new_cap = if cap == 0 {
                MIN_CAP
            } else if should_rehash_in_place_with_max(self.len, cap, MAX_CAP) {
                cap
            } else {
                cap.checked_mul(2)
                    .filter(|&c| c <= MAX_CAP)
                    .expect("hash map capacity overflow")
            };
            unsafe { self.rehash(ops, new_cap) };
        }

        let cap = self.ctrl.len();
        let mask = cap - 1;
        let tag = h2(hash);
        let mut idx = (hash as usize) & mask;
        let mut first_deleted: Option<usize> = None;
        for _ in 0..cap {
            let c = self.ctrl[idx];
            if c == tag {
                // SAFETY: `idx < cap` is occupied.
                let entry = unsafe { self.data.add(idx * ops.slot_size) };
                if unsafe { eq(key.as_ptr(), entry) } {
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
        if let Some(del_slot) = first_deleted {
            return (del_slot, false, false);
        }
        unreachable!("hash table invariant violated: no EMPTY or DELETED slot")
    }

    #[inline(never)]
    fn commit_insert(&mut self, slot: usize, hash: u64, was_empty: bool) {
        self.ctrl[slot] = h2(hash);
        self.len += 1;
        if was_empty {
            debug_assert!(self.growth_left > 0);
            self.growth_left -= 1;
        }
    }

    #[inline(never)]
    unsafe fn remove_slot(&mut self, ops: &MapOps, slot: usize, out: *mut u8) {
        debug_assert!(slot < self.cap() && self.ctrl[slot] & 0x80 != 0);
        if ops.slot_size > 0 {
            // SAFETY: `slot < cap` holds a live entry; `out` is uninitialized `EntryPair`.
            let src = unsafe { self.data.add(slot * ops.slot_size) };
            unsafe { ptr::copy_nonoverlapping(src, out, ops.slot_size) };
        }
        self.ctrl[slot] = DELETED;
        self.len -= 1;
    }

    #[inline(never)]
    unsafe fn remove_entry_raw(
        &mut self,
        ops: &MapOps,
        hash: u64,
        key: ErasedRef<'_>,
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
        let cap = self.cap();
        if cap == 0 {
            return;
        }
        if self.len > 0 {
            if let Some(drop_fn) = ops.drop_entry {
                for i in 0..cap {
                    if self.ctrl[i] & 0x80 != 0 {
                        // SAFETY: `i < cap` is occupied; mark `DELETED` and decrement `len`
                        // before dropping so panics in `Drop` leave map invariants intact.
                        let p = unsafe { self.data.add(i * ops.slot_size) };
                        self.ctrl[i] = DELETED;
                        self.len -= 1;
                        unsafe { drop_fn(p) };
                    }
                }
            } else {
                self.len = 0;
            }
        }
        self.ctrl.fill(EMPTY);
        self.growth_left = max_load(cap);
    }

    #[inline(never)]
    unsafe fn shrink_to_fit(&mut self, ops: &MapOps) {
        if self.len == 0 {
            if self.cap() > 0 {
                let cap = self.cap();
                let data = self.data;
                *self = Self::empty();
                unsafe { Self::dealloc_data(ops, data, cap) };
            }
            return;
        }
        let target_cap = cap_for_len(self.len).max(MIN_CAP);
        if target_cap < self.cap() {
            unsafe { self.rehash(ops, target_cap) };
        }
    }

    #[inline(never)]
    unsafe fn drop_all(&mut self, ops: &MapOps) {
        let cap = self.cap();
        if cap == 0 {
            return;
        }
        let had_entries = self.len > 0;
        let ctrl = std::mem::take(&mut self.ctrl);
        let data = self.data;
        self.data = ptr::null_mut();
        self.len = 0;
        self.growth_left = 0;

        let mut guard = DropTableGuard {
            ctrl,
            data,
            cap,
            ops,
            next_idx: if had_entries { 0 } else { cap },
        };
        // Drain outside `DropTableGuard::drop` so a first destructor panic unwinds
        // through `DropTableGuard::drop`, which still drops `next_idx..cap` and frees `data`.
        unsafe { guard.drain_remaining() };
        drop(guard);
    }

    #[inline(never)]
    fn next_occupied(&self, idx: &mut usize) -> Option<usize> {
        let cap = self.ctrl.len();
        while *idx < cap {
            let i = *idx;
            *idx += 1;
            if self.ctrl[i] & 0x80 != 0 {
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
        let cap = self.cap();
        for i in 0..cap {
            if self.ctrl[i] & 0x80 != 0 {
                // SAFETY: `i < cap` holds an occupied entry.
                let entry = unsafe { self.data.add(i * ops.slot_size) };
                if !pred(entry) {
                    self.ctrl[i] = DELETED;
                    self.len -= 1;
                    if let Some(drop_fn) = ops.drop_entry {
                        unsafe { drop_fn(entry) };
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
        let cap = self.cap();
        let mut out = Self {
            ctrl: vec![EMPTY; cap],
            data: unsafe { Self::alloc_data(ops, cap) },
            len: 0,
            growth_left: max_load(cap),
        };

        struct CloneGuard<'a> {
            raw: &'a mut RawMap,
            ops: &'a MapOps,
        }
        impl Drop for CloneGuard<'_> {
            fn drop(&mut self) {
                unsafe { self.raw.drop_all(self.ops) };
            }
        }

        let guard = CloneGuard { raw: &mut out, ops };
        for i in 0..cap {
            if self.ctrl[i] & 0x80 != 0 {
                // SAFETY: `i < cap` is occupied in `self` and `EMPTY` (uninitialized) in `out`.
                let src = unsafe { self.data.add(i * ops.slot_size) };
                let dst = unsafe { guard.raw.data.add(i * ops.slot_size) };
                unsafe { clone_entry(src, dst) };
                // Only expose `ctrl[i]` after `clone_entry` succeeds so unwind drops only cloned slots.
                guard.raw.ctrl[i] = self.ctrl[i];
                guard.raw.len += 1;
            }
        }
        std::mem::forget(guard);
        // Preserve tombstones and `growth_left` 1:1 with `self` so probe chains and iteration order stay identical.
        out.ctrl.copy_from_slice(&self.ctrl);
        out.growth_left = self.growth_left;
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
        max_load(self.raw.cap())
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
        let q_ref = ErasedRef::from_ref(&key);
        // SAFETY: `q_ref` borrows `key` on the stack for the duration of the call.
        unsafe {
            self.raw.find_slot(
                size_of::<EntryPair<K, V>>(),
                hash,
                q_ref,
                Self::eq_borrowed::<Q>,
            )
        }
    }

    #[inline]
    pub fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let q_ref = ErasedRef::from_ref(&key);
        // SAFETY: `q_ref` borrows `&Q` on stack; non-null return points to an occupied `V`.
        let val_ptr = unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ref, Self::eq_borrowed::<Q>)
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
        let q_ref = ErasedRef::from_ref(&key);
        // SAFETY: same as `get`, and exclusive `&mut self` grants `&mut V`.
        let val_ptr = unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ref, Self::eq_borrowed::<Q>)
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
        let q_ref = ErasedRef::from_ref(&key);
        // SAFETY: `find_val_ptr` returns non-null iff the key is present.
        !unsafe {
            self.raw
                .find_val_ptr(&Self::OPS, hash_val(key), q_ref, Self::eq_borrowed::<Q>)
        }
        .is_null()
    }

    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        let hash = hash_val(&key);
        let key_ref: &K = &key;
        let q_ref = ErasedRef::from_ref(&key_ref);
        // Keep `key` and `val` as normal stack locals across `prepare_insert_slot` so
        // panics inside `rehash` or `K::eq` drop both without leaking.
        // SAFETY: `Self::OPS` matches `(K, V)` and `q_ref` borrows `key_ref`.
        let (slot, already_present, was_empty) = unsafe {
            self.raw
                .prepare_insert_slot(&Self::OPS, hash, q_ref, Self::eq_borrowed::<K>)
        };
        if already_present {
            // SAFETY: `slot` is an occupied `EntryPair<K, V>`. Drop `key` explicitly before
            // returning `Some(old)` so an unwinding `K::drop` drops `old` too.
            let old = unsafe { std::mem::replace(&mut self.entry_at_mut(slot).val, val) };
            drop(key);
            Some(old)
        } else {
            // SAFETY: `slot` is vacant (`EMPTY` or `DELETED`) within `self.raw.cap()`.
            unsafe {
                let dst = self.raw.data.cast::<EntryPair<K, V>>().add(slot);
                ptr::write(dst, EntryPair { key, val });
            }
            self.raw.commit_insert(slot, hash, was_empty);
            None
        }
    }

    pub fn remove<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.remove_entry(key).map(|(k, v)| {
            // Drop `k` before moving `v` into the return slot so a panic in `K::drop` drops `v`.
            drop(k);
            v
        })
    }

    pub fn remove_entry<Q: Hash + Eq + ?Sized>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
    {
        let hash = hash_val(key);
        let q_ref = ErasedRef::from_ref(&key);
        let mut out = MaybeUninit::<EntryPair<K, V>>::uninit();
        // SAFETY: `q_ref` borrows `&Q` on stack; on `true`, `remove_entry_raw` moves one
        // occupied `EntryPair<K, V>` into `out` and marks its slot `DELETED`.
        let found = unsafe {
            self.raw.remove_entry_raw(
                &Self::OPS,
                hash,
                q_ref,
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
        let q_ref = ErasedRef::from_ref(&key_ref);
        // SAFETY: `Self::OPS` matches `(K, V)` and `q_ref` borrows `key_ref`.
        let (slot, already_present, was_empty) = unsafe {
            self.raw
                .prepare_insert_slot(&Self::OPS, hash, q_ref, Self::eq_borrowed::<K>)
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
        // SAFETY: `ops` has exact layout and `drop_entry` of `EntryPair<K, V>`; `drop_all` never hashes.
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

impl<K: Clone, V: Clone> Clone for CompactHashMap<K, V> {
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
        let ops = Self::base_ops(unreachable_hash);
        // SAFETY: `ops` and `clone_pair` match `(K, V)`; `clone_with` never calls `hash_entry`.
        let raw = unsafe { self.raw.clone_with(&ops, clone_pair::<K, V>) };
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

    #[inline]
    pub fn insert(self, val: V) -> &'a mut V {
        // SAFETY: `self.slot` was prepared by `prepare_insert_slot` as vacant.
        unsafe {
            let dst = self.map.raw.data.cast::<EntryPair<K, V>>().add(self.slot);
            ptr::write(dst, EntryPair { key: self.key, val });
        }
        self.map
            .raw
            .commit_insert(self.slot, self.hash, self.was_empty);
        // SAFETY: `self.slot` was just committed as occupied for lifetime `'a`.
        unsafe { &mut self.map.entry_at_mut(self.slot).val }
    }
}

pub struct Iter<'a, K: 'a, V: 'a> {
    raw: &'a RawMap,
    idx: usize,
    remaining: usize,
    _marker: PhantomData<&'a EntryPair<K, V>>,
}

// SAFETY: `Iter` only yields shared references `(&K, &V)` from non-aliased occupied slots.
unsafe impl<K: Sync, V: Sync> Send for Iter<'_, K, V> {}
// SAFETY: `Iter` has no interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for Iter<'_, K, V> {}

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

// SAFETY: `IterMut` yields `&K` (requires `K: Sync`) and exclusive `&mut V` (requires `V: Send`).
unsafe impl<K: Sync, V: Send> Send for IterMut<'_, K, V> {}
// SAFETY: `&IterMut` exposes no interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for IterMut<'_, K, V> {}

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

// SAFETY: `Drain` exclusively owns un-yielded `(K, V)` entries it yields or drops.
unsafe impl<K: Send, V: Send> Send for Drain<'_, K, V> {}
// SAFETY: `&Drain` exposes no interior mutability.
unsafe impl<K: Sync, V: Sync> Sync for Drain<'_, K, V> {}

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
        let q_ref = ErasedRef::from_ref(&key_ref);
        // SAFETY: `CompactHashMap::<T, ()>::OPS` matches `(T, ())`.
        let (slot, already_present, was_empty) = unsafe {
            self.0.raw.prepare_insert_slot(
                &CompactHashMap::<T, ()>::OPS,
                hash,
                q_ref,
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
        }
        self.0.raw.commit_insert(slot, hash, was_empty);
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

    impl<K, V> CompactHashMap<K, V> {
        fn verify_invariants(&self) {
            let cap = self.raw.cap();
            if cap == 0 {
                assert_eq!(self.raw.len, 0);
                assert_eq!(self.raw.growth_left, 0);
                return;
            }
            assert!(cap >= MIN_CAP && cap.is_power_of_two() && cap <= MAX_CAP);
            let mut occupied = 0usize;
            let mut empty = 0usize;
            for &c in &self.raw.ctrl {
                if c >= 0x80 {
                    occupied += 1;
                } else if c == EMPTY {
                    empty += 1;
                } else {
                    assert_eq!(c, DELETED, "invalid control byte {c:#x}");
                }
            }
            assert_eq!(occupied, self.raw.len, "occupied count mismatch");
            assert!(empty >= 1, "must retain at least one EMPTY sentinel");
            assert_eq!(
                empty,
                (cap - max_load(cap)) + self.raw.growth_left,
                "growth_left accounting mismatch"
            );
        }
    }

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
        set.0.verify_invariants();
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
            if step % 50 == 0 {
                compact.verify_invariants();
            }
            assert_eq!(compact.len(), std_map.len());
            assert_eq!(compact.get(&k), std_map.get(&k));
        }

        compact.verify_invariants();
        for k in 0..250u32 {
            assert_eq!(compact.get(&k), std_map.get(&k));
        }
        compact.retain(|k, v| (*k + *v as u32).is_multiple_of(2));
        std_map.retain(|k, v| (*k + *v as u32).is_multiple_of(2));
        compact.verify_invariants();
        assert_eq!(compact.len(), std_map.len());
        let cloned = compact.clone();
        cloned.verify_invariants();
        assert_eq!(compact, cloned);
        assert_eq!(compact.drain().count(), std_map.len());
        compact.verify_invariants();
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
            map.verify_invariants();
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
            m.verify_invariants();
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
        zst_map.verify_invariants();
        assert_eq!(zst_map.remove(&()), Some(()));
        assert!(zst_map.is_empty());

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
        map.verify_invariants();
        assert_eq!(map.len(), map.iter().count());
        let remaining: Vec<usize> = map.keys().copied().collect();
        for k in &remaining {
            assert_eq!(map.get(k).unwrap().id, *k);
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
        map.verify_invariants();
        assert_eq!(map.len(), map.iter().count());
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

    #[test]
    fn miri_insert_eq_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PanicEqKey {
            id: u32,
            _owned: Box<u32>,
            arm_panic: Rc<Cell<bool>>,
        }
        impl PartialEq for PanicEqKey {
            fn eq(&self, other: &Self) -> bool {
                if self.arm_panic.get() || other.arm_panic.get() {
                    panic!("panic in K::eq");
                }
                self.id == other.id
            }
        }
        impl Eq for PanicEqKey {}
        impl Hash for PanicEqKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                0xdead_beef_u64.hash(state);
            }
        }

        let arm = Rc::new(Cell::new(false));
        let mut map = CompactHashMap::new();
        map.insert(
            PanicEqKey {
                id: 1,
                _owned: Box::new(10),
                arm_panic: arm.clone(),
            },
            Box::new(100),
        );
        arm.set(true);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.insert(
                PanicEqKey {
                    id: 2,
                    _owned: Box::new(20),
                    arm_panic: arm.clone(),
                },
                Box::new(200),
            );
        }));
        assert!(res.is_err());
        arm.set(false);
        map.verify_invariants();
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn miri_insert_overwrite_key_drop_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PanicDropKey {
            id: u32,
            arm_panic: Rc<Cell<bool>>,
        }
        impl PartialEq for PanicDropKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicDropKey {}
        impl Hash for PanicDropKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }
        impl Drop for PanicDropKey {
            fn drop(&mut self) {
                if self.arm_panic.replace(false) {
                    panic!("panic dropping duplicate key");
                }
            }
        }

        let arm = Rc::new(Cell::new(false));
        let mut map = CompactHashMap::new();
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
        map.verify_invariants();
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn miri_rehash_hash_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PanicHashKey {
            id: u32,
            hash_calls_before_panic: Rc<Cell<usize>>,
        }
        impl PartialEq for PanicHashKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicHashKey {}
        impl Hash for PanicHashKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                let rem = self.hash_calls_before_panic.get();
                if rem == 1 {
                    self.hash_calls_before_panic.set(0);
                    panic!("panic in K::hash during rehash");
                } else if rem > 1 {
                    self.hash_calls_before_panic.set(rem - 1);
                }
                self.id.hash(state);
            }
        }

        let countdown = Rc::new(Cell::new(0));
        let mut map = CompactHashMap::new();
        for id in 0..3u32 {
            map.insert(
                PanicHashKey {
                    id,
                    hash_calls_before_panic: countdown.clone(),
                },
                Box::new(id),
            );
        }
        countdown.set(3);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.insert(
                PanicHashKey {
                    id: 99,
                    hash_calls_before_panic: countdown.clone(),
                },
                Box::new(99),
            );
        }));
        assert!(res.is_err());
        countdown.set(0);
        map.verify_invariants();
        assert_eq!(map.len(), 3);
        for id in 0..3u32 {
            let probe = PanicHashKey {
                id,
                hash_calls_before_panic: countdown.clone(),
            };
            assert_eq!(map.get(&probe).map(|b| **b), Some(id));
        }
    }

    #[test]
    fn miri_drop_panic_no_leak() {
        struct OnceBomb {
            armed: Arc<std::sync::atomic::AtomicBool>,
            _payload: Box<[u8; 32]>,
        }
        impl Drop for OnceBomb {
            fn drop(&mut self) {
                if self
                    .armed
                    .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    panic!("panic inside OnceBomb::drop");
                }
            }
        }

        let armed1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut map = CompactHashMap::new();
        for i in 0..6usize {
            map.insert(
                i,
                OnceBomb {
                    armed: armed1.clone(),
                    _payload: Box::new([i as u8; 32]),
                },
            );
        }
        armed1.store(true, Ordering::SeqCst);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(map);
        }));
        assert!(res.is_err());

        let armed2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut map2 = CompactHashMap::new();
        for i in 0..6usize {
            map2.insert(
                i,
                OnceBomb {
                    armed: armed2.clone(),
                    _payload: Box::new([i as u8; 32]),
                },
            );
        }
        let mut it = map2.into_iter();
        drop(it.next());
        armed2.store(true, Ordering::SeqCst);
        let res2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(it);
        }));
        assert!(res2.is_err());
    }

    #[test]
    fn miri_clone_with_stateful_hash_keeps_entries_findable() {
        use std::cell::Cell;

        #[derive(Clone)]
        struct StatefulHashKey {
            id: u32,
            salt: Cell<u64>,
        }
        impl PartialEq for StatefulHashKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for StatefulHashKey {}
        impl Hash for StatefulHashKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.salt.get().hash(state);
            }
        }

        let mut map = CompactHashMap::new();
        map.insert(
            StatefulHashKey {
                id: 1,
                salt: Cell::new(0x1111_2222_3333_4444),
            },
            10i32,
        );
        let (k_ref, _) = map.iter().next().unwrap();
        k_ref.salt.set(0x9999_8888_7777_6666);

        let cloned = map.clone();
        cloned.verify_invariants();
        let lookup_old = StatefulHashKey {
            id: 1,
            salt: Cell::new(0x1111_2222_3333_4444),
        };
        let lookup_new = StatefulHashKey {
            id: 1,
            salt: Cell::new(0x9999_8888_7777_6666),
        };
        assert_eq!(
            cloned.get(&lookup_old).or_else(|| cloned.get(&lookup_new)),
            Some(&10)
        );
    }

    #[test]
    fn miri_iter_mut_simultaneous_borrows_and_dropck() {
        use std::cell::Cell;

        struct BorrowedDrop<'a>(&'a Cell<usize>);
        impl Drop for BorrowedDrop<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drop_count = Cell::new(0usize);
        {
            let mut map = CompactHashMap::new();
            for i in 0..24usize {
                map.insert(format!("k_{i}"), (i, BorrowedDrop(&drop_count)));
            }
            let mut held: Vec<(&String, &mut (usize, BorrowedDrop<'_>))> = map.iter_mut().collect();
            for (k, v) in held.iter_mut().rev() {
                assert!(k.starts_with("k_"));
                v.0 += 100;
            }
            drop(held);

            let mut vals: Vec<&mut (usize, BorrowedDrop<'_>)> = map.values_mut().collect();
            for v in vals.iter_mut().rev() {
                v.0 += 1;
            }
            drop(vals);

            for i in 0..24usize {
                assert_eq!(map.get(&format!("k_{i}")).unwrap().0, i + 101);
            }
            map.verify_invariants();
        }
        assert_eq!(drop_count.get(), 24);
    }

    #[test]
    fn miri_entry_get_mut_replace_and_forget_drain() {
        let mut map = CompactHashMap::new();
        for i in 0..12i32 {
            match map.entry(format!("item_{i}")) {
                Entry::Vacant(v) => {
                    assert_eq!(v.key(), &format!("item_{i}"));
                    let r = v.insert(Box::new(i));
                    **r += 10;
                }
                Entry::Occupied(_) => unreachable!(),
            }
        }
        *map.get_mut("item_3").unwrap() = Box::new(333);
        match map.entry("item_3".to_string()) {
            Entry::Occupied(mut o) => {
                assert_eq!(**o.get(), 333);
                **o.get_mut() += 1;
                let prev = o.insert(Box::new(400));
                assert_eq!(*prev, 334);
                let val_ref = o.into_mut();
                **val_ref += 5;
            }
            Entry::Vacant(_) => unreachable!(),
        }
        assert_eq!(**map.get("item_3").unwrap(), 405);

        let (rk, rv) = match map.entry("item_5".to_string()) {
            Entry::Occupied(o) => o.remove_entry(),
            Entry::Vacant(_) => unreachable!(),
        };
        assert_eq!(rk, "item_5");
        assert_eq!(*rv, 15);

        let before_drain = map.len();
        let mut drain = map.drain();
        let first = drain.next().unwrap();
        drop(first);
        std::mem::forget(drain);
        assert_eq!(map.len(), before_drain - 1);
        map.verify_invariants();
        map.insert("after_forget".to_string(), Box::new(999));
        assert_eq!(map.len(), before_drain);
        assert_eq!(**map.get("after_forget").unwrap(), 999);
        map.verify_invariants();

        let mut set = CompactHashSet::new();
        assert!(set.replace(Box::new(10u32)).is_none());
        assert_eq!(set.replace(Box::new(10u32)).as_deref(), Some(&10u32));
        set.retain(|x| **x == 10);
        assert!(set.contains(&10u32));
    }

    #[test]
    fn miri_zst_and_overaligned() {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        #[repr(align(64))]
        struct Align64Zst;

        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        #[repr(align(128))]
        struct Align128Val(u64, Box<u64>);

        struct DropZst(Arc<AtomicUsize>);
        impl PartialEq for DropZst {
            fn eq(&self, _other: &Self) -> bool {
                true
            }
        }
        impl Eq for DropZst {}
        impl Hash for DropZst {
            fn hash<H: Hasher>(&self, state: &mut H) {
                0u8.hash(state);
            }
        }
        impl Drop for DropZst {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let zst_drops = Arc::new(AtomicUsize::new(0));
        {
            let mut m1 = CompactHashMap::new();
            m1.insert((), Box::new(42u32));
            assert_eq!(m1.get(&()).map(|b| **b), Some(42));
            *m1.get_mut(&()).unwrap() = Box::new(43);

            let mut m2 = CompactHashMap::new();
            m2.insert(DropZst(zst_drops.clone()), ());
            assert_eq!(m2.insert(DropZst(zst_drops.clone()), ()), Some(()));
            assert_eq!(zst_drops.load(Ordering::Relaxed), 1);

            let mut m3 = CompactHashMap::new();
            for i in 0..10u64 {
                m3.insert(Align64Zst, Align128Val(i, Box::new(i * 2)));
            }
            for (k, v) in m3.iter_mut() {
                assert_eq!((k as *const Align64Zst as usize) % 64, 0);
                assert_eq!((v as *const Align128Val as usize) % 128, 0);
                *v.1 += 1;
            }
            let cloned = m3.clone();
            assert_eq!(cloned.len(), 1);
            drop(m3.drain());
        }
        assert_eq!(zst_drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn miri_return_slot_drop_panic_no_leak() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct PanicDropKey {
            id: u32,
            arm: Rc<Cell<bool>>,
        }
        impl PartialEq for PanicDropKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicDropKey {}
        impl Hash for PanicDropKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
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
        let mut map = CompactHashMap::new();
        map.insert(
            PanicDropKey {
                id: 1,
                arm: arm.clone(),
            },
            Box::new(123i32),
        );
        arm.set(true);
        let r1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.remove(&PanicDropKey {
                id: 1,
                arm: Rc::new(Cell::new(false)),
            })
        }));
        assert!(r1.is_err());
        map.verify_invariants();

        map.insert(
            PanicDropKey {
                id: 2,
                arm: arm.clone(),
            },
            Box::new(456i32),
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
        map.verify_invariants();

        let mut map3 = CompactHashMap::new();
        map3.insert(
            PanicDropKey {
                id: 3,
                arm: arm.clone(),
            },
            Box::new(789i32),
        );
        let mut iv = map3.into_values();
        arm.set(true);
        let r3 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| iv.next()));
        assert!(r3.is_err());

        let mut map4 = CompactHashMap::new();
        map4.insert(Box::new(999i32), PanicDropVal(arm.clone()));
        let mut ik = map4.into_keys();
        arm.set(true);
        let r4 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ik.next()));
        assert!(r4.is_err());
    }

    #[test]
    fn miri_half_zst_overaligned_one_past_end_dyn_key_and_cell() {
        use std::cell::Cell;

        #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
        #[repr(align(64))]
        struct Align64Zst;

        // `EntryPair<u8, Align64Zst>` has size == 64, align == 64, and val_offset == 64 == slot_size.
        assert_eq!(size_of::<EntryPair<u8, Align64Zst>>(), 64);
        assert_eq!(std::mem::offset_of!(EntryPair<u8, Align64Zst>, val), 64);

        let k2 = (0u8..=255)
            .find(|k| ((hash_val(k) as usize) & 3) == 2)
            .expect("key hitting slot 2");
        let k3 = (0u8..=255)
            .find(|k| *k != k2 && ((hash_val(k) as usize) & 3) == 3)
            .expect("key hitting slot 3");

        let mut last_slot_map = CompactHashMap::<u8, Align64Zst>::with_capacity(3);
        assert_eq!(last_slot_map.raw.cap(), 4);
        last_slot_map.insert(k2, Align64Zst);
        last_slot_map.insert(k3, Align64Zst);
        assert_eq!(last_slot_map.find_slot(&k3), Some(3));
        assert!(last_slot_map.contains_key(&k3));
        assert!(last_slot_map.get(&k3).is_some());
        assert!(last_slot_map.get_mut(&k3).is_some());
        for (k, v) in last_slot_map.iter_mut() {
            assert!(*k == k2 || *k == k3);
            assert_eq!((v as *const Align64Zst as usize) % 64, 0);
        }
        assert_eq!(last_slot_map.remove_entry(&k3), Some((k3, Align64Zst)));
        last_slot_map.verify_invariants();

        // Unsized trait object fat-pointer lookup (`Borrow<dyn DynKey>`).
        trait DynKey {
            fn id(&self) -> u64;
        }
        impl PartialEq for dyn DynKey + '_ {
            fn eq(&self, other: &Self) -> bool {
                self.id() == other.id()
            }
        }
        impl Eq for dyn DynKey + '_ {}
        impl Hash for dyn DynKey + '_ {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id().hash(state);
            }
        }
        struct ConcreteDynKey(u64);
        impl DynKey for ConcreteDynKey {
            fn id(&self) -> u64 {
                self.0
            }
        }

        let mut dyn_map: CompactHashMap<Box<dyn DynKey>, Box<u64>> = CompactHashMap::new();
        for i in 0..8u64 {
            dyn_map.insert(Box::new(ConcreteDynKey(i)), Box::new(i * 10));
        }
        let q3: &dyn DynKey = &ConcreteDynKey(3);
        assert!(dyn_map.contains_key(q3));
        assert_eq!(**dyn_map.get(q3).unwrap(), 30);
        **dyn_map.get_mut(q3).unwrap() = 33;
        assert_eq!(*dyn_map.remove(q3).unwrap(), 33);
        dyn_map.verify_invariants();

        // Interior mutability (`Cell`) inside keys alongside simultaneous `IterMut` borrows.
        #[derive(Eq)]
        struct CellKey {
            id: u32,
            hits: Cell<u32>,
        }
        impl PartialEq for CellKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Hash for CellKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }
        let mut cell_map = CompactHashMap::new();
        for i in 0..12u32 {
            cell_map.insert(
                CellKey {
                    id: i,
                    hits: Cell::new(i),
                },
                Box::new(i * 100),
            );
        }
        let held: Vec<(&CellKey, &mut Box<u32>)> = cell_map.iter_mut().collect();
        for (k, v) in held.into_iter().rev() {
            k.hits.set(k.hits.get() + 1);
            **v += k.id;
        }
        for i in 0..12u32 {
            let probe = CellKey {
                id: i,
                hits: Cell::new(0),
            };
            let (k, v) = cell_map.get_key_value(&probe).unwrap();
            assert_eq!(k.hits.get(), i + 1);
            assert_eq!(**v, i * 101);
        }
    }

    #[test]
    fn tombstone_rehash_threshold_overflow_free_32bit_and_capacity() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        assert_send::<Iter<'static, u32, u32>>();
        assert_sync::<Iter<'static, u32, u32>>();
        assert_send::<IterMut<'static, u32, std::cell::Cell<u32>>>();
        assert_sync::<IterMut<'static, u32, u32>>();
        assert_send::<Drain<'static, u32, u32>>();
        assert_sync::<Drain<'static, u32, u32>>();
        assert_send::<Keys<'static, u32, u32>>();
        assert_sync::<Values<'static, u32, u32>>();
        assert_send::<ValuesMut<'static, u32, std::cell::Cell<u32>>>();
        assert_send::<SetIter<'static, u32>>();
        assert_sync::<SetDrain<'static, u32>>();

        let max32 = 1usize << 30;
        let max_load_32 = max_load(max32);
        assert!(should_rehash_in_place_with_max(0, 4, max32));
        assert!(should_rehash_in_place_with_max(2, 4, max32));
        assert!(!should_rehash_in_place_with_max(3, 4, max32));
        assert!(should_rehash_in_place_with_max(4, 8, max32));
        assert!(!should_rehash_in_place_with_max(5, 8, max32));
        // Previously saturated both sides to `u32::MAX` under 32-bit `saturating_mul`.
        assert!(should_rehash_in_place_with_max(536_870_912, max32, max32));
        assert!(should_rehash_in_place_with_max(671_088_639, max32, max32));
        assert!(should_rehash_in_place_with_max(671_088_640, max32, max32));
        assert!(should_rehash_in_place_with_max(
            max_load_32 - 1,
            max32,
            max32
        ));
        assert!(!should_rehash_in_place_with_max(max_load_32, max32, max32));

        let mut map = CompactHashMap::with_capacity(4);
        assert_eq!(map.raw.cap(), 8);
        for i in 0..7usize {
            map.insert(i, i);
        }
        assert_eq!(map.capacity(), 7);
        for i in 0..5usize {
            map.remove(&i);
        }
        assert_eq!(map.len(), 2);
        // `capacity()` preserves allocated `max_load(cap)` so `is_empty() && capacity() > 0` shrink checks work.
        assert_eq!(map.capacity(), 7);
        // Trigger `growth_left == 0` rehash while `len < 5/8 * cap`: must rehash in place at cap=8.
        map.insert(100, 100);
        assert_eq!(map.raw.cap(), 8);
        assert_eq!(map.capacity(), 7);
        map.verify_invariants();
        for i in [5usize, 6, 100] {
            map.remove(&i);
        }
        assert!(map.is_empty() && map.capacity() > 0);
        map.shrink_to_fit();
        assert_eq!(map.capacity(), 0);
        map.verify_invariants();
    }

    #[test]
    fn miri_tombstone_reserve_matches_insert_and_clone_preserves_order() {
        use std::cell::Cell;
        use std::rc::Rc;

        // 1. When tombstones exhaust `growth_left` at len >= 5/8 * cap (cap=8, len=5, growth_left=0),
        // `reserve(1)` and `insert` must both double to `cap = 16` with identical key order.
        let mut by_insert = CompactHashMap::with_capacity(7);
        let mut by_reserve = CompactHashMap::with_capacity(7);
        assert_eq!(by_insert.raw.cap(), 8);
        for i in 0..7usize {
            let k = format!("k_{i:02}");
            by_insert.insert(k.clone(), i);
            by_reserve.insert(k, i);
        }
        for i in 0..2usize {
            let k = format!("k_{i:02}");
            by_insert.remove(&k);
            by_reserve.remove(&k);
        }
        assert_eq!(by_insert.len(), 5);
        assert_eq!(by_insert.raw.growth_left, 0);

        by_insert.insert("new_child".to_string(), 99);
        by_reserve.reserve(1);
        assert_eq!(by_insert.raw.cap(), 16);
        assert_eq!(by_reserve.raw.cap(), 16);
        let insert_keys: Vec<String> = by_insert
            .keys()
            .filter(|k| k.as_str() != "new_child")
            .cloned()
            .collect();
        let reserve_keys: Vec<String> = by_reserve.keys().cloned().collect();
        assert_eq!(insert_keys, reserve_keys);

        // 2. Cloning a sparse tombstoned map must preserve exact iteration order and invariants.
        let mut sparse = CompactHashMap::with_capacity(14);
        assert_eq!(sparse.raw.cap(), 16);
        for i in 0..14usize {
            sparse.insert(format!("item_{i:02}"), Box::new(i));
        }
        for i in 0..10usize {
            sparse.remove(&format!("item_{i:02}"));
        }
        let cloned = sparse.clone();
        cloned.verify_invariants();
        assert_eq!(cloned.raw.cap(), sparse.raw.cap());
        assert_eq!(cloned.raw.growth_left, sparse.raw.growth_left);
        let orig_order: Vec<(&str, usize)> =
            sparse.iter().map(|(k, v)| (k.as_str(), **v)).collect();
        let clone_order: Vec<(&str, usize)> =
            cloned.iter().map(|(k, v)| (k.as_str(), **v)).collect();
        assert_eq!(orig_order, clone_order);
        for k in cloned.keys() {
            assert!(sparse.contains_key(k));
        }

        // 3. Panic in `K::clone` or `V::clone` mid-`clone` must drop cloned entries without leaking or
        // touching uninitialized tombstone/unvisited slots.
        struct PanicCloneKey {
            id: usize,
            panic_after: Rc<Cell<usize>>,
        }
        impl PartialEq for PanicCloneKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for PanicCloneKey {}
        impl Hash for PanicCloneKey {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }
        impl Clone for PanicCloneKey {
            fn clone(&self) -> Self {
                let left = self.panic_after.get();
                if left == 0 {
                    panic!("panic in K::clone");
                }
                self.panic_after.set(left - 1);
                Self {
                    id: self.id,
                    panic_after: self.panic_after.clone(),
                }
            }
        }

        let countdown = Rc::new(Cell::new(usize::MAX));
        let mut trap_map = CompactHashMap::new();
        for i in 0..8usize {
            trap_map.insert(
                PanicCloneKey {
                    id: i,
                    panic_after: countdown.clone(),
                },
                Box::new(i * 10),
            );
        }
        trap_map.remove(&PanicCloneKey {
            id: 2,
            panic_after: countdown.clone(),
        });
        trap_map.remove(&PanicCloneKey {
            id: 5,
            panic_after: countdown.clone(),
        });
        countdown.set(3);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| trap_map.clone()));
        assert!(res.is_err());
        trap_map.verify_invariants();
    }
}
