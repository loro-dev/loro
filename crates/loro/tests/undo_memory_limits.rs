use loro::UndoManager;

mod common;
use common::{peer, send};

#[test]
fn checkpoint_for_imported_same_peer_edits_transforms_against_remote_text() {
    let source = peer(1);
    source.get_text("text").insert(0, "local").unwrap();
    source.commit();

    let doc = peer(1);
    let mut undo = UndoManager::new(&doc);
    send(&source, &doc);
    undo.record_new_checkpoint().unwrap();

    let remote = doc.fork();
    remote.set_peer_id(2).unwrap();
    remote.get_text("text").insert(0, "remote-").unwrap();
    remote.commit();
    send(&remote, &doc);
    assert_eq!(doc.get_text("text").to_string(), "remote-local");
    assert!(undo.undo().unwrap());
    assert_eq!(doc.get_text("text").to_string(), "remote-");
    assert!(undo.redo().unwrap());
    assert_eq!(doc.get_text("text").to_string(), "remote-local");
}
