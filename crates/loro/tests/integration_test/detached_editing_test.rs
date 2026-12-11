use pretty_assertions::assert_eq;
use std::sync::{Arc, Mutex};

use crate::common::{peer, send};
use loro::{
    ExportMode, Frontiers, LoroDoc, LoroError, Subscription, UndoManager, UpdateTimeoutError, ID,
};
use loro_internal::vv;

#[test]
fn disallow_editing_on_detached_mode_by_default() {
    let doc = peer(1);
    doc.get_text("text").insert(0, "Hello world!").unwrap();
    doc.checkout(&Frontiers::from(ID::new(1, 5))).unwrap();
    assert!(matches!(
        doc.get_text("text").insert(0, "h"),
        Err(LoroError::EditWhenDetached | LoroError::AutoCommitNotStarted)
    ));
}

fn run_detached_editing(
    detached_peer: u64,
    expected_latest: &str,
) -> (LoroDoc, Arc<Mutex<String>>, Subscription) {
    let doc = peer(1);
    let string = Arc::new(Mutex::new(String::new()));
    let string_clone = string.clone();
    let sub = doc.subscribe_root(Arc::new(move |batch| {
        for e in batch.events {
            let loro::event::Diff::Text(vec) = e.diff else {
                unreachable!()
            };
            let mut s = string_clone.lock().unwrap();
            let mut index = 0;
            for op in vec {
                match op {
                    loro::TextDelta::Retain { retain, .. } => index += retain,
                    loro::TextDelta::Insert { insert, .. } => {
                        s.replace_range(index..index, &insert);
                        index += insert.len();
                    }
                    loro::TextDelta::Delete { delete } => {
                        s.replace_range(index..index + delete, "");
                    }
                }
            }
        }
    }));
    doc.set_detached_editing(true);
    doc.get_text("text").insert(0, "Hello world!").unwrap();
    doc.checkout(&Frontiers::from(ID::new(1, 4))).unwrap();
    doc.set_detached_editing(true);
    assert_ne!(
        1,
        doc.peer_id(),
        "peer id should be changed after checkout in detached editing mode"
    );
    doc.set_peer_id(detached_peer).unwrap();
    doc.get_text("text").insert(5, " alice!").unwrap();
    doc.commit();
    assert_eq!(doc.get_text("text").to_string(), "Hello alice!");
    assert_eq!(&**string.lock().unwrap(), "Hello alice!");
    assert_ne!(doc.state_frontiers(), doc.oplog_frontiers());
    assert_ne!(doc.oplog_vv(), doc.state_vv());
    assert_eq!(
        doc.state_frontiers(),
        Frontiers::from(ID::new(detached_peer, 6))
    );
    assert_eq!(
        doc.oplog_frontiers(),
        Frontiers::from([ID::new(1, 11), ID::new(detached_peer, 6)])
    );
    assert_eq!(doc.state_vv(), vv!(1 => 5, detached_peer => 7));
    assert_eq!(doc.oplog_vv(), vv!(1 => 12, detached_peer => 7));

    doc.checkout_to_latest();
    assert_ne!(
        detached_peer,
        doc.peer_id(),
        "peer id should be changed after checkout in detached editing mode"
    );
    assert_eq!(doc.get_text("text").to_string(), expected_latest);
    assert_eq!(&**string.lock().unwrap(), expected_latest);
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
    assert_eq!(doc.oplog_vv(), doc.state_vv());
    (doc, string, sub)
}

#[test]
fn allow_editing_on_detached_mode_when_detached_editing_is_enabled() {
    let (doc, string, _sub) = run_detached_editing(2, "Hello world! alice!");

    // New op on peer id 1
    doc.set_peer_id(1).unwrap();
    doc.get_text("text").insert(0, "Hi ").unwrap();
    doc.commit();
    assert_eq!(&**string.lock().unwrap(), "Hi Hello world! alice!");
    assert_eq!(doc.get_text("text").to_string(), "Hi Hello world! alice!");
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
    assert_eq!(doc.oplog_vv(), doc.state_vv());
    assert_eq!(doc.state_frontiers(), Frontiers::from_id(ID::new(1, 14)));
    let json = doc
        .export_json_updates(&Default::default(), &doc.oplog_vv())
        .unwrap();
    let actual = serde_json::to_value(&json).unwrap();
    let expected = serde_json::json!({
        "schema_version": 1,
        "start_version": {},
        "peers": ["1", "2"],
        "changes": [
            {
                "id": "0@0",
                "timestamp": 0,
                "deps": [],
                "lamport": 0,
                "msg": null,
                "ops": [{"container": "cid:root-text:Text", "content": {"type": "insert", "pos": 0, "text": "Hello world!"}, "counter": 0}],
            },
            {
                "id": "0@1",
                "timestamp": 0,
                "deps": ["4@0"],
                "lamport": 5,
                "msg": null,
                "ops": [{"container": "cid:root-text:Text", "content": {"type": "insert", "pos": 5, "text": " alice!"}, "counter": 0}],
            },
            {
                "id": "12@0",
                "timestamp": 0,
                "deps": ["11@0", "6@1"],
                "lamport": 12,
                "msg": null,
                "ops": [{"container": "cid:root-text:Text", "content": {"type": "insert", "pos": 0, "text": "Hi "}, "counter": 12}],
            },
        ],
    });
    assert_eq!(actual, expected);
}

#[test]
fn allow_editing_on_detached_mode_when_detached_editing_is_enabled_2() {
    let _ = run_detached_editing(0, "Hello alice! world!");
}

#[test]
fn undo_still_works_after_detached_editing() {
    let doc = LoroDoc::new();
    let mut undo = UndoManager::new(&doc);
    doc.set_peer_id(1).unwrap();
    doc.get_text("text").insert(0, "Hello").unwrap();
    doc.commit();
    doc.get_text("text").insert(5, " world!").unwrap();
    doc.commit();
    undo.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "Hello");
    undo.redo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "Hello world!");

    doc.set_detached_editing(true);
    doc.checkout(&Frontiers::from(ID::new(1, 4))).unwrap();
    assert!(!undo.can_undo());
    assert!(!undo.can_redo());
    doc.get_text("text").insert(5, " alice!").unwrap();
    doc.commit();
    assert!(undo.can_undo());
    assert!(!undo.can_redo());
    undo.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "Hello");
    assert!(!undo.can_undo());
    assert!(undo.can_redo());
    undo.redo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "Hello alice!");
}

/// A doc with `7@0..=4`, detached at `7@2` with detached editing on.
fn detached_before_the_ops_of_peer_7() -> LoroDoc {
    let doc = peer(7);
    doc.get_text("t").insert(0, "abc").unwrap();
    doc.commit();
    doc.get_text("t").insert(3, "de").unwrap();
    doc.commit();
    doc.set_detached_editing(true);
    doc.checkout(&Frontiers::from(ID::new(7, 2))).unwrap();
    doc
}

fn assert_peer_conflict(err: LoroError, peer: u64) {
    match err {
        LoroError::ConcurrentOpsWithSamePeerID { peer: p, .. } => assert_eq!(p, peer),
        other => panic!("expected ConcurrentOpsWithSamePeerID, got {other:?}"),
    }
}

/// Renewing the transaction panicked under the txn lock: the doc stayed poisoned,
/// and dropping it aborted the process.
#[test]
fn writing_with_a_peer_that_has_later_ops_returns_the_error() {
    let doc = detached_before_the_ops_of_peer_7();
    doc.set_peer_id(7).unwrap();

    let text = doc.get_text("t");
    assert_peer_conflict(text.insert(1, "XY").unwrap_err(), 7);
    assert_peer_conflict(doc.get_map("m").insert("k", 1).unwrap_err(), 7);
    match text.update("aXbc", Default::default()) {
        Err(UpdateTimeoutError::Loro(err)) => assert_peer_conflict(err, 7),
        other => panic!("unexpected result {other:?}"),
    }

    // Nothing was written, and the doc still reads, commits and exports.
    doc.commit();
    assert_eq!(text.to_string(), "abc");
    assert_eq!(doc.get_pending_txn_len(), 0);
    assert_eq!(doc.oplog_vv().get(&7), Some(&5));
    doc.export(ExportMode::all_updates()).unwrap();
    assert_eq!(doc.fork().get_text("t").to_string(), "abc");

    // Another peer can write from here.
    doc.set_peer_id(8).unwrap();
    text.insert(1, "XY").unwrap();
    doc.commit();
    assert_eq!(text.to_string(), "aXYbc");
}

#[test]
fn checkout_recovers_from_a_peer_that_cannot_write() {
    let doc = detached_before_the_ops_of_peer_7();
    doc.set_peer_id(7).unwrap();
    assert_peer_conflict(doc.get_text("t").insert(0, "x").unwrap_err(), 7);

    doc.checkout_to_latest();
    assert_ne!(doc.peer_id(), 7);
    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();
    assert_eq!(doc.get_text("t").to_string(), "xabcde");
}

#[test]
fn doc_level_writes_with_a_peer_that_cannot_write_return_the_error() {
    let doc = detached_before_the_ops_of_peer_7();
    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();
    let version = doc.state_frontiers();
    doc.set_peer_id(7).unwrap();

    let diff = doc.diff(&Frontiers::from(ID::new(7, 2)), &version).unwrap();
    assert_peer_conflict(doc.apply_diff(diff).unwrap_err(), 7);
    assert_peer_conflict(
        doc.revert_to(&Frontiers::from(ID::new(7, 2))).unwrap_err(),
        7,
    );
    assert_eq!(doc.get_text("t").to_string(), "xabc");
}

/// An `UndoManager` follows the doc's peer, so only ops imported for that peer can
/// make it unable to write. A failed undo keeps its item.
#[test]
fn undo_with_a_peer_that_cannot_write_returns_the_error() {
    let doc = detached_before_the_ops_of_peer_7();
    doc.set_peer_id(9).unwrap();
    let mut undo = UndoManager::new(&doc);
    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();

    let other = doc.fork();
    other.set_peer_id(9).unwrap();
    other.get_map("m").insert("k", 1).unwrap();
    other.commit();
    send(&other, &doc);

    assert_peer_conflict(undo.undo().unwrap_err(), 9);
    assert_eq!(doc.get_text("t").to_string(), "xabc");
    assert!(undo.can_undo());
}

/// `set_peer_id` accepted the peer. The import is what makes it unusable, because
/// a detached doc takes in the peer's ops without moving its state.
#[test]
fn import_that_makes_the_peer_unusable_keeps_the_doc_working() {
    let doc = detached_before_the_ops_of_peer_7();
    doc.set_peer_id(9).unwrap();

    let remote = peer(9);
    remote.get_map("remote").insert("k", 1).unwrap();
    remote.commit();
    send(&remote, &doc);
    assert_peer_conflict(doc.get_text("t").insert(0, "z").unwrap_err(), 9);

    doc.checkout_to_latest();
    doc.get_text("t").insert(0, "z").unwrap();
    doc.commit();
    assert_eq!(doc.get_text("t").to_string(), "zabcde");
}
