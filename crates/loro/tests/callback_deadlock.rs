//! A document's callbacks may use the document, on one thread and on several. None of
//! this may hang. See context/callback-panics.md.
#![cfg(not(loom))]

use loro::{ExportMode, Frontiers, InnerUndoManager, LoroDoc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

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
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| doc.commit()));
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
        let barrier = Arc::new(std::sync::Barrier::new(2));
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
            if let Some(entered) = entered.lock().unwrap().take() {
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
        // Waits until both are recorded.
        assert_eq!(undo.undo_count(), 2);
        first.join().unwrap();
        assert_eq!(*spans.lock().unwrap(), [(0, 1), (1, 2)]);
    });
}
