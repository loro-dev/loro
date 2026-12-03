use std::sync::{
    atomic::{self, AtomicUsize},
    Arc, Mutex,
};

use loro::{
    undo::UndoItemMeta, ContainerTrait as _, ExportMode, Frontiers, LoroDoc, LoroError, LoroList,
    LoroMap, LoroResult, LoroText, LoroValue, StyleConfigMap, ToJson, UndoManager,
};
use loro_internal::{configure::StyleConfig, id::ID, loro::CommitOptions};
use serde_json::json;
use tracing::{debug_span, info_span};

mod noop_history_boundaries {
    use super::*;

    fn send(from: &LoroDoc, to: &LoroDoc) -> LoroResult<()> {
        to.import_with(&from.export(ExportMode::all_updates())?, "import")?;
        Ok(())
    }

    fn pair() -> LoroResult<(LoroDoc, LoroDoc)> {
        let a = LoroDoc::new();
        a.set_peer_id(1)?;
        a.get_movable_list("list").insert(0, 1)?;
        a.get_movable_list("list").insert(1, 2)?;
        a.commit();
        let b = LoroDoc::new();
        b.set_peer_id(2)?;
        send(&a, &b)?;
        Ok((a, b))
    }

    fn undo_keeps_earlier_item(parent: bool) -> LoroResult<()> {
        let (a, b) = pair()?;
        let mut undo = UndoManager::new(&a);
        undo.set_merge_interval(0);
        undo.add_exclude_origin_prefix("import");
        if parent {
            let child = a
                .get_map("root")
                .insert_container("prior", LoroMap::new())?;
            child.insert("value", 42)?;
        } else {
            a.get_map("root").insert("prior", 42)?;
        }
        a.commit();
        a.get_movable_list("list").insert(0, 0)?;
        a.commit();
        send(&a, &b)?;
        // Identity-aware undo follows moved insertions. A remote deletion is
        // still a genuine no-op and must consume only this history item.
        b.get_movable_list("list").delete(0, 1)?;
        b.commit();
        send(&b, &a)?;

        // The inserted element is gone, so its item would change nothing.
        // It stays on the stack until an undo meets it: that call skips it
        // and undoes the earlier edit (context/undo-history-boundaries.md,
        // "Dead steps are skipped").
        let before = a.get_deep_value();
        assert_eq!(undo.undo_count(), 2);
        assert!(undo.can_undo());
        assert_eq!(undo.redo_count(), 0);
        assert_eq!(
            a.get_movable_list("list").get_value().to_json_value(),
            json!([1, 2])
        );

        assert!(undo.undo()?);
        assert!(a.get_map("root").get("prior").is_none());
        assert!(!undo.can_undo());
        assert!(undo.redo()?);
        assert_eq!(a.get_deep_value(), before);
        send(&a, &b)?;
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        Ok(())
    }

    #[test]
    fn undo_skips_a_dead_item_and_undoes_the_earlier_map_edit() -> LoroResult<()> {
        undo_keeps_earlier_item(false)
    }

    #[test]
    fn undo_skips_a_dead_item_and_undoes_the_earlier_parent_creation() -> LoroResult<()> {
        undo_keeps_earlier_item(true)
    }

    /// An item that cannot be judged without reading history (text marks are
    /// not recorded) is never skipped. When remote edits leave it with no
    /// effect, undo performs it alone and returns `false`: the parent
    /// creation before it is not undone in the same call (#1183).
    #[test]
    fn undo_noop_keeps_earlier_parent_creation() -> LoroResult<()> {
        let a = LoroDoc::new();
        a.set_peer_id(1)?;
        a.get_text("text").insert(0, "hello")?;
        a.commit();
        let b = LoroDoc::new();
        b.set_peer_id(2)?;
        send(&a, &b)?;
        let mut undo = UndoManager::new(&a);
        undo.set_merge_interval(0);
        a.get_map("root")
            .insert_container("prior", LoroMap::new())?
            .insert("value", 42)?;
        a.commit();
        a.get_text("text").mark(0..5, "bold", true)?;
        a.commit();
        send(&a, &b)?;
        b.get_text("text").delete(0, 5)?;
        b.commit();
        send(&b, &a)?;

        let before = a.get_deep_value();
        let version = a.oplog_vv();
        assert_eq!(undo.undo_count(), 2);
        assert!(!undo.undo()?);
        assert_eq!(
            a.get_deep_value(),
            before,
            "undo crossed into the earlier item"
        );
        assert_eq!(a.oplog_vv(), version);
        assert_eq!(undo.undo_count(), 1);
        assert_eq!(undo.redo_count(), 0);
        assert!(undo.undo()?);
        assert!(a.get_map("root").get("prior").is_none());
        assert!(!undo.can_undo());
        assert!(undo.redo()?);
        assert_eq!(a.get_deep_value(), before);
        Ok(())
    }

    #[test]
    fn redo_skips_a_dead_item_and_redoes_the_later_parent_creation() -> LoroResult<()> {
        let (a, b) = pair()?;
        let mut undo = UndoManager::new(&a);
        undo.set_merge_interval(0);
        undo.add_exclude_origin_prefix("import");
        a.get_movable_list("list").mov(0, 1)?;
        a.commit();
        a.get_map("root")
            .insert_container("parent", LoroMap::new())?;
        a.commit();
        assert!(undo.undo()?);
        assert!(undo.undo()?);
        assert_eq!(undo.redo_count(), 2);

        send(&a, &b)?;
        // The next redo moves the same identity. Deleting it remotely leaves
        // that redo ineffective without touching the later parent creation.
        b.get_movable_list("list").delete(0, 1)?;
        b.commit();
        send(&b, &a)?;
        // The element the next redo would move is gone. That redo item
        // stays on the stack; the redo call skips it and redoes the parent
        // creation.
        let before = a.get_deep_value();
        assert_eq!(undo.redo_count(), 2);
        assert!(undo.can_redo());
        assert_eq!(undo.undo_count(), 0);
        assert_eq!(
            a.get_movable_list("list").get_value().to_json_value(),
            json!([2])
        );
        assert!(undo.redo()?);
        assert!(a.get_map("root").get("parent").is_some());
        assert!(!undo.can_redo());
        assert!(undo.undo()?);
        assert_eq!(a.get_deep_value(), before);
        send(&a, &b)?;
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        Ok(())
    }
}

#[test]
fn basic_list_undo_insertion() -> Result<(), LoroError> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let list = doc.get_list("list");
    list.push("12")?;
    doc.commit();
    list.push("34")?;
    doc.commit();
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": ["12", "34"]
        })
    );
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": ["12"]
        })
    );
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": []
        })
    );

    Ok(())
}

#[test]
fn undo_records_first_local_commit_after_shallow_snapshot_import() -> LoroResult<()> {
    fn assert_first_post_import_commit_is_undoable(name: &str, bytes: Vec<u8>) -> LoroResult<()> {
        let doc = LoroDoc::new();
        doc.set_peer_id(2)?;
        let mut undo = UndoManager::new(&doc);

        doc.import(&bytes)?;
        let before = doc.get_deep_value().to_json_value();
        doc.get_text("t").insert(0, "x")?;
        doc.commit();

        assert!(
            undo.can_undo(),
            "first local commit after {name} import should be undoable"
        );
        assert!(undo.undo()?, "undo should execute after {name} import");
        assert_eq!(doc.get_deep_value().to_json_value(), before);
        Ok(())
    }

    let source = LoroDoc::new();
    source.set_peer_id(1)?;
    source.get_text("t").insert(0, "synced text")?;
    source.commit();

    assert_first_post_import_commit_is_undoable(
        "full snapshot",
        source.export(ExportMode::Snapshot)?,
    )?;
    assert_first_post_import_commit_is_undoable(
        "shallow snapshot at genesis",
        source.export(ExportMode::shallow_snapshot(&Frontiers::default()))?,
    )?;
    assert_first_post_import_commit_is_undoable(
        "shallow snapshot at tip",
        source.export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))?,
    )?;

    let source = LoroDoc::new();
    source.set_peer_id(1)?;
    source.get_text("t").insert(0, "synced text")?;
    source.commit();
    let non_tip_anchor = source.oplog_frontiers();
    source.get_text("t").insert(11, " second")?;
    source.commit();
    assert_first_post_import_commit_is_undoable(
        "shallow snapshot at non-tip",
        source.export(ExportMode::shallow_snapshot(&non_tip_anchor))?,
    )?;

    Ok(())
}

#[test]
fn basic_list_undo_deletion() -> Result<(), LoroError> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let list = doc.get_list("list");
    let mut undo = UndoManager::new(&doc);
    list.push("12")?; // op 0
    doc.commit();
    list.push("34")?; // op 1
    doc.commit();
    list.delete(1, 1)?; // op 2
    doc.commit();
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": ["12"]
        })
    );
    undo.undo()?; // op 3
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": ["12", "34"]
        })
    );

    // Now, to undo "34" correctly we need to include the latest change
    // If we only undo op 1, op 3 will create "34" again.
    undo.undo()?; // op 4
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "list": ["12"]
        })
    );

    assert_eq!(doc.oplog_frontiers().as_single().unwrap().counter, 4);

    Ok(())
}

#[test]
fn basic_map_undo() -> Result<(), LoroError> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    doc_a.get_map("map").insert("a", "a")?;
    doc_a.commit();
    doc_a.get_map("map").insert("b", "b")?;
    doc_a.commit();
    doc_a.get_map("map").delete("a")?;
    doc_a.commit();
    undo.undo()?; // op 3
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {"a": "a", "b": "b"}})
    );

    undo.undo()?; // op 4
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {"a": "a"}})
    );

    undo.undo()?; // op 5
    assert_eq!(doc_a.get_deep_value().to_json_value(), json!({"map": {}}));

    // Redo
    undo.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {
            "a": "a"
        }})
    );

    // Redo
    undo.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {
            "a": "a",
            "b": "b"
        }})
    );

    // Redo
    undo.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {
            "b": "b"
        }})
    );

    Ok(())
}

#[test]
fn map_collaborative_undo() -> Result<(), LoroError> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    doc_a.get_map("map").insert("a", "a")?;
    doc_a.commit();

    let doc_b = LoroDoc::new();
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    doc_b.get_map("map").insert("b", "b")?;
    doc_b.commit();

    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    undo.undo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {"b": "b"}})
    );
    Ok(())
}

#[test]
fn map_container_undo() -> Result<(), LoroError> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let map = doc.get_map("map");
    let text = map.insert_container("text", LoroText::new())?; // op 0
    doc.commit();
    text.insert(0, "T")?; // op 1
    doc.commit();
    map.insert("number", 0)?; // op 2
    doc.commit();
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"map": {"text": "T"}})
    );
    undo.undo()?;
    undo.undo()?;
    assert_eq!(doc.get_deep_value().to_json_value(), json!({"map": {}}));
    undo.redo()?;
    undo.redo()?;
    undo.redo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"map": {"text": "T", "number": 0}})
    );
    Ok(())
}

/// This test case matches the example given here
///
/// [PLF23] Extending Automerge: Undo, Redo, and Move
/// Leo Stewen, Martin Kleppmann, Liangrun Da
/// https://youtu.be/uP7AKExkMGU?si=TR2JHRdmAitOVaMw&t=768
///
///
///      ┌─A-Set───┐ ┌─B-set   ┌──A-undo   ┌─A-redo
///      │         │ │     │   │        │  │      │
///      │         │ │     │   │        │  │      │
///      │         ▼ │     ▼   │        ▼  │      ▼
/// ┌────┴────┐ ┌────┴─┐ ┌─────┴──┐ ┌──────┴┐ ┌──────┐
/// │         │ │      │ │        │ │       │ │      │
/// │  Black  │ │ Red  │ │  Green │ │ Black │ │Green │
/// │         │ │      │ │        │ │       │ │      │
/// └─────────┘ └──────┘ └────────┘ └───────┘ └──────┘
///
/// It's also how the following products implement undo/redo
/// - Google Sheet
/// - Google Slides
/// - Figma
/// - Microsoft Powerpoint
/// - Excel
#[test]
fn one_register_collaborative_undo() -> Result<(), LoroError> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    doc_a.get_map("map").insert("color", "black")?;
    sync(&doc_a, &doc_b);
    let mut undo = UndoManager::new(&doc_a);
    doc_a.get_map("map").insert("color", "red")?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);
    doc_b.get_map("map").insert("color", "green")?;
    sync(&doc_a, &doc_b);
    undo.record_new_checkpoint()?;
    // B's later write wins the register, so A's undo leaves it alone: undo
    // cannot revert changes made by other peers. This used to write "black"
    // back over "green" (context/undo-log.md, "Which ops an undo may revert").
    undo.undo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {"color": "green"}})
    );
    undo.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({"map": {"color": "green"}})
    );
    Ok(())
}

fn sync(a: &LoroDoc, b: &LoroDoc) {
    let updates = b.export(ExportMode::updates(&a.oplog_vv())).unwrap();
    a.import(&updates).unwrap();
    let updates = a.export(ExportMode::updates(&b.oplog_vv())).unwrap();
    b.import(&updates).unwrap();
}

#[test]
fn undo_id_span_that_contains_remote_deps_inside() -> Result<(), LoroError> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo_a = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;

    //                                      ┌──────────────┐
    //                                      │              │
    // Op from B            ┌───────────────┤  Delete "A"  │◄─────────────────────┐
    //                      │               │  Insert "B"  │                      │
    //                      │               │              │                      │
    //                      │               └──────────────┘                      │
    //                      │                                                     │
    //                      ▼                                                     │
    //             ┌────────────────┐       ┌──────────────────┐          ┌───────┴──────────┐
    //             │                │       │                  │          │                  │
    // Ops from A  │   Insert "A"   │◄──────┤ Insert " rules"  │◄─────────┤   Insert "."     │
    //             │                │       │                  │          │                  │
    //             └────────────────┘       └──────────────────┘          └──────────────────┘

    doc_a.get_text("text").insert(0, "A")?;
    sync(&doc_a, &doc_b);
    doc_b.get_text("text").insert(0, "B")?;
    doc_b.get_text("text").delete(1, 1)?;
    doc_a.get_text("text").insert(1, " rules")?;
    sync(&doc_a, &doc_b);
    doc_a.get_text("text").insert(7, ".")?;
    //                                     ┌──────────────┐
    //                                     │              │
    //  Op from B          ┌───────────────┤  Delete "A"  │◄─────────────────────┐
    //  should not be      │               │  Insert "B"  │                      │
    //  undone             │               │              │                      │
    //                     │               ├──────────────┤                      │
    //        ┌────────────┴───────────────┴──────────────┴──────────────────────┼──────────────┐
    //        │            │                                                     │              │
    //        │   ┌────────────────┐       ┌──────────────────┐          ┌───────┴──────────┐   │
    //        │   │                │       │                  │          │                  │   │
    //  Undo  │   │   Insert "A"   │◄──────┤ Insert " rules"  │◄─────────┤   Insert "."     │   │
    // These  │   │                │       │                  │          │                  │   │
    //        │   └────────────────┘       └──────────────────┘          └──────────────────┘   │
    //        │                                                                                 │
    //        └─────────────────────────────────────────────────────────────────────────────────┘
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "B rules."
        })
    );
    while undo_a.can_undo() {
        assert!(undo_a.undo_count() > 0);
        undo_a.undo()?;
    }
    assert_eq!(undo_a.undo_count(), 0);
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "B"
        })
    );
    assert_eq!(doc_a.oplog_frontiers().as_single().unwrap().counter, 14);
    Ok(())
}

#[test]
fn undo_id_span_that_contains_remote_deps_inside_many_times() -> Result<(), LoroError> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;

    const TIMES: usize = 10;
    // Replay 10 times
    for _ in 0..TIMES {
        doc_a.get_text("text").insert(0, "A")?;
        sync(&doc_a, &doc_b);
        doc_b.get_text("text").insert(0, "B")?;
        doc_b.get_text("text").delete(1, 1)?;
        doc_a.get_text("text").insert(1, " rules")?;
        sync(&doc_a, &doc_b);
        doc_a.get_text("text").insert(7, ".")?;
    }

    // Undo all ops from A
    while undo.can_undo() {
        assert!(undo.undo_count() > 0);
        undo.undo()?;
    }
    assert_eq!(undo.undo_count(), 0);
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "B".repeat(TIMES )
        })
    );
    Ok(())
}

#[test]
fn undo_manager() -> Result<(), LoroError> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    doc.get_text("text").insert(0, "123")?;
    undo.record_new_checkpoint()?;
    doc.get_text("text").insert(3, "456")?;
    undo.record_new_checkpoint()?;
    doc.get_text("text").insert(6, "789")?;
    undo.record_new_checkpoint()?;
    for i in 0..10 {
        info_span!("round", i).in_scope(|| {
            assert_eq!(doc.get_text("text").to_string(), "123456789");
            undo.undo()?;
            assert_eq!(doc.get_text("text").to_string(), "123456");
            undo.undo()?;
            assert_eq!(doc.get_text("text").to_string(), "123");
            undo.undo()?;
            assert_eq!(doc.get_text("text").to_string(), "");
            undo.redo()?;
            assert_eq!(doc.get_text("text").to_string(), "123");
            undo.redo()?;
            assert_eq!(doc.get_text("text").to_string(), "123456");
            undo.redo()?;
            assert_eq!(doc.get_text("text").to_string(), "123456789");
            Ok::<(), loro::LoroError>(())
        })?;
    }

    Ok(())
}

#[test]
fn undo_manager_with_sub_container() -> Result<(), LoroError> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let map = doc.get_list("list").insert_container(0, LoroMap::new())?;
    undo.record_new_checkpoint()?;
    let text = map.insert_container("text", LoroText::new())?;
    undo.record_new_checkpoint()?;
    text.insert(0, "123")?;
    undo.record_new_checkpoint()?;
    for i in 0..10 {
        info_span!("round", ?i).in_scope(|| {
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{
                        "text": "123"
                    }]
                })
            );
            undo.undo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{
                        "text": ""
                    }]
                })
            );
            undo.undo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{}]
                })
            );
            undo.undo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": []
                })
            );
            undo.redo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{}]
                })
            );
            undo.redo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{
                        "text": ""
                    }]
                })
            );
            undo.redo()?;
            assert_eq!(
                doc.get_deep_value().to_json_value(),
                json!({
                    "list": [{
                        "text": "123"
                    }]
                })
            );

            Ok::<(), loro::LoroError>(())
        })?;
    }

    Ok::<(), loro::LoroError>(())
}

#[test]
fn test_undo_container_deletion() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);

    let map = doc.get_map("map");
    let text = map.insert_container("text", LoroText::new())?;
    undo.record_new_checkpoint()?;
    text.insert(0, "T")?;
    undo.record_new_checkpoint()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"map": {"text": "T"}})
    );
    map.delete("text")?;
    assert_eq!(doc.get_deep_value().to_json_value(), json!({"map": {}}));
    undo.record_new_checkpoint()?;
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"map": {"text": "T"}})
    );
    undo.redo()?;
    assert_eq!(doc.get_deep_value().to_json_value(), json!({"map": {}}));
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"map": {"text": "T"}})
    );
    undo.redo()?;
    assert_eq!(doc.get_deep_value().to_json_value(), json!({"map": {}}));
    doc.commit();
    Ok(())
}

#[test]
fn test_richtext_checkout() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let text = doc.get_text("text");
    text.insert(0, "Hello")?; // op 0-5
    text.mark(0..5, "bold", true)?; // op 5-7
    text.unmark(0..5, "bold")?; // op 7-9
    text.delete(0, 5)?;
    doc.commit();

    let _g = doc.subscribe_root(Arc::new(|event| {
        dbg!(&event);
        let t = event.events[0].diff.as_text().unwrap();
        let i = t[0].as_insert().unwrap();
        let style = i.1.as_ref().unwrap().get("bold").unwrap();
        assert_eq!(style, &LoroValue::Bool(true));
    }));
    doc.checkout(&ID::new(1, 6).into())?;
    assert_eq!(
        text.get_richtext_value().to_json_value(),
        json!([{"insert": "Hello", "attributes": {"bold": true}}])
    );
    Ok(())
}

#[test]
fn undo_richtext_editing() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let text = doc.get_text("text");
    text.insert(0, "Hello")?;
    undo.record_new_checkpoint()?;
    text.mark(0..5, "bold", true)?;
    undo.record_new_checkpoint()?;
    assert_eq!(
        text.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Hello", "attributes": {"bold": true}}
        ])
    );
    for i in 0..10 {
        debug_span!("round", i).in_scope(|| {
            undo.undo()?;
            assert_eq!(
                text.get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello", }
                ])
            );
            undo.undo()?;
            assert_eq!(text.get_richtext_value().to_json_value(), json!([]));
            debug_span!("redo 1").in_scope(|| {
                undo.redo().unwrap();
            });
            assert_eq!(
                text.get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello", }
                ])
            );
            debug_span!("redo 2").in_scope(|| {
                undo.redo().unwrap();
            });
            assert_eq!(
                text.get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello", "attributes": {"bold": true}}
                ])
            );

            Ok::<(), loro::LoroError>(())
        })?;
    }
    Ok(())
}

#[test]
fn undo_richtext_editing_collab() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    doc_a.get_text("text").insert(0, "A fox jumped")?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);
    doc_b.get_text("text").mark(2..12, "italic", true)?;
    sync(&doc_a, &doc_b);
    doc_a.get_text("text").mark(0..5, "bold", true)?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);
    assert_eq!(
        doc_a.get_text("text").get_richtext_value().to_json_value(),
        json!([
            {"insert": "A ", "attributes": {"bold": true}},
            {"insert": "fox", "attributes": {"bold": true, "italic": true}},
            {"insert": " jumped", "attributes": {"italic": true}}
        ])
    );
    for _ in 0..10 {
        undo.undo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "A " },
                {"insert": "fox jumped", "attributes": {"italic": true}}
            ])
        );
        // FIXME: right now redo/undo like this is wasteful
        undo.redo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "A ", "attributes": {"bold": true}},
                {"insert": "fox", "attributes": {"bold": true, "italic": true}},
                {"insert": " jumped", "attributes": {"italic": true}}
            ])
        );
    }

    Ok(())
}

#[test]
fn undo_richtext_conflict_set_style() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut config = StyleConfigMap::new();
    config.insert(
        "color".into(),
        StyleConfig {
            expand: loro::ExpandType::After,
        },
    );
    doc_a.config_text_style(config.clone());
    let mut undo = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.config_text_style(config.clone());
    doc_b.set_peer_id(2)?;

    doc_a.get_text("text").insert(0, "A fox jumped")?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);
    doc_b.get_text("text").mark(2..12, "color", "red")?;
    sync(&doc_a, &doc_b);
    doc_a.get_text("text").mark(0..5, "color", "green")?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);
    assert_eq!(
        doc_a.get_text("text").get_richtext_value().to_json_value(),
        json!([
            {"insert": "A fox", "attributes": {"color": "green"}},
            {"insert": " jumped", "attributes": {"color": "red"}}
        ])
    );
    for _ in 0..10 {
        undo.undo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "A " },
                {"insert": "fox jumped", "attributes": {"color": "red"}}
            ])
        );
        undo.undo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([])
        );
        undo.redo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "A " },
                {"insert": "fox jumped", "attributes": {"color": "red"}}
            ])
        );
        undo.redo()?;
        assert_eq!(
            doc_a.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "A fox", "attributes": {"color": "green"}},
                {"insert": " jumped", "attributes": {"color": "red"}}
            ])
        );
    }

    Ok(())
}

#[test]
fn undo_text_collab_delete() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    doc_a.get_text("text").insert(0, "A ")?;
    undo.record_new_checkpoint()?;
    doc_a.get_text("text").insert(2, "fox ")?;
    undo.record_new_checkpoint()?;
    doc_a.get_text("text").insert(6, "jumped")?;
    undo.record_new_checkpoint()?;
    sync(&doc_a, &doc_b);

    doc_b.get_text("text").delete(2, 4)?;
    sync(&doc_a, &doc_b);
    doc_a.get_text("text").insert(0, "123!")?;
    undo.record_new_checkpoint()?;
    for round in 0..3 {
        assert_eq!(doc_a.get_text("text").to_string(), "123!A jumped");
        undo.undo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "A jumped");
        undo.undo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "A ");
        // In the first round the item of the remotely deleted "fox " is
        // still on the stack: the next undo skips it.
        assert_eq!(undo.undo_count(), if round == 0 { 2 } else { 1 });
        undo.undo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "");
        undo.redo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "A ");
        undo.redo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "A jumped");
        undo.redo()?;
        assert_eq!(doc_a.get_text("text").to_string(), "123!A jumped");
    }
    Ok(())
}

///
///                  ┌────────────┐        ┌────────────┐     ┌────────────┐
///                  │            │        │            │     │            │
///    Ops From B    │     A_     │◀──┬────│    fox     │ ◀─┬─│  _jumped.  │
///                  │            │   │    │            │   │ │            │
///                  └────────────┘   │    └────────────┘   │ └────────────┘
///                                   │                     │
///                                   │                     │
///                                   │                     │
///                  ┌────────────┐   │    ┌────────────┐   │  ┌────────────┐
///                  │            │   │    │    Make    │   │  │            │
///    Ops From A    │   Hello_   │◀──┴────│     "A"    │◀──┴──│    World   │
///                  │            │        │    bold    │      │            │
///                  └────────────┘        └────────────┘      └────────────┘
///     loop 3 {
///         A undo 3 times and redo 3 times
///     }
///     loop 3 {
///         B undo 3 times and redo 3 times
///     }
#[test]
fn collab_undo() -> anyhow::Result<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo_a = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let mut undo_b = UndoManager::new(&doc_b);

    doc_a.get_text("text").insert(0, "Hello ")?;
    doc_b.get_text("text").insert(0, "A ")?;
    sync(&doc_a, &doc_b);
    doc_b.get_text("text").insert(2 + 6, "fox")?;
    doc_a.get_text("text").mark(6..7, "bold", true)?;
    sync(&doc_a, &doc_b); // Hello A fox
    doc_b.get_text("text").insert(2 + 6 + 3, " jumped.")?;
    doc_a.get_text("text").insert(6, "World! ")?;
    sync(&doc_a, &doc_b); // Hello World! A fox jumped.

    for j in 0..3 {
        debug_span!("round A", j).in_scope(|| {
            assert!(!undo_a.can_redo(), "{:#?}", &undo_a);
            assert_eq!(undo_a.redo_count(), 0);
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello World! "},
                    {"insert": "A", "attributes": {"bold": true}},
                    {"insert": " fox jumped."}
                ])
            );
            undo_a.undo()?;
            assert!(undo_a.can_redo());
            assert_eq!(undo_a.redo_count(), 1);
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello "},
                    {"insert": "A", "attributes": {"bold": true}},
                    {"insert": " fox jumped."}
                ])
            );
            undo_a.undo()?;
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello A fox jumped."},
                ])
            );
            undo_a.undo()?;
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "A fox jumped."},
                ])
            );

            assert!(!undo_a.can_undo());
            assert_eq!(undo_a.undo_count(), 0);
            assert!(undo_a.redo_count() > 0);
            undo_a.redo()?;
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello A fox jumped."},
                ])
            );

            assert!(undo_a.redo_count() > 0);
            undo_a.redo()?;
            assert_eq!(
                doc_a.get_text("text").get_richtext_value().to_json_value(),
                json!([
                    {"insert": "Hello "},
                    {"insert": "A", "attributes": {"bold": true}},
                    {"insert": " fox jumped."}
                ])
            );
            assert!(undo_a.redo_count() > 0);
            undo_a.redo()?;
            Ok::<(), LoroError>(())
        })?;
    }

    sync(&doc_a, &doc_b);
    for _ in 0..3 {
        assert!(!undo_b.can_redo());
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
                {"insert": "A", "attributes": {"bold": true}},
                {"insert": " fox jumped."}
            ])
        );
        undo_b.undo()?;
        assert!(undo_b.can_redo());
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
                {"insert": "A", "attributes": {"bold": true}},
                {"insert": " fox"}
            ])
        );

        undo_b.undo()?;
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
                {"insert": "A", "attributes": {"bold": true}},
                {"insert": " "},
            ])
        );
        undo_b.undo()?;
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
            ])
        );
        assert!(!undo_b.can_undo());
        assert_eq!(undo_b.undo_count(), 0);
        assert!(undo_b.can_redo());
        assert!(undo_b.redo_count() > 0);
        undo_b.redo()?;
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
                {"insert": "A", "attributes": {"bold": true}},
                {"insert": " "},
            ])
        );
        undo_b.redo()?;
        assert_eq!(
            doc_b.get_text("text").get_richtext_value().to_json_value(),
            json!([
                {"insert": "Hello World! "},
                {"insert": "A", "attributes": {"bold": true}},
                {"insert": " fox"}
            ])
        );
        undo_b.redo()?;
    }

    Ok(())
}

/// Undo/Redo this column
///
/// ┌───────┐
/// │  Map  │
/// └───────┘
///     ▲
///     │
/// ┌───────┐
/// │ List  │  1
/// └───────┘
///     ▲
///     │  "Hello World!"
/// ┌───────┐             ┌────────┐
/// │ Text  │◀─2──────────│ Remote │ "Fox"
/// └───────┘             │ Change │
///     ▲                 └────────┘
///     │                      ▲
/// ┌───────┐                  │
/// │ Text  │ " World!"        │
/// │ Edit  │ 3                │
/// └───────┘                  │
///     ▲                      │
///     │                      │
///     │     Mark bold        │
/// ┌───────┐ "Fox World!"     │
/// │ Text  │ 4                │
/// │ Edit  │──────────────────┘
/// └───────┘
///
#[test]
fn undo_sub_sub_container() -> anyhow::Result<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo_a = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let map_a = doc_a.get_map("map");
    let list_a = map_a.insert_container("list", LoroList::new())?;
    doc_a.commit();
    let text_a = list_a.insert_container(0, LoroText::new())?;
    doc_a.commit();
    text_a.insert(0, "Hello World!")?;
    sync(&doc_a, &doc_b);

    let text_b = doc_b.get_text(text_a.id());
    text_a.delete(0, 5)?;
    text_b.insert(0, "F")?;
    text_b.insert(2, "o")?;
    text_b.insert(4, "x")?;
    assert_eq!(
        text_b.get_richtext_value().to_json_value(),
        json!([
            {"insert": "FHoexllo World!"},
        ])
    );
    sync(&doc_a, &doc_b);
    text_a.mark(0..3, "bold", true)?;
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Fox", "attributes": { "bold": true }},
            {"insert": " World!"}
        ])
    );

    undo_a.undo()?; // 4 -> 3
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Fox World!"},
        ])
    );
    undo_a.undo()?; // 3 -> 2
                    // It should be "FHoexllo World!" here ideally
                    // But it's too expensive to calculate and make the code too complicated
                    // So we skip the test
    undo_a.undo()?; // 2 -> 1.5
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Fox"},
        ])
    );
    undo_a.undo()?; // 1.5 -> 1
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "map": {"list": []}
        })
    );

    undo_a.undo()?; // 1 -> 0
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "map": {}
        })
    );

    undo_a.redo()?; // 0 -> 1
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "map": {"list": []}
        })
    );
    undo_a.redo()?; // 1 -> 1.5
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Fox"},
        ])
    );
    undo_a.redo()?; // 1.5 -> 2

    undo_a.redo()?; // 2 -> 3

    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "map": {
                "list": [
                    "Fox World!"
                ]
            }
        })
    );
    // there is a new text container, so we need to get it again
    let text_a = doc_a
        .get_by_str_path("map/list/0")
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    undo_a.redo()?; // 3 -> 4
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "Fox", "attributes": { "bold": true }},
            {"insert": " World!"}
        ])
    );

    Ok(())
}

/// Insert "B", mark it bold, then prepend "Hello ". After a remote deletion
/// of "Hello ", the first undo consumes its no-op insertion. The next two
/// calls remove the bold mark and "B", respectively.
#[test]
fn test_remote_merge_transform() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo_a = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;

    // Initial insert "B" in doc_a
    let text_a = doc_a.get_text("text");
    text_a.insert(0, "B")?;
    doc_a.commit();

    // Mark "B" as bold in doc_a
    text_a.mark(0..1, "bold", true)?;
    doc_a.commit();

    text_a.insert(0, "Hello ")?;
    doc_a.commit();

    // Sync doc_a to doc_b
    sync(&doc_a, &doc_b);

    // Delete "Hello " in doc_b, making its insertion's inverse a no-op.
    let text_b = doc_b.get_text("text");
    text_b.delete(0, 6)?;
    sync(&doc_a, &doc_b);

    // Check the state after concurrent operations
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "B", "attributes": {"bold": true}}
        ])
    );

    // The item that inserted "Hello " would change nothing: the undo skips
    // it and undoes the mark.
    assert_eq!(undo_a.undo_count(), 3);
    assert!(undo_a.undo()?);
    assert_eq!(undo_a.undo_count(), 1);
    assert_eq!(
        text_a.get_richtext_value().to_json_value(),
        json!([
            {"insert": "B"}
        ])
    );

    undo_a.undo()?;
    assert_eq!(text_a.get_richtext_value().to_json_value(), json!([]));

    Ok(())
}

#[test]
fn undo_tree_move() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let mut undo = UndoManager::new(&doc_a);
    let mut undo2 = UndoManager::new(&doc_b);
    let tree_a = doc_a.get_tree("tree");
    let tree_b = doc_b.get_tree("tree");
    let root = tree_a.create(None)?;
    let root2 = tree_b.create(None)?;
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    tree_a.mov(root, root2)?;
    tree_b.mov(root2, root)?;
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    let latest_value = tree_a.get_value();
    // a
    undo.undo()?;
    let a_value = tree_a.get_value().as_list().unwrap().clone();
    assert_eq!(a_value.len(), 2);
    assert!(a_value[0]
        .as_map()
        .unwrap()
        .get("parent")
        .unwrap()
        .is_null());
    assert!(a_value[1]
        .as_map()
        .unwrap()
        .get("parent")
        .unwrap()
        .is_null());

    undo.redo()?;
    assert_eq!(tree_a.get_value(), latest_value);
    // b
    let before = tree_b.get_value();
    // B's move lost the cycle resolution; consume it without deleting its root.
    assert!(!undo2.undo()?);
    assert_eq!(tree_b.get_value(), before);
    assert_eq!(undo2.undo_count(), 1);
    assert!(undo2.undo()?);
    let b_value = tree_b.get_value().as_list().unwrap().clone();
    assert_eq!(b_value.len(), 0);
    undo.undo()?;
    undo.undo()?;
    let a_value = tree_a.get_value().as_list().unwrap().clone();
    assert_eq!(a_value.len(), 1);
    assert_eq!(
        a_value[0]
            .as_map()
            .unwrap()
            .get("id")
            .unwrap()
            .to_json_value(),
        json!("0@2")
    );
    assert!(a_value[0]
        .as_map()
        .unwrap()
        .get("parent")
        .unwrap()
        .is_null());
    Ok(())
}

#[test]
fn undo_tree_concurrent_delete() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    let tree_a = doc_a.get_tree("tree");
    let root = tree_a.create(None)?;
    let child = tree_a.create(Some(root))?;
    let doc_b = LoroDoc::new();
    let mut undo_b = UndoManager::new(&doc_b);
    let tree_b = doc_b.get_tree("tree");
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    tree_a.delete(root)?;
    tree_b.delete(child)?;
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    undo_b.undo()?;
    assert!(tree_b.get_value().as_list().unwrap().is_empty());
    Ok(())
}

#[test]
fn undo_tree_concurrent_delete2() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let tree_a = doc_a.get_tree("tree");
    let root = tree_a.create(None)?;
    let child = tree_a.create(None)?;
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let mut undo_b = UndoManager::new(&doc_b);
    let tree_b = doc_b.get_tree("tree");
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    tree_a.mov(child, root)?;
    tree_a.delete(root)?;
    tree_b.delete(child)?;
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    let updates = doc_a.export(ExportMode::all_updates()).unwrap();
    doc_b.import(&updates)?;
    undo_b.undo()?;
    assert_eq!(tree_b.get_value().as_list().unwrap().len(), 1);
    assert_eq!(
        tree_b.get_value().as_list().unwrap()[0]
            .as_map()
            .unwrap()
            .get("id")
            .unwrap()
            .to_json_value(),
        // the deleted child comes back with its own id
        json!("1@1")
    );
    Ok(())
}

/// ```text
///                    ┌ ─ ─ ─ ─            ┌ ─ ─ ─ ─
///                      Peer 1 │             Peer 2 │
///                    └ ─ ─ ─ ─            └ ─ ─ ─ ─
///                    ┌────────┐
///                    │ Hello  │
///                    └────▲───┘
///                         │               ┌────────┐
///                    ┌────┴───┐           │ Delete │
///                    │ World  │◀──────────│ Hello  │
///                    └────▲───┘           └────▲───┘
///                         │                    │
///                    ┌────┴───┐           ┌────┴───┐
///                    │Insert 0│           │Insert  │
///                    │Alice   ◀────┐┌────▶│Hi      │
///                    └────▲───┘    ││     └────▲───┘
///                         │        ││          │
/// ┌ ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐    ││     ┌────┴───┐
///      Hi World    │ │  Undo  │────┼┘     │Delete  │
/// └ ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘    └──────│Alice   │
///                         │        ┌─────▶└────▲───┘
/// ┌ ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐    │           │
///         Hi       │ │  Undo  ├────┘      ┌────┴───┐
/// └ ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘           │Insert  │
///                         │        ┌─────▶│Bob     │
/// ┌ ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐    │      └────────┘
///       Bob Hi     │ │  Undo  ├────┘
/// └ ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘
///                         │
/// ┌ ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐
///      Bob Hi_     │ │  Redo  │
/// └ ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘
///                         │
/// ┌ ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐
///    Bob Hi World  │ │  Redo  │
/// └ ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘
///                         │
/// - ─ ─ ─ ─ ─ ─ ─ ─  ┌────┴───┐
/// Bob AliceHi World  │  Redo  │ It will reinsert "Alice" even if they were deleted by peer 2
/// - ─ ─ ─ ─ ─ ─ ─ ─  └────▲───┘
///                         │
///                    ┌ ─ ─ ─ ─
///                      Cannot │
///                    │  Redo
///                     ─ ─ ─ ─ ┘
/// ```
#[test]
fn undo_redo_when_collab() -> anyhow::Result<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1).unwrap();
    let mut undo_a = UndoManager::new(&doc_a);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2).unwrap();

    let text_a = doc_a.get_text("text");
    text_a.insert(0, "Hello ")?;
    doc_a.commit();
    text_a.insert(6, "World")?;
    doc_a.commit();

    sync(&doc_a, &doc_b);

    let text_b = doc_b.get_text("text");
    text_b.delete(0, 5)?;
    doc_b.commit();
    text_b.insert(0, "Hi")?;
    doc_b.commit();

    text_a.insert(0, "Alice")?;
    sync(&doc_a, &doc_b);
    text_b.delete(0, 5)?;
    undo_a.undo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "Hi World"
        })
    );
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    undo_a.undo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "Hi "
        })
    );
    text_b.insert(0, "Bob ")?;
    let updates = doc_b.export(ExportMode::all_updates()).unwrap();
    doc_a.import(&updates)?;
    undo_a.undo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "Bob Hi"
        })
    );

    assert!(undo_a.can_redo());
    undo_a.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "Bob Hi "
        })
    );
    undo_a.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "Bob Hi World"
        })
    );
    undo_a.redo()?;
    assert_eq!(
        doc_a.get_deep_value().to_json_value(),
        json!({
            "text": "AliceBob Hi World"
        })
    );

    assert!(!undo_a.can_redo());

    Ok(())
}

#[test]
fn undo_list_move() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let list = doc.get_movable_list("list");
    let mut undo = UndoManager::new(&doc);
    list.insert(0, "0")?;
    doc.commit();
    list.insert(1, "1")?;
    doc.commit();
    list.insert(2, "2")?;
    doc.commit();

    list.mov(0, 2)?;
    doc.commit();
    list.mov(1, 0)?;
    doc.commit();
    for _ in 0..3 {
        assert!(!undo.can_redo());
        assert_eq!(undo.redo_count(), 0);
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["2", "1", "0"]
            })
        );
        undo.undo()?;
        assert!(undo.can_redo());
        assert!(undo.redo_count() > 0);
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["1", "2", "0"]
            })
        );
        undo.undo()?;
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["0", "1", "2"]
            })
        );
        undo.undo()?;
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["0", "1"]
            })
        );

        undo.undo()?;
        undo.undo()?;
        assert!(!undo.can_undo());
        assert_eq!(undo.undo_count(), 0);
        assert!(undo.redo_count() > 0);
        undo.redo()?;
        assert!(undo.can_undo());
        assert!(undo.undo_count() > 0);
        assert!(undo.redo_count() > 0);
        undo.redo()?;

        assert!(undo.redo_count() > 0);
        undo.redo()?;
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["0", "1", "2"]
            })
        );
        assert!(undo.redo_count() > 0);
        undo.redo()?;
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["1", "2", "0"]
            })
        );
        assert!(undo.redo_count() > 0);
        undo.redo()?;
        assert_eq!(
            doc.get_deep_value().to_json_value(),
            json!({
                "list": ["2", "1", "0"]
            })
        );
        assert!(!undo.can_redo());
        assert_eq!(undo.redo_count(), 0);
    }
    Ok(())
}

#[test]
fn undo_collab_list_move() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let list = doc.get_movable_list("list");
    list.insert(0, "0")?;
    list.insert(1, "1")?;
    list.insert(2, "2")?;
    doc.commit();
    let mut undo = UndoManager::new(&doc);
    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    doc_b.import(&snapshot)?;
    list.mov(0, 2)?;
    assert_eq!(list.get_value().to_json_value(), json!(["1", "2", "0"]));
    doc.commit();
    doc_b.get_movable_list("list").mov(0, 1)?;
    sync(&doc, &doc_b);
    assert_eq!(list.get_value().to_json_value(), json!(["1", "0", "2"]));
    // Peer 2's concurrent move won, so peer 1's undo leaves it alone.
    assert!(!undo.undo()?);
    assert_eq!(list.get_value().to_json_value(), json!(["1", "0", "2"]));
    Ok(())
}

#[test]
fn exclude_certain_local_ops_from_undo() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let mut undo = UndoManager::new(&doc);
    undo.add_exclude_origin_prefix("sys:");
    doc.get_text("text").insert(0, "123")?;
    doc.commit();
    doc.get_text("text").insert(0, "x")?;
    doc.commit_with(CommitOptions::new().origin("sys:init"));
    doc.get_text("text").insert(2, "y")?; // x1y23
    doc.commit_with(CommitOptions::new().origin("sys:init"));
    doc.get_text("text").insert(4, "z")?; // x1y2z3
    doc.commit_with(CommitOptions::new().origin("sys:init"));
    doc.get_text("text").insert(6, "abc")?; // x1y2z3abc
    doc.commit();
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "text": "x1y2z3abc"
        })
    );
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "text": "x1y2z3"
        })
    );
    undo.undo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "text": "xyz"
        })
    );
    assert!(!undo.can_undo());
    assert_eq!(undo.undo_count(), 0);
    undo.redo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "text": "x1y2z3"
        })
    );
    undo.redo()?;
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({
            "text": "x1y2z3abc"
        })
    );
    Ok(())
}

#[test]
fn should_not_trigger_update_when_undo_ops_depend_on_deleted_container() -> anyhow::Result<()> {
    let doc_a = LoroDoc::new();
    let doc_b = LoroDoc::new();
    let text = doc_a
        .get_map("map")
        .insert_container("text", LoroText::new())?;
    text.insert(0, "Hello")?;
    sync(&doc_a, &doc_b);
    let mut undo = UndoManager::new(&doc_b);
    let text_b = doc_b
        .get_by_str_path("map/text")
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    text_b.insert(0, "Hi")?;
    doc_a.get_map("map").delete("text")?;
    sync(&doc_a, &doc_b);
    let f = doc_b.oplog_frontiers();
    undo.undo()?;
    // should not update doc_b, because the undo operation depends on a deleted container
    assert_eq!(f, doc_b.oplog_frontiers());
    Ok(())
}

#[test]
fn undo_manager_events() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    let mut undo = UndoManager::new(&doc);
    let push_count = Arc::new(AtomicUsize::new(0));
    let push_count_clone = push_count.clone();
    let pop_count = Arc::new(AtomicUsize::new(0));
    let pop_count_clone = pop_count.clone();
    let popped_value = Arc::new(Mutex::new(LoroValue::Null));
    let popped_value_clone = popped_value.clone();
    undo.set_on_push(Some(Box::new(move |_source, span, _| {
        push_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
        UndoItemMeta {
            value: LoroValue::I64(span.start as i64),
            cursors: Default::default(),
        }
    })));
    undo.set_on_pop(Some(Box::new(move |_source, _span, v| {
        pop_count_clone.fetch_add(1, atomic::Ordering::SeqCst);
        *popped_value_clone.lock().unwrap() = v.value;
    })));
    text.insert(0, "Hello")?;
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 0);
    doc.commit();
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 1);
    text.insert(0, "A")?;
    text.insert(1, "B")?;
    assert_eq!(pop_count.load(atomic::Ordering::SeqCst), 0);
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 1);
    doc.commit();
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 2);

    undo.undo()?;
    assert_eq!(&*popped_value.lock().unwrap(), &LoroValue::I64(5));
    assert_eq!(pop_count.load(atomic::Ordering::SeqCst), 1);
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 3);
    undo.undo()?;
    assert_eq!(&*popped_value.lock().unwrap(), &LoroValue::I64(0));
    assert_eq!(pop_count.load(atomic::Ordering::SeqCst), 2);
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 4);
    undo.redo()?;
    assert_eq!(pop_count.load(atomic::Ordering::SeqCst), 3);
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 5);
    undo.redo()?;
    assert_eq!(pop_count.load(atomic::Ordering::SeqCst), 4);
    assert_eq!(push_count.load(atomic::Ordering::SeqCst), 6);
    Ok(())
}

#[test]
fn undo_transform_cursor_position() -> anyhow::Result<()> {
    use loro::cursor::Cursor;
    let doc = Arc::new(LoroDoc::new());
    let text = doc.get_text("text");
    let mut undo = UndoManager::new(&doc);
    let cursors: Arc<Mutex<Vec<Cursor>>> = Arc::new(Mutex::new(Vec::new()));
    let cursors_clone = cursors.clone();
    undo.set_on_push(Some(Box::new(move |_, _, _| {
        let mut ans = UndoItemMeta::new();
        let cursors = cursors_clone.lock().unwrap();
        for c in cursors.iter() {
            ans.add_cursor(c)
        }
        ans
    })));
    let popped_cursors = Arc::new(Mutex::new(Vec::new()));
    let popped_cursors_clone = popped_cursors.clone();
    undo.set_on_pop(Some(Box::new(move |_, _, meta| {
        *popped_cursors_clone.lock().unwrap() = meta.cursors;
    })));
    text.insert(0, "Hello world!")?;
    doc.commit();
    cursors
        .lock()
        .unwrap()
        .push(text.get_cursor(1, loro::cursor::Side::Left).unwrap());
    cursors
        .lock()
        .unwrap()
        .push(text.get_cursor(4, loro::cursor::Side::Right).unwrap());
    text.delete(1, 4)?;
    doc.commit();
    {
        let doc_b = LoroDoc::new();
        let snapshot = doc.export(ExportMode::Snapshot).unwrap();
        doc_b.import(&snapshot)?;
        doc_b.get_text("text").insert(0, "Hi ")?;
        doc_b.get_text("text").insert(4, "ii")?;
        let snapshot = doc_b.export(ExportMode::Snapshot).unwrap();
        doc.import(&snapshot)?;
        assert_eq!(text.to_string(), "Hi Hii world!");
    }
    assert_eq!(popped_cursors.lock().unwrap().len(), 0);
    undo.undo()?;

    // Undo will create new "Hello". They have different IDs than the original ones.
    // But the original cursors are bound on the original deleted text.
    // So internally, the cursor positions are transformed.

    // The transformation should also consider the effect of the remote changes.
    assert_eq!(text.to_string(), "Hi Helloii world!");
    {
        let cursors = popped_cursors.lock().unwrap();
        assert_eq!(cursors.len(), 2);
        assert_eq!(cursors[0].pos.pos, 4);
        assert_eq!(cursors[1].pos.pos, 7);
        let q = doc.get_cursor_pos(&cursors[0].cursor)?;
        dbg!(&cursors);
        assert_eq!(q.current.pos, 4);
        let q = doc.get_cursor_pos(&cursors[1].cursor)?;
        assert_eq!(q.current.pos, 7);
    }

    Ok(())
}

#[test]
fn undo_with_custom_commit_options() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let mut undo = UndoManager::new(&doc);
    doc.get_text("text").insert(0, "Hello")?;
    doc.commit();
    let trigger_times = Arc::new(AtomicUsize::new(0));
    let trigger_times_clone = trigger_times.clone();
    let _sub = doc.subscribe_root(Arc::new(move |e| {
        trigger_times_clone.fetch_add(1, atomic::Ordering::SeqCst);
        assert_eq!(e.origin, "undo_then_redo");
    }));
    doc.set_next_commit_origin("undo_then_redo");
    undo.undo()?;
    assert_eq!(doc.get_text("text").to_string(), "");
    doc.set_next_commit_origin("undo_then_redo");
    undo.redo()?;
    assert_eq!(doc.get_text("text").to_string(), "Hello");
    doc.commit_with(CommitOptions::new().origin("undo_then_redo"));
    assert_eq!(trigger_times.load(atomic::Ordering::SeqCst), 2);
    Ok(())
}

#[test]
fn pause_preserves_undo_stacks_across_checkout() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();
    text.insert(5, " World")?;
    doc.commit();
    assert_eq!(text.to_string(), "Hello World");
    assert!(undo.can_undo());

    // Pause before checkout so undo stacks survive
    undo.pause();
    assert!(undo.is_paused());
    doc.checkout(&Frontiers::default())?;
    assert_eq!(text.to_string(), "");
    doc.attach();
    assert_eq!(text.to_string(), "Hello World");
    undo.resume();
    assert!(!undo.is_paused());

    // Undo stacks should still be intact
    assert!(undo.can_undo());
    undo.undo()?;
    assert_eq!(text.to_string(), "Hello");
    undo.undo()?;
    assert_eq!(text.to_string(), "");

    // Redo should also work
    assert!(undo.can_redo());
    undo.redo()?;
    assert_eq!(text.to_string(), "Hello");
    undo.redo()?;
    assert_eq!(text.to_string(), "Hello World");

    Ok(())
}

#[test]
fn checkout_without_pause_clears_undo_stacks() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let undo = UndoManager::new(&doc);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();
    assert!(undo.can_undo());

    // Checkout without pausing should still clear stacks (existing behavior)
    doc.checkout(&Frontiers::default())?;
    assert!(!undo.can_undo());
    assert!(!undo.can_redo());

    Ok(())
}

#[test]
fn undo_while_paused_does_not_leak_processing_flag() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();
    assert!(undo.can_undo());

    undo.pause();
    assert_eq!(undo.undo()?, false);
    undo.resume();

    assert!(undo.can_undo());
    undo.undo()?;
    assert_eq!(text.to_string(), "");

    text.insert(0, "World")?;
    doc.commit();
    assert!(undo.can_undo());
    undo.undo()?;
    assert_eq!(text.to_string(), "");

    Ok(())
}

#[test]
fn paused_local_edits_are_not_folded_into_next_undo() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    let text = doc.get_text("text");

    text.insert(0, "A")?;
    doc.commit();

    undo.pause();
    text.insert(1, "B")?;
    doc.commit();

    undo.resume();
    text.insert(2, "C")?;
    doc.commit();
    assert_eq!(text.to_string(), "ABC");

    undo.undo()?;
    assert_eq!(text.to_string(), "AB");

    undo.undo()?;
    assert_eq!(text.to_string(), "B");

    assert!(!undo.can_undo());

    Ok(())
}

#[test]
fn import_during_pause_transforms_undo_stack_correctly() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    let text_a = doc_a.get_text("text");

    text_a.insert(0, "Hello")?;
    doc_a.commit();

    undo.pause();

    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    let updates_a = doc_a.export(ExportMode::all_updates())?;
    doc_b.import(&updates_a)?;
    doc_b.get_text("text").insert(0, "XY")?;
    doc_b.commit();
    let updates_b = doc_b.export(ExportMode::updates(&doc_a.oplog_vv()))?;

    doc_a.import(&updates_b)?;
    assert_eq!(text_a.to_string(), "XYHello");

    undo.resume();
    undo.undo()?;
    assert_eq!(text_a.to_string(), "XY");

    undo.redo()?;
    assert_eq!(text_a.to_string(), "XYHello");

    Ok(())
}

#[test]
fn checkout_to_latest_recovers_undo_manager_for_group_start_and_local_edits() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();
    assert_eq!(text.to_string(), "Hello");
    assert!(undo.can_undo());

    // Checkout to an older version and then return to latest.
    doc.checkout(&Frontiers::default())?;
    assert_eq!(text.to_string(), "");
    assert!(!undo.can_undo());

    doc.checkout_to_latest();
    assert_eq!(text.to_string(), "Hello");
    assert!(!doc.is_detached());
    assert!(!undo.can_undo());

    // 1. First local edit WITHOUT group_start() must be recorded (not silently dropped).
    text.insert(5, " World")?;
    doc.commit();
    assert_eq!(text.to_string(), "Hello World");
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo()?);
    assert_eq!(text.to_string(), "Hello");
    assert!(!undo.can_undo());

    // 2. After another checkout -> checkout_to_latest, group_start() must succeed
    //    and group subsequent commits into a single undo step.
    doc.checkout(&Frontiers::default())?;
    doc.checkout_to_latest();
    undo.group_start()?;
    text.insert(5, "!")?;
    doc.commit();
    text.insert(6, "?")?;
    doc.commit();
    undo.group_end();

    assert_eq!(text.to_string(), "Hello!?");
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo()?);
    assert_eq!(text.to_string(), "Hello");
    assert!(!undo.can_undo());

    Ok(())
}

#[test]
fn checkout_clears_active_undo_group_and_rejects_group_start_while_detached() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();

    // Open a group before checkout.
    undo.group_start()?;
    doc.checkout(&Frontiers::default())?;
    assert!(doc.is_detached());

    // While detached (readonly), group_start() must return EditWhenDetached
    // rather than UndoGroupAlreadyStarted or Unknown("UndoManager is not ready").
    assert_eq!(undo.group_start(), Err(LoroError::EditWhenDetached));

    // After re-attaching, group_start() must succeed cleanly.
    doc.checkout_to_latest();
    assert!(!doc.is_detached());
    undo.group_start()?;
    text.insert(5, "!")?;
    doc.commit();
    undo.group_end();

    assert_eq!(text.to_string(), "Hello!");
    assert!(undo.undo()?);
    assert_eq!(text.to_string(), "Hello");

    // Plain detach() without checkout() must also reject group_start() consistently.
    doc.detach();
    assert_eq!(undo.group_start(), Err(LoroError::EditWhenDetached));
    doc.attach();

    Ok(())
}

#[test]
fn checkout_to_latest_when_already_at_latest_frontiers_recovers_undo_manager() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let text = doc.get_text("text");

    text.insert(0, "Hello")?;
    doc.commit();
    let latest = doc.oplog_frontiers();

    // Checkout to empty, then checkout to `latest` (still detached), then attach.
    // `checkout_to_latest()` emits no Checkout event here because state_frontiers == latest.
    doc.checkout(&Frontiers::default())?;
    doc.checkout(&latest)?;
    assert!(doc.is_detached());
    doc.checkout_to_latest();
    assert!(!doc.is_detached());

    // First local edit without group_start() must be recorded and undoable.
    text.insert(5, " A")?;
    doc.commit();
    assert_eq!(text.to_string(), "Hello A");
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo()?);
    assert_eq!(text.to_string(), "Hello");

    // Same sequence followed by group_start().
    doc.checkout(&Frontiers::default())?;
    doc.checkout(&doc.oplog_frontiers())?;
    doc.checkout_to_latest();
    undo.group_start()?;
    text.insert(5, " B")?;
    doc.commit();
    undo.group_end();
    assert_eq!(text.to_string(), "Hello B");
    assert!(undo.undo()?);
    assert_eq!(text.to_string(), "Hello");

    Ok(())
}

#[test]
fn detach_remote_import_attach_recovers_undo_manager() -> LoroResult<()> {
    let doc_a = LoroDoc::new();
    doc_a.set_peer_id(1)?;
    let mut undo = UndoManager::new(&doc_a);
    undo.set_merge_interval(0);
    let text_a = doc_a.get_text("text");

    text_a.insert(0, "Hello")?;
    doc_a.commit();

    let doc_b = LoroDoc::new();
    doc_b.set_peer_id(2)?;
    doc_b.import(&doc_a.export(ExportMode::all_updates())?)?;
    doc_b.get_text("text").insert(5, " Remote")?;
    doc_b.commit();

    doc_a.detach();
    doc_a.import(&doc_b.export(ExportMode::updates(&doc_a.oplog_vv()))?)?;
    doc_a.attach();
    assert!(!doc_a.is_detached());
    assert_eq!(text_a.to_string(), "Hello Remote");

    undo.group_start()?;
    text_a.insert(text_a.len_unicode(), "!")?;
    doc_a.commit();
    undo.group_end();

    assert_eq!(text_a.to_string(), "Hello Remote!");
    assert!(undo.undo()?);
    assert_eq!(text_a.to_string(), "Hello Remote");

    Ok(())
}
