#![allow(deprecated)]
#![allow(unexpected_cfgs)]

mod common;

use common::{peer, send};
use loro::{
    cursor::Cursor, ContainerID, ContainerTrait, EncodedBlobMode, ExportMode, Frontiers, LoroDoc,
    LoroError, LoroList, LoroText, TextDelta, TreeID, UndoManager, ID,
};
use std::sync::{Arc, Mutex};
use tracing::{trace, trace_span};

#[ctor::ctor]
fn init() {
    dev_utils::setup_test_log();
}

#[test]
fn test_event_hint_cross_container_merge_bug() {
    for (init_a, init_b, exp_a, exp_b) in [
        ("a", "b", "", ""),
        ("hello", "world", "ello", "orld"),
        ("12345", "abcde", "2345", "bcde"),
    ] {
        let doc = LoroDoc::new();
        let text_a = doc.get_text("text_a");
        let text_b = doc.get_text("text_b");

        text_a.insert(0, init_a).unwrap();
        text_b.insert(0, init_b).unwrap();
        doc.commit();

        let events = Arc::new(Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let _guard = doc.subscribe_root(Arc::new(move |batch| {
            let mut lock = events_clone.lock().unwrap();
            for event in batch.events {
                let name = event.target.name().as_str().to_string();
                let (total, deletes) = event.diff.as_text().map_or((0, 0), |diff| {
                    let deletes = diff
                        .iter()
                        .filter(|d| matches!(d, TextDelta::Delete { .. }))
                        .count();
                    (diff.len(), deletes)
                });
                lock.push((name, total, deletes));
            }
        }));

        // Delete from both containers - this must generate 2 separate events.
        text_a.delete(0, 1).unwrap();
        text_b.delete(0, 1).unwrap();
        doc.commit();

        let events = events.lock().unwrap();
        assert_eq!(
            events.len(),
            2,
            "Expected 2 events, got {}: {:?}",
            events.len(),
            *events
        );
        let a_events: Vec<_> = events.iter().filter(|(n, _, _)| n == "text_a").collect();
        let b_events: Vec<_> = events.iter().filter(|(n, _, _)| n == "text_b").collect();
        assert_eq!(a_events.len(), 1, "text_a should have exactly 1 event");
        assert_eq!(b_events.len(), 1, "text_b should have exactly 1 event");
        assert_eq!(a_events[0].1, 1, "text_a should have 1 operation");
        assert_eq!(a_events[0].2, 1, "text_a should have 1 delete operation");
        assert_eq!(text_a.to_string(), exp_a);
        assert_eq!(text_b.to_string(), exp_b);
    }
}

#[test]
fn test_undo_counter_after_remote_update_issue_905() {
    let doc_a = peer(1);
    let mut undo_manager = common::undo_mgr(&doc_a);

    let counter_a = doc_a.get_counter("counter");
    counter_a.increment(1.0).unwrap();
    doc_a.commit();

    let doc_b = peer(2);
    send(&doc_a, &doc_b);

    let counter_b = doc_b.get_counter("counter");
    assert_eq!(counter_b.get_value(), 1.0);
    counter_b.increment(1.0).unwrap();
    doc_b.commit();

    send(&doc_b, &doc_a);
    assert_eq!(counter_a.get_value(), 2.0);

    assert!(undo_manager.can_undo());
    assert!(undo_manager.undo().unwrap());
    assert_eq!(counter_a.get_value(), 1.0);

    assert!(undo_manager.can_redo());
    assert!(undo_manager.redo().unwrap());
    assert_eq!(counter_a.get_value(), 2.0);
}

#[test]
fn undo_max_steps_trim_after_remote_undo_should_not_panic() -> Result<(), LoroError> {
    let doc_a = peer(1);
    let text_a = doc_a.get_text("text");
    let mut undo_manager = common::undo_mgr(&doc_a);
    undo_manager.set_max_undo_steps(3);

    text_a.insert(0, "A")?;
    doc_a.commit();

    let doc_b = LoroDoc::from_snapshot(&doc_a.export(ExportMode::Snapshot)?)?;
    doc_b.set_peer_id(2)?;
    doc_b.get_text("text").insert(0, "R")?;
    doc_b.commit();

    send(&doc_b, &doc_a);
    assert!(undo_manager.undo()?);
    assert_eq!(text_a.to_string(), "R");

    for i in 0..4 {
        text_a.insert(text_a.len_unicode(), &i.to_string())?;
        doc_a.commit();
    }

    assert_eq!(undo_manager.undo_count(), 3);
    Ok(())
}

#[test]
fn import_twice() {
    let doc = LoroDoc::new();
    let base64 = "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";
    let decoded_bytes = base64::decode(base64).expect("base64 decode error");
    doc.import(&decoded_bytes).unwrap();
    doc.import(&decoded_bytes).unwrap();
}

#[test]
fn import_doc_err() {
    let base64 = include_bytes!("./issue_import.base64.txt");
    let base64 = str::from_utf8(base64).unwrap();
    let decoded_bytes = base64::decode(base64).expect("base64 decode error");

    let doc = LoroDoc::new();
    doc.import(&decoded_bytes).unwrap();
    let _ = doc.get_deep_value();
}

#[test]
fn undo_tree_mov_between_children() {
    let doc = LoroDoc::new();
    let mut undo = UndoManager::new(&doc);
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap();
    tree.get_meta(a).unwrap().insert("title", "A").unwrap();
    doc.commit();
    let b = tree.create(None).unwrap();
    tree.get_meta(b).unwrap().insert("title", "B").unwrap();
    doc.commit();
    let doc_value_0 = doc.get_deep_value();
    tree.mov_after(a, b).unwrap();
    undo.undo().unwrap();
    assert_eq!(doc_value_0, doc.get_deep_value());
}

#[test]
fn issue_822_tree_shallow_snapshot_roundtrip() {
    let snapshot_bytes = include_bytes!("./issue_822.bin");
    let doc = LoroDoc::new();
    doc.import(snapshot_bytes).expect("import snapshot blob");

    let tree_before = doc.get_tree("nodes").get_value();
    let doc_before = doc.get_value();

    let snapshot_meta =
        LoroDoc::decode_import_blob_meta(snapshot_bytes, false).expect("decode snapshot meta");
    assert!(snapshot_meta.mode.is_snapshot());
    let imported_is_shallow = snapshot_meta.mode == EncodedBlobMode::ShallowSnapshot;

    let frontiers = doc.state_frontiers();
    let shallow_bytes = trace_span!("EXPORT").in_scope(|| {
        doc.export(ExportMode::shallow_snapshot(&frontiers))
            .expect("export shallow snapshot")
    });

    let shallow_meta =
        LoroDoc::decode_import_blob_meta(&shallow_bytes, false).expect("decode shallow meta");
    assert_eq!(shallow_meta.mode, EncodedBlobMode::ShallowSnapshot);

    let shallow_doc = LoroDoc::new();
    trace_span!("FINAL_IMPORT").in_scope(|| {
        trace!("bytes.len: {}", shallow_bytes.len());
        shallow_doc
            .import(&shallow_bytes)
            .expect("import shallow snapshot");
    });

    assert!(shallow_doc.is_shallow());
    assert_eq!(doc.is_shallow(), imported_is_shallow);
    assert_eq!(
        tree_before,
        shallow_doc.get_tree("nodes").get_value(),
        "tree shallow value should roundtrip"
    );
    assert_eq!(
        doc_before,
        shallow_doc.get_value(),
        "doc shallow value should roundtrip"
    );
}

fn assert_issue_928_pre_shallow_error(
    trigger: impl FnOnce(&LoroDoc, &Frontiers, &Frontiers) -> Result<(), LoroError>,
) {
    let doc = peer(1);
    let text = doc.get_text("t");
    text.insert(0, "hello").unwrap();
    doc.commit();
    let pre_shallow_frontiers = doc.oplog_frontiers();

    text.insert(5, " world").unwrap();
    doc.commit();
    let current_frontiers = doc.oplog_frontiers();

    let shallow_doc = common::from_shallow(&doc, &current_frontiers);
    let err = trigger(&shallow_doc, &pre_shallow_frontiers, &current_frontiers).unwrap_err();
    assert_eq!(err, LoroError::SwitchToVersionBeforeShallowRoot);
    assert!(!shallow_doc.is_detached());
    assert_eq!(shallow_doc.get_text("t").to_string(), "hello world");

    shallow_doc.get_text("t").insert(11, "!").unwrap();
    shallow_doc.commit();
    assert_eq!(shallow_doc.get_text("t").to_string(), "hello world!");
}

#[test]
fn issue_928_diff_before_shallow_root_should_error_without_poisoning_doc() {
    assert_issue_928_pre_shallow_error(|doc, pre, cur| doc.diff(pre, cur).map(|_| ()));
}

#[test]
fn issue_928_checkout_before_shallow_root_should_error_without_stopping_auto_commit() {
    assert_issue_928_pre_shallow_error(|doc, pre, _| doc.checkout(pre));
}

#[test]
fn fix_get_unknown_cursor_position() {
    let doc = LoroDoc::new();
    let pos = doc.get_cursor_pos(&Cursor::new(
        None,
        ContainerID::Normal {
            peer: 10,
            counter: 0,
            container_type: loro::ContainerType::List,
        },
        loro::cursor::Side::Left,
        0,
    ));
    assert!(pos.is_err());
}

#[test]
fn issue_924_fork_shallow_snapshot() {
    let doc_a = LoroDoc::new();
    let list_a = doc_a.get_list("list");
    list_a.insert(0, "A").unwrap();
    list_a.insert(1, "B").unwrap();
    list_a.insert(2, "C").unwrap();

    let doc_b = common::from_shallow(&doc_a, &doc_a.oplog_frontiers());
    assert!(doc_b.is_shallow());
    assert!(!doc_b.is_detached());

    let doc_c = doc_b.fork();
    assert!(doc_c.is_shallow());
    assert_eq!(doc_b.get_deep_value(), doc_c.get_deep_value());
}

#[test]
fn get_unknown_cursor_position_but_its_in_pending() {
    let doc_0 = LoroDoc::new();
    let list = doc_0
        .get_map("map")
        .insert_container("list", LoroList::new())
        .unwrap();
    let v = doc_0.oplog_vv();
    let text = list.insert_container(0, LoroText::new()).unwrap();
    text.insert(0, "h").unwrap();
    doc_0.commit();
    text.insert(1, "heihei").unwrap();
    let updates = doc_0.export(ExportMode::updates_owned(v)).unwrap();

    let doc_1 = LoroDoc::new();
    let import_status = doc_1.import(&updates).unwrap();
    assert!(import_status.pending.is_some());
    assert!(doc_1.get_container(text.id()).is_none());
    assert!(!doc_1.has_container(&text.id()));
    assert_eq!(doc_1.get_path_to_container(&text.id()), None);
}

/// Concurrent movable-tree moves must keep the incrementally maintained
/// `DocState` identical to a fresh replay of the full oplog.
#[test]
fn tree_concurrent_moves_incremental_state_matches_replay() {
    fn canonical(doc: &LoroDoc) -> LoroDoc {
        let replay = LoroDoc::new();
        replay.get_tree("tree").enable_fractional_index(0);
        send(doc, &replay);
        replay.checkout_to_latest();
        replay
    }

    for first_into_b in [true, false] {
        let a = peer(1);
        let b = peer(2);
        a.get_tree("tree").enable_fractional_index(0);
        b.get_tree("tree").enable_fractional_index(0);
        let ta = a.get_tree("tree");
        let tb = b.get_tree("tree");

        let n0 = tb.create(None).unwrap();
        let n1 = tb.create(None).unwrap();
        let n2 = tb.create(None).unwrap();
        let n3 = tb.create(None).unwrap();
        b.commit();
        send(&b, &a);

        tb.mov_to(n1, None, 0).unwrap();
        tb.mov_to(n2, None, 1).unwrap();
        tb.mov_to(n3, None, 2).unwrap();
        tb.mov_to(n0, None, 3).unwrap();
        b.commit();

        let na = ta.create(None).unwrap();
        a.commit();
        send(&a, &b);

        ta.mov_to(n3, None, 0).unwrap();
        ta.mov_to(n1, None, 1).unwrap();
        ta.mov_to(n0, None, 2).unwrap();
        ta.mov_to(na, None, 3).unwrap();
        ta.mov_to(n2, None, 4).unwrap();
        a.commit();

        let a_updates = a.export(ExportMode::all_updates()).unwrap();
        let b_updates = b.export(ExportMode::all_updates()).unwrap();
        if first_into_b {
            b.import(&a_updates).unwrap();
            a.import(&b_updates).unwrap();
        } else {
            a.import(&b_updates).unwrap();
            b.import(&a_updates).unwrap();
        }
        a.checkout_to_latest();
        b.checkout_to_latest();

        let replay_a = canonical(&a);
        let replay_b = canonical(&b);
        assert_eq!(a.oplog_vv(), b.oplog_vv());
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        assert_eq!(replay_a.get_deep_value(), replay_b.get_deep_value());
        assert_eq!(a.get_deep_value(), replay_a.get_deep_value());
        assert_eq!(b.get_deep_value(), replay_b.get_deep_value());
    }
}

fn tree_peer(id: u64, prefix: &[u8]) -> LoroDoc {
    let doc = peer(id);
    doc.get_tree("tree").enable_fractional_index(0);
    doc.import(prefix).unwrap();
    doc
}

fn assert_checkout_sequence(make_full: impl Fn() -> LoroDoc, sequence: &[&Frontiers]) {
    let d = make_full();
    for f in sequence {
        let reference = make_full();
        reference.checkout(f).unwrap();
        d.checkout(f).unwrap();
        assert_eq!(d.get_deep_value(), reference.get_deep_value());
    }
}

/// Checkout between divergent versions whose meet is NOT a critical version
/// (diamond: the region op `1@1` is concurrent with the meet head `0@2`).
/// The movable-list/text calculators replay relatively around the base; this
/// pins that such checkouts stay canonical.
#[test]
fn checkout_across_non_critical_meet_stays_canonical() {
    let s = peer(9);
    s.get_tree("tree").enable_fractional_index(0);
    let ts = s.get_tree("tree");
    let _n = ts.create(None).unwrap();
    let _sib = ts.create(None).unwrap();
    s.commit();
    let prefix = s.export(ExportMode::all_updates()).unwrap();

    let p1 = tree_peer(1, &prefix);
    let t1 = p1.get_tree("tree");
    let _m1 = t1.create(None).unwrap();
    t1.mov_to(TreeID::new(9, 0), None, 2).unwrap();
    p1.commit();
    let b1 = p1.export(ExportMode::updates(&s.oplog_vv())).unwrap();

    let p2 = tree_peer(2, &prefix);
    let t2 = p2.get_tree("tree");
    t2.mov_to(TreeID::new(9, 0), None, 1).unwrap();
    let _m2 = t2.create(None).unwrap();
    p2.commit();
    let b2 = p2.export(ExportMode::updates(&s.oplog_vv())).unwrap();

    let v1 = Frontiers::from(vec![ID::new(1, 1), ID::new(2, 0)]);
    let v2 = Frontiers::from(vec![ID::new(2, 1), ID::new(1, 0)]);
    assert_checkout_sequence(
        || {
            let d = tree_peer(100, &prefix);
            d.import(&b1).unwrap();
            d.import(&b2).unwrap();
            d
        },
        &[&v1, &v2, &v1],
    );
}

/// Checkout where the diff region contains a LOW-lamport concurrent branch
/// (below the lamport of the meet frontier). The tree calculator takes its
/// retreat/forward window from the two versions, not from the replay base
/// (`context/tree-checkout-window.md`); this pins that the branch is still
/// forwarded and retreated.
#[test]
fn checkout_with_low_lamport_concurrent_branch_stays_canonical() {
    let p = peer(9);
    p.get_tree("tree").enable_fractional_index(0);
    let tp = p.get_tree("tree");
    let _n = tp.create(None).unwrap();
    p.commit();
    let blob_first = p.export(ExportMode::all_updates()).unwrap();
    for _ in 0..4 {
        tp.create(None).unwrap();
    }
    p.commit();
    let prefix = p.export(ExportMode::all_updates()).unwrap();

    let p3 = tree_peer(3, &blob_first);
    let _x = p3.get_tree("tree").create(None).unwrap(); // 0@3, lamport 1
    p3.commit();
    let blob_o = p3.export(ExportMode::updates(&p.oplog_vv())).unwrap();

    let p1 = tree_peer(1, &prefix);
    let t1 = p1.get_tree("tree");
    let _m1 = t1.create(None).unwrap();
    t1.mov_to(TreeID::new(9, 0), None, 3).unwrap();
    p1.commit();
    let bx = p1.export(ExportMode::updates(&p.oplog_vv())).unwrap();

    let p2 = tree_peer(2, &prefix);
    let t2 = p2.get_tree("tree");
    t2.mov_to(TreeID::new(9, 0), None, 1).unwrap();
    let _m2 = t2.create(None).unwrap();
    p2.commit();
    let by = p2.export(ExportMode::updates(&p.oplog_vv())).unwrap();

    let v1 = Frontiers::from(vec![ID::new(1, 1), ID::new(2, 0), ID::new(3, 0)]);
    let v2 = Frontiers::from(vec![ID::new(2, 1), ID::new(1, 0)]);
    assert_checkout_sequence(
        || {
            let d = tree_peer(100, &prefix);
            d.import(&blob_o).unwrap();
            d.import(&bx).unwrap();
            d.import(&by).unwrap();
            d
        },
        &[&v2, &v1, &v2],
    );
}
