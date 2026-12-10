use loro::{LoroDoc, LoroMap, LoroText, ToJson, UndoManager};
use serde_json::json;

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
