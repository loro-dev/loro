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
