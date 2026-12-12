use loro::{ExportMode, UndoManager};

mod common;
use common::peer;

fn remote_update(peer_id: u64, text: &str) -> Vec<u8> {
    let doc = peer(peer_id);
    doc.get_text("text").insert(0, text).unwrap();
    doc.commit();
    doc.export(ExportMode::all_updates()).unwrap()
}

fn remote_pair() -> [Vec<u8>; 2] {
    [remote_update(2, "S"), remote_update(3, "T")]
}

#[test]
fn import_batch_keeps_undo_stack() {
    let doc = peer(1);
    let mut undo = UndoManager::new(&doc);
    let text = doc.get_text("text");
    text.insert(0, "R").unwrap();
    doc.commit();
    assert!(undo.can_undo());

    doc.import_batch(&remote_pair()).unwrap();

    assert!(undo.can_undo());
    assert!(undo.undo().unwrap());
    assert!(!text.to_string().contains('R'));
}

#[test]
fn import_batch_matches_sequential_import_for_undo() {
    let [a, b] = remote_pair();
    for batched in [false, true] {
        let doc = peer(1);
        let undo = UndoManager::new(&doc);
        doc.get_text("text").insert(0, "R").unwrap();
        doc.commit();
        if batched {
            doc.import_batch(&[a.clone(), b.clone()]).unwrap();
        } else {
            doc.import(&a).unwrap();
            doc.import(&b).unwrap();
        }
        assert!(undo.can_undo(), "batched = {batched}");
    }
}

#[test]
fn import_batch_keeps_redo_stack() {
    let doc = peer(1);
    let mut undo = UndoManager::new(&doc);
    doc.get_map("local").insert("value", 1).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());
    assert!(undo.can_redo());

    doc.import_batch(&remote_pair()).unwrap();

    assert!(undo.can_redo());
    assert!(undo.redo().unwrap());
    assert!(doc.get_map("local").get("value").is_some());
    assert_eq!(doc.get_text("text").len_unicode(), 2);
}
