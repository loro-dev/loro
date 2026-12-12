//! Undo/redo coverage for mergeable child markers.

use super::common::{doc, expect_container};

use loro_common::ContainerID;
use loro_internal::{
    cursor::PosType, handler::MapHandler, HandlerTrait, TreeParentId, UndoManager,
};

fn assert_restored_mergeable_map(
    parent: &MapHandler,
    key: &str,
    expected_id: Option<&ContainerID>,
    msg: &str,
) {
    let restored_id = expect_container(parent.get(key), key);
    assert!(restored_id.is_mergeable(), "{msg}");
    if let Some(expected) = expected_id {
        assert_eq!(restored_id, *expected, "{msg}");
    }
    let restored = parent.ensure_mergeable_map(key).unwrap();
    assert_eq!(restored.id(), restored_id);
    assert_eq!(restored.get("type"), Some("paragraph".into()));
}

#[test]
fn undo_redo_restores_mergeable_child_marker_on_map() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let undo = UndoManager::new(&doc);

    let attrs = root.ensure_mergeable_map("attrs").unwrap();
    attrs.insert("type", "paragraph").unwrap();
    doc.commit_then_renew();
    let attrs_id = attrs.id();
    assert!(attrs_id.is_mergeable());

    assert!(undo.undo().unwrap());
    assert_eq!(root.get("attrs"), None);

    assert!(undo.redo().unwrap());
    assert_restored_mergeable_map(
        &root,
        "attrs",
        Some(&attrs_id),
        "same parent/key should restore the same deterministic mergeable cid",
    );
}

#[test]
fn undo_delete_restores_mergeable_child_marker_on_existing_map() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let attrs = root.ensure_mergeable_map("attrs").unwrap();
    attrs.insert("type", "paragraph").unwrap();
    doc.commit_then_renew();
    let attrs_id = attrs.id();

    let undo = UndoManager::new(&doc);
    root.delete("attrs").unwrap();
    doc.commit_then_renew();
    assert_eq!(root.get("attrs"), None);

    assert!(undo.undo().unwrap());
    assert_restored_mergeable_map(
        &root,
        "attrs",
        Some(&attrs_id),
        "undoing a mergeable child delete should restore the marker for the same cid",
    );
}

#[test]
fn undo_parent_map_delete_restores_nested_mergeable_marker() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let parent = root
        .insert_container("parent", MapHandler::new_detached())
        .unwrap();
    parent
        .ensure_mergeable_map("attrs")
        .unwrap()
        .insert("type", "paragraph")
        .unwrap();
    doc.commit_then_renew();

    let undo = UndoManager::new(&doc);
    root.delete("parent").unwrap();
    doc.commit_then_renew();
    assert_eq!(root.get("parent"), None);

    assert!(undo.undo().unwrap());
    let restored_parent = root
        .get_child_handler("parent")
        .unwrap()
        .into_map()
        .unwrap();
    assert_restored_mergeable_map(
        &restored_parent,
        "attrs",
        None,
        "nested mergeable child must be restored as a marker, not a regular child cid",
    );
}

#[test]
fn undo_mergeable_parent_map_delete_resurfaces_nested_mergeable_child() {
    let doc = doc(1);
    let root = doc.get_map("state");
    let parent = root.ensure_mergeable_map("parent").unwrap();
    let attrs = parent.ensure_mergeable_map("attrs").unwrap();
    attrs.insert("type", "paragraph").unwrap();
    doc.commit_then_renew();
    let parent_id = parent.id();
    let attrs_id = attrs.id();

    let undo = UndoManager::new(&doc);
    root.delete("parent").unwrap();
    doc.commit_then_renew();
    assert_eq!(root.get("parent"), None);

    assert!(undo.undo().unwrap());
    assert_eq!(
        expect_container(root.get("parent"), "restored parent"),
        parent_id
    );
    let restored_parent = root.ensure_mergeable_map("parent").unwrap();
    assert_restored_mergeable_map(
        &restored_parent,
        "attrs",
        Some(&attrs_id),
        "reactivating a mergeable parent should resurface its nested mergeable child",
    );
}

#[test]
fn redo_restores_tree_node_mergeable_meta_child_as_marker() {
    let doc = doc(1);
    let tree = doc.get_tree("root");
    let root = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(root).unwrap().insert("name", "root").unwrap();

    let target = tree.create(TreeParentId::Node(root)).unwrap();
    tree.get_meta(target)
        .unwrap()
        .insert("name", "target")
        .unwrap();
    doc.commit_then_renew();

    let undo = UndoManager::new(&doc);
    let child = tree.create(TreeParentId::Root).unwrap();
    let child_meta = tree.get_meta(child).unwrap();
    child_meta.insert("name", "child").unwrap();
    child_meta
        .ensure_mergeable_map("sys_attrs")
        .unwrap()
        .insert("type", "paragraph")
        .unwrap();
    tree.mov(child, TreeParentId::Node(target)).unwrap();
    doc.commit_then_renew();

    assert!(undo.undo().unwrap());
    assert!(undo.redo().unwrap());

    let restored_child = tree
        .children(&TreeParentId::Node(target))
        .unwrap()
        .into_iter()
        .find(|node| tree.get_meta(*node).unwrap().get("name") == Some("child".into()))
        .expect("redo should restore the child under target");
    let restored_meta = tree.get_meta(restored_child).unwrap();
    assert_restored_mergeable_map(
        &restored_meta,
        "sys_attrs",
        None,
        "tree meta child should remain a mergeable cid after redo",
    );
}

#[test]
fn undo_creation_removes_text_before_hiding_its_reusable_id() {
    let doc = doc(1);
    let root = doc.get_map("node");
    let undo = UndoManager::new(&doc);
    let text = root.ensure_mergeable_text("t").unwrap();
    let id = text.id();
    text.insert(0, "Hello\n", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    for _ in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(root.get("t"), None);
        assert_eq!(text.to_string(), "");
        assert!(text.insert(0, "hidden", PosType::Unicode).is_err());
        assert!(undo.redo().unwrap());
        assert_eq!(text.to_string(), "Hello\n");
    }
    assert!(undo.undo().unwrap());
    let revived = root.ensure_mergeable_text("t").unwrap();
    assert_eq!(revived.id(), id);
    revived.insert(0, "World\n", PosType::Unicode).unwrap();
    assert_eq!(revived.to_string(), "World\n");
}
