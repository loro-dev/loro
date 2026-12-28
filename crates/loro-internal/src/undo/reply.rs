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

/// The manager whose undo/redo caused a change: the address of its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UndoneBy(pub(crate) usize);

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

/// Without a manager, an outer scope stays: its subscriber caused what happens now.
#[must_use]
pub(crate) fn reply_scope(undone_by: Option<UndoneBy>) -> ReplyScope {
    let outer = replying_to();
    REPLYING_TO.with(|x| x.set(undone_by.or(outer)));
    ReplyScope(outer)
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
