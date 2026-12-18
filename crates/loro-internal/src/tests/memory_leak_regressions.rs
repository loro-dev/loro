use std::time::Duration;

use loro_common::LoroValue;

use crate::{
    awareness::EphemeralStore,
    cursor::PosType,
    handler::{HandlerTrait, ListHandler, MapHandler, MovableListHandler, TreeHandler},
    loro::ExportMode,
    state::State,
    tests::blob_utils::{assemble_snapshot_blob, snapshot_sections},
    LoroDoc,
};

#[test]
fn failed_snapshot_import_clears_arena_parent_resolver() {
    let src = LoroDoc::new_auto_commit();
    src.set_peer_id(1).unwrap();
    let map = src.get_map("m");
    let child = map
        .insert_container("child", MapHandler::new_detached())
        .unwrap();
    child.insert("k", "v").unwrap();
    src.commit_then_renew();

    // Corrupt oplog section while keeping state section valid so `state.store.decode`
    // installs `parent_resolver` and a later step triggers `rollback_failed_snapshot_import`.
    let mut sections = snapshot_sections(&src);
    let mut bad_oplog = sections.oplog_bytes.to_vec();
    if let Some(last) = bad_oplog.last_mut() {
        *last ^= 0xff;
    }
    sections.oplog_bytes = bad_oplog.into();
    let bad_blob = assemble_snapshot_blob(&sections);

    let dst = LoroDoc::new_auto_commit();
    assert!(!dst.arena.has_parent_resolver());
    assert!(dst.import(&bad_blob).is_err());
    assert!(
        !dst.arena.has_parent_resolver(),
        "failed snapshot import must clear SharedArena::parent_resolver so rolled-back KvStore is not pinned"
    );
}

#[test]
fn movable_list_delete_removes_child_container_to_elem_entries() {
    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();
    let ml = doc.get_movable_list("ml");
    let mut cids = Vec::new();
    for i in 0..32 {
        let child = ml.insert_container(i, MapHandler::new_detached()).unwrap();
        child.insert("i", i as i64).unwrap();
        cids.push(child.id());
    }
    doc.commit_then_renew();

    let ml_idx = doc.arena.id_to_idx(&ml.id()).unwrap();
    {
        let mut state = doc.app_state().lock();
        let Some(State::MovableListState(s)) = state.store.get_container_mut(ml_idx) else {
            panic!("expected MovableListState");
        };
        assert_eq!(s.child_container_to_elem_len_for_test(), 32);
    }

    ml.delete(0, 32).unwrap();
    doc.commit_then_renew();

    {
        let mut state = doc.app_state().lock();
        let Some(State::MovableListState(s)) = state.store.get_container_mut(ml_idx) else {
            panic!("expected MovableListState");
        };
        assert_eq!(
            s.child_container_to_elem_len_for_test(),
            0,
            "deleted movable-list child containers must be removed from child_container_to_elem"
        );
    }

    // Verify all child containers are still reported as deleted.
    for cid in cids {
        let idx = doc.arena.id_to_idx(&cid).unwrap();
        assert!(doc.app_state().lock().is_deleted(idx));
    }
}

#[test]
fn json_import_and_snapshot_into_nonempty_doc_do_not_grow_str_arena() {
    let src = LoroDoc::new_auto_commit();
    src.set_peer_id(1).unwrap();
    let text = src.get_text("t");
    let payload = "hello world! ".repeat(500);
    text.insert(0, &payload, PosType::Unicode).unwrap();
    src.commit_then_renew();

    // 1. JSON import path must not append into permanent StrArena::bytes.
    let json = src
        .export_json_updates(&Default::default(), &src.oplog_vv(), false)
        .unwrap();
    let dst_json = LoroDoc::new_auto_commit();
    dst_json.import_json_updates(json).unwrap();
    assert_eq!(dst_json.get_text("t").to_string(), payload);
    assert_eq!(
        dst_json.arena.utf16_len(),
        0,
        "import_json_updates must not grow permanent StrArena::bytes"
    );

    // 2. Snapshot import into an already non-empty doc must not append into permanent StrArena::bytes.
    let snap = src.export(ExportMode::Snapshot).unwrap();
    let dst_snap = LoroDoc::new_auto_commit();
    dst_snap.set_peer_id(2).unwrap();
    dst_snap.get_map("m").insert("seed", 1).unwrap();
    dst_snap.commit_then_renew();
    assert_eq!(dst_snap.arena.utf16_len(), 0);

    dst_snap.import(&snap).unwrap();
    assert_eq!(dst_snap.get_text("t").to_string(), payload);
    assert_eq!(
        dst_snap.arena.utf16_len(),
        0,
        "importing snapshot into non-empty doc must not grow permanent StrArena::bytes"
    );
}

#[test]
fn detached_container_cycles_are_rejected() {
    // Map self-cycle
    let m1 = MapHandler::new_detached();
    assert!(m1.insert_container("self", m1.clone()).is_err());

    // Map <-> Map mutual cycle
    let m2 = MapHandler::new_detached();
    m1.insert_container("m2", m2.clone()).unwrap();
    assert!(m2.insert_container("m1", m1.clone()).is_err());

    // List self-cycle & mutual cycle with Map
    let l1 = ListHandler::new_detached();
    assert!(l1.insert_container(0, l1.clone()).is_err());
    m2.insert_container("l1", l1.clone()).unwrap();
    assert!(l1.insert_container(0, m1.clone()).is_err());

    // MovableList insert_container & set_container cycle
    let ml = MovableListHandler::new_detached();
    assert!(ml.insert_container(0, ml.clone()).is_err());
    ml.insert(0, 1).unwrap();
    assert!(ml.set_container(0, ml.clone()).is_err());

    // Detached Tree -> node meta Map -> Tree cycle
    let tree = TreeHandler::new_detached();
    let node = tree.create(None.into()).unwrap();
    let meta = tree.get_meta(node).unwrap();
    assert!(meta.insert_container("tree", tree.clone()).is_err());

    // Dropping all detached handlers must not leak or deadlock; attaching valid graph works.
    let doc = LoroDoc::new_auto_commit();
    doc.get_map("root").insert_container("m1", m1).unwrap();
    doc.commit_then_renew();
    assert_ne!(doc.get_deep_value(), LoroValue::Null);
}

#[test]
fn ephemeral_store_has_entries_tracks_tombstones_until_removed() {
    let store = EphemeralStore::new(20);
    assert!(!store.has_entries());

    store.set("k", LoroValue::from(1));
    assert!(store.has_entries());

    // Deleting creates a tombstone: get_all_states is empty, but has_entries stays true
    // until timeout + remove_outdated clears the tombstone.
    store.delete("k");
    assert!(store.get_all_states().is_empty());
    assert!(
        store.has_entries(),
        "deletion tombstone must keep has_entries() true until expired"
    );

    std::thread::sleep(Duration::from_millis(35));
    store.remove_outdated();
    assert!(!store.has_entries());
    assert!(store.get_all_states().is_empty());

    // Deleting a non-existent key also creates a tombstone that expires cleanly.
    store.delete("never_existed");
    assert!(store.has_entries());
    std::thread::sleep(Duration::from_millis(35));
    store.remove_outdated();
    assert!(!store.has_entries());
}

#[test]
fn concurrent_detached_edges_cannot_close_a_cycle() {
    for _ in 0..16 {
        let a = MapHandler::new_detached();
        let b = MapHandler::new_detached();
        for i in 0..100 {
            a.insert_container(&i.to_string(), MapHandler::new_detached())
                .unwrap();
            b.insert_container(&i.to_string(), MapHandler::new_detached())
                .unwrap();
        }
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let ab = scope.spawn(|| {
                start.wait();
                a.insert_container("b", b.clone()).is_ok()
            });
            start.wait();
            let ba = b.insert_container("a", a.clone()).is_ok();
            assert_ne!(ab.join().unwrap(), ba);
        });
    }
}
