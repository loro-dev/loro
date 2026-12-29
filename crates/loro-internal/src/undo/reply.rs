//! What an undo's subscribers write in reply to it.
//!
//! An app that writes a revision or a derived value whenever the document changes also does
//! so on an undo. If that counted as a new edit, each undo would clear the redo stack. So the
//! manager has to tell a reply from an edit.
//!
//! Neither the time nor the thread tells: a reply can be committed later by another thread,
//! an event can be delivered by another thread, and other threads edit meanwhile. So the
//! event of an undo/redo names the manager ([`UndoneBy`]). While a thread delivers such an
//! event, what it writes or imports is marked with the manager too ([`reply_scope`]), and
//! with that the next event.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The manager whose undo/redo caused a change. Not its address: a new manager could get that
/// of a dropped one whose events are still on their way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UndoneBy(usize);

impl UndoneBy {
    /// The mark of a new manager.
    pub(crate) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

#[cfg(loom)]
loom::thread_local!(static REPLYING_TO: Cell<Option<UndoneBy>> = Cell::new(None));
#[cfg(not(loom))]
std::thread_local!(static REPLYING_TO: Cell<Option<UndoneBy>> = const { Cell::new(None) });

/// The manager whose undo/redo this thread replies to now.
pub(crate) fn replying_to() -> Option<UndoneBy> {
    REPLYING_TO.with(|x| x.get())
}

/// Sets back what it replaced.
pub(crate) struct ReplyScope(Option<UndoneBy>);

/// For the time of a delivery, with the mark of the event. An event without one is no reply,
/// even inside an outer scope: it can be the edit of another thread to another document. What
/// the outer subscriber caused has the mark already.
#[must_use]
pub(crate) fn reply_scope(undone_by: Option<UndoneBy>) -> ReplyScope {
    ReplyScope(REPLYING_TO.with(|x| x.replace(undone_by)))
}

impl Drop for ReplyScope {
    fn drop(&mut self) {
        REPLYING_TO.with(|x| x.set(self.0));
    }
}

/// What several changes have in common, such as the ops of a transaction. One that is no
/// reply makes all of them an ordinary edit.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum CommonCause {
    #[default]
    Empty,
    Undo(UndoneBy),
    Edit,
}

impl CommonCause {
    #[inline]
    pub(crate) fn add(&mut self, undone_by: Option<UndoneBy>) {
        *self = match (*self, undone_by) {
            (Self::Empty, Some(new)) => Self::Undo(new),
            (Self::Undo(old), Some(new)) if old == new => return,
            _ => Self::Edit,
        };
    }

    pub(crate) fn get(self) -> Option<UndoneBy> {
        match self {
            Self::Undo(undone_by) => Some(undone_by),
            Self::Empty | Self::Edit => None,
        }
    }
}
