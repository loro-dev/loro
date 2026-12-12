//! Concurrent first-create convergence and basic merging.

use super::common::{
    assert_all_converged, doc, ensure_by_kind, sync, write_sample_op, MERGEABLE_KINDS,
};
#[cfg(feature = "counter")]
use super::common::{assert_container_path, deep_json, sync_all};

use loro_common::{LoroError, LoroResult};
use loro_internal::{cursor::PosType, handler::MapHandler, HandlerTrait, LoroDoc};
use serde_json::json;

fn mergeable_pair<H: HandlerTrait>(
    key: &str,
    ensure: impl Fn(&MapHandler, &str) -> LoroResult<H>,
) -> (LoroDoc, LoroDoc, MapHandler, MapHandler, H, H) {
    let a = doc(1);
    let b = doc(2);
    let a_root = a.get_map("state");
    let b_root = b.get_map("state");
    let a_child = ensure(&a_root, key).unwrap();
    let b_child = ensure(&b_root, key).unwrap();
    assert_eq!(
        a_child.id(),
        b_child.id(),
        "both peers should produce the same deterministic cid"
    );
    assert!(
        a_child.id().is_mergeable(),
        "cid should be in the mergeable namespace"
    );
    (a, b, a_root, b_root, a_child, b_child)
}

#[test]
#[cfg(feature = "counter")]
fn concurrent_counter_increments_show_current_lost_update_bug() {
    use loro_internal::handler::ValueOrHandler;

    let (a, b, a_root, b_root, a_counter, b_counter) =
        mergeable_pair("revision", |m, k| m.ensure_mergeable_counter(k));

    a_counter.increment(1.0).unwrap();
    b_counter.increment(1.0).unwrap();
    sync(&a, &b);

    let merged = assert_all_converged(&[&a, &b]);
    assert_eq!(
        merged,
        json!({ "state": { "revision": 2.0 } }),
        "both concurrent increments should survive on the merged counter",
    );

    let resolve_cid = |root: &MapHandler| match root.get_("revision") {
        Some(ValueOrHandler::Handler(handler)) => Some(handler.id()),
        _ => None,
    };
    assert_eq!(
        resolve_cid(&a_root),
        resolve_cid(&b_root),
        "both peers should resolve the same logical counter cid"
    );
}

#[test]
fn concurrent_text_updates_show_current_lost_update_bug() {
    let (a, b, _, _, a_text, b_text) = mergeable_pair("notes", |m, k| m.ensure_mergeable_text(k));
    a_text.insert(0, "A", PosType::Unicode).unwrap();
    b_text.insert(0, "B", PosType::Unicode).unwrap();
    sync(&a, &b);

    let value = assert_all_converged(&[&a, &b]);
    assert!(
        value == json!({ "state": { "notes": "AB" } })
            || value == json!({ "state": { "notes": "BA" } }),
        "both concurrent text edits should survive on the merged text; got {value}",
    );
}

#[test]
fn concurrent_list_inserts_show_current_lost_update_bug() {
    let (a, b, _, _, a_list, b_list) = mergeable_pair("items", |m, k| m.ensure_mergeable_list(k));
    a_list.insert(0, "A").unwrap();
    b_list.insert(0, "B").unwrap();
    sync(&a, &b);

    let value = assert_all_converged(&[&a, &b]);
    assert!(
        value == json!({ "state": { "items": ["A", "B"] } })
            || value == json!({ "state": { "items": ["B", "A"] } }),
        "both concurrent list inserts should survive on the merged list; got {value}",
    );
}

#[test]
fn concurrent_map_writes_show_current_lost_update_bug() {
    let (a, b, _, _, a_map, b_map) = mergeable_pair("profile", |m, k| m.ensure_mergeable_map(k));
    a_map.insert("name", "Ada").unwrap();
    b_map.insert("title", "Engineer").unwrap();
    sync(&a, &b);

    assert_eq!(
        assert_all_converged(&[&a, &b]),
        json!({ "state": { "profile": { "name": "Ada", "title": "Engineer" } } })
    );
}

#[test]
fn concurrent_first_create_converges_for_all_mergeable_kinds() {
    for &kind in MERGEABLE_KINDS {
        let (a, b, _, _, a_child, b_child) =
            mergeable_pair("slot", |m, k| ensure_by_kind(m, k, kind));
        write_sample_op(&a_child, "from_a").unwrap();
        write_sample_op(&b_child, "from_b").unwrap();
        sync(&a, &b);
        let converged = assert_all_converged(&[&a, &b]);
        assert!(converged["state"].get("slot").is_some(), "{kind:?}");
    }
}

#[test]
#[cfg(feature = "counter")]
fn three_peer_mergeable_counter_convergence() {
    let peers = [doc(1), doc(2), doc(3)];
    let counters: Vec<_> = peers
        .iter()
        .map(|d| {
            d.get_map("state")
                .ensure_mergeable_counter("revision")
                .unwrap()
        })
        .collect();
    assert_eq!(counters[0].id(), counters[1].id());
    assert_eq!(counters[1].id(), counters[2].id());

    for c in &counters {
        c.increment(1.0).unwrap();
    }
    sync_all(&[&peers[0], &peers[1], &peers[2]]);

    assert_eq!(
        assert_all_converged(&[&peers[0], &peers[1], &peers[2]]),
        json!({ "state": { "revision": 3.0 } })
    );
}

#[test]
#[cfg(feature = "counter")]
fn post_merge_concurrent_counter_increments_converge() {
    let (a, b, _, _, a_counter, b_counter) =
        mergeable_pair("revision", |m, k| m.ensure_mergeable_counter(k));
    a_counter.increment(1.0).unwrap();
    b_counter.increment(1.0).unwrap();
    sync(&a, &b);
    assert_eq!(deep_json(&a), json!({ "state": { "revision": 2.0 } }));

    a_counter.increment(10.0).unwrap();
    b_counter.increment(100.0).unwrap();
    sync(&a, &b);
    assert_eq!(
        assert_all_converged(&[&a, &b]),
        json!({ "state": { "revision": 112.0 } })
    );
}

#[test]
#[cfg(feature = "counter")]
fn nested_mergeable_concurrent_counter_converges() {
    let (a, b, _, _, a_profile, b_profile) =
        mergeable_pair("profile", |m, k| m.ensure_mergeable_map(k));
    let a_rev = a_profile.ensure_mergeable_counter("revision").unwrap();
    let b_rev = b_profile.ensure_mergeable_counter("revision").unwrap();
    assert_eq!(a_rev.id(), b_rev.id());

    a_rev.increment(1.0).unwrap();
    b_rev.increment(1.0).unwrap();
    sync(&a, &b);

    assert_eq!(
        assert_all_converged(&[&a, &b]),
        json!({ "state": { "profile": { "revision": 2.0 } } })
    );
    assert_container_path(
        &a,
        &a_rev.id(),
        &["state", "profile", "revision"],
        "nested mergeable path",
    );
}

#[test]
fn detached_map_ensure_mergeable_rejects_misuse_for_all_kinds() {
    let detached = MapHandler::new_detached();
    for &kind in MERGEABLE_KINDS {
        let err = ensure_by_kind(&detached, "revision", kind)
            .expect_err("detached ensure_mergeable_* must error");
        assert!(
            matches!(err, LoroError::MisuseDetachedContainer { .. }),
            "detached error must be MisuseDetachedContainer for {kind:?}; got {err:?}"
        );
    }
}

#[test]
#[cfg(feature = "counter")]
fn detached_map_ensure_mergeable_counter_rejects_misuse() {
    let detached = MapHandler::new_detached();
    let err = detached
        .ensure_mergeable_counter("revision")
        .expect_err("detached ensure_mergeable_* must error");
    assert!(
        matches!(err, LoroError::MisuseDetachedContainer { .. }),
        "detached error must be MisuseDetachedContainer; got {err:?}"
    );
}
