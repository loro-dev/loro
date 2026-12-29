//! The order in which a document's events are delivered.
//!
//! A commit releases the document's locks before its event is delivered, because the
//! callbacks may use the document. With several threads, events could then arrive in another
//! order than the changes were applied, which breaks a subscriber that applies deltas and
//! the positions in an undo manager's stacks. So each event takes a [`Turn`] in two orders
//! while the state lock is still held:
//!
//! - [`UndoOrder`], for the undo managers. Updating their stacks runs no user code, so a
//!   thread waits for the turns before its own: the stacks are up to date when a commit
//!   returns. Between taking a turn and delivering it, a thread must not wait for the
//!   transaction lock and must not run user code, or this wait could deadlock.
//! - [`PublicOrder`], for the public subscribers. They can do anything, so nobody waits for
//!   them. A thread that is not next leaves its event for the thread that is, with the
//!   subscribers of that moment: whoever subscribes later already sees the change.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::event::DocDiff;
use crate::subscription::Recipients;
use crate::sync::{thread_mark, Condvar, Mutex, MutexGuard};

pub(crate) trait Order {
    /// Remove a turn that is over or that nobody will deliver.
    fn end(&self, id: u64);
}

/// A place in an order. Dropping it ends it, so that later events do not wait for it.
/// A clone has no place.
#[derive(Debug)]
pub(crate) struct Turn<O: Order>(Option<(Arc<O>, u64)>);

impl<O: Order> Turn<O> {
    pub(crate) fn take(&mut self) -> Self {
        Self(self.0.take())
    }

    pub(crate) fn id(&self) -> Option<u64> {
        self.0.as_ref().map(|(_, id)| *id)
    }
}

impl<O: Order> Default for Turn<O> {
    fn default() -> Self {
        Self(None)
    }
}

impl<O: Order> Clone for Turn<O> {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl<O: Order> Drop for Turn<O> {
    fn drop(&mut self) {
        if let Some((order, id)) = self.0.take() {
            order.end(id);
        }
    }
}

/// Turns mostly end in order.
fn remove_turn<T>(open: &mut VecDeque<(u64, T)>, id: u64) {
    if open.front().is_some_and(|(front, _)| *front == id) {
        open.pop_front();
    } else {
        open.retain(|(open, _)| *open != id);
    }
}

#[derive(Debug, Default)]
pub(crate) struct UndoOrder {
    state: Mutex<UndoTurns>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct UndoTurns {
    next: u64,
    /// The open turns with their threads.
    open: VecDeque<(u64, usize)>,
    /// A wake-up costs a system call, so it is only done if a thread waits.
    waiting: usize,
}

impl UndoOrder {
    /// Call it under the state lock.
    pub(crate) fn assign(self: &Arc<Self>) -> Turn<Self> {
        let mut state = self.state.lock();
        let id = state.next;
        state.next += 1;
        state.open.push_back((id, thread_mark()));
        Turn(Some((self.clone(), id)))
    }

    /// Run `f` when all turns before `turn` are over. Without a turn the managers already
    /// have the event, or there were none.
    pub(crate) fn deliver(&self, turn: Turn<Self>, f: impl FnOnce()) {
        if turn.id().is_none() {
            return;
        }
        self.wait_until(|front, thread| Some(front) == turn.id() || thread == thread_mark());
        f();
    }

    /// Return once the managers have every change that other threads applied.
    pub(crate) fn settle(&self) {
        self.wait_until(|_, thread| thread == thread_mark());
    }

    pub(crate) fn is_settled(&self) -> bool {
        let state = self.state.lock();
        state.open.front().is_none_or(|(_, t)| *t == thread_mark())
    }

    fn wait_until(&self, is_ready: impl Fn(u64, usize) -> bool) {
        let mut state = self.state.lock();
        while state
            .open
            .front()
            .is_some_and(|(id, thread)| !is_ready(*id, *thread))
        {
            state.waiting += 1;
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            state.waiting -= 1;
        }
    }
}

impl Order for UndoOrder {
    fn end(&self, id: u64) {
        let mut state = self.state.lock();
        remove_turn(&mut state.open, id);
        let has_waiting = state.waiting > 0;
        drop(state);
        if has_waiting {
            self.changed.notify_all();
        }
    }
}

/// With more events than this left for one thread, the threads that add to them slow down
/// and take over the delivery.
const MAX_LEFT: usize = 16;
/// They slow down by at most this per event: the callback may need a lock they hold. While
/// one callback runs, each pause in vain halves the next one.
const MAX_PAUSE: Duration = Duration::from_millis(100);
const MIN_PAUSE: Duration = Duration::from_millis(5);

#[derive(Default)]
pub(crate) struct PublicOrder {
    state: Mutex<PublicTurns>,
    changed: Condvar,
}

type Left = Box<(DocDiff, Recipients)>;

#[derive(Default)]
struct PublicTurns {
    next: u64,
    /// The open turns, each with its event once its thread has left it for another one.
    open: VecDeque<(u64, Option<Left>)>,
    left: usize,
    is_delivering: bool,
    /// Threads that slow down. They can take over.
    paused: usize,
    /// The pauses in vain since the last delivery ended. The callback may need a lock which
    /// a pausing thread holds, but it may also just be slow.
    vain_pauses: u32,
}

impl PublicTurns {
    fn is_next(&self, id: u64) -> bool {
        !self.is_delivering && self.open.front().is_some_and(|(front, _)| *front == id)
    }

    /// Start the front turn if its event was left for another thread.
    fn start_left(&mut self) -> Option<(u64, Left)> {
        if self.is_delivering {
            return None;
        }
        let (id, event) = self.open.front_mut()?;
        let event = event.take()?;
        let id = *id;
        self.left -= 1;
        self.is_delivering = true;
        Some((id, event))
    }
}

impl std::fmt::Debug for PublicOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicOrder").finish_non_exhaustive()
    }
}

impl PublicOrder {
    /// Call it under the state lock.
    pub(crate) fn assign(self: &Arc<Self>) -> Turn<Self> {
        let mut state = self.state.lock();
        let id = state.next;
        state.next += 1;
        state.open.push_back((id, None));
        Turn(Some((self.clone(), id)))
    }

    /// Deliver `event` with `f` if it is next, and then the events left for this thread.
    /// Otherwise leave it for its `recipients`. `f` must not panic.
    pub(crate) fn deliver(
        &self,
        mut event: DocDiff,
        recipients: &dyn Fn(&DocDiff) -> Recipients,
        f: &mut dyn FnMut(DocDiff, Option<Recipients>),
    ) {
        let mut turn = event.public_turn.take();
        let Some(id) = turn.id() else {
            f(event, None);
            return;
        };
        let mut state = self.state.lock();
        let mut found = None;
        if !state.is_next(id) {
            drop(state);
            // It takes other locks. If it panics, dropping `turn` ends the turn.
            let recipients = recipients(&event);
            state = self.state.lock();
            if !state.is_next(id) {
                turn.0 = None;
                if let Some((_, left)) = state.open.iter_mut().find(|(open, _)| *open == id) {
                    *left = Some(Box::new((event, recipients)));
                    state.left += 1;
                }
                let state = self.pause(state);
                self.deliver_left(state, f);
                return;
            }
            found = Some(recipients);
        }
        turn.0 = None;
        state.is_delivering = true;
        drop(state);
        f(event, found);
        let state = self.finish(id);
        if state.paused == 0 {
            self.deliver_left(state, f);
        }
    }

    /// Wait a little if too many events are left.
    fn pause<'a>(&'a self, mut state: MutexGuard<'a, PublicTurns>) -> MutexGuard<'a, PublicTurns> {
        if state.left <= MAX_LEFT {
            return state;
        }
        let vain_pauses = state.vain_pauses;
        // More threads must not add more events, so each of them pauses longer.
        let pause = (MAX_PAUSE / (1 << vain_pauses.min(10))).max(MIN_PAUSE);
        let pause = (pause * (state.paused as u32 + 1)).min(MAX_PAUSE);
        let end = Instant::now() + pause;
        state.paused += 1;
        while state.left > MAX_LEFT && state.is_delivering {
            let Some(rest) = end.checked_duration_since(Instant::now()) else {
                // Threads that paused at the same time count once.
                if state.vain_pauses == vain_pauses {
                    state.vain_pauses += 1;
                }
                break;
            };
            state = match self.changed.wait_timeout(state, rest) {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        state.paused -= 1;
        state
    }

    fn deliver_left<'a>(
        &'a self,
        mut state: MutexGuard<'a, PublicTurns>,
        f: &mut dyn FnMut(DocDiff, Option<Recipients>),
    ) {
        while let Some((id, left)) = state.start_left() {
            drop(state);
            let (event, recipients) = *left;
            f(event, Some(recipients));
            state = self.finish(id);
            if state.paused > 0 {
                // `finish` woke a thread that takes over. So no thread delivers the events
                // of the others forever.
                return;
            }
        }
    }

    fn finish(&self, id: u64) -> MutexGuard<'_, PublicTurns> {
        let mut state = self.state.lock();
        remove_turn(&mut state.open, id);
        state.is_delivering = false;
        state.vain_pauses = 0;
        if state.paused > 0 {
            self.changed.notify_one();
        }
        state
    }
}

impl Order for PublicOrder {
    /// Without `f` this cannot deliver events left behind the turn. A thread that slows down
    /// does, or else the next delivery.
    fn end(&self, id: u64) {
        let mut state = self.state.lock();
        remove_turn(&mut state.open, id);
        if state.paused > 0 {
            self.changed.notify_one();
        }
    }
}
