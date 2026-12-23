use std::time::Instant;

use bytes::Bytes;
use loro_common::{LoroError, TreeID, ID};

use crate::container::richtext::richtext_state::PosType;
use crate::encoding::{
    export_multi_head_shallow_snapshot_for_test, export_multi_head_state_only_snapshot_for_test,
    ExportMode,
};
use crate::handler::{MapHandler, TextHandler};
use crate::kv_store::MemKvStore;
use crate::state::container_store::FRONTIERS_KEY;
use crate::tests::blob_utils::{assemble_snapshot_blob, shallow_sections};
use crate::tests::{peer, Lcg};
use crate::utils::kv_wrapper::KvWrapper;
use crate::version::{Frontiers, VersionVector};
use crate::LoroDoc;
use crate::TreeParentId;

const START_VV_KEY: &[u8] = b"sv";
const START_FRONTIERS_KEY: &[u8] = b"sf";

fn sync(a: &LoroDoc, b: &LoroDoc) {
    let a_to_b = a.export(ExportMode::updates(&b.oplog_vv())).unwrap();
    let b_to_a = b.export(ExportMode::updates(&a.oplog_vv())).unwrap();
    b.import(&a_to_b).unwrap();
    a.import(&b_to_a).unwrap();
}

fn state_kv_from(bytes: Bytes) -> KvWrapper {
    let kv = KvWrapper::new_mem();
    kv.import(bytes).unwrap();
    kv
}

fn raw_kv_from(bytes: Bytes) -> MemKvStore {
    let mut kv = MemKvStore::new(Default::default());
    kv.import_all(bytes).unwrap();
    kv
}

fn assert_critical_in_doc(doc: &LoroDoc, root: &Frontiers, region: &VersionVector) {
    if root.is_empty() {
        return;
    }
    let root_vv = doc.frontiers_to_vv(root).expect("root must exist in doc");
    for (peer, &end) in region.iter() {
        for counter in 0..end {
            let op = ID::new(*peer, counter);
            if root_vv.get(peer).copied().unwrap_or(0) > counter {
                continue;
            }
            let op_vv = doc
                .frontiers_to_vv(&Frontiers::from_id(op))
                .expect("op must exist in doc");
            assert!(
                op_vv.includes_vv(&root_vv),
                "op {op} is concurrent with shallow root {root:?}"
            );
        }
    }
}

/// Builds the canonical example from the spec:
/// shared `seed`, concurrent `A1`/`B1` fully synced, then `A2`/`B2` both based on `{A1, B1}`.
fn build_seed_a1_b1_a2_b2() -> (LoroDoc, Frontiers, Frontiers, ID, ID, ID, ID) {
    let a = peer(1);
    let b = peer(2);

    // Shared seed
    a.get_text("text")
        .insert(0, "seed", PosType::Unicode)
        .unwrap();
    a.get_map("meta").insert("stage", "seed").unwrap();
    a.commit_then_renew();
    let seed = a.oplog_frontiers();
    sync(&a, &b);

    // Concurrent A1 / B1
    a.get_text("text")
        .insert(4, "-A1", PosType::Unicode)
        .unwrap();
    a.get_map("meta").insert("a", 1).unwrap();
    a.commit_then_renew();
    let a1 = a.oplog_frontiers().as_single().unwrap();

    b.get_text("text")
        .insert(4, "-B1", PosType::Unicode)
        .unwrap();
    b.get_map("meta").insert("b", 1).unwrap();
    b.commit_then_renew();
    let b1 = b.oplog_frontiers().as_single().unwrap();

    // Full sync -> {A1, B1}
    sync(&a, &b);
    let root = a.oplog_frontiers();
    assert_eq!(root.len(), 2);
    assert!(root.contains(&a1));
    assert!(root.contains(&b1));

    // A2 / B2 both depend on {A1, B1}
    a.get_text("text")
        .insert(0, "[A2]", PosType::Unicode)
        .unwrap();
    a.get_map("meta").insert("a", 2).unwrap();
    a.commit_then_renew();
    let a2 = a.oplog_frontiers().as_single().unwrap();

    b.get_text("text")
        .insert(0, "[B2]", PosType::Unicode)
        .unwrap();
    b.get_map("meta").insert("b", 2).unwrap();
    b.commit_then_renew();
    let b2 = b.oplog_frontiers().as_single().unwrap();

    sync(&a, &b);
    assert_eq!(a.oplog_frontiers().len(), 2);
    assert!(a.oplog_frontiers().contains(&a2));
    assert!(a.oplog_frontiers().contains(&b2));

    (a, seed, root, a1, b1, a2, b2)
}

#[test]
fn canonical_seed_a1_b1_a2_b2_preserves_multi_head_root_and_history() {
    let (full, seed, expected_root, a1, b1, a2, b2) = build_seed_a1_b1_a2_b2();
    let full_latest_value = full.get_deep_value();
    let full_root_value = full.fork_at(&expected_root).unwrap().get_deep_value();
    let full_a2_value = full
        .fork_at(&Frontiers::from_id(a2))
        .unwrap()
        .get_deep_value();
    let full_b2_value = full
        .fork_at(&Frontiers::from_id(b2))
        .unwrap()
        .get_deep_value();

    // Verify both replay-only (E sentinel) and overlay modes.
    for force_overlay in [Some(false), Some(true)] {
        let (blob, selected_root) =
            export_multi_head_shallow_snapshot_for_test(&full, &expected_root, force_overlay)
                .unwrap();
        assert_eq!(
            selected_root, expected_root,
            "multi-head helper must select {{A1, B1}} and not retreat to seed {seed:?}"
        );
        assert_eq!(selected_root.len(), 2);

        let meta = LoroDoc::decode_import_blob_meta(&blob, false).unwrap();
        assert_eq!(meta.start_frontiers, expected_root);
        assert_eq!(meta.partial_end_vv, full.oplog_vv());

        let shallow = LoroDoc::new_auto_commit();
        shallow.import(&blob).unwrap();
        assert!(shallow.is_shallow());
        assert_eq!(shallow.shallow_since_frontiers(), expected_root);
        assert_eq!(shallow.oplog_frontiers(), full.oplog_frontiers());
        assert_eq!(shallow.get_deep_value(), full_latest_value);

        // Checkout to multi-head root, intermediate retained versions, and back to latest.
        shallow.checkout(&expected_root).unwrap();
        assert_eq!(shallow.get_deep_value(), full_root_value);

        shallow.checkout(&Frontiers::from_id(a2)).unwrap();
        assert_eq!(shallow.get_deep_value(), full_a2_value);

        shallow.checkout(&Frontiers::from_id(b2)).unwrap();
        assert_eq!(shallow.get_deep_value(), full_b2_value);

        shallow.checkout_to_latest();
        assert_eq!(shallow.get_deep_value(), full_latest_value);

        // Versions strictly before the multi-head root must be rejected.
        for before in [
            Frontiers::default(),
            seed.clone(),
            Frontiers::from_id(a1),
            Frontiers::from_id(b1),
        ] {
            assert!(
                matches!(
                    shallow.checkout(&before),
                    Err(LoroError::SwitchToVersionBeforeShallowRoot)
                ),
                "checkout to {before:?} must fail with SwitchToVersionBeforeShallowRoot"
            );
        }
        assert_eq!(shallow.get_deep_value(), full_latest_value);
    }

    // Production shallow_snapshot and state_only must still emit single-head or empty root.
    let prod_shallow = full
        .export(ExportMode::shallow_snapshot(&expected_root))
        .unwrap();
    let prod_meta = LoroDoc::decode_import_blob_meta(&prod_shallow, false).unwrap();
    assert!(prod_meta.start_frontiers.len() <= 1);
    assert_eq!(prod_meta.start_frontiers, seed);

    let prod_state_only = full
        .export(ExportMode::state_only(Some(&expected_root)))
        .unwrap();
    let prod_state_meta = LoroDoc::decode_import_blob_meta(&prod_state_only, false).unwrap();
    assert!(prod_state_meta.start_frontiers.len() <= 1);
    assert_eq!(prod_state_meta.start_frontiers, seed);
}

#[test]
fn multi_head_distinct_deps_per_head_and_three_heads() {
    // Peer 1, 2, 3 each have their own distinct pre-root chains, then sync at a
    // 3-head critical version {h1, h2, h3}, followed by post-root edits.
    let p1 = peer(1);
    let p2 = peer(2);
    let p3 = peer(3);

    p1.get_map("m").insert("p1_0", "x").unwrap();
    p1.commit_then_renew();
    p1.get_map("m").insert("p1_1", "y").unwrap();
    p1.commit_then_renew();

    p2.get_list("l").push(10).unwrap();
    p2.commit_then_renew();
    p2.get_list("l").push(20).unwrap();
    p2.commit_then_renew();

    // p3 sees p1's first commit only, then diverges so each head has distinct deps.
    let p1_snap = p1.export(ExportMode::all_updates()).unwrap();
    p3.import(&p1_snap).unwrap();
    p3.get_text("t")
        .insert(0, "p3_0", PosType::Unicode)
        .unwrap();
    p3.commit_then_renew();
    p3.get_text("t").insert(4, "_1", PosType::Unicode).unwrap();
    p3.commit_then_renew();

    // Also advance p1 once more so p1 and p3 are concurrent.
    p1.get_map("m").insert("p1_2", "z").unwrap();
    p1.commit_then_renew();

    sync(&p1, &p2);
    sync(&p2, &p3);
    sync(&p1, &p3);

    let root = p1.oplog_frontiers();
    assert_eq!(root.len(), 3);

    // Post-root edits depending on all 3 heads.
    p1.get_text("t")
        .insert(0, "after1-", PosType::Unicode)
        .unwrap();
    p1.commit_then_renew();
    p2.get_list("l").push(30).unwrap();
    p2.commit_then_renew();
    p3.get_map("m").insert("after3", true).unwrap();
    p3.commit_then_renew();
    sync(&p1, &p2);
    sync(&p2, &p3);
    sync(&p1, &p3);

    let (blob, selected) =
        export_multi_head_shallow_snapshot_for_test(&p1, &root, Some(false)).unwrap();
    assert_eq!(selected, root);

    let imported = LoroDoc::new_auto_commit();
    imported.import(&blob).unwrap();
    assert_eq!(imported.shallow_since_frontiers(), root);
    assert_eq!(imported.get_deep_value(), p1.get_deep_value());

    // Checkout to root and back to latest.
    let root_val = p1.fork_at(&root).unwrap().get_deep_value();
    imported.checkout(&root).unwrap();
    assert_eq!(imported.get_deep_value(), root_val);
    imported.checkout_to_latest();
    assert_eq!(imported.get_deep_value(), p1.get_deep_value());

    // Subsequent edits + bidirectional sync with full doc.
    imported.set_peer_id(99).unwrap();
    imported.get_map("m").insert("from_shallow", 42).unwrap();
    imported.commit_then_renew();
    p1.get_text("t")
        .insert(0, "from_full-", PosType::Unicode)
        .unwrap();
    p1.commit_then_renew();

    sync(&imported, &p1);
    assert_eq!(imported.get_deep_value(), p1.get_deep_value());
    assert_eq!(imported.oplog_frontiers(), p1.oplog_frontiers());
}

#[test]
fn multi_head_independent_counter_zero_heads() {
    // Two completely independent heads at counter 0 (empty deps, no shared seed).
    let a = peer(10);
    let b = peer(20);

    a.get_map("m").insert("a", 1).unwrap();
    a.commit_then_renew();
    b.get_map("m").insert("b", 2).unwrap();
    b.commit_then_renew();

    // Branch a_concurrent depends ONLY on 0@10 (never saw 0@20).
    let a_concurrent = a.fork();
    a_concurrent.set_peer_id(30).unwrap();
    a_concurrent.get_map("m").insert("stale", 99).unwrap();
    a_concurrent.commit_then_renew();
    let concurrent_update = a_concurrent
        .export(ExportMode::updates(&a.oplog_vv()))
        .unwrap();

    sync(&a, &b);
    let root = a.oplog_frontiers();
    assert_eq!(root.len(), 2);
    assert!(root.contains(&ID::new(10, 0)));
    assert!(root.contains(&ID::new(20, 0)));

    // Post-root ops depending on {0@10, 0@20}.
    a.get_map("m").insert("a2", 3).unwrap();
    a.commit_then_renew();
    b.get_map("m").insert("b2", 4).unwrap();
    b.commit_then_renew();
    sync(&a, &b);

    for force_overlay in [Some(false), Some(true)] {
        let (blob, selected) =
            export_multi_head_shallow_snapshot_for_test(&a, &root, force_overlay).unwrap();
        assert_eq!(selected, root);

        let shallow = LoroDoc::new_auto_commit();
        shallow.import(&blob).unwrap();
        assert!(shallow.is_shallow());
        assert_eq!(shallow.shallow_since_frontiers(), root);
        assert_eq!(shallow.get_deep_value(), a.get_deep_value());

        // Checkout to root and back to latest.
        let expected_root_val = a.fork_at(&root).unwrap().get_deep_value();
        shallow.checkout(&root).unwrap();
        assert_eq!(shallow.get_deep_value(), expected_root_val);
        shallow.checkout_to_latest();
        assert_eq!(shallow.get_deep_value(), a.get_deep_value());

        // Reject checkout to empty or single head.
        assert!(matches!(
            shallow.checkout(&Frontiers::default()),
            Err(LoroError::SwitchToVersionBeforeShallowRoot)
        ));
        assert!(matches!(
            shallow.checkout(&Frontiers::from_id(ID::new(10, 0))),
            Err(LoroError::SwitchToVersionBeforeShallowRoot)
        ));

        // Reject update concurrent with one of the counter-0 heads!
        assert!(matches!(
            shallow.import(&concurrent_update),
            Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
        ));
        assert_eq!(shallow.get_deep_value(), a.get_deep_value());
    }
}

#[test]
fn multi_head_state_only_import_and_subsequent_edits() {
    let (full, _seed, root, _a1, _b1, _a2, _b2) = build_seed_a1_b1_a2_b2();
    let (blob, selected) = export_multi_head_state_only_snapshot_for_test(&full, &root).unwrap();
    assert_eq!(selected, root);

    let shallow = LoroDoc::new_auto_commit();
    shallow.import(&blob).unwrap();
    assert!(shallow.is_shallow());
    assert_eq!(shallow.shallow_since_frontiers(), root);
    assert_eq!(shallow.oplog_frontiers(), root);
    assert_eq!(
        shallow.get_deep_value(),
        full.fork_at(&root).unwrap().get_deep_value()
    );

    // Sync the post-root updates (A2, B2) from full into shallow.
    let post_root_updates = full
        .export(ExportMode::updates(&shallow.oplog_vv()))
        .unwrap();
    shallow.import(&post_root_updates).unwrap();
    assert_eq!(shallow.get_deep_value(), full.get_deep_value());
    assert_eq!(shallow.oplog_frontiers(), full.oplog_frontiers());
}

#[test]
fn multi_head_rejects_concurrent_update_direct_and_pending() {
    let a = peer(1);
    let b = peer(2);

    a.get_text("t").insert(0, "seed", PosType::Unicode).unwrap();
    a.commit_then_renew();
    sync(&a, &b);

    a.get_text("t").insert(4, "A", PosType::Unicode).unwrap();
    a.commit_then_renew();
    let a1 = a.oplog_frontiers().as_single().unwrap();

    // Peer 3 branches off ONLY A1 (concurrent with B1).
    let c = a.fork();
    c.set_peer_id(3).unwrap();
    c.get_text("t").insert(0, "C0", PosType::Unicode).unwrap();
    c.commit_then_renew();
    let c0_update = c.export(ExportMode::updates(&a.oplog_vv())).unwrap();

    // Peer 3 writes a second op C1 depending on C0 (will be parked if C0 is missing).
    let c_before_c1 = c.oplog_vv();
    c.get_text("t").insert(0, "C1", PosType::Unicode).unwrap();
    c.commit_then_renew();
    let c1_update = c.export(ExportMode::updates(&c_before_c1)).unwrap();

    // B1 concurrent with A1, then sync to {A1, B1} and add A2.
    b.get_text("t").insert(4, "B", PosType::Unicode).unwrap();
    b.commit_then_renew();
    sync(&a, &b);
    let root = a.oplog_frontiers();
    assert_eq!(root.len(), 2);
    assert!(root.contains(&a1));

    a.get_text("t").insert(0, "A2", PosType::Unicode).unwrap();
    a.commit_then_renew();

    let (blob, selected) =
        export_multi_head_shallow_snapshot_for_test(&a, &root, Some(false)).unwrap();
    assert_eq!(selected, root);

    // 1. Direct import of C0 (depends only on A1, misses B1) must be rejected.
    let shallow = LoroDoc::new_auto_commit();
    shallow.import(&blob).unwrap();
    let before_val = shallow.get_deep_value();
    let before_vv = shallow.oplog_vv();
    assert!(matches!(
        shallow.import(&c0_update),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));
    assert_eq!(shallow.get_deep_value(), before_val);
    assert_eq!(shallow.oplog_vv(), before_vv);

    // 2. Pending replay: park C0 before importing the multi-head shallow snapshot;
    //    snapshot import must fail atomically and preserve the pre-import pending state.
    let doc_with_pending = LoroDoc::new_auto_commit();
    doc_with_pending.import(&c0_update).unwrap();
    assert_eq!(doc_with_pending.oplog_vv(), VersionVector::default());
    assert!(matches!(
        doc_with_pending.import(&blob),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));
    assert!(!doc_with_pending.is_shallow());
    assert_eq!(doc_with_pending.oplog_vv(), VersionVector::default());

    // 3. Park C1 on top of the shallow doc, then attempt to import C0: C0 is rejected.
    let shallow2 = LoroDoc::new_auto_commit();
    shallow2.import(&blob).unwrap();
    shallow2.import(&c1_update).unwrap();
    assert!(matches!(
        shallow2.import(&c0_update),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));
    assert_eq!(shallow2.get_deep_value(), before_val);
}

#[test]
fn multi_head_import_into_non_empty_doc() {
    let (full, _seed, root, _a1, _b1, _a2, _b2) = build_seed_a1_b1_a2_b2();
    let (blob, selected) =
        export_multi_head_shallow_snapshot_for_test(&full, &root, Some(false)).unwrap();
    assert_eq!(selected, root);

    // Receiver that only has an unrelated peer (missing start_vv) must reject.
    let unrelated = peer(77);
    unrelated.get_map("other").insert("k", 1).unwrap();
    unrelated.commit_then_renew();
    let before = unrelated.get_deep_value();
    assert!(matches!(
        unrelated.import(&blob),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));
    assert_eq!(unrelated.get_deep_value(), before);

    // Receiver that already has the seed (covers start_vv) must merge cleanly!
    let seed_only = full.fork_at(&Frontiers::from_id(ID::new(1, 0))).unwrap();
    // Make sure seed_only has the full seed (all ops in start_vv).
    let meta = LoroDoc::decode_import_blob_meta(&blob, false).unwrap();
    let prefix_updates = full
        .export(ExportMode::updates_till(&meta.partial_start_vv))
        .unwrap();
    seed_only.import(&prefix_updates).unwrap();
    seed_only.import(&blob).unwrap();
    assert_eq!(seed_only.get_deep_value(), full.get_deep_value());
    assert_eq!(seed_only.oplog_frontiers(), full.oplog_frontiers());
}

#[test]
fn phase1_reexport_guard_and_fork_on_imported_multi_head_shallow_doc() {
    let (full, seed, root, a1, ..) = build_seed_a1_b1_a2_b2();
    let (blob, selected) =
        export_multi_head_shallow_snapshot_for_test(&full, &root, Some(false)).unwrap();
    assert_eq!(selected, root);

    let shallow = LoroDoc::new_auto_commit();
    shallow.import(&blob).unwrap();
    assert_eq!(shallow.shallow_since_frontiers(), root);

    // All external exports when no single-head critical root exists at or above `root`
    // must return Err rather than emitting a multi-head blob or losing data.
    assert!(shallow.export(ExportMode::Snapshot).is_err());
    assert!(shallow.export(ExportMode::shallow_snapshot(&root)).is_err());
    assert!(shallow
        .export(ExportMode::shallow_snapshot(&shallow.oplog_frontiers()))
        .is_err());
    assert!(shallow.export(ExportMode::state_only(Some(&root))).is_err());
    assert!(shallow.export(ExportMode::state_only(None)).is_err());

    // In-process `fork()` works and preserves the multi-head shallow root and state.
    let forked = shallow.fork();
    assert!(forked.is_shallow());
    assert_eq!(forked.shallow_since_frontiers(), root);
    assert_eq!(forked.get_deep_value(), shallow.get_deep_value());
    // The forked doc still enforces the Phase 1 export guard!
    assert!(forked.export(ExportMode::Snapshot).is_err());

    // Once a single-head critical version exists above the multi-head root,
    // shallow_snapshot and state_only at that single-head version succeed with a
    // single-head root compatible with older clients!
    shallow.set_peer_id(50).unwrap();
    shallow
        .get_map("meta")
        .insert("merge", "single_head")
        .unwrap();
    shallow.commit_then_renew();
    let single_head = shallow.oplog_frontiers();
    assert_eq!(single_head.len(), 1);

    // A retained root head is redundant beside its descendant. One head
    // alone is incomplete, and a trimmed or unknown id still invalidates
    // the request even beside a valid descendant.
    let latest = single_head.as_single().unwrap();
    for invalid in [
        Frontiers::from_id(a1),
        Frontiers::from([seed.as_single().unwrap(), latest]),
        Frontiers::from([ID::new(999, 0), latest]),
    ] {
        for mode in [
            ExportMode::shallow_snapshot(&invalid),
            ExportMode::state_only(Some(&invalid)),
        ] {
            assert!(matches!(
                shallow.export(mode),
                Err(loro_common::LoroEncodeError::FrontiersNotFound(_))
            ));
        }
    }
    let redundant = Frontiers::from([a1, latest]);
    for mode in [
        ExportMode::shallow_snapshot(&redundant),
        ExportMode::state_only(Some(&redundant)),
    ] {
        let restored = LoroDoc::new_auto_commit();
        restored.import(&shallow.export(mode).unwrap()).unwrap();
        assert_eq!(restored.shallow_since_frontiers(), single_head);
        assert_eq!(restored.oplog_frontiers(), single_head);
        assert_eq!(restored.get_deep_value(), shallow.get_deep_value());
    }

    let re_shallow = shallow
        .export(ExportMode::shallow_snapshot(&single_head))
        .unwrap();
    let re_meta = LoroDoc::decode_import_blob_meta(&re_shallow, false).unwrap();
    assert_eq!(re_meta.start_frontiers, single_head);
    assert_eq!(re_meta.start_frontiers.len(), 1);
    let restored = LoroDoc::new_auto_commit();
    restored.import(&re_shallow).unwrap();
    assert_eq!(restored.get_deep_value(), shallow.get_deep_value());

    let re_state_only = shallow
        .export(ExportMode::state_only(Some(&single_head)))
        .unwrap();
    let re_so_meta = LoroDoc::decode_import_blob_meta(&re_state_only, false).unwrap();
    assert_eq!(re_so_meta.start_frontiers, single_head);
    assert_eq!(re_so_meta.start_frontiers.len(), 1);
    let restored_so = LoroDoc::new_auto_commit();
    restored_so.import(&re_state_only).unwrap();
    assert_eq!(restored_so.get_deep_value(), shallow.get_deep_value());

    // Snapshot export on `shallow` itself still starts at `shallow.shallow_since_frontiers()`
    // (which is still multi-head), so `ExportMode::Snapshot` must still return Err.
    assert!(shallow.export(ExportMode::Snapshot).is_err());
}

#[test]
fn malformed_multi_head_shallow_boundaries_are_rejected_without_panic_or_pollution() {
    let (full, _seed, root, a1, _b1, a2, _b2) = build_seed_a1_b1_a2_b2();
    let (valid_blob, selected) =
        export_multi_head_shallow_snapshot_for_test(&full, &root, Some(false)).unwrap();
    assert_eq!(selected, root);

    let assert_rejected_cleanly = |bad_blob: &[u8], label: &str| {
        let doc = LoroDoc::new_auto_commit();
        let err = doc.import(bad_blob);
        assert!(err.is_err(), "{label}: expected import error, got Ok");
        assert!(
            !doc.is_shallow(),
            "{label}: failed import polluted is_shallow"
        );
        assert_eq!(
            doc.oplog_vv(),
            VersionVector::default(),
            "{label}: failed import polluted oplog_vv"
        );
        assert_eq!(
            doc.shallow_since_frontiers(),
            Frontiers::default(),
            "{label}: failed import polluted shallow_since_frontiers"
        );
        // Document remains usable after rejected import.
        doc.import(&valid_blob)
            .unwrap_or_else(|e| panic!("{label}: doc unusable after rollback: {e:?}"));
        assert_eq!(doc.get_deep_value(), full.get_deep_value());
    };

    // Case 1: START_FRONTIERS_KEY contains a head not present in the change store.
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        let mut bad_f = root.clone();
        bad_f.push(ID::new(999, 0));
        oplog_kv.set(START_FRONTIERS_KEY, bad_f.encode().into());
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "missing root head in change store");
    }

    // Case 2: START_FRONTIERS_KEY is not an antichain (contains A2 which depends on B1).
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        let mut bad_f = root.clone();
        bad_f.push(a2); // replaces a1 on peer 1 with a2 (which depends on b1!)
        let mut bad_sv = VersionVector::decode(&oplog_kv.get(START_VV_KEY).unwrap()).unwrap();
        bad_sv.insert(a2.peer, a2.counter);
        oplog_kv.set(START_FRONTIERS_KEY, bad_f.encode().into());
        oplog_kv.set(START_VV_KEY, bad_sv.encode().into());
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "non-antichain root heads");
    }

    // Case 3: START_VV_KEY empty while START_FRONTIERS_KEY non-empty.
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        oplog_kv.remove(START_VV_KEY);
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "empty start_vv with non-empty start_frontiers");
    }

    // Case 4: START_FRONTIERS_KEY empty while START_VV_KEY has positive counters.
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        oplog_kv.remove(START_FRONTIERS_KEY);
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "empty start_frontiers with positive start_vv");
    }

    // Case 5: START_VV_KEY misaligned with START_FRONTIERS_KEY (start_vv[a1.peer] != a1.counter).
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        let mut bad_sv = VersionVector::decode(&oplog_kv.get(START_VV_KEY).unwrap()).unwrap();
        bad_sv.insert(a1.peer, a1.counter + 1);
        oplog_kv.set(START_VV_KEY, bad_sv.encode().into());
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "misaligned start_vv");
    }

    // Case 6: Root state FRONTIERS_KEY disagrees with oplog START_FRONTIERS_KEY.
    {
        let mut sections = shallow_sections(&valid_blob);
        let root_kv = state_kv_from(sections.shallow_root_state_bytes.clone());
        root_kv.insert(FRONTIERS_KEY, Frontiers::from_id(a1).encode().into());
        sections.shallow_root_state_bytes = root_kv.export();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "mismatched root state frontiers");
    }

    // Case 7: Shallow oplog with empty shallow_root_state_bytes.
    {
        let mut sections = shallow_sections(&valid_blob);
        sections.shallow_root_state_bytes = Bytes::new();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "shallow oplog missing shallow root state");
    }

    // Case 8: Multi-head root with all empty-dep heads yet positive start_vv entry.
    {
        let a = peer(10);
        let b = peer(20);
        a.get_map("m").insert("a", 1).unwrap();
        a.commit_then_renew();
        b.get_map("m").insert("b", 2).unwrap();
        b.commit_then_renew();
        sync(&a, &b);
        let ind_root = a.oplog_frontiers();
        a.get_map("m").insert("a2", 3).unwrap();
        a.commit_then_renew();
        let (ind_blob, _) =
            export_multi_head_shallow_snapshot_for_test(&a, &ind_root, Some(false)).unwrap();
        let mut sections = shallow_sections(&ind_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        let mut bad_sv = VersionVector::decode(&oplog_kv.get(START_VV_KEY).unwrap()).unwrap();
        bad_sv.insert(777, 1);
        let mut bad_vv = VersionVector::decode(&oplog_kv.get(b"vv").unwrap()).unwrap();
        bad_vv.insert(777, 1);
        oplog_kv.set(START_VV_KEY, bad_sv.encode().into());
        oplog_kv.set(b"vv", bad_vv.encode().into());
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "empty-dep multi-head root with positive start_vv");
    }

    // Case 9: Multi-head root where a root head shares a multi-op DAG node (node.len > 1).
    {
        let a = peer(1);
        let b = peer(2);
        a.get_text("t").insert(0, "seed", PosType::Unicode).unwrap();
        a.commit_then_renew();
        sync(&a, &b);
        // A writes two ops in one change (len = 2, counters 4..6).
        a.get_text("t").insert(4, "xy", PosType::Unicode).unwrap();
        a.commit_then_renew();
        b.get_text("t").insert(4, "z", PosType::Unicode).unwrap();
        b.commit_then_renew();
        sync(&a, &b);
        // Construct a bogus snapshot claiming root = {0@1, 0@2} where 0@1 has len 4!
        let base_snap = a.export(ExportMode::Snapshot).unwrap();
        let (valid_ind, _) =
            export_multi_head_shallow_snapshot_for_test(&a, &a.oplog_frontiers(), Some(false))
                .unwrap();
        let mut sections = shallow_sections(&valid_ind);
        let full_sections = shallow_sections(&base_snap);
        let mut oplog_kv = raw_kv_from(full_sections.oplog_bytes);
        let mut bad_f = Frontiers::default();
        bad_f.push(ID::new(1, 0)); // node starts at 0@1 with len 4!
        bad_f.push(ID::new(2, 0));
        let mut bad_sv = VersionVector::default();
        bad_sv.insert(1, 0);
        bad_sv.insert(2, 0);
        oplog_kv.set(START_FRONTIERS_KEY, bad_f.encode().into());
        oplog_kv.set(START_VV_KEY, bad_sv.encode().into());
        sections.oplog_bytes = oplog_kv.export_all();
        let root_kv = state_kv_from(sections.shallow_root_state_bytes);
        root_kv.insert(FRONTIERS_KEY, bad_f.encode().into());
        sections.shallow_root_state_bytes = root_kv.export();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "multi-head root head with node.len > 1");
    }

    // Case 10: Missing block for a root head in ChangeStore (incomplete boundary).
    {
        let mut sections = shallow_sections(&valid_blob);
        let mut oplog_kv = raw_kv_from(sections.oplog_bytes.clone());
        oplog_kv.remove(&a1.to_bytes());
        sections.oplog_bytes = oplog_kv.export_all();
        let bad = assemble_snapshot_blob(&sections);
        assert_rejected_cleanly(&bad, "missing change block for root head");
    }
}

fn apply_random_op(doc: &LoroDoc, rng: &mut Lcg, step: usize) {
    match rng.below(6) {
        0 => {
            let text = doc.get_text("text");
            let len = text.len_unicode();
            let pos = if len == 0 { 0 } else { rng.below(len + 1) };
            if len > 0 && rng.below(4) == 0 {
                let del_len = 1 + rng.below((len - pos).min(3).max(1));
                if pos + del_len <= len {
                    let _ = text.delete(pos, del_len, PosType::Unicode);
                }
            } else {
                let ch = (b'a' + (step % 26) as u8) as char;
                text.insert(pos, &ch.to_string(), PosType::Unicode).unwrap();
            }
        }
        1 => {
            let text = doc.get_text("text");
            let len = text.len_unicode();
            if len >= 2 {
                let a = rng.below(len);
                let b = rng.below(len);
                let (start, end) = if a < b { (a, b) } else { (b, a) };
                if start < end {
                    let val = if rng.below(2) == 0 {
                        loro_common::LoroValue::Bool(true)
                    } else {
                        loro_common::LoroValue::Null
                    };
                    let _ = text.mark(start, end, "bold", val, PosType::Unicode);
                }
            } else {
                text.insert(0, "ab", PosType::Unicode).unwrap();
            }
        }
        2 => {
            let map = doc.get_map("map");
            let key = format!("k{}", rng.below(5));
            if rng.below(4) == 0 {
                let _ = map.delete(&key);
            } else {
                map.insert(&key, (step as i64) % 100).unwrap();
            }
        }
        3 => {
            let list = doc.get_list("list");
            let len = list.len();
            if len > 0 && rng.below(3) == 0 {
                list.delete(rng.below(len), 1).unwrap();
            } else {
                let pos = if len == 0 { 0 } else { rng.below(len + 1) };
                list.insert(pos, (step as i64) % 50).unwrap();
            }
        }
        4 => {
            let ml = doc.get_movable_list("mlist");
            let len = ml.len();
            match rng.below(3) {
                0 if len >= 2 => {
                    let from = rng.below(len);
                    let to = rng.below(len);
                    let _ = ml.mov(from, to);
                }
                1 if len > 0 => {
                    let _ = ml.set(rng.below(len), (step as i64) % 77);
                }
                _ => {
                    let pos = if len == 0 { 0 } else { rng.below(len + 1) };
                    ml.insert(pos, (step as i64) % 77).unwrap();
                }
            }
        }
        _ => {
            let tree = doc.get_tree("tree");
            let nodes: Vec<TreeID> = tree
                .nodes()
                .into_iter()
                .filter(|id| !tree.is_node_deleted(id).unwrap_or(true))
                .collect();
            match rng.below(4) {
                0 if !nodes.is_empty() => {
                    let target = nodes[rng.below(nodes.len())];
                    if let Ok(meta) = tree.get_meta(target) {
                        let _ = meta.insert("tag", (step as i64) % 30);
                    }
                }
                1 if nodes.len() >= 2 => {
                    let target = nodes[rng.below(nodes.len())];
                    let parent = nodes[rng.below(nodes.len())];
                    let _ = tree.mov(target, TreeParentId::Node(parent));
                }
                2 if nodes.len() > 2 => {
                    let target = nodes[rng.below(nodes.len())];
                    let _ = tree.delete(target);
                }
                _ => {
                    let parent = if nodes.is_empty() || rng.below(2) == 0 {
                        TreeParentId::Root
                    } else {
                        TreeParentId::Node(nodes[rng.below(nodes.len())])
                    };
                    let id = tree.create(parent).unwrap();
                    let meta = tree.get_meta(id).unwrap();
                    meta.insert("v", step as i64).unwrap();
                }
            }
        }
    }
    if rng.below(8) == 0 {
        // Also exercise nested containers occasionally.
        let map = doc.get_map("nested");
        let child = map
            .insert_container("sub", MapHandler::new_detached())
            .unwrap();
        let t = child
            .insert_container("txt", TextHandler::new_detached())
            .unwrap();
        t.insert(0, "n", PosType::Unicode).unwrap();
    }
    doc.commit_then_renew();
}

/// Targeted differential fuzz test comparing multi-head shallow snapshot import,
/// checkout, sync, and subsequent edits against a full-history reference document.
#[test]
fn multi_head_shallow_differential_fuzz() {
    let cases: usize = std::env::var("LORO_MULTI_HEAD_FUZZ_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let seed_base: u64 = std::env::var("LORO_MULTI_HEAD_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5A11_0001);

    let start = Instant::now();
    let mut multi_head_shallow_hits = 0usize;
    let mut multi_head_replay_only_hits = 0usize;
    let mut multi_head_overlay_hits = 0usize;
    let mut multi_head_state_only_hits = 0usize;
    let mut multi_head_checkout_checks = 0usize;
    let mut multi_head_sync_rounds = 0usize;
    let mut multi_head_independent_hits = 0usize;
    let mut total_ops_checked = 0usize;

    for case in 0..cases {
        let mut rng =
            Lcg(seed_base.wrapping_add((case as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
        let num_peers = 2 + rng.below(3); // 2..=4 peers
        let docs: Vec<LoroDoc> = (0..num_peers).map(|i| peer((i + 1) as u64)).collect();

        let mut candidate_roots: Vec<Frontiers> = Vec::new();
        let mut retained_targets: Vec<Frontiers> = Vec::new();

        // Optionally start with independent counter-0 heads, a shared seed, or
        // multi-op independent chains.
        let force_independent_zero = case % 5 == 0;
        if !force_independent_zero && rng.below(2) == 0 {
            apply_random_op(&docs[0], &mut rng, 0);
            for i in 1..num_peers {
                sync(&docs[0], &docs[i]);
            }
        }

        // Run 2..=3 sync rounds to naturally create multi-head critical versions
        // followed by post-root concurrent operations.
        let rounds = 2 + rng.below(2);
        let mut step = 1usize;
        for round in 0..rounds {
            // Concurrent edits on at least 2 peers.
            if round == 0 && force_independent_zero {
                for (p, doc) in docs.iter().enumerate() {
                    doc.get_map("map")
                        .insert(&format!("init{p}"), p as i64)
                        .unwrap();
                    doc.commit_then_renew();
                    step += 1;
                }
            } else {
                for p in 0..num_peers {
                    let edits = 1 + rng.below(3);
                    for _ in 0..edits {
                        apply_random_op(&docs[p], &mut rng, step);
                        step += 1;
                    }
                }
            }
            // Occasional partial sync before full sync to create distinct deps per head.
            if !(round == 0 && force_independent_zero) && num_peers >= 3 && rng.below(2) == 0 {
                let a = rng.below(num_peers);
                let b = (a + 1) % num_peers;
                sync(&docs[a], &docs[b]);
                apply_random_op(&docs[a], &mut rng, step);
                step += 1;
            }
            // Full sync across all peers -> forms a multi-head critical cut!
            for i in 1..num_peers {
                sync(&docs[0], &docs[i]);
            }
            for i in 1..num_peers {
                sync(&docs[i], &docs[0]);
            }
            let cut = docs[0].oplog_frontiers();
            if round + 1 < rounds {
                candidate_roots.push(cut);
            } else {
                retained_targets.push(cut);
            }
            // Also record individual peer heads after the first cut as retained checkout targets.
            if round > 0 {
                for id in docs[0].oplog_frontiers().iter() {
                    retained_targets.push(Frontiers::from_id(id));
                }
            }
        }

        let full = &docs[0];
        total_ops_checked += full
            .oplog_vv()
            .values()
            .map(|&c| c.max(0) as usize)
            .sum::<usize>();

        for target in &candidate_roots {
            let force_overlay = Some(case % 2 == 1);
            let (blob, selected_root) =
                export_multi_head_shallow_snapshot_for_test(full, target, force_overlay).unwrap();

            assert_critical_in_doc(full, &selected_root, &full.oplog_vv());
            let meta = LoroDoc::decode_import_blob_meta(&blob, false).unwrap();
            assert_eq!(meta.start_frontiers, selected_root);

            let shallow = LoroDoc::new_auto_commit();
            shallow.import(&blob).unwrap();
            assert_eq!(shallow.shallow_since_frontiers(), selected_root);
            assert_eq!(shallow.get_deep_value(), full.get_deep_value());
            assert_eq!(shallow.oplog_frontiers(), full.oplog_frontiers());

            if selected_root.len() >= 2 {
                multi_head_shallow_hits += 1;
                if force_overlay == Some(true) {
                    multi_head_overlay_hits += 1;
                } else {
                    multi_head_replay_only_hits += 1;
                }
                if shallow.shallow_since_vv().iter().all(|(_, &c)| c == 0) {
                    multi_head_independent_hits += 1;
                }

                // 1. Checkout back to multi-head root and compare with full doc.
                let full_at_root = full.fork_at(&selected_root).unwrap().get_deep_value();
                shallow.checkout(&selected_root).unwrap();
                assert_eq!(
                    shallow.get_deep_value(),
                    full_at_root,
                    "case {case}: root checkout mismatch for root {selected_root:?}"
                );
                multi_head_checkout_checks += 1;

                // 2. Checkout to retained intermediate frontiers and compare.
                let root_vv = full.frontiers_to_vv(&selected_root).unwrap();
                for mid in &retained_targets {
                    if let Some(mid_vv) = full.frontiers_to_vv(mid) {
                        if mid_vv.includes_vv(&root_vv) {
                            let full_mid = full.fork_at(mid).unwrap().get_deep_value();
                            shallow.checkout(mid).unwrap();
                            assert_eq!(
                                shallow.get_deep_value(),
                                full_mid,
                                "case {case}: mid checkout {mid:?} mismatch"
                            );
                            multi_head_checkout_checks += 1;
                        }
                    }
                }

                // 3. Single head of the multi-head root must be rejected on checkout.
                let one_head = Frontiers::from_id(selected_root.iter().next().unwrap());
                assert!(matches!(
                    shallow.checkout(&one_head),
                    Err(LoroError::SwitchToVersionBeforeShallowRoot)
                ));

                // 4. Checkout back to latest.
                shallow.checkout_to_latest();
                assert_eq!(shallow.get_deep_value(), full.get_deep_value());

                // 5. Phase 1 export guard: formal Snapshot export must never emit multi-head.
                assert!(
                    shallow.export(ExportMode::Snapshot).is_err(),
                    "case {case}: formal Snapshot export must reject multi-head shallow doc"
                );

                // 6. Fork preserves state and root.
                let forked = shallow.fork();
                assert_eq!(forked.shallow_since_frontiers(), selected_root);
                assert_eq!(forked.get_deep_value(), full.get_deep_value());

                // 7. Subsequent concurrent edits + bidirectional sync with a full-doc copy.
                let full_copy = full.fork();
                full_copy.set_peer_id(1000 + case as u64).unwrap();
                shallow.set_peer_id(2000 + case as u64).unwrap();
                apply_random_op(&full_copy, &mut rng, step + 100);
                apply_random_op(&shallow, &mut rng, step + 200);
                sync(&full_copy, &shallow);
                assert_eq!(
                    shallow.get_deep_value(),
                    full_copy.get_deep_value(),
                    "case {case}: post-import concurrent sync diverged"
                );
                assert_eq!(shallow.oplog_frontiers(), full_copy.oplog_frontiers());
                multi_head_sync_rounds += 1;
            }

            // Also test multi-head state-only snapshot at `target`.
            let (so_blob, so_root) =
                export_multi_head_state_only_snapshot_for_test(full, target).unwrap();
            let so_doc = LoroDoc::new_auto_commit();
            so_doc.import(&so_blob).unwrap();
            assert_eq!(so_doc.shallow_since_frontiers(), so_root);
            assert_eq!(
                so_doc.get_deep_value(),
                full.fork_at(target).unwrap().get_deep_value()
            );
            if so_root.len() >= 2 {
                multi_head_state_only_hits += 1;
                // Sync remaining post-root ops from full into state-only doc.
                let tail = full
                    .export(ExportMode::updates(&so_doc.oplog_vv()))
                    .unwrap();
                so_doc.import(&tail).unwrap();
                assert_eq!(so_doc.get_deep_value(), full.get_deep_value());
            }
        }
    }

    let elapsed = start.elapsed();
    eprintln!(
        "multi_head_shallow_differential_fuzz: cases={cases} elapsed={elapsed:?} \
         total_ops={total_ops_checked} multi_head_shallow_hits={multi_head_shallow_hits} \
         (replay_only={multi_head_replay_only_hits}, overlay={multi_head_overlay_hits}, \
         independent_zero={multi_head_independent_hits}) \
         multi_head_state_only_hits={multi_head_state_only_hits} \
         checkout_checks={multi_head_checkout_checks} sync_rounds={multi_head_sync_rounds}"
    );
    assert!(
        multi_head_shallow_hits >= cases / 2,
        "expected frequent multi-head shallow hits, got {multi_head_shallow_hits}/{cases}"
    );
    assert!(multi_head_replay_only_hits > 0);
    assert!(multi_head_overlay_hits > 0);
    assert!(multi_head_state_only_hits > 0);
    assert!(multi_head_independent_hits > 0);
    assert!(multi_head_checkout_checks > 0);
    assert!(multi_head_sync_rounds > 0);
}

#[test]
fn partial_multi_head_root_frontiers_to_vv_does_not_fabricate_history() {
    let a = peer(11);
    let b = peer(22);
    for d in [&a, &b] {
        d.get_map("m").insert("a", 1).unwrap();
        d.commit_then_renew();
        d.get_map("m").insert("b", 2).unwrap();
        d.commit_then_renew();
    }
    let a_only = a.oplog_frontiers();
    let b_only = b.oplog_frontiers();
    sync(&a, &b);
    let root = a.oplog_frontiers();
    let full_root_vv = a.oplog_vv();
    assert_eq!(root.len(), 2);

    // Add a post-root edit so we also check post-root VV resolution.
    a.get_map("m").insert("after", 3).unwrap();
    a.commit_then_renew();
    let post_root_f = a.oplog_frontiers();
    let post_root_vv = a.oplog_vv();

    let (blob, actual) =
        export_multi_head_shallow_snapshot_for_test(&a, &root, Some(true)).unwrap();
    assert_eq!(actual, root);

    let d = peer(3);
    d.import(&blob).unwrap();

    // Proper subsets of a trimmed multi-head root cannot reconstruct their exact
    // causal past, so public VV queries must report None rather than fabricating
    // the other peer's trimmed prefix.
    assert_eq!(d.try_frontiers_to_vv(&a_only).unwrap(), None);
    assert_eq!(d.frontiers_to_vv(&a_only), None);
    assert_eq!(d.try_frontiers_to_vv(&b_only).unwrap(), None);
    assert!(d.cmp_frontiers(&a_only, &b_only).is_err());

    // The complete multi-head root and post-root versions resolve accurately.
    assert_eq!(d.try_frontiers_to_vv(&root).unwrap(), Some(full_root_vv));
    assert_eq!(
        d.try_frontiers_to_vv(&post_root_f).unwrap(),
        Some(post_root_vv)
    );
}

#[test]
fn multi_head_rejects_non_critical_retained_tail_single_and_two_crossing() {
    // Case A: C depends only on A (misses B), tested with both replay-only and overlay snapshots.
    for overlay in [false, true] {
        let a = peer(11);
        let b = peer(22);
        a.get_text("t").insert(0, "a", PosType::Unicode).unwrap();
        a.commit_then_renew();
        b.get_text("t").insert(0, "b", PosType::Unicode).unwrap();
        b.commit_then_renew();
        let c = a.fork();
        c.set_peer_id(33).unwrap();
        c.get_text("t").delete(0, 1, PosType::Unicode).unwrap();
        c.commit_then_renew();

        sync(&a, &b);
        let root = a.oplog_frontiers();
        assert_eq!(root.len(), 2);

        let template = a.fork();
        template.set_peer_id(33).unwrap();
        let pos = template.get_text("t").to_string().find('a').unwrap();
        template
            .get_text("t")
            .delete(pos, 1, PosType::Unicode)
            .unwrap();
        template.commit_then_renew();
        let (good, actual) =
            export_multi_head_shallow_snapshot_for_test(&template, &root, Some(overlay)).unwrap();
        assert_eq!(actual, root);

        let mut sections = shallow_sections(&good);
        let meta = LoroDoc::decode_import_blob_meta(&good, false).unwrap();
        sync(&a, &c);
        sections.oplog_bytes = a
            .oplog()
            .lock()
            .export_change_store_from(&meta.partial_start_vv, &root);
        let bad = assemble_snapshot_blob(&sections);

        let target = peer(5);
        assert!(
            target.import(&bad).is_err(),
            "overlay={overlay}: incomplete tail depending only on A must be rejected"
        );
        assert!(!target.is_shallow());
        assert_eq!(target.oplog_vv(), VersionVector::default());
        assert_eq!(target.shallow_since_frontiers(), Frontiers::default());
        // Still usable after atomic rollback.
        target.import(&good).unwrap();
        assert_eq!(target.get_deep_value(), template.get_deep_value());
    }

    // Case B: Two crossing changes (C sees only A, D sees only B) whose combined
    // final VV covers {A, B}, tested in both replay-only and overlay modes.
    for overlay in [false, true] {
        let a = peer(11);
        let b = peer(22);
        a.get_text("t").insert(0, "a", PosType::Unicode).unwrap();
        a.commit_then_renew();
        b.get_text("t").insert(0, "b", PosType::Unicode).unwrap();
        b.commit_then_renew();
        let c = a.fork();
        c.set_peer_id(33).unwrap();
        let d = b.fork();
        d.set_peer_id(44).unwrap();
        for x in [&c, &d] {
            x.get_text("t").delete(0, 1, PosType::Unicode).unwrap();
            x.commit_then_renew();
        }

        sync(&a, &b);
        let root = a.oplog_frontiers();
        assert_eq!(root.len(), 2);

        let oa = a.fork();
        oa.set_peer_id(33).unwrap();
        let ob = b.fork();
        ob.set_peer_id(44).unwrap();
        for (x, ch) in [(&oa, 'a'), (&ob, 'b')] {
            let pos = x.get_text("t").to_string().find(ch).unwrap();
            x.get_text("t").delete(pos, 1, PosType::Unicode).unwrap();
            x.commit_then_renew();
        }
        sync(&oa, &ob);
        sync(&c, &d);

        let (good, actual) =
            export_multi_head_shallow_snapshot_for_test(&oa, &root, Some(overlay)).unwrap();
        assert_eq!(actual, root);

        let mut sections = shallow_sections(&good);
        let meta = LoroDoc::decode_import_blob_meta(&good, false).unwrap();
        sections.oplog_bytes = c
            .oplog()
            .lock()
            .export_change_store_from(&meta.partial_start_vv, &root);
        let bad = assemble_snapshot_blob(&sections);

        let target = peer(5);
        assert!(
            target.import(&bad).is_err(),
            "overlay={overlay}: two crossing changes must be rejected"
        );
        assert!(!target.is_shallow());
        assert_eq!(target.oplog_vv(), VersionVector::default());
        assert_eq!(target.shallow_since_frontiers(), Frontiers::default());
        target.import(&good).unwrap();
        assert_eq!(target.get_deep_value(), oa.get_deep_value());
    }
}

#[test]
fn multi_head_valid_concurrent_text_deletes_and_consistency_check() {
    for i in 0..12 {
        let a = peer(1);
        let b = peer(2);
        a.get_text("t")
            .insert(0, "hello", PosType::Unicode)
            .unwrap();
        a.commit_then_renew();
        b.get_text("t")
            .insert(0, "world", PosType::Unicode)
            .unwrap();
        b.commit_then_renew();
        sync(&a, &b);
        let root = a.oplog_frontiers();
        a.get_text("t").delete(i % 7, 3, PosType::Unicode).unwrap();
        a.commit_then_renew();
        b.get_text("t")
            .insert((i * 3) % 11, "abc", PosType::Unicode)
            .unwrap();
        b.commit_then_renew();
        sync(&a, &b);

        let (blob, actual) =
            export_multi_head_shallow_snapshot_for_test(&a, &root, Some(i % 2 == 0)).unwrap();
        assert_eq!(actual, root);
        let d = peer(3);
        d.import(&blob).unwrap();
        assert_eq!(d.get_deep_value(), a.get_deep_value());
        d.checkout(&root).unwrap();
        assert_eq!(
            d.get_deep_value(),
            a.fork_at(&root).unwrap().get_deep_value()
        );
        d.checkout_to_latest();
        assert_eq!(d.get_deep_value(), a.get_deep_value());
    }

    // Public consistency check must work on an imported multi-head shallow doc
    // without relaxing formal external export restrictions.
    let (a, _, root, ..) = build_seed_a1_b1_a2_b2();
    let (blob, actual) =
        export_multi_head_shallow_snapshot_for_test(&a, &root, Some(false)).unwrap();
    assert_eq!(actual, root);
    let d = peer(5);
    d.import(&blob).unwrap();
    assert_eq!(a.get_deep_value(), d.get_deep_value());
    d.check_state_diff_calc_consistency_slow();
    assert!(d.export(ExportMode::Snapshot).is_err());
}

#[test]
fn non_minimal_deps_with_redundant_root_head_direct_and_pending() {
    // Multi-head root {A1, B1} above shared seed.
    // Peer C writes T depending on {A1, B1}.
    // Peer A (same peer as A1) then syncs T and writes A2 whose deps are {T}
    // (implicit self-predecessor A1 -> effective deps {A1, T} if A1 is explicit
    // or cross-peer JSON update with explicit deps [A1, T]).
    let a = peer(1);
    let b = peer(2);
    a.get_text("t").insert(0, "seed", PosType::Unicode).unwrap();
    a.commit_then_renew();
    let seed = a.oplog_frontiers().as_single().unwrap();
    sync(&a, &b);

    a.get_text("t").insert(4, "A", PosType::Unicode).unwrap();
    a.commit_then_renew();
    let a1 = a.oplog_frontiers().as_single().unwrap();

    b.get_text("t").insert(4, "B", PosType::Unicode).unwrap();
    b.commit_then_renew();
    let b1 = b.oplog_frontiers().as_single().unwrap();

    sync(&a, &b);
    let root = a.oplog_frontiers();
    assert_eq!(root.len(), 2);
    assert!(root.contains(&a1));
    assert!(root.contains(&b1));

    // Export multi-head state-only snapshot at {A1, B1}.
    let (shallow_blob, actual) = export_multi_head_state_only_snapshot_for_test(&a, &root).unwrap();
    assert_eq!(actual, root);

    // Peer 3 writes T depending on {A1, B1}.
    let c = a.fork();
    c.set_peer_id(3).unwrap();
    let before_t = c.oplog_vv();
    c.get_text("t").insert(0, "T", PosType::Unicode).unwrap();
    c.commit_then_renew();
    let t_id = c.oplog_frontiers().as_single().unwrap();
    let t_update = c.export(ExportMode::updates(&before_t)).unwrap();

    // Craft a JSON update for peer 4 with explicit non-minimal deps [a1, t_id]
    // (redundant root head A1 + post-root op T covering both A1 and B1).
    let json_non_minimal = format!(
        r#"{{
            "schema_version": 1,
            "start_version": {{}},
            "peers": ["4", "{a1_peer}", "{t_peer}"],
            "changes": [{{
                "id": "0@0",
                "timestamp": 1,
                "deps": ["{a1_cnt}@1", "{t_cnt}@2"],
                "lamport": 100,
                "msg": null,
                "ops": [{{
                    "container": "cid:root-m:Map",
                    "content": {{"type": "insert", "key": "ok", "value": 1}},
                    "counter": 0
                }}]
            }}]
        }}"#,
        a1_peer = a1.peer,
        t_peer = t_id.peer,
        a1_cnt = a1.counter,
        t_cnt = t_id.counter,
    );

    // 1. Direct import on multi-head shallow doc: T arrives first, then {A1, T}.
    let direct = peer(10);
    direct.import(&shallow_blob).unwrap();
    direct.import(&t_update).unwrap();
    direct.import_json_updates(&json_non_minimal).unwrap();
    assert_eq!(direct.get_map("m").get("ok").unwrap(), 1.into());

    // 2. Out-of-order pending import on multi-head shallow doc: {A1, T} arrives
    //    before T (must park, not reject), then T unlocks and applies it.
    let pending_doc = peer(11);
    pending_doc.import(&shallow_blob).unwrap();
    let status = pending_doc.import_json_updates(&json_non_minimal).unwrap();
    assert!(status.pending.is_some());
    assert!(pending_doc.get_map("m").get("ok").is_none());
    pending_doc.import(&t_update).unwrap();
    assert_eq!(pending_doc.get_map("m").get("ok").unwrap(), 1.into());
    assert_eq!(pending_doc.get_deep_value(), direct.get_deep_value());

    // 3. Explicit trimmed dep {seed, T} must still be rejected.
    let json_trimmed_mix = format!(
        r#"{{
            "schema_version": 1,
            "start_version": {{}},
            "peers": ["5", "{seed_peer}", "{t_peer}"],
            "changes": [{{
                "id": "0@0",
                "timestamp": 1,
                "deps": ["{seed_cnt}@1", "{t_cnt}@2"],
                "lamport": 100,
                "msg": null,
                "ops": [{{
                    "container": "cid:root-m:Map",
                    "content": {{"type": "insert", "key": "bad", "value": 1}},
                    "counter": 0
                }}]
            }}]
        }}"#,
        seed_peer = seed.peer,
        t_peer = t_id.peer,
        seed_cnt = seed.counter,
        t_cnt = t_id.counter,
    );
    assert!(matches!(
        direct.import_json_updates(&json_trimmed_mix),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));

    // 4. Pure strict subset {A1} (no post-root op) must still be rejected.
    let json_strict_subset = format!(
        r#"{{
            "schema_version": 1,
            "start_version": {{}},
            "peers": ["6", "{a1_peer}"],
            "changes": [{{
                "id": "0@0",
                "timestamp": 1,
                "deps": ["{a1_cnt}@1"],
                "lamport": 100,
                "msg": null,
                "ops": [{{
                    "container": "cid:root-m:Map",
                    "content": {{"type": "insert", "key": "bad2", "value": 1}},
                    "counter": 0
                }}]
            }}]
        }}"#,
        a1_peer = a1.peer,
        a1_cnt = a1.counter,
    );
    assert!(matches!(
        direct.import_json_updates(&json_strict_subset),
        Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion)
    ));

    // 5. Single-head root {R} with non-minimal deps {R, T} (direct & pending).
    let single_src = peer(20);
    single_src.get_map("m").insert("init", 0).unwrap();
    single_src.commit_then_renew();
    single_src.get_map("m").insert("r", 1).unwrap();
    single_src.commit_then_renew();
    let r_id = single_src.oplog_frontiers().as_single().unwrap();
    let single_blob = single_src
        .export(ExportMode::state_only(Some(&Frontiers::from_id(r_id))))
        .unwrap();

    let t_peer_doc = single_src.fork();
    t_peer_doc.set_peer_id(21).unwrap();
    let before_st = t_peer_doc.oplog_vv();
    t_peer_doc.get_map("m").insert("t", 2).unwrap();
    t_peer_doc.commit_then_renew();
    let st_id = t_peer_doc.oplog_frontiers().as_single().unwrap();
    let st_update = t_peer_doc.export(ExportMode::updates(&before_st)).unwrap();

    let json_single_non_minimal = format!(
        r#"{{
            "schema_version": 1,
            "start_version": {{}},
            "peers": ["22", "{r_peer}", "{st_peer}"],
            "changes": [{{
                "id": "0@0",
                "timestamp": 1,
                "deps": ["{r_cnt}@1", "{st_cnt}@2"],
                "lamport": 100,
                "msg": null,
                "ops": [{{
                    "container": "cid:root-m:Map",
                    "content": {{"type": "insert", "key": "ok_single", "value": 3}},
                    "counter": 0
                }}]
            }}]
        }}"#,
        r_peer = r_id.peer,
        st_peer = st_id.peer,
        r_cnt = r_id.counter,
        st_cnt = st_id.counter,
    );

    let s_direct = peer(23);
    s_direct.import(&single_blob).unwrap();
    s_direct.import(&st_update).unwrap();
    s_direct
        .import_json_updates(&json_single_non_minimal)
        .unwrap();
    assert_eq!(s_direct.get_map("m").get("ok_single").unwrap(), 3.into());

    let s_pending = peer(24);
    s_pending.import(&single_blob).unwrap();
    let status = s_pending
        .import_json_updates(&json_single_non_minimal)
        .unwrap();
    assert!(status.pending.is_some());
    s_pending.import(&st_update).unwrap();
    assert_eq!(s_pending.get_deep_value(), s_direct.get_deep_value());
}
