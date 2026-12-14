use loro::{ExportMode, LoroDoc, ID};

fn build_alternating_history(
    rounds: usize,
    inserts_per_round: usize,
) -> (LoroDoc, LoroDoc, Vec<Vec<u8>>) {
    let peer_a = LoroDoc::new();
    peer_a.set_peer_id(1).unwrap();
    let peer_b = LoroDoc::new();
    peer_b.set_peer_id(2).unwrap();

    let mut updates = Vec::with_capacity(rounds * 2);
    for round in 0..rounds {
        for (writer, other, tag) in [(&peer_a, &peer_b, "a"), (&peer_b, &peer_a, "b")] {
            let from = writer.oplog_vv();
            let text = writer.get_text("t");
            for i in 0..inserts_per_round {
                text.insert(text.len_unicode(), &format!("{tag}{round}_{i};"))
                    .unwrap();
            }
            writer.commit();
            let update = writer.export(ExportMode::updates(&from)).unwrap();
            other.import(&update).unwrap();
            updates.push(update);
        }
    }

    (peer_a, peer_b, updates)
}

fn round_trip_snapshot_at(
    updates: &[Vec<u8>],
    count: usize,
    reexport_indices: &[usize],
) -> LoroDoc {
    let mut doc = LoroDoc::new();
    for (i, update) in updates.iter().take(count).enumerate() {
        doc.import(update).unwrap();
        if reexport_indices.contains(&i) {
            doc = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
        }
    }
    doc
}

/// Reproduces #1382: importing a FastSnapshot onto a non-empty doc whose blocks
/// were persisted at different ChangeStore boundaries, followed by local commit.
#[test]
fn import_fast_snapshot_onto_non_empty_doc_with_differing_block_boundaries() {
    let (_, _, updates) = build_alternating_history(6, 50);
    let r1 = round_trip_snapshot_at(&updates, 6, &[0, 3, 5]);
    let r2 = round_trip_snapshot_at(&updates, updates.len(), &[1, 4, 8, 11]);
    let r1_snap = r1.export(ExportMode::Snapshot).unwrap();
    let r2_snap = r2.export(ExportMode::Snapshot).unwrap();

    let target = LoroDoc::from_snapshot(&r1_snap).unwrap();
    target.import(&r2_snap).unwrap();
    assert_eq!(target.get_deep_value(), r2.get_deep_value());
    assert_eq!(target.oplog_vv(), r2.oplog_vv());

    target.set_peer_id(1).unwrap();
    target.get_text("t").insert(0, "after_merge;").unwrap();
    target.commit();

    let reopened = LoroDoc::from_snapshot(&target.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), target.get_deep_value());
    assert_eq!(reopened.oplog_vv(), target.oplog_vv());
    assert_eq!(
        reopened.get_change(ID::new(1, 0)).unwrap().id,
        ID::new(1, 0)
    );
    let peer1_end = reopened.oplog_vv().get(&1).copied().unwrap();
    assert_eq!(
        reopened
            .get_change(ID::new(1, peer1_end - 1))
            .unwrap()
            .id
            .peer,
        1
    );
}

/// End-to-end sparse-cache regression (#1382/#1409): caching an early block while
/// middle blocks stay cold in `external_kv` must survive local commits (including
/// >4 KiB split changes), incremental imports, and forks.
#[test]
fn sparse_cache_survives_early_read_then_commit_import_fork_and_split() {
    let (a_full, peer_b_full, _) = build_alternating_history(6, 250);
    let (_, peer_b_mid, _) = build_alternating_history(3, 250);
    let mid_snapshot = peer_b_mid.export(ExportMode::Snapshot).unwrap();

    // 1. Snapshot -> early read -> local commit + >4 KiB split commit -> reopen.
    let doc = LoroDoc::from_snapshot(&mid_snapshot).unwrap();
    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.set_peer_id(1).unwrap();
    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();
    doc.get_text("t")
        .insert(0, &"abcdef0123456789".repeat(400))
        .unwrap();
    doc.commit();
    doc.get_text("t").insert(0, "tail").unwrap();
    doc.commit();
    let end = doc.oplog_vv().get(&1).copied().unwrap();
    let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
    assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
    assert!(reopened.get_change(ID::new(1, 10)).is_some());
    assert!(reopened.get_change(ID::new(1, end / 2)).is_some());
    assert!(reopened.get_change(ID::new(1, end - 1)).is_some());

    // 2. Snapshot -> early read -> incremental import of missing updates -> reopen.
    let doc_import = LoroDoc::from_snapshot(&mid_snapshot).unwrap();
    let missing = peer_b_full
        .export(ExportMode::updates(&doc_import.oplog_vv()))
        .unwrap();
    assert!(doc_import.get_change(ID::new(1, 10)).is_some());
    doc_import.import(&missing).unwrap();
    assert_eq!(doc_import.get_deep_value(), peer_b_full.get_deep_value());
    assert_eq!(doc_import.oplog_vv(), peer_b_full.oplog_vv());

    // 3. Fork -> early read -> remote import and local commit as peer 1.
    let fork_import = a_full.fork();
    let before = fork_import.oplog_vv();
    a_full.get_text("t").insert(0, "x").unwrap();
    a_full.commit();
    let update = a_full.export(ExportMode::updates(&before)).unwrap();
    assert!(fork_import.get_change(ID::new(1, 10)).is_some());
    fork_import.import(&update).unwrap();
    assert_eq!(fork_import.get_deep_value(), a_full.get_deep_value());

    let fork_commit = a_full.fork();
    fork_commit.set_peer_id(1).unwrap();
    assert!(fork_commit.get_change(ID::new(1, 10)).is_some());
    fork_commit.get_text("t").insert(0, "y").unwrap();
    fork_commit.commit();
    let reopened =
        LoroDoc::from_snapshot(&fork_commit.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), fork_commit.get_deep_value());
    assert_eq!(reopened.oplog_vv(), fork_commit.oplog_vv());
}

/// Shallow snapshots keep `start_vv[peer] > 0` while `external_vv[peer]` holds the full
/// persisted frontier. Reading an early retained change and writing as that peer must succeed.
#[test]
fn shallow_snapshot_read_early_block_then_commit_and_import() {
    let (a, b, _) = build_alternating_history(6, 250);
    let (_, mid_source, _) = build_alternating_history(3, 250);
    let shallow_bytes = a
        .export(ExportMode::shallow_snapshot(&mid_source.oplog_frontiers()))
        .unwrap();

    let shallow_doc = LoroDoc::from_snapshot(&shallow_bytes).unwrap();
    let start_c1 = shallow_doc.shallow_since_vv().get(&1).copied().unwrap();
    assert!(start_c1 > 0);
    assert!(shallow_doc.get_change(ID::new(1, start_c1)).is_some());

    shallow_doc.set_peer_id(1).unwrap();
    shallow_doc
        .get_text("t")
        .insert(0, "shallow_local;")
        .unwrap();
    shallow_doc.commit();
    let reopened_local =
        LoroDoc::from_snapshot(&shallow_doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(
        reopened_local.get_deep_value(),
        shallow_doc.get_deep_value()
    );
    assert_eq!(reopened_local.oplog_vv(), shallow_doc.oplog_vv());

    let shallow_import = LoroDoc::from_snapshot(&shallow_bytes).unwrap();
    let before = shallow_import.oplog_vv();
    b.set_peer_id(1).unwrap();
    b.get_text("t").insert(0, "shallow_remote;").unwrap();
    b.commit();
    let delta = b.export(ExportMode::updates(&before)).unwrap();

    assert!(shallow_import.get_change(ID::new(1, start_c1)).is_some());
    shallow_import.import(&delta).unwrap();
    assert_eq!(shallow_import.get_deep_value(), b.get_deep_value());
    assert_eq!(shallow_import.oplog_vv(), b.oplog_vv());
}

/// Tests memory reclamation followed by early read, subsequent commit, and failed batch rollback.
#[test]
fn reclaim_memory_and_failed_import_rollback_with_sparse_cache() {
    let (_, b, _) = build_alternating_history(3, 250);
    let snapshot = b.export(ExportMode::Snapshot).unwrap();
    let doc = LoroDoc::from_snapshot(&snapshot).unwrap();
    doc.set_peer_id(1).unwrap();

    doc.get_text("t").insert(0, "first;").unwrap();
    doc.commit();
    doc.compact_change_store();
    let _ = doc.reclaim_memory();
    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.get_text("t").insert(0, "second;").unwrap();
    doc.commit();

    let upstream = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    let before = upstream.oplog_vv();
    upstream.set_peer_id(1).unwrap();
    upstream.get_text("t").insert(0, "will_rollback;").unwrap();
    upstream.commit();
    let valid_update = upstream.export(ExportMode::updates(&before)).unwrap();

    let _ = doc.reclaim_memory();
    assert!(doc.get_change(ID::new(1, 10)).is_some());
    let expected_value = doc.get_deep_value();
    let expected_vv = doc.oplog_vv();

    assert!(doc
        .import_batch(&[valid_update, b"corrupt-trailing-blob".to_vec()])
        .is_err());
    assert_eq!(doc.get_deep_value(), expected_value);
    assert_eq!(doc.oplog_vv(), expected_vv);

    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.get_text("t").insert(0, "third;").unwrap();
    doc.commit();

    let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
    assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
}
