//! Undo and redo of a tree deletion bring the node's whole subtree back as it
//! is: every node, metadata map and child container keeps its id and its
//! content (loro-dev/loro#1361). See context/undo-tree-revive.md.

use loro::ToJson;
use loro::{
    ContainerID, ContainerTrait, ExportMode, LoroDoc, LoroList, LoroMap, LoroMovableList, LoroText,
    LoroValue, TreeID, TreeParentId, UndoManager,
};
use serde_json::json;

const KEYS: [&str; 8] = [
    "list",
    "movable",
    "text",
    "map",
    "mergeableList",
    "mergeableMovable",
    "mergeableText",
    "mergeableMap",
];

fn peer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

fn undo_manager(doc: &LoroDoc) -> UndoManager {
    let mut undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
}

fn sync(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

/// One container of each kind, regular and mergeable, in `node`'s metadata.
fn fill(doc: &LoroDoc, node: TreeID) {
    let data = doc.get_tree("t").get_meta(node).unwrap();
    let list = data.insert_container("list", LoroList::new()).unwrap();
    let movable = data
        .insert_container("movable", LoroMovableList::new())
        .unwrap();
    let text = data.insert_container("text", LoroText::new()).unwrap();
    let map = data.insert_container("map", LoroMap::new()).unwrap();
    let m_list = data.ensure_mergeable_list("mergeableList").unwrap();
    let m_movable = data
        .ensure_mergeable_movable_list("mergeableMovable")
        .unwrap();
    let m_text = data.ensure_mergeable_text("mergeableText").unwrap();
    let m_map = data.ensure_mergeable_map("mergeableMap").unwrap();
    for l in [&list, &m_list] {
        l.push("a").unwrap();
        l.push("b").unwrap();
    }
    for l in [&movable, &m_movable] {
        l.push("a").unwrap();
        l.push("b").unwrap();
    }
    text.insert(0, "ab").unwrap();
    m_text.insert(0, "ab").unwrap();
    map.insert("k", 1).unwrap();
    m_map.insert("k", 1).unwrap();
    data.insert("name", "child").unwrap();
}

/// The id and value of each container in `node`'s metadata.
fn read(doc: &LoroDoc, node: TreeID) -> Vec<(ContainerID, LoroValue)> {
    let meta = doc.get_tree("t").get_meta(node).unwrap();
    KEYS.iter()
        .map(|k| {
            let v = meta.get(k).unwrap_or_else(|| panic!("{k} is missing"));
            (v.as_container().unwrap().id(), v.get_deep_value())
        })
        .collect()
}

fn meta_json(doc: &LoroDoc, node: TreeID) -> serde_json::Value {
    doc.get_tree("t")
        .get_meta(node)
        .unwrap()
        .get_deep_value()
        .to_json_value()
}

/// loro-dev/loro#1361 E: the undo wrote every descendant's metadata again, so
/// lists doubled and regular containers came back under new ids.
#[test]
fn undo_of_a_subtree_deletion_keeps_the_descendants_containers() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    let grandchild = tree.create(child).unwrap();
    fill(&doc, child);
    fill(&doc, grandchild);
    doc.commit();
    let before = (read(&doc, child), read(&doc, grandchild));
    let value = doc.get_deep_value();
    let other = peer(2);
    sync(&doc, &other);

    let mut undo = undo_manager(&doc);
    tree.delete(parent).unwrap();
    doc.commit();
    let deleted = doc.get_deep_value();
    for round in 0..3 {
        let ops = doc.len_ops();
        assert!(undo.undo().unwrap());
        assert_eq!(
            doc.len_ops() - ops,
            1,
            "round {round}: one move brings it back"
        );
        assert_eq!((read(&doc, child), read(&doc, grandchild)), before);
        assert_eq!(doc.get_deep_value(), value);
        sync(&doc, &other);
        assert_eq!(other.get_deep_value(), value, "round {round}: on the peer");
        assert_eq!((read(&other, child), read(&other, grandchild)), before);

        let ops = doc.len_ops();
        assert!(undo.redo().unwrap());
        assert_eq!(doc.len_ops() - ops, 1, "round {round}: one delete");
        assert_eq!(doc.get_deep_value(), deleted);
        sync(&doc, &other);
        assert_eq!(other.get_deep_value(), deleted);
    }
}

/// The same through the path that checks the document out: an undo item whose
/// ops are split by another peer's change.
#[test]
fn undo_by_checkout_of_a_subtree_deletion_keeps_the_descendants_containers() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    fill(&doc, child);
    doc.commit();
    let before = read(&doc, child);
    let other = peer(2);
    sync(&doc, &other);

    let mut undo = undo_manager(&doc);
    undo.group_start().unwrap();
    tree.delete(parent).unwrap();
    doc.commit();
    other.get_map("elsewhere").insert("k", 1).unwrap();
    other.commit();
    sync(&other, &doc);
    doc.get_map("mine").insert("k", 1).unwrap();
    doc.commit();
    undo.group_end();
    let deleted = doc.get_deep_value();

    for round in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(read(&doc, child), before, "round {round}");
        sync(&doc, &other);
        assert_eq!(read(&other, child), before, "round {round}: on the peer");
        assert_eq!(other.get_deep_value(), doc.get_deep_value());
        assert!(undo.redo().unwrap());
        assert_eq!(doc.get_deep_value(), deleted, "round {round}");
    }
}

/// `revert_to` applies a checkout's diff too.
#[test]
fn revert_to_before_a_subtree_deletion_keeps_the_descendants_containers() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    fill(&doc, child);
    doc.commit();
    let before = read(&doc, child);
    let value = doc.get_deep_value();
    let version = doc.state_frontiers();
    tree.delete(parent).unwrap();
    doc.commit();

    doc.revert_to(&version).unwrap();
    doc.commit();
    assert_eq!(read(&doc, child), before);
    assert_eq!(doc.get_deep_value(), value);
}

/// The metadata of a node opened from a snapshot is not loaded until it is
/// read. Undoing the deletion of such a leaf took it for empty and cleared it.
#[test]
fn undo_of_a_leaf_deletion_keeps_metadata_that_was_never_loaded() {
    let src = peer(1);
    let tree = src.get_tree("t");
    let root = tree.create(TreeParentId::Root).unwrap();
    let leaf = tree.create(root).unwrap();
    tree.get_meta(leaf).unwrap().insert("name", "leaf").unwrap();
    src.commit();
    let doc = peer(2);
    doc.import(&src.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    let mut undo = undo_manager(&doc);
    let tree = doc.get_tree("t");
    tree.delete(leaf).unwrap();
    doc.commit();

    for round in 0..2 {
        let ops = doc.len_ops();
        assert!(undo.undo().unwrap());
        assert_eq!(doc.len_ops() - ops, 1, "round {round}");
        assert_eq!(meta_json(&doc, leaf), json!({"name": "leaf"}));
        assert!(undo.redo().unwrap());
        assert!(tree.is_node_deleted(&leaf).unwrap());
    }
}

/// What another peer wrote inside the subtree while it was deleted here comes
/// back with it: the undo reverts this peer's deletion, nothing else.
#[test]
fn undo_of_a_subtree_deletion_keeps_what_a_peer_wrote_inside_it() {
    let a = peer(1);
    let tree = a.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    fill(&a, child);
    a.commit();
    let b = peer(2);
    sync(&a, &b);

    let mut undo = undo_manager(&a);
    tree.delete(parent).unwrap();
    a.commit();
    // B has not seen the deletion yet.
    let b_meta = b.get_tree("t").get_meta(child).unwrap();
    b_meta.insert("theirs", 2).unwrap();
    b_meta.insert("name", "renamed by b").unwrap();
    b_meta
        .ensure_mergeable_list("mergeableList")
        .unwrap()
        .push("c")
        .unwrap();
    let b_node = b.get_tree("t").create(child).unwrap();
    b.get_tree("t")
        .get_meta(b_node)
        .unwrap()
        .insert("name", "b's node")
        .unwrap();
    b.commit();
    sync(&b, &a);
    sync(&a, &b);
    assert!(tree.is_node_deleted(&child).unwrap());

    let ops = a.len_ops();
    assert!(undo.undo().unwrap());
    assert_eq!(a.len_ops() - ops, 1);
    let meta = meta_json(&a, child);
    assert_eq!(meta["theirs"], json!(2));
    assert_eq!(meta["name"], json!("renamed by b"));
    assert_eq!(meta["mergeableList"], json!(["a", "b", "c"]));
    assert_eq!(meta_json(&a, b_node), json!({"name": "b's node"}));
    assert!(!tree.is_node_deleted(&b_node).unwrap());
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

/// The same on both paths: `grouped` puts the deletion in one undo item with a
/// later edit, split by the peer's change, which undo handles by checking the
/// document out. A checkout of this peer's own versions does not see what the
/// other peer wrote, and it used to write the subtree's old state over it
/// (the name back to `base`, `added` deleted), for every peer.
#[test]
fn undo_of_a_subtree_deletion_keeps_a_peers_writes_on_both_paths() {
    for grouped in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let parent = tree.create(TreeParentId::Root).unwrap();
        let child = tree.create(parent).unwrap();
        let meta = tree.get_meta(child).unwrap();
        meta.insert("name", "base").unwrap();
        meta.insert_container("list", LoroList::new())
            .unwrap()
            .push("a")
            .unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        if grouped {
            undo.group_start().unwrap();
        }
        tree.delete(parent).unwrap();
        a.commit();
        // B has not seen the deletion yet.
        let b_meta = b.get_tree("t").get_meta(child).unwrap();
        b_meta.insert("name", "remote").unwrap();
        b_meta.insert("added", true).unwrap();
        b_meta
            .get("list")
            .unwrap()
            .into_container()
            .unwrap()
            .into_list()
            .unwrap()
            .push("b")
            .unwrap();
        b.commit();
        sync(&b, &a);
        if grouped {
            a.get_map("other").insert("k", 1).unwrap();
            a.commit();
            undo.group_end();
        }
        assert_eq!(undo.undo_count(), 1, "grouped {grouped}");

        let expected = json!({"name": "remote", "added": true, "list": ["a", "b"]});
        for round in 0..2 {
            assert!(undo.undo().unwrap());
            assert!(!tree.is_node_deleted(&child).unwrap());
            assert_eq!(
                meta_json(&a, child),
                expected,
                "grouped {grouped} round {round}"
            );
            if grouped {
                // The later edit of the same item is undone with it.
                assert_eq!(
                    a.get_map("other").get_deep_value().to_json_value(),
                    json!({})
                );
                b.get_map("other");
            }
            sync(&a, &b);
            assert_eq!(
                meta_json(&b, child),
                expected,
                "grouped {grouped} round {round}"
            );
            assert_eq!(a.get_deep_value(), b.get_deep_value());
            assert!(undo.redo().unwrap());
            assert!(tree.is_node_deleted(&child).unwrap());
        }
    }
}

/// A deletes a subtree and undoes it; B then moves the node that came back.
/// A's redo would delete the node B has just placed, with everything below
/// it. B's move is the node's winning op now, not A's, so the redo leaves the
/// node alone. `by_checkout`: the step also edits a mergeable list, which
/// makes undo and redo check the document out.
#[test]
fn redo_of_a_deletion_leaves_a_node_a_peer_moved_since() {
    for by_checkout in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let parent = tree.create(TreeParentId::Root).unwrap();
        let child = tree.create(parent).unwrap();
        let elsewhere = tree.create(TreeParentId::Root).unwrap();
        tree.get_meta(child).unwrap().insert("name", "c").unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        if by_checkout {
            tree.get_meta(elsewhere)
                .unwrap()
                .ensure_mergeable_list("log")
                .unwrap()
                .push(1)
                .unwrap();
        }
        tree.delete(parent).unwrap();
        a.commit();
        assert!(undo.undo().unwrap());
        assert!(!tree.is_node_deleted(&parent).unwrap());
        sync(&a, &b);
        b.get_tree("t").mov(parent, elsewhere).unwrap();
        b.commit();
        sync(&b, &a);

        undo.redo().unwrap();
        assert!(
            !tree.is_node_deleted(&parent).unwrap(),
            "by_checkout {by_checkout}"
        );
        assert!(!tree.is_node_deleted(&child).unwrap());
        assert_eq!(tree.parent(parent), Some(TreeParentId::Node(elsewhere)));
        assert_eq!(meta_json(&a, child), json!({"name": "c"}));
        sync(&a, &b);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        assert!(!b.get_tree("t").is_node_deleted(&parent).unwrap());
    }
}

/// Without a later move by anyone else the redo deletes the node, also when
/// another peer edited other nodes in between.
#[test]
fn redo_of_a_deletion_still_deletes_when_no_peer_moved_the_node() {
    let a = peer(1);
    let tree = a.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    let elsewhere = tree.create(TreeParentId::Root).unwrap();
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    tree.delete(parent).unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    sync(&a, &b);
    // B moves another node and renames the child; neither is the node's move.
    b.get_tree("t").mov(elsewhere, parent).unwrap();
    b.get_tree("t")
        .get_meta(child)
        .unwrap()
        .insert("name", "b")
        .unwrap();
    b.commit();
    sync(&b, &a);

    assert!(undo.redo().unwrap());
    assert!(tree.is_node_deleted(&parent).unwrap());
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

/// A step that edits a node and then deletes its parent: the undo brings the
/// subtree back and reverts the edit, and the redo is one deletion again.
#[test]
fn undo_of_an_edit_followed_by_the_deletion_of_its_subtree() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let parent = tree.create(TreeParentId::Root).unwrap();
    let child = tree.create(parent).unwrap();
    fill(&doc, child);
    doc.commit();
    let value = doc.get_deep_value();
    let before = read(&doc, child);

    let mut undo = undo_manager(&doc);
    tree.get_meta(child).unwrap().insert("name", "z").unwrap();
    tree.get_meta(child).unwrap().insert("added", true).unwrap();
    tree.delete(parent).unwrap();
    doc.commit();
    let deleted = doc.get_deep_value();
    for round in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_deep_value(), value, "round {round}");
        assert_eq!(read(&doc, child), before);
        assert!(undo.redo().unwrap());
        assert_eq!(doc.get_deep_value(), deleted, "round {round}");
    }
}

/// Moving the children out and deleting the group, in one step.
#[test]
fn undo_and_redo_of_an_ungroup() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let group = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(group)
        .unwrap()
        .insert("name", "group")
        .unwrap();
    let outside = tree.create(TreeParentId::Root).unwrap();
    let children: Vec<TreeID> = (0..4).map(|_| tree.create(group).unwrap()).collect();
    for (i, c) in children.iter().enumerate() {
        tree.get_meta(*c).unwrap().insert("i", i as i64).unwrap();
    }
    doc.commit();
    let value = doc.get_deep_value();

    let mut undo = undo_manager(&doc);
    for c in &children {
        tree.mov(*c, outside).unwrap();
    }
    tree.delete(group).unwrap();
    doc.commit();
    let ungrouped = doc.get_deep_value();
    for round in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_deep_value(), value, "round {round}");
        assert!(undo.redo().unwrap());
        assert_eq!(doc.get_deep_value(), ungrouped, "round {round}");
    }
}

/// A merged item that creates a node, moves it and deletes it again.
#[test]
fn undo_of_a_group_that_creates_and_deletes_a_node() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let a = tree.create(TreeParentId::Root).unwrap();
    let b = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(b).unwrap().insert("name", "b").unwrap();
    doc.commit();
    let value = doc.get_deep_value();

    let mut undo = undo_manager(&doc);
    undo.group_start().unwrap();
    let copy = tree.create(a).unwrap();
    tree.get_meta(copy).unwrap().insert("name", "copy").unwrap();
    doc.commit();
    tree.mov(copy, b).unwrap();
    doc.commit();
    tree.delete(copy).unwrap();
    tree.get_meta(b).unwrap().insert("name", "moved").unwrap();
    doc.commit();
    undo.group_end();
    let edited = doc.get_deep_value();
    for round in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_deep_value(), value, "round {round}");
        assert!(undo.redo().unwrap());
        assert_eq!(doc.get_deep_value(), edited, "round {round}");
    }
}

/// Deleting again a node an undo brought back, and a node whose metadata was
/// written in the same session.
#[test]
fn undo_of_repeated_deletions() {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let root = tree.create(TreeParentId::Root).unwrap();
    doc.commit();
    let mut undo = undo_manager(&doc);
    let node = tree.create(root).unwrap();
    tree.get_meta(node).unwrap().insert("name", "new").unwrap();
    doc.commit();
    let value = doc.get_deep_value();
    for round in 0..3 {
        tree.delete(node).unwrap();
        doc.commit();
        let ops = doc.len_ops();
        assert!(undo.undo().unwrap());
        assert_eq!(doc.len_ops() - ops, 1, "round {round}");
        assert_eq!(doc.get_deep_value(), value, "round {round}");
    }
}

/// A peer deletes a node this peer moved. The deletion is the op in effect on
/// the node's position, so undoing the move leaves the node deleted, as undo
/// of a movable-list move leaves a remotely deleted element (context/undo-log.md,
/// "Which ops an undo may revert"). Until tree positions followed that rule
/// the undo moved the node back, alive (loro-dev/loro#1311 was about its
/// metadata then).
#[test]
fn undo_of_a_move_of_a_node_a_peer_deleted_leaves_it_deleted() {
    let a = peer(1);
    let tree = a.get_tree("t");
    let node = tree.create(TreeParentId::Root).unwrap();
    let target = tree.create(TreeParentId::Root).unwrap();
    fill(&a, node);
    a.commit();
    let b = peer(2);
    sync(&a, &b);

    let mut undo = undo_manager(&a);
    tree.mov(node, target).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree("t").delete(node).unwrap();
    b.commit();
    sync(&b, &a);
    assert!(tree.is_node_deleted(&node).unwrap());

    let ops = a.len_ops();
    assert!(!undo.undo().unwrap());
    assert!(tree.is_node_deleted(&node).unwrap());
    assert_eq!(a.len_ops(), ops, "the undo wrote nothing");
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
}

/// One random tree edit on `doc`: create, move, delete, or an edit of a node's
/// metadata (a value, a text, a list; with `mergeable`, a mergeable list too).
fn random_edit(doc: &LoroDoc, rng: &mut Rng, mergeable: bool) {
    let tree = doc.get_tree("t");
    let alive: Vec<TreeID> = tree.get_nodes(false).into_iter().map(|n| n.id).collect();
    let pick = |rng: &mut Rng| alive[rng.next(alive.len())];
    if alive.len() < 3 {
        let parent = if alive.is_empty() || rng.next(2) == 0 {
            TreeParentId::Root
        } else {
            TreeParentId::Node(pick(rng))
        };
        let node = tree.create(parent).unwrap();
        tree.get_meta(node).unwrap().insert("name", "new").unwrap();
        return;
    }
    match rng.next(10) {
        0 | 1 => {
            let node = tree.create(pick(rng)).unwrap();
            let meta = tree.get_meta(node).unwrap();
            meta.insert("name", rng.next(100) as i64).unwrap();
            if rng.next(2) == 0 {
                meta.insert_container("text", LoroText::new())
                    .unwrap()
                    .insert(0, "abc")
                    .unwrap();
            }
        }
        2 | 3 => {
            let (node, parent) = (pick(rng), pick(rng));
            // A move under itself or its own subtree is refused.
            let _ = tree.mov(node, parent);
        }
        4 | 5 => tree.delete(pick(rng)).unwrap(),
        6 => {
            let meta = tree.get_meta(pick(rng)).unwrap();
            if rng.next(4) == 0 {
                meta.delete("name").unwrap();
            } else {
                meta.insert("name", rng.next(100) as i64).unwrap();
            }
        }
        7 => {
            let meta = tree.get_meta(pick(rng)).unwrap();
            let text = match meta.get("text") {
                Some(text) => text.into_container().unwrap().into_text().unwrap(),
                None => meta.insert_container("text", LoroText::new()).unwrap(),
            };
            let len = text.len_unicode();
            if len > 2 && rng.next(2) == 0 {
                text.delete(rng.next(len - 1), 1).unwrap();
            } else {
                text.insert(rng.next(len + 1), "xy").unwrap();
            }
        }
        8 => {
            let meta = tree.get_meta(pick(rng)).unwrap();
            let list = match meta.get("list") {
                Some(list) => list.into_container().unwrap().into_list().unwrap(),
                None => meta.insert_container("list", LoroList::new()).unwrap(),
            };
            if list.len() > 1 && rng.next(2) == 0 {
                list.delete(rng.next(list.len()), 1).unwrap();
            } else {
                list.push(rng.next(100) as i64).unwrap();
            }
        }
        _ => {
            let meta = tree.get_meta(pick(rng)).unwrap();
            if mergeable {
                meta.ensure_mergeable_list("log")
                    .unwrap()
                    .push(rng.next(100) as i64)
                    .unwrap();
            } else {
                meta.insert("flag", rng.next(2) == 0).unwrap();
            }
        }
    }
}

/// `UNDO_TREE_SEEDS=3000` for a wider sweep, `UNDO_TREE_SEED_START` to begin
/// at one seed.
fn seeds() -> std::ops::Range<u64> {
    let var = |name: &str| std::env::var(name).ok().and_then(|s| s.parse().ok());
    var("UNDO_TREE_SEED_START").unwrap_or(0)..var("UNDO_TREE_SEEDS").unwrap_or(150)
}

/// One peer: every undo returns to the state before its step and every redo to
/// the state after it, whatever mix of tree and metadata edits the steps hold.
/// With `LORO_VERIFY_UNDO_LOG` each recorded inverse is also compared with the
/// checkout's.
#[test]
fn random_tree_steps_undo_and_redo_to_the_recorded_states() {
    for seed in seeds() {
        let mut rng = Rng(seed);
        let mergeable = seed % 3 == 0;
        let src = peer(1);
        for _ in 0..12 {
            random_edit(&src, &mut rng, mergeable);
        }
        src.commit();
        // Opened from a snapshot on odd seeds: containers are loaded lazily.
        let doc = peer(2);
        if seed % 2 == 1 {
            doc.import(&src.export(ExportMode::Snapshot).unwrap())
                .unwrap();
        } else {
            sync(&src, &doc);
        }
        let mut undo = undo_manager(&doc);
        let mut states = vec![doc.get_deep_value()];
        for _ in 0..8 {
            let grouped = rng.next(4) == 0;
            if grouped {
                undo.group_start().unwrap();
            }
            for _ in 0..1 + rng.next(3) {
                for _ in 0..1 + rng.next(3) {
                    random_edit(&doc, &mut rng, mergeable);
                }
                doc.commit();
                // Outside a group each commit is a step of its own.
                if !grouped && doc.get_deep_value() != *states.last().unwrap() {
                    states.push(doc.get_deep_value());
                }
            }
            if grouped {
                undo.group_end();
                if doc.get_deep_value() != *states.last().unwrap() {
                    states.push(doc.get_deep_value());
                }
            }
        }
        let steps = undo.undo_count();
        for round in 0..2 {
            let mut at = states.len() - 1;
            let mut undone = 0;
            while undo.can_undo() {
                // `false` for a step whose undo has nothing to write, such as
                // the deletion of a key that did not exist.
                undo.undo().unwrap();
                undone += 1;
                let value = doc.get_deep_value();
                // A step that changed nothing visible stays at the same state.
                if at > 0 && value == states[at - 1] {
                    at -= 1;
                } else {
                    assert_eq!(value, states[at], "seed {seed} round {round} undo {undone}");
                }
            }
            // A step with nothing to write leaves no redo item, so later
            // rounds can have fewer steps. One that is found to have nothing
            // to write when the step above it is undone is dropped without a
            // call (context/undo-history-boundaries.md, "Dead steps are
            // dropped").
            if round == 0 {
                assert!(undone <= steps, "seed {seed}");
            }
            assert_eq!(doc.get_deep_value(), states[0], "seed {seed} round {round}");
            while undo.can_redo() {
                undo.redo().unwrap();
            }
            assert_eq!(
                doc.get_deep_value(),
                *states.last().unwrap(),
                "seed {seed} round {round}"
            );
        }
    }
}

/// Whether an undo or redo went through. Moving a node back is refused when a
/// peer has since moved its old parent below it, and the step then stays on
/// its stack (loro-dev/loro#1359; one seed in 3000 here).
fn step(seed: u64, result: loro::LoroResult<bool>) -> bool {
    match result {
        Ok(_) => true,
        Err(loro::LoroError::TreeError(loro::LoroTreeError::CyclicMoveError)) => false,
        Err(e) => panic!("seed {seed}: {e}"),
    }
}

/// Two peers editing the same tree, one of them undoing and redoing between
/// syncs: no step fails, and both converge.
#[test]
fn random_tree_undo_with_a_concurrent_peer_converges() {
    for seed in seeds() {
        let mut rng = Rng(seed ^ 0x9e3779b97f4a7c15);
        let mergeable = seed % 3 == 0;
        let a = peer(1);
        for _ in 0..10 {
            random_edit(&a, &mut rng, mergeable);
        }
        a.commit();
        let b = peer(2);
        sync(&a, &b);
        let mut undo = undo_manager(&a);
        for _ in 0..12 {
            match rng.next(6) {
                0 | 1 => {
                    for _ in 0..1 + rng.next(3) {
                        random_edit(&a, &mut rng, mergeable);
                    }
                    a.commit();
                }
                2 => {
                    for _ in 0..1 + rng.next(3) {
                        random_edit(&b, &mut rng, mergeable);
                    }
                    b.commit();
                }
                3 => {
                    step(seed, undo.undo());
                }
                4 => {
                    step(seed, undo.redo());
                }
                _ => {
                    sync(&a, &b);
                    sync(&b, &a);
                }
            }
        }
        while undo.can_undo() {
            if !step(seed, undo.undo()) {
                break;
            }
        }
        sync(&a, &b);
        sync(&b, &a);
        assert_eq!(a.get_deep_value(), b.get_deep_value(), "seed {seed}");
        a.check_state_correctness_slow();
        b.check_state_correctness_slow();
    }
}

/// Forces the step that holds the next ops to check out (a mergeable
/// container is not recorded), so both undo paths are tested.
fn force_checkout(doc: &LoroDoc, node: TreeID) {
    doc.get_tree("t")
        .get_meta(node)
        .unwrap()
        .ensure_mergeable_list("log")
        .unwrap()
        .push(1)
        .unwrap();
}

/// B moves the node to P, A moves it to Q, A undoes that: the node is at P
/// again, where B put it, by an op of A. That place is still B's: A's undo of
/// the earlier creation must not delete the node (context/undo-log.md, "a
/// value an undo restored keeps its writer").
#[test]
fn undo_leaves_a_position_an_earlier_undo_restored_for_a_peer() {
    for by_checkout in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let p = tree.create(TreeParentId::Root).unwrap();
        let q = tree.create(TreeParentId::Root).unwrap();
        let other = tree.create(TreeParentId::Root).unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        if by_checkout {
            force_checkout(&a, other);
        }
        let node = tree.create(TreeParentId::Root).unwrap();
        a.commit();
        sync(&a, &b);
        b.get_tree("t").mov(node, p).unwrap();
        b.commit();
        sync(&b, &a);
        if by_checkout {
            force_checkout(&a, other);
        }
        tree.mov(node, q).unwrap();
        a.commit();

        assert!(undo.undo().unwrap());
        assert_eq!(tree.parent(node), Some(TreeParentId::Node(p)));
        undo.undo().unwrap();
        assert!(
            !tree.is_node_deleted(&node).unwrap(),
            "by_checkout {by_checkout}"
        );
        assert_eq!(tree.parent(node), Some(TreeParentId::Node(p)));
        sync(&a, &b);
        sync(&b, &a);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        assert_eq!(b.get_tree("t").parent(node), Some(TreeParentId::Node(p)));
    }
}

/// The same with an earlier move instead of the creation: its undo is a move
/// back, which must not take the node from where B put it.
#[test]
fn undo_of_a_move_leaves_a_position_an_earlier_undo_restored_for_a_peer() {
    for by_checkout in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let p = tree.create(TreeParentId::Root).unwrap();
        let q = tree.create(TreeParentId::Root).unwrap();
        let r = tree.create(TreeParentId::Root).unwrap();
        let node = tree.create(TreeParentId::Root).unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        if by_checkout {
            force_checkout(&a, r);
        }
        tree.mov(node, r).unwrap();
        a.commit();
        sync(&a, &b);
        b.get_tree("t").mov(node, p).unwrap();
        b.commit();
        sync(&b, &a);
        if by_checkout {
            force_checkout(&a, r);
        }
        tree.mov(node, q).unwrap();
        a.commit();

        assert!(undo.undo().unwrap());
        assert_eq!(tree.parent(node), Some(TreeParentId::Node(p)));
        undo.undo().unwrap();
        assert_eq!(
            tree.parent(node),
            Some(TreeParentId::Node(p)),
            "by_checkout {by_checkout}"
        );
        // The redo of the first undo is this peer's own move again.
        while undo.can_redo() {
            undo.redo().unwrap();
        }
        assert_eq!(tree.parent(node), Some(TreeParentId::Node(q)));
        sync(&a, &b);
        sync(&b, &a);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
    }
}

/// A deletes a node; B, who has not seen that, moves it elsewhere with a later
/// op, which wins and brings it back. Undoing the deletion would move it to
/// its old place: B's move is in effect, so the undo leaves the node where B
/// put it.
#[test]
fn undo_of_a_deletion_leaves_a_node_a_peer_moved_since() {
    for by_checkout in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let p = tree.create(TreeParentId::Root).unwrap();
        let home = tree.create(TreeParentId::Root).unwrap();
        let node = tree.create(home).unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        if by_checkout {
            force_checkout(&a, p);
        }
        tree.delete(node).unwrap();
        a.commit();
        // Later than the deletion: the highest lamport wins.
        let meta = b.get_tree("t").get_meta(p).unwrap();
        for i in 0..8 {
            meta.insert("n", i).unwrap();
        }
        b.get_tree("t").mov(node, p).unwrap();
        b.commit();
        sync(&b, &a);
        assert_eq!(tree.parent(node), Some(TreeParentId::Node(p)));

        undo.undo().unwrap();
        assert_eq!(
            tree.parent(node),
            Some(TreeParentId::Node(p)),
            "by_checkout {by_checkout}"
        );
        sync(&a, &b);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
    }
}

/// B moves a node after A did: undoing A's move would take it from where B
/// put it, so the undo leaves it. Without B's move the undo moves it back.
#[test]
fn undo_of_a_move_leaves_a_node_a_peer_moved_since() {
    for peer_moves in [false, true] {
        let a = peer(1);
        let tree = a.get_tree("t");
        let p = tree.create(TreeParentId::Root).unwrap();
        let q = tree.create(TreeParentId::Root).unwrap();
        let node = tree.create(TreeParentId::Root).unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);

        let mut undo = undo_manager(&a);
        tree.mov(node, q).unwrap();
        a.commit();
        sync(&a, &b);
        if peer_moves {
            b.get_tree("t").mov(node, p).unwrap();
        } else {
            b.get_tree("t")
                .get_meta(node)
                .unwrap()
                .insert("name", "b")
                .unwrap();
        }
        b.commit();
        sync(&b, &a);

        undo.undo().unwrap();
        let expected = if peer_moves {
            TreeParentId::Node(p)
        } else {
            TreeParentId::Root
        };
        assert_eq!(tree.parent(node), Some(expected), "peer_moves {peer_moves}");
        sync(&a, &b);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
    }
}
