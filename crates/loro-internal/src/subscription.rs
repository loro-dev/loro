use super::{
    arena::SharedArena,
    event::{DiffEvent, DocDiff},
};
use crate::{
    container::idx::ContainerIdx,
    undo::delivery::{DeliveryOrder, Notice, Turn},
    utils::subscription::{DeferredPanic, SubscriberSet},
    ContainerDiff, LoroDoc, Subscription,
};
use loro_common::FxHashMap;
use loro_common::{ContainerID, ID};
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
        self.peer_id_change_subs.subscribe((), callback)
    }
}

/// Lock-free handle letting `DocState` observe whether the document's `Observer`
/// still has any active root or container subscribers without taking locks or
/// retaining subscriber callbacks.
#[derive(Clone)]
pub(crate) struct ObserverActivity {
    root_non_empty: Arc<crate::sync::AtomicBool>,
    container_non_empty: Arc<crate::sync::AtomicBool>,
    undo_order: Arc<DeliveryOrder>,
    public_order: Arc<DeliveryOrder>,
    has_managers: Arc<crate::sync::AtomicBool>,
}

impl ObserverActivity {
    pub(crate) fn assign_turns(&self, event: &mut DocDiff) {
        event.undo_turn = self.assign_undo_turn();
        event.public_turn = self.public_order.assign();
    }

    /// Call it under the state lock.
    pub(crate) fn assign_undo_turn(&self) -> Turn {
        if self.has_managers.load(std::sync::atomic::Ordering::Acquire) {
            self.undo_order.assign()
        } else {
            Turn::default()
        }
    }

    #[inline]
    pub(crate) fn has_subscribers(&self) -> bool {
        self.root_non_empty
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .container_non_empty
                .load(std::sync::atomic::Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RootGroup {
    Undo,
    Public,
}

#[derive(Default)]
struct ObserverInner {
    root_subs: SubscriberSet<RootGroup, Subscriber>,
    container_subs: SubscriberSet<ContainerIdx, Subscriber>,
    // Each thread drains its own recursive emits and receives its own
    // callback panics. Most documents have just one emitter at a time.
    emitting: Mutex<SmallVec<[Emission; 1]>>,
    undo_order: Arc<DeliveryOrder>,
    public_order: Arc<DeliveryOrder>,
    /// Undo managers follow the peer id through `undo_order`, not as public subscribers.
    manager_peer_subs: SubscriberSet<(), ManagerPeerCallback>,
    /// Whether the document ever had an undo manager.
    has_managers: Arc<crate::sync::AtomicBool>,
}

type ManagerPeerCallback = Box<dyn Fn(ID) + Send + Sync>;

struct Emission {
    thread: usize,
    // A commit from an undo hook waits for the current stack change
    // and any notifications to other managers to finish.
    notifying_undo: bool,
    from_hooks: VecDeque<DocDiff>,
    pending: VecDeque<DocDiff>,
}

impl Emission {
    /// Start notifying managers, or provide the active hook queue if a
    /// manager is already handling a push or pop on this thread.
    fn begin(
        emitting: &mut SmallVec<[Emission; 1]>,
        thread: usize,
    ) -> Result<bool, &mut VecDeque<DocDiff>> {
        if let Some(i) = emitting.iter().position(|e| e.thread == thread) {
            let active = &mut emitting[i];
            if active.notifying_undo {
                return Err(&mut active.from_hooks);
            }
            active.notifying_undo = true;
            return Ok(false);
        }
        emitting.push(Emission {
            thread,
            notifying_undo: true,
            from_hooks: VecDeque::new(),
            pending: VecDeque::new(),
        });
        Ok(true)
    }
}

/// While undo/redo invokes its hooks outside an event, hold any commits
/// they make until the manager has finished updating the opposite stack.
pub(crate) struct UndoHookEvents<'a> {
    observer: &'a Observer,
    thread: usize,
    outer: bool,
}

impl Drop for UndoHookEvents<'_> {
    fn drop(&mut self) {
        let event = {
            let mut emitting = self.observer.inner.emitting.lock();
            let i = emitting
                .iter()
                .position(|e| e.thread == self.thread)
                .unwrap();
            let Some(event) = emitting[i].from_hooks.pop_front() else {
                if self.outer {
                    emitting.swap_remove(i);
                } else {
                    emitting[i].notifying_undo = false;
                }
                return;
            };
            event
        };

        // Even if a hook panicked after committing, deliver the edit
        // without replacing the original panic.
        let mut panic = DeferredPanic::default();
        panic.run(|| self.observer.dispatch(self.thread, self.outer, event));
        if !std::thread::panicking() {
            panic.resume();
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
            undo_order: self.inner.undo_order.clone(),
            public_order: self.inner.public_order.clone(),
            has_managers: self.inner.has_managers.clone(),
        }
    }

    pub fn subscribe(&self, id: &ContainerID, callback: Subscriber) -> Subscription {
        let idx = self.arena.register_container(id);
        let (sub, enable) = self.inner.container_subs.insert(idx, callback);
        enable();
        sub
    }

    pub fn subscribe_root(&self, callback: Subscriber) -> Subscription {
        self.subscribe_group(RootGroup::Public, callback)
    }

    pub(crate) fn subscribe_undo(&self, callback: Subscriber) -> Subscription {
        self.inner
            .has_managers
            .store(true, std::sync::atomic::Ordering::Release);
        self.subscribe_group(RootGroup::Undo, callback)
    }

    pub(crate) fn subscribe_manager_peer(&self, callback: ManagerPeerCallback) -> Subscription {
        let (sub, enable) = self.inner.manager_peer_subs.insert((), callback);
        enable();
        sub
    }

    fn notify_manager(&self, notice: Notice<'_>, panic: &mut DeferredPanic) {
        match notice {
            Notice::Event(event) => self.emit_root(RootGroup::Undo, event, panic),
            Notice::Peer(id) => {
                panic.run(|| {
                    self.inner
                        .manager_peer_subs
                        .retain(&(), &mut |callback| {
                            callback(id);
                            true
                        })
                        .unwrap()
                });
            }
        }
    }

    /// Tell the undo managers of `events` and then of the peer changes, ahead of the public
    /// subscribers. [`Self::emit_all`] then skips the managers for these events.
    pub(crate) fn notify_managers(&self, events: &mut [DocDiff], peers: &mut Vec<(ID, Turn)>) {
        // What a hook commits is delivered once the managers are done.
        let hooks = self.defer_undo_hooks();
        let mut panic = DeferredPanic::default();
        let order = &self.inner.undo_order;
        let f =
            &mut |notice: Notice<'_>, panic: &mut DeferredPanic| self.notify_manager(notice, panic);
        for event in events {
            let turn = event.undo_turn.take();
            order.deliver(turn, Notice::Event(event), &mut panic, f);
        }
        for (id, turn) in peers {
            order.deliver(turn.take(), Notice::Peer(*id), &mut panic, f);
        }
        panic.run(|| drop(hooks));
        panic.resume();
    }

    /// Wait until the undo managers have every event of the commits and imports that
    /// other threads already applied. Call it without a document lock or the undo gate:
    /// an undo hook on another thread may need them to finish.
    pub(crate) fn settle_undo(&self) {
        if self.is_undo_settled() {
            return;
        }
        let hooks = self.defer_undo_hooks();
        self.inner
            .undo_order
            .settle(&mut |notice, panic| self.notify_manager(notice, panic));
        drop(hooks);
    }

    /// Give the undo managers the events that wait for a thread. Unlike
    /// [`Self::settle_undo`] it does not wait for one that is being delivered.
    pub(crate) fn drain_undo(&self) {
        if self.is_undo_settled() {
            return;
        }
        let hooks = self.defer_undo_hooks();
        self.inner
            .undo_order
            .drain(&mut |notice, panic| self.notify_manager(notice, panic));
        drop(hooks);
    }

    /// Whether [`Self::settle_undo`] would return at once.
    pub(crate) fn is_undo_settled(&self) -> bool {
        self.inner.undo_order.is_settled()
    }

    fn subscribe_group(&self, group: RootGroup, callback: Subscriber) -> Subscription {
        let (sub, enable) = self.inner.root_subs.insert(group, callback);
        enable();
        sub
    }

    #[inline]
    pub(crate) fn is_empty_fast(&self) -> bool {
        self.inner.root_subs.is_empty_fast() && self.inner.container_subs.is_empty_fast()
    }

    pub(crate) fn defer_undo_hooks(&self) -> Option<UndoHookEvents<'_>> {
        let thread = crate::sync::thread_mark();
        let outer = Emission::begin(&mut self.inner.emitting.lock(), thread).ok()?;
        Some(UndoHookEvents {
            observer: self,
            thread,
            outer,
        })
    }

    /// Deliver events in order. The undo managers get all of them before the first
    /// public subscriber runs.
    pub(crate) fn emit_all(&self, events: impl IntoIterator<Item = DocDiff>) {
        let mut events = events.into_iter();
        let Some(first) = events.next() else {
            return;
        };
        let thread = crate::sync::thread_mark();
        let outer = {
            let mut emitting = self.inner.emitting.lock();
            match Emission::begin(&mut emitting, thread) {
                Ok(outer) => {
                    let active = emitting.iter_mut().find(|e| e.thread == thread).unwrap();
                    active.from_hooks.extend(events);
                    outer
                }
                Err(queue) => {
                    queue.push_back(first);
                    queue.extend(events);
                    return;
                }
            }
        };
        self.dispatch(thread, outer, first);
    }

    fn dispatch(&self, thread: usize, outer: bool, mut event: DocDiff) {
        // A public callback can commit and immediately undo, resume or end
        // a group. Give every manager the commit before returning to it.
        // Keep the outer event on the stack in the non-recursive case.
        let mut panic = DeferredPanic::default();
        let mut next_public = None;
        loop {
            let turn = event.undo_turn.take();
            self.inner.undo_order.deliver(
                turn,
                Notice::Event(&event),
                &mut panic,
                &mut |notice, panic| self.notify_manager(notice, panic),
            );
            let mut emitting = self.inner.emitting.lock();
            let active = emitting.iter_mut().find(|e| e.thread == thread).unwrap();
            if outer && next_public.is_none() {
                next_public = Some(event);
            } else {
                active.pending.push_back(event);
            }
            let Some(next) = active.from_hooks.pop_front() else {
                active.notifying_undo = false;
                break;
            };
            event = next;
        }

        // Public callbacks always finish the current event, including its
        // root subscribers, before starting another one on this thread.
        while let Some(mut event) = next_public {
            let turn = event.public_turn.take();
            if turn.is_none() {
                self.emit_inner(&event, &mut panic);
            } else {
                self.inner.public_order.deliver(
                    turn,
                    Notice::Event(&event),
                    &mut panic,
                    &mut |notice, panic| {
                        if let Notice::Event(event) = notice {
                            self.emit_inner(event, panic);
                        }
                    },
                );
            }
            let mut emitting = self.inner.emitting.lock();
            let i = emitting
                .iter()
                .position(|e| e.thread == thread)
                .expect("the outer emit owns this thread's queue");
            next_public = emitting[i].pending.pop_front();
            if next_public.is_none() {
                emitting.swap_remove(i);
            }
        }
        panic.resume();
    }

    /// Run without the queue lock. A subscriber panic is raised after draining.
    fn emit_inner(&self, doc_diff: &DocDiff, panic: &mut DeferredPanic) {
        let inner = &self.inner;
        if self.is_empty_fast() {
            return;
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
                            event_meta: doc_diff,
                        });
                        true
                    })
                    .unwrap()
            });
        }

        self.emit_root(RootGroup::Public, doc_diff, panic);
    }

    fn emit_root(&self, group: RootGroup, diff: &DocDiff, panic: &mut DeferredPanic) {
        if self.inner.root_subs.is_empty_fast() {
            return;
        }
        let mut events: Option<SmallVec<[&ContainerDiff; 4]>> = None;
        panic.run(|| {
            self.inner
                .root_subs
                .retain(&group, &mut |callback| {
                    callback(DiffEvent {
                        current_target: None,
                        events: events.get_or_insert_with(|| diff.diff.iter().collect()),
                        event_meta: diff,
                    });
                    true
                })
                .unwrap()
        });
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn nested_commits_to_same_and_different_containers_keep_event_order() {
        let doc = LoroDoc::new_auto_commit();
        let text = doc.get_text("t");
        let nested = doc.clone();
        let _text = doc.subscribe(
            &text.id(),
            Arc::new(move |event| {
                if event.event_meta.origin.as_str() == "start" {
                    nested
                        .get_text("t")
                        .insert(1, "b", PosType::Unicode)
                        .unwrap();
                    nested.commit_then_renew();
                    nested.get_map("sync").insert("received", true).unwrap();
                    nested.commit_then_renew();
                }
            }),
        );
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let observed = transitions.clone();
        let _root = doc.subscribe_root(Arc::new(move |event| {
            let diff = event.event_meta;
            observed.lock().push((diff.from.clone(), diff.to.clone()));
        }));

        // The map commit used to try to drain the queued text event while
        // its subscriber was still running, requeuing it forever.
        let start = doc.state_frontiers();
        let writer = doc.clone();
        let (done, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            text.insert(0, "a", PosType::Unicode).unwrap();
            writer.set_next_commit_origin("start");
            writer.commit_then_renew();
            done.send(()).unwrap();
        });
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .expect("nested commits stalled");
        worker.join().unwrap();

        let events = transitions.lock();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].0, start);
        assert_eq!(events[0].1, events[1].0);
        assert_eq!(events[1].1, events[2].0);
        assert_eq!(events[2].1, doc.state_frontiers());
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
