use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::{
    blob_utils::{
        assert_doc_unchanged, corrupt_snapshot_sstable_block, corrupt_snapshot_state_bytes,
        make_json_list_update_with_four_ops, move_last_list_insert_far_out_of_bounds,
        SnapshotKvSection,
    },
    peer,
};
use crate::{
    cursor::PosType,
    encoding::json_schema::json::JsonSchema,
    loro::ExportMode,
    state::fail_next_import_state_apply_for_test,
    version::{Frontiers, VersionVector},
    LoroDoc, LoroError, LoroValue, TreeParentId,
};

fn pending_len(doc: &LoroDoc) -> usize {
    doc.oplog().lock().pending_changes_len()
}

struct DocSnapshot {
    vv: VersionVector,
    frontiers: Frontiers,
    state: LoroValue,
}

impl DocSnapshot {
    fn capture(doc: &LoroDoc) -> Self {
        Self {
            vv: doc.oplog_vv(),
            frontiers: doc.oplog_frontiers(),
            state: doc.get_deep_value(),
        }
    }

    fn assert_unchanged(&self, doc: &LoroDoc) {
        assert_doc_unchanged(doc, &self.vv, &self.frontiers, &self.state);
    }
}

fn assert_converged(actual: &LoroDoc, expected: &LoroDoc) {
    assert_doc_unchanged(
        actual,
        &expected.oplog_vv(),
        &expected.oplog_frontiers(),
        &expected.get_deep_value(),
    );
}

fn subscribe_event_counter(doc: &LoroDoc) -> (Arc<AtomicUsize>, crate::Subscription) {
    let events = Arc::new(AtomicUsize::new(0));
    let counter = events.clone();
    let sub = doc.subscribe_root(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    (events, sub)
}

fn bad_json_list_update_str(peer_id: u64) -> String {
    let (_, mut bad_json) = make_json_list_update_with_four_ops(peer_id);
    move_last_list_insert_far_out_of_bounds(&mut bad_json);
    serde_json::to_string(&bad_json).unwrap()
}

fn seed_and_later_updates() -> (LoroDoc, Vec<u8>, Vec<u8>) {
    let src = peer(1);
    let map = src.get_map("map");
    map.insert("seed", "base").unwrap();
    let update_base = src
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let version_base = src.oplog_vv();
    map.insert("later", "value").unwrap();
    let update_later = src.export(ExportMode::updates(&version_base)).unwrap();
    (src, update_base, update_later)
}

#[test]
fn import_batch_schedules_shallow_snapshots_before_loading_them() {
    use crate::loro::BatchBlobSortKey;
    use std::cell::RefCell;

    let (source, prefix, _) = seed_and_later_updates();
    let root = source.oplog_frontiers();
    let snapshot = source.export(ExportMode::shallow_snapshot(&root)).unwrap();
    let before = source.oplog_vv();
    source.get_map("map").insert("tail", 3).unwrap();
    source.commit_then_renew();
    let later = source
        .export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))
        .unwrap();
    for (fresh, detailed) in [(false, false), (false, true), (true, false), (true, true)] {
        let target = peer(2);
        let inputs = if fresh {
            [later.clone(), snapshot.clone()]
        } else {
            target.get_map("local").insert("key", 1).unwrap();
            target.commit_then_renew();
            [snapshot.clone(), prefix.clone()]
        };
        let calls = RefCell::new(Vec::new());
        let mut decode = BatchBlobSortKey::decoder();
        let loaders = inputs.into_iter().enumerate().map(|(index, blob)| {
            let bytes = bytes::Bytes::from(blob);
            let key = decode(bytes.clone()).unwrap();
            let calls = &calls;
            (key, move || {
                calls.borrow_mut().push(index);
                Ok(bytes)
            })
        });
        let status = if detailed {
            let blobs = loaders.map(|(key, load)| (Ok(key), load)).collect();
            let result = target
                .import_batch_detailed_with_loaders(blobs, false)
                .unwrap();
            assert!(result.rollback_error.is_none());
            result.status
        } else {
            target
                .import_batch_with_loaders(loaders.collect(), false)
                .unwrap()
        };
        assert_eq!(calls.into_inner(), [1, 0]);
        assert!(status.pending.is_none());
        if fresh {
            assert_eq!(target.shallow_since_frontiers(), root);
            assert_converged(&target, &source);
        } else {
            assert!(target.oplog_vv().includes_vv(&before));
            assert!(!target.is_shallow());
        }
        assert!(!target.is_detached());
    }
}

#[test]
fn failed_bootstrap_loaders_run_once_in_candidate_order() {
    use crate::loro::BatchBlobSortKey;
    use std::cell::RefCell;

    let (source, _, _) = seed_and_later_updates();
    let mut snapshots = Vec::new();
    for i in 0..3 {
        source.get_map("map").insert("tail", i).unwrap();
        source.commit_then_renew();
        let root = source.oplog_frontiers();
        snapshots.push(source.export(ExportMode::shallow_snapshot(&root)).unwrap());
    }
    let expected = LoroDoc::new();
    expected.import(&snapshots[1]).unwrap();
    snapshots.push(source.export(ExportMode::Snapshot).unwrap());
    let calls = RefCell::new(Vec::new());
    let mut decode = BatchBlobSortKey::decoder();
    let loaders = snapshots
        .into_iter()
        .enumerate()
        .rev()
        .map(|(index, blob)| {
            let bytes = bytes::Bytes::from(blob);
            let key = decode(bytes.clone());
            let calls = &calls;
            (key, move || {
                calls.borrow_mut().push(index);
                match index {
                    3 | 0 => Err(LoroError::DecodeChecksumMismatchError),
                    _ => Ok(bytes),
                }
            })
        });
    let target = peer(2);
    let result = target
        .import_batch_detailed_with_loaders(loaders.collect(), false)
        .unwrap();
    assert_eq!(calls.into_inner(), [3, 0, 1, 2]);
    assert!(result.rollback_error.is_none());
    assert!(result.status.pending.is_none());
    assert_eq!(
        target.shallow_since_frontiers(),
        expected.shallow_since_frontiers()
    );
    assert_converged(&target, &source);
}

#[test]
fn import_batch_snapshot_keeps_untouched_state_lazy() {
    use crate::HandlerTrait;
    let source = peer(1);
    for i in 0..64 {
        source
            .get_text(format!("text-{i}"))
            .insert_unicode(0, "snapshot text")
            .unwrap();
    }
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let vv = source.oplog_vv();
    source
        .get_text("text-0")
        .insert_unicode(0, "edit ")
        .unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();

    let split = LoroDoc::new();
    split.import(&snapshot).unwrap();
    split.import(&update).unwrap();
    let batch = LoroDoc::new();
    // Sorting must still put the full snapshot first.
    let status = batch.import_batch(&[update, snapshot]).unwrap();
    assert!(status.pending.is_none());
    assert_eq!(
        status.success,
        crate::version::VersionRange::from_vv(&source.oplog_vv())
    );
    for doc in [&split, &batch] {
        let untouched = doc.get_text("text-63").idx();
        assert!(
            !doc.app_state().lock().store.has_decoded_state(untouched),
            "snapshot bootstrap must not replay untouched container state"
        );
    }
    assert_eq!(batch.oplog_vv(), split.oplog_vv());
    assert_eq!(batch.state_frontiers(), split.state_frontiers());
    assert_eq!(batch.get_deep_value(), split.get_deep_value());
}

#[test]
fn import_batch_snapshot_checkout_failure_resets_state_and_history() {
    let source = LoroDoc::new_auto_commit();
    source
        .get_text("text")
        .insert_unicode(0, "snapshot")
        .unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let target = LoroDoc::new_auto_commit();
    // Existing handles and subscriptions must remain usable after rollback.
    let text = target.get_text("text");
    let before = target.get_deep_value();
    let (events, _sub) = subscribe_event_counter(&target);
    let err = target
        .import_batch(&[snapshot.clone(), malformed_binary_update(91)])
        .unwrap_err();
    assert!(err.to_string().contains("list diff"), "{err:?}");
    assert!(!target.is_detached());
    assert!(!target.oplog().lock().batch_importing);
    assert_eq!(target.oplog_vv(), VersionVector::default());
    assert_eq!(target.state_frontiers(), Frontiers::default());
    assert_eq!(target.get_deep_value(), before);
    assert_eq!(pending_len(&target), 0);
    assert_eq!(events.load(Ordering::SeqCst), 0);
    assert!(target.drop_pending_events().is_empty());
    text.insert_unicode(0, "still usable").unwrap();
    target.commit_then_renew();
    assert_eq!(text.to_string(), "still usable");
    target.import(&snapshot).unwrap();
    assert_eq!(target.state_frontiers(), target.oplog_frontiers());
}

#[test]
fn import_batch_snapshot_preserves_preexisting_pending_changes() {
    let remote = peer(72);
    remote.get_map("remote").insert("first", 1).unwrap();
    let base = remote.export(ExportMode::all_updates()).unwrap();
    let vv = remote.oplog_vv();
    remote.get_map("remote").insert("later", 2).unwrap();
    let pending = remote.export(ExportMode::updates(&vv)).unwrap();

    let source = peer(73);
    source.get_map("source").insert("snapshot", 1).unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let vv = source.oplog_vv();
    source.get_map("source").insert("update", 2).unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();

    let target = LoroDoc::new();
    target.import(&pending).unwrap();
    assert_eq!(pending_len(&target), 1);
    let status = target.import_batch(&[snapshot, update]).unwrap();
    assert!(status.pending.is_some());
    assert_eq!(pending_len(&target), 1);
    target.import(&base).unwrap();
    source.import(&base).unwrap();
    source.import(&pending).unwrap();
    assert_eq!(pending_len(&target), 0);
    assert_eq!(target.get_deep_value(), source.get_deep_value());
    assert_eq!(target.oplog_vv(), source.oplog_vv());
}

#[test]
fn import_batch_snapshot_panic_keeps_prefix_attached() {
    let source = LoroDoc::new_auto_commit();
    source.get_map("map").insert("snapshot", 1).unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let vv = source.oplog_vv();
    source.get_map("map").insert("update", 2).unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();
    let blobs = [snapshot.clone(), update];
    let target = LoroDoc::new_auto_commit();
    crate::loro::panic_at_batch_import_blob_for_test(1);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = target.import_batch(&blobs);
    }))
    .is_err());
    assert!(!target.is_detached());
    assert!(!target.oplog().lock().batch_importing);
    assert_eq!(target.oplog_vv(), vv);
    assert_eq!(target.state_frontiers(), target.oplog_frontiers());
    let expected = LoroDoc::new();
    expected.import(&snapshot).unwrap();
    assert_eq!(target.get_deep_value(), expected.get_deep_value());
    target.import_batch(&blobs).unwrap();
    assert_eq!(target.get_deep_value(), source.get_deep_value());
    target.get_map("map").insert("local", 3).unwrap();
}

#[test]
fn import_batch_snapshot_into_detached_empty_doc_only_updates_history() {
    let source = LoroDoc::new_auto_commit();
    source
        .get_text("text")
        .insert_unicode(0, "snapshot")
        .unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let vv = source.oplog_vv();
    source.get_text("text").insert_unicode(0, "update").unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();
    let target = LoroDoc::new();
    target.detach();
    target.import_batch(&[snapshot, update]).unwrap();
    assert!(target.is_detached());
    assert_eq!(target.state_frontiers(), Frontiers::default());
    assert_eq!(target.oplog_vv(), source.oplog_vv());
    assert_eq!(target.get_text("text").to_string(), "");
    target.attach();
    assert_eq!(target.get_deep_value(), source.get_deep_value());
}

fn make_multi_peer_frontier_doc() -> LoroDoc {
    let base = peer(1);
    base.get_map("map").insert("base", 0).unwrap();
    base.get_text("text").insert_unicode(0, "base").unwrap();
    let tree = base.get_tree("tree");
    let root = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(root).unwrap().insert("base", 0).unwrap();

    let base_updates = base.export(ExportMode::all_updates()).unwrap();

    let peer2 = base.fork();
    peer2.set_peer_id(2).unwrap();
    peer2.get_map("map").insert("p2", 2).unwrap();
    peer2.get_text("text").insert_unicode(0, "p2").unwrap();
    peer2.commit_then_renew();
    let peer2_updates = peer2.export(ExportMode::updates(&base.oplog_vv())).unwrap();

    let peer3 = base.fork();
    peer3.set_peer_id(3).unwrap();
    peer3.get_map("map").insert("p3", 3).unwrap();
    let peer3_tree = peer3.get_tree("tree");
    let node = peer3_tree.create(TreeParentId::Root).unwrap();
    peer3_tree.get_meta(node).unwrap().insert("p3", 3).unwrap();
    peer3.commit_then_renew();
    let peer3_updates = peer3.export(ExportMode::updates(&base.oplog_vv())).unwrap();

    let target = LoroDoc::new();
    target.import(&base_updates).unwrap();
    target.import(&peer2_updates).unwrap();
    target.import(&peer3_updates).unwrap();
    target
}

#[test]
fn failed_dependency_import_rolls_back_single_pending_change() {
    let (src, update_base, update_later) = seed_and_later_updates();

    let dst = LoroDoc::new();
    dst.import(&update_later).unwrap();
    assert_eq!(pending_len(&dst), 1);
    let snap_before = DocSnapshot::capture(&dst);

    fail_next_import_state_apply_for_test();
    let err = dst.import(&update_base).unwrap_err();
    assert!(
        err.to_string().contains("state apply failpoint"),
        "unexpected error: {err:?}"
    );
    assert_eq!(pending_len(&dst), 1);
    snap_before.assert_unchanged(&dst);

    dst.import(&update_base).unwrap();
    assert_eq!(pending_len(&dst), 0);
    assert_converged(&dst, &src);
}

#[test]
fn rejected_unlock_keeps_the_child_pending_and_unlinked() {
    use crate::{HandlerTrait, MapHandler, MemoryBudget};

    let src = peer(1);
    let list = src.get_list("tasks");
    list.insert(0, "first").unwrap();
    let dep = src.export(ExportMode::all_updates()).unwrap();
    let snapshot = src.export(ExportMode::Snapshot).unwrap();
    let base = src.oplog_vv();
    list.insert(1, "second").unwrap();
    let child = list
        .insert_container(2, MapHandler::new_detached())
        .unwrap();
    child.insert("title", "third").unwrap();
    let tail = src.export(ExportMode::updates(&base)).unwrap();

    for input in [&dep, &snapshot] {
        let dst = peer(2);
        dst.import(&tail).unwrap();
        let before = doc_shape(&dst);
        let idx = dst.arena.id_to_idx(&child.id()).unwrap();
        let parent = dst.arena.id_to_idx(&list.id()).unwrap();
        assert_eq!(
            dst.oplog().lock().pending_changes.parent_of(&child.id()),
            Some(parent)
        );
        assert_eq!(dst.arena.get_registered_parent(idx), None);

        // Both indices predate the import. Only their link must be rolled back.
        dst.set_memory_budget(MemoryBudget::new().with_max_doc_bytes(1));
        let err = dst.import(input).unwrap_err();
        assert!(err.memory_limit_info().is_some());
        assert_eq!(doc_shape(&dst), before);
        assert_eq!(dst.arena.get_registered_parent(idx), None);
        assert!(!dst.has_container(&child.id()));
        let err = dst.import_batch(&[input.clone(), dep.clone()]).unwrap_err();
        assert!(err.memory_limit_info().is_some());
        assert_eq!(doc_shape(&dst), before);
        assert_eq!(dst.arena.get_registered_parent(idx), None);
        assert!(!dst.has_container(&child.id()));
        dst.set_memory_budget(MemoryBudget::default());
        dst.import(input).unwrap();
        assert_eq!(dst.arena.get_registered_parent(idx), Some(Some(parent)));
        assert_converged(&dst, &src);
    }
}

#[test]
fn failed_dependency_import_rolls_back_multiple_pending_changes() {
    let base = peer(1);
    let map = base.get_map("map");
    map.insert("seed", "base").unwrap();
    let update_base = base
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let version_base = base.oplog_vv();

    let peer2 = peer(2);
    peer2.import(&update_base).unwrap();
    peer2.get_map("map").insert("p2", "B").unwrap();
    let update_peer2 = peer2.export(ExportMode::updates(&version_base)).unwrap();

    let peer3 = peer(3);
    peer3.import(&update_base).unwrap();
    peer3.get_map("map").insert("p3", "C").unwrap();
    let update_peer3 = peer3.export(ExportMode::updates(&version_base)).unwrap();

    let expected = LoroDoc::new();
    expected.import(&update_base).unwrap();
    expected.import(&update_peer2).unwrap();
    expected.import(&update_peer3).unwrap();

    let dst = LoroDoc::new();
    dst.import(&update_peer2).unwrap();
    dst.import(&update_peer3).unwrap();
    assert_eq!(pending_len(&dst), 2);

    let snap_before = DocSnapshot::capture(&dst);

    fail_next_import_state_apply_for_test();
    let err = dst.import(&update_base).unwrap_err();
    assert!(
        err.to_string().contains("state apply failpoint"),
        "unexpected error: {err:?}"
    );
    assert_eq!(pending_len(&dst), 2);
    snap_before.assert_unchanged(&dst);

    dst.import(&update_base).unwrap();
    assert_eq!(pending_len(&dst), 0);
    assert_converged(&dst, &expected);
}

#[test]
fn failed_import_keeps_multi_peer_frontiers_intact() {
    let target = make_multi_peer_frontier_doc();
    let snap_before = DocSnapshot::capture(&target);
    assert!(snap_before.vv.iter().count() >= 3);

    let bad_json = bad_json_list_update_str(4);

    let err = target.import_json_updates(&bad_json).unwrap_err();
    assert!(
        err.to_string().contains("list diff"),
        "expected state list bounds validation, got {err:?}"
    );
    snap_before.assert_unchanged(&target);
}

#[test]
fn malformed_json_import_returns_error_without_mutating_doc() {
    let doc = make_multi_peer_frontier_doc();
    let snap_before = DocSnapshot::capture(&doc);

    let err = doc
        .import_json_updates("[3,{ \"('  k\" :\n\n42222 }]")
        .unwrap_err();
    assert_eq!(err, LoroError::InvalidJsonSchema);
    snap_before.assert_unchanged(&doc);
}

#[test]
fn failed_import_does_not_emit_events() {
    let doc = LoroDoc::new();
    let (hit, _sub) = subscribe_event_counter(&doc);

    let bad_json = bad_json_list_update_str(7);
    let err = doc.import_json_updates(&bad_json).unwrap_err();
    assert!(
        err.to_string().contains("list diff"),
        "expected state list bounds validation, got {err:?}"
    );
    assert_eq!(hit.load(Ordering::SeqCst), 0);
    assert!(doc.drop_pending_events().is_empty());

    let (_, good_json) = make_json_list_update_with_four_ops(8);
    let good_json = serde_json::to_string(&good_json).unwrap();
    doc.import_json_updates(&good_json).unwrap();
    assert!(hit.load(Ordering::SeqCst) > 0);
}

/// Build a binary update blob that decodes into the `OpLog` fine but whose ops are
/// rejected by `DocState` validation (list insert far out of bounds).
fn malformed_binary_update(peer: u64) -> Vec<u8> {
    let bad_json = bad_json_list_update_str(peer);

    // A detached doc records changes into the OpLog without applying them to state,
    // so the malformed op survives into the exported binary updates.
    let carrier = LoroDoc::new();
    carrier.detach();
    carrier.import_json_updates(bad_json).unwrap();
    carrier.export(ExportMode::all_updates()).unwrap()
}

fn doc_with_snapshot_and_pending_updates() -> (LoroDoc, Vec<Vec<u8>>, LoroDoc) {
    let base = peer(1);
    base.get_text("text").insert_unicode(0, "base").unwrap();
    base.get_list("list").push("base").unwrap();
    base.commit_then_renew();
    let snapshot = base.export(ExportMode::Snapshot).unwrap();
    let base_vv = base.oplog_vv();

    // A chain of updates from a second peer. Imported out of order, all but the
    // first land in `pending_changes` until their deps arrive.
    let peer2 = base.fork();
    peer2.set_peer_id(2).unwrap();
    let mut chain = Vec::new();
    let mut from = base_vv.clone();
    for i in 0..5 {
        peer2.get_map("map").insert(&format!("k{i}"), i).unwrap();
        peer2.commit_then_renew();
        chain.push(peer2.export(ExportMode::updates(&from)).unwrap());
        from = peer2.oplog_vv();
    }
    // Latest first: everything but the last blob stays pending while the batch runs.
    chain.reverse();

    let dst = peer(3);
    dst.import(&snapshot).unwrap();
    (dst, chain, peer2)
}

/// A blob whose ops only fail when they reach `DocState` used to panic inside the
/// batch reattach (`checkout to oplog frontiers should succeed`), unwinding past the
/// reattach and leaving the document detached — and every later import/export broken.
#[test]
fn import_batch_with_unappliable_update_stays_attached_and_rolls_back() {
    let (dst, mut blobs, _) = doc_with_snapshot_and_pending_updates();
    blobs.insert(0, malformed_binary_update(21));

    let snap_before = DocSnapshot::capture(&dst);

    let err = dst
        .import_batch(&blobs)
        .expect_err("a state-rejected op must fail the batch");
    assert!(
        err.to_string().contains("list diff"),
        "expected state list bounds validation, got {err:?}"
    );

    assert!(
        !dst.is_detached(),
        "import_batch must leave the doc attached"
    );
    assert!(!dst.oplog().lock().batch_importing);
    snap_before.assert_unchanged(&dst);
    // The chain blobs were parked and then unlocked *within* the batch; its rollback
    // must not resurrect them. A resurrected entry would carry `ContainerIdx`
    // registrations the arena rollback just truncated.
    assert_eq!(
        pending_len(&dst),
        0,
        "changes the batch itself parked must not survive its rollback"
    );

    // Still fully usable afterwards.
    dst.get_text("text").insert_unicode(0, "after").unwrap();
    dst.commit_then_renew();
    assert_eq!(dst.state_frontiers(), dst.oplog_frontiers());
}

/// A batch can unlock changes that were parked *before* it started. If the batch is
/// rolled back, those changes must be re-parked, or the document would silently drop
/// them and diverge once their deps finally arrive.
#[test]
fn failed_import_batch_reparks_prebatch_pending_changes() {
    let (src, update_base, update_later) = seed_and_later_updates();

    let dst = LoroDoc::new();
    dst.import(&update_later).unwrap();
    assert_eq!(pending_len(&dst), 1);
    let snap_before = DocSnapshot::capture(&dst);

    // `update_base` unlocks the pre-batch pending change mid-batch; the malformed
    // blob then makes the closing reattach fail and rolls the whole batch back.
    let err = dst
        .import_batch(&[update_base.clone(), malformed_binary_update(31)])
        .expect_err("the malformed blob must fail the whole batch");
    assert!(err.to_string().contains("list diff"), "{err:?}");
    assert!(!dst.is_detached());
    assert_eq!(
        pending_len(&dst),
        1,
        "the pending change the batch unlocked must be re-parked"
    );
    snap_before.assert_unchanged(&dst);

    // Retrying without the bad blob applies base and unlocks the re-parked change.
    dst.import(&update_base).unwrap();
    assert_eq!(pending_len(&dst), 0);
    assert_eq!(dst.oplog_vv(), src.oplog_vv());
    assert_eq!(dst.get_deep_value(), src.get_deep_value());
}

/// A rollback also restores which parked change holds an id, or an import after it
/// compares with changes that are gone, or misses ones that came back.
#[test]
fn failed_import_batch_restores_which_parked_changes_hold_their_ids() {
    let dep_doc = peer(1);
    dep_doc.get_text("t").insert_unicode(0, "x").unwrap();
    let dep = dep_doc
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let dep_vv = dep_doc.oplog_vv();
    let writer = |text: &str| {
        let doc = peer(7);
        doc.import(&dep).unwrap();
        doc.get_text("t").insert_unicode(1, text).unwrap();
        doc.export(ExportMode::updates(&dep_vv)).unwrap()
    };
    let (a, b) = (writer("A"), writer("B"));

    // Parked by the batch: gone with it, so `b` no longer conflicts.
    let doc = LoroDoc::new();
    doc.import_batch(&[a.clone(), malformed_binary_update(31)])
        .expect_err("the malformed blob must fail the whole batch");
    assert_eq!(pending_len(&doc), 0);
    doc.import(&b).unwrap();
    doc.import(&dep).unwrap();
    assert_eq!(doc.get_text("t").to_string(), "xB");

    // Parked before it, unlocked by it, and parked again.
    let doc = LoroDoc::new();
    doc.import(&a).unwrap();
    doc.import_batch(&[dep.clone(), malformed_binary_update(31)])
        .expect_err("the malformed blob must fail the whole batch");
    assert_eq!(pending_len(&doc), 1);
    assert!(matches!(doc.import(&b), Err(LoroError::UsedOpID { .. })));
    doc.import(&dep).unwrap();
    assert_eq!(doc.get_text("t").to_string(), "xA");
}

/// Changes are parked under the ID of the dep they are missing, so two peers waiting
/// on the same change share one pending slot. When a batch appends to a slot that
/// already held a pre-batch change, rollback has to trim its own entry off and keep
/// the older one — dropping the slot loses a change the document still needs, and
/// keeping both resurrects a change whose arena registrations were just truncated.
#[test]
fn failed_import_batch_trims_only_its_own_entry_from_a_shared_pending_slot() {
    let p1 = peer(1);
    p1.get_map("map").insert("seed", "v").unwrap();
    p1.commit_then_renew();
    // Never shipped to `dst`, so everything below stays parked on it.
    let u_seed = p1
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let vv_seed = p1.oplog_vv();

    let waiter = |p: u64, key: &str| {
        let d = peer(p);
        d.import(&u_seed).unwrap();
        d.get_map("map").insert(key, "v").unwrap();
        d.commit_then_renew();
        d.export(ExportMode::updates(&vv_seed)).unwrap()
    };
    let u_p2 = waiter(2, "p2");
    let u_p3 = waiter(3, "p3");

    let dst = peer(9);
    dst.import(&u_p2).unwrap();
    assert_eq!(pending_len(&dst), 1, "p2 waits on the seed change");
    let snap_before = DocSnapshot::capture(&dst);

    // `u_p3` parks in the same slot as `u_p2`; the malformed blob then fails the
    // closing reattach and rolls the whole batch back.
    let err = dst
        .import_batch(&[u_p3.clone(), malformed_binary_update(41)])
        .expect_err("the malformed blob must fail the whole batch");
    assert!(err.to_string().contains("list diff"), "{err:?}");
    assert!(!dst.is_detached());
    assert_eq!(
        pending_len(&dst),
        1,
        "rollback must keep the pre-batch change and drop only the batch's own"
    );
    snap_before.assert_unchanged(&dst);

    // The kept change is still the right one, and the doc converges on a retry.
    dst.import(&u_seed).unwrap();
    assert_eq!(pending_len(&dst), 0, "the seed unlocks the kept p2 change");
    dst.import(&u_p3).unwrap();

    let expected = peer(8);
    expected.import(&u_seed).unwrap();
    expected.import(&u_p2).unwrap();
    expected.import(&u_p3).unwrap();
    assert_eq!(dst.oplog_vv(), expected.oplog_vv());
    assert_eq!(dst.get_deep_value(), expected.get_deep_value());
}

/// One blob can both park a change and unlock it in the same import: B1 parks while
/// A1 is missing, B0 unlocks A1, and the cascade then applies B1. If that import's
/// state apply fails, rollback must re-park only what was pending *before* the
/// import — resurrecting the import's own parked changes would leave pending entries
/// whose arena registrations were just rolled back.
#[test]
fn failed_import_reparks_only_preexisting_pending_changes() {
    use loro_common::IdSpan;

    let a = peer(1);
    a.get_text("text").insert_unicode(0, "A0").unwrap();
    let u_a0 = a
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let vv_a0 = a.oplog_vv();
    let a_counter_after_a0 = *vv_a0.get(&1).unwrap();

    let b = peer(2);
    b.import(&u_a0).unwrap();
    b.get_text("text").insert_unicode(2, "B0").unwrap();
    let u_b0 = b.export(ExportMode::updates(&vv_a0)).unwrap();

    a.import(&u_b0).unwrap();
    a.get_text("text").insert_unicode(4, "A1").unwrap();
    let a_counter_after_a1 = *a.oplog_vv().get(&1).unwrap();
    // Peer-A ops only (A1), without B0 — pending on a doc that only has A0.
    let u_a1_only = a
        .export(ExportMode::updates_in_range(vec![IdSpan::new(
            1,
            a_counter_after_a0,
            a_counter_after_a1,
        )]))
        .unwrap();

    b.import(&u_a1_only).unwrap();
    b.get_text("text").insert_unicode(6, "B1").unwrap();
    // Single blob with B0 and B1; B1 depends on A1.
    let u_b0_b1 = b.export(ExportMode::updates(&vv_a0)).unwrap();

    let d = peer(3);
    d.import(&u_a0).unwrap();
    d.import(&u_a1_only).unwrap();
    assert_eq!(pending_len(&d), 1);
    let snap_before = DocSnapshot::capture(&d);

    fail_next_import_state_apply_for_test();
    let err = d.import(&u_b0_b1).unwrap_err();
    assert!(err.to_string().contains("state apply failpoint"), "{err:?}");
    assert_eq!(
        pending_len(&d),
        1,
        "only the pre-import pending change may be re-parked"
    );
    snap_before.assert_unchanged(&d);

    // Retrying converges.
    d.import(&u_b0_b1).unwrap();
    assert_eq!(pending_len(&d), 0);
    assert_eq!(d.oplog_vv(), b.oplog_vv());
    assert_eq!(d.get_deep_value(), b.get_deep_value());
}

/// The same guarantee for a panic (malformed remote data reaching an `unreachable!`
/// in decode/apply is the shape that originally stranded the document). The blobs
/// imported before the panic must still be applied to `DocState`.
#[test]
fn import_batch_panic_leaves_doc_attached() {
    let (dst, blobs, expected) = doc_with_snapshot_and_pending_updates();
    assert!(blobs.len() > 2);

    crate::loro::panic_at_batch_import_blob_for_test(2);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = dst.import_batch(&blobs);
    }));
    assert!(panicked.is_err(), "the failpoint should have panicked");

    assert!(
        !dst.is_detached(),
        "import_batch must leave the doc attached"
    );
    assert!(!dst.oplog().lock().batch_importing);
    assert_eq!(dst.state_frontiers(), dst.oplog_frontiers());

    // The document still accepts the updates it missed.
    dst.import_batch(&blobs).unwrap();
    assert!(!dst.is_detached());
    assert_eq!(dst.oplog_vv(), expected.oplog_vv());
    assert_eq!(dst.get_deep_value(), expected.get_deep_value());
}

/// A doc that was already detached must stay detached: the batch is only allowed to
/// restore the pre-batch mode, not to silently attach.
#[test]
fn import_batch_keeps_explicitly_detached_doc_detached() {
    let (dst, blobs, _) = doc_with_snapshot_and_pending_updates();
    dst.detach();
    let state_frontiers = dst.state_frontiers();

    dst.import_batch(&blobs).unwrap();
    assert!(dst.is_detached());
    assert_eq!(dst.state_frontiers(), state_frontiers);
    assert!(!dst.oplog().lock().batch_importing);
}

#[test]
fn corrupt_snapshot_import_rolls_back_empty_doc() {
    let src = peer(9);
    src.get_text("text").insert_unicode(0, "snapshot").unwrap();
    src.get_list("list").push("value").unwrap();
    let snapshot = src.export(ExportMode::Snapshot).unwrap();
    let mut corrupt_snapshot = snapshot.clone();
    corrupt_snapshot_state_bytes(&mut corrupt_snapshot);

    let dst = LoroDoc::new();
    let snap_before = DocSnapshot::capture(&dst);
    let err = dst.import(&corrupt_snapshot).unwrap_err();
    assert!(
        err.to_string().contains("decode_snapshot")
            || err.to_string().contains("Decode")
            || err.to_string().contains("snapshot"),
        "unexpected error: {err:?}"
    );
    snap_before.assert_unchanged(&dst);
    assert!(dst.oplog().lock().is_empty());

    dst.import(&snapshot).unwrap();
    assert_eq!(dst.get_deep_value(), src.get_deep_value());
}

#[test]
fn corrupt_snapshot_batch_preserves_empty_handles() {
    let source = LoroDoc::new_auto_commit();
    source
        .get_text("text")
        .insert_unicode(0, "snapshot")
        .unwrap();
    let mut snapshot = source.export(ExportMode::Snapshot).unwrap();
    corrupt_snapshot_state_bytes(&mut snapshot);
    let empty_update = LoroDoc::new().export(ExportMode::all_updates()).unwrap();
    let target = LoroDoc::new_auto_commit();
    let text = target.get_text("existing");
    let before = target.get_deep_value();
    assert!(target.import_batch(&[snapshot, empty_update]).is_err());
    assert!(!target.is_detached());
    assert_eq!(target.get_deep_value(), before);
    assert_eq!(target.oplog_vv(), VersionVector::default());
    text.insert_unicode(0, "usable").unwrap();
    assert_eq!(text.to_string(), "usable");
}

#[test]
fn snapshot_import_rejects_corrupt_inner_sstable_with_valid_envelope_checksum() {
    let src = peer(9);
    src.get_map("map").insert("key", "value").unwrap();
    let snapshot = src.export(ExportMode::Snapshot).unwrap();

    for section in [SnapshotKvSection::OpLog, SnapshotKvSection::State] {
        let mut corrupted = snapshot.clone();
        corrupt_snapshot_sstable_block(&mut corrupted, section);

        let dst = LoroDoc::new();
        let err = dst
            .import(&corrupted)
            .expect_err("invalid inner SSTable checksum must fail during import");
        assert!(
            err.to_string().contains("checksum") || err.to_string().contains("Checksum"),
            "unexpected {section:?} import error: {err:?}"
        );
        assert!(dst.oplog().lock().is_empty());
        assert!(dst
            .get_deep_value()
            .as_map()
            .is_some_and(|value| value.is_empty()));
    }
}

/// A change whose deps are before the shallow root is rejected AND dropped:
/// it must not linger in the pending store, where it could never be unlocked.
/// Locks in the "dropped, not pending" guarantee documented by
/// `loro/tests/shallow_snapshot_concurrency.rs`.
#[test]
fn outdated_update_on_shallow_doc_is_dropped_not_pending() {
    let a = peer(1);
    a.get_map("m").insert("a", 1).unwrap();
    a.commit_then_renew();
    let v_vv = a.oplog_vv();
    let v_frontiers = a.oplog_frontiers();
    a.get_map("m").insert("b", 2).unwrap();
    a.commit_then_renew();
    let f = a.oplog_frontiers();
    a.get_map("m").insert("c", 3).unwrap();
    a.commit_then_renew();

    // B is bootstrapped from the shallow snapshot at F.
    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::shallow_snapshot(&f)).unwrap())
        .unwrap();
    assert_eq!(pending_len(&b), 0);

    // C holds full history up to V and edits on top of it, concurrent with F.
    let c = LoroDoc::new();
    c.import(&a.export(ExportMode::snapshot_at(&v_frontiers)).unwrap())
        .unwrap();
    c.set_peer_id(2).unwrap();
    c.get_map("m").insert("from_c", true).unwrap();
    c.commit_then_renew();
    let updates = c.export(ExportMode::updates(&v_vv)).unwrap();

    let err = b.import(&updates).unwrap_err();
    assert!(matches!(
        err,
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    ));
    assert_eq!(
        pending_len(&b),
        0,
        "outdated changes must be dropped, not parked as pending"
    );
}

/// Binary update whose movable-list move targets an element that never existed.
/// The public import paths reject it, so the carrier inserts the decoded change
/// straight into its oplog to obtain the bytes.
fn binary_update_moving_unknown_movable_list_elem() -> (LoroDoc, Vec<u8>) {
    let doc = peer(1);
    let list = doc.get_movable_list("list");
    list.insert(0, "a").unwrap();
    list.insert(1, "b").unwrap();
    doc.commit_then_renew();

    let json = serde_json::json!({
        "schema_version": 1,
        "start_version": {},
        "peers": ["1"],
        "changes": [{
            "id": "2@0", "timestamp": 0, "deps": ["1@0"], "lamport": 2, "msg": null,
            "ops": [{
                "container": "cid:root-list:MovableList",
                "content": {"type": "move", "from": 0, "to": 1, "elem_id": "L99@0"},
                "counter": 2
            }]
        }]
    });
    let bytes = binary_update_bypassing_validation(&doc, json);
    (doc, bytes)
}

/// Encode the JSON `changes` on top of `doc` as a binary update. The carrier inserts
/// the decoded changes straight into its oplog, so no import validation runs.
fn binary_update_bypassing_validation(doc: &LoroDoc, json: serde_json::Value) -> Vec<u8> {
    let carrier = LoroDoc::new();
    carrier
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let json: JsonSchema = serde_json::from_value(json).unwrap();
    {
        let mut oplog = carrier.oplog().lock();
        let changes =
            crate::encoding::json_schema::decode_json_changes(json, &oplog.arena).unwrap();
        crate::encoding::apply_decoded_changes_to_oplog(&mut oplog, changes).unwrap();
    }
    carrier
        .export(ExportMode::updates(&doc.oplog_vv()))
        .unwrap()
}

/// Peer 2 edits a map, and peer 3 moves an unknown element in a change that depends on
/// peer 2's. The import preflight used to skip peer 3's ops because its deps were not
/// in the DAG yet, so the blob was imported without a rollback scope or validation.
#[test]
fn binary_forged_move_behind_same_blob_dependency_is_rejected() {
    let (doc, _) = binary_update_moving_unknown_movable_list_elem();
    let json = serde_json::json!({
        "schema_version": 1,
        "start_version": {},
        "peers": ["1", "2", "3"],
        "changes": [
            {
                "id": "0@1", "timestamp": 0, "deps": ["1@0"], "lamport": 2, "msg": null,
                "ops": [{
                    "container": "cid:root-meta:Map",
                    "content": {"type": "insert", "key": "k", "value": 1},
                    "counter": 0
                }]
            },
            {
                "id": "0@2", "timestamp": 0, "deps": ["0@1"], "lamport": 3, "msg": null,
                "ops": [{
                    "container": "cid:root-list:MovableList",
                    "content": {"type": "move", "from": 0, "to": 1, "elem_id": "L99@0"},
                    "counter": 0
                }]
            }
        ]
    });
    let bad = binary_update_bypassing_validation(&doc, json);
    let snap_before = DocSnapshot::capture(&doc);

    let err = doc.import(&bad).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    snap_before.assert_unchanged(&doc);

    let err = doc.import_batch(std::slice::from_ref(&bad)).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert!(!doc.is_detached());
    snap_before.assert_unchanged(&doc);

    doc.detach();
    let err = doc.import(&bad).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    doc.attach();
    snap_before.assert_unchanged(&doc);

    doc.get_movable_list("list").mov(0, 1).unwrap();
    doc.commit_then_renew();
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
}

#[test]
fn binary_move_of_unknown_movable_list_elem_is_rejected_atomically() {
    let (doc, bad) = binary_update_moving_unknown_movable_list_elem();
    let snap_before = DocSnapshot::capture(&doc);

    let err = doc.import(&bad).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    snap_before.assert_unchanged(&doc);

    doc.detach();
    let err = doc.import(&bad).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    doc.attach();
    snap_before.assert_unchanged(&doc);

    doc.get_movable_list("list").mov(0, 1).unwrap();
    doc.commit_then_renew();
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
}

/// Blobs inside an attached `import_batch` are imported detached, so their element
/// references are validated once in `BatchImportGuard::finish`.
#[test]
fn import_batch_with_move_of_unknown_movable_list_elem_rolls_back() {
    let (doc, bad) = binary_update_moving_unknown_movable_list_elem();
    let valid = peer(2);
    valid
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    valid.get_movable_list("list").push("v".into()).unwrap();
    valid.commit_then_renew();
    let valid_update = valid.export(ExportMode::updates(&doc.oplog_vv())).unwrap();

    let snap_before = DocSnapshot::capture(&doc);

    let err = doc.import_batch(&[valid_update, bad]).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert!(!doc.is_detached());
    assert!(!doc.oplog().lock().batch_importing);
    snap_before.assert_unchanged(&doc);

    doc.get_movable_list("list").mov(0, 1).unwrap();
    doc.commit_then_renew();
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
}

#[test]
fn detached_text_import_that_unlocks_invalid_movable_list_ops_rolls_back() {
    let (doc, _) = binary_update_moving_unknown_movable_list_elem();
    let text_peer = peer(2);
    text_peer
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    text_peer
        .get_text("t")
        .insert(0, "unlock", PosType::Unicode)
        .unwrap();
    text_peer.commit_then_renew();
    let text_update = text_peer
        .export(ExportMode::updates(&doc.oplog_vv()))
        .unwrap();
    let bad = binary_update_bypassing_validation(
        &text_peer,
        serde_json::json!({
            "schema_version": 1, "start_version": {}, "peers": ["2", "3"],
            "changes": [{
                "id": "0@1", "timestamp": 0, "deps": ["0@0"], "lamport": 8, "msg": null,
                "ops": [{
                    "container": "cid:root-list:MovableList", "counter": 0,
                    "content": {"type": "move", "from": 0, "to": 1, "elem_id": "L99@0"}
                }]
            }]
        }),
    );
    let snap_before = DocSnapshot::capture(&doc);
    doc.detach();
    doc.import(&bad).unwrap();
    let pending_before = doc.oplog().lock().pending_changes_len();
    assert!(pending_before > 0);
    let err = doc.import(&text_update).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert!(doc.is_detached());
    assert_eq!(doc.oplog().lock().pending_changes_len(), pending_before);
    doc.attach();
    snap_before.assert_unchanged(&doc);
}

fn pending_snapshot_fixture(shallow: bool) -> (LoroDoc, Vec<u8>, Vec<u8>, Vec<u8>) {
    let source = peer(1);
    source.get_text("text").insert_unicode(0, "base").unwrap();
    source.commit_then_renew();
    let root = source.state_frontiers();
    source
        .get_text("untouched")
        .insert_unicode(0, "lazy")
        .unwrap();
    let snapshot = source
        .export(if shallow {
            ExportMode::shallow_snapshot(&root)
        } else {
            ExportMode::Snapshot
        })
        .unwrap();
    let vv = source.oplog_vv();
    source
        .get_text("text")
        .insert_unicode(4, " pending")
        .unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();
    let all = source.export(ExportMode::all_updates()).unwrap();
    (source, snapshot, update, all)
}

#[test]
fn rejected_shallow_merge_preserves_pending_and_emits_no_events() {
    let (source, snapshot, update, _) = pending_snapshot_fixture(true);
    let target = peer(2);
    target.get_map("local").insert("key", 1).unwrap();
    target.commit_then_renew();
    let local = target.export(ExportMode::all_updates()).unwrap();
    assert!(target.import(&update).unwrap().pending.is_some());
    let before = DocSnapshot::capture(&target);
    let (events, _sub) = subscribe_event_counter(&target);

    assert_eq!(
        target.import(&snapshot).unwrap_err(),
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    );
    before.assert_unchanged(&target);
    assert_eq!(pending_len(&target), 1);
    assert_eq!(events.load(Ordering::SeqCst), 0);

    // Deliver only the history up to the snapshot. The original parked
    // update must still be there and apply as part of this import.
    let tip = LoroDoc::decode_import_blob_meta(&snapshot, false)
        .unwrap()
        .partial_end_vv;
    let missing = source
        .export(ExportMode::updates_in_range(
            VersionVector::default().get_missing_span(&tip),
        ))
        .unwrap();
    assert!(target.import(&missing).unwrap().pending.is_none());
    assert_eq!(pending_len(&target), 0);
    source.import(&local).unwrap();
    assert_converged(&target, &source);
}

#[test]
fn pending_snapshot_preserves_lazy_state() {
    use crate::HandlerTrait;
    for shallow in [false, true] {
        for batch in [false, true] {
            let (source, snapshot, update, _) = pending_snapshot_fixture(shallow);
            let target = LoroDoc::new_auto_commit();
            target.import(&update).unwrap();
            if batch {
                let empty = LoroDoc::new().export(ExportMode::all_updates()).unwrap();
                target.import_batch(&[snapshot, empty]).unwrap();
            } else {
                target.import(&snapshot).unwrap();
            }
            let idx = target.get_text("untouched").idx();
            // Replay-only shallow snapshots necessarily replay the retained tail.
            if !shallow {
                assert!(!target.app_state().lock().store.has_decoded_state(idx));
            }
            assert_eq!(pending_len(&target), 0);
            assert_eq!(target.get_deep_value(), source.get_deep_value());
        }
    }
}

fn malformed_suffix(source: &LoroDoc, all: &[u8]) -> Vec<u8> {
    let (_, mut bad) = make_json_list_update_with_four_ops(91);
    move_last_list_insert_far_out_of_bounds(&mut bad);
    bad.changes[0].deps = source.oplog_frontiers().iter().collect();
    // Resolve Lamport against this real dependency, as normal JSON import does.
    let carrier = LoroDoc::new();
    carrier.detach();
    carrier.import(all).unwrap();
    carrier
        .import_json_updates(serde_json::to_string(&bad).unwrap())
        .unwrap();
    carrier
        .export(ExportMode::updates(&source.oplog_vv()))
        .unwrap()
}

#[test]
fn fallback_bootstrap_rolls_back_to_before_the_first_attempt() {
    use crate::encoding::ImportBlobOutcome::{Failed, RolledBack};

    let (source, snapshot, pending, all) = pending_snapshot_fixture(true);
    // Fail inside the full snapshot decoder after it has installed history.
    let mut corrupt = source.export(ExportMode::Snapshot).unwrap();
    corrupt_snapshot_state_bytes(&mut corrupt);
    let inputs = [snapshot, corrupt, malformed_suffix(&source, &all)];
    let target = peer(8);
    let text = target.get_text("text");
    target.import(&pending).unwrap();
    let before = DocSnapshot::capture(&target);
    let parked = target.export_pending_updates().unwrap();
    let (events, _sub) = subscribe_event_counter(&target);

    for detailed in [false, true] {
        let err = if detailed {
            let result = target.import_batch_detailed(&inputs).unwrap();
            assert!(matches!(
                result.blobs.as_slice(),
                [RolledBack, Failed(_), RolledBack]
            ));
            assert!(result.status.success.is_empty());
            assert!(result.status.pending.is_some());
            result.rollback_error.unwrap()
        } else {
            target.import_batch(&inputs).unwrap_err()
        };
        assert!(err.to_string().contains("list diff"), "{err:?}");
        before.assert_unchanged(&target);
        assert!(!target.is_detached());
        assert!(!target.oplog().lock().has_import_rollback());
        assert_eq!(target.export_pending_updates().unwrap(), parked);
        assert_eq!(events.load(Ordering::SeqCst), 0);
    }

    // Without the bad suffix the fallback unlocks the original parked change.
    let result = target.import_batch_detailed(&inputs[..2]).unwrap();
    assert!(result.rollback_error.is_none());
    assert!(result.status.pending.is_none());
    assert!(target.is_shallow());
    assert_converged(&target, &source);
    assert_eq!(text.to_string(), "base pending");
}

#[test]
fn pending_snapshot_failure_restores_pending_handles_and_events() {
    for shallow in [false, true] {
        for batch in [false, true] {
            let (source, snapshot, update, all) = pending_snapshot_fixture(shallow);
            let target = LoroDoc::new_auto_commit();
            let text = target.get_text("text");
            target.import(&update).unwrap();
            let before = target.get_deep_value();
            let pending_before = target.export_pending_updates().unwrap();
            let (events, _sub) = subscribe_event_counter(&target);
            // A suffix failure exercises the batch-wide checkpoint, after pending
            // was successfully unlocked by the snapshot. Standalone fails its apply.
            let result = if batch {
                let suffix = malformed_suffix(&source, &all);
                target.import_batch(&[snapshot.clone(), suffix])
            } else {
                fail_next_import_state_apply_for_test();
                target.import(&snapshot)
            };
            assert!(result.is_err(), "shallow={shallow}, batch={batch}");
            assert!(!target.is_detached());
            assert!(
                target.oplog_vv().is_empty(),
                "shallow={shallow}, batch={batch}"
            );
            assert!(target.state_frontiers().is_empty());
            assert_eq!(target.get_deep_value(), before);
            assert_eq!(target.export_pending_updates().unwrap(), pending_before);
            assert_eq!(
                events.load(Ordering::SeqCst),
                0,
                "shallow={shallow}, batch={batch}"
            );
            assert!(target.drop_pending_events().is_empty());
            target.import(&snapshot).unwrap();
            assert_eq!(pending_len(&target), 0);
            assert_eq!(text.to_string(), source.get_text("text").to_string());
            assert_eq!(target.state_frontiers(), target.oplog_frontiers());
            // Retry from the restored pending against full updates also stays usable.
            let replay = LoroDoc::new();
            replay.import(&all).unwrap();
            assert_eq!(target.get_deep_value(), replay.get_deep_value());
        }
    }
}

#[test]
fn pending_snapshot_decode_failure_keeps_parked_changes() {
    for shallow in [false, true] {
        let (source, mut snapshot, update, all) = pending_snapshot_fixture(shallow);
        corrupt_snapshot_state_bytes(&mut snapshot);
        let target = LoroDoc::new();
        target.import(&update).unwrap();
        let before = target.get_deep_value();
        assert!(target.import(&snapshot).is_err());
        assert_eq!(pending_len(&target), 1);
        assert_eq!(target.get_deep_value(), before);
        target.import(&all).unwrap();
        assert_eq!(target.get_deep_value(), source.get_deep_value());
    }
}

#[test]
fn pending_snapshot_rejects_pruned_dependency_without_losing_pending() {
    let source = peer(1);
    source.get_map("map").insert("seed", 0).unwrap();
    source.commit_then_renew();
    let old = source.fork();
    old.set_peer_id(2).unwrap();
    let vv = source.oplog_vv();
    old.get_map("map").insert("concurrent", 1).unwrap();
    let update = old.export(ExportMode::updates(&vv)).unwrap();
    source.get_map("map").insert("newer", 2).unwrap();
    source.commit_then_renew();
    let snapshot = source
        .export(ExportMode::shallow_snapshot(&source.state_frontiers()))
        .unwrap();
    for batch in [false, true] {
        let target = LoroDoc::new();
        target.import(&update).unwrap();
        let before = target.get_deep_value();
        let result = if batch {
            let empty = LoroDoc::new().export(ExportMode::all_updates()).unwrap();
            target.import_batch(&[snapshot.clone(), empty])
        } else {
            target.import(&snapshot)
        };
        assert!(result.is_err());
        assert!(!target.is_detached());
        assert!(target.oplog_vv().is_empty());
        assert_eq!(pending_len(&target), 1);
        assert_eq!(target.get_deep_value(), before);
        // A full-history retry resolves it; nothing was silently discarded.
        target
            .import(&source.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        source.import(&update).unwrap();
        assert_eq!(target.get_deep_value(), source.get_deep_value());
    }
}

#[test]
fn pending_snapshot_rejects_conflicting_known_ids_atomically() {
    let (source, _, update, _) = pending_snapshot_fixture(false);
    for batch in [false, true] {
        let target = LoroDoc::new();
        target.import(&update).unwrap();
        let before = target.get_deep_value();
        // A snapshot supplies the pending ids with different content.
        let conflict = peer(1);
        conflict
            .get_text("text")
            .insert_unicode(0, &"x".repeat(64))
            .unwrap();
        let snapshot = conflict.export(ExportMode::Snapshot).unwrap();
        let result = if batch {
            let empty = LoroDoc::new().export(ExportMode::all_updates()).unwrap();
            target.import_batch(&[snapshot, empty])
        } else {
            target.import(&snapshot)
        };
        assert!(
            matches!(result, Err(LoroError::UsedOpID { .. })),
            "{result:?}"
        );
        assert_eq!(pending_len(&target), 1);
        assert_eq!(target.get_deep_value(), before);
        assert!(target.oplog_vv().is_empty());
        target
            .import(&source.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(target.get_deep_value(), source.get_deep_value());
    }
}

#[test]
fn pending_snapshot_preserves_first_claimant_of_lossy_duplicates() {
    let source = peer(1);
    source.get_map("map").insert("seed", 0).unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let vv = source.oplog_vv();
    source
        .get_map("map")
        .insert("number", f64::INFINITY)
        .unwrap();
    let update = source.export(ExportMode::updates(&vv)).unwrap();
    let json = source
        .export_json_updates(&vv, &source.oplog_vv(), false)
        .unwrap();
    for batch in [false, true] {
        let target = LoroDoc::new();
        // JSON turns infinity into null. The first parked claimant stays null,
        // even after a binary overlap is accepted with JSON-lossy comparison.
        target
            .import_json_updates(serde_json::to_string(&json).unwrap())
            .unwrap();
        target
            .import_with_history_mode(&update, Default::default(), true)
            .unwrap();
        if batch {
            let empty = LoroDoc::new().export(ExportMode::all_updates()).unwrap();
            target.import_batch(&[snapshot.clone(), empty]).unwrap();
        } else {
            target.import(&snapshot).unwrap();
        }
        assert_eq!(pending_len(&target), 0);
        assert_eq!(
            target.get_map("map").get("number").unwrap(),
            crate::LoroValue::Null
        );
    }
}

/// Everything a rejected import must leave unchanged.
#[derive(Debug, PartialEq)]
struct DocShape {
    value: loro_common::LoroValue,
    oplog_vv: VersionVector,
    oplog_frontiers: Frontiers,
    state_frontiers: Frontiers,
    pending: usize,
    import_scope_open: bool,
}

fn doc_shape(doc: &LoroDoc) -> DocShape {
    DocShape {
        value: doc.get_deep_value(),
        oplog_vv: doc.oplog_vv(),
        oplog_frontiers: doc.oplog_frontiers(),
        state_frontiers: doc.state_frontiers(),
        pending: pending_len(doc),
        import_scope_open: doc.oplog().lock().has_import_rollback(),
    }
}

/// A document with history, an update that creates containers on top of it, and
/// a snapshot of the larger version.
fn budget_rollback_fixture() -> (LoroDoc, Vec<u8>, Vec<u8>) {
    let source = peer(1);
    source.get_text("text").insert_unicode(0, "base").unwrap();
    source.commit_then_renew();
    let target = peer(2);
    target
        .import(&source.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let vv = source.oplog_vv();
    let list = source.get_list("list");
    for i in 0..200 {
        list.insert(i, format!("{i:04}").repeat(64)).unwrap();
    }
    source
        .get_map("map")
        .insert_container("child", crate::MapHandler::new_detached())
        .unwrap()
        .insert("k", "v")
        .unwrap();
    source.get_text("text").insert_unicode(4, " more").unwrap();
    source.commit_then_renew();
    let update = source.export(ExportMode::updates(&vv)).unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    (target, update, snapshot)
}

fn assert_usable_after_rejection(doc: &LoroDoc, update: &[u8]) {
    doc.get_text("text").insert_unicode(0, "x").unwrap();
    doc.commit_then_renew();
    let _ = doc.export(ExportMode::Snapshot).unwrap();
    doc.set_memory_budget(crate::MemoryBudget::default());
    doc.import(update).unwrap();
    assert!(doc.get_text("text").to_string().contains("more"));
    let frontiers = doc.oplog_frontiers();
    doc.checkout(&Frontiers::from_id(crate::ID::new(1, 0)))
        .unwrap();
    doc.checkout(&frontiers).unwrap();
    doc.attach();
}

/// Rejected by the hard quota: state, history, pending changes, events and the
/// import scope are all as before, and the document stays usable.
#[test]
fn quota_rejected_update_and_snapshot_imports_restore_state_and_history() {
    for use_snapshot in [false, true] {
        let (doc, update, snapshot) = budget_rollback_fixture();
        let (events, sub) = subscribe_event_counter(&doc);
        sub.detach();
        let before = doc_shape(&doc);
        doc.set_memory_budget(crate::MemoryBudget {
            max_doc_bytes: Some(doc.memory_stats().total_bytes + 1024),
            ..Default::default()
        });
        let input = if use_snapshot { &snapshot } else { &update };
        let err = doc.import(input).unwrap_err();
        assert!(err.memory_limit_info().is_some(), "{use_snapshot}: {err}");
        assert_eq!(doc_shape(&doc), before, "snapshot input: {use_snapshot}");
        assert_eq!(events.load(Ordering::SeqCst), 0);
        assert_usable_after_rejection(&doc, &update);
    }
}

/// The same for a batch, which reattaches with a checkout before the check.
#[test]
fn quota_rejected_batches_leave_state_and_history_together() {
    let (doc, update, _) = budget_rollback_fixture();
    let before = doc_shape(&doc);
    doc.set_memory_budget(crate::MemoryBudget {
        max_doc_bytes: Some(doc.memory_stats().total_bytes + 1024),
        ..Default::default()
    });
    let res = doc.import_batch(std::slice::from_ref(&update));
    assert!(res.is_err());
    assert_eq!(doc_shape(&doc), before);
    assert!(!doc.is_detached());
    assert_usable_after_rejection(&doc, &update);
}

#[test]
fn postcard_container_id_rejects_invalid_root_names() {
    for bad_name in ["", "a/b", "a\0b"] {
        let bad = loro_common::ContainerID::Root {
            name: bad_name.into(),
            container_type: crate::ContainerType::Map,
        };
        let bytes = postcard::to_allocvec(&bad).unwrap();
        assert!(
            postcard::from_bytes::<loro_common::ContainerID>(&bytes).is_err(),
            "postcard deserialization should reject {bad_name:?}"
        );
    }
}

#[test]
fn dropping_doc_with_poisoned_lock_does_not_panic_or_abort() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    // Normal drop after lock poisoning.
    let doc = LoroDoc::new();
    doc.get_map("m").insert("k", "v").unwrap(); // uncommitted pending edit
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = doc.oplog().lock();
        panic!("poison oplog lock");
    }));
    drop(doc);

    // Drop during unwinding (would SIGABRT if Drop panicked on the poisoned lock).
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let doc = LoroDoc::new();
        doc.get_map("m").insert("k", "v").unwrap(); // uncommitted pending edit
        let _guard = doc.oplog().lock();
        panic!("panic while holding oplog lock and owning doc");
    }));
    assert!(unwound.is_err());
}

#[test]
fn failed_snapshot_import_does_not_pin_rolled_back_kv_store() {
    use crate::handler::{HandlerTrait, MapHandler};
    use crate::tests::blob_utils::{assemble_snapshot_blob, snapshot_sections};

    let src = peer(1);
    let map = src.get_map("m");
    let child = map
        .insert_container("child", MapHandler::new_detached())
        .unwrap();
    child.insert("k", "v").unwrap();
    src.commit_then_renew();

    // Corrupt oplog section while keeping state section valid so `state.store.decode`
    // installs `parent_resolver` and a later step triggers `reset_to_empty_for_failed_snapshot_import`.
    let mut sections = snapshot_sections(&src);
    let mut bad_oplog = sections.oplog_bytes.to_vec();
    if let Some(last) = bad_oplog.last_mut() {
        *last ^= 0xff;
    }
    sections.oplog_bytes = bad_oplog.into();
    let bad_blob = assemble_snapshot_blob(&sections);

    let dst = LoroDoc::new_auto_commit();
    assert!(dst.import(&bad_blob).is_err());

    // `parent_resolver` holds only a `WeakKvWrapper` to the store's KV; resetting `store`
    // on rollback drops the discarded KV store, so registering `child` afterwards cannot
    // recover its parent link from the rolled-back snapshot KV.
    let child_idx = dst.arena.register_container(&child.id());
    assert_eq!(dst.arena.get_parent(child_idx), None);
    assert!(dst.app_state().lock().is_deleted(child_idx));
}
