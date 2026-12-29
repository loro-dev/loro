//! A document's callbacks may use the document, on one thread and on several. None of
//! this may hang. See context/callback-panics.md.
#![cfg(not(loom))]

use loro::{ExportMode, Frontiers, InnerUndoManager, LoroDoc};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

/// Run `f` on its own thread and fail if it does not return.
fn must_return(name: &str, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("deadlock: {name}"),
        _ => thread.join().unwrap(),
    }
}

fn update(peer: u64) -> Vec<u8> {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc.get_text("t").insert(0, "b").unwrap();
    doc.export(ExportMode::all_updates()).unwrap()
}

fn assert_replica(doc: &LoroDoc) {
    let replica = LoroDoc::new();
    replica
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(replica.get_deep_value(), doc.get_deep_value());
}

type Action = (&'static str, fn(&LoroDoc, &InnerUndoManager));

const ACTIONS: &[Action] = &[
    ("insert", |doc, _| doc.get_text("t").insert(0, "c").unwrap()),
    ("commit", |doc, _| doc.commit()),
    ("import", |doc, _| {
        doc.import(&update(77)).unwrap();
    }),
    ("export", |doc, _| {
        doc.export(ExportMode::Snapshot).unwrap();
    }),
    ("undo", |_, undo| {
        undo.undo().unwrap();
    }),
    ("checkout", |doc, _| {
        doc.checkout(&Frontiers::default()).unwrap();
        doc.try_checkout_to_latest().unwrap();
    }),
    ("fork", |doc, _| {
        doc.fork();
    }),
    ("set_peer_id", |doc, _| doc.set_peer_id(9).unwrap()),
];

/// Events of an import or a checkout used to be delivered under the transaction lock, so
/// a callback that used the document waited for its own thread.
#[test]
fn event_callbacks_can_use_the_document() {
    for source in ["commit", "import", "import_batch", "checkout", "attach"] {
        for (name, action) in ACTIONS {
            must_return(&format!("{name} in the event of {source}"), move || {
                let doc = LoroDoc::new();
                doc.set_peer_id(1).unwrap();
                doc.get_text("t").insert(0, "a").unwrap();
                doc.commit();
                if source == "attach" {
                    doc.checkout(&Frontiers::default()).unwrap();
                }
                let undo = Arc::new(InnerUndoManager::new(doc.inner()));
                let called = Arc::new(AtomicBool::new(false));
                let (doc2, called2) = (doc.clone(), called.clone());
                let _sub = doc.subscribe_root(Arc::new(move |_| {
                    if !called2.swap(true, Ordering::SeqCst) {
                        // A checked out document is read-only until it is attached.
                        if doc2.is_detached() {
                            doc2.try_checkout_to_latest().unwrap();
                        }
                        action(&doc2, &undo);
                    }
                }));
                match source {
                    "import" => {
                        doc.import(&update(2)).unwrap();
                    }
                    "import_batch" => {
                        doc.import_batch(&[update(2), update(3)]).unwrap();
                    }
                    "checkout" => doc.checkout(&Frontiers::default()).unwrap(),
                    "attach" => doc.try_checkout_to_latest().unwrap(),
                    _ => {
                        doc.get_text("t").insert(0, "x").unwrap();
                        doc.commit();
                    }
                }
                assert!(called.load(Ordering::SeqCst));
                doc.get_text("t").insert(0, "y").unwrap();
                assert_replica(&doc);
            });
        }
    }
}

/// A pre-commit callback runs in the middle of the commit. Using the document there is an
/// error or a panic, not a hang, and the document stays usable.
#[test]
fn pre_commit_callbacks_that_use_the_document_do_not_hang() {
    for (name, action) in ACTIONS {
        must_return(&format!("{name} in pre-commit"), move || {
            let doc = LoroDoc::new();
            let undo = InnerUndoManager::new(doc.inner());
            let once = AtomicBool::new(false);
            let doc2 = doc.clone();
            let _sub = doc.subscribe_pre_commit(Box::new(move |_| {
                if !once.swap(true, Ordering::SeqCst) {
                    action(&doc2, &undo);
                }
                true
            }));
            doc.get_text("t").insert(0, "x").unwrap();
            let _ = catch_unwind(AssertUnwindSafe(|| doc.commit()));
            doc.get_text("t").insert(0, "y").unwrap();
            doc.commit();
            assert_eq!(doc.get_text("t").to_string(), "yx");
            assert_replica(&doc);
        });
    }
}

/// Thread A is inside a callback and then edits. Thread B meanwhile does `other`, which
/// delivers events too. B must not wait for A while it holds what A needs.
fn callback_edits_while(name: &str, hook: bool, other: fn(&LoroDoc, &InnerUndoManager)) {
    must_return(name, move || {
        let doc = LoroDoc::new();
        doc.get_text("t").insert(0, "z").unwrap();
        doc.commit();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        doc.get_text("t").insert(0, "z").unwrap();
        doc.commit();
        let (entered, wait_entered) = mpsc::channel();
        let entered = Mutex::new(Some(entered));
        let doc2 = doc.clone();
        let callback = move || {
            // Not `if let`: that would keep the lock while editing, and B's undo calls this
            // callback too (context/callback-panics.md, "Locks of the application").
            let first = entered.lock().unwrap().take();
            if let Some(entered) = first {
                entered.send(()).unwrap();
                // Give B time to reach its delivery.
                std::thread::sleep(Duration::from_millis(100));
                doc2.get_text("t").insert(0, "c").unwrap();
            }
        };
        let mut sub = None;
        if hook {
            undo.set_on_push(Some(Box::new(move |_, _, _| {
                callback();
                Default::default()
            })));
        } else {
            sub = Some(doc.subscribe_root(Arc::new(move |_| callback())));
        }
        let doc2 = doc.clone();
        let a = std::thread::spawn(move || {
            doc2.get_text("t").insert(0, "a").unwrap();
            doc2.commit();
        });
        wait_entered.recv().unwrap();
        other(&doc, &undo);
        a.join().unwrap();
        drop(sub);
        assert_replica(&doc);
    });
}

#[test]
fn a_callback_can_edit_while_another_thread_delivers() {
    for hook in [false, true] {
        callback_edits_while("import", hook, |doc, _| {
            doc.import(&update(2)).unwrap();
        });
        callback_edits_while("undo", hook, |_, undo| {
            undo.undo().unwrap();
        });
        callback_edits_while("commit", hook, |doc, _| {
            doc.get_text("t").insert(0, "d").unwrap();
            doc.commit();
        });
        callback_edits_while("checkpoint", hook, |_, undo| {
            undo.record_new_checkpoint().unwrap();
        });
    }
}

/// The callbacks of each document write to the other one.
#[test]
fn two_documents_can_sync_in_callbacks_on_two_threads() {
    must_return("two documents", || {
        let (a, b) = (LoroDoc::new(), LoroDoc::new());
        let (a2, b2) = (a.clone(), b.clone());
        let _a = a.subscribe_local_update(Box::new(move |update| {
            b2.import(update).unwrap();
            true
        }));
        let _b = b.subscribe_local_update(Box::new(move |update| {
            a2.import(update).unwrap();
            true
        }));
        // Meet inside the callbacks: each root event waits for the other thread's.
        let barrier = Arc::new(Barrier::new(2));
        let mut subs = Vec::new();
        for doc in [&a, &b] {
            let (barrier, once) = (barrier.clone(), AtomicBool::new(false));
            subs.push(doc.subscribe_root(Arc::new(move |_| {
                if !once.swap(true, Ordering::SeqCst) {
                    barrier.wait();
                }
            })));
        }
        let threads = [a.clone(), b.clone()].map(|doc| {
            std::thread::spawn(move || {
                for _ in 0..200 {
                    doc.get_text("t").insert(0, "x").unwrap();
                    doc.commit();
                }
            })
        });
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(a.get_text("t").len_unicode(), 400);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
    });
}

/// A commit releases the document before its event reaches the undo manager. An undo on
/// another thread then used to work with stacks that lagged behind the document and failed
/// with `OutOfBound` or `UndoInvalidIdSpan`.
#[test]
fn undo_races_with_edits() {
    for all_undo in [true, false] {
        must_return("undo race", move || {
            for _ in 0..40 {
                let doc = LoroDoc::new();
                let undo = InnerUndoManager::new(doc.inner());
                std::thread::scope(|scope| {
                    for i in 0..4 {
                        let (doc, undo) = (&doc, &undo);
                        scope.spawn(move || {
                            for _ in 0..50 {
                                doc.get_text("t").insert(0, "x").unwrap();
                                doc.commit();
                                if all_undo || i == 0 {
                                    undo.undo().unwrap();
                                }
                            }
                        });
                    }
                });
                // Every commit is on the stack, so all of the text can be undone.
                while undo.undo().unwrap() {}
                assert_eq!(doc.get_text("t").to_string(), "");
                while undo.redo().unwrap() {}
                assert_replica(&doc);
            }
        });
    }
}

/// The manager must get the commits of two threads in the order they were applied, also
/// when the thread of the first one is held up in a hook.
#[test]
fn undo_manager_gets_events_in_commit_order() {
    must_return("order", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        let spans = Arc::new(Mutex::new(Vec::new()));
        let (entered, wait_entered) = mpsc::channel();
        let (release, wait_release) = mpsc::channel::<()>();
        let wait_release = Mutex::new(wait_release);
        let entered = Mutex::new(Some(entered));
        let spans2 = spans.clone();
        undo.set_on_push(Some(Box::new(move |_, span, _| {
            spans2.lock().unwrap().push((span.start, span.end));
            // Not under the lock: the hook of the other thread runs meanwhile.
            let first = entered.lock().unwrap().take();
            if let Some(entered) = first {
                entered.send(()).unwrap();
                wait_release.lock().unwrap().recv().unwrap();
            }
            Default::default()
        })));
        let doc2 = doc.clone();
        let first = std::thread::spawn(move || {
            doc2.get_text("t").insert(0, "a").unwrap();
            doc2.commit();
        });
        wait_entered.recv().unwrap();
        // Not held up by the hook on the other thread.
        doc.get_text("t").insert(0, "b").unwrap();
        doc.commit();
        release.send(()).unwrap();
        first.join().unwrap();
        assert_eq!(undo.undo_count(), 2);
        assert_eq!(*spans.lock().unwrap(), [(0, 1), (1, 2)]);
    });
}

fn edit(doc: &LoroDoc, text: &str) {
    doc.get_text("t").insert(0, text).unwrap();
    doc.commit();
}

/// A function that returns true once, on any thread.
fn once() -> impl Fn() -> bool + Send + Sync {
    let done = AtomicBool::new(false);
    move || !done.swap(true, Ordering::SeqCst)
}

/// Sends once when called, and waits a little for the other thread to go on.
fn signal() -> (impl Fn() + Send + Sync, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let (tx, first) = (Mutex::new(tx), once());
    let send = move || {
        if first() {
            tx.lock().unwrap().send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    (send, rx)
}

/// Subscribers of an undo's commit used to run while the undo kept other writers out, so
/// two documents that forward their updates to each other waited for one another.
#[test]
fn two_mirrored_documents_can_undo_on_two_threads() {
    type Op = fn(&LoroDoc, &InnerUndoManager);
    let ops: [Op; 2] = [
        |_, undo| {
            undo.undo().unwrap();
        },
        |doc, undo| {
            doc.get_text("t").insert(0, "p").unwrap();
            undo.record_new_checkpoint().unwrap();
        },
    ];
    for op in ops {
        must_return("mirrored documents", move || {
            let docs = [LoroDoc::new(), LoroDoc::new()];
            let undos = docs
                .each_ref()
                .map(|doc| InnerUndoManager::new(doc.inner()));
            for doc in &docs {
                edit(doc, "a");
            }
            let meet = Arc::new(Barrier::new(2));
            let _subs = [0, 1].map(|i| {
                let (other, meet, first) = (docs[1 - i].clone(), meet.clone(), once());
                docs[i].subscribe_local_update(Box::new(move |update| {
                    if first() {
                        meet.wait();
                    }
                    other.import(update).unwrap();
                    true
                }))
            });
            std::thread::scope(|scope| {
                for (doc, undo) in docs.iter().zip(&undos) {
                    scope.spawn(move || op(doc, undo));
                }
            });
            docs.iter().for_each(assert_replica);
        });
    }
}

/// `undo` in a pre-commit callback would wait for the commit it runs in, or for an undo
/// on another thread that waits for this commit.
#[test]
fn undo_in_a_pre_commit_callback_is_an_error() {
    must_return("undo in pre-commit", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        edit(&doc, "a");
        let (entered, wait_entered) = signal();
        let (undo2, first) = (undo.clone(), once());
        let _sub = doc.subscribe_pre_commit(Box::new(move |_| {
            if first() {
                entered();
                assert!(undo2.undo().is_err());
            }
            true
        }));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || edit(&doc2, "b"));
        wait_entered.recv().unwrap();
        assert!(undo.undo().unwrap());
        thread.join().unwrap();
    });
}

/// `on_push` edits, so it waits for the commit of the other thread, whose pre-commit
/// callback asks the manager something.
#[test]
fn a_pre_commit_callback_can_query_a_manager_that_runs_a_hook() {
    must_return("query in pre-commit", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        let (entered, wait_entered) = signal();
        let (doc2, first) = (doc.clone(), once());
        undo.set_on_push(Some(Box::new(move |_, _, _| {
            if first() {
                entered();
                doc2.get_text("t").insert(0, "h").unwrap();
            }
            Default::default()
        })));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || edit(&doc2, "a"));
        wait_entered.recv().unwrap();
        let undo2 = undo.clone();
        let _sub = doc.subscribe_pre_commit(Box::new(move |_| {
            undo2.can_undo();
            true
        }));
        edit(&doc, "b");
        thread.join().unwrap();
        assert_replica(&doc);
    });
}

/// The application keeps its manager in a mutex that its callback takes as well. Asking
/// the manager something must not wait for that callback.
#[test]
fn queries_do_not_wait_for_a_callback() {
    must_return("query", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(Mutex::new(InnerUndoManager::new(doc.inner())));
        edit(&doc, "a");
        doc.set_detached_editing(true);
        let (entered, wait_entered) = signal();
        let undo2 = undo.clone();
        let _sub = doc.subscribe_peer_id_change(Box::new(move |_| {
            entered();
            undo2.lock().unwrap().can_undo();
            true
        }));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || doc2.checkout(&Frontiers::default()).unwrap());
        wait_entered.recv().unwrap();
        undo.lock().unwrap().can_undo();
        thread.join().unwrap();
    });
}

/// In detached editing a checkout also changes the peer id. Its event comes first, and a
/// callback that panics does not lose it.
#[test]
fn a_checkout_event_precedes_its_new_peer_id() {
    let doc = LoroDoc::new();
    edit(&doc, "a");
    let undo = InnerUndoManager::new(doc.inner());
    doc.set_detached_editing(true);
    let events = Arc::new(Mutex::new(Vec::new()));
    let (events2, doc2) = (events.clone(), doc.clone());
    let _events = doc.subscribe_root(Arc::new(move |event| {
        events2
            .lock()
            .unwrap()
            .push(format!("{:?}", event.triggered_by));
    }));
    let _peer = doc.subscribe_peer_id_change(Box::new(move |_| {
        edit(&doc2, "z");
        panic!("user panic");
    }));
    assert!(catch_unwind(AssertUnwindSafe(|| doc.checkout(&Frontiers::default()))).is_err());
    assert_eq!(*events.lock().unwrap(), ["Checkout", "Local"]);
    // The manager already followed the peer id when the callback made its edit.
    assert_eq!(undo.undo_count(), 1);
}

#[test]
fn an_edit_in_the_attach_event_can_be_undone() {
    let doc = LoroDoc::new();
    edit(&doc, "a");
    let undo = InnerUndoManager::new(doc.inner());
    doc.set_detached_editing(true);
    doc.checkout(&Frontiers::default()).unwrap();
    let (doc2, first) = (doc.clone(), once());
    let _sub = doc.subscribe_root(Arc::new(move |_| {
        if first() {
            edit(&doc2, "b");
        }
    }));
    doc.try_checkout_to_latest().unwrap();
    assert_eq!(doc.get_text("t").to_string(), "ba");
    assert!(undo.undo().unwrap());
    assert_eq!(doc.get_text("t").to_string(), "a");
}

#[test]
fn the_manager_ends_up_with_the_peer_of_the_document() {
    must_return("peer order", || {
        // Two threads.
        let doc = LoroDoc::new();
        let (entered, wait_entered) = signal();
        let _slow = doc.subscribe_peer_id_change(Box::new(move |_| {
            entered();
            true
        }));
        let undo = InnerUndoManager::new(doc.inner());
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || doc2.set_peer_id(2).unwrap());
        wait_entered.recv().unwrap();
        doc.set_peer_id(3).unwrap();
        thread.join().unwrap();
        assert_eq!(undo.peer(), 3);

        // Changes made in the callback.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (doc2, seen2) = (doc.clone(), seen.clone());
        let _nested = doc.subscribe_peer_id_change(Box::new(move |id| {
            seen2.lock().unwrap().push(id.peer);
            if id.peer == 5 {
                doc2.set_peer_id(6).unwrap();
                doc2.set_peer_id(7).unwrap();
            }
            true
        }));
        doc.set_peer_id(5).unwrap();
        assert_eq!(*seen.lock().unwrap(), [5, 6, 7]);
        assert_eq!(undo.peer(), 7);
    });
}

/// `set_peer_id` in the middle of another thread's undo made the undo fail.
#[test]
fn undo_races_with_peer_changes() {
    must_return("peer race", || {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        std::thread::scope(|scope| {
            for i in 0..3u64 {
                let (doc, undo) = (&doc, &undo);
                scope.spawn(move || {
                    for n in 0..300 {
                        edit(doc, "x");
                        match i {
                            0 => doc.set_peer_id(n + 10).unwrap(),
                            _ => {
                                undo.undo().unwrap();
                            }
                        }
                    }
                });
            }
        });
        assert_eq!(undo.peer(), doc.peer_id());
        assert_replica(&doc);
    });
}

/// A callback that panics during an undo used to leave the undo out of the stacks: its redo
/// step was lost, and the next undo also reverted the undo itself.
#[test]
fn a_panicking_callback_keeps_the_undo_history() {
    for local_update in [true, false] {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        edit(&doc, "a");
        edit(&doc, "b");
        let sub = if local_update {
            doc.subscribe_local_update(Box::new(|_| panic!("user panic")))
        } else {
            doc.subscribe_root(Arc::new(|_| panic!("user panic")))
        };
        assert!(catch_unwind(AssertUnwindSafe(|| undo.undo())).is_err());
        drop(sub);
        assert_eq!(doc.get_text("t").to_string(), "a");
        assert_eq!((undo.undo_count(), undo.redo_count()), (1, 1));
        edit(&doc, "c");
        undo.undo().unwrap();
        assert_eq!(doc.get_text("t").to_string(), "a");
    }
}

/// `diff` turned the events off and gave the document back before it turned them on again.
/// Also, one `diff` after the other must not keep the edits of another thread waiting.
#[test]
fn commits_during_a_diff_keep_their_events() {
    must_return("diff", || {
        let doc = LoroDoc::new();
        edit(&doc, "a");
        let head = doc.state_frontiers();
        let events = Arc::new(AtomicUsize::new(0));
        let events2 = events.clone();
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            events2.fetch_add(1, Ordering::SeqCst);
        }));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    doc.diff(&Frontiers::default(), &head).unwrap();
                }
            });
            for _ in 0..300 {
                edit(&doc, "x");
            }
            stop.store(true, Ordering::SeqCst);
        });
        assert_eq!(events.load(Ordering::SeqCst), 300);
    });
}

/// Each event starts at the version where the one before ended.
#[test]
fn events_of_several_threads_arrive_in_order() {
    must_return("event order", || {
        for _ in 0..50 {
            let doc = LoroDoc::new();
            let last = Arc::new(Mutex::new((Frontiers::default(), 0)));
            let last2 = last.clone();
            let _sub = doc.inner().subscribe_root(Arc::new(move |event| {
                let mut last = last2.lock().unwrap();
                assert_eq!(last.0, event.event_meta.from);
                last.0 = event.event_meta.to.clone();
                last.1 += 1;
            }));
            std::thread::scope(|scope| {
                for i in 0..4 {
                    let doc = &doc;
                    scope.spawn(move || {
                        for n in 0..10 {
                            if i % 2 == 0 {
                                edit(doc, "x");
                            } else {
                                doc.import(&update(100 * i + n)).unwrap();
                            }
                        }
                    });
                }
            });
            assert_eq!(last.lock().unwrap().0, doc.oplog_frontiers());
        }
    });
}

#[test]
fn clear_covers_edits_whose_event_is_on_its_way() {
    must_return("clear", || {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        let other = InnerUndoManager::new(doc.inner());
        let (entered, wait_entered) = signal();
        other.set_on_push(Some(Box::new(move |_, _, _| {
            entered();
            Default::default()
        })));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || edit(&doc2, "a"));
        wait_entered.recv().unwrap();
        edit(&doc, "b");
        undo.clear();
        thread.join().unwrap();
        assert_eq!(undo.undo_count(), 0);
        edit(&doc, "c");
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_text("t").to_string(), "ba");
    });
}

/// Hooks used to run while the manager was borrowed.
#[test]
fn hooks_can_use_their_manager() {
    must_return("hooks", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        let (undo2, doc2, first) = (undo.clone(), doc.clone(), once());
        undo.set_on_push(Some(Box::new(move |_, _, _| {
            if first() {
                assert!(undo2.undo().unwrap());
                doc2.set_peer_id(8).unwrap();
                undo2.set_on_pop(None);
            }
            Default::default()
        })));
        edit(&doc, "a");
        assert_eq!(doc.get_text("t").to_string(), "");
        assert_eq!(undo.peer(), 8);
        edit(&doc, "b");
        assert!(undo.undo().unwrap());
        assert!(undo.redo().unwrap());
        assert_eq!(doc.get_text("t").to_string(), "b");

        // Dropping a hook can run user code too.
        struct CommitOnDrop(LoroDoc);
        impl Drop for CommitOnDrop {
            fn drop(&mut self) {
                self.0.commit();
            }
        }
        let guard = CommitOnDrop(doc.clone());
        undo.set_on_push(Some(Box::new(move |_, _, _| {
            let _ = &guard;
            Default::default()
        })));
        doc.get_text("t").insert(0, "c").unwrap();
        undo.set_on_push(None);
        assert_eq!(undo.undo_count(), 2);
    });
}

/// While another thread is in a hook or keeps importing, the calls on the manager must act on
/// the edits made before and after them, not on whatever was delivered so far.
#[test]
fn manager_settings_apply_to_the_right_edits() {
    must_return("settings", || {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        let other = InnerUndoManager::new(doc.inner());
        let (entered, wait_entered) = mpsc::channel();
        let (release, wait_release) = mpsc::channel::<()>();
        let (entered, wait_release) = (Mutex::new(entered), Mutex::new(wait_release));
        let first = once();
        other.set_on_push(Some(Box::new(move |_, _, _| {
            if first() {
                entered.lock().unwrap().send(()).unwrap();
                wait_release.lock().unwrap().recv().unwrap();
            }
            Default::default()
        })));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || {
            doc2.get_map("m").insert("k", 1).unwrap();
            doc2.commit();
        });
        wait_entered.recv().unwrap();
        assert_eq!(undo.undo_count(), 1);
        undo.pause();
        edit(&doc, "paused");
        undo.resume();
        assert_eq!(undo.undo_count(), 1);
        edit(&doc, "a");
        assert_eq!(undo.undo_count(), 2);
        undo.group_start().unwrap();
        edit(&doc, "b");
        edit(&doc, "c");
        undo.group_end();
        assert_eq!(undo.undo_count(), 3);
        undo.undo().unwrap();
        assert_eq!(doc.get_text("t").to_string(), "apaused");
        release.send(()).unwrap();
        thread.join().unwrap();
    });
}

/// An app that writes a derived value whenever the text changes keeps its redo steps.
#[test]
fn a_subscriber_that_writes_after_an_undo_keeps_the_redo_step() {
    for commit in [true, false] {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        let doc2 = doc.clone();
        let _sub = doc.subscribe(
            &loro::ContainerTrait::id(&doc.get_text("t")),
            Arc::new(move |_| {
                let len = doc2.get_text("t").len_unicode() as i64;
                doc2.get_map("m").insert("len", len).unwrap();
                if commit {
                    doc2.commit();
                }
            }),
        );
        edit(&doc, "a");
        edit(&doc, "b");
        while undo.undo().unwrap() {}
        assert_eq!(doc.get_text("t").to_string(), "");
        while undo.redo().unwrap() {}
        assert_eq!(doc.get_text("t").to_string(), "ba");
        assert_replica(&doc);
    }
}

/// The thread that is first in a slow callback must not deliver the events of a busy thread
/// for as long as that one goes on.
#[test]
fn a_thread_is_not_stuck_with_the_events_of_others() {
    must_return("stuck", || {
        let doc = LoroDoc::new();
        let (entered, wait_entered) = signal();
        let seen = Arc::new(AtomicUsize::new(0));
        let seen2 = seen.clone();
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            entered();
            std::thread::sleep(Duration::from_millis(1));
            seen2.fetch_add(1, Ordering::SeqCst);
        }));
        let doc2 = doc.clone();
        let first = std::thread::spawn(move || edit(&doc2, "a"));
        wait_entered.recv().unwrap();
        let mut commits = 1;
        while !first.is_finished() {
            edit(&doc, "b");
            commits += 1;
            assert!(commits < 5000, "the first commit does not return");
        }
        first.join().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), commits);
    });
}

/// Undo in a hook sees what the hook and the document did before.
#[test]
fn undo_in_a_hook_uses_the_current_history() {
    must_return("undo in a hook", || {
        let doc = LoroDoc::new();
        let undo = Arc::new(InnerUndoManager::new(doc.inner()));
        for text in ["c", "b", "a"] {
            edit(&doc, text);
        }
        let (undo2, doc2, first) = (undo.clone(), doc.clone(), once());
        undo.set_on_push(Some(Box::new(move |_, _, _| {
            if first() {
                edit(&doc2, "hook");
                for _ in 0..3 {
                    undo2.undo().unwrap();
                }
                undo2.redo().unwrap();
            }
            Default::default()
        })));
        edit(&doc, "x");
        assert_eq!(doc.get_text("t").to_string(), "abc");
        while undo.redo().unwrap() {}
        assert_eq!(doc.get_text("t").to_string(), "hookxabc");
        while undo.undo().unwrap() {}
        assert_eq!(doc.get_text("t").to_string(), "");
    });
}

/// The thread that undoes may commit what another thread has just written. That is a step of
/// its own, not a part of the undo.
#[test]
fn an_undo_does_not_take_in_the_edits_of_another_thread() {
    for commit in [true, false] {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        edit(&doc, "a");
        let doc2 = doc.clone();
        let first = once();
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            if first() {
                let doc3 = doc2.clone();
                std::thread::spawn(move || doc3.get_text("t").insert(0, "x").unwrap())
                    .join()
                    .unwrap();
                if commit {
                    doc2.commit();
                }
            }
        }));
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_text("t").to_string(), "x");
        doc.commit();
        assert_eq!(undo.undo_count(), 1, "commit in the callback: {commit}");
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_text("t").to_string(), "");
        assert_replica(&doc);
    }
}

/// The counters start again at 0 for a new peer, so its first item looks like that of the old
/// peer. What a hook returns late must not end up there.
#[test]
fn a_late_hook_of_the_old_peer_leaves_the_new_history_alone() {
    must_return("late hook", || {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let undo = InnerUndoManager::new(doc.inner());
        let (entered, wait_entered) = mpsc::channel();
        let (release, wait_release) = mpsc::channel::<()>();
        let (entered, wait_release) = (Mutex::new(entered), Mutex::new(wait_release));
        let calls = AtomicUsize::new(0);
        undo.set_on_push(Some(Box::new(move |_, _, _| {
            let call = calls.fetch_add(1, Ordering::SeqCst) as i64;
            if call == 0 {
                entered.lock().unwrap().send(()).unwrap();
                wait_release.lock().unwrap().recv().unwrap();
            }
            let mut meta = loro::UndoItemMeta::new();
            meta.set_value(call.into());
            meta
        })));
        let doc2 = doc.clone();
        let thread = std::thread::spawn(move || edit(&doc2, "a"));
        wait_entered.recv().unwrap();
        doc.set_peer_id(2).unwrap();
        edit(&doc, "b");
        release.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(undo.top_undo_value(), Some(1.into()));
    });
}

/// Make an edit on another thread and keep that thread in a callback until the returned
/// function is called.
fn hold_a_callback(doc: &LoroDoc, origin: &'static str) -> impl FnOnce() {
    let (entered, wait_entered) = mpsc::channel();
    let (release, wait_release) = mpsc::channel::<()>();
    let (entered, wait_release) = (Mutex::new(entered), Mutex::new(wait_release));
    let id = loro::ContainerTrait::id(&doc.get_map("slow"));
    let sub = doc.subscribe(
        &id,
        Arc::new(move |_| {
            entered.lock().unwrap().send(()).unwrap();
            wait_release.lock().unwrap().recv().unwrap();
        }),
    );
    let doc = doc.clone();
    let thread = std::thread::spawn(move || {
        let slow = doc.get_map("slow");
        slow.insert("calls", slow.len() as i64 + 1).unwrap();
        slow.insert(&format!("{}", slow.len()), 1).unwrap();
        doc.set_next_commit_origin(origin);
        doc.commit();
    });
    wait_entered.recv().unwrap();
    move || {
        release.send(()).unwrap();
        thread.join().unwrap();
        drop(sub);
    }
}

/// Write a new revision for each local change of the text.
fn write_revisions(doc: &LoroDoc, commit: bool) -> loro::Subscription {
    let (doc2, revision) = (doc.clone(), AtomicUsize::new(0));
    let id = loro::ContainerTrait::id(&doc.get_text("t"));
    doc.subscribe(
        &id,
        Arc::new(move |event| {
            if event.triggered_by == loro::EventTriggerKind::Local {
                let revision = revision.fetch_add(1, Ordering::SeqCst) as i64;
                doc2.get_map("m").insert("revision", revision).unwrap();
                if commit {
                    doc2.commit();
                }
            }
        }),
    )
}

/// What a subscriber writes in reply to an undo is no new edit, whatever happens meanwhile:
/// the redo steps stay.
#[test]
fn replies_to_an_undo_never_clear_the_redo_steps() {
    type Meanwhile = fn(&LoroDoc) -> loro::Subscription;
    let excluded_commit: Meanwhile = |doc| {
        let doc2 = doc.clone();
        let id = loro::ContainerTrait::id(&doc.get_text("t"));
        doc.subscribe(
            &id,
            Arc::new(move |_| {
                doc2.get_map("log").insert("n", 1).unwrap();
                doc2.set_next_commit_origin("excluded");
                doc2.commit();
            }),
        )
    };
    let import: Meanwhile = |doc| {
        let (doc2, peer) = (doc.clone(), AtomicUsize::new(100));
        let id = loro::ContainerTrait::id(&doc.get_text("t"));
        doc.subscribe(
            &id,
            Arc::new(move |event| {
                if event.triggered_by == loro::EventTriggerKind::Local {
                    let remote = LoroDoc::new();
                    let peer = peer.fetch_add(1, Ordering::SeqCst);
                    remote.set_peer_id(peer as u64).unwrap();
                    edit(&remote, "R");
                    let updates = remote.export(ExportMode::all_updates()).unwrap();
                    doc2.import(&updates).unwrap();
                }
            }),
        )
    };
    for meanwhile in [excluded_commit, import] {
        for commit in [true, false] {
            let doc = LoroDoc::new();
            let undo = InnerUndoManager::new(doc.inner());
            undo.add_exclude_origin_prefix("excluded");
            let _first = meanwhile(&doc);
            let _second = write_revisions(&doc, commit);
            for _ in 0..3 {
                edit(&doc, "a");
            }
            // A step that a later reply overwrote has no effect, so its undo returns false.
            while undo.undo_count() > 0 {
                undo.undo().unwrap();
            }
            assert_eq!(doc.get_text("t").to_string().matches('a').count(), 0);
            while undo.redo_count() > 0 {
                undo.redo().unwrap();
            }
            assert_eq!(doc.get_text("t").to_string().matches('a').count(), 3);
            assert_replica(&doc);
        }
    }
}

/// Also if another thread delivers the event of the undo.
#[test]
fn a_reply_on_another_thread_belongs_to_the_undo() {
    for commit in [true, false] {
        must_return("reply on another thread", move || {
            let doc = LoroDoc::new();
            let undo = InnerUndoManager::new(doc.inner());
            undo.add_exclude_origin_prefix("excluded");
            edit(&doc, "a");
            let _sub = write_revisions(&doc, commit);
            let release = hold_a_callback(&doc, "excluded");
            assert!(undo.undo().unwrap());
            release();
            doc.commit();
            assert_eq!((undo.undo_count(), undo.redo_count()), (0, 1));
            assert!(undo.redo().unwrap());
            assert_eq!(doc.get_text("t").to_string(), "a");
        });
    }
}

/// And if another thread commits the reply, or undoes at the same time.
#[test]
fn replies_stay_replies_with_several_threads() {
    for other_undoes in [true, false] {
        must_return("replies", move || {
            for _ in 0..30 {
                let doc = LoroDoc::new();
                let undo = InnerUndoManager::new(doc.inner());
                let _sub = write_revisions(&doc, false);
                for _ in 0..8 {
                    edit(&doc, "a");
                }
                doc.commit();
                std::thread::scope(|scope| {
                    for i in 0..2 {
                        let (doc, undo) = (&doc, &undo);
                        scope.spawn(move || {
                            for _ in 0..8 {
                                if i == 0 || other_undoes {
                                    undo.undo().unwrap();
                                } else {
                                    doc.commit();
                                }
                            }
                        });
                    }
                });
                while undo.redo().unwrap() {}
                assert_eq!(doc.get_text("t").to_string(), "aaaaaaaa");
                assert_replica(&doc);
            }
        });
    }
}

/// The counters start again for a new peer: its item is not the step that is replied to.
#[test]
fn a_reply_does_not_join_a_step_of_a_new_peer() {
    must_return("new peer", || {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let undo = InnerUndoManager::new(doc.inner());
        edit(&doc, "a");
        undo.undo().unwrap();
        let (doc2, first) = (doc.clone(), once());
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            if first() {
                let doc3 = doc2.clone();
                std::thread::spawn(move || {
                    doc3.set_peer_id(2).unwrap();
                    for text in ["x", "y", "z"] {
                        edit(&doc3, text);
                    }
                })
                .join()
                .unwrap();
                doc2.get_map("m").insert("revision", 1).unwrap();
                doc2.commit();
            }
        }));
        undo.redo().unwrap();
        assert_eq!(undo.undo_count(), 3);
        undo.undo().unwrap();
        assert_eq!(doc.get_text("t").to_string(), "yxa");
        assert!(doc.get_map("m").get("revision").is_some());
    });
}

/// An event that waits for a callback on another thread goes to those who were subscribed when
/// `commit` returned, not to those who are when it is delivered.
#[test]
fn a_late_event_reaches_the_subscribers_of_its_commit() {
    must_return("late event", || {
        let doc = LoroDoc::new();
        let release = hold_a_callback(&doc, "");
        let count = || {
            let count = Arc::new(AtomicUsize::new(0));
            let count2 = count.clone();
            let id = loro::ContainerTrait::id(&doc.get_text("t"));
            let sub = doc.subscribe(
                &id,
                Arc::new(move |_| {
                    count2.fetch_add(1, Ordering::SeqCst);
                }),
            );
            (count, sub)
        };
        let (before, sub) = count();
        edit(&doc, "a");
        drop(sub);
        // It reads the text with the edit, so the event would apply it a second time.
        let (after, _sub) = count();
        release();
        assert_eq!(before.load(Ordering::SeqCst), 1);
        assert_eq!(after.load(Ordering::SeqCst), 0);
        edit(&doc, "b");
        assert_eq!(before.load(Ordering::SeqCst), 1);
        assert_eq!(after.load(Ordering::SeqCst), 1);
    });
}

/// A reply that comes after an import must not make the step count the import twice.
#[test]
fn a_reply_after_an_import_keeps_the_positions_of_the_step() {
    let doc = LoroDoc::new();
    let undo = InnerUndoManager::new(doc.inner());
    edit(&doc, "0123456789");
    undo.record_new_checkpoint().unwrap();
    doc.get_text("t").insert(5, "ab").unwrap();
    doc.commit();
    let (doc2, first) = (doc.clone(), once());
    let _sub = doc.subscribe_root(Arc::new(move |_| {
        if first() {
            let remote = LoroDoc::new();
            remote
                .import(&doc2.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            edit(&remote, "RRR");
            doc2.import(&remote.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            doc2.get_map("m").insert("revision", 1).unwrap();
            doc2.commit();
        }
    }));
    undo.undo().unwrap();
    assert_eq!(doc.get_text("t").to_string(), "RRR0123456789");
    undo.redo().unwrap();
    assert_eq!(doc.get_text("t").to_string(), "RRR01234ab56789");
    undo.undo().unwrap();
    assert_eq!(doc.get_text("t").to_string(), "RRR0123456789");
    assert_replica(&doc);
}

/// A reply that is not committed must not become a part of the next edit, or undoing that edit
/// would revert the derived value too.
#[test]
fn a_pending_reply_is_not_mixed_with_the_next_edit() {
    let doc = LoroDoc::new();
    let undo = InnerUndoManager::new(doc.inner());
    let doc2 = doc.clone();
    let id = loro::ContainerTrait::id(&doc.get_text("t"));
    let _sub = doc.subscribe(
        &id,
        Arc::new(move |_| {
            let len = doc2.get_text("t").len_unicode() as i64;
            doc2.get_map("m").insert("len", len).unwrap();
        }),
    );
    for _ in 0..5 {
        edit(&doc, "abc");
    }
    for _ in 0..3 {
        undo.undo().unwrap();
    }
    doc.get_map("other").insert("title", "x").unwrap();
    doc.commit();
    undo.undo().unwrap();
    assert!(doc.get_map("other").get("title").is_none());
    let len = doc.get_map("m").get("len").unwrap().into_value().unwrap();
    assert_eq!(len, (doc.get_text("t").len_unicode() as i64).into());
}

/// A subscriber that answers every event with a new edit, its own ones included, always leaves
/// one more pending. The undo must not try to commit them all.
#[test]
fn an_undo_returns_although_every_event_gets_a_reply() {
    must_return("endless replies", || {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        edit(&doc, "a");
        let doc2 = doc.clone();
        let _sub = doc.subscribe_root(Arc::new(move |e| {
            if e.triggered_by.is_local() {
                doc2.get_list("log").push(1).unwrap();
            }
        }));
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_text("t").to_string(), "");
        assert!(undo.can_redo());
    });
}

/// While a thread delivers the event of an undo, it may also deliver what another thread wrote
/// to a second document. That is no reply to the undo.
#[test]
fn an_edit_of_another_document_is_no_reply() {
    must_return("two documents", || {
        let docs = [LoroDoc::new(), LoroDoc::new()];
        let undo = InnerUndoManager::new(docs[0].inner());
        edit(&docs[0], "a");
        let [doc, doc2] = docs.clone();
        // Copy "copied" from the second document to the first.
        let _copy = docs[1].subscribe_root(Arc::new(move |_| {
            let value = doc2.get_map("m").get("copied");
            if value.is_some() && doc.get_map("m").get("copied").is_none() {
                doc.get_map("m").insert("copied", 1).unwrap();
                doc.commit();
            }
        }));
        let (doc2, first) = (docs[1].clone(), once());
        // In the event that the undo causes there, let another thread edit it.
        let _slow = docs[1].subscribe_root(Arc::new(move |_| {
            if first() {
                let doc3 = doc2.clone();
                std::thread::spawn(move || {
                    doc3.get_map("m").insert("copied", 1).unwrap();
                    doc3.commit();
                })
                .join()
                .unwrap();
            }
        }));
        let doc2 = docs[1].clone();
        let id = loro::ContainerTrait::id(&docs[0].get_text("t"));
        let _reply = docs[0].subscribe(&id, Arc::new(move |_| edit(&doc2, "reply")));
        undo.undo().unwrap();
        assert!(docs[0].get_map("m").get("copied").is_some());
        assert_eq!(undo.undo_count(), 1);
    });
}

/// A reply can edit the text of the undone step. The older steps, on both stacks, must then
/// find their own text again.
#[test]
fn a_reply_in_the_same_text_moves_the_other_steps() {
    for commit in [true, false] {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        for (pos, s) in ["a", "b", "c"].into_iter().enumerate() {
            doc.get_text("t").insert(pos, s).unwrap();
            doc.commit();
        }
        let is_on = Arc::new(AtomicBool::new(true));
        let (doc2, is_on2) = (doc.clone(), is_on.clone());
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            if is_on2.swap(false, Ordering::SeqCst) {
                doc2.get_text("t").insert(0, "XY").unwrap();
                if commit {
                    doc2.commit();
                }
            }
        }));
        let text = || doc.get_text("t").to_string();
        assert!(undo.undo().unwrap());
        assert_eq!(text(), "XYab");
        assert!(undo.undo().unwrap());
        assert_eq!(text(), "XYa");
        assert!(undo.undo().unwrap());
        assert_eq!(text(), "XY");
        // Now a reply to a redo.
        is_on.store(true, Ordering::SeqCst);
        assert!(undo.redo().unwrap());
        assert_eq!(text(), "XYXYa");
        assert!(undo.redo().unwrap());
        assert_eq!(text(), "XYXYab");
        // The undo of a step takes its reply back.
        assert!(undo.undo().unwrap());
        assert_eq!(text(), "XYXYa");
        assert!(undo.undo().unwrap());
        assert_eq!(text(), "XY");
        assert_replica(&doc);
    }
}

/// What a hook commits is a new edit, also if the undo runs in a subscriber of another undo.
#[test]
fn an_edit_in_a_hook_of_a_nested_undo_is_no_reply() {
    for nested in [false, true] {
        must_return("nested undo", move || {
            let doc = LoroDoc::new();
            let undo = Arc::new(InnerUndoManager::new(doc.inner()));
            edit(&doc, "a");
            edit(&doc, "b");
            let _sub = nested.then(|| {
                let (undo2, first) = (undo.clone(), once());
                doc.subscribe_root(Arc::new(move |_| {
                    if first() {
                        undo2.undo().unwrap();
                    }
                }))
            });
            let (doc2, calls) = (doc.clone(), AtomicUsize::new(0));
            undo.set_on_pop(Some(Box::new(move |_, _, _| {
                // The nested undo comes first.
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    doc2.get_map("m").insert("k", 1).unwrap();
                    doc2.commit();
                }
            })));
            undo.undo().unwrap();
            assert_eq!(undo.redo_count(), 0, "nested: {nested}");
            assert_eq!(undo.undo_count(), if nested { 1 } else { 2 });
        });
    }
}

/// The same with lists.
#[test]
fn a_reply_in_the_same_list_moves_the_other_steps() {
    for movable in [false, true] {
        let doc = LoroDoc::new();
        let undo = InnerUndoManager::new(doc.inner());
        let insert = move |doc: &LoroDoc, pos: usize, value: i64| {
            if movable {
                doc.get_movable_list("l").insert(pos, value).unwrap();
            } else {
                doc.get_list("l").insert(pos, value).unwrap();
            }
            doc.commit();
        };
        let values = |doc: &LoroDoc| {
            let list = if movable {
                doc.get_movable_list("l").get_value()
            } else {
                doc.get_list("l").get_value()
            };
            let list = list.into_list().unwrap();
            list.iter()
                .map(|x| *x.as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        for i in 0..3 {
            insert(&doc, i as usize, i);
        }
        let is_on = Arc::new(AtomicBool::new(true));
        let (doc2, is_on2) = (doc.clone(), is_on.clone());
        let _sub = doc.subscribe_root(Arc::new(move |_| {
            if is_on2.swap(false, Ordering::SeqCst) {
                insert(&doc2, 0, 9);
            }
        }));
        undo.undo().unwrap();
        assert_eq!(values(&doc), [9, 0, 1]);
        undo.undo().unwrap();
        undo.undo().unwrap();
        assert_eq!(values(&doc), [9]);
        is_on.store(true, Ordering::SeqCst);
        undo.redo().unwrap();
        undo.redo().unwrap();
        assert_eq!(values(&doc), [9, 9, 0, 1]);
        undo.undo().unwrap();
        undo.undo().unwrap();
        assert_eq!(values(&doc), [9]);
        assert_replica(&doc);
    }
}

/// `export` and the like first commit what is pending. A subscriber that writes something new
/// for every event always leaves more, so that must not go on until nothing is pending.
#[test]
fn an_implicit_commit_returns_although_every_event_gets_a_reply() {
    type Op = fn(LoroDoc);
    let ops: [(&str, Op); 9] = [
        ("export", |doc| {
            let bytes = doc.export(ExportMode::Snapshot).unwrap();
            let copy = LoroDoc::from_snapshot(&bytes).unwrap();
            assert_eq!(copy.get_text("t").to_string(), "a");
        }),
        ("import", |doc| drop(doc.import(&update(9)).unwrap())),
        ("import_batch", |doc| {
            drop(doc.import_batch(&[update(8), update(9)]).unwrap())
        }),
        ("checkout", |doc| {
            doc.checkout(&Default::default()).unwrap();
            doc.try_checkout_to_latest().unwrap();
        }),
        ("diff", |doc| {
            doc.diff(&Default::default(), &doc.state_frontiers())
                .unwrap();
        }),
        ("revert_to", |doc| {
            doc.revert_to(&Default::default()).unwrap()
        }),
        ("fork", |doc| drop(doc.fork())),
        ("set_peer_id", |doc| doc.set_peer_id(5).unwrap()),
        ("travel_change_ancestors", |doc| {
            doc.commit();
            let ids: Vec<_> = doc.state_frontiers().iter().collect();
            doc.get_text("t").insert(0, "b").unwrap();
            doc.travel_change_ancestors(&ids, &mut |_| std::ops::ControlFlow::Continue(()))
                .unwrap();
        }),
    ];
    for (name, op) in ops {
        must_return(name, move || {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            // Every local commit is announced: the events and the updates have no gap.
            let local_ops = Arc::new(AtomicUsize::new(0));
            let (doc2, local_ops2) = (doc.clone(), local_ops.clone());
            let replies = Arc::new(AtomicUsize::new(0));
            let _sub = doc.subscribe_root(Arc::new(move |e| {
                if e.triggered_by.is_local() {
                    local_ops2.fetch_add(1, Ordering::SeqCst);
                    let _ = doc2
                        .get_map("m")
                        .insert("revision", replies.fetch_add(1, Ordering::SeqCst) as i64);
                }
            }));
            doc.get_text("t").insert(0, "a").unwrap();
            op(doc.clone());
            let seen = local_ops.load(Ordering::SeqCst);
            assert!((1..100).contains(&seen), "{name}: {seen} events");
            // Nothing is held back once the call has returned.
            doc.try_checkout_to_latest().unwrap();
            let before = local_ops.load(Ordering::SeqCst);
            edit(&doc, "c");
            assert_eq!(local_ops.load(Ordering::SeqCst), before + 1, "{name}");
            // The answer to the last event is still pending, so only compare the text.
            let copy = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
            assert_eq!(
                copy.get_text("t").to_string(),
                doc.get_text("t").to_string()
            );
        });
    }
}

/// The updates that `subscribe_local_update` sends must not have a gap when the last commit of
/// such an operation is announced later than the others.
#[test]
fn an_implicit_commit_with_endless_replies_announces_every_commit() {
    must_return("mirror", || {
        let doc = LoroDoc::new();
        let mirror = LoroDoc::new();
        let (doc2, mirror2) = (doc.clone(), mirror.clone());
        let _updates = doc.subscribe_local_update(Box::new(move |bytes| {
            let status = mirror2.import(bytes).unwrap();
            assert!(status.pending.is_none());
            true
        }));
        let revision = AtomicUsize::new(0);
        let _root = doc.subscribe_root(Arc::new(move |_| {
            let revision = revision.fetch_add(1, Ordering::SeqCst) as i64;
            doc2.get_map("m").insert("revision", revision).unwrap();
        }));
        for _ in 0..5 {
            doc.get_text("t").insert(0, "a").unwrap();
            let exported = doc.export(ExportMode::all_updates()).unwrap();
            let copy = LoroDoc::new();
            copy.import(&exported).unwrap();
            assert_eq!(copy.get_deep_value(), mirror.get_deep_value());
            assert_eq!(copy.oplog_vv(), mirror.oplog_vv());
        }
    });
}

/// A thread slows down while too many events wait for a callback. If that callback waits for
/// the thread, slowing down on each commit only makes both slower.
#[test]
fn commits_do_not_crawl_while_a_callback_waits_for_their_thread() {
    must_return("commits under a lock of the app", || {
        let doc = LoroDoc::new();
        let release = hold_a_callback(&doc, "hold");
        let start = Instant::now();
        for _ in 0..60 {
            edit(&doc, "x");
        }
        let elapsed = start.elapsed();
        release();
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
        assert_replica(&doc);
        // Later commits slow down again.
        let release = hold_a_callback(&doc, "hold");
        let start = Instant::now();
        for _ in 0..30 {
            edit(&doc, "x");
        }
        let elapsed = start.elapsed();
        release();
        assert!(elapsed > Duration::from_millis(50), "{elapsed:?}");
        assert_replica(&doc);
    });
}

/// A callback that is only slow does not wait for the threads that commit. They must keep
/// slowing down, or one of them has to deliver a long backlog in its `commit()`.
#[test]
fn commits_slow_down_for_a_slow_callback() {
    for callback_ms in [20, 50, 150] {
        must_return("commits with a slow callback", move || {
            let doc = LoroDoc::new();
            let _root = doc.subscribe_root(Arc::new(move |_| {
                std::thread::sleep(Duration::from_millis(callback_ms));
            }));
            let start = Instant::now();
            let threads: Vec<_> = (0..2)
                .map(|_| {
                    let doc = doc.clone();
                    std::thread::spawn(move || {
                        let mut commits = 0;
                        while start.elapsed() < Duration::from_millis(1000) {
                            edit(&doc, "x");
                            commits += 1;
                        }
                        commits
                    })
                })
                .collect();
            let commits: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
            // Without slowing down there are several hundred.
            assert!(commits < 150, "{callback_ms} ms: {commits}");
        });
    }
}

/// Undo and `revert_to` first commit the replies of a subscriber, also if one reply leads to
/// the next many times. Replies left out would become edits made after the undo.
#[test]
fn undo_and_revert_include_a_long_chain_of_replies() {
    fn chain(replies: usize) -> (LoroDoc, loro::UndoManager, loro::Subscription, Frontiers) {
        let doc = LoroDoc::new();
        let mut undo = loro::UndoManager::new(&doc);
        undo.set_merge_interval(0);
        let list = doc.get_list("l");
        list.push(100).unwrap();
        doc.commit();
        let start = doc.state_frontiers();
        let written = AtomicUsize::new(0);
        let sub = doc.subscribe_root(Arc::new(move |_| {
            let i = written.fetch_add(1, Ordering::SeqCst);
            if i < replies {
                list.push(i as i64).unwrap();
            }
        }));
        doc.get_text("t").insert(0, "x").unwrap();
        (doc, undo, sub, start)
    }
    for replies in [1, 9, 10, 12, 15] {
        must_return("a chain of replies", move || {
            let all: Vec<_> = [100].into_iter().chain(0..replies as i64).collect();
            let items = |doc: &LoroDoc| doc.get_list("l").get_deep_value();

            let (doc, mut undo, _sub, _) = chain(replies);
            assert!(undo.undo().unwrap());
            assert_eq!(items(&doc), all[..replies].to_vec().into(), "{replies}");
            assert!(undo.redo().unwrap());
            assert_eq!(items(&doc), all.into(), "{replies}");

            let (doc, _undo, _sub, start) = chain(replies);
            doc.revert_to(&start).unwrap();
            doc.commit();
            assert_eq!(items(&doc), vec![100].into(), "{replies}");
        });
    }
}

/// More threads do not fill the backlog faster.
#[test]
fn many_threads_slow_down_for_a_slow_callback() {
    must_return("commits of many threads", || {
        let doc = LoroDoc::new();
        let release = hold_a_callback(&doc, "hold");
        let start = Instant::now();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let doc = doc.clone();
                std::thread::spawn(move || {
                    let mut commits = 0;
                    while start.elapsed() < Duration::from_millis(600) {
                        edit(&doc, "x");
                        commits += 1;
                    }
                    commits
                })
            })
            .collect();
        let commits: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        release();
        assert!(commits < 150, "{commits}");
        assert_replica(&doc);
    });
}

/// The same with a pre-commit callback that panics in the last commit: its panic reaches the
/// caller, and the event of that commit still reaches the subscribers.
#[test]
fn a_panic_in_the_last_implicit_commit_does_not_hold_its_event_back() {
    must_return("panic", || {
        let doc = LoroDoc::new();
        let (commits, events) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let commits2 = commits.clone();
        let _pre = doc.subscribe_pre_commit(Box::new(move |_| {
            assert!(
                commits2.fetch_add(1, Ordering::SeqCst) < 10,
                "from the callback"
            );
            true
        }));
        let (doc2, events2) = (doc.clone(), events.clone());
        let _root = doc.subscribe_root(Arc::new(move |_| {
            let n = events2.fetch_add(1, Ordering::SeqCst) as i64;
            doc2.get_map("m").insert("revision", n).unwrap();
        }));
        doc.get_text("t").insert(0, "a").unwrap();
        let export = AssertUnwindSafe(|| doc.export(ExportMode::Snapshot));
        let panic = catch_unwind(export).err().unwrap();
        assert_eq!(panic.downcast_ref(), Some(&"from the callback"));
        assert_eq!(commits.load(Ordering::SeqCst), 16);
        assert_eq!(
            events.load(Ordering::SeqCst),
            commits.load(Ordering::SeqCst)
        );
    });
}

/// The callback of a traversal is user code too: it can edit the document, and a panic in it
/// neither loses an event nor stops later edits.
#[test]
fn the_callback_of_a_traversal_can_edit_and_panic() {
    must_return("travel", || {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        edit(&doc, "a");
        let (commits, events) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let commits2 = commits.clone();
        let _pre = doc.subscribe_pre_commit(Box::new(move |_| {
            commits2.fetch_add(1, Ordering::SeqCst);
            true
        }));
        let (doc2, events2) = (doc.clone(), events.clone());
        let _root = doc.subscribe_root(Arc::new(move |_| {
            let n = events2.fetch_add(1, Ordering::SeqCst) as i64;
            doc2.get_map("m").insert("revision", n).unwrap();
        }));
        doc.get_text("t").insert(0, "b").unwrap();
        let ids = [loro::ID::new(1, 0)];
        let travel = AssertUnwindSafe(|| {
            doc.travel_change_ancestors(&ids, &mut |_| {
                doc.get_text("t").insert(0, "c").unwrap();
                panic!("from the callback")
            })
        });
        assert!(catch_unwind(travel).is_err());
        assert_eq!(
            events.load(Ordering::SeqCst),
            commits.load(Ordering::SeqCst)
        );
        edit(&doc, "d");
        assert_eq!(doc.get_text("t").to_string(), "dcba");
    });
}

/// Subscribe a callback that answers this many local events with an edit it does not commit.
fn reply_times(doc: &LoroDoc, times: usize) -> (loro::Subscription, Arc<AtomicUsize>) {
    let events = Arc::new(AtomicUsize::new(0));
    let (doc2, events2) = (doc.clone(), events.clone());
    let sub = doc.subscribe_root(Arc::new(move |e| {
        if e.triggered_by.is_local() && events2.fetch_add(1, Ordering::SeqCst) < times {
            // Fails if the operation around it has detached the document.
            let _ = doc2.get_text("t").insert(0, "r");
        }
    }));
    (sub, events)
}

/// The check compares the state with the history, so an answer to the last implicit commit must
/// not come in between.
#[test]
fn the_consistency_check_works_with_many_replies() {
    for is_shallow in [false, true] {
        for times in [15, 16, 17, 1000] {
            must_return("check", move || {
                let mut doc = LoroDoc::new();
                edit(&doc, "a");
                if is_shallow {
                    edit(&doc, "b");
                    let mode = ExportMode::shallow_snapshot_owned(doc.oplog_frontiers());
                    doc = LoroDoc::from_snapshot(&doc.export(mode).unwrap()).unwrap();
                }
                doc.get_text("t").insert(0, "c").unwrap();
                let (sub, _) = reply_times(&doc, times);
                doc.check_state_correctness_slow();
                edit(&doc, "d");
                doc.check_state_correctness_slow();
                drop(sub);
                let copy = doc.export(ExportMode::Snapshot).unwrap();
                let copy = LoroDoc::from_snapshot(&copy).unwrap();
                assert_eq!(copy.get_deep_value(), doc.get_deep_value());
            });
        }
    }
}

/// Callers of this public method cannot deliver an event that it holds back.
#[test]
fn the_public_barrier_announces_every_commit() {
    must_return("barrier", || {
        let doc = LoroDoc::new();
        let mirror = LoroDoc::new();
        let mirror2 = mirror.clone();
        let _updates = doc.subscribe_local_update(Box::new(move |bytes| {
            assert!(mirror2.import(bytes).unwrap().pending.is_none());
            true
        }));
        let (_sub, events) = reply_times(&doc, 15);
        doc.get_text("t").insert(0, "a").unwrap();
        let (options, guard) = doc.inner().implicit_commit_then_stop();
        drop(guard);
        doc.inner().renew_txn_if_auto_commit(options);
        assert_eq!(events.load(Ordering::SeqCst), 16);
        edit(&doc, "z");
        assert_eq!(events.load(Ordering::SeqCst), 17);
        assert_eq!(mirror.get_deep_value(), doc.get_deep_value());
    });
}

fn record_peer_ids(doc: &LoroDoc) -> (loro::Subscription, Arc<Mutex<Vec<loro::ID>>>) {
    let ids = Arc::new(Mutex::new(vec![]));
    let ids2 = ids.clone();
    let sub = doc.subscribe_peer_id_change(Box::new(move |id| {
        ids2.lock().unwrap().push(*id);
        true
    }));
    (sub, ids)
}

/// The callback of the last implicit commit runs when the peer id has been changed already. It
/// can change it again, and write with each.
#[test]
fn peer_ids_are_announced_in_order() {
    must_return("peer id", || {
        for round in [1, 15, 16, 17] {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            let (_peer, ids) = record_peer_ids(&doc);
            let events = AtomicUsize::new(0);
            let doc2 = doc.clone();
            let _sub = doc.subscribe_root(Arc::new(move |_| {
                let n = events.fetch_add(1, Ordering::SeqCst) + 1;
                if n == round {
                    edit(&doc2, "r");
                    doc2.set_peer_id(3).unwrap();
                    doc2.set_peer_id(2).unwrap();
                } else if n < round {
                    doc2.get_text("t").insert(0, "r").unwrap();
                }
            }));
            doc.get_text("t").insert(0, "a").unwrap();
            doc.set_peer_id(2).unwrap();
            let id = |peer, counter| loro::ID::new(peer, counter);
            // Up to the 15th round the callback runs before the outer change, and writes with 1.
            let expected = if round < 16 {
                vec![id(3, 0), id(2, 0), id(2, 0)]
            } else if round == 16 {
                vec![id(2, 0), id(3, 0), id(2, 1)]
            } else {
                vec![id(2, 0)]
            };
            assert_eq!(*ids.lock().unwrap(), expected, "round {round}");
        }
    });
}

/// A checkout with detached editing picks a peer id. Its subscriber can write with that and
/// change it, all before the checkout has announced it.
#[test]
fn a_peer_id_that_was_used_is_announced() {
    must_return("checkout", || {
        let doc = LoroDoc::new();
        doc.set_detached_editing(true);
        edit(&doc, "a");
        let old = doc.state_frontiers();
        edit(&doc, "b");
        let (_peer, ids) = record_peer_ids(&doc);
        let used = Arc::new(Mutex::new(0));
        let (doc2, used2) = (doc.clone(), used.clone());
        let _sub = doc.subscribe_root(Arc::new(move |e| {
            if e.triggered_by == loro::EventTriggerKind::Checkout {
                *used2.lock().unwrap() = doc2.peer_id();
                edit(&doc2, "c");
                doc2.set_peer_id(3).unwrap();
            }
        }));
        doc.checkout(&old).unwrap();
        let peers: Vec<_> = ids.lock().unwrap().iter().map(|id| id.peer).collect();
        assert_eq!(peers, [*used.lock().unwrap(), 3]);
        assert_eq!(doc.peer_id(), 3);
    });
}
