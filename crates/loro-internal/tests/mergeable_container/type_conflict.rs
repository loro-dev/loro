//! Concurrent different-kind creation, resolved by the parent map's marker LWW.

#[cfg(feature = "counter")]
use super::common::{advance_clock, assert_container_path, snapshot_of, sync_all};
use super::common::{assert_all_converged, deep_json, doc, sync};

use loro_internal::cursor::PosType;
#[cfg(feature = "counter")]
use loro_internal::{HandlerTrait, ToJson};
use serde_json::json;

#[test]
fn local_different_kind_request_rewrites_the_marker() {
    let doc = doc(1);
    let root = doc.get_map("state");

    let text = root.ensure_mergeable_text("field").unwrap();
    text.insert(0, "hello", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    assert_eq!(deep_json(&doc), json!({ "state": { "field": "hello" } }));

    let map = root.ensure_mergeable_map("field").unwrap();
    map.insert("k", 1).unwrap();
    doc.commit_then_renew();
    assert_eq!(
        deep_json(&doc),
        json!({ "state": { "field": { "k": 1 } } }),
        "requesting a different kind rewrites the marker to that kind"
    );
}

#[test]
#[cfg(feature = "counter")]
fn different_kind_collision_resolves_by_map_lww_at_import() {
    let a = doc(1);
    let a_text = a.get_map("state").ensure_mergeable_text("k").unwrap();
    a_text.insert(0, "from_a", PosType::Unicode).unwrap();
    let a_text_id = a_text.id();
    a.commit_then_renew();

    let b = doc(2);
    let b_state = b.get_map("state");
    advance_clock(&b, &b_state, "filler", 5);
    let b_map = b_state.ensure_mergeable_map("k").unwrap();
    b_map.insert("from_b", true).unwrap();
    let b_map_id = b_map.id();
    b.commit_then_renew();

    b.import(&snapshot_of(&a)).unwrap();

    assert!(
        b.get_path_to_container(&a_text_id).is_none(),
        "old Text cid must be inactive while the Map marker wins"
    );
    assert_container_path(
        &b,
        &b_map_id,
        &["state", "k"],
        "winning Map cid must resolve from the parent marker",
    );

    let value = deep_json(&b);
    let k_value = &value["state"]["k"];
    assert!(k_value.is_object(), "Map marker won LWW; got {k_value:?}");
    assert_eq!(k_value["from_b"], json!(true));

    let b_text = b.get_map("state").ensure_mergeable_text("k").unwrap();
    assert_eq!(b_text.id(), a_text_id);
    assert_eq!(b_text.get_value().to_json_value(), json!("from_a"));
}

#[test]
#[cfg(feature = "counter")]
fn three_peer_different_kind_conflict_converges() {
    let a = doc(1);
    let b = doc(2);
    let c = doc(3);

    a.get_map("state")
        .ensure_mergeable_text("k")
        .unwrap()
        .insert(0, "from_a", PosType::Unicode)
        .unwrap();
    a.commit_then_renew();

    b.get_map("state")
        .ensure_mergeable_map("k")
        .unwrap()
        .insert("from_b", true)
        .unwrap();
    b.commit_then_renew();

    c.get_map("state")
        .ensure_mergeable_list("k")
        .unwrap()
        .insert(0, "from_c")
        .unwrap();
    c.commit_then_renew();

    sync_all(&[&a, &b, &c]);
    let va = assert_all_converged(&[&a, &b, &c]);
    let k = &va["state"]["k"];
    let survivors = [k.is_string(), k.is_object(), k.is_array()];
    assert_eq!(
        survivors.iter().filter(|x| **x).count(),
        1,
        "exactly one kind must be visible; got {survivors:?} for value {k:?}"
    );
}

#[test]
fn concurrent_same_kind_creation_converges() {
    let a = doc(1);
    let b = doc(2);

    a.get_map("state")
        .ensure_mergeable_list("k")
        .unwrap()
        .insert(0, "from_a")
        .unwrap();
    a.commit_then_renew();

    b.get_map("state")
        .ensure_mergeable_list("k")
        .unwrap()
        .insert(0, "from_b")
        .unwrap();
    b.commit_then_renew();

    sync(&a, &b);
    let va = assert_all_converged(&[&a, &b]);
    let items: Vec<&str> = va["state"]["k"]
        .as_array()
        .expect("k is a list")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        items.contains(&"from_a") && items.contains(&"from_b"),
        "both contributions preserved; got {items:?}"
    );
}
