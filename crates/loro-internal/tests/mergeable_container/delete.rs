//! Delete semantics for mergeable children.

#[cfg(feature = "counter")]
use super::common::{
    advance_clock, assert_all_converged, seed_counter_doc, snapshot_of, sync, sync_all,
};
use super::common::{deep_json, doc, ensure_by_kind, export_all, write_sample_op, MERGEABLE_KINDS};

#[cfg(feature = "counter")]
use loro_internal::HandlerTrait;
use loro_internal::{cursor::PosType, LoroDoc};
use serde_json::json;

#[test]
#[cfg(feature = "counter")]
fn delete_clears_marker_and_recreate_resurfaces_state() {
    let (doc, root, counter) = seed_counter_doc(1, 3.0);
    assert_eq!(deep_json(&doc), json!({ "state": { "revision": 3.0 } }));

    root.delete("revision").unwrap();
    doc.commit_then_renew();
    assert_eq!(
        deep_json(&doc),
        json!({ "state": {} }),
        "delete must clear the mergeable child from deep value"
    );

    let counter2 = root.ensure_mergeable_counter("revision").unwrap();
    doc.commit_then_renew();
    assert_eq!(counter2.id(), counter.id(), "deterministic cid is stable");
    assert_eq!(
        deep_json(&doc),
        json!({ "state": { "revision": 3.0 } }),
        "re-get rewrites the marker and resurfaces the preserved state"
    );
}

#[test]
#[cfg(feature = "counter")]
fn delete_leaves_no_value_at_key() {
    let (doc, root, _) = seed_counter_doc(1, 1.0);
    assert!(root.get("revision").is_some(), "marker present");

    root.delete("revision").unwrap();
    doc.commit_then_renew();
    assert_eq!(
        root.get("revision"),
        None,
        "after delete the slot holds no value"
    );
}

#[test]
#[cfg(feature = "counter")]
fn local_delete_immediately_clears_mergeable_child() {
    let (doc, root, _) = seed_counter_doc(1, 1.0);
    assert_eq!(deep_json(&doc), json!({ "state": { "revision": 1.0 } }));

    root.delete("revision").unwrap();
    doc.commit_then_renew();
    assert_eq!(
        deep_json(&doc),
        json!({ "state": {} }),
        "local delete must remove the mergeable child from deep value"
    );
}

#[test]
fn delete_and_recreate_preserves_state_across_all_kinds() {
    for &kind in MERGEABLE_KINDS {
        let d = doc(1);
        let root = d.get_map("state");
        let child = ensure_by_kind(&root, "slot", kind).unwrap();
        write_sample_op(&child, "v1").unwrap();
        d.commit_then_renew();
        let expected = deep_json(&d);

        root.delete("slot").unwrap();
        d.commit_then_renew();
        assert_eq!(deep_json(&d), json!({ "state": {} }), "{kind:?}");
        assert_eq!(root.get("slot"), None, "{kind:?}");

        let revived = ensure_by_kind(&root, "slot", kind).unwrap();
        d.commit_then_renew();
        assert_eq!(revived.id(), child.id(), "{kind:?}");
        assert_eq!(deep_json(&d), expected, "{kind:?}");
    }
}

#[test]
#[cfg(feature = "counter")]
fn recreate_after_seen_delete_resurfaces_preserved_state() {
    let (a, a_root, _) = seed_counter_doc(1, 1.0);
    let b = doc(2);
    sync(&a, &b);

    a_root.delete("revision").unwrap();
    a.commit_then_renew();
    sync(&a, &b);
    assert_eq!(
        deep_json(&b),
        json!({ "state": {} }),
        "B sees the cleared slot after importing the delete"
    );

    let b_counter = b
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    b_counter.increment(100.0).unwrap();
    b.commit_then_renew();
    sync(&a, &b);

    let va = assert_all_converged(&[&a, &b]);
    assert_eq!(
        va["state"]["revision"],
        json!(101.0),
        "recreate after seeing the delete resurfaces preserved state (1.0) + new increment (100.0)"
    );
}

#[test]
#[cfg(feature = "counter")]
fn concurrent_delete_wins_against_earlier_increment() {
    let (a, a_root, _) = seed_counter_doc(1, 1.0);
    let b = doc(2);
    sync(&a, &b);

    let b_counter = b
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    b_counter.increment(100.0).unwrap();
    b.commit_then_renew();

    advance_clock(&a, &a_root, "noise", 5);
    a_root.delete("revision").unwrap();
    a.commit_then_renew();
    sync(&a, &b);

    let va = assert_all_converged(&[&a, &b]);
    assert!(
        va["state"].get("revision").is_none(),
        "delete with higher IdLp must dominate the marker; got {va}"
    );
}

#[test]
#[cfg(feature = "counter")]
fn remote_delete_clears_mergeable_child_on_receiver() {
    let a = doc(1);
    let (b, _, _) = seed_counter_doc(2, 1.0);
    sync(&a, &b);
    assert_eq!(deep_json(&b), json!({ "state": { "revision": 1.0 } }));

    let a_root = a.get_map("state");
    advance_clock(&a, &a_root, "noise", 5);
    a_root.delete("revision").unwrap();
    a.commit_then_renew();
    sync(&a, &b);

    let vb = deep_json(&b);
    assert!(
        vb["state"].get("revision").is_none(),
        "remote delete must clear B's mergeable child; got {vb}"
    );
}

#[test]
#[cfg(feature = "counter")]
fn three_peer_delete_then_recreate_converges() {
    let a = doc(1);
    let (b, _, _) = seed_counter_doc(2, 1.0);
    let c = doc(3);
    sync_all(&[&a, &b, &c]);

    let a_root = a.get_map("state");
    advance_clock(&a, &a_root, "noise", 6);
    a_root.delete("revision").unwrap();
    a.commit_then_renew();
    sync(&a, &b);
    sync(&a, &c);

    let c_text = c
        .get_map("state")
        .ensure_mergeable_text("revision")
        .unwrap();
    c_text.insert(0, "after-delete", PosType::Unicode).unwrap();
    c.commit_then_renew();
    sync_all(&[&a, &b, &c]);

    let expected = json!({
        "state": {
            "noise_0": 0,
            "noise_1": 1,
            "noise_2": 2,
            "noise_3": 3,
            "noise_4": 4,
            "noise_5": 5,
            "revision": "after-delete",
        }
    });
    assert_eq!(assert_all_converged(&[&a, &b, &c]), expected);
}

#[test]
#[cfg(feature = "counter")]
fn snapshot_roundtrip_preserves_delete() {
    let (a, a_root, _) = seed_counter_doc(1, 5.0);
    a_root.delete("revision").unwrap();
    a.commit_then_renew();
    assert_eq!(deep_json(&a), json!({ "state": {} }));

    let b = doc(2);
    b.import(&snapshot_of(&a)).unwrap();
    assert_eq!(
        deep_json(&b),
        json!({ "state": {} }),
        "snapshot import must preserve the cleared slot; no mergeable child appears"
    );
    assert_eq!(
        b.get_map("state").get("revision"),
        None,
        "the cleared slot has no value after snapshot import"
    );
}

#[test]
#[cfg(feature = "counter")]
fn delete_on_mergeable_key_emits_only_existing_op_types() {
    let (doc, root, _) = seed_counter_doc(1, 1.0);
    let counter_before = doc.oplog_vv().get(&1).copied().unwrap_or(0);

    root.delete("revision").unwrap();
    doc.commit_then_renew();
    let counter_after = doc.oplog_vv().get(&1).copied().unwrap_or(0);
    assert_eq!(
        counter_after - counter_before,
        1,
        "delete must emit exactly one op (the MapSet clearing the slot)"
    );
}

#[test]
fn revert_to_before_delete_restores_hidden_content_once() {
    let doc = doc(1);
    let root = doc.get_map("m");
    root.ensure_mergeable_text("t")
        .unwrap()
        .insert(0, "hello", PosType::Unicode)
        .unwrap();
    root.ensure_mergeable_list("l")
        .unwrap()
        .push("keep")
        .unwrap();
    #[cfg(feature = "counter")]
    root.ensure_mergeable_counter("c")
        .unwrap()
        .increment(7.0)
        .unwrap();
    doc.commit_then_renew();
    let before_delete = doc.state_frontiers();
    let expected = deep_json(&doc);

    for key in ["t", "l", "c"] {
        let _ = root.delete(key);
    }
    doc.commit_then_renew();
    assert_eq!(deep_json(&doc), json!({ "m": {} }));

    doc.revert_to(&before_delete).unwrap();
    doc.commit_then_renew();
    assert_eq!(deep_json(&doc), expected);

    let replay = LoroDoc::new_auto_commit();
    replay.import(&export_all(&doc)).unwrap();
    assert_eq!(deep_json(&replay), expected);
}
