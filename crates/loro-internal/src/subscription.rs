use super::{
    arena::SharedArena,
    event::{DiffEvent, DocDiff},
};
use crate::{
    container::idx::ContainerIdx,
    undo::delivery::{PublicOrder, Turn, UndoOrder},
    undo::reply::reply_scope,
    utils::subscription::{DeferredPanic, SubscriberSet, SubscriberSnapshot},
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
    managers_non_empty: Arc<crate::sync::AtomicBool>,
    undo_order: Arc<UndoOrder>,
    public_order: Arc<PublicOrder>,
}

impl ObserverActivity {
    /// Call it under the state lock, so that the turns follow the order of the changes.
    pub(crate) fn assign_turns(&self, event: &mut DocDiff) {
        event.undo_turn = self.assign_undo_turn();
        event.public_turn = self.public_order.assign();
    }

    /// Call it under the state lock.
    pub(crate) fn assign_undo_turn(&self) -> Turn<UndoOrder> {
        if self.has_managers() {
            self.undo_order.assign()
        } else {
            Turn::default()
        }
    }

    fn has_managers(&self) -> bool {
        self.managers_non_empty
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn has_subscribers(&self) -> bool {
        self.root_non_empty
            .load(std::sync::atomic::Ordering::Acquire)
            || self
                .container_non_empty
                .load(std::sync::atomic::Ordering::Acquire)
            || self.has_managers()
    }
}

/// What an undo manager hears of.
pub(crate) enum ManagerNotice<'a> {
    Event(DiffEvent<'a>),
    /// The document's peer changed. Its next op gets this id.
    Peer(ID),
}

/// A call of `on_push`, with the event that pushed the item.
pub(crate) type HookCall = Box<dyn for<'a> FnOnce(Option<DiffEvent<'a>>) + Send>;
/// Updates a manager. It must not run user code: that goes into the [`HookCall`].
pub(crate) type ManagerCallback =
    Box<dyn for<'a> Fn(ManagerNotice<'a>) -> Option<HookCall> + Send + Sync>;
/// The hooks to call for some events.
#[derive(Default)]
pub(crate) struct HookCalls {
    /// Each with the index of its event.
    calls: Vec<(usize, HookCall)>,
    /// The managers that were updated. If one was dropped meanwhile, these are the last
    /// references to its hooks, whose destructors must not run where others wait for it.
    managers: SmallVec<[SubscriberSnapshot<ManagerCallback>; 1]>,
}

type EventIndexes = SmallVec<[usize; 1]>;

/// The public subscribers of an event at one moment, each container with its changes.
pub(crate) struct Recipients {
    containers: Vec<(ContainerIdx, EventIndexes, SubscriberSnapshot<Subscriber>)>,
    root: SubscriberSnapshot<Subscriber>,
}

#[derive(Default)]
struct ObserverInner {
    root_subs: SubscriberSet<(), Subscriber>,
    container_subs: SubscriberSet<ContainerIdx, Subscriber>,
    managers: SubscriberSet<(), ManagerCallback>,
    // Each thread drains its own recursive emits and receives its own
    // callback panics. Most documents have just one emitter at a time.
    emitting: Mutex<SmallVec<[Emission; 1]>>,
    undo_order: Arc<UndoOrder>,
    public_order: Arc<PublicOrder>,
}

/// A thread that calls hooks or public subscribers. What these commit waits here.
struct Emission {
    thread: usize,
    /// While hooks run: the commits they made, with the `on_push` calls for them. A hook
    /// returns before the next one starts.
    from_hooks: Option<VecDeque<(Vec<DocDiff>, HookCalls)>>,
    pending: VecDeque<DocDiff>,
}

/// While it lives, what this thread commits comes from a hook, see [`Emission::from_hooks`].
pub(crate) struct RunningHooks<'a> {
    observer: &'a Observer,
    /// The events that caused the hooks.
    events: Vec<DocDiff>,
    /// Not in another callback, so the public events are delivered at the end.
    is_outer: bool,
}

impl Drop for RunningHooks<'_> {
    fn drop(&mut self) {
        let mut panic = DeferredPanic::default();
        let observer = self.observer;
        let mut events = std::mem::take(&mut self.events);
        loop {
            let next = observer.with_emission(|emission| {
                let next = emission.from_hooks.as_mut()?.pop_front();
                if next.is_none() {
                    emission.from_hooks = None;
                    emission.pending.extend(events.drain(..));
                }
                next
            });
            let Some((more, hooks)) = next else {
                break;
            };
            Observer::call_hooks(&more, hooks, &mut panic);
            events.extend(more);
        }
        // Public callbacks always finish the current event, including its root
        // subscribers, before starting another one on this thread.
        if self.is_outer {
            observer.deliver_pending(&mut panic);
        }
        // Even if a hook panicked after committing, deliver the edit
        // without replacing the original panic.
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
            managers_non_empty: self.inner.managers.non_empty_flag(),
            undo_order: self.inner.undo_order.clone(),
            public_order: self.inner.public_order.clone(),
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

    pub(crate) fn subscribe_manager(&self, callback: ManagerCallback) -> Subscription {
        let (sub, enable) = self.inner.managers.insert((), callback);
        enable();
        sub
    }

    /// Wait until the undo managers have every change that other threads applied. The wait
    /// is short, because no user code runs in it.
    pub(crate) fn settle_undo(&self) {
        self.inner.undo_order.settle();
    }

    /// Whether [`Self::settle_undo`] would return at once.
    pub(crate) fn is_undo_settled(&self) -> bool {
        self.inner.undo_order.is_settled()
    }

    #[inline]
    fn has_no_public_subscriber(&self) -> bool {
        self.inner.root_subs.is_empty_fast() && self.inner.container_subs.is_empty_fast()
    }

    /// Update the undo managers. The caller has to run the hooks that this returns, with
    /// [`Self::emit_notified`]. Later calls skip the managers for these events.
    pub(crate) fn notify_managers(
        &self,
        events: &mut [DocDiff],
        peers: &mut [(ID, Turn<UndoOrder>)],
    ) -> HookCalls {
        let mut hooks = HookCalls::default();
        let order = &self.inner.undo_order;
        // All turns of this thread, in order: a later one would wait for an earlier one.
        let mut peers = peers.iter_mut().peekable();
        for (i, event) in events.iter_mut().enumerate() {
            let turn = event.undo_turn.take();
            while let Some((id, peer_turn)) = peers.next_if(|(_, peer)| peer.id() < turn.id()) {
                order.deliver(peer_turn.take(), || {
                    self.update_managers(|| ManagerNotice::Peer(*id), 0, &mut hooks)
                });
            }
            order.deliver(turn, || {
                let changes: SmallVec<[&ContainerDiff; 4]> = event.diff.iter().collect();
                let notice = || {
                    ManagerNotice::Event(DiffEvent {
                        current_target: None,
                        events: &changes,
                        event_meta: event,
                    })
                };
                self.update_managers(notice, i, &mut hooks)
            });
        }
        for (id, turn) in peers {
            order.deliver(turn.take(), || {
                self.update_managers(|| ManagerNotice::Peer(*id), 0, &mut hooks)
            });
        }
        hooks
    }

    fn update_managers<'a>(
        &self,
        notice: impl Fn() -> ManagerNotice<'a>,
        event: usize,
        hooks: &mut HookCalls,
    ) {
        let managers = self.inner.managers.snapshot(&());
        managers.call(&mut |callback| {
            let hook = callback(notice());
            hooks.calls.extend(hook.map(|hook| (event, hook)));
        });
        hooks.managers.push(managers);
    }

    /// Deliver events in order. The undo managers get all of them before the first
    /// public subscriber runs.
    pub(crate) fn emit_all(&self, mut events: Vec<DocDiff>) {
        if events.is_empty() {
            return;
        }
        let hooks = self.notify_managers(&mut events, &mut []);
        self.emit_notified(events, hooks);
    }

    /// The part of [`Self::emit_all`] that runs user code: `on_push`, then the public
    /// subscribers.
    pub(crate) fn emit_notified(&self, events: Vec<DocDiff>, hooks: HookCalls) {
        if events.is_empty() {
            return;
        }
        if hooks.calls.is_empty() {
            return self.emit_without_hooks(events, hooks);
        }
        let Some(mut running) = self.run_hooks() else {
            self.with_emission(|emission| {
                let from_hooks = emission.from_hooks.as_mut().expect("hooks are running");
                from_hooks.push_back((events, hooks));
            });
            return;
        };
        let mut panic = DeferredPanic::default();
        Self::call_hooks(&events, hooks, &mut panic);
        running.events = events;
        panic.run(|| drop(running));
        panic.resume();
    }

    /// [`Self::emit_notified`] for the usual case that there is no `on_push` to call.
    fn emit_without_hooks(&self, events: Vec<DocDiff>, hooks: HookCalls) {
        let thread = crate::sync::thread_mark();
        let mut pending = VecDeque::from(events);
        let first = {
            let mut emitting = self.inner.emitting.lock();
            match emitting.iter_mut().find(|e| e.thread == thread) {
                Some(emission) => {
                    // In a callback: it finishes first.
                    match &mut emission.from_hooks {
                        Some(from_hooks) => {
                            from_hooks.push_back((pending.into(), hooks));
                            return;
                        }
                        None => emission.pending.append(&mut pending),
                    }
                    None
                }
                None => {
                    let first = pending.pop_front();
                    emitting.push(Emission {
                        thread,
                        from_hooks: None,
                        pending,
                    });
                    first
                }
            }
        };
        let mut panic = DeferredPanic::default();
        // It may hold the last reference to a hook.
        panic.run(|| drop(hooks));
        if let Some(event) = first {
            self.deliver_public(event, &mut panic);
            self.deliver_pending(&mut panic);
        }
        panic.resume();
    }

    fn call_hooks(events: &[DocDiff], hooks: HookCalls, panic: &mut DeferredPanic) {
        let HookCalls { calls, managers } = hooks;
        for (i, hook) in calls {
            let event = &events[i];
            let _reply = reply_scope(event.undone_by);
            let changes: SmallVec<[&ContainerDiff; 4]> = event.diff.iter().collect();
            panic.run(|| {
                hook(Some(DiffEvent {
                    current_target: None,
                    events: &changes,
                    event_meta: event,
                }))
            });
        }
        // It may hold the last reference to a hook.
        panic.run(|| drop(managers));
    }

    /// Call hooks while the returned guard lives. `None` if this thread is in one already.
    pub(crate) fn run_hooks(&self) -> Option<RunningHooks<'_>> {
        let thread = crate::sync::thread_mark();
        let mut emitting = self.inner.emitting.lock();
        let emission = emitting.iter_mut().find(|e| e.thread == thread);
        let is_outer = emission.is_none();
        match emission {
            Some(emission) if emission.from_hooks.is_some() => return None,
            Some(emission) => emission.from_hooks = Some(VecDeque::new()),
            None => emitting.push(Emission {
                thread,
                from_hooks: Some(VecDeque::new()),
                pending: VecDeque::new(),
            }),
        }
        Some(RunningHooks {
            observer: self,
            events: Vec::new(),
            is_outer,
        })
    }

    fn with_emission<R>(&self, f: impl FnOnce(&mut Emission) -> R) -> R {
        let thread = crate::sync::thread_mark();
        let mut emitting = self.inner.emitting.lock();
        let emission = emitting.iter_mut().find(|e| e.thread == thread);
        f(emission.expect("this thread is emitting"))
    }

    /// Deliver what this thread's callbacks committed, and end the emission.
    fn deliver_pending(&self, panic: &mut DeferredPanic) {
        let thread = crate::sync::thread_mark();
        loop {
            let event = {
                let mut emitting = self.inner.emitting.lock();
                let i = emitting
                    .iter()
                    .position(|e| e.thread == thread)
                    .expect("this thread is emitting");
                let Some(event) = emitting[i].pending.pop_front() else {
                    emitting.swap_remove(i);
                    return;
                };
                event
            };
            self.deliver_public(event, panic);
        }
    }

    fn deliver_public(&self, event: DocDiff, panic: &mut DeferredPanic) {
        self.inner.public_order.deliver(
            event,
            &|event| self.recipients(event),
            &mut |event, recipients| {
                match &recipients {
                    Some(recipients) => self.emit_to(&event, recipients, panic),
                    None => self.emit_inner(&event, panic),
                }
                // It may hold the last reference to a callback.
                panic.run(|| drop(recipients));
            },
        );
    }

    /// The changes of `event` for each subscribed container.
    fn container_changes(&self, event: &DocDiff) -> FxHashMap<ContainerIdx, EventIndexes> {
        let mut changes: FxHashMap<ContainerIdx, EventIndexes> = Default::default();
        if self.inner.container_subs.is_empty_fast() {
            return changes;
        }
        // Resolve ancestors BEFORE locking `container_subs` so `container_subs`'s mutex
        // stays a leaf lock and never nests over `arena` / `kv` / `change_store`.
        let mut candidates: SmallVec<[(usize, ContainerIdx); 8]> = SmallVec::new();
        for (diff_idx, container_diff) in event.diff.iter().enumerate() {
            self.arena
                .with_ancestors(container_diff.idx, |ancestor, _| {
                    candidates.push((diff_idx, ancestor));
                });
        }
        if !candidates.is_empty() {
            self.inner
                .container_subs
                .with_included_checker(|may_include| {
                    for (diff_idx, ancestor) in candidates {
                        if may_include(&ancestor) {
                            changes.entry(ancestor).or_default().push(diff_idx);
                        }
                    }
                });
        }
        changes
    }

    fn recipients(&self, event: &DocDiff) -> Recipients {
        let changes = self.container_changes(event).into_iter();
        Recipients {
            containers: changes
                .map(|(idx, diffs)| (idx, diffs, self.inner.container_subs.snapshot(&idx)))
                .collect(),
            root: self.inner.root_subs.snapshot(&()),
        }
    }

    fn call_container(
        &self,
        callback: &Subscriber,
        idx: ContainerIdx,
        at: &[usize],
        event: &DocDiff,
    ) {
        let changes: SmallVec<[&ContainerDiff; 1]> = at.iter().map(|i| &event.diff[*i]).collect();
        callback(DiffEvent {
            current_target: Some(self.arena.get_container_id(idx).unwrap()),
            events: &changes,
            event_meta: event,
        });
    }

    fn call_root(callback: &Subscriber, event: &DocDiff) {
        let changes: SmallVec<[&ContainerDiff; 4]> = event.diff.iter().collect();
        callback(DiffEvent {
            current_target: None,
            events: &changes,
            event_meta: event,
        });
    }

    /// Deliver an event that was left for this thread. A subscriber panic is raised after
    /// draining.
    fn emit_to(&self, event: &DocDiff, recipients: &Recipients, panic: &mut DeferredPanic) {
        let _reply = reply_scope(event.undone_by);
        for (idx, at, subscribers) in &recipients.containers {
            panic.run(|| subscribers.call(&mut |x| self.call_container(x, *idx, at, event)));
        }
        panic.run(|| recipients.root.call(&mut |x| Self::call_root(x, event)));
    }

    /// Run without the queue lock. A subscriber panic is raised after draining.
    fn emit_inner(&self, event: &DocDiff, panic: &mut DeferredPanic) {
        if self.has_no_public_subscriber() {
            return;
        }
        let _reply = reply_scope(event.undone_by);
        for (idx, at) in self.container_changes(event) {
            panic.run(|| {
                self.inner
                    .container_subs
                    .retain(&idx, &mut |callback| {
                        self.call_container(callback, idx, &at, event);
                        true
                    })
                    .unwrap()
            });
        }
        panic.run(|| {
            self.inner
                .root_subs
                .retain(&(), &mut |callback| {
                    Self::call_root(callback, event);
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
