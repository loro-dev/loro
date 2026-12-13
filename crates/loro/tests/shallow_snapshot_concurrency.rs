//! Merge semantics of a shallow-snapshot-bootstrapped doc when it meets
//! concurrent peers that still hold full history.
//!
//! These tests pin down the behavior a sync layer relies on when it uploads
//! `shallow-snapshot` blobs instead of full snapshots. The design note
//! `docs/shallow-snapshot-concurrency.md` summarizes the guarantees and
//! references these tests by name.
//!
//! Scenario vocabulary used throughout:
//! - `A`: full-history doc. `V` and `F` are versions of A with `V < F`; F is
//!   the shallow root.
//! - `B`: doc bootstrapped by importing A's shallow snapshot at F.
//! - `C`: a peer holding full history up to some version, making updates on
//!   top of it.

mod common;

use common::{from_shallow, from_snapshot, peer, send, sync};
use loro::{
    ExportMode, Frontiers, IdSpan, ImportBlobOutcome, LoroDoc, LoroError, TreeParentId,
    VersionVector,
};

fn doc_with_independent_text_heads(peer_order: &[u64]) -> LoroDoc {
    let doc = LoroDoc::new();
    let Some((&first_peer, remaining_peers)) = peer_order.split_first() else {
        return doc;
    };
    doc.set_peer_id(first_peer).unwrap();
    let first_value = char::from_u32(0x40 + first_peer as u32)
        .unwrap()
        .to_string();
    doc.get_text("text").insert(0, &first_value).unwrap();
    doc.commit();
    for &p in remaining_peers {
        let other = peer(p);
        let value = char::from_u32(0x40 + p as u32).unwrap().to_string();
        other.get_text("text").insert(0, &value).unwrap();
        other.commit();
        send(&other, &doc);
    }
    doc
}

fn doc_with_shared_root(peer_order: &[u64]) -> (LoroDoc, Frontiers, Frontiers) {
    let base = peer(100);
    base.get_text("text").insert(0, "before").unwrap();
    base.commit();
    let before_root = base.oplog_frontiers();
    base.get_text("text").insert(6, " root").unwrap();
    base.commit();
    let root = base.oplog_frontiers();
    let base_snapshot = base.export(ExportMode::Snapshot).unwrap();

    let aggregate = LoroDoc::from_snapshot(&base_snapshot).unwrap();
    for &p in peer_order {
        let branch = LoroDoc::from_snapshot(&base_snapshot).unwrap();
        branch.set_peer_id(p).unwrap();
        let text = branch.get_text("text");
        text.insert(text.len_unicode(), &format!(" [{p}]")).unwrap();
        branch.commit();
        send(&branch, &aggregate);
    }

    (aggregate, root, before_root)
}

/// Build the shared fixture: doc A (peer 1) with map/list/text/movable-list/
/// tree content, edited in three phases. Returns the doc plus the version
/// vectors and frontiers at V (after phase 1), F (after phase 2, the shallow
/// root), and the tip (after phase 3).
fn build_doc_a() -> (LoroDoc, VersionVector, Frontiers, VersionVector, Frontiers) {
    let a = peer(1);

    // Phase 1: content that ends up strictly before the shallow root.
    a.get_map("map").insert("a", 1).unwrap();
    a.get_list("list").insert(0, "l0").unwrap();
    a.get_text("text").insert(0, "hello").unwrap();
    let movable = a.get_movable_list("movable");
    movable.insert(0, "m0").unwrap();
    movable.insert(1, "m1").unwrap();
    let tree = a.get_tree("tree");
    tree.enable_fractional_index(0);
    let root = tree.create(TreeParentId::Root).unwrap();
    a.commit();
    let v_vv = a.oplog_vv();
    let v_frontiers = a.oplog_frontiers();

    // Phase 2: content between V and F; F becomes the shallow root.
    a.get_map("map").insert("b", 2).unwrap();
    a.get_list("list").insert(1, "l1").unwrap();
    a.get_text("text").insert(5, " world").unwrap();
    movable.mov(0, 1).unwrap();
    let child = tree.create(root).unwrap();
    a.commit();
    let f_vv = a.oplog_vv();
    let f_frontiers = a.oplog_frontiers();

    // Phase 3: retained history after the shallow root.
    a.get_map("map").insert("c", 3).unwrap();
    a.get_list("list").insert(2, "l2").unwrap();
    a.get_text("text").insert(11, "!").unwrap();
    movable.insert(2, "m2").unwrap();
    tree.create(child).unwrap();
    a.commit();

    (a, v_vv, v_frontiers, f_vv, f_frontiers)
}

/// Bootstrap B from A's shallow snapshot at F and assert the root metadata.
fn bootstrap_b(a: &LoroDoc, f_vv: &VersionVector, f_frontiers: &Frontiers) -> LoroDoc {
    let b = from_shallow(a, f_frontiers);
    assert!(b.is_shallow());
    assert_eq!(b.shallow_since_frontiers(), *f_frontiers);
    // The ops included by shallow_since_vv are NOT in the doc; the shallow
    // root frontier op itself is retained, so the vv ends at the frontier
    // counter (exclusive of it) rather than at the vv of F.
    let mut expected = f_vv.clone();
    for id in f_frontiers.iter() {
        expected.insert(id.peer, id.counter);
    }
    for (p, counter) in expected.iter() {
        assert_eq!(
            b.shallow_since_vv().get(p).copied(),
            Some(*counter),
            "shallow_since_vv must exclude exactly the ops before the shallow root"
        );
    }
    // The shallow replica shows the same latest state as the full doc.
    assert_eq!(b.get_deep_value(), a.get_deep_value());
    b
}

fn two_step_updates(
    doc: LoroDoc,
    peer_id: u64,
    k1: &str,
    k2: &str,
) -> anyhow::Result<(i32, i32, Vec<u8>, Vec<u8>)> {
    doc.set_peer_id(peer_id)?;
    doc.get_map("map").insert(k1, 1)?;
    doc.commit();
    let end1 = *doc.oplog_vv().get(&peer_id).unwrap();
    doc.get_map("map").insert(k2, 2)?;
    doc.commit();
    let end2 = *doc.oplog_vv().get(&peer_id).unwrap();
    let first = doc.export(ExportMode::updates_in_range(vec![IdSpan::new(
        peer_id, 0, end1,
    )]))?;
    let second = doc.export(ExportMode::updates_in_range(vec![IdSpan::new(
        peer_id, end1, end2,
    )]))?;
    Ok((end1, end2, first, second))
}

fn doc_at(src: &LoroDoc, f: &Frontiers) -> anyhow::Result<LoroDoc> {
    let doc = LoroDoc::new();
    doc.import(&src.export(ExportMode::snapshot_at(f))?)?;
    Ok(doc)
}

/// Case 1b/1c companions: history already included in the shallow root is a
/// no-op, and the shallow root metadata does not move.
#[test]
fn shallow_bootstrap_and_rereading_old_history_is_noop() -> anyhow::Result<()> {
    let (a, _v_vv, v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);
    let b_value = b.get_deep_value();

    // Case 1c: re-importing updates whose causal past is entirely before F
    // (already included in the shallow root state) is a no-op.
    let old_history = a.export(ExportMode::snapshot_at(&v_frontiers))?;
    let status = b.import(&old_history)?;
    assert!(status.pending.is_none());
    assert_eq!(b.get_deep_value(), b_value);
    assert!(b.is_shallow());
    assert_eq!(b.shallow_since_frontiers(), f_frontiers);

    // Re-importing A's full snapshot is also a no-op for B.
    let status = b.import(&a.export(ExportMode::Snapshot)?)?;
    assert!(status.pending.is_none());
    assert_eq!(b.get_deep_value(), b_value);
    assert_eq!(b.shallow_since_frontiers(), f_frontiers);

    Ok(())
}

/// Case 1a: updates whose causal past is before the shallow root are rejected
/// with `ImportUpdatesThatDependsOnOutdatedVersion`; they are neither applied
/// nor parked as pending.
#[test]
fn update_based_on_version_before_shallow_root_is_rejected() -> anyhow::Result<()> {
    let (a, v_vv, v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);
    let b_value = b.get_deep_value();

    // C holds full history up to V < F and edits on top of it.
    let c = doc_at(&a, &v_frontiers)?;
    c.set_peer_id(3)?;
    c.get_map("map").insert("from_c", true)?;
    c.commit();
    let c_updates = c.export(ExportMode::updates(&v_vv))?;

    let err = b.import(&c_updates).unwrap_err();
    assert!(
        matches!(err, LoroError::ImportUpdatesThatDependsOnOutdatedVersion),
        "expected ImportUpdatesThatDependsOnOutdatedVersion, got {err:?}"
    );
    // Nothing applied, nothing pending, root metadata untouched.
    assert_eq!(b.get_deep_value(), b_value);
    assert!(b.is_shallow());
    assert_eq!(b.shallow_since_frontiers(), f_frontiers);
    assert!(b.get_map("map").get("from_c").is_none());

    // A peer that never synced with A at all is rejected the same way: its
    // genesis change has empty deps, which the shallow doc treats as rooted
    // before the shallow root.
    let d = peer(9);
    d.get_text("text").insert(0, "stranger")?;
    d.commit();
    let err = b.import(&d.export(ExportMode::all_updates())?).unwrap_err();
    assert!(matches!(
        err,
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    ));

    Ok(())
}

/// Case 4: updates with missing dependencies that are NOT before the shallow
/// root are parked as pending and applied once the dependency arrives; the
/// import status reports both transitions.
#[test]
fn pending_updates_after_root_apply_when_dependency_arrives() -> anyhow::Result<()> {
    let (a, _v_vv, _v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);
    let b_value = b.get_deep_value();

    // C syncs with A exactly at F, then commits two changes in sequence.
    let c = doc_at(&a, &f_frontiers)?;
    let (end1, end2, first, second) = two_step_updates(c, 11, "step1", "step2")?;

    // Importing the second change first: pending, not applied, no error.
    let status = b.import(&second)?;
    let pending = status.pending.expect("second change should be pending");
    assert_eq!(pending.get(&11), Some(&(end1, end2)));
    assert_eq!(b.get_deep_value(), b_value);

    // Once the missing dependency arrives, both changes apply.
    let status = b.import(&first)?;
    assert!(status.pending.is_none());
    assert_eq!(status.success.get(&11), Some(&(0, end2)));
    assert_eq!(
        b.get_map("map").get("step1").map(|v| v.get_deep_value()),
        Some(1.into())
    );
    assert_eq!(
        b.get_map("map").get("step2").map(|v| v.get_deep_value()),
        Some(2.into())
    );

    Ok(())
}

/// A concurrent peer's updates that depend on its own pre-root history become
/// pending, but can never be applied: the chain's genesis change is rejected
/// as rooted before the shallow root. This is the one lossy case; see
/// docs/shallow-snapshot-concurrency.md.
#[test]
fn concurrent_chain_rooted_before_shallow_root_can_never_merge() -> anyhow::Result<()> {
    let (a, _v_vv, _v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);
    let b_value = b.get_deep_value();

    // D never synced with A: d1 is a genesis change, d2 depends on d1. Both
    // are concurrent with F.
    let (_end1, _end2, d1, d2) = two_step_updates(LoroDoc::new(), 13, "d1", "d2")?;

    // d2's deps are unknown to B but not before the shallow root, so d2 is
    // parked as pending rather than rejected.
    let status = b.import(&d2)?;
    assert!(status.pending.is_some());
    assert_eq!(b.get_deep_value(), b_value);

    // d1 is a genesis change; B rejects it as rooted before the shallow root,
    // so the parked d2 can never be unlocked.
    let err = b.import(&d1).unwrap_err();
    assert!(matches!(
        err,
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    ));
    assert_eq!(b.get_deep_value(), b_value);
    assert!(b.get_map("map").get("d1").is_none());
    assert!(b.get_map("map").get("d2").is_none());

    Ok(())
}

/// Case 1b: updates causally after the shallow root apply normally.
#[test]
fn updates_causally_after_shallow_root_apply() -> anyhow::Result<()> {
    let (a, _v_vv, _v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);

    // C holds full history up to F and edits on top of it.
    let c = doc_at(&a, &f_frontiers)?;
    c.set_peer_id(5)?;
    c.get_map("map").insert("after_f", "yes")?;
    c.get_text("text").insert(0, "C:")?;
    c.commit();
    let c_updates = c.export(ExportMode::updates(&f_vv))?;

    let status = b.import(&c_updates)?;
    assert!(status.pending.is_none());
    // The shallow doc converges with a full-history doc that saw the same
    // updates.
    let full = from_snapshot(&a);
    full.import(&c_updates)?;
    assert_eq!(b.get_deep_value(), full.get_deep_value());
    // Importing post-root updates does not move the shallow root.
    assert!(b.is_shallow());
    assert_eq!(b.shallow_since_frontiers(), f_frontiers);

    Ok(())
}

/// Case 2: the reverse direction. Updates exported from the shallow doc apply
/// to a full-history doc, and importing the shallow doc's shallow snapshot
/// into a full-history doc transfers the retained history without making the
/// target shallow.
#[test]
fn shallow_doc_merges_back_into_full_history_doc() -> anyhow::Result<()> {
    let (a, _v_vv, _v_frontiers, f_vv, f_frontiers) = build_doc_a();
    let b = bootstrap_b(&a, &f_vv, &f_frontiers);

    // B edits on top of its shallow state.
    b.set_peer_id(7)?;
    b.get_map("map").insert("from_b", "b")?;
    b.get_list("list").insert(3, "l3")?;
    b.commit();

    // 2a: A' has full history and never saw the shallow snapshot. B's updates
    // (causally after F) apply normally.
    let a_prime = from_snapshot(&a);
    let b_updates = b.export(ExportMode::updates(&a_prime.oplog_vv()))?;
    let status = a_prime.import(&b_updates)?;
    assert!(status.pending.is_none());
    assert_eq!(a_prime.get_deep_value(), b.get_deep_value());
    assert!(!a_prime.is_shallow());

    // 2b: A'' has full history (more than the shallow root) and imports B's
    // shallow snapshot (re-exported at the same root F) directly. The snapshot
    // is routed through its retained changes, so A'' receives B's edits but
    // keeps its full history.
    let a_second = from_snapshot(&a);
    let b_shallow = b.export(ExportMode::shallow_snapshot(&f_frontiers))?;
    let status = a_second.import(&b_shallow)?;
    assert!(status.pending.is_none());
    assert_eq!(a_second.get_deep_value(), b.get_deep_value());
    assert!(!a_second.is_shallow());
    assert!(a_second.shallow_since_vv().iter().next().is_none());
    // Full history is still available: a checkout to V works on A'' while it
    // is rejected on B.
    assert!(a_second.checkout(&Frontiers::default()).is_ok());

    Ok(())
}

/// The change immediately concurrent with F must be rejected too: its deps
/// equal F's own deps, which have already been trimmed from the shallow DAG.
#[test]
fn update_concurrent_with_root_frontier_is_rejected() -> anyhow::Result<()> {
    let a = peer(1);
    a.get_map("m").insert("before", 1)?;
    a.commit();
    let v = a.oplog_frontiers();
    let vv = a.oplog_vv();
    a.get_map("m").insert("root", 2)?;
    a.commit();
    let f = a.oplog_frontiers();
    let b = from_shallow(&a, &f);
    let before = b.get_deep_value();
    let c = LoroDoc::from_snapshot(&a.export(ExportMode::snapshot_at(&v))?)?;
    c.set_peer_id(2)?;
    c.get_map("m").insert("concurrent", true)?;
    c.commit();
    let err = b.import(&c.export(ExportMode::updates(&vv))?).unwrap_err();
    assert!(matches!(
        err,
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    ));
    assert_eq!(b.get_deep_value(), before);
    assert_eq!(b.shallow_since_frontiers(), f);
    // Rejection leaves the doc usable for valid post-root updates.
    a.get_map("m").insert("after", 3)?;
    a.commit();
    let status = b.import(&a.export(ExportMode::updates(&b.oplog_vv()))?)?;
    assert!(status.pending.is_none());
    assert_eq!(b.get_deep_value(), a.get_deep_value());
    Ok(())
}

#[test]
fn shallow_snapshot_with_multiple_heads_imports_into_empty_doc() -> anyhow::Result<()> {
    for peers in 1..=12 {
        let peer_order: Vec<u64> = (1..=peers).collect();
        let source = doc_with_independent_text_heads(&peer_order);
        let frontiers = source.oplog_frontiers();
        assert_eq!(frontiers.len(), peers as usize);
        let expected = source.get_text("text").to_string();
        let shallow = source.export(ExportMode::shallow_snapshot(&frontiers))?;
        let state_only = source.export(ExportMode::state_only(Some(&frontiers)))?;

        let meta = LoroDoc::decode_import_blob_meta(&shallow, false)?;
        if peers == 1 {
            assert_eq!(meta.start_frontiers, frontiers);
        } else {
            assert!(meta.start_frontiers.is_empty());
        }
        assert_eq!(meta.partial_end_vv, source.oplog_vv());

        let nonempty = peer(100);
        nonempty.get_text("other").insert(0, "z")?;
        nonempty.commit();
        nonempty.import(&shallow)?;
        assert_eq!(nonempty.get_text("text").to_string(), expected);

        let state_only_target = LoroDoc::new();
        state_only_target.import(&state_only)?;
        assert_eq!(state_only_target.get_text("text").to_string(), expected);

        let empty = LoroDoc::new();
        let result = empty.import(&shallow);
        assert!(
            result.is_ok(),
            "{peers} independent heads should import into an empty doc, got {result:?}"
        );
        assert_eq!(empty.get_text("text").to_string(), expected);
        assert_eq!(empty.oplog_frontiers(), source.oplog_frontiers());
        assert_eq!(empty.state_frontiers(), source.state_frontiers());
        assert_eq!(empty.oplog_vv(), source.oplog_vv());
    }

    Ok(())
}

#[test]
fn shallow_snapshot_multi_head_root_is_order_independent_and_syncable() -> anyhow::Result<()> {
    let (source, root, before_root) = doc_with_shared_root(&[1, 2, 3, 4, 5]);
    let (reverse, reverse_root, _) = doc_with_shared_root(&[5, 4, 3, 2, 1]);
    assert_eq!(source.oplog_frontiers().len(), 5);
    assert_eq!(source.oplog_frontiers(), reverse.oplog_frontiers());
    assert_eq!(source.get_deep_value(), reverse.get_deep_value());
    assert_eq!(root, reverse_root);

    let shallow = source.export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))?;
    let reverse_shallow =
        reverse.export(ExportMode::shallow_snapshot(&reverse.oplog_frontiers()))?;
    let meta = LoroDoc::decode_import_blob_meta(&shallow, false)?;
    let reverse_meta = LoroDoc::decode_import_blob_meta(&reverse_shallow, false)?;
    assert_eq!(meta.start_frontiers, root);
    assert_eq!(reverse_meta.start_frontiers, root);
    assert_eq!(meta.partial_end_vv, source.oplog_vv());
    assert_eq!(reverse_meta.partial_end_vv, source.oplog_vv());

    let imported = LoroDoc::from_snapshot(&shallow)?;
    assert!(imported.is_shallow());
    assert_eq!(imported.shallow_since_frontiers(), root);
    assert_eq!(imported.oplog_frontiers(), source.oplog_frontiers());
    assert_eq!(imported.oplog_vv(), source.oplog_vv());
    assert_eq!(imported.get_deep_value(), source.get_deep_value());
    assert_eq!(
        imported.checkout(&before_root).unwrap_err(),
        LoroError::SwitchToVersionBeforeShallowRoot
    );

    imported.set_peer_id(200)?;
    let imported_text = imported.get_text("text");
    imported_text.insert(imported_text.len_unicode(), " shallow")?;
    imported.commit();
    send(&imported, &source);

    source.set_peer_id(201)?;
    let source_text = source.get_text("text");
    source_text.insert(source_text.len_unicode(), " full")?;
    source.commit();
    sync(&imported, &source);
    assert_eq!(imported.get_deep_value(), source.get_deep_value());
    assert_eq!(imported.oplog_frontiers(), source.oplog_frontiers());
    assert_eq!(imported.oplog_vv(), source.oplog_vv());
    assert_eq!(imported.shallow_since_frontiers(), root);

    Ok(())
}

fn assert_shallow_matches_full(doc: &LoroDoc, expected_root: &Frontiers) -> anyhow::Result<()> {
    let blob = doc.export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))?;
    let meta = LoroDoc::decode_import_blob_meta(&blob, false)?;
    assert_eq!(&meta.start_frontiers, expected_root);
    let imported = LoroDoc::from_snapshot(&blob)?;
    assert_eq!(&imported.shallow_since_frontiers(), expected_root);
    assert_eq!(imported.get_deep_value(), doc.get_deep_value());
    assert_eq!(imported.oplog_vv(), doc.oplog_vv());
    Ok(())
}

#[test]
fn shallow_snapshot_handles_partially_shared_and_merged_heads() -> anyhow::Result<()> {
    let base = peer(300);
    base.get_text("text").insert(0, "before")?;
    base.commit();
    base.get_text("text").insert(6, " root")?;
    base.commit();
    let root = base.oplog_frontiers();
    let base_snapshot = base.export(ExportMode::Snapshot)?;

    let shared = LoroDoc::from_snapshot(&base_snapshot)?;
    shared.set_peer_id(301)?;
    shared.get_text("text").insert(11, " shared")?;
    shared.commit();
    let shared_snapshot = shared.export(ExportMode::Snapshot)?;

    let fork_append = |snap: &[u8], peer_id: u64, suffix: &str| -> anyhow::Result<LoroDoc> {
        let d = LoroDoc::from_snapshot(snap)?;
        d.set_peer_id(peer_id)?;
        let t = d.get_text("text");
        t.insert(t.len_unicode(), suffix)?;
        d.commit();
        Ok(d)
    };
    let left = fork_append(&shared_snapshot, 302, " left")?;
    let right = fork_append(&shared_snapshot, 303, " right")?;
    let outside = fork_append(&base_snapshot, 304, " outside")?;

    let partial = LoroDoc::from_snapshot(&base_snapshot)?;
    send(&left, &partial);
    send(&right, &partial);
    send(&outside, &partial);
    assert_eq!(partial.oplog_frontiers().len(), 3);
    assert_shallow_matches_full(&partial, &root)?;

    let merged = LoroDoc::from_snapshot(&base_snapshot)?;
    send(&left, &merged);
    send(&right, &merged);
    merged.set_peer_id(305)?;
    let merged_text = merged.get_text("text");
    merged_text.insert(merged_text.len_unicode(), " merged")?;
    merged.commit();

    let merged_with_outside = LoroDoc::from_snapshot(&base_snapshot)?;
    send(&merged, &merged_with_outside);
    send(&outside, &merged_with_outside);
    assert_eq!(merged_with_outside.oplog_frontiers().len(), 2);
    assert_shallow_matches_full(&merged_with_outside, &root)?;

    Ok(())
}

fn schema_doc(id: u64) -> LoroDoc {
    let doc = peer(id);
    doc.get_map("meta").insert("schemaVersion", 1).unwrap();
    doc.commit();
    doc
}

// #1040: the same schema value written by a different peer cannot satisfy
// the tree creation's dependency on the original schema write.
#[test]
fn shallow_snapshot_requires_only_the_omitted_prefix() -> anyhow::Result<()> {
    let server = schema_doc(1);
    let prefix = server.export(ExportMode::all_updates())?;
    let client = peer(2);
    client.import(&prefix)?;
    let node = client.get_tree("nodes").create(TreeParentId::Root)?;
    client.commit();
    send(&client, &server);

    let heads = server.oplog_frontiers();
    assert_eq!(heads.len(), 1);
    let blob = server.export(ExportMode::shallow_snapshot(&heads))?;
    let pristine = peer(4);
    assert!(pristine.import(&blob)?.pending.is_none());
    assert_eq!(pristine.shallow_since_frontiers(), heads);
    assert_eq!(pristine.shallow_since_vv().get(&1), Some(&1));
    assert_eq!(pristine.get_deep_value(), server.get_deep_value());

    let target = schema_doc(3);
    let before = target.oplog_vv();
    for _ in 0..2 {
        assert_eq!(
            target.import(&blob).unwrap_err(),
            LoroError::ImportUpdatesThatDependsOnOutdatedVersion
        );
        assert_eq!(target.oplog_vv(), before);
        assert!(target.export_pending_updates()?.is_none());
    }

    // Supply just the omitted write. The root op must still come from the retry.
    target.import(&prefix)?;
    assert!(!target.oplog_vv().contains_key(&2));
    assert!(target.import(&blob)?.pending.is_none());
    assert_eq!(target.get_tree("nodes").nodes(), vec![node]);
    assert!(!target.is_shallow());
    assert!(target.oplog_vv().includes_vv(&before));
    target.get_text("text").insert(0, "local")?;
    server.get_text("text").insert(0, "remote")?;
    sync(&target, &server);
    assert_eq!(target.oplog_vv(), server.oplog_vv());
    assert_eq!(target.get_deep_value(), server.get_deep_value());
    Ok(())
}

#[test]
fn independent_heads_keep_the_full_history_for_a_concurrent_receiver() -> anyhow::Result<()> {
    let server = schema_doc(5);
    let client = schema_doc(6);
    let node = client.get_tree("nodes").create(TreeParentId::Root)?;
    client.commit();
    send(&client, &server);
    let heads = server.oplog_frontiers();
    assert_eq!(heads.len(), 2);
    let blob = server.export(ExportMode::shallow_snapshot(&heads))?;
    let meta = LoroDoc::decode_import_blob_meta(&blob, false)?;
    assert!(meta.start_frontiers.is_empty());
    assert!(meta.partial_start_vv.is_empty());
    for target in [peer(8), schema_doc(7)] {
        let before = target.oplog_vv();
        assert!(target.import(&blob)?.pending.is_none());
        assert_eq!(target.get_tree("nodes").nodes(), vec![node]);
        assert!(target.oplog_vv().includes_vv(&before));
        assert!(target.oplog_vv().includes_vv(&server.oplog_vv()));
    }
    Ok(())
}

#[test]
fn shared_root_multi_head_snapshot_fails_only_its_own_blob() -> anyhow::Result<()> {
    let (source, root, _) = doc_with_shared_root(&[1, 2]);
    let heads = source.oplog_frontiers();
    assert_eq!(heads.len(), 2);
    let blob = source.export(ExportMode::shallow_snapshot(&heads))?;
    assert_eq!(
        LoroDoc::decode_import_blob_meta(&blob, false)?.start_frontiers,
        root
    );
    let good = peer(4);
    good.get_map("other").insert("ok", true)?;
    let blobs = [blob, good.export(ExportMode::all_updates())?];
    let target = schema_doc(3);
    let detail = target.import_batch_detailed(&blobs)?;
    assert!(detail.rollback_error.is_none());
    assert!(matches!(
        detail.blobs.as_slice(),
        [
            ImportBlobOutcome::Failed(LoroError::ImportUpdatesThatDependsOnOutdatedVersion),
            ImportBlobOutcome::Imported(_)
        ]
    ));
    assert!(detail.status.pending.is_none());
    let ordinary = schema_doc(3);
    assert_eq!(
        ordinary.import_batch(&blobs).unwrap_err(),
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    );
    let expected = schema_doc(3);
    send(&good, &expected);
    for doc in [target, ordinary] {
        assert!(!doc.is_detached());
        assert!(doc.export_pending_updates()?.is_none());
        assert_eq!(doc.oplog_vv(), expected.oplog_vv());
        assert_eq!(doc.get_deep_value(), expected.get_deep_value());
        send(&source, &doc);
        assert_eq!(
            doc.get_text("text").to_string(),
            source.get_text("text").to_string()
        );
    }
    Ok(())
}

#[test]
fn receiver_cut_rejects_a_mixed_shallow_snapshot_atomically() -> anyhow::Result<()> {
    // X -> V -> F -> after
    //      \-> concurrent -> descendant
    let source = schema_doc(1);
    source.get_map("m").insert("v", 1)?;
    source.commit();
    let branch = from_snapshot(&source);
    branch.set_peer_id(2)?;
    branch.get_map("m").insert("concurrent", 1)?;
    branch.commit();
    branch.set_peer_id(6)?;
    branch.get_map("m").insert("descendant", 1)?;
    branch.commit();
    source.set_peer_id(3)?;
    source.get_map("m").insert("f", 1)?;
    source.commit();
    let target = from_shallow(&source, &source.oplog_frontiers());
    let before = target.oplog_vv();
    let state = target.get_deep_value();
    let events = common::EventCounter::subscribe(&target);
    source.set_peer_id(5)?;
    source.get_map("m").insert("after", 1)?;
    source.commit();
    let valid = source.export(ExportMode::updates(&before))?;
    send(&branch, &source);

    let blob = source.export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))?;
    let meta = LoroDoc::decode_import_blob_meta(&blob, false)?;
    assert!(before.includes_vv(&meta.partial_start_vv));
    assert_eq!(meta.partial_start_vv.get(&1), Some(&1));
    assert_eq!(target.shallow_since_vv().get(&1), Some(&2));
    for _ in 0..2 {
        assert_eq!(
            target.import(&blob).unwrap_err(),
            LoroError::ImportUpdatesThatDependsOnOutdatedVersion
        );
        assert_eq!(target.oplog_vv(), before);
        assert_eq!(target.get_deep_value(), state);
        assert!(target.export_pending_updates()?.is_none());
        assert_eq!(events.get(), 0);
    }
    // A separate valid blob in the same batch still applies.
    let updates_target = from_snapshot(&target);
    let detail = target.import_batch_detailed(&[blob, valid])?;
    assert!(matches!(
        detail.blobs.as_slice(),
        [
            ImportBlobOutcome::Failed(LoroError::ImportUpdatesThatDependsOnOutdatedVersion),
            ImportBlobOutcome::Imported(_)
        ]
    ));
    assert!(detail.status.pending.is_none());
    assert_eq!(events.get(), 1);

    // Ordinary updates keep their existing partial-success contract.
    let updates = source.export(ExportMode::updates(&before))?;
    assert_eq!(
        updates_target.import(&updates).unwrap_err(),
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    );
    assert_eq!(updates_target.oplog_vv(), target.oplog_vv());
    assert_eq!(updates_target.get_deep_value(), target.get_deep_value());
    Ok(())
}

#[test]
fn persisted_empty_roots_require_history_for_a_shallow_merge() -> anyhow::Result<()> {
    let source = schema_doc(1);
    source.get_map("meta").insert("later", 2)?;
    source.commit();
    let blob = source.export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))?;
    let fresh = peer(2);
    let handle = fresh.get_map("meta");
    assert!(fresh.import(&blob)?.pending.is_none());
    assert!(handle.get("later").is_some());

    let empty = peer(3);
    empty.get_map("meta");
    empty.get_text("empty");
    let saved = empty.export(ExportMode::Snapshot)?;
    let restored = LoroDoc::from_snapshot(&saved)?;
    let imported = peer(4);
    imported.import(&saved)?;
    for target in [empty, restored, imported] {
        let state = target.get_deep_value();
        assert_eq!(
            target.import(&blob).unwrap_err(),
            LoroError::ImportUpdatesThatDependsOnOutdatedVersion
        );
        assert!(target.oplog_vv().is_empty());
        assert_eq!(target.get_deep_value(), state);
        assert!(target.export_pending_updates()?.is_none());
        send(&source, &target);
        assert!(target.get_map("meta").get("later").is_some());
        assert_eq!(target.oplog_vv(), source.oplog_vv());
    }
    Ok(())
}
