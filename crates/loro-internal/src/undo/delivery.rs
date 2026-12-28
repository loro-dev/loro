//! The order in which a document's notifications are delivered.
//!
//! A commit releases the document's locks before its event is delivered, because the
//! callbacks may use the document. With several threads, events could then arrive in another
//! order than the changes were applied, which breaks a subscriber that applies deltas and
//! the positions in an undo manager's stacks.
//!
//! [`DeliveryOrder`] gives each notification a turn while the state lock is still held. A
//! thread whose notification is not next leaves a copy and goes on; the thread that finishes
//! the turn before delivers it. So a thread never waits for another thread's callbacks. Only
//! an undo waits ([`DeliveryOrder::settle`]), with no document lock held.
//!
//! Between taking a turn and delivering it, a thread must not wait for a lock and must not
//! run other user code: an undo on another thread may be waiting for that turn.

use std::collections::VecDeque;
use std::sync::Arc;

use loro_common::ID;

use crate::event::DocDiff;
use crate::sync::{thread_mark, Condvar, Mutex, MutexGuard};
use crate::utils::subscription::DeferredPanic;

pub(crate) enum Notice<'a> {
    Event(&'a DocDiff),
    /// The document's peer changed. Its next op gets this id.
    Peer(ID),
}

enum Parked {
    // The copy has no turns of its own.
    Event(Box<DocDiff>),
    Peer(ID),
}

impl Notice<'_> {
    fn park(&self) -> Parked {
        match self {
            Notice::Event(event) => Parked::Event(Box::new((*event).clone())),
            Notice::Peer(id) => Parked::Peer(*id),
        }
    }
}

impl Parked {
    fn notice(&self) -> Notice<'_> {
        match self {
            Parked::Event(event) => Notice::Event(event),
            Parked::Peer(id) => Notice::Peer(*id),
        }
    }
}

type Deliver<'a> = &'a mut dyn FnMut(Notice<'_>, &mut DeferredPanic);

#[derive(Default)]
pub(crate) struct DeliveryOrder {
    state: Mutex<OrderState>,
    changed: Condvar,
}

#[derive(Default)]
struct OrderState {
    next: u64,
    turns: VecDeque<OpenTurn>,
    /// The thread that is running the callbacks of the front turn.
    delivering: Option<usize>,
    /// Threads in [`DeliveryOrder::settle`]. A wake-up costs a system call, so it is only
    /// done for them.
    waiting: usize,
}

struct OpenTurn {
    id: u64,
    thread: usize,
    /// Left by its thread for the one that finishes the turn before.
    parked: Option<Parked>,
}

impl OrderState {
    /// Whether `thread` need not, or must not, wait for the open turns.
    fn is_settled_for(&self, thread: usize) -> bool {
        match (self.delivering, self.turns.front()) {
            (None, None) => true,
            // A callback waiting for its own delivery would never end.
            (Some(delivering), _) => delivering == thread,
            (None, Some(front)) => front.thread == thread && front.parked.is_none(),
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some(i) = self.turns.iter().position(|turn| turn.id == id) {
            self.turns.remove(i);
        }
    }

    /// Start the front turn if it was left for this thread.
    fn start_parked(&mut self) -> Option<(u64, Parked)> {
        let front = self.turns.front_mut()?;
        let parked = front.parked.take()?;
        self.delivering = Some(thread_mark());
        Some((front.id, parked))
    }
}

impl DeliveryOrder {
    /// Call it under the state lock.
    pub(crate) fn assign(self: &Arc<Self>) -> Turn {
        let mut state = self.state.lock();
        let id = state.next;
        state.next += 1;
        state.turns.push_back(OpenTurn {
            id,
            thread: thread_mark(),
            parked: None,
        });
        Turn(Some((self.clone(), id)))
    }

    /// Deliver `notice` if it is next, and then those left for this thread. Otherwise leave
    /// a copy for the thread that finishes the turn before.
    pub(crate) fn deliver(
        &self,
        mut turn: Turn,
        notice: Notice<'_>,
        panic: &mut DeferredPanic,
        f: Deliver<'_>,
    ) {
        let Some((_, id)) = turn.0.take() else {
            return;
        };
        let is_next = |state: &OrderState| {
            state.delivering.is_none() && state.turns.front().is_some_and(|t| t.id == id)
        };
        let mut state = self.state.lock();
        if !is_next(&state) {
            // Copy without the lock.
            drop(state);
            let copy = notice.park();
            state = self.state.lock();
            if !is_next(&state) {
                if let Some(turn) = state.turns.iter_mut().find(|turn| turn.id == id) {
                    turn.parked = Some(copy);
                }
                // Nobody is left to deliver the front turn if a turn before it was given up.
                let next = state
                    .delivering
                    .is_none()
                    .then(|| state.start_parked())
                    .flatten();
                drop(state);
                self.deliver_parked(next, panic, f);
                return;
            }
        }
        state.delivering = Some(thread_mark());
        drop(state);
        f(notice, panic);
        let next = self.finish(id);
        self.deliver_parked(next, panic, f);
    }

    /// End a turn and start the next one in one step, so that no other thread sees a parked
    /// notification without a thread that takes care of it.
    fn finish(&self, id: u64) -> Option<(u64, Parked)> {
        let mut state = self.state.lock();
        state.remove(id);
        state.delivering = None;
        let next = state.start_parked();
        self.wake(state);
        next
    }

    fn wake(&self, state: MutexGuard<'_, OrderState>) {
        let has_waiting = state.waiting > 0;
        drop(state);
        if has_waiting {
            self.changed.notify_all();
        }
    }

    fn deliver_parked(
        &self,
        mut next: Option<(u64, Parked)>,
        panic: &mut DeferredPanic,
        f: Deliver<'_>,
    ) {
        while let Some((id, parked)) = next {
            f(parked.notice(), panic);
            next = self.finish(id);
        }
    }

    /// Return once every notification of other threads' applied changes is delivered.
    pub(crate) fn settle(&self, f: Deliver<'_>) {
        let thread = thread_mark();
        let mut panic = DeferredPanic::default();
        let mut state = self.state.lock();
        while !state.is_settled_for(thread) {
            if state.delivering.is_none() {
                if let Some(next) = state.start_parked() {
                    drop(state);
                    self.deliver_parked(Some(next), &mut panic, &mut *f);
                    state = self.state.lock();
                    continue;
                }
            }
            state.waiting += 1;
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            state.waiting -= 1;
        }
        drop(state);
        panic.resume();
    }

    /// Deliver what is left for any thread. Never waits.
    pub(crate) fn drain(&self, f: Deliver<'_>) {
        let mut panic = DeferredPanic::default();
        let next = {
            let mut state = self.state.lock();
            match state.delivering {
                None => state.start_parked(),
                Some(_) => None,
            }
        };
        self.deliver_parked(next, &mut panic, f);
        panic.resume();
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.state.lock().is_settled_for(thread_mark())
    }
}

/// A place in a [`DeliveryOrder`]. Dropping it undelivered gives the place up, so that later
/// notifications do not wait for it. A clone has no place.
#[derive(Default)]
pub(crate) struct Turn(Option<(Arc<DeliveryOrder>, u64)>);

impl Turn {
    pub(crate) fn is_none(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn take(&mut self) -> Self {
        Self(self.0.take())
    }
}

impl Clone for Turn {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl std::fmt::Debug for Turn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Turn")
            .field(&self.0.as_ref().map(|(_, id)| id))
            .finish()
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some((order, id)) = self.0.take() {
            let mut state = order.state.lock();
            state.remove(id);
            order.wake(state);
        }
    }
}
