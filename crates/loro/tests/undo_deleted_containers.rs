use loro::{
    ContainerTrait, EventTriggerKind, ExportMode, LoroDoc, LoroList, LoroMap, LoroMovableList,
    LoroText, ToJson, UndoManager,
};
use serde_json::json;
use std::sync::Arc;

#[test]
fn undo_creating_a_movable_list_child_with_marked_text() {
    let doc = LoroDoc::new();
    let list = doc.get_movable_list("list");
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);

    let text = list
        .insert_container(0, LoroMap::new())
        .unwrap()
        .insert_container("text", LoroText::new())
        .unwrap();
    text.insert(0, "bold plain").unwrap();
    text.mark(0..4, "bold", true).unwrap();
    let marked = text.get_richtext_value();
    doc.commit();

    assert!(undo.undo().unwrap());
    assert!(list.is_empty());
    assert!(!undo.undo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(
        doc.get_deep_value().to_json_value(),
        json!({"list": [{"text": "bold plain"}]})
    );
    let restored = list
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let restored = restored
        .get("text")
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(restored.get_richtext_value(), marked);
}

#[test]
fn redo_deleting_a_movable_list_child_with_marked_text() {
    let doc = LoroDoc::new();
    let list = doc.get_movable_list("list");
    let text = list
        .insert_container(0, LoroMap::new())
        .unwrap()
        .insert_container("text", LoroText::new())
        .unwrap();
    text.insert(0, "bold plain").unwrap();
    text.mark(0..4, "bold", true).unwrap();
    doc.commit();

    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    list.delete(0, 1).unwrap();
    doc.commit();

    assert!(undo.undo().unwrap());
    assert_eq!(list.len(), 1);
    assert!(undo.redo().unwrap());
    assert!(list.is_empty());
}

#[test]
fn undo_typing_at_the_end_of_a_deleted_tree_node() {
    undo_typing_in_a_deleted_tree_node(3, false);
}

#[test]
fn undo_typing_in_the_middle_of_a_deleted_tree_node() {
    undo_typing_in_a_deleted_tree_node(2, false);
}

#[test]
fn undo_typing_in_a_deleted_tree_node_after_import_while_detached() {
    undo_typing_in_a_deleted_tree_node(3, true);
}

fn undo_typing_in_a_deleted_tree_node(insert_at: usize, detached: bool) {
    for same_step in [true, false] {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree("tree");
        let node = tree.create(None).unwrap();
        let text = tree
            .get_meta(node)
            .unwrap()
            .insert_container("text", LoroText::new())
            .unwrap();
        text.insert(0, "abc").unwrap();
        doc.commit();

        let remote = doc.fork();
        remote.set_peer_id(2).unwrap();
        let remote_text = remote.get_text(text.id());
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        text.insert(insert_at, "X").unwrap();
        if !same_step {
            doc.commit();
        }
        tree.delete(node).unwrap();
        doc.commit();

        let text_id = text.id();
        let _sub = doc.subscribe_root(Arc::new(move |event| {
            if event.triggered_by == EventTriggerKind::Import {
                assert!(event.events.iter().all(|diff| *diff.target != text_id));
            }
        }));
        if detached {
            undo.pause();
            doc.detach();
        }
        remote_text.delete(0, 1).unwrap();
        remote.commit();
        doc.import(&remote.export(ExportMode::updates(&doc.oplog_vv())).unwrap())
            .unwrap();
        if detached {
            doc.try_checkout_to_latest().unwrap();
            undo.resume();
        }

        assert!(undo.undo().unwrap());
        assert!(!tree.is_node_deleted(&node).unwrap());
        if !same_step {
            assert_eq!(text.to_string(), if insert_at == 3 { "bcX" } else { "bXc" });
            assert!(undo.undo().unwrap());
        }
        assert_eq!(text.to_string(), "bc");
        assert!(undo.redo().unwrap());
        if same_step {
            assert!(undo.undo().unwrap());
            assert_eq!(text.to_string(), "bc");
        } else {
            assert_eq!(text.to_string(), if insert_at == 3 { "bcX" } else { "bXc" });
        }
    }
}

macro_rules! undo_edit_in_recreated_child {
    ($name:ident, $list:ident) => {
        #[test]
        fn $name() {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            let list = doc.get_map("root").insert_container("list", $list::new()).unwrap();
            doc.commit();
            let mut undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);

            let text = list
                .insert_container(0, LoroMap::new())
                .unwrap()
                .insert_container("text", LoroText::new())
                .unwrap();
            text.insert(0, "abcdef").unwrap();
            doc.commit();
            text.delete(1, 1).unwrap();
            doc.commit();
            list.delete(0, 1).unwrap();
            doc.commit();

            let value = || list.get_deep_value().to_json_value();
            for _ in 0..2 {
                assert!(undo.undo().unwrap());
                assert_eq!(value(), json!([{"text": "acdef"}]));
                assert!(undo.redo().unwrap());
                assert_eq!(value(), json!([]));
            }
            assert!(undo.undo().unwrap());
            assert_eq!(value(), json!([{"text": "acdef"}]));

            assert!(undo.undo().unwrap());
            assert_eq!(value(), json!([{"text": "abcdef"}]));
            assert!(undo.redo().unwrap());
            assert_eq!(value(), json!([{"text": "acdef"}]));
            assert!(undo.undo().unwrap());
            assert_eq!(value(), json!([{"text": "abcdef"}]));
            assert!(undo.undo().unwrap());
            assert_eq!(value(), json!([]));
            assert!(!undo.can_undo());
        }
    };
}

undo_edit_in_recreated_child!(undo_edit_in_recreated_list_child, LoroList);
undo_edit_in_recreated_child!(undo_edit_in_recreated_movable_list_child, LoroMovableList);

#[test]
fn undo_on_copy_ignores_hidden_prefix_deletion() {
    undo_on_copy(2, true, false);
}

#[test]
fn undo_on_copy_ignores_hidden_prefix_insertion() {
    undo_on_copy(2, false, false);
}

#[test]
fn undo_at_end_of_copy_ignores_hidden_prefix_insertion() {
    undo_on_copy(3, false, false);
}

#[test]
fn undo_on_copy_after_detached_import() {
    undo_on_copy(3, false, true);
}

fn undo_on_copy(at: usize, delete: bool, detached: bool) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let list = doc.get_movable_list("list");
    let original = list
        .insert_container(0, LoroMap::new())
        .unwrap()
        .insert_container("text", LoroText::new())
        .unwrap();
    original.insert(0, "abc").unwrap();
    doc.commit();
    let remote = doc.fork();
    remote.set_peer_id(2).unwrap();

    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    original.insert(at, "X").unwrap();
    doc.commit();
    list.delete(0, 1).unwrap();
    doc.commit();

    let remote_text = remote.get_text(original.id());
    if delete {
        remote_text.delete(0, 1).unwrap();
    } else {
        remote_text.insert(0, "Z").unwrap();
    }
    remote.commit();
    if detached {
        undo.pause();
        doc.detach();
    }
    doc.import(&remote.export(ExportMode::updates(&doc.oplog_vv())).unwrap())
        .unwrap();
    if detached {
        doc.try_checkout_to_latest().unwrap();
        undo.resume();
    }

    assert!(undo.undo().unwrap());
    let copy = list
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
        .get("text")
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    assert_ne!(copy.id(), original.id());
    let before = if at == 3 { "abcX" } else { "abXc" };
    assert_eq!(copy.to_string(), before);
    assert!(undo.undo().unwrap());
    assert_eq!(copy.to_string(), "abc");
    assert!(undo.redo().unwrap());
    assert_eq!(copy.to_string(), before);
    let hidden = if delete {
        before[1..].to_owned()
    } else {
        format!("Z{before}")
    };
    assert_eq!(original.to_string(), hidden);
}

fn send(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

#[test]
fn undo_typing_on_original_revived_by_remote_move() {
    for copies in 0..=2 {
        for timing in ["none", "with move", "before copy", "after copy", "detached"] {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            let list = doc.get_movable_list("list");
            list.insert(0, 1).unwrap();
            let text = list
                .insert_container(1, LoroMap::new())
                .unwrap()
                .insert_container("text", LoroText::new())
                .unwrap();
            text.insert(0, "abc").unwrap();
            doc.commit();

            let mut undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            text.insert(2, "X").unwrap();
            doc.commit();
            let remote = doc.fork();
            remote.set_peer_id(2).unwrap();
            list.delete(1, 1).unwrap();
            doc.commit();

            if timing != "none" {
                remote.get_text(text.id()).delete(0, 1).unwrap();
                remote.commit();
            }
            if timing == "before copy" {
                send(&remote, &doc);
            }
            for i in 0..copies {
                if i > 0 {
                    assert!(undo.redo().unwrap());
                }
                assert!(undo.undo().unwrap());
            }
            if timing == "after copy" {
                send(&remote, &doc);
            }
            let id = text.id();
            let received = Arc::new(std::sync::Mutex::new(None));
            let seen = received.clone();
            let _sub = doc.subscribe_root(Arc::new(move |event| {
                for item in event.events {
                    if *item.target == id {
                        if let loro::event::Diff::Text(delta) = item.diff {
                            *seen.lock().unwrap() = Some(delta);
                        }
                    }
                }
            }));
            remote.get_movable_list("list").mov(1, 0).unwrap();
            remote.commit();
            if timing == "detached" {
                undo.pause();
                doc.detach();
            }
            send(&remote, &doc);
            if timing == "detached" {
                doc.try_checkout_to_latest().unwrap();
                undo.resume();
            }
            // Subscribers need the whole text, even when the undo stack
            // needs no text change at all.
            let visible: String = received
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .into_iter()
                .map(|delta| {
                    let loro::TextDelta::Insert { insert, .. } = delta else {
                        panic!("expected a full text event")
                    };
                    insert
                })
                .collect();
            assert_eq!(visible, text.to_string());

            let expected = if timing == "none" { "abc" } else { "bc" };
            let before = text.to_string();
            if copies == 0 {
                // The removal needs a checkout, so it consumes its own call
                // even though the remote move has made it a no-op.
                assert!(!undo.undo().unwrap());
                assert_eq!(text.to_string(), before);
            }
            assert!(undo.undo().unwrap());
            assert_eq!(text.to_string(), expected, "{copies} {timing}");
            if copies > 0 {
                assert_eq!(
                    list.get_deep_value().to_json_value(),
                    json!([{"text":expected},1,{"text":"abXc"}])
                );
            }
            assert!(undo.redo().unwrap());
            assert_eq!(text.to_string(), before);
        }
    }
}

#[test]
fn undo_mark_and_delete_keeps_remote_style_in_revived_tree() {
    for separate in [false, true] {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree("tree");
        let node = tree.create(None).unwrap();
        let text = tree
            .get_meta(node)
            .unwrap()
            .insert_container("text", LoroText::new())
            .unwrap();
        text.insert(0, "abc").unwrap();
        doc.commit();
        let remote = doc.fork();
        remote.set_peer_id(2).unwrap();
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        text.mark(0..3, "bold", true).unwrap();
        if separate {
            doc.commit();
        }
        tree.delete(node).unwrap();
        doc.commit();
        remote
            .get_text(text.id())
            .mark(1..2, "bold", "remote")
            .unwrap();
        remote.commit();
        send(&remote, &doc);
        assert!(undo.undo().unwrap());
        if separate {
            assert!(undo.undo().unwrap());
        }
        for round in 0..2 {
            if round > 0 {
                assert!(undo.redo().unwrap());
                assert!(undo.undo().unwrap());
            }
            assert!(!tree.is_node_deleted(&node).unwrap());
            assert_eq!(
                text.get_richtext_value().to_json_value(),
                json!([
                    {"insert":"a"},{"insert":"b","attributes":{"bold":"remote"}},{"insert":"c"}
                ])
            );
        }
    }
}

#[test]
fn undo_on_copy_only_counts_remote_edits_in_the_copy() {
    let doc = LoroDoc::new();
    let list = doc.get_movable_list("list");
    let text = list.insert_container(0, LoroText::new()).unwrap();
    text.insert(0, "abc").unwrap();
    doc.commit();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    text.insert(2, "X").unwrap();
    doc.commit();

    let remote = doc.fork();
    let other = remote.get_text(text.id());
    other.insert(0, "P").unwrap();
    remote.commit();
    send(&remote, &doc);
    list.delete(0, 1).unwrap();
    doc.commit();
    other.insert(0, "Q").unwrap();
    remote.commit();
    send(&remote, &doc);
    assert!(undo.undo().unwrap());
    assert_eq!(list.get_deep_value().to_json_value(), json!(["PabXc"]));
    assert!(undo.undo().unwrap());
    assert_eq!(list.get_deep_value().to_json_value(), json!(["Pabc"]));
    assert_eq!(text.to_string(), "QPabXc");
}

#[test]
fn undo_mark_on_reactivated_mergeable_text_preserves_remote_writer() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let map = doc.get_map("map");
    let text = map.ensure_mergeable_text("text").unwrap();
    text.insert(0, "abc").unwrap();
    doc.commit();
    let remote = doc.fork();
    remote.set_peer_id(2).unwrap();
    let mut undo = UndoManager::new(&doc);
    text.mark(0..3, "bold", true).unwrap();
    map.delete("text").unwrap();
    doc.commit();
    remote
        .get_text(text.id())
        .mark(1..2, "bold", "remote")
        .unwrap();
    remote.commit();
    send(&remote, &doc);
    assert!(undo.undo().unwrap());
    assert!(!text.is_deleted());
    assert_eq!(
        text.get_richtext_value().to_json_value(),
        json!([
            {"insert":"a"},{"insert":"b","attributes":{"bold":"remote"}},{"insert":"c"}
        ])
    );
}

#[test]
fn undo_restores_parent_without_overwriting_remote_map_or_nested_tree_moves() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let outer = doc.get_tree("outer");
    let node = outer.create(None).unwrap();
    let data = outer.get_meta(node).unwrap();
    let inner = data
        .insert_container("inner", loro::LoroTree::new())
        .unwrap();
    let child = inner.create(None).unwrap();
    let left = inner.create(None).unwrap();
    let right = inner.create(None).unwrap();
    doc.commit();

    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    undo.group_start().unwrap();
    data.insert("title", "local").unwrap();
    inner.mov(child, left).unwrap();
    doc.commit();
    let remote = doc.fork();
    remote.set_peer_id(2).unwrap();
    outer.delete(node).unwrap();
    doc.commit();
    undo.group_end();

    remote.get_map(data.id()).insert("title", "remote").unwrap();
    remote.get_tree(inner.id()).mov(child, right).unwrap();
    remote.commit();
    send(&remote, &doc);
    assert!(undo.undo().unwrap());
    assert!(!outer.is_node_deleted(&node).unwrap());
    assert_eq!(data.get_deep_value().to_json_value()["title"], "remote");
    assert_eq!(inner.parent(child), Some(loro::TreeParentId::Node(right)));
}

#[test]
fn undo_removal_keeps_map_keys_edited_on_the_hidden_original() {
    let doc = LoroDoc::new();
    let list = doc.get_movable_list("list");
    let original = list.insert_container(0, LoroMap::new()).unwrap();
    original.insert("v", 1).unwrap();
    doc.commit();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    original.insert("v", 2).unwrap();
    doc.commit();
    let remote = doc.fork();
    list.delete(0, 1).unwrap();
    doc.commit();
    remote.get_map(original.id()).insert("v", 3).unwrap();
    remote.commit();
    send(&remote, &doc);

    assert!(undo.undo().unwrap());
    assert_eq!(list.get_deep_value().to_json_value(), json!([{"v": 2}]));
    assert!(undo.undo().unwrap());
    assert_eq!(list.get_deep_value().to_json_value(), json!([{"v": 1}]));
    assert_eq!(original.get_deep_value().to_json_value(), json!({"v": 3}));
}

#[test]
fn undo_an_older_removal_after_the_revived_item_was_copied() {
    for (detached, separate) in [(false, false), (true, false), (false, true), (true, true)] {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let list = doc.get_movable_list("list");
        list.insert(0, 1).unwrap();
        let text = list.insert_container(1, LoroText::new()).unwrap();
        text.insert(0, "abc").unwrap();
        doc.commit();
        let mut undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        text.insert(2, "X").unwrap();
        doc.commit();
        let remote = doc.fork();
        remote.set_peer_id(2).unwrap();
        list.delete(1, 1).unwrap();
        doc.commit();

        remote.get_text(text.id()).delete(0, 1).unwrap();
        remote.commit();
        send(&remote, &doc);
        if separate {
            doc.get_map("m").insert("v", 1).unwrap();
            doc.commit();
        }
        remote.get_movable_list("list").mov(1, 0).unwrap();
        remote.commit();
        if detached {
            undo.pause();
            doc.detach();
        }
        send(&remote, &doc);
        if detached {
            doc.try_checkout_to_latest().unwrap();
            undo.resume();
        }
        assert_eq!(list.get_deep_value().to_json_value(), json!(["bXc", 1]));

        list.delete(0, 1).unwrap();
        doc.commit();
        assert!(undo.undo().unwrap());
        assert_eq!(list.get_deep_value().to_json_value(), json!(["bXc", 1]));
        if separate {
            assert!(undo.undo().unwrap());
        }
        // The earlier removal lost to the peer's move. Its target is now
        // the live copy. Its full state must never be appended to the copy.
        assert!(!undo.undo().unwrap());
        assert_eq!(list.get_deep_value().to_json_value(), json!(["bXc", 1]));
        assert!(undo.undo().unwrap());
        assert_eq!(
            list.get_deep_value().to_json_value(),
            json!(["bc", 1]),
            "detached={detached}, separate={separate}"
        );
    }
}
