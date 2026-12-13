use loro::{LoroDoc, LoroMap, LoroMovableList, LoroText, ToJson, UndoManager};
use serde_json::json;

fn setup() -> (LoroDoc, LoroMovableList, UndoManager) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let list = doc
        .get_map("root")
        .insert_container("list", LoroMovableList::new())
        .unwrap();
    doc.commit();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    (doc, list, undo)
}

fn add_block(list: &LoroMovableList) {
    let text = list
        .insert_container(0, LoroMap::new())
        .unwrap()
        .insert_container("text", LoroText::new())
        .unwrap();
    text.insert(0, "bold plain").unwrap();
    text.mark(0..4, "bold", true).unwrap();
}

fn rich_value(list: &LoroMovableList) -> serde_json::Value {
    let map = list
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let text = map
        .get("text")
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    text.get_richtext_value().to_json_value()
}

#[test]
fn undo_creation_of_marked_text_in_movable_list() {
    let (doc, list, mut undo) = setup();
    add_block(&list);
    doc.commit();
    let created = rich_value(&list);
    assert!(undo.undo().unwrap());
    assert_eq!(list.len(), 0);
    assert!(undo.redo().unwrap());
    assert_eq!(rich_value(&list), created);
    assert!(undo.undo().unwrap());
    assert_eq!(list.len(), 0);
}

#[test]
fn redo_deletion_of_marked_text_in_movable_list() {
    let (doc, list, mut undo) = setup();
    add_block(&list);
    doc.commit();
    let created = rich_value(&list);
    list.delete(0, 1).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(list.len(), 0);
    assert!(undo.undo().unwrap());
    assert_eq!(rich_value(&list), created);
}

#[test]
fn undo_set_that_replaces_with_marked_text_in_movable_list() {
    let (doc, list, mut undo) = setup();
    list.insert(0, "old").unwrap();
    doc.commit();
    let text = list.set_container(0, LoroText::new()).unwrap();
    text.insert(0, "bold plain").unwrap();
    text.mark(0..4, "bold", true).unwrap();
    doc.commit();
    let replaced = text.get_richtext_value().to_json_value();
    assert!(undo.undo().unwrap());
    assert_eq!(list.get_deep_value().to_json_value(), json!(["old"]));
    assert!(undo.redo().unwrap());
    let text = list
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    assert_eq!(text.get_richtext_value().to_json_value(), replaced);
}
