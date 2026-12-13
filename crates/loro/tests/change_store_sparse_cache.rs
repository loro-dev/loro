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

/// Reproduces the original #1382 scenario: importing a FastSnapshot onto a non-empty
/// doc whose blocks were persisted at different ChangeStore boundaries.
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

    // Subsequent local commit, snapshot export, and reload remain intact.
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

/// Reproduces #1382 comment 1 (local commit): open from snapshot, read an early
/// change of peer 1, then commit locally as peer 1.
#[test]
fn commit_after_reading_early_change_from_snapshot() {
    let (_, peer_b, _) = build_alternating_history(3, 400);
    let snapshot = peer_b.export(ExportMode::Snapshot).unwrap();

    let doc = LoroDoc::from_snapshot(&snapshot).unwrap();
    assert!(doc.get_change(ID::new(1, 10)).is_some());

    doc.set_peer_id(1).unwrap();
    doc.get_text("t").insert(0, "x").unwrap();
    doc.commit();

    // Verify early, cold-middle, and newly committed changes survive export and reopen.
    let end = doc.oplog_vv().get(&1).copied().unwrap();
    let exported = doc.export(ExportMode::Snapshot).unwrap();
    let reopened = LoroDoc::from_snapshot(&exported).unwrap();
    assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
    assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
    assert!(reopened.get_change(ID::new(1, 10)).is_some());
    assert!(reopened.get_change(ID::new(1, end / 2)).is_some());
    assert!(reopened.get_change(ID::new(1, end - 1)).is_some());
}

/// Reproduces #1382 comment 1 (incremental import): open from snapshot, read an early
/// change of peer 1, then import missing updates containing new changes from peer 1.
#[test]
fn import_missing_updates_after_reading_early_change_from_snapshot() {
    let (_, peer_b, _) = build_alternating_history(3, 400);
    let snapshot = peer_b.export(ExportMode::Snapshot).unwrap();
    let doc = LoroDoc::from_snapshot(&snapshot).unwrap();

    let (_a2, peer_b2, _) = build_alternating_history(6, 400);
    let missing = peer_b2
        .export(ExportMode::updates(&doc.oplog_vv()))
        .unwrap();

    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.import(&missing).unwrap();

    assert_eq!(doc.get_deep_value(), peer_b2.get_deep_value());
    assert_eq!(doc.oplog_vv(), peer_b2.oplog_vv());

    let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), peer_b2.get_deep_value());
    assert_eq!(reopened.oplog_vv(), peer_b2.oplog_vv());
}

/// Reproduces #1382 comment 2: fork a doc with multi-block history, read an early
/// change on the fork, then either import updates from the source or commit as peer 1.
#[test]
fn fork_read_early_change_then_import_and_commit() {
    let (a, _b, _) = build_alternating_history(60, 50);

    let fork_for_import = a.fork();
    let before = fork_for_import.oplog_vv();
    a.get_text("t").insert(0, "x").unwrap();
    a.commit();
    let update = a.export(ExportMode::updates(&before)).unwrap();

    assert!(fork_for_import.get_change(ID::new(1, 10)).is_some());
    fork_for_import.import(&update).unwrap();
    assert_eq!(fork_for_import.get_deep_value(), a.get_deep_value());
    assert_eq!(fork_for_import.oplog_vv(), a.oplog_vv());

    let fork_for_commit = a.fork();
    fork_for_commit.set_peer_id(1).unwrap();
    assert!(fork_for_commit.get_change(ID::new(1, 10)).is_some());
    fork_for_commit.get_text("t").insert(0, "y").unwrap();
    fork_for_commit.commit();

    let reopened =
        LoroDoc::from_snapshot(&fork_for_commit.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), fork_for_commit.get_deep_value());
    assert_eq!(reopened.oplog_vv(), fork_for_commit.oplog_vv());
}

/// Exercises `split_change_then_insert` when an older block of the peer is cached in
/// `mem_parsed_kv` while newer cold blocks remain in `external_kv`.
#[test]
fn large_split_change_after_early_cached_block() {
    let (_, peer_b, _) = build_alternating_history(3, 400);
    let snapshot = peer_b.export(ExportMode::Snapshot).unwrap();

    let doc = LoroDoc::from_snapshot(&snapshot).unwrap();
    doc.set_peer_id(1).unwrap();
    assert!(doc.get_change(ID::new(1, 10)).is_some());

    // Exceeds MAX_BLOCK_SIZE (4 KiB) in one commit so `split_change_then_insert` runs.
    let big_payload = "abcdef0123456789".repeat(600);
    doc.get_text("t").insert(0, &big_payload).unwrap();
    doc.commit();

    // Follow with another small commit and verify full snapshot round-trip.
    doc.get_text("t").insert(0, "tail").unwrap();
    doc.commit();

    let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
    assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
    let end = reopened.oplog_vv().get(&1).copied().unwrap();
    assert!(reopened.get_change(ID::new(1, end / 2)).is_some());
    assert!(reopened.get_change(ID::new(1, end - 1)).is_some());
}

/// Shallow snapshots keep `start_vv[peer] > 0` while `external_vv[peer]` holds the full
/// persisted frontier. Reading an early retained change and writing as that peer must succeed.
#[test]
fn shallow_snapshot_read_early_block_then_commit_and_import() {
    let (a, b, _) = build_alternating_history(6, 400);
    // Keep roughly the second half of history in the shallow snapshot.
    let (_, mid_source, _) = build_alternating_history(3, 400);
    let shallow_frontiers = mid_source.oplog_frontiers();
    let shallow_bytes = a
        .export(ExportMode::shallow_snapshot(&shallow_frontiers))
        .unwrap();

    let shallow_doc = LoroDoc::from_snapshot(&shallow_bytes).unwrap();
    let start_c1 = shallow_doc.shallow_since_vv().get(&1).copied().unwrap();
    assert!(start_c1 > 0);
    assert!(shallow_doc.get_change(ID::new(1, start_c1)).is_some());

    // Local commit as peer 1 after caching the earliest retained block.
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

    // Incremental import of new peer 1 changes on another shallow copy after caching early block.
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
    let (_, b, _) = build_alternating_history(3, 400);
    let snapshot = b.export(ExportMode::Snapshot).unwrap();
    let doc = LoroDoc::from_snapshot(&snapshot).unwrap();
    doc.set_peer_id(1).unwrap();

    // Commit, reclaim flushed/parsed cache, read early block, then commit again.
    doc.get_text("t").insert(0, "first;").unwrap();
    doc.commit();
    doc.compact_change_store();
    let _ = doc.reclaim_memory();
    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.get_text("t").insert(0, "second;").unwrap();
    doc.commit();

    // Build a valid update from peer 1 in a fresh clone, then fail `import_batch` after it.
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

    // Committing after the rolled-back batch still works and snapshots cleanly.
    assert!(doc.get_change(ID::new(1, 10)).is_some());
    doc.get_text("t").insert(0, "third;").unwrap();
    doc.commit();

    let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
    assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
}
