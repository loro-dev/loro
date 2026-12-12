//! Undo and redo bring a deleted tree node back with the same id, metadata and
//! children instead of making a new node (loro-dev/loro#1212, #938 and #1311).

use loro::{LoroDoc, LoroText, LoroValue, TreeID, TreeParentId};

mod common;
use common::{map_child_text, peer, send, undo_mgr, EventRecorder, TwoPeerUndo};

fn name_of(doc: &LoroDoc, id: TreeID) -> Option<String> {
    let meta = doc.get_tree("t").get_meta(id).ok()?;
    match meta.get("name")?.into_value().ok()? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

/// Every node called `name`, live or deleted, with whether it's deleted.
fn nodes_named(doc: &LoroDoc, name: &str) -> Vec<(TreeID, bool)> {
    let tree = doc.get_tree("t");
    tree.get_nodes(true)
        .into_iter()
        .filter(|n| name_of(doc, n.id).as_deref() == Some(name))
        .map(|n| (n.id, tree.is_node_deleted(&n.id).unwrap()))
        .collect()
}

/// loro-dev/loro#1212: undo of a move into or out of a deleted parent.
#[test]
fn undo_move_with_deleted_parent_keeps_node_id() {
    for into in [true, false] {
        let doc = peer(1);
        let tree = doc.get_tree("t");
        let p = tree.create(TreeParentId::Root).unwrap();
        tree.get_meta(p).unwrap().insert("name", "P").unwrap();
        tree.get_meta(tree.create(TreeParentId::Root).unwrap())
            .unwrap()
            .insert("name", "O")
            .unwrap();
        tree.delete(p).unwrap();
        doc.set_next_commit_origin("setup");
        doc.commit();
        let n = tree.create(TreeParentId::Root).unwrap();
        let meta = tree.get_meta(n).unwrap();
        meta.insert("name", "N").unwrap();
        meta.insert_container("text", LoroText::new())
            .unwrap()
            .insert(0, "words")
            .unwrap();
        doc.set_next_commit_origin("setup");
        doc.commit();
        if !into {
            tree.mov(n, p).unwrap();
            doc.set_next_commit_origin("setup");
            doc.commit();
        }

        let mut undo = undo_mgr(&doc);
        undo.add_exclude_origin_prefix("setup");
        let target = if into {
            TreeParentId::Node(p)
        } else {
            TreeParentId::Root
        };
        tree.mov(n, target).unwrap();
        doc.commit();
        let moved = nodes_named(&doc, "N");
        assert_eq!(moved, vec![(n, into)], "into={into}");

        for _ in 0..2 {
            assert!(undo.undo().unwrap());
            assert_eq!(nodes_named(&doc, "N"), vec![(n, !into)], "into={into}");
            assert!(undo.redo().unwrap());
            assert_eq!(nodes_named(&doc, "N"), moved, "into={into}");
        }
        assert!(undo.undo().unwrap());
        assert_eq!(
            map_child_text(&tree.get_meta(n).unwrap(), "text").to_string(),
            "words"
        );
    }
}

/// loro-dev/loro#938: redo of a node creation, then redo of an edit to text
/// keyed by the node's id.
#[test]
fn redo_create_then_edit_keeps_node_id() {
    let doc = peer(1);
    let mut undo = undo_mgr(&doc);
    undo.add_exclude_origin_prefix("setup");
    let tree = doc.get_tree("tree");
    let root = tree.create(TreeParentId::Root).unwrap();
    let a = tree.create(root).unwrap();
    let text_a = doc.get_text(format!("text_{a}"));
    text_a.insert(0, "Hello World").unwrap();
    doc.set_next_commit_origin("setup");
    doc.commit();

    text_a.delete(5, 6).unwrap();
    let b = tree.create(root).unwrap();
    let text_b = doc.get_text(format!("text_{b}"));
    text_b.insert(0, " World").unwrap();
    doc.commit();
    text_b.insert(0, "你好").unwrap();
    doc.commit();

    assert!(undo.undo().unwrap());
    assert!(undo.undo().unwrap());
    assert_eq!(text_a.to_string(), "Hello World");
    assert!(tree.is_node_deleted(&b).unwrap());

    assert!(undo.redo().unwrap());
    assert_eq!(tree.children(root).unwrap(), vec![a, b]);
    assert!(undo.redo().unwrap());
    assert_eq!(text_b.to_string(), "你好 World");
    assert_eq!(text_a.to_string(), "Hello");
}

/// loro-dev/loro#1311: undoing a move of a node that a remote undo deleted.
#[test]
fn undo_move_of_remotely_deleted_node_makes_no_empty_node() {
    let mut t = TwoPeerUndo::new(1, 2);
    let t0 = t.a.get_tree("t");
    let t1 = t.b.get_tree("t");

    let a = t0.create(TreeParentId::Root).unwrap();
    t0.get_meta(a).unwrap().insert("name", "A").unwrap();
    t.a.commit();
    let b = t1.create(TreeParentId::Root).unwrap();
    t1.get_meta(b).unwrap().insert("name", "B").unwrap();
    t.b.commit();
    send(&t.a, &t.b);
    t1.mov(a, b).unwrap();
    t.b.commit();
    t1.delete(b).unwrap();
    t.b.commit();
    assert!(t.undo_b());
    assert!(t.undo_a());
    send(&t.a, &t.b);
    t.undo_b();

    for id in t1.nodes() {
        if t1.is_node_deleted(&id).unwrap() {
            continue;
        }
        let name = name_of(&t.b, id);
        assert!(name.is_some(), "live node {id} has no data");
    }
    assert_eq!(
        t1.get_nodes(true)
            .iter()
            .filter(|n| name_of(&t.b, n.id).as_deref() == Some("A"))
            .count(),
        1,
        "A was copied"
    );
}

/// A revived node keeps its data, so undo's event carries it, as an import's
/// does: a doc that applies the events ends up with the same state.
#[test]
fn undo_event_of_revived_node_carries_its_data() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let n = tree.create(TreeParentId::Root).unwrap();
    let meta = tree.get_meta(n).unwrap();
    meta.insert("name", "N").unwrap();
    meta.insert_container("text", LoroText::new())
        .unwrap()
        .insert(0, "words")
        .unwrap();
    let child = tree.create(n).unwrap();
    tree.get_meta(child).unwrap().insert("name", "C").unwrap();
    doc.commit();
    let mirror = peer(2);
    send(&doc, &mirror);

    let mut undo = undo_mgr(&doc);
    tree.delete(n).unwrap();
    doc.commit();
    send(&doc, &mirror);

    let recorder = EventRecorder::subscribe(&doc);
    assert!(undo.undo().unwrap());
    doc.commit();
    assert_eq!(nodes_named(&doc, "N"), vec![(n, false)]);

    recorder.drain_to(&mirror);
    assert_eq!(mirror.get_deep_value(), doc.get_deep_value());
}
