//! A failed import must not leave `DocState` entries, handlers, or caches pointing at arena
//! indices that its rollback handed out to other containers (loro-dev/loro#1164). See
//! `context/failed-import-arena-indices.md`.

mod common;

use common::{deep_json, from_snapshot, from_updates, peer, send};
use loro::{
    ContainerTrait, ExportMode, LoroDoc, LoroMap, LoroText, TreeID, TreeParentId, VersionVector,
};

fn import(bytes: &[u8]) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(bytes).unwrap();
    doc.set_peer_id(99).unwrap();
    doc
}

fn forge_oob_list_update(snap: &[u8], vv: &VersionVector, e: &LoroDoc) -> Vec<u8> {
    let mut json = serde_json::to_value(e.export_json_updates(vv, &e.oplog_vv()).unwrap()).unwrap();
    let last = json["changes"].as_array_mut().unwrap().last_mut().unwrap()["ops"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap();
    last["content"]["pos"] = 1000.into();
    let carrier = LoroDoc::new();
    carrier.import(snap).unwrap();
    carrier.detach();
    carrier
        .import_json_updates(serde_json::to_string(&json).unwrap())
        .unwrap();
    carrier.export(ExportMode::updates(vv)).unwrap()
}

/// A snapshot where `c` (created by peer 2 under `p`, which peer 1 deleted concurrently) has a
/// text in its meta, and an update that revives `c`, edits its meta, runs `extra_edits`, and
/// ends with a list insert forged out of bounds, which the state rejects. Also returns the
/// update before it was forged and `c`.
fn build_fixture(extra_edits: impl FnOnce(&LoroDoc)) -> (Vec<u8>, Vec<u8>, Vec<u8>, TreeID) {
    // Peer 2 creates `c` under `p` and puts a text in its meta; peer 1 deletes `p` concurrently.
    let a = peer(1);
    let p = a.get_tree("tree").create(TreeParentId::Root).unwrap();
    a.commit();
    let b = peer(2);
    send(&a, &b);
    let c = b.get_tree("tree").create(p).unwrap();
    let meta = b.get_tree("tree").get_meta(c).unwrap();
    meta.insert_container("t", LoroText::new())
        .unwrap()
        .insert(0, "z")
        .unwrap();
    b.commit();
    a.get_tree("tree").delete(p).unwrap();
    a.commit();
    send(&b, &a);
    a.get_map("m").insert("k", 1).unwrap();
    a.commit();
    let snap = a.export(ExportMode::Snapshot).unwrap();
    let vv = a.oplog_vv();

    // Peer 4 revives `c` and edits its meta, then a list insert forged out of bounds, which
    // the state rejects.
    let e = peer(4);
    e.import(&snap).unwrap();
    e.get_tree("tree").mov(c, TreeParentId::Root).unwrap();
    e.get_tree("tree")
        .get_meta(c)
        .unwrap()
        .insert("r", 1)
        .unwrap();
    extra_edits(&e);
    e.get_list("list").insert(0, 1).unwrap();
    e.get_list("list").insert(1, 2).unwrap();
    e.commit();

    let bad = forge_oob_list_update(&snap, &vv, &e);
    let good = e.export(ExportMode::updates(&vv)).unwrap();
    (snap, bad, good, c)
}

/// [`build_fixture`] with no extra edits and without the update before it was forged.
fn snapshot_and_bad_update() -> (Vec<u8>, Vec<u8>) {
    let (snap, bad, _, _) = build_fixture(|_| {});
    (snap, bad)
}

fn insert_fresh_c0(docs: [&LoroDoc; 2]) {
    for d in docs {
        d.get_map("fresh")
            .insert_container("c0", LoroMap::new())
            .unwrap()
            .insert("v", 1)
            .unwrap();
        d.commit();
    }
}

/// The repro from loro-dev/loro#1164.
#[test]
fn failed_import_leaves_state_at_freed_indices() {
    let (snap, bad) = snapshot_and_bad_update();
    let doc = import(&snap);
    let reference = import(&snap);
    assert!(doc.import(&bad).is_err());
    insert_fresh_c0([&doc, &reference]);
    // Fails: `fresh` also shows `"t": "z"` from `c`'s meta.
    assert_eq!(deep_json(&doc), deep_json(&reference));
}

/// After a failed import, new containers (roots and children) get their own state, the doc
/// round-trips through a snapshot, and every later edit matches a doc that never saw the import.
#[test]
fn containers_created_after_a_failed_import_match_a_clean_doc() {
    let (snap, bad) = snapshot_and_bad_update();
    let doc = import(&snap);
    let reference = import(&snap);
    assert!(doc.import(&bad).is_err());
    assert!(doc.import(&bad).is_err());
    for d in [&doc, &reference] {
        for i in 0..10 {
            let root = d.get_map(format!("fresh{i}").as_str());
            let child = root.insert_container("c", LoroMap::new()).unwrap();
            child.insert("v", i).unwrap();
            child
                .insert_container("t", LoroText::new())
                .unwrap()
                .insert(0, "x")
                .unwrap();
            d.get_list("list").push(i).unwrap();
            d.commit();
            assert!(!child.is_deleted());
            assert!(!root.is_deleted());
        }
    }
    let expected = deep_json(&reference);
    assert_eq!(deep_json(&doc), expected);
    assert_eq!(deep_json(&from_snapshot(&doc)), expected);
    assert_eq!(deep_json(&from_updates(&doc)), expected);
    doc.check_state_correctness_slow();
}

/// Retrying the same invalid update is rejected again, and leaves the doc unchanged.
#[test]
fn retrying_a_failed_import_is_rejected_again() {
    let (snap, bad) = snapshot_and_bad_update();
    let doc = import(&snap);
    let reference = import(&snap);
    for i in 0..5 {
        assert!(doc.import(&bad).is_err());
        assert_eq!(deep_json(&doc), deep_json(&reference));
        assert_eq!(doc.oplog_vv(), reference.oplog_vv());
        // Register a new container between the attempts.
        for d in [&doc, &reference] {
            let _ = d.get_map(format!("between{i}").as_str());
        }
    }
    // Also through `import_batch`.
    assert!(doc.import_batch(std::slice::from_ref(&bad)).is_err());
    assert!(doc.import(&bad).is_err());
    assert_eq!(deep_json(&doc), deep_json(&reference));
    doc.check_state_correctness_slow();
}

/// The containers the failed import registered (the revived node's meta, the new list) work
/// when the valid version of the update arrives later.
#[test]
fn valid_update_after_a_failed_import_matches_a_clean_doc() {
    let (snap, bad, good, _) = build_fixture(|_| {});
    let doc = import(&snap);
    let reference = import(&snap);
    assert!(doc.import(&bad).is_err());
    // Queries between the attempts that touch the containers of the failed import.
    let _ = doc.get_deep_value();
    assert!(doc.get_list("list").is_empty());
    doc.import(&good).unwrap();
    reference.import(&good).unwrap();
    assert_eq!(deep_json(&doc), deep_json(&reference));
    insert_fresh_c0([&doc, &reference]);
    assert_eq!(deep_json(&doc), deep_json(&reference));
    doc.check_state_correctness_slow();
}

/// Another thread registers containers (root handlers, tree metas) while an import fails. Its
/// handlers keep working after the rollback, and containers created afterwards get their own
/// state. Before loro-dev/loro#1164 the rollback freed the indices those handlers held.
///
/// Timing-dependent: each trial overlaps the queries with two failing imports. The number of
/// trials is `FAILED_IMPORT_THREAD_TRIALS` (default 8).
#[test]
fn handlers_created_during_a_failed_import_keep_their_containers() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    // A bad update that registers many containers before the state rejects it.
    let (snap, bad, _, c) = build_fixture(|e| {
        for i in 0..300 {
            let child = e
                .get_map("new")
                .insert_container(&format!("n{i}"), LoroMap::new())
                .unwrap();
            child.insert("v", i).unwrap();
            e.commit();
        }
    });

    let trials: usize = std::env::var("FAILED_IMPORT_THREAD_TRIALS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    for trial in 0..trials {
        let doc = import(&snap);
        let barrier = Arc::new(Barrier::new(2));
        let done = Arc::new(AtomicBool::new(false));
        let querier = {
            let doc = doc.clone();
            let barrier = barrier.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut handlers = Vec::new();
                let mut n = 0;
                while !done.load(Ordering::Acquire) || n < 4 {
                    let meta = doc.get_tree("tree").get_meta(c).unwrap();
                    assert!(meta.is_deleted());
                    handlers.push((n, doc.get_map(format!("fresh{n}").as_str())));
                    n += 1;
                    std::thread::yield_now();
                }
                handlers
            })
        };
        barrier.wait();
        assert!(doc.import(&bad).is_err());
        assert!(doc.import(&bad).is_err());
        done.store(true, Ordering::Release);
        let handlers = querier.join().unwrap();

        let reference = import(&snap);
        for (n, map) in handlers.iter() {
            map.insert("v", *n).unwrap();
            reference
                .get_map(format!("fresh{n}").as_str())
                .insert("v", *n)
                .unwrap();
        }
        for d in [&doc, &reference] {
            for i in 0..10 {
                let child = d
                    .get_map("after")
                    .insert_container(&format!("c{i}"), LoroMap::new())
                    .unwrap();
                child.insert("v", i).unwrap();
                assert!(!child.is_deleted());
            }
            d.commit();
        }
        assert_eq!(deep_json(&doc), deep_json(&reference), "trial {trial}");
        assert!(doc.get_tree("tree").get_meta(c).unwrap().is_deleted());
        doc.check_state_correctness_slow();
    }
}
