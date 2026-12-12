//! Marker-based mergeable type-conflict resolution.

use super::common::{
    assert_all_converged, assert_arg_err, deep_json, doc, ensure_by_kind, sync, MERGEABLE_KINDS,
};

use loro_common::{mergeable_marker, ContainerType, LoroValue, MERGEABLE_MARKER_MAGIC};
use loro_internal::{handler::MapHandler, HandlerTrait};
use serde_json::json;

#[test]
fn ensure_mergeable_writes_marker_into_parent_slot() {
    let d = doc(1);
    let root = d.get_map("state");
    assert_eq!(root.get("tags"), None, "key starts empty");

    let list = root.ensure_mergeable_list("tags").unwrap();
    assert_eq!(
        root.get("tags"),
        Some(LoroValue::Container(list.id())),
        "ensure_mergeable_list must surface the activated List child as a Container value"
    );

    for (idx, &kind) in MERGEABLE_KINDS.iter().enumerate() {
        let key = format!("slot_{idx}");
        assert_eq!(root.get(&key), None);
        let child = ensure_by_kind(&root, &key, kind).unwrap();
        assert_eq!(root.get(&key), Some(LoroValue::Container(child.id())));
    }
}

#[test]
fn ensure_mergeable_rejects_overwriting_a_scalar_value() {
    let d = doc(1);
    let root = d.get_map("state");
    root.insert("field", 5).unwrap();

    for &kind in MERGEABLE_KINDS {
        assert_arg_err(
            ensure_by_kind(&root, "field", kind),
            "ensure_mergeable over a scalar must error",
        );
    }
    assert_eq!(
        root.get("field"),
        Some(5.into()),
        "the existing scalar value must be left untouched"
    );
}

#[test]
fn ensure_mergeable_rejects_overwriting_a_regular_child_container() {
    let d = doc(1);
    let root = d.get_map("state");
    root.insert_container("field", MapHandler::new_detached())
        .unwrap();

    for &kind in MERGEABLE_KINDS {
        assert_arg_err(
            ensure_by_kind(&root, "field", kind),
            "ensure_mergeable over a regular child container must error",
        );
    }
}

#[test]
fn ensure_mergeable_allows_empty_slot_and_existing_marker() {
    let d = doc(1);
    let root = d.get_map("state");
    let _list = root.ensure_mergeable_list("a").unwrap();
    let _list2 = root.ensure_mergeable_list("a").unwrap();
    let _map = root.ensure_mergeable_map("a").unwrap();
}

#[test]
fn user_string_is_not_mergeable() {
    let d = doc(1);
    let root = d.get_map("state");
    root.insert("field", "not-a-marker").unwrap();
    d.commit_then_renew();

    assert_eq!(
        deep_json(&d),
        json!({ "state": { "field": "not-a-marker" } })
    );
    assert_arg_err(
        root.ensure_mergeable_map("field"),
        "user string must not be treated as a mergeable marker",
    );
}

#[test]
fn marker_for_another_key_is_not_mergeable() {
    let d = doc(1);
    let root = d.get_map("state");
    let marker_for_other = mergeable_marker(&root.id(), "other", ContainerType::Map);
    root.insert("field", marker_for_other.clone()).unwrap();
    d.commit_then_renew();

    assert_eq!(root.get("field"), Some(marker_for_other));
    assert_arg_err(
        root.ensure_mergeable_map("field"),
        "marker digest for another key must not activate this key",
    );
}

#[test]
fn repeated_ensure_mergeable_same_kind_is_idempotent() {
    let d = doc(1);
    let root = d.get_map("state");

    for (idx, &kind) in MERGEABLE_KINDS.iter().enumerate() {
        let key = format!("k_{idx}");
        let _first = ensure_by_kind(&root, &key, kind).unwrap();
        d.commit_then_renew();
        let ops_after_first = d.len_ops();

        let _second = ensure_by_kind(&root, &key, kind).unwrap();
        d.commit_then_renew();
        assert_eq!(
            d.len_ops(),
            ops_after_first,
            "a second same-kind ensure_mergeable must not emit another op for {kind:?}"
        );
    }
}

#[test]
fn marker_resolves_to_child_in_deep_value() {
    let d = doc(1);
    let root = d.get_map("state");
    let _list = root.ensure_mergeable_list("tags").unwrap();
    d.commit_then_renew();

    assert_eq!(
        deep_json(&d),
        json!({ "state": { "tags": [] } }),
        "the marker must resolve to the child's value, not leak as a binary value"
    );

    let list = root.ensure_mergeable_list("tags").unwrap();
    list.insert(0, "hello").unwrap();
    d.commit_then_renew();
    assert_eq!(deep_json(&d), json!({ "state": { "tags": ["hello"] } }));
}

#[test]
#[cfg(feature = "counter")]
fn nested_mergeable_chain_resolves_at_every_hop() {
    let d = doc(1);
    let profile = d.get_map("state").ensure_mergeable_map("profile").unwrap();
    let rev = profile.ensure_mergeable_counter("revision").unwrap();
    rev.increment(5.0).unwrap();
    d.commit_then_renew();

    assert_eq!(
        deep_json(&d),
        json!({ "state": { "profile": { "revision": 5.0 } } }),
        "intermediate mergeable map must be visible via its marker"
    );
}

#[test]
fn concurrent_same_kind_creation_merges_via_identical_marker() {
    let a = doc(1);
    let b = doc(2);

    a.get_map("state")
        .ensure_mergeable_list("tags")
        .unwrap()
        .insert(0, "from_a")
        .unwrap();
    a.commit_then_renew();

    b.get_map("state")
        .ensure_mergeable_list("tags")
        .unwrap()
        .insert(0, "from_b")
        .unwrap();
    b.commit_then_renew();

    sync(&a, &b);
    let va = assert_all_converged(&[&a, &b]);
    let items: Vec<&str> = va["state"]["tags"]
        .as_array()
        .expect("tags must be a list")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        items.contains(&"from_a") && items.contains(&"from_b"),
        "both peers' items must be preserved in the merged list; got {items:?}"
    );
}

#[test]
fn kind_change_cycle_resurfaces_original_list_contents() {
    let d = doc(1);
    let root = d.get_map("state");

    let list = root.ensure_mergeable_list("field").unwrap();
    list.insert(0, "original").unwrap();
    d.commit_then_renew();
    assert_eq!(deep_json(&d), json!({ "state": { "field": ["original"] } }));

    let map = root.ensure_mergeable_map("field").unwrap();
    map.insert("k", 1).unwrap();
    d.commit_then_renew();
    assert_eq!(
        deep_json(&d),
        json!({ "state": { "field": { "k": 1 } } }),
        "Map marker active; List hidden"
    );

    let list_again = root.ensure_mergeable_list("field").unwrap();
    d.commit_then_renew();
    assert_eq!(
        list_again.id(),
        list.id(),
        "List cid is deterministic across the cycle"
    );
    assert_eq!(
        deep_json(&d),
        json!({ "state": { "field": ["original"] } }),
        "original List contents resurface after the List -> Map -> List cycle"
    );
}

#[test]
fn marker_is_observable_as_raw_binary_for_old_clients() {
    let d = doc(1);
    let root = d.get_map("state");

    for (idx, &kind) in MERGEABLE_KINDS.iter().enumerate() {
        let key = format!("slot_{idx}");
        let _ = ensure_by_kind(&root, &key, kind).unwrap();
        d.commit_then_renew();

        let LoroValue::Map(entries) = root.get_value() else {
            panic!("parent value must be a map");
        };
        let raw = entries.get(&key).expect("slot has a marker").clone();
        let LoroValue::Binary(bytes) = &raw else {
            panic!("marker must be a binary value at the wire level; got {raw:?}");
        };
        assert_eq!(bytes.len(), 8);
        assert!(bytes.starts_with(&MERGEABLE_MARKER_MAGIC));
        assert_eq!(bytes[MERGEABLE_MARKER_MAGIC.len()], kind.to_u8());
        assert_eq!(raw, mergeable_marker(&root.id(), &key, kind));
    }
}
