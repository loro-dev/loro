#![allow(dead_code)]
#![forbid(unsafe_code)]

use std::{
    cell::Cell,
    cmp::Ordering,
    hash::{Hash, Hasher},
    panic::{catch_unwind, AssertUnwindSafe},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
        Arc,
    },
};

#[track_caller]
pub fn assert_panics<R>(f: impl FnOnce() -> R) {
    assert!(catch_unwind(AssertUnwindSafe(f)).is_err(), "expected panic");
}

pub fn assert_send<T: Send>() {}
pub fn assert_sync<T: Sync>() {}

#[derive(Clone, Default)]
pub struct DropTracker(Arc<AtomicUsize>);

impl DropTracker {
    pub fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    pub fn count(&self) -> usize {
        self.0.load(AtomicOrdering::Relaxed)
    }

    pub fn counter<T>(&self, value: T) -> DropCounter<T> {
        DropCounter {
            tracker: self.clone(),
            value,
        }
    }

    pub fn item(&self, key: i32, seq: usize, val: i32) -> DropItem {
        DropItem {
            key,
            seq,
            val: Box::new(val),
            tracker: self.clone(),
        }
    }
}

#[derive(Clone)]
pub struct DropCounter<T = ()> {
    tracker: DropTracker,
    pub value: T,
}

impl<T: PartialEq> PartialEq for DropCounter<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Eq> Eq for DropCounter<T> {}

impl<T: Hash> Hash for DropCounter<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl<T: PartialOrd> PartialOrd for DropCounter<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.value.partial_cmp(&other.value)
    }
}

impl<T: Ord> Ord for DropCounter<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.value.cmp(&other.value)
    }
}

impl<T> Drop for DropCounter<T> {
    fn drop(&mut self) {
        self.tracker.0.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

#[derive(Clone)]
pub struct DropItem {
    pub key: i32,
    pub seq: usize,
    pub val: Box<i32>,
    tracker: DropTracker,
}

impl PartialEq for DropItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.seq == other.seq && self.val == other.val
    }
}

impl Eq for DropItem {}

impl Ord for DropItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl PartialOrd for DropItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Drop for DropItem {
    fn drop(&mut self) {
        self.tracker.0.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

pub struct BorrowedDrop<'a>(pub &'a Cell<usize>);

impl Drop for BorrowedDrop<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[derive(Clone, Default)]
pub struct PanicArm(Arc<AtomicBool>);

impl PanicArm {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn arm(&self) {
        self.0.store(true, AtomicOrdering::SeqCst);
    }

    pub fn drop_box<const N: usize>(&self, fill: u8) -> OncePanicDrop<N> {
        OncePanicDrop {
            armed: self.0.clone(),
            _payload: Box::new([fill; N]),
        }
    }
}

pub struct OncePanicDrop<const N: usize> {
    armed: Arc<AtomicBool>,
    _payload: Box<[u8; N]>,
}

impl<const N: usize> Drop for OncePanicDrop<N> {
    fn drop(&mut self) {
        if self
            .armed
            .compare_exchange(true, false, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_ok()
        {
            panic!("panic inside OncePanicDrop::drop");
        }
    }
}

#[derive(Clone, Default)]
pub struct PanicFlag(Rc<Cell<bool>>);

impl PanicFlag {
    pub fn new() -> Self {
        Self(Rc::new(Cell::new(false)))
    }

    pub fn arm(&self) {
        self.0.set(true);
    }

    pub fn key(&self, id: i32) -> PanicDropKey {
        PanicDropKey {
            id,
            arm: self.0.clone(),
        }
    }

    pub fn val(&self) -> PanicDropVal {
        PanicDropVal(self.0.clone())
    }
}

pub struct PanicDropKey {
    pub id: i32,
    arm: Rc<Cell<bool>>,
}

impl PanicDropKey {
    pub fn inert(id: i32) -> Self {
        Self {
            id,
            arm: Rc::new(Cell::new(false)),
        }
    }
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

pub struct PanicDropVal(Rc<Cell<bool>>);

impl Drop for PanicDropVal {
    fn drop(&mut self) {
        if self.0.replace(false) {
            panic!("panic in PanicDropVal::drop");
        }
    }
}

#[derive(Clone)]
pub struct PanicCountdown(Rc<Cell<usize>>);

impl PanicCountdown {
    pub fn new(initial: usize) -> Self {
        Self(Rc::new(Cell::new(initial)))
    }

    pub fn set(&self, remaining: usize) {
        self.0.set(remaining);
    }

    pub fn key(&self, id: usize) -> PanicCloneKey {
        PanicCloneKey {
            id,
            panic_after: self.0.clone(),
        }
    }
}

pub struct PanicCloneKey {
    pub id: usize,
    panic_after: Rc<Cell<usize>>,
}

impl PartialEq for PanicCloneKey {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for PanicCloneKey {}

impl PartialOrd for PanicCloneKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PanicCloneKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(&other.id)
    }
}

impl Hash for PanicCloneKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl Clone for PanicCloneKey {
    fn clone(&self) -> Self {
        let left = self.panic_after.get();
        if left == 0 {
            panic!("panic in PanicCloneKey::clone");
        }
        self.panic_after.set(left - 1);
        Self {
            id: self.id,
            panic_after: self.panic_after.clone(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(align(64))]
pub struct Align64Zst;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(align(128))]
pub struct Align128Val<T = u64>(pub T, pub Box<T>);

pub type Align128 = Align128Val<i32>;
