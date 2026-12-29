//! Release handles without running the final commit of their document.

use crate::LoroDoc;
use std::cell::RefCell;

/// The last handles that the innermost [`drop_except_last_handles`] on this thread kept.
/// `None` outside of such a call.
type Kept = RefCell<Option<Vec<LoroDoc>>>;
// Loom runs its threads on one OS thread.
#[cfg(loom)]
loom::thread_local!(static KEPT: Kept = RefCell::new(None));
#[cfg(not(loom))]
std::thread_local!(static KEPT: Kept = const { RefCell::new(None) });

/// The handles that [`drop_except_last_handles`] did not release: each was the last one of its
/// document. Dropping this releases them, which commits the pending edits of the documents.
#[derive(Debug, Default)]
#[must_use = "dropping this commits the pending edits, which can wait for locks and run callbacks"]
pub struct LastHandles(Vec<LoroDoc>);

impl LastHandles {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Drop `value`, but keep the last handle of a document instead of releasing it.
///
/// Documents, attached containers, undo managers and diffs with containers keep their document
/// alive. Dropping the last such handle commits the pending edits. That waits for the locks of
/// the document and runs callbacks. A binding may have to prepare for this, for example by
/// releasing the lock of its interpreter, which is too slow to do for every handle:
///
/// ```
/// # use loro_internal::{drop_except_last_handles, LoroDoc};
/// # fn without_interpreter_lock(f: impl FnOnce()) { f() }
/// let doc = LoroDoc::new();
/// let text = doc.get_text("text");
/// assert!(drop_except_last_handles(text).is_empty());
/// let last = drop_except_last_handles(doc);
/// if !last.is_empty() {
///     without_interpreter_lock(|| drop(last));
/// }
/// ```
///
/// Asking first whether a handle is the last one would not work: another thread can release
/// the other handles between the answer and the drop.
///
/// Dropping a document or a container this way takes no lock of the document.
pub fn drop_except_last_handles<T>(value: T) -> LastHandles {
    /// Puts back what the call around this one has kept, also after a panic.
    struct Scope(Option<Vec<LoroDoc>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            let kept = KEPT.with(|kept| kept.replace(self.0.take()));
            // After a panic these are released as usual. The borrow is over: this can commit.
            drop(kept);
        }
    }

    let _scope = Scope(KEPT.with(|kept| kept.replace(Some(Vec::new()))));
    drop(value);
    LastHandles(KEPT.with(|kept| kept.borrow_mut().take().unwrap_or_default()))
}

/// Whether the last handle of a document must be given to [`keep`] instead of being released.
pub(crate) fn is_keeping() -> bool {
    // The thread-local value is gone while the thread ends.
    KEPT.try_with(|kept| kept.borrow().is_some())
        .unwrap_or(false)
}

pub(crate) fn keep(last: LoroDoc) {
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.as_mut().expect("checked by is_keeping").push(last);
    });
}
