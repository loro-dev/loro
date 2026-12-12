//! Snapshot and update-import round-trips, including LWW recovery.

#[cfg(feature = "counter")]
use super::common::assert_container_path;
use super::common::{
    advance_clock, assert_all_converged, deep_json, doc, shallow_snapshot_of, snapshot_of, sync,
};

#[cfg(feature = "counter")]
use loro_internal::loro::ExportMode;
use loro_internal::{cursor::PosType, HandlerTrait, ToJson};
use serde_json::json;

#[test]
#[cfg(feature = "counter")]
fn snapshot_roundtrip_preserves_mergeable_parent_edges_and_values() {
    let source = doc(1);
    let nested = source
        .get_map("state")
        .ensure_mergeable_map("profile")
        .unwrap();
    nested.insert("name", "Ada").unwrap();
    let counter = nested.ensure_mergeable_counter("revision").unwrap();
    counter.increment(3.0).unwrap();
    let counter_id = counter.id();

    let imported = doc(2);
    imported.import(&snapshot_of(&source)).unwrap();

    assert_container_path(
        &imported,
        &counter_id,
        &["state", "profile", "revision"],
        "imported counter should walk logical parent edges across two mergeable hops",
    );
    assert_eq!(deep_json(&imported), deep_json(&source));

    let imported_counter = imported
        .get_map("state")
        .ensure_mergeable_map("profile")
        .unwrap()
        .ensure_mergeable_counter("revision")
        .unwrap();
    assert_eq!(imported_counter.id(), counter_id);
}

#[test]
#[cfg(feature = "counter")]
fn update_import_resolves_mergeable_logical_edge_on_receiver() {
    let a = doc(1);
    let b = doc(2);

    let a_counter = a
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    a_counter.increment(5.0).unwrap();
    let a_counter_id = a_counter.id();
    a.commit_then_renew();

    let updates = a.export(ExportMode::updates(&b.oplog_vv())).unwrap();
    b.import(&updates).unwrap();

    assert_container_path(
        &b,
        &a_counter_id,
        &["state", "revision"],
        "update import logical edge",
    );
    assert_eq!(deep_json(&b), json!({ "state": { "revision": 5.0 } }));

    let b_counter = b
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    assert_eq!(b_counter.id(), a_counter_id);
    assert_eq!(b_counter.get_value().to_json_value(), json!(5.0));
}

#[test]
#[cfg(feature = "counter")]
fn unmutated_mergeable_child_survives_snapshot_via_marker() {
    let a = doc(1);
    let counter_id = a
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap()
        .id();
    a.commit_then_renew();

    let b = doc(2);
    b.import(&snapshot_of(&a)).unwrap();

    let has_container_before_path = b.has_container(&counter_id);
    assert_container_path(
        &b,
        &counter_id,
        &["state", "revision"],
        "unmutated mergeable child must resolve from marker",
    );
    assert_eq!(
        b.has_container(&counter_id),
        has_container_before_path,
        "path lookup must not change has_container semantics for mergeable cids"
    );
    assert_eq!(deep_json(&b), json!({ "state": { "revision": 0.0 } }));

    let b_counter = b
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    assert_eq!(b_counter.id(), counter_id);
    assert_eq!(b_counter.get_value().to_json_value(), json!(0.0));
}

#[test]
fn snapshot_import_same_type_collision_converges() {
    let a = doc(1);
    let a_text = a.get_map("state").ensure_mergeable_text("notes").unwrap();
    a_text.insert(0, "A", PosType::Unicode).unwrap();
    a.commit_then_renew();

    let b = doc(2);
    let b_text = b.get_map("state").ensure_mergeable_text("notes").unwrap();
    b_text.insert(0, "B", PosType::Unicode).unwrap();
    b.commit_then_renew();
    assert_eq!(a_text.id(), b_text.id(), "cids must match before import");

    b.import(&snapshot_of(&a)).unwrap();
    sync(&a, &b);

    let value = assert_all_converged(&[&a, &b]);
    assert!(
        value == json!({ "state": { "notes": "AB" } })
            || value == json!({ "state": { "notes": "BA" } }),
        "both edits must survive on same-type collision; got {value}"
    );
}

#[test]
fn snapshot_import_different_type_collision_resolves_by_lww() {
    let a = doc(1);
    let a_text = a.get_map("state").ensure_mergeable_text("k").unwrap();
    a_text.insert(0, "hello", PosType::Unicode).unwrap();
    a.commit_then_renew();

    let b = doc(2);
    let b_map = b.get_map("state").ensure_mergeable_map("k").unwrap();
    b_map.insert("flag", true).unwrap();
    b.commit_then_renew();
    assert_ne!(
        a_text.id(),
        b_map.id(),
        "different kinds under the same key MUST produce different cids"
    );

    b.import(&snapshot_of(&a)).expect("import must not fail");
    let value = deep_json(&b);
    let k = &value["state"]["k"];
    assert_eq!(
        [k.is_string(), k.is_object()]
            .into_iter()
            .filter(|x| *x)
            .count(),
        1,
        "exactly one kind must be visible after LWW; got {k:?}"
    );

    let _ = b.get_map("state").ensure_mergeable_text("k").unwrap();
    let _ = b.get_map("state").ensure_mergeable_map("k").unwrap();
}

#[test]
fn different_kind_request_after_snapshot_is_a_kind_change() {
    let a = doc(1);
    let a_text = a.get_map("state").ensure_mergeable_text("k").unwrap();
    a_text.insert(0, "x", PosType::Unicode).unwrap();
    a.commit_then_renew();

    let b = doc(2);
    b.import(&snapshot_of(&a)).unwrap();
    assert_eq!(deep_json(&b), json!({ "state": { "k": "x" } }));

    let b_map = b.get_map("state").ensure_mergeable_map("k").unwrap();
    b_map.insert("flag", true).unwrap();
    b.commit_then_renew();
    assert_eq!(deep_json(&b), json!({ "state": { "k": { "flag": true } } }));

    let b_text = b.get_map("state").ensure_mergeable_text("k").unwrap();
    assert_eq!(b_text.id(), a_text.id());
    b.commit_then_renew();
    assert_eq!(deep_json(&b), json!({ "state": { "k": "x" } }));
}

#[test]
fn shallow_snapshot_preserves_losing_kind_state() {
    let a = doc(1);
    let state = a.get_map("state");
    let a_text = state.ensure_mergeable_text("k").unwrap();
    a_text.insert(0, "from_a", PosType::Unicode).unwrap();
    let a_text_id = a_text.id();
    a.commit_then_renew();

    advance_clock(&a, &state, "noise", 6);
    let a_map = state.ensure_mergeable_map("k").unwrap();
    a_map.insert("from_a_map", true).unwrap();
    a.commit_then_renew();

    let b = doc(2);
    b.import(&shallow_snapshot_of(&a)).unwrap();
    let value = deep_json(&b);
    assert!(
        value["state"]["k"].is_object(),
        "Map wins on B; got {value}"
    );

    let b_text = b.get_map("state").ensure_mergeable_text("k").unwrap();
    assert_eq!(b_text.id(), a_text_id, "deterministic cid is stable");
    assert_eq!(b_text.get_value().to_json_value(), json!("from_a"));
}

#[test]
#[cfg(feature = "counter")]
fn shallow_snapshot_roundtrip_preserves_mergeable_child() {
    let a = doc(1);
    a.get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap()
        .increment(4.0)
        .unwrap();
    a.commit_then_renew();

    let b = doc(2);
    b.import(&shallow_snapshot_of(&a)).unwrap();
    assert_eq!(deep_json(&b), json!({ "state": { "revision": 4.0 } }));
}
