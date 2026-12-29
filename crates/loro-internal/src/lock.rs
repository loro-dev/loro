//! Lock-order-checked mutexes.
//!
//! This module provides a small utility to prevent deadlocks by enforcing a
//! strict, per-thread lock acquisition order across a set of related locks.
//!
//! Core ideas:
//! - Locks are created from a [`LoroLockGroup`]. Locks in the same group share
//!   a per-thread stack that tracks the last acquired lock kind.
//! - Each lock has an associated [`LockKind`]. A thread may only acquire locks
//!   in strictly increasing kind order (e.g. `Txn` → `OpLog` → `DocState` → `DiffCalculator`).
//! - Locks must be released in the reverse order they were acquired (LIFO).
//! - Violations are detected and reported with helpful panics that include the
//!   callsite (via `#[track_caller]`) and a backtrace on release-order errors.
//!
//! The actual locking is backed by [`crate::sync::Mutex`], which resolves to
//! `std::sync::Mutex` in normal builds and `loom::sync::Mutex` under loom. This
//! keeps the code testable with loom while maintaining the same API.
//!
//! The per-thread order tracking is debug-only; in release builds those fields
//! and helpers are compiled out.
#[cfg(debug_assertions)]
use crate::sync::ThreadLocal;
use crate::sync::{Condvar, Mutex, MutexGuard};
#[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
use std::backtrace::Backtrace;
use std::fmt::Debug;
#[cfg(debug_assertions)]
use std::fmt::Display;
use std::ops::{Deref, DerefMut};
#[cfg(debug_assertions)]
use std::panic::Location;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// A mutex that verifies lock acquisition and release order against a group-wide
/// strict ordering by [`LockKind`].
///
/// Create instances via [`LoroLockGroup::new_lock`]. Calling [`LoroMutex::lock`]
/// will panic if the current thread has already acquired a lock with a kind that
/// is greater than or equal to this lock’s kind, or if the underlying mutex was
/// poisoned by an earlier panic. Release order is also checked; dropping the
/// guard out of LIFO order results in a panic.
///
/// This type wraps [`crate::sync::Mutex`], so it remains compatible with loom-based
/// concurrency testing.
#[derive(Debug)]
pub struct LoroMutex<T> {
    lock: Mutex<T>,
    kind: u8,
    #[cfg(debug_assertions)]
    currently_locked_in_this_thread: Arc<ThreadLocal<Mutex<LockInfo>>>,
    /// Used only by the `Txn` lock. Stored inline so the writer check reads the
    /// same allocation (usually the same cache line) as the mutex itself.
    txn_gate: TxnGate,
    /// Held by a thread while it waits for a contended `Txn` lock, and only then. See
    /// [`Self::let_waiters_first`].
    turnstile: Mutex<()>,
    /// The [`crate::sync::thread_mark`] of the thread holding the `Txn` lock, or 0.
    /// Kept in release builds too, unlike the order tracking: code that runs under
    /// the lock, such as event and pre-commit callbacks, can call back into the doc,
    /// and must get an error rather than wait for itself. A plain std atomic like
    /// `TxnGate::active`: only the holder writes its own mark.
    holder: std::sync::atomic::AtomicUsize,
    /// Shared by the locks of a group, used by the `OpLog` and `DocState` locks.
    view: Arc<ViewGate>,
    /// The owning document's statistics flag, set on every acquisition. See
    /// [`crate::loro::DocStatsDirty`].
    stats_dirty: std::sync::OnceLock<Arc<crate::loro::DocStatsDirty>>,
}

/// Keeps other threads' transaction writers out while one thread runs a
/// compound operation (undo/redo) that releases and reacquires the
/// transaction lock. Ordinary writers only read `active` after taking the
/// mutex, so the common uncontended path costs one atomic load, not a lock.
#[derive(Debug)]
struct TxnGate {
    /// True exactly while some thread holds `exclusive`. A plain std atomic
    /// even under loom: it never blocks, and modelling it would add scheduling
    /// branches to every transaction lock in every loom test. The blocking
    /// parts (`exclusive`, `owner`) stay loom-aware.
    active: std::sync::atomic::AtomicBool,
    /// Held by the owner for the whole compound operation; other compound
    /// operations and waiting writers block on it.
    exclusive: Mutex<()>,
    /// The owning thread and its reentrancy depth.
    owner: Mutex<Option<(crate::sync::thread::ThreadId, usize)>>,
}

impl TxnGate {
    fn new() -> Self {
        Self {
            active: std::sync::atomic::AtomicBool::new(false),
            exclusive: Mutex::new(()),
            owner: Mutex::new(None),
        }
    }

    // The gate guards no data and `owner` is reset by `TxnExclusiveGuard::drop`
    // during unwinding, so a panic inside an undo must not poison later writers.
    fn owner(&self) -> MutexGuard<'_, Option<(crate::sync::thread::ThreadId, usize)>> {
        self.owner.lock_ignoring_poison()
    }

    fn wait_exclusive(&self) -> MutexGuard<'_, ()> {
        self.exclusive.lock_ignoring_poison()
    }

    pub(crate) fn is_owned_by_current_thread(&self) -> bool {
        let me = crate::sync::thread::current().id();
        matches!(*self.owner(), Some((owner, _)) if owner == me)
    }

    /// Whether a transaction writer on this thread must wait for another
    /// thread's compound operation.
    fn must_wait(&self) -> bool {
        self.active.load(Ordering::SeqCst) && !self.is_owned_by_current_thread()
    }
}

/// Keeps other threads from reading the document while one thread has temporarily checked its
/// state out at another version (`LoroDoc::hide_checkouts`). Such an operation releases the
/// `DocState` lock in between, and a reader would silently get the content of that version.
///
/// It is closed under the `OpLog` and `DocState` locks. So no other thread has one of them at
/// that point or gets one until it opens, and a waiting thread holds nothing that the owner
/// needs. The owner runs no user code, so it always ends.
#[derive(Debug, Default)]
pub(crate) struct ViewGate {
    /// The [`crate::sync::thread_mark`] of the thread that closed the gate, or 0. Written
    /// under both locks, so it is a plain std atomic like [`TxnGate::active`].
    owner: std::sync::atomic::AtomicUsize,
    /// Odd while the gate is closed.
    epoch: std::sync::atomic::AtomicUsize,
    /// Whether the document was detached when the gate closed.
    was_detached: std::sync::atomic::AtomicBool,
    state: Mutex<ViewState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct ViewState {
    is_closed: bool,
    /// Threads that found the gate closed and do not have their lock yet.
    waiting: usize,
}

impl ViewGate {
    fn must_wait(&self) -> bool {
        let owner = self.owner.load(Ordering::SeqCst);
        owner != 0 && owner != crate::sync::thread_mark()
    }

    pub(crate) fn is_owned_by_current_thread(&self) -> bool {
        self.owner.load(Ordering::SeqCst) == crate::sync::thread_mark()
    }

    /// The threads that wait until the gate opens get their lock before it closes again. Else
    /// one temporary checkout after the other could keep them waiting forever.
    pub(crate) fn let_waiters_first(&self) {
        let mut state = self.state.lock_ignoring_poison();
        while state.waiting > 0 && !state.is_closed {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Call it with the `OpLog` and `DocState` locks. `None` if this thread has closed it
    /// already.
    pub(crate) fn close(&self, is_detached: bool) -> Option<ClosedView<'_>> {
        if self.is_owned_by_current_thread() {
            return None;
        }
        self.state.lock_ignoring_poison().is_closed = true;
        self.was_detached.store(is_detached, Ordering::SeqCst);
        self.owner
            .store(crate::sync::thread_mark(), Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        Some(ClosedView(self))
    }

    #[cold]
    fn wait_until_open(&self) -> WaitingForView<'_> {
        let mut state = self.state.lock_ignoring_poison();
        state.waiting += 1;
        while state.is_closed {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        WaitingForView(self)
    }

    /// Read the document's detached flag. A temporary checkout sets it too, which other
    /// threads must not see.
    #[inline]
    pub(crate) fn read_detached(&self, flag: &crate::sync::AtomicBool) -> bool {
        loop {
            let epoch = self.epoch.load(Ordering::SeqCst);
            if epoch % 2 == 1 && self.must_wait() {
                return self.was_detached.load(Ordering::SeqCst);
            }
            let is_detached = flag.load(Ordering::SeqCst);
            if self.epoch.load(Ordering::SeqCst) == epoch {
                return is_detached;
            }
        }
    }
}

/// Opens the gate again. Drop it after the state and the detached flag are restored.
#[must_use]
pub(crate) struct ClosedView<'a>(&'a ViewGate);

impl Drop for ClosedView<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock_ignoring_poison();
        self.0.epoch.fetch_add(1, Ordering::SeqCst);
        self.0.owner.store(0, Ordering::SeqCst);
        state.is_closed = false;
        let has_waiting = state.waiting > 0;
        drop(state);
        if has_waiting {
            self.0.changed.notify_all();
        }
    }
}

/// Ends the wait in [`ViewGate::let_waiters_first`] once its thread has the lock.
struct WaitingForView<'a>(&'a ViewGate);

impl Drop for WaitingForView<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock_ignoring_poison();
        state.waiting -= 1;
        let is_last = state.waiting == 0;
        drop(state);
        if is_last {
            self.0.changed.notify_all();
        }
    }
}

/// Guard returned by [`LoroMutex::lock_exclusive`].
pub(crate) struct TxnExclusiveGuard<'a> {
    gate: &'a TxnGate,
    /// Only the outermost guard of a thread holds the gate.
    held: Option<MutexGuard<'a, ()>>,
}

impl Drop for TxnExclusiveGuard<'_> {
    fn drop(&mut self) {
        let mut owner = self.gate.owner();
        if let Some((_, depth)) = owner.as_mut() {
            *depth -= 1;
        }
        if self.held.is_some() {
            debug_assert!(matches!(*owner, Some((_, 0))));
            *owner = None;
            // Clear the flag before releasing the gate: waiting writers retry
            // after acquiring the gate and must then see it cleared.
            self.gate.active.store(false, Ordering::SeqCst);
        }
        drop(owner);
        self.held.take();
    }
}

/// Internal per-thread lock information used for diagnostics and order checks.
#[cfg(debug_assertions)]
#[derive(Debug, Copy, Clone, Default)]
struct LockInfo {
    kind: u8,
    caller_location: Option<&'static Location<'static>>,
}

#[cfg(debug_assertions)]
impl Display for LockInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.caller_location {
            Some(location) => write!(
                f,
                "LockInfo(kind: {}, location: {}:{}:{})",
                self.kind,
                location.file(),
                location.line(),
                location.column()
            ),
            None => write!(f, "LockInfo(kind: {}, location: None)", self.kind),
        }
    }
}

#[cfg(debug_assertions)]
struct LockOrderToken {
    this: LockInfo,
    last: LockInfo,
}

#[cfg(not(debug_assertions))]
struct LockOrderToken;

#[derive(Debug)]
/// A group that defines a shared locking order domain.
///
/// All [`LoroMutex`] created from the same group participate in a single,
/// per-thread lock-order stack. Locks from different groups are independent and
/// do not affect each other’s ordering checks.
///
/// Use [`LoroLockGroup::new_lock`] to create locks of specific [`LockKind`].
pub struct LoroLockGroup {
    #[cfg(debug_assertions)]
    g: Arc<ThreadLocal<Mutex<LockInfo>>>,
    view: Arc<ViewGate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Logical lock kinds that define the allowed acquisition order.
///
/// Kinds with smaller numeric values must be acquired before larger ones, and
/// they must be released in reverse order. The specific variants reflect the
/// high-level components in the system; extend this enum carefully to preserve
/// a consistent global ordering.
pub enum LockKind {
    None = 0,
    Txn = 1,
    OpLog = 2,
    DocState = 3,
    DiffCalculator = 4,
}

impl LoroLockGroup {
    /// Create a new lock group.
    ///
    /// Cloning the returned group is cheap. All locks created from clones of
    /// the same group still share the same ordering domain.
    pub fn new() -> Self {
        LoroLockGroup {
            #[cfg(debug_assertions)]
            g: Arc::new(ThreadLocal::new()),
            view: Default::default(),
        }
    }

    /// Create a new lock associated with this group and [`LockKind`].
    ///
    /// The created lock participates in this group’s order checks.
    pub fn new_lock<T>(&self, value: T, kind: LockKind) -> LoroMutex<T> {
        LoroMutex {
            lock: Mutex::new(value),
            #[cfg(debug_assertions)]
            currently_locked_in_this_thread: self.g.clone(),
            kind: kind as u8,
            txn_gate: TxnGate::new(),
            turnstile: Mutex::new(()),
            view: self.view.clone(),
            holder: std::sync::atomic::AtomicUsize::new(0),
            stats_dirty: std::sync::OnceLock::new(),
        }
    }
}

impl Default for LoroLockGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LoroMutex<T> {
    /// Ties this lock to a document's statistics flag: every later `lock` or
    /// `try_lock` marks the document's cached memory statistics stale, because
    /// what this lock protects may change while it is held.
    pub(crate) fn set_stats_dirty(&self, dirty: Arc<crate::loro::DocStatsDirty>) {
        let _ = self.stats_dirty.set(dirty);
    }

    #[inline]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.lock.is_poisoned()
    }

    #[inline]
    fn mark_stats_dirty(&self) {
        if let Some(dirty) = self.stats_dirty.get() {
            dirty.mark();
        }
    }

    /// Keep other threads' document writers out across a compound operation
    /// that releases and reacquires the transaction lock. The owning thread
    /// (including nested calls) keeps using the normal transaction lock.
    ///
    /// Must be called before the owner first takes the transaction lock in the
    /// operation, so every other writer either finishes before that point or
    /// observes `active` after acquiring the transaction mutex.
    pub(crate) fn lock_exclusive(&self) -> TxnExclusiveGuard<'_> {
        debug_assert_eq!(self.kind, LockKind::Txn as u8);
        let gate = &self.txn_gate;
        let me = crate::sync::thread::current().id();
        {
            let mut owner = gate.owner();
            if let Some((id, depth)) = owner.as_mut() {
                if *id == me {
                    *depth += 1;
                    return TxnExclusiveGuard { gate, held: None };
                }
            }
        }
        let held = gate.wait_exclusive();
        *gate.owner() = Some((me, 1));
        gate.active.store(true, Ordering::SeqCst);
        TxnExclusiveGuard {
            gate,
            held: Some(held),
        }
    }

    /// Whether this thread runs a compound operation, see [`Self::lock_exclusive`].
    pub(crate) fn is_exclusive_to_current_thread(&self) -> bool {
        self.txn_gate.active.load(Ordering::SeqCst) && self.txn_gate.is_owned_by_current_thread()
    }

    /// Acquire the underlying mutex. Transaction writers wait while another
    /// thread runs a compound operation (see [`Self::lock_exclusive`]).
    #[inline]
    fn acquire(&self) -> MutexGuard<'_, T> {
        // Only a contended `Txn` lock pays for the check. Debug builds also find it
        // in `begin_order_check`.
        let guard = match self.lock.try_lock() {
            Some(guard) => guard,
            None => {
                if self.kind == LockKind::Txn as u8 && self.is_held_by_current_thread() {
                    panic!(
                        "This document is in the middle of a commit, import or export on \
                         this thread, so the call would wait for itself. A pre-commit \
                         callback must not edit, commit, export or check out its document."
                    );
                }
                let _turn = (self.kind == LockKind::Txn as u8)
                    .then(|| self.turnstile.lock_ignoring_poison());
                self.lock.lock_with_kind("LoroMutex")
            }
        };
        if self.kind != LockKind::Txn as u8 {
            if self.is_hidden() {
                return self.acquire_after_view(guard);
            }
            return guard;
        }
        if !self.txn_gate.must_wait() {
            return guard;
        }
        self.acquire_after_exclusive(guard)
    }

    /// Whether another thread hides what this lock protects.
    #[inline]
    fn is_hidden(&self) -> bool {
        (self.kind == LockKind::OpLog as u8 || self.kind == LockKind::DocState as u8)
            && self.view.must_wait()
    }

    /// Checking after taking the mutex is enough: the gate is closed under it.
    #[cold]
    fn acquire_after_view<'a>(&'a self, mut guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        while self.is_hidden() {
            drop(guard);
            let waiting = self.view.wait_until_open();
            guard = self.lock.lock_with_kind("LoroMutex");
            drop(waiting);
        }
        guard
    }

    pub(crate) fn view(&self) -> &ViewGate {
        &self.view
    }

    /// Let a thread that already waits for the `Txn` lock have it first. For operations that
    /// hold the lock for long. The mutex is not fair: a thread that runs them one after the
    /// other takes the lock back before a waiting thread wakes up, for seconds on end.
    ///
    /// Waits for nothing that locking would not wait for: a thread in the turnstile only waits
    /// for the lock itself.
    pub(crate) fn let_waiters_first(&self) {
        // The holder would wait for a thread that waits for it. Locking again reports that.
        if !self.is_held_by_current_thread() {
            drop(self.turnstile.lock_ignoring_poison());
        }
    }

    /// Slow path: another thread owns the compound operation. Checking only
    /// after taking the mutex is enough: the owner sets `active` before its
    /// first transaction lock, so a writer either finishes before that point
    /// or sees the flag here.
    #[cold]
    fn acquire_after_exclusive<'a>(&'a self, mut guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        while self.txn_gate.must_wait() {
            drop(guard);
            drop(self.txn_gate.wait_exclusive());
            guard = self.lock.lock_with_kind("LoroMutex");
        }
        guard
    }

    #[cfg(debug_assertions)]
    #[track_caller]
    fn begin_order_check(&self, panic_on_violation: bool) -> Option<LockOrderToken> {
        let this = LockInfo {
            kind: self.kind,
            caller_location: Some(Location::caller()),
        };
        let last = *self.currently_locked_in_this_thread.get_or_default().lock();
        if last.kind >= self.kind {
            if panic_on_violation {
                panic!(
                    "Locking order violation. Current lock: {}, New lock: {}",
                    last, this
                );
            }
            return None;
        }
        Some(LockOrderToken { this, last })
    }

    #[cfg(not(debug_assertions))]
    #[inline]
    fn begin_order_check(&self, _panic_on_violation: bool) -> Option<LockOrderToken> {
        Some(LockOrderToken)
    }

    #[inline]
    fn finish_lock<'a>(
        &'a self,
        guard: MutexGuard<'a, T>,
        order: LockOrderToken,
    ) -> LoroMutexGuard<'a, T> {
        self.mark_holder();
        #[cfg(debug_assertions)]
        {
            *self.currently_locked_in_this_thread.get_or_default().lock() = order.this;
        }
        LoroMutexGuard {
            guard,
            _inner: LoroMutexGuardInner { inner: self, order },
        }
    }

    #[track_caller]
    /// Acquire the lock, enforcing strict increasing [`LockKind`] order.
    ///
    /// Returns a guard that unlocks when dropped and verifies that it is being
    /// released in the reverse acquisition order (LIFO). The callsite is
    /// recorded to improve panic diagnostics.
    ///
    /// Panics:
    /// - If the underlying mutex was poisoned by an earlier panic.
    /// - If the current thread already holds a lock with kind `>= self.kind`.
    /// - If the guard is later dropped out of acquisition order.
    pub fn lock(&self) -> LoroMutexGuard<'_, T> {
        // Lock-order tracking is a debug-only deadlock-prevention aid. In release
        // builds it is compiled out entirely: per-op locking is on the hot path
        // (each local op takes the OpLog + DocState locks) and the per-thread
        // bookkeeping (a ThreadLocal lookup plus an inner mutex acquired several
        // times per lock/unlock) was measured at ~30% of B4 local-edit time.
        let order = self.begin_order_check(true).unwrap();
        let guard = self.acquire();
        let guard = self.finish_lock(guard, order);
        self.mark_stats_dirty();
        guard
    }

    #[track_caller]
    /// Attempts to acquire the lock without blocking or panicking on lock-order conflicts.
    pub(crate) fn try_lock(&self) -> Option<LoroMutexGuard<'_, T>> {
        let guard = self.try_lock_unmarked()?;
        self.mark_stats_dirty();
        Some(guard)
    }

    #[track_caller]
    /// [`Self::try_lock`] without marking the document's statistics stale. Only for
    /// code that reads the statistics themselves (`refresh_cached_doc_bytes_for_inner`).
    pub(crate) fn try_lock_unmarked(&self) -> Option<LoroMutexGuard<'_, T>> {
        if self.kind == LockKind::Txn as u8
            && (self.is_held_by_current_thread() || self.txn_gate.must_wait())
        {
            return None;
        }
        let order = self.begin_order_check(false)?;
        let guard = self.lock.try_lock()?;
        if (self.kind == LockKind::Txn as u8 && self.txn_gate.must_wait()) || self.is_hidden() {
            drop(guard);
            return None;
        }
        Some(self.finish_lock(guard, order))
    }

    fn mark_holder(&self) {
        if self.kind == LockKind::Txn as u8 {
            self.holder
                .store(crate::sync::thread_mark(), Ordering::SeqCst);
        }
    }

    /// Clear the mark if it is still this thread's. The mutex may already be released
    /// and taken by another thread, whose mark must stay.
    fn unmark_holder(&self) {
        if self.kind == LockKind::Txn as u8 {
            let _ = self.holder.compare_exchange(
                crate::sync::thread_mark(),
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }

    /// Whether this thread holds the `Txn` lock, in release builds too. Waiting for
    /// it on this thread would never end.
    pub(crate) fn is_held_by_current_thread(&self) -> bool {
        debug_assert_eq!(self.kind, LockKind::Txn as u8);
        self.holder.load(Ordering::SeqCst) == crate::sync::thread_mark()
    }

    /// Returns whether the mutex appears locked at this instant.
    ///
    /// This is implemented via `try_lock().is_err()` and is intended only for
    /// diagnostics. It is race-prone and should not be used to implement logic
    /// that depends on the lock state.
    pub fn is_locked(&self) -> bool {
        self.lock.is_locked()
    }

    /// Returns whether acquiring this lock would satisfy the current thread's
    /// lock-order constraints.
    ///
    /// This only checks the order tracker for the current thread. It does not
    /// guarantee that acquiring the underlying mutex will be non-blocking.
    pub(crate) fn can_lock_in_this_thread(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            let v = self.currently_locked_in_this_thread.get_or_default();
            let last = *v.lock();
            last.kind < self.kind
        }
        // Without lock-order tracking (release) we cannot tell whether acquiring
        // this lock would be reentrant/out-of-order, so we conservatively report
        // "no" and let callers use their lock-free fallback (e.g. the cached
        // `visible_op_count`, which is kept exact incrementally).
        #[cfg(not(debug_assertions))]
        {
            false
        }
    }
}

/// Guard returned by [`LoroMutex::lock`].
///
/// Dereferences to the protected data and enforces release-order checks on drop.
/// In most cases, you should keep using this guard type so order tracking remains
/// intact for the duration of the critical section.
pub struct LoroMutexGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    _inner: LoroMutexGuardInner<'a, T>,
}

/// RAII helper that updates the per-thread lock info on drop.
///
/// This is an implementation detail of [`LoroMutexGuard`]. The order-tracking
/// fields exist only in debug builds; in release the inner is a thin wrapper.
struct LoroMutexGuardInner<'a, T> {
    inner: &'a LoroMutex<T>,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    order: LockOrderToken,
}

impl<T> Deref for LoroMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for LoroMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T: Debug> std::fmt::Debug for LoroMutexGuard<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoroMutex")
            .field("data", &self.guard)
            .finish()
    }
}

impl<T> Drop for LoroMutexGuardInner<'_, T> {
    fn drop(&mut self) {
        self.inner.unmark_holder();
        #[cfg(debug_assertions)]
        {
            let cur = self.inner.currently_locked_in_this_thread.get_or_default();
            let current_lock_info = *cur.lock();
            if current_lock_info.kind != self.order.this.kind {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let bt = Backtrace::capture();
                    eprintln!("Locking release order violation callstack:\n{}", bt);
                }
                panic!(
                    "Locking release order violation. self.this: {}, self.last: {}, current: {}",
                    self.order.this, self.order.last, current_lock_info
                );
            }

            *cur.lock() = self.order.last;
        }
    }
}

// These tests exercise the lock-order instrumentation, which is only compiled
// in debug builds. Skip them under `cargo test --release`.
#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "Locking order violation")]
    fn test_locking_order_violation_shows_caller() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::DocState);
        let mutex2 = group.new_lock(2, LockKind::Txn);

        let _guard1 = mutex1.lock(); // Lock higher priority first
        let _guard2 = mutex2.lock(); // This should panic with caller info
    }

    #[test]
    fn test_locking_order_when_dropped_in_order() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::Txn);
        let mutex2 = group.new_lock(2, LockKind::OpLog);
        let mutex3 = group.new_lock(3, LockKind::DocState);
        let _guard1 = mutex1.lock();
        drop(_guard1);
        let _guard2 = mutex2.lock();
        drop(_guard2);
        let _guard3 = mutex3.lock();
    }

    #[test]
    #[should_panic]
    fn test_locking_order_when_not_dropped_in_reverse_order() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::Txn);
        let mutex2 = group.new_lock(2, LockKind::OpLog);
        let _guard1 = mutex1.lock();
        let _guard2 = mutex2.lock();
        drop(_guard1);
        drop(_guard2);
    }

    #[test]
    fn test_dropping_should_restore_last_lock_info_0() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::Txn);
        let mutex2 = group.new_lock(2, LockKind::OpLog);
        let mutex3 = group.new_lock(3, LockKind::DocState);
        let _guard1 = mutex1.lock();
        let _guard3 = mutex3.lock();
        drop(_guard3);
        let _guard2 = mutex2.lock();
        drop(_guard2);
    }

    #[test]
    #[should_panic]
    fn test_dropping_should_restore_last_lock_info_1() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::Txn);
        let mutex2 = group.new_lock(2, LockKind::OpLog);
        let mutex3 = group.new_lock(3, LockKind::DocState);
        let _guard2 = mutex2.lock();
        let _guard3 = mutex3.lock();
        drop(_guard3);
        let _guard1 = mutex1.lock();
    }

    #[test]
    fn test_nested_locking_same_kind() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::Txn);
        let mutex2 = group.new_lock(2, LockKind::Txn);

        let guard1 = mutex1.lock();
        // Locking same kind should work (cur >= self.kind, so this would fail)
        // Actually, let's test this properly - same kind should fail
        drop(guard1);

        let _guard2 = mutex2.lock(); // This should work when guard1 is dropped
    }

    #[test]
    fn test_lock_kind_enum_values() {
        assert_eq!(LockKind::None as u8, 0);
        assert_eq!(LockKind::Txn as u8, 1);
        assert_eq!(LockKind::OpLog as u8, 2);
        assert_eq!(LockKind::DocState as u8, 3);
        assert_eq!(LockKind::DiffCalculator as u8, 4);
    }

    #[test]
    fn test_is_locked_functionality() {
        let group = LoroLockGroup::new();
        let mutex = group.new_lock(42, LockKind::Txn);

        assert!(!mutex.is_locked());

        let _guard = mutex.lock();
        assert!(mutex.is_locked());
    }

    // Helper function to test that panic messages contain caller info
    #[test]
    #[should_panic(expected = "Locking order violation")]
    fn test_panic_message_contains_location_info() {
        let group = LoroLockGroup::new();
        let mutex1 = group.new_lock(1, LockKind::DocState);
        let mutex2 = group.new_lock(2, LockKind::Txn);

        let _guard1 = mutex1.lock();

        // This line should be reported in the panic message
        let _guard2 = mutex2.lock();
    }

    #[test]
    #[should_panic(expected = "poisoned LoroMutex")]
    fn test_poisoned_lock_panics_after_unwind() {
        let group = LoroLockGroup::new();
        let mutex = group.new_lock(42, LockKind::Txn);

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock();
            panic!("poison the lock");
        }));

        let _ = mutex.lock();
    }
}

#[cfg(all(test, not(loom)))]
mod txn_gate_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn owner_thread_nests_and_writes_without_blocking() {
        let group = LoroLockGroup::new();
        let txn = group.new_lock(0, LockKind::Txn);
        let outer = txn.lock_exclusive();
        {
            let _inner = txn.lock_exclusive();
            *txn.lock() += 1;
        }
        // The nested guard must not release the gate.
        assert!(txn.txn_gate.active.load(Ordering::SeqCst));
        *txn.lock() += 1;
        drop(outer);
        assert!(!txn.txn_gate.active.load(Ordering::SeqCst));
        assert_eq!(*txn.lock(), 2);
    }

    #[test]
    fn other_writers_wait_for_the_compound_operation() {
        let group = LoroLockGroup::new();
        let txn = Arc::new(group.new_lock(Vec::new(), LockKind::Txn));
        let exclusive = txn.lock_exclusive();
        txn.lock().push("owner-1");
        let (done, finished) = mpsc::channel();
        let writer = {
            let txn = txn.clone();
            std::thread::spawn(move || {
                txn.lock().push("writer");
                done.send(()).unwrap();
            })
        };
        // The writer cannot run between the owner's two transaction sections.
        assert!(finished.recv_timeout(Duration::from_millis(100)).is_err());
        txn.lock().push("owner-2");
        drop(exclusive);
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        writer.join().unwrap();
        assert_eq!(*txn.lock(), vec!["owner-1", "owner-2", "writer"]);
    }

    #[test]
    fn a_panic_inside_the_compound_operation_does_not_block_later_writers() {
        let group = LoroLockGroup::new();
        let txn = Arc::new(group.new_lock(0, LockKind::Txn));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _exclusive = txn.lock_exclusive();
            panic!("undo failed");
        }));
        assert!(result.is_err());
        assert!(!txn.txn_gate.active.load(Ordering::SeqCst));
        let other = {
            let txn = txn.clone();
            std::thread::spawn(move || {
                *txn.lock() += 1;
                drop(txn.lock_exclusive());
            })
        };
        other.join().unwrap();
        drop(txn.lock_exclusive());
        assert_eq!(*txn.lock(), 1);
    }
}
