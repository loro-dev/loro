//! Path resolution, deep value, subscriptions, undo, and has_container.

#[cfg(feature = "counter")]
use super::common::assert_container_path;
use super::common::{deep_json, doc, ensure_by_kind, write_sample_op, MERGEABLE_KINDS};

use loro_common::{ContainerID, ContainerType, MERGEABLE_NAMESPACE_PREFIX};
use loro_internal::HandlerTrait;
use serde_json::json;

#[test]
#[cfg(feature = "counter")]
fn get_path_returns_logical_parent_path_for_mergeable_child() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let counter = root.ensure_mergeable_counter("revision").unwrap();
    let _ = counter.increment(1.0);

    assert_container_path(
        &doc,
        &counter.id(),
        &["state", "revision"],
        "mergeable child path should walk logical parent edges, not the synthetic Root name",
    );
}

#[test]
#[cfg(feature = "counter")]
fn deep_value_nests_mergeable_child_under_parent_and_hides_synthetic_root() {
    let doc = doc(1);
    let counter = doc
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    counter.increment(2.0).unwrap();

    assert_eq!(deep_json(&doc), json!({ "state": { "revision": 2.0 } }));
}

#[test]
fn deep_value_shows_unmutated_mergeable_child_as_empty() {
    let a = doc(1);
    let _child = a.get_map("state").ensure_mergeable_map("nested").unwrap();
    a.commit_then_renew();

    assert_eq!(
        deep_json(&a),
        json!({ "state": { "nested": {} } }),
        "the marker realizes the child; it shows as its empty default",
    );
}

#[test]
#[cfg(feature = "counter")]
fn parent_map_subscription_receives_mergeable_child_events() {
    use loro_internal::event::Index;
    use std::sync::{Arc, Mutex};

    let doc = doc(1);
    let root = doc.get_map("state");
    let counter = root.ensure_mergeable_counter("revision").unwrap();

    let received: Arc<Mutex<Vec<Vec<Index>>>> = Arc::new(Mutex::new(Vec::new()));
    let received_clone = received.clone();
    let _sub = doc.subscribe(
        &root.id(),
        Arc::new(move |event| {
            let mut g = received_clone.lock().unwrap();
            for container_diff in event.events.iter() {
                g.push(
                    container_diff
                        .path
                        .iter()
                        .map(|(_, idx)| idx.clone())
                        .collect(),
                );
            }
        }),
    );

    counter.increment(1.0).unwrap();
    doc.commit_then_renew();

    let captured = received.lock().unwrap();
    assert!(
        captured.iter().any(|path| path
            .iter()
            .any(|idx| matches!(idx, Index::Key(k) if &**k == "revision"))),
        "parent map subscriber should see an event whose path includes 'revision'; got {captured:?}",
    );
}

#[test]
#[cfg(feature = "counter")]
fn mergeable_child_subscription_receives_own_events() {
    use std::sync::{Arc, Mutex};

    let doc = doc(1);
    let counter = doc
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();

    let count = Arc::new(Mutex::new(0usize));
    let count_clone = count.clone();
    let _sub = doc.subscribe(
        &counter.id(),
        Arc::new(move |_event| {
            *count_clone.lock().unwrap() += 1;
        }),
    );

    counter.increment(1.0).unwrap();
    doc.commit_then_renew();
    counter.increment(2.0).unwrap();
    doc.commit_then_renew();

    let observed = *count.lock().unwrap();
    assert!(
        observed >= 2,
        "mergeable-child subscription must fire at least once per commit; got {observed} events"
    );
}

#[test]
#[cfg(feature = "counter")]
fn undo_manager_reverts_mergeable_counter_mutation() {
    use loro_internal::{ToJson, UndoManager};

    let doc = doc(1);
    let counter = doc
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    let undo = UndoManager::new(&doc);

    counter.increment(5.0).unwrap();
    doc.commit_then_renew();
    assert_eq!(counter.get_value().to_json_value(), json!(5.0));

    assert!(undo.undo().expect("undo must succeed"));
    assert_eq!(
        counter.get_value().to_json_value(),
        json!(0.0),
        "undo must revert the increment"
    );
}

#[test]
fn top_level_root_enumeration_skips_mergeable_roots_for_all_kinds() {
    use loro_internal::ToJson;

    for &kind in MERGEABLE_KINDS {
        let doc = doc(1);
        let root = doc.get_map("state");
        let child = ensure_by_kind(&root, "slot", kind).unwrap();
        write_sample_op(&child, "v").unwrap();
        doc.commit_then_renew();

        let mergeable_cid = child.id();
        assert!(mergeable_cid.is_mergeable());

        let top_level = doc.get_value().to_json_value();
        let keys: Vec<&str> = top_level
            .as_object()
            .expect("top-level doc value must be a JSON object")
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert!(keys.contains(&"state"), "{kind:?}");
        assert!(
            keys.iter()
                .all(|k| !k.starts_with(MERGEABLE_NAMESPACE_PREFIX)),
            "{kind:?}: {keys:?}"
        );
        let ContainerID::Root { name, .. } = &mergeable_cid else {
            unreachable!("mergeable cid is always a Root");
        };
        let root_name: &str = name;
        assert!(!keys.contains(&root_name), "{kind:?}: {keys:?}");
    }
}

#[test]
#[cfg(feature = "counter")]
fn top_level_root_enumeration_skips_mergeable_roots() {
    use loro_internal::ToJson;

    let doc = doc(1);
    let counter = doc
        .get_map("state")
        .ensure_mergeable_counter("revision")
        .unwrap();
    counter.increment(1.0).unwrap();
    doc.commit_then_renew();

    let mergeable_cid = counter.id();
    assert!(mergeable_cid.is_mergeable());

    let top_level = doc.get_value().to_json_value();
    let keys: Vec<&str> = top_level
        .as_object()
        .expect("top-level doc value must be a JSON object")
        .keys()
        .map(|s| s.as_str())
        .collect();
    assert!(keys.contains(&"state"));
    assert!(keys
        .iter()
        .all(|k| !k.starts_with(MERGEABLE_NAMESPACE_PREFIX)));
    let ContainerID::Root { name, .. } = &mergeable_cid else {
        unreachable!("mergeable cid is always a Root");
    };
    let root_name: &str = name;
    assert!(!keys.contains(&root_name));
    assert_eq!(deep_json(&doc), json!({ "state": { "revision": 1.0 } }));
}

#[test]
fn has_container_reports_false_for_unwritten_mergeable_children() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let parent_id = root.id();

    for (idx, &kind) in MERGEABLE_KINDS.iter().enumerate() {
        let key = format!("slot_{idx}");
        let unwritten_cid = ContainerID::new_mergeable(&parent_id, &key, kind);
        assert!(unwritten_cid.is_mergeable());
        assert!(!doc.has_container(&unwritten_cid), "{kind:?}");

        let child = ensure_by_kind(&root, &key, kind).unwrap();
        write_sample_op(&child, "v").unwrap();
        assert_eq!(child.id(), unwritten_cid, "{kind:?}");
        assert!(doc.has_container(&unwritten_cid), "{kind:?}");
    }

    assert!(doc.has_container(&ContainerID::new_root("state", ContainerType::Map)));
}

#[test]
#[cfg(feature = "counter")]
fn has_container_reports_false_for_unwritten_mergeable_child() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let unwritten_cid = ContainerID::new_mergeable(&root.id(), "revision", ContainerType::Counter);
    assert!(unwritten_cid.is_mergeable());
    assert!(!doc.has_container(&unwritten_cid));

    let counter = root.ensure_mergeable_counter("revision").unwrap();
    counter.increment(1.0).unwrap();
    assert_eq!(counter.id(), unwritten_cid);
    assert!(doc.has_container(&unwritten_cid));
    assert!(doc.has_container(&ContainerID::new_root("state", ContainerType::Map)));
}
