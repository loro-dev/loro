//! `diff`, `export` and `fork_at` can check the document out at another version for a while.
//! Other threads must not see that, and `revert_to` and `apply_diff` are one step for them.
//! See context/temporary-checkouts.md.
#![cfg(not(loom))]

use loro::{ExportMode, Frontiers, LoroDoc, LoroError, ToJson};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const NEW: &str = "the latest text";

/// Run `f` on its own thread and fail if it does not return.
fn must_return(name: &str, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("deadlock: {name}"),
        _ => thread.join().unwrap(),
    }
}

/// A document whose content at the returned version differs from the latest everywhere.
fn doc_with_history() -> (LoroDoc, Frontiers) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    doc.get_text("t").insert(0, "an old text").unwrap();
    doc.get_map("m").insert("k", 0).unwrap();
    // Enough content that a switch takes a while.
    for i in 0..200 {
        doc.get_map(format!("map{}", i % 20))
            .insert(&i.to_string(), i)
            .unwrap();
    }
    doc.commit();
    let old = doc.state_frontiers();
    let text = doc.get_text("t");
    text.delete(0, text.len_unicode()).unwrap();
    text.insert(0, NEW).unwrap();
    doc.get_map("m").insert("k", 1).unwrap();
    for i in 0..200 {
        doc.get_map(format!("map{}", i % 20))
            .insert(&i.to_string(), -i)
            .unwrap();
    }
    doc.get_list("l").insert(0, 1).unwrap();
    doc.get_tree("tree").create(None).unwrap();
    doc.commit();
    (doc, old)
}

type Switch = (&'static str, fn(&LoroDoc, &Frontiers));

const SWITCHES: &[Switch] = &[
    ("diff", |doc, old| {
        doc.diff(&doc.oplog_frontiers(), old).unwrap();
    }),
    ("shallow snapshot", |doc, old| {
        doc.export(ExportMode::shallow_snapshot(old)).unwrap();
    }),
    ("state only", |doc, old| {
        doc.export(ExportMode::state_only(Some(old))).unwrap();
    }),
    ("snapshot at", |doc, old| {
        doc.export(ExportMode::snapshot_at(old)).unwrap();
    }),
    ("fork_at", |doc, old| {
        doc.fork_at(old).unwrap();
    }),
];

#[test]
fn other_threads_do_not_see_a_temporary_checkout() {
    for &(name, switch) in SWITCHES {
        must_return(name, move || {
            let (doc, old) = doc_with_history();
            let value = doc.get_deep_value();
            let latest = doc.state_frontiers();
            let done = Arc::new(AtomicBool::new(false));
            let switching = {
                let (doc, done) = (doc.clone(), done.clone());
                std::thread::spawn(move || {
                    for _ in 0..300 {
                        switch(&doc, &old);
                    }
                    done.store(true, Ordering::SeqCst);
                })
            };
            while !done.load(Ordering::SeqCst) {
                assert_eq!(doc.get_text("t").to_string(), NEW, "{name}");
                assert_eq!(doc.get_deep_value(), value, "{name}");
                assert_eq!(doc.state_frontiers(), latest, "{name}");
                assert!(!doc.is_detached(), "{name}");
                assert_eq!(doc.fork().get_deep_value(), value, "{name}");
            }
            switching.join().unwrap();
        });
    }
}

#[test]
fn a_detached_document_stays_detached_for_other_threads() {
    must_return("detached", || {
        let (doc, old) = doc_with_history();
        doc.checkout(&old).unwrap();
        let value = doc.get_deep_value();
        let done = Arc::new(AtomicBool::new(false));
        let switching = {
            let (doc, done, old) = (doc.clone(), done.clone(), old.clone());
            std::thread::spawn(move || {
                for _ in 0..300 {
                    doc.diff(&old, &doc.oplog_frontiers()).unwrap();
                }
                done.store(true, Ordering::SeqCst);
            })
        };
        while !done.load(Ordering::SeqCst) {
            assert!(doc.is_detached());
            assert_eq!(doc.get_deep_value(), value);
            assert_eq!(doc.fork().get_deep_value(), value);
        }
        switching.join().unwrap();
    });
}

#[test]
fn readers_get_a_turn_while_another_thread_diffs_in_a_loop() {
    must_return("readers", || {
        let (doc, old) = doc_with_history();
        let done = Arc::new(AtomicBool::new(false));
        let switching: Vec<_> = (0..2)
            .map(|_| {
                let (doc, done, old) = (doc.clone(), done.clone(), old.clone());
                std::thread::spawn(move || {
                    while !done.load(Ordering::SeqCst) {
                        doc.diff(&doc.oplog_frontiers(), &old).unwrap();
                    }
                })
            })
            .collect();
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let doc = doc.clone();
                std::thread::spawn(move || {
                    for _ in 0..300 {
                        assert_eq!(doc.get_text("t").to_string(), NEW);
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        for thread in switching {
            thread.join().unwrap();
        }
    });
}

/// The value without empty root containers: a root that was only looked at is one here, but
/// not in a replica.
fn content(doc: &LoroDoc) -> serde_json::Value {
    let mut value = doc.get_deep_value().to_json_value();
    value.as_object_mut().unwrap().retain(|_, v| {
        !(v.as_str() == Some("")
            || v.as_array().is_some_and(|v| v.is_empty())
            || v.as_object().is_some_and(|v| v.is_empty()))
    });
    value
}

fn assert_replica(doc: &LoroDoc) {
    let replica = LoroDoc::new();
    replica
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(content(&replica), content(doc));
}

/// Run `f` while other threads edit `doc`.
fn while_others_edit(doc: &LoroDoc, f: impl FnOnce()) {
    let done = AtomicBool::new(false);
    let edits = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for i in 0..3u32 {
            let (done, edits) = (&done, &edits);
            s.spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    let tree = doc.get_tree("tree");
                    // Another thread can make a position invalid before it is used.
                    let _ = doc.get_text("t").insert(0, "x");
                    let _ = doc.get_text("t").delete(0, 1);
                    let _ = tree.create(None);
                    doc.get_map("others").insert(&i.to_string(), 1).unwrap();
                    if i == 0 {
                        doc.commit();
                    }
                    edits.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
        }
        // The other threads must also stop if `f` panics.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        done.store(true, Ordering::SeqCst);
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    });
    assert!(edits.load(Ordering::SeqCst) > 0);
}

#[test]
fn revert_to_while_other_threads_edit() {
    must_return("revert_to", || {
        // Few reverts of each document: they get slower with every one that a deleted tree node
        // goes through.
        for _ in 0..30 {
            let (doc, old) = doc_with_history();
            while_others_edit(&doc, || {
                for _ in 0..5 {
                    doc.revert_to(&old).unwrap();
                }
            });
            doc.revert_to(&old).unwrap();
            assert_eq!(doc.get_text("t").to_string(), "an old text");
            assert_replica(&doc);
        }
    });
}

#[test]
fn a_failed_apply_diff_leaves_nothing_while_other_threads_edit() {
    must_return("apply_diff", || {
        let source = LoroDoc::new();
        source.get_text("far").insert(0, "0123456789").unwrap();
        source.commit();
        let a = source.state_frontiers();
        source.get_text("far").insert(10, "!").unwrap();
        for i in 0..20 {
            let map = source.get_map(format!("part{i}"));
            map.insert("k", 1).unwrap();
        }
        source.commit();
        let diff = source.diff(&a, &source.state_frontiers()).unwrap();

        let (doc, _) = doc_with_history();
        while_others_edit(&doc, || {
            for _ in 0..200 {
                assert!(doc.apply_diff(diff.clone()).is_err());
                for i in 0..20 {
                    assert!(doc.get_map(format!("part{i}")).is_empty());
                }
            }
        });
        assert_replica(&doc);
    });
}

/// It does not commit: the caller's pending edits and commit options stay as they are.
#[test]
fn apply_diff_joins_the_pending_edits() {
    let source = LoroDoc::new();
    source.get_text("t").insert(0, "a").unwrap();
    source.commit();
    let diff = source
        .diff(&Frontiers::default(), &source.state_frontiers())
        .unwrap();
    let doc = LoroDoc::new();
    let commits = Arc::new(AtomicUsize::new(0));
    let _sub = doc.subscribe_root({
        let commits = commits.clone();
        Arc::new(move |event| {
            assert_eq!(event.origin, "mine");
            commits.fetch_add(1, Ordering::SeqCst);
        })
    });
    doc.get_map("m").insert("k", 1).unwrap();
    doc.set_next_commit_origin("mine");
    doc.apply_diff(diff).unwrap();
    assert_eq!(commits.load(Ordering::SeqCst), 0);
    doc.commit();
    assert_eq!(commits.load(Ordering::SeqCst), 1);
}

#[test]
fn revert_to_and_apply_diff_fail_in_a_pre_commit_callback() {
    must_return("pre-commit", || {
        let (doc, old) = doc_with_history();
        let diff = doc.diff(&old, &doc.state_frontiers()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let sub = doc.subscribe_pre_commit({
            let (doc, calls) = (doc.clone(), calls.clone());
            Box::new(move |_| {
                for result in [doc.revert_to(&old), doc.apply_diff(diff.clone())] {
                    assert!(matches!(result, Err(LoroError::DuplicatedTransactionError)));
                }
                calls.fetch_add(1, Ordering::SeqCst);
                true
            })
        });
        doc.get_text("t").insert(0, "x").unwrap();
        doc.commit();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        sub.unsubscribe();
        doc.get_text("t").insert(0, "y").unwrap();
        assert_replica(&doc);
    });
}

#[test]
fn subscribers_of_revert_to_may_use_the_document() {
    must_return("subscriber", || {
        let (doc, old) = doc_with_history();
        let _sub = doc.subscribe_root({
            let doc = doc.clone();
            Arc::new(move |_| {
                let other = doc.clone();
                // Another thread can edit, so nothing is locked any more.
                std::thread::spawn(move || other.get_map("m").insert("from", "other").unwrap())
                    .join()
                    .unwrap();
                doc.diff(&Frontiers::default(), &doc.state_frontiers())
                    .unwrap();
            })
        });
        doc.revert_to(&old).unwrap();
        doc.commit();
        assert_eq!(doc.get_text("t").to_string(), "an old text");
        assert_replica(&doc);
    });
}

/// The import of a shallow snapshot without the latest state starts at its root and replays.
#[test]
fn other_threads_do_not_see_the_root_of_an_imported_shallow_snapshot() {
    must_return("import", || {
        let (source, old) = doc_with_history();
        let snapshot = source.export(ExportMode::shallow_snapshot(&old)).unwrap();
        for _ in 0..100 {
            let doc = LoroDoc::new();
            let done = AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    doc.import(&snapshot).unwrap();
                    done.store(true, Ordering::SeqCst);
                });
                while !done.load(Ordering::SeqCst) {
                    assert!(!doc.is_detached());
                    let text = doc.get_text("t").to_string();
                    assert!(text.is_empty() || text == NEW, "{text}");
                }
            });
            assert_eq!(content(&doc), content(&source));
        }
    });
}
