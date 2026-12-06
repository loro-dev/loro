use super::{
    arena::SharedArena,
    event::{DiffEvent, DocDiff},
};
use crate::{
    container::idx::ContainerIdx,
    utils::subscription::{DeferredPanic, SubscriberSet},
    ContainerDiff, LoroDoc, Subscription,
};
use loro_common::{ContainerID, ID};
use loro_common::FxHashMap;
use smallvec::SmallVec;
use std::{collections::VecDeque, sync::Arc};

use crate::sync::Mutex;
/// The callback of the local update.
pub type LocalUpdateCallback = Box<dyn Fn(&Vec<u8>) -> bool + Send + Sync + 'static>;
/// The callback of the peer id change. The second argument is the next counter for the peer.
pub type PeerIdUpdateCallback = Box<dyn Fn(&ID) -> bool + Send + Sync + 'static>;
#[allow(clippy::unused_unit)]
pub type Subscriber = Arc<dyn for<'a> Fn(DiffEvent<'a>) + Send + Sync>;

impl LoroDoc {
    /// Subscribe to the changes of the peer id.
    pub fn subscribe_peer_id_change(&self, callback: PeerIdUpdateCallback) -> Subscription {
        let (s, enable) = self.peer_id_change_subs.inner().insert((), callback);
        enable();
        s
    }
}

/// Lock-free handle letting `DocState` observe whether the document's `Observer`
/// still has any active root or container subscribers without taking locks or
/// retaining subscriber callbacks.
#[derive(Clone)]
pub(crate) struct ObserverActivity {
    root_non_empty: Arc<crate::sync::AtomicBool>,
    container_non_empty: Arc<crate::sync::AtomicBool>,
}

impl ObserverActivity {
    #[inline]
    pub(crate) fn has_subscribers(&self) -> bool {
        self.root_non_empty
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .container_non_empty
                .load(std::sync::atomic::Ordering::Acquire)
    }
}

struct ObserverInner {
    root_subs: SubscriberSet<(), Subscriber>,
    container_subs: SubscriberSet<ContainerIdx, Subscriber>,
    queue: Arc<Mutex<VecDeque<DocDiff>>>,
}

impl Default for ObserverInner {
    fn default() -> Self {
        Self {
            root_subs: SubscriberSet::new(),
            container_subs: SubscriberSet::new(),
            queue: Arc::new(Mutex::new(VecDeque::new())),
        }
    }
}

pub struct Observer {
    inner: ObserverInner,
    arena: SharedArena,
}

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observer").finish()
    }
}

impl Observer {
    pub fn new(arena: SharedArena) -> Self {
        Self {
            arena,
            inner: ObserverInner::default(),
        }
    }

    pub(crate) fn activity(&self) -> ObserverActivity {
        ObserverActivity {
            root_non_empty: self.inner.root_subs.non_empty_flag(),
            container_non_empty: self.inner.container_subs.non_empty_flag(),
        }
    }

    pub fn subscribe(&self, id: &ContainerID, callback: Subscriber) -> Subscription {
        let idx = self.arena.register_container(id);
        let (sub, enable) = self.inner.container_subs.insert(idx, callback);
        enable();
        sub
    }

    pub fn subscribe_root(&self, callback: Subscriber) -> Subscription {
        let (sub, enable) = self.inner.root_subs.insert((), callback);
        enable();
        sub
    }

    #[inline]
    pub(crate) fn is_empty_fast(&self) -> bool {
        self.inner.root_subs.is_empty_fast() && self.inner.container_subs.is_empty_fast()
    }

    pub(crate) fn emit(&self, doc_diff: DocDiff) {
        let mut panic = DeferredPanic::default();
        let success = self.emit_inner(doc_diff, &mut panic);
        if success {
            let mut e = self.inner.queue.lock().pop_front();
            while let Some(event) = e {
                self.emit_inner(event, &mut panic);
                e = self.inner.queue.lock().pop_front();
            }
        }
        panic.resume();
    }

    // When emitting changes, we need to make sure that the observer is not locked.
    /// A subscriber that panics does not stop the others; its panic is put in `panic`.
    fn emit_inner(&self, doc_diff: DocDiff, panic: &mut DeferredPanic) -> bool {
        let inner = &self.inner;
        if self.is_empty_fast() {
            return true;
        }
        let mut container_events_map: FxHashMap<ContainerIdx, SmallVec<[&ContainerDiff; 1]>> =
            Default::default();
        if !inner.container_subs.is_empty_fast() {
            // Resolve ancestors BEFORE locking `container_subs` so `container_subs`'s mutex
            // stays a leaf lock and never nests over `arena` / `kv` / `change_store`.
            let mut candidates: SmallVec<[(usize, ContainerIdx); 8]> = SmallVec::new();
            for (diff_idx, container_diff) in doc_diff.diff.iter().enumerate() {
                self.arena
                    .with_ancestors(container_diff.idx, |ancestor, _| {
                        candidates.push((diff_idx, ancestor));
                    });
            }
            if !candidates.is_empty() {
                inner.container_subs.with_included_checker(|may_include| {
                    for (diff_idx, ancestor) in candidates {
                        if may_include(&ancestor) {
                            container_events_map
                                .entry(ancestor)
                                .or_default()
                                .push(&doc_diff.diff[diff_idx]);
                        }
                    }
                });
            }
        }

        {
            // Check whether we are calling events recursively.
            // If so, push the event to the queue
            if inner.root_subs.is_recursive_calling(&())
                || container_events_map
                    .keys()
                    .any(|x| inner.container_subs.is_recursive_calling(x))
            {
                drop(container_events_map);
                inner.queue.lock().push_back(doc_diff);
                return false;
            }
        }

        for (container_idx, container_diffs) in container_events_map {
            panic.run(|| {
                inner
                    .container_subs
                    .retain(&container_idx, &mut |callback| {
                        (callback)(DiffEvent {
                            current_target: Some(
                                self.arena.get_container_id(container_idx).unwrap(),
                            ),
                            events: &container_diffs,
                            event_meta: &doc_diff,
                        });
                        true
                    })
                    .unwrap()
            });
        }

        if !inner.root_subs.is_empty_fast() {
            let events: SmallVec<[&ContainerDiff; 4]> = doc_diff.diff.iter().collect();
            panic.run(|| {
                inner
                    .root_subs
                    .retain(&(), &mut |callback| {
                        (callback)(DiffEvent {
                            current_target: None,
                            events: &events,
                            event_meta: &doc_diff,
                        });
                        true
                    })
                    .unwrap()
            });
        }

        true
    }
}

#[cfg(test)]
mod test {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{cursor::PosType, handler::HandlerTrait, LoroDoc};

    #[test]
    fn test_recursive_events() {
        let loro = Arc::new(LoroDoc::new());
        let loro_cp = loro.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let count_cp = Arc::clone(&count);
        let _g = loro_cp.subscribe_root(Arc::new(move |_| {
            count_cp.fetch_add(1, Ordering::SeqCst);
            let mut txn = loro.txn().unwrap();
            let text = loro.get_text("id");
            if text.get_value().as_string().unwrap().len() > 10 {
                return;
            }
            text.insert_with_txn(&mut txn, 0, "123", PosType::Unicode)
                .unwrap();
            txn.commit().unwrap();
        }));

        let loro = loro_cp;
        let mut txn = loro.txn().unwrap();
        let text = loro.get_text("id");
        text.insert_with_txn(&mut txn, 0, "123", PosType::Unicode)
            .unwrap();
        txn.commit().unwrap();
        let count = count.load(Ordering::SeqCst);
        assert!(count > 2, "{}", count);
    }

    #[test]
    fn unsubscribe() {
        let loro = Arc::new(LoroDoc::new());
        let count = Arc::new(AtomicUsize::new(0));
        let count_cp = Arc::clone(&count);
        let sub = loro.subscribe_root(Arc::new(move |_| {
            count_cp.fetch_add(1, Ordering::SeqCst);
        }));

        let text = loro.get_text("id");

        assert_eq!(count.load(Ordering::SeqCst), 0);
        {
            let mut txn = loro.txn().unwrap();
            text.insert_with_txn(&mut txn, 0, "123", PosType::Unicode)
                .unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        {
            let mut txn = loro.txn().unwrap();
            text.insert_with_txn(&mut txn, 0, "123", PosType::Unicode)
                .unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
        sub.unsubscribe();
        {
            let mut txn = loro.txn().unwrap();
            text.insert_with_txn(&mut txn, 0, "123", PosType::Unicode)
                .unwrap();
            txn.commit().unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
