use loro::{LoroDoc, LoroText, TreeParentId};

mod common;
use common::{from_snapshot, map_child_text, peer, send, undo_mgr};

/// loro-dev/loro#1310: undoing text typed into a tree node's data must not
/// panic after a remote peer created a sibling node.
#[test]
fn undo_text_in_tree_node_after_remote_sibling_create() {
    let a = peer(1);
    let root = a.get_tree("tree").create(TreeParentId::Root).unwrap();
    a.commit();

    let b = from_snapshot(&a);
    b.set_peer_id(2).unwrap();
    let mut undo = undo_mgr(&b);
    let tree = b.get_tree("tree");
    let node = tree.create(root).unwrap();
    let text = tree
        .get_meta(node)
        .unwrap()
        .insert_container("t", LoroText::new())
        .unwrap();
    b.commit();
    text.insert(0, "ab").unwrap();
    b.commit();

    a.get_tree("tree").create(root).unwrap();
    a.commit();
    send(&a, &b);

    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "");
    assert!(undo.undo().unwrap());
    assert!(!tree.contains(node) || tree.is_node_deleted(&node).unwrap());
}

fn paragraph_with_text(doc: &LoroDoc, s: &str) -> LoroText {
    let tree = doc.get_tree("tree");
    tree.enable_fractional_index(0);
    let node = tree.create_at(TreeParentId::Root, 0).unwrap();
    let meta = tree.get_meta(node).unwrap();
    meta.insert("kind", "paragraph").unwrap();
    let text = meta.insert_container("content", LoroText::new()).unwrap();
    text.insert(0, s).unwrap();
    doc.commit();
    text
}

/// loro-dev/loro#915: undo of a text edit in a tree node's data after
/// importing an independent doc.
#[test]
fn undo_text_in_tree_node_after_independent_import() {
    let a = peer(1);
    let text = paragraph_with_text(&a, "Hello");
    let mut undo = undo_mgr(&a);
    text.insert(5, " world").unwrap();
    a.commit();

    let b = peer(2);
    paragraph_with_text(&b, "From B");
    send(&b, &a);

    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "Hello");
}

/// The case from loro-dev/loro#980's review: the import carries a real remote
/// edit to the same text along with the re-created node.
#[test]
fn undo_text_in_tree_node_after_remote_edit_and_independent_node() {
    let a = peer(1);
    let text = paragraph_with_text(&a, "Hello");
    let c = from_snapshot(&a);
    c.set_peer_id(2).unwrap();
    let mut undo = undo_mgr(&a);
    text.insert(5, " world").unwrap();
    a.commit();

    let node = a.get_tree("tree").roots()[0];
    let c_text = map_child_text(&c.get_tree("tree").get_meta(node).unwrap(), "content");
    c_text.insert(0, "Hi ").unwrap();
    c.commit();

    let d = peer(3);
    let d_tree = d.get_tree("tree");
    d_tree.enable_fractional_index(0);
    let d_node = d_tree.create_at(TreeParentId::Root, 0).unwrap();
    d_tree
        .get_meta(d_node)
        .unwrap()
        .insert("kind", "from-d")
        .unwrap();
    d.commit();
    send(&d, &c);

    send(&c, &a);
    assert_eq!(text.to_string(), "Hi Hello world");

    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "Hi Hello");
}
