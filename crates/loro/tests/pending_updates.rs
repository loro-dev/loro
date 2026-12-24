mod common;

use common::{deep_json, from_snapshot, from_updates, peer, EventCounter};
use loro::{ExportMode, IdSpan, LoroDoc, LoroError, VersionVector};

fn assert_no_pending(doc: &LoroDoc) -> anyhow::Result<()> {
    assert!(doc.export_pending_updates()?.is_none());
    Ok(())
}

fn restore_with_pending(doc: &LoroDoc) -> anyhow::Result<LoroDoc> {
    let pending = doc
        .export_pending_updates()?
        .expect("remote pending updates");
    let restored = from_snapshot(doc);
    let status = restored.import(&pending)?;
    assert!(status.success.is_empty());
    assert!(status.pending.is_some());
    Ok(restored)
}

fn text_ab_updates(base: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let source = peer(1);
    source.get_text("text").insert(0, base)?;
    source.commit();
    let base_snapshot = source.export(ExportMode::Snapshot)?;
    let base_vv = source.oplog_vv();

    source.get_text("text").insert(base.len(), "A")?;
    source.commit();
    let a = source.export(ExportMode::updates(&base_vv))?;
    let after_a = source.oplog_vv();
    source.get_text("text").insert(base.len() + 1, "B")?;
    source.commit();
    let b = source.export(ExportMode::updates(&after_a))?;
    Ok((base_snapshot, a, b))
}

#[test]
fn no_pending_updates_with_empty_or_applied_history() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    assert_no_pending(&doc)?;
    doc.get_text("text").insert(0, "committed")?;
    doc.commit();
    assert_no_pending(&doc)?;

    let restored = from_updates(&doc);
    assert_no_pending(&restored)?;
    Ok(())
}

#[test]
fn pending_child_is_visible_only_after_its_dependencies_arrive() -> anyhow::Result<()> {
    use loro::{ContainerTrait, LoroMap, LoroText};

    let src = peer(4);
    src.get_map("work").insert("title", "next")?;
    let dep = src.export(ExportMode::all_updates())?;
    let base = src.oplog_vv();
    let task = src
        .get_map("work")
        .insert_container("task", LoroMap::new())?;
    let creation = src.export(ExportMode::updates(&base))?;
    let middle = src.oplog_vv();
    let body = task.insert_container("body", LoroText::new())?;
    body.insert(0, "draft")?;
    src.commit();

    for json_first in [true, false] {
        let doc = LoroDoc::new();
        let first = if json_first {
            doc.import_json_updates(src.export_json_updates(&base, &middle)?)?
        } else {
            doc.import(&creation)?
        };
        assert!(first.pending.is_some());
        let second = if json_first {
            doc.import(&src.export(ExportMode::updates(&middle))?)?
        } else {
            doc.import_json_updates(src.export_json_updates(&middle, &src.oplog_vv())?)?
        };
        assert!(second.pending.is_some());
        for id in [task.id(), body.id()] {
            assert!(!doc.has_container(&id));
            assert!(doc.get_container(id).is_none());
        }
        let restored = restore_with_pending(&doc)?;
        for target in [doc, restored] {
            target.import(&dep)?;
            assert_no_pending(&target)?;
            assert_eq!(target.get_deep_value(), src.get_deep_value());
            assert_eq!(
                target.get_path_to_container(&body.id()),
                src.get_path_to_container(&body.id())
            );
        }
    }
    Ok(())
}

#[test]
fn pending_children_under_a_cold_mergeable_parent_survive_a_retry() -> anyhow::Result<()> {
    use loro::{ContainerTrait, LoroMap, MemoryBudget};

    let src = peer(7);
    let folder = src
        .get_map("m")
        .insert_container("folder", LoroMap::new())?;
    let tasks = folder.ensure_mergeable_map("tasks")?;
    tasks.insert("title", "old")?;
    src.commit();
    let snapshot = src.export(ExportMode::Snapshot)?;
    let shallow = src.export(ExportMode::shallow_snapshot(&src.oplog_frontiers()))?;
    let fork = src.fork();

    let base = src.oplog_vv();
    tasks.insert("title", "new")?;
    let dep = src.export(ExportMode::updates(&base))?;
    let before = src.oplog_vv();
    let task = tasks.insert_container("task", LoroMap::new())?;
    let creation = src.export(ExportMode::updates(&before))?;
    let middle = src.oplog_vv();
    let work = task.insert_container("work", LoroMap::new())?;
    src.commit();

    for doc in [
        LoroDoc::from_snapshot(&snapshot)?,
        LoroDoc::from_snapshot(&shallow)?,
        fork,
    ] {
        assert!(doc.import(&creation)?.pending.is_some());
        assert!(doc
            .import_json_updates(src.export_json_updates(&middle, &src.oplog_vv())?)?
            .pending
            .is_some());
        doc.set_memory_budget(MemoryBudget::new().with_max_doc_bytes(1));
        assert!(doc.import(&dep).unwrap_err().memory_limit_info().is_some());
        doc.set_memory_budget(MemoryBudget::default());
        assert_eq!(doc.oplog_vv(), base);
        for id in [task.id(), work.id()] {
            assert!(!doc.has_container(&id));
        }
        doc.import(&dep)?;
        doc.import(&creation)?;
        assert_no_pending(&doc)?;
        assert_eq!(doc.get_deep_value(), src.get_deep_value());
        assert_eq!(
            doc.get_path_to_container(&work.id()),
            src.get_path_to_container(&work.id())
        );
    }
    Ok(())
}

fn out_of_order_roundtrip(base: &str) -> anyhow::Result<()> {
    let (base_snapshot, a, b) = text_ab_updates(base)?;

    let doc = LoroDoc::new();
    doc.import(&base_snapshot)?;
    let status = doc.import(&b)?;
    assert!(status.success.is_empty());
    assert!(status.pending.is_some());
    assert_eq!(doc.get_text("text").to_string(), base);

    let vv = doc.oplog_vv();
    let frontiers = doc.oplog_frontiers();
    let state_frontiers = doc.state_frontiers();
    let events = EventCounter::subscribe(&doc);
    let sidecar = doc.export_pending_updates()?.unwrap();
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(doc.oplog_frontiers(), frontiers);
    assert_eq!(doc.state_frontiers(), state_frontiers);
    assert_eq!(doc.get_text("text").to_string(), base);
    assert_eq!(events.get(), 0);
    assert!(doc.export_pending_updates()?.is_some());

    // The ordinary exports keep their existing applied-history behavior.
    for replica in [from_snapshot(&doc), from_updates(&doc)] {
        replica.import(&a)?;
        assert_eq!(replica.get_text("text").to_string(), format!("{base}A"));
    }

    let restored = restore_with_pending(&doc)?;
    assert_eq!(restored.get_text("text").to_string(), base);
    // Saving a restored, still-pending document must keep the same information.
    let restored_again = restore_with_pending(&restored)?;
    assert_eq!(restored_again.get_text("text").to_string(), base);
    let repeated = restored_again.import(&sidecar)?;
    assert!(repeated.success.is_empty());
    assert!(repeated.pending.is_some());
    assert_eq!(restored_again.oplog_vv(), vv);

    for target in [&doc, &restored, &restored_again] {
        let status = target.import(&a)?;
        assert!(status.pending.is_none());
        assert_eq!(target.get_text("text").to_string(), format!("{base}AB"));
        assert_no_pending(target)?;
        target.import(&sidecar)?;
        target.import(&a)?;
        target.import(&b)?;
        assert_eq!(target.get_text("text").to_string(), format!("{base}AB"));
        assert_no_pending(target)?;
    }
    Ok(())
}

#[test]
fn out_of_order_pending_roundtrip_from_empty_document() -> anyhow::Result<()> {
    out_of_order_roundtrip("")
}

#[test]
fn out_of_order_pending_roundtrip_with_nonempty_base() -> anyhow::Result<()> {
    out_of_order_roundtrip("base|")
}

#[test]
fn overlapping_multiple_peer_pending_changes_resolve_in_stages() -> anyhow::Result<()> {
    let a = peer(10);
    for i in 0..3 {
        a.get_map("root").insert(&format!("a{i}"), i)?;
        a.commit();
    }
    let a0 = a.export(ExportMode::updates_in_range(vec![IdSpan::new(10, 0, 1)]))?;
    let a1 = a.export(ExportMode::updates_in_range(vec![IdSpan::new(10, 1, 2)]))?;
    let a2 = a.export(ExportMode::updates_in_range(vec![IdSpan::new(10, 2, 3)]))?;
    let a12 = a.export(ExportMode::updates_in_range(vec![IdSpan::new(10, 1, 3)]))?;

    let b = peer(20);
    b.import(&a0)?;
    b.get_map("root").insert("b0", 0)?;
    b.commit();
    let b0 = b.export(ExportMode::updates_in_range(vec![IdSpan::new(20, 0, 1)]))?;
    b.import(&a1)?;
    b.get_map("root").insert("b1", 1)?;
    b.commit();
    let b1 = b.export(ExportMode::updates_in_range(vec![IdSpan::new(20, 1, 2)]))?;

    let c = peer(30);
    c.import(&b.export(ExportMode::all_updates())?)?;
    c.get_map("root").insert("c0", 0)?;
    c.commit();
    let c0 = c.export(ExportMode::updates_in_range(vec![IdSpan::new(30, 0, 1)]))?;

    let doc = LoroDoc::new();
    for bytes in [&a2, &b1, &c0, &a12, &a2, &b1] {
        let status = doc.import(bytes)?;
        assert!(status.pending.is_some());
        assert!(status.success.is_empty());
    }
    assert_eq!(doc.oplog_vv(), VersionVector::default());
    let restored = restore_with_pending(&doc)?;
    // The sidecar has exact coverage even with duplicates and overlapping inputs.
    let initial_sidecar = restored.export_pending_updates()?.unwrap();
    let initial_meta = LoroDoc::decode_import_blob_meta(&initial_sidecar, true)?;
    assert_eq!(initial_meta.partial_start_vv.get(&10), Some(&1));
    assert_eq!(initial_meta.partial_end_vv.get(&10), Some(&3));
    assert_eq!(initial_meta.partial_start_vv.get(&20), Some(&1));
    assert_eq!(initial_meta.partial_end_vv.get(&20), Some(&2));
    assert_eq!(initial_meta.partial_start_vv.get(&30), Some(&0));
    assert_eq!(initial_meta.partial_end_vv.get(&30), Some(&1));

    restored.import(&a0)?;
    assert_eq!(restored.oplog_vv().get(&10), Some(&3));
    assert!(restored.oplog_vv().get(&20).is_none());
    let remaining = restored.export_pending_updates()?.unwrap();
    let remaining_meta = LoroDoc::decode_import_blob_meta(&remaining, true)?;
    assert!(remaining_meta.partial_end_vv.get(&10).is_none());
    assert_eq!(remaining_meta.partial_start_vv.get(&20), Some(&1));
    assert_eq!(remaining_meta.partial_end_vv.get(&30), Some(&1));
    // A new snapshot and sidecar can be saved halfway through dependency recovery.
    let restored_again = restore_with_pending(&restored)?;
    for target in [&restored, &restored_again] {
        target.import(&remaining)?;
        target.import(&b0)?;
        assert_no_pending(target)?;
        assert_eq!(target.oplog_vv().get(&10), Some(&3));
        assert_eq!(target.oplog_vv().get(&20), Some(&2));
        assert_eq!(target.oplog_vv().get(&30), Some(&1));
        let expected = serde_json::json!({"root": {
            "a0": 0, "a1": 1, "a2": 2, "b0": 0, "b1": 1, "c0": 0
        }});
        assert_eq!(deep_json(target), expected);
        target.import(&initial_sidecar)?;
        assert_no_pending(target)?;
    }
    Ok(())
}

#[test]
fn disjoint_pending_ranges_do_not_export_the_missing_gap() -> anyhow::Result<()> {
    let source = peer(1);
    for (i, letter) in ["A", "B", "C", "D"].into_iter().enumerate() {
        source.get_text("text").insert(i, letter)?;
        source.commit();
    }
    let updates = (0..4)
        .map(|counter| {
            source.export(ExportMode::updates_in_range(vec![IdSpan::new(
                1,
                counter,
                counter + 1,
            )]))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let doc = LoroDoc::new();
    doc.import(&updates[1])?;
    doc.import(&updates[3])?;
    let restored = restore_with_pending(&doc)?;
    restored.import(&updates[0])?;
    assert_eq!(restored.get_text("text").to_string(), "AB");
    assert_eq!(restored.oplog_vv().get(&1), Some(&2));
    let sidecar = restored.export_pending_updates()?.unwrap();
    let meta = LoroDoc::decode_import_blob_meta(&sidecar, true)?;
    assert_eq!(meta.partial_start_vv.get(&1), Some(&3));
    assert_eq!(meta.partial_end_vv.get(&1), Some(&4));
    let restored_again = restore_with_pending(&restored)?;
    assert_eq!(restored_again.get_text("text").to_string(), "AB");
    restored_again.import(&updates[2])?;
    assert_eq!(restored_again.get_text("text").to_string(), "ABCD");
    assert_no_pending(&restored_again)?;
    Ok(())
}

#[test]
fn local_uncommitted_operations_are_not_remote_pending() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    doc.get_text("text").insert(0, "local")?;
    let txn_len = doc.get_pending_txn_len();
    assert!(txn_len > 0);
    let vv = doc.oplog_vv();
    let frontiers = doc.state_frontiers();
    assert_no_pending(&doc)?;
    assert_eq!(doc.get_pending_txn_len(), txn_len);
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(doc.state_frontiers(), frontiers);
    doc.commit();
    assert_eq!(doc.get_text("text").to_string(), "local");
    Ok(())
}

#[test]
fn export_remote_pending_does_not_commit_a_local_transaction() -> anyhow::Result<()> {
    let (_, a, b) = text_ab_updates("")?;

    let doc = peer(2);
    doc.import(&b)?;
    doc.get_map("local").insert("draft", "uncommitted")?;
    let txn_len = doc.get_pending_txn_len();
    let vv = doc.oplog_vv();
    let state_frontiers = doc.state_frontiers();
    let oplog_frontiers = doc.oplog_frontiers();
    assert!(txn_len > 0);
    let sidecar = doc.export_pending_updates()?.unwrap();
    assert_eq!(doc.get_pending_txn_len(), txn_len);
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(doc.state_frontiers(), state_frontiers);
    assert_eq!(doc.oplog_frontiers(), oplog_frontiers);
    let restored = LoroDoc::new();
    restored.import(&sidecar)?;
    restored.import(&a)?;
    assert_eq!(restored.get_text("text").to_string(), "AB");
    assert!(restored.get_map("local").get("draft").is_none());
    doc.commit();
    assert_eq!(doc.get_pending_txn_len(), 0);
    assert!(doc.get_map("local").get("draft").is_some());
    doc.import(&a)?;
    assert_eq!(doc.get_text("text").to_string(), "AB");
    assert_no_pending(&doc)?;
    Ok(())
}

#[test]
fn exporting_pending_preserves_detached_state() -> anyhow::Result<()> {
    let (base, a, b) = text_ab_updates("base|")?;

    let doc = LoroDoc::new();
    doc.import(&base)?;
    doc.detach();
    doc.import(&b)?;
    let vv = doc.oplog_vv();
    let state_frontiers = doc.state_frontiers();
    let sidecar = doc.export_pending_updates()?.unwrap();
    assert!(doc.is_detached());
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(doc.state_frontiers(), state_frontiers);
    assert_eq!(doc.get_text("text").to_string(), "base|");
    doc.import(&a)?;
    assert!(doc.is_detached());
    assert_eq!(doc.get_text("text").to_string(), "base|");
    assert_no_pending(&doc)?;
    doc.try_checkout_to_latest().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "base|AB");

    let restored = LoroDoc::new();
    restored.import(&base)?;
    restored.import(&sidecar)?;
    restored.import(&a)?;
    assert_eq!(restored.get_text("text").to_string(), "base|AB");
    assert_no_pending(&restored)?;
    Ok(())
}

#[test]
fn shallow_snapshot_and_pending_sidecar_restore_post_root_updates() -> anyhow::Result<()> {
    let source = peer(1);
    source.get_text("text").insert(0, "old|")?;
    source.commit();
    source.get_text("text").insert(4, "root|")?;
    source.commit();
    let root = source.oplog_frontiers();
    let root_vv = source.oplog_vv();
    let shallow = source.export(ExportMode::shallow_snapshot(&root))?;
    source.get_text("text").insert(9, "A")?;
    source.commit();
    let a = source.export(ExportMode::updates(&root_vv))?;
    let after_a = source.oplog_vv();
    source.get_text("text").insert(10, "B")?;
    source.commit();
    let b = source.export(ExportMode::updates(&after_a))?;

    let doc = LoroDoc::from_snapshot(&shallow)?;
    assert!(doc.import(&b)?.pending.is_some());
    let sidecar = doc.export_pending_updates()?.unwrap();
    let saved_snapshot = doc.export(ExportMode::Snapshot)?;
    let ordinary = LoroDoc::from_snapshot(&saved_snapshot)?;
    ordinary.import(&a)?;
    assert_eq!(ordinary.get_text("text").to_string(), "old|root|A");
    let restored = LoroDoc::from_snapshot(&saved_snapshot)?;
    for target in [&doc, &restored] {
        assert!(target.is_shallow());
        assert_eq!(target.shallow_since_frontiers(), root);
        assert!(target.import(&sidecar)?.pending.is_some());
        assert_eq!(target.get_text("text").to_string(), "old|root|");
        assert!(target.import(&a)?.pending.is_none());
        assert_eq!(target.get_deep_value(), source.get_deep_value());
        assert_eq!(target.oplog_vv(), source.oplog_vv());
        assert_eq!(target.shallow_since_frontiers(), root);
        assert_no_pending(target)?;
        target.import(&sidecar)?;
        assert_eq!(target.get_text("text").to_string(), "old|root|AB");
        assert_no_pending(target)?;
    }
    Ok(())
}

#[test]
fn pending_sidecar_preserves_rejection_of_dependencies_before_shallow_root() -> anyhow::Result<()> {
    let source = peer(1);
    source.get_map("map").insert("before", 1)?;
    source.commit();
    let before = source.export(ExportMode::Snapshot)?;
    let before_vv = source.oplog_vv();
    source.get_map("map").insert("root", 2)?;
    source.commit();
    let root = source.oplog_frontiers();
    let shallow = source.export(ExportMode::shallow_snapshot(&root))?;

    let fork = LoroDoc::from_snapshot(&before)?;
    fork.set_peer_id(2)?;
    fork.get_map("map").insert("concurrent", true)?;
    fork.commit();
    let concurrent = fork.export(ExportMode::updates(&before_vv))?;
    let pending_doc = LoroDoc::new();
    assert!(pending_doc.import(&concurrent)?.pending.is_some());
    let sidecar = pending_doc.export_pending_updates()?.unwrap();
    let doc = LoroDoc::from_snapshot(&shallow)?;
    let state = doc.get_deep_value();
    let vv = doc.oplog_vv();
    let err = doc.import(&sidecar).unwrap_err();
    assert!(matches!(
        err,
        LoroError::ImportUpdatesThatDependsOnOutdatedVersion
    ));
    assert_eq!(doc.get_deep_value(), state);
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(doc.shallow_since_frontiers(), root);
    assert_no_pending(&doc)?;
    // The sidecar has not invented the trimmed predecessor or consumed its source.
    assert!(pending_doc.export_pending_updates()?.is_some());
    pending_doc.import(&before)?;
    assert_eq!(pending_doc.get_deep_value(), fork.get_deep_value());
    assert_no_pending(&pending_doc)?;
    // The shallow replica remains usable for a valid post-root update.
    source.get_map("map").insert("after", 3)?;
    source.commit();
    doc.import(&source.export(ExportMode::updates(&vv))?)?;
    assert_eq!(doc.get_deep_value(), source.get_deep_value());
    Ok(())
}
