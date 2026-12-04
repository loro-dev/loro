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
use rustc_hash::FxHashMap;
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

struct ObserverInner {
    subscriber_set: SubscriberSet<Option<ContainerIdx>, Subscriber>,
    queue: Arc<Mutex<VecDeque<DocDiff>>>,
    has_container_subs: std::sync::atomic::AtomicBool,
}

impl Default for ObserverInner {
    fn default() -> Self {
        Self {
            subscriber_set: SubscriberSet::new(),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            has_container_subs: std::sync::atomic::AtomicBool::new(false),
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

    pub fn subscribe(&self, id: &ContainerID, callback: Subscriber) -> Subscription {
        let idx = self.arena.register_container(id);
        let inner = &self.inner;
        // Set `has_container_subs` while holding `subscriber_set`'s internal lock so
        // it is strictly serialized with `emit_inner` clearing the flag under the same lock.
        let (sub, enable) = inner
            .subscriber_set
            .insert_and_run_locked(Some(idx), callback, || {
                inner
                    .has_container_subs
                    .store(true, std::sync::atomic::Ordering::Release);
            });
        enable();
        sub
    }

    pub fn subscribe_root(&self, callback: Subscriber) -> Subscription {
        let inner = &self.inner;
        let (sub, enable) = inner.subscriber_set.insert(None, callback);
        enable();
        sub
    }

    #[inline]
    pub(crate) fn is_empty_fast(&self) -> bool {
        self.inner.subscriber_set.is_empty_fast()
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
        if inner.subscriber_set.is_empty_fast() {
            return true;
        }
        let has_container_subs = inner
            .has_container_subs
            .load(std::sync::atomic::Ordering::Acquire);
        let mut container_events_map: FxHashMap<ContainerIdx, SmallVec<[&ContainerDiff; 1]>> =
            Default::default();
        if has_container_subs {
            inner
                .subscriber_set
                .with_included_checker(|may_include, has_other_than| {
                    if !has_other_than(&None) {
                        // Clear while still holding `subscriber_set`'s lock so a concurrent
                        // `subscribe()` cannot interleave and lose its `true` store.
                        inner
                            .has_container_subs
                            .store(false, std::sync::atomic::Ordering::Release);
                        return;
                    }
                    for container_diff in doc_diff.diff.iter() {
                        self.arena
                            .with_ancestors(container_diff.idx, |ancestor, _| {
                                if may_include(&Some(ancestor)) {
                                    container_events_map
                                        .entry(ancestor)
                                        .or_default()
                                        .push(container_diff);
                                }
                            });
                    }
                });
        }

        {
            // Check whether we are calling events recursively.
            // If so, push the event to the queue
            if inner.subscriber_set.is_recursive_calling(&None)
                || container_events_map
                    .keys()
                    .any(|x| inner.subscriber_set.is_recursive_calling(&Some(*x)))
            {
                drop(container_events_map);
                inner.queue.lock().push_back(doc_diff);
                return false;
            }
        }

        for (container_idx, container_diffs) in container_events_map {
            panic.run(|| {
                inner
                    .subscriber_set
                    .retain(&Some(container_idx), &mut |callback| {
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

        let events: SmallVec<[&ContainerDiff; 4]> = doc_diff.diff.iter().collect();
        panic.run(|| {
            inner
                .subscriber_set
                .retain(&None, &mut |callback| {
                    (callback)(DiffEvent {
                        current_target: None,
                        events: &events,
                        event_meta: &doc_diff,
                    });
                    true
                })
                .unwrap()
        });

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
