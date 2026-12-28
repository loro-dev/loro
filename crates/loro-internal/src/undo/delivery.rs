//! The order in which undo managers see a document's events.
//!
//! A commit releases the document's locks before its event is delivered, because the
//! callbacks may use the document. With several threads, events could then reach an undo
//! manager in another order than the changes were applied, or arrive while an `undo()` on
//! another thread already works on the changed document. The stacks would hold positions of
//! another version.
//!
//! [`UndoOrder`] gives each event a turn while the state lock is still held. A thread whose
//! event is not next leaves a copy and goes on; whoever finishes the turn before delivers
//! it. So a committing thread never waits for another thread's undo hooks. Only a call on
//! the undo manager waits ([`UndoOrder::settle`]), and it holds no document lock then.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::event::DocDiff;
use crate::sync::{thread_mark, AtomicBool, Condvar, Mutex};
use crate::utils::subscription::DeferredPanic;

type Deliver<'a> = &'a mut dyn FnMut(&DocDiff, &mut DeferredPanic);

#[derive(Default)]
pub(crate) struct UndoOrder {
    /// Whether the document ever had an undo manager. Turns are not needed before.
    enabled: AtomicBool,
    state: Mutex<OrderState>,
    changed: Condvar,
}

#[derive(Default)]
struct OrderState {
    next: u64,
    turns: VecDeque<Turn>,
    /// The thread that is calling the managers.
    delivering: Option<usize>,
}

struct Turn {
    id: u64,
    thread: usize,
    /// Left by its thread for whoever finishes the turn before.
    parked: Option<Box<DocDiff>>,
}

impl OrderState {
    /// Whether `thread` need not, or must not, wait for the other threads' events.
    fn is_settled_for(&self, thread: usize) -> bool {
        match (self.delivering, self.turns.front()) {
            (None, None) => true,
            // An undo hook uses the manager that called it.
            (Some(delivering), _) => delivering == thread,
            // Waiting for its own event would never end.
            (None, Some(front)) => front.thread == thread && front.parked.is_none(),
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some(i) = self.turns.iter().position(|turn| turn.id == id) {
            self.turns.remove(i);
        }
    }
}

impl UndoOrder {
    pub(crate) fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    /// Call it under the state lock.
    pub(crate) fn assign_turns(self: &Arc<Self>, events: &mut [DocDiff]) {
        if events.is_empty() || !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let thread = thread_mark();
        let mut state = self.state.lock();
        for event in events {
            let id = state.next;
            state.next += 1;
            state.turns.push_back(Turn {
                id,
                thread,
                parked: None,
            });
            event.undo_turn = UndoTurn(Some((self.clone(), id)));
        }
    }

    /// Deliver `event` if it is next, and any that were left for this thread after it.
    /// Otherwise leave it for the thread that finishes the turn before.
    pub(crate) fn deliver(&self, event: &DocDiff, panic: &mut DeferredPanic, f: Deliver<'_>) {
        let Some((_, id)) = &event.undo_turn.0 else {
            f(event, panic);
            return;
        };
        let is_next = |state: &OrderState| {
            state.delivering.is_none() && state.turns.front().is_some_and(|t| t.id == *id)
        };
        let mut state = self.state.lock();
        if is_next(&state) {
            state.delivering = Some(thread_mark());
            drop(state);
            f(event, panic);
            self.finish(*id);
        } else {
            drop(state);
            // The copy has no turn of its own.
            let copy = Box::new(event.clone());
            state = self.state.lock();
            if let Some(turn) = state.turns.iter_mut().find(|turn| turn.id == *id) {
                turn.parked = Some(copy);
            }
            drop(state);
        }
        self.deliver_parked(panic, f);
    }

    fn finish(&self, id: u64) {
        let mut state = self.state.lock();
        state.remove(id);
        state.delivering = None;
        drop(state);
        self.changed.notify_all();
    }

    fn deliver_parked(&self, panic: &mut DeferredPanic, f: Deliver<'_>) {
        loop {
            let mut state = self.state.lock();
            if state.delivering.is_some() {
                return;
            }
            let Some(front) = state.turns.front_mut() else {
                return;
            };
            let id = front.id;
            let Some(event) = front.parked.take() else {
                return;
            };
            state.delivering = Some(thread_mark());
            drop(state);
            f(&event, panic);
            self.finish(id);
        }
    }

    /// Return once the managers have every event of other threads' applied changes.
    pub(crate) fn settle(&self, f: Deliver<'_>) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let thread = thread_mark();
        let mut panic = DeferredPanic::default();
        loop {
            self.deliver_parked(&mut panic, &mut *f);
            let state = self.state.lock();
            if state.is_settled_for(thread) {
                break;
            }
            let can_deliver = state.delivering.is_none()
                && state.turns.front().is_some_and(|t| t.parked.is_some());
            if !can_deliver {
                drop(self.changed.wait(state).unwrap_or_else(|e| e.into_inner()));
            }
        }
        panic.resume();
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.state.lock().is_settled_for(thread_mark())
    }
}

/// An event's place in [`UndoOrder`]. Dropping it undelivered (a rolled back import) gives
/// the place up, so later events do not wait for it. A clone has no place.
#[derive(Default)]
pub(crate) struct UndoTurn(Option<(Arc<UndoOrder>, u64)>);

impl Clone for UndoTurn {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl std::fmt::Debug for UndoTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("UndoTurn")
            .field(&self.0.as_ref().map(|(_, id)| id))
            .finish()
    }
}

impl Drop for UndoTurn {
    fn drop(&mut self) {
        let Some((order, id)) = self.0.take() else {
            return;
        };
        let mut state = order.state.lock();
        // A parked copy still has to be delivered, and `finish` removes a turn that is
        // being delivered.
        let is_open = state
            .turns
            .iter()
            .position(|t| t.id == id)
            .is_some_and(|i| {
                state.turns[i].parked.is_none() && !(i == 0 && state.delivering.is_some())
            });
        if is_open {
            state.remove(id);
            drop(state);
            order.changed.notify_all();
        }
    }
}
