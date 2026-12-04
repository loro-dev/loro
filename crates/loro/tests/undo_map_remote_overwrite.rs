//! A local undo/redo must not clobber another peer's write that wins a map key
//! (the map counterpart of `undo_text_style_concurrent.rs`). See
//! `context/undo-log.md`, "Map keys another peer overwrote".

use loro::{ExportMode, LoroDoc, LoroMap, LoroValue, ToJson, UndoManager};
use serde_json::json;

fn peer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

fn sync(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

fn undo_manager(doc: &LoroDoc) -> UndoManager {
    let mut undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
}

#[test]
fn undo_keeps_a_later_remote_overwrite() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);

    assert!(undo.can_undo());
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

#[test]
fn undo_keeps_a_concurrent_remote_write_that_wins() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "a").unwrap();
    a.commit();
    // Same lamport, higher peer: B's write wins.
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_keeps_a_remote_delete() {
    let a = peer(1);
    let b = peer(2);
    let map = a.get_map("m");
    map.insert("k", "old").unwrap();
    a.commit();
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    map.insert("k", "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").delete("k").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
}

#[test]
fn undo_still_reverts_keys_the_remote_did_not_write() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    map.insert("k", "a").unwrap();
    map.insert("j", "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    // Redo writes `j` back; `k` stays B's.
    undo.redo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "b", "j": "a"}})
    );
}

#[test]
fn redo_keeps_a_remote_write_made_after_the_undo() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "a").unwrap();
    a.commit();
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);

    assert!(undo.can_redo());
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_keeps_a_remote_overwrite_of_a_child_container() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let child = a
        .get_map("m")
        .insert_container("k", LoroMap::new())
        .unwrap();
    child.insert("x", 1).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_keeps_a_remote_child_container_written_over_the_key() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "a").unwrap();
    a.commit();
    sync(&a, &b);
    let child = b
        .get_map("m")
        .insert_container("k", LoroMap::new())
        .unwrap();
    child.insert("x", 1).unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": {"x": 1}}})
    );
}

#[test]
fn undo_of_a_grouped_item_keeps_a_remote_write_between_its_commits() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    undo.group_start().unwrap();
    map.insert("k", "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);
    map.insert("j", "a2").unwrap();
    a.commit();
    undo.group_end();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_of_a_grouped_item_reverts_its_own_write_over_a_remote_one() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    undo.group_start().unwrap();
    map.insert("k", "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);
    // A overwrites B inside the same item: undoing the item brings B's value back.
    map.insert("k", "a2").unwrap();
    a.commit();
    undo.group_end();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_still_reverts_a_local_write_over_a_remote_one() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);
    map.insert("k", "a").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "a"}}));
}

#[test]
fn undoing_two_items_keeps_a_remote_write_between_them() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    map.insert("k", "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);
    map.insert("k", "a2").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

#[test]
fn undo_keeps_a_remote_tree_meta_overwrite() {
    let a = peer(1);
    let b = peer(2);
    let tree = a.get_tree("t");
    let node = tree.create(None).unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    tree.get_meta(node).unwrap().insert("k", "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree("t")
        .get_meta(node)
        .unwrap()
        .insert("k", "b")
        .unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(
        a.get_tree("t").get_meta(node).unwrap().get_value(),
        LoroValue::from(json!({"k": "b"}))
    );
}

#[test]
fn undo_keeps_a_remote_movable_list_set() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_movable_list("l").set(0, "b").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["b"]}));
}

#[test]
fn redo_keeps_a_remote_movable_list_set() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a").unwrap();
    a.commit();
    undo.undo().unwrap();
    sync(&a, &b);
    b.get_movable_list("l").set(0, "b").unwrap();
    b.commit();
    sync(&b, &a);

    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["b"]}));
}

#[test]
fn undo_still_reverts_a_movable_list_set_a_remote_only_moved() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    list.push("x").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_movable_list("l").mov(0, 1).unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"l": ["x", "old"]})
    );
}

#[test]
fn undo_still_reverts_a_movable_list_set_after_undo_recreated_the_element() {
    let a = peer(1);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a").unwrap();
    a.commit();
    list.delete(0, 1).unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["a"]}));
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["old"]}));
}

#[test]
fn undoing_two_local_items_keeps_a_remote_write_after_both() {
    // Both items share one stack row and its remote diff. Undoing the first
    // must not drop the remote's key from that diff (`transform_remote_over_step`).
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    map.insert("k", "a1").unwrap();
    a.commit();
    map.insert("k", "a2").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
    undo.redo().unwrap();
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "b"}}));
}

// An undo that restores another peer's value writes it with a new op of this
// peer. Later undos must still treat it as the other peer's write.

fn list_values(doc: &LoroDoc) -> serde_json::Value {
    doc.get_deep_value().to_json_value()["l"].clone()
}

#[test]
fn undo_twice_keeps_a_remote_movable_list_set_an_undo_restored() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_movable_list("l").set(0, "b").unwrap();
    b.commit();
    sync(&b, &a);
    list.set(0, "a2").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    // A no-op: the value is B's, even though the first undo wrote it.
    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    // The no-op pushed no redo item (context/undo-history-boundaries.md).
    undo.redo().unwrap();
    assert_eq!(list_values(&a), json!(["a2"]));
    assert!(!undo.can_redo());
    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    assert!(!undo.can_undo());
}

#[test]
fn undo_twice_keeps_a_remote_movable_list_value_an_undo_recreated() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    list.set(0, "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_movable_list("l").set(0, "b").unwrap();
    b.commit();
    sync(&b, &a);
    list.delete(0, 1).unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    undo.redo().unwrap();
    assert_eq!(list_values(&a), json!([]));
    assert!(!undo.can_redo());
    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    assert!(!undo.can_undo());
}

#[test]
fn undo_twice_keeps_a_remote_map_value_an_undo_restored() {
    for delete_instead in [false, true] {
        let a = peer(1);
        let b = peer(2);
        let map = a.get_map("m");
        map.insert("k", "old").unwrap();
        a.commit();
        let mut undo = undo_manager(&a);
        map.insert("k", "a1").unwrap();
        a.commit();
        sync(&a, &b);
        b.get_map("m").insert("k", "b").unwrap();
        b.commit();
        sync(&b, &a);
        if delete_instead {
            map.delete("k").unwrap();
        } else {
            map.insert("k", "a2").unwrap();
        }
        a.commit();
        let last = if delete_instead {
            json!({"m": {}})
        } else {
            json!({"m": {"k": "a2"}})
        };
        let kept = json!({"m": {"k": "b"}});

        undo.undo().unwrap();
        assert_eq!(a.get_deep_value().to_json_value(), kept);
        undo.undo().unwrap();
        assert_eq!(a.get_deep_value().to_json_value(), kept);
        undo.redo().unwrap();
        assert_eq!(a.get_deep_value().to_json_value(), last);
        assert!(!undo.can_redo());
        undo.undo().unwrap();
        assert_eq!(a.get_deep_value().to_json_value(), kept);
        assert!(!undo.can_undo());
    }
}

// The rule per container kind (context/undo-log.md, "Which ops an undo may
// revert"): (a) another peer's later write wins -> no-op, (b) my write still
// wins -> reverted, (c) consecutive undos/redos keep provenance. Map (a)/(b)
// and MovableList (a)/(c) are above.

#[test]
fn undo_reverts_a_movable_list_set_that_still_wins() {
    let a = peer(1);
    let b = peer(2);
    let list = a.get_movable_list("l");
    list.push("old").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_movable_list("l").set(0, "b").unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    list.set(0, "a").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(list_values(&a), json!(["b"]));
    undo.redo().unwrap();
    assert_eq!(list_values(&a), json!(["a"]));
}

#[test]
fn undo_twice_reverts_my_map_value_an_undo_restored() {
    let a = peer(1);
    let map = a.get_map("m");
    map.insert("k", "old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    map.insert("k", "a").unwrap();
    a.commit();
    map.delete("k").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "a"}}));
    // The restored value is my own `a`, still in effect: undo it.
    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "old"}})
    );
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": "a"}}));
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
}

fn meta(doc: &LoroDoc, node: loro::TreeID) -> serde_json::Value {
    doc.get_tree("t")
        .get_meta(node)
        .unwrap()
        .get_value()
        .to_json_value()
}

#[test]
fn undo_reverts_tree_meta_that_still_wins() {
    let a = peer(1);
    let b = peer(2);
    let tree = a.get_tree("t");
    let node = tree.create(None).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree("t")
        .get_meta(node)
        .unwrap()
        .insert("k", "b")
        .unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    tree.get_meta(node).unwrap().insert("k", "a").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "b"}));
    undo.redo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "a"}));
}

#[test]
fn undo_twice_keeps_remote_tree_meta_an_undo_restored() {
    let a = peer(1);
    let b = peer(2);
    let tree = a.get_tree("t");
    let node = tree.create(None).unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    tree.get_meta(node).unwrap().insert("k", "a1").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree("t")
        .get_meta(node)
        .unwrap()
        .insert("k", "b")
        .unwrap();
    b.commit();
    sync(&b, &a);
    tree.get_meta(node).unwrap().insert("k", "a2").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "b"}));
    undo.undo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "b"}));
    undo.redo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "a2"}));
    undo.undo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "b"}));
}

#[test]
fn own_ops_are_those_of_the_peer_that_recorded_the_step() {
    // Changing the peer id clears the stacks; the new peer's steps own the ops
    // they recorded, and may restore a value the old peer id wrote.
    let a = peer(1);
    let map = a.get_map("m");
    map.insert("k", "first").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    a.set_peer_id(3).unwrap();
    assert!(!undo.can_undo());
    map.insert("k", "second").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "first"}})
    );
    undo.redo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "second"}})
    );
}

#[test]
fn undo_of_a_deletion_restores_remote_keys_of_the_deleted_child() {
    // The child's own keys are restored with it, whoever wrote them: the step
    // reverts the deletion it wrote, which is in effect.
    let a = peer(1);
    let b = peer(2);
    let child = a
        .get_map("m")
        .insert_container("c", LoroMap::new())
        .unwrap();
    child.insert("mine", 1).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_map("m")
        .get("c")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
        .insert("theirs", 2)
        .unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    a.get_map("m").delete("c").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"c": {"mine": 1, "theirs": 2}}})
    );
}

#[test]
fn undo_of_a_tree_node_deletion_restores_remote_meta() {
    let a = peer(1);
    let b = peer(2);
    let tree = a.get_tree("t");
    let node = tree.create(None).unwrap();
    tree.get_meta(node).unwrap().insert("mine", 1).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree("t")
        .get_meta(node)
        .unwrap()
        .insert("theirs", 2)
        .unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    tree.delete(node).unwrap();
    a.commit();

    undo.undo().unwrap();
    let nodes = a.get_tree("t").nodes();
    assert_eq!(nodes.len(), 1);
    assert_eq!(meta(&a, nodes[0]), json!({"mine": 1, "theirs": 2}));
}

#[test]
fn redo_after_an_undo_that_deleted_an_already_deleted_key() {
    // Undoing the first item writes a delete over a tombstone; redoing that
    // undo changes nothing, so its delete stays the winner. The next redo must
    // still recognise the key as its own.
    let a = peer(1);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    map.delete("k").unwrap();
    a.commit();
    map.insert("k", 5).unwrap();
    a.commit();

    undo.undo().unwrap();
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
    assert_eq!(undo.redo_count(), 2);
    // The redo that would change nothing is skipped by the call
    // (context/undo-history-boundaries.md, "Dead steps are skipped"), which
    // performs the one after it.
    assert!(undo.redo().unwrap());
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {"k": 5}}));
    assert!(!undo.can_redo());
}

#[test]
fn undo_of_a_delete_over_a_tombstone_still_records_a_step() {
    // Undoing the last delete (of a deleted key) changes nothing and leaves
    // no op, so the key's winner stays the delete that undoing the `insert`
    // wrote. Undoing the first delete must still write its redundant delete:
    // it can clobber nothing, and dropping it lost that step's redo item.
    let a = peer(1);
    let mut undo = undo_manager(&a);
    let map = a.get_map("m");
    map.delete("k").unwrap();
    a.commit();
    map.insert("k", 1).unwrap();
    a.commit();
    map.delete("k").unwrap();
    a.commit();
    map.delete("k").unwrap();
    a.commit();

    let mut undone = 0;
    while undo.can_undo() {
        undo.undo().unwrap();
        undone += 1;
    }
    // The no-op one is skipped by the call that undoes the step under it
    // (context/undo-history-boundaries.md, "Dead steps are skipped").
    assert_eq!(undone, 3);
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
    // Every undo that was performed left a redo item, the one of the first
    // delete included.
    assert_eq!(undo.redo_count(), 3);
    let mut redone = 0;
    while undo.can_redo() {
        undo.redo().unwrap();
        redone += 1;
    }
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
    // A redo that would change nothing is skipped in turn.
    assert!((1..=3).contains(&redone), "{redone}");
}

#[test]
fn undo_after_an_undo_that_changed_nothing_still_reverts_my_earlier_write() {
    // Setting the same value twice: undoing the second set changes nothing
    // and writes no op, so its op keeps winning. Undoing the first set must
    // still revert, for maps and movable lists alike.
    let a = peer(1);
    let map = a.get_map("m");
    let list = a.get_movable_list("l");
    map.insert("k", "old").unwrap();
    list.push("old").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    for _ in 0..2 {
        map.insert("k", "a").unwrap();
        list.set(0, "a").unwrap();
        a.commit();
    }

    undo.undo().unwrap();
    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "old"}, "l": ["old"]})
    );
}

// Rule additions (owner, 2026-11-30; context/undo-log.md): undo removes this
// peer's winning write and the remaining writes re-decide the value; redo may
// re-apply the write its undo removed unless another peer wrote again.

/// A (peer 3) and B (peer 2) write `k` concurrently at the same lamport, so A
/// wins the tie.
fn concurrent_red_beats_blue(base: Option<&str>) -> (LoroDoc, LoroDoc, UndoManager) {
    let a = peer(3);
    let b = peer(2);
    if let Some(base) = base {
        a.get_map("m").insert("k", base).unwrap();
        a.commit();
        sync(&a, &b);
    }
    let undo = undo_manager(&a);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();
    b.get_map("m").insert("k", "blue").unwrap();
    b.commit();
    sync(&b, &a);
    sync(&a, &b);
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "red"}})
    );
    (a, b, undo)
}

#[test]
fn undo_lets_a_concurrent_losing_write_decide() {
    for base in [None, Some("old")] {
        let (a, b, mut undo) = concurrent_red_beats_blue(base);
        undo.undo().unwrap();
        assert_eq!(
            a.get_deep_value().to_json_value(),
            json!({"m": {"k": "blue"}})
        );
        sync(&a, &b);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        undo.redo().unwrap();
        assert_eq!(
            a.get_deep_value().to_json_value(),
            json!({"m": {"k": "red"}})
        );
    }
}

#[test]
fn undo_lets_a_concurrent_losing_delete_decide() {
    let a = peer(3);
    let b = peer(2);
    a.get_map("m").insert("k", "old").unwrap();
    a.commit();
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();
    b.get_map("m").delete("k").unwrap();
    b.commit();
    sync(&b, &a);
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "red"}})
    );

    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"m": {}}));
}

#[test]
fn undo_lets_concurrent_losing_tree_meta_decide() {
    let a = peer(3);
    let b = peer(2);
    let tree = a.get_tree("t");
    let node = tree.create(None).unwrap();
    a.commit();
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    tree.get_meta(node).unwrap().insert("k", "red").unwrap();
    a.commit();
    b.get_tree("t")
        .get_meta(node)
        .unwrap()
        .insert("k", "blue")
        .unwrap();
    b.commit();
    sync(&b, &a);
    assert_eq!(meta(&a, node), json!({"k": "red"}));

    undo.undo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "blue"}));
    undo.redo().unwrap();
    assert_eq!(meta(&a, node), json!({"k": "red"}));
}

#[test]
fn redo_reapplies_my_write_its_undo_removed() {
    let a = peer(1);
    let b = peer(2);
    b.get_map("m").insert("k", "blue").unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "blue"}})
    );
    undo.redo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "red"}})
    );
}

#[test]
fn redo_leaves_a_write_another_peer_made_after_the_undo() {
    let a = peer(1);
    let b = peer(2);
    b.get_map("m").insert("k", "blue").unwrap();
    b.commit();
    sync(&b, &a);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();
    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "blue"}})
    );
    sync(&a, &b);
    b.get_map("m").insert("k", "green").unwrap();
    b.commit();
    sync(&b, &a);

    undo.redo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "green"}})
    );
}

#[test]
fn undo_checks_the_winner_on_a_recreated_child_map() {
    // A edits a child map, deletes it, and undoes the delete: the child comes
    // back as a copy (container_remap). B then writes the copy. Undoing A's
    // older edit lands on the copy, so B's value there must stay.
    let a = peer(1);
    let b = peer(2);
    let child = a
        .get_map("m")
        .insert_container("c", LoroMap::new())
        .unwrap();
    child.insert("k", "base").unwrap();
    a.commit();
    let mut undo = undo_manager(&a);
    child.insert("k", "a").unwrap();
    a.commit();
    a.get_map("m").delete("c").unwrap();
    a.commit();
    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"c": {"k": "a"}}})
    );
    sync(&a, &b);
    let copy = b
        .get_map("m")
        .get("c")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    copy.insert("k", "blue").unwrap();
    b.commit();
    sync(&b, &a);

    undo.undo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"c": {"k": "blue"}}})
    );
}

#[test]
fn undo_lets_a_concurrent_losing_movable_list_set_decide() {
    for b_writes_after_undo in [false, true] {
        let a = peer(3);
        let b = peer(2);
        let list = a.get_movable_list("l");
        list.push(0).unwrap();
        a.commit();
        sync(&a, &b);
        let mut undo = undo_manager(&a);
        list.set(0, 3).unwrap();
        a.commit();
        b.get_movable_list("l").set(0, 1).unwrap();
        b.commit();
        sync(&b, &a);
        sync(&a, &b);
        assert_eq!(list_values(&a), json!([3]));

        undo.undo().unwrap();
        assert_eq!(list_values(&a), json!([1]));
        sync(&a, &b);
        assert_eq!(a.get_deep_value(), b.get_deep_value());
        if b_writes_after_undo {
            b.get_movable_list("l").set(0, 2).unwrap();
            b.commit();
            sync(&b, &a);
        }
        undo.redo().unwrap();
        let expected = if b_writes_after_undo { 2 } else { 3 };
        assert_eq!(list_values(&a), json!([expected]));
    }
}

#[test]
fn undo_lets_a_concurrent_losing_child_container_decide() {
    // B's losing value is a child map (with a nested list). A map op can only
    // hold the child it creates, so the key gets a copy with B's contents
    // (context/undo-log.md, "What undo shows").
    let a = peer(3);
    let b = peer(2);
    let mut undo = undo_manager(&a);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();
    let child = b
        .get_map("m")
        .insert_container("k", LoroMap::new())
        .unwrap();
    child.insert("x", 1).unwrap();
    let nested = child
        .insert_container("list", loro::LoroList::new())
        .unwrap();
    nested.push("n").unwrap();
    b.commit();
    sync(&b, &a);
    sync(&a, &b);
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "red"}})
    );

    undo.undo().unwrap();
    let theirs = json!({"m": {"k": {"x": 1, "list": ["n"]}}});
    assert_eq!(a.get_deep_value().to_json_value(), theirs);
    sync(&a, &b);
    assert_eq!(b.get_deep_value().to_json_value(), theirs);
    undo.redo().unwrap();
    assert_eq!(
        a.get_deep_value().to_json_value(),
        json!({"m": {"k": "red"}})
    );
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), theirs);
}

#[test]
fn undo_lets_a_concurrent_losing_list_child_container_decide() {
    // B's losing value of a movable-list element is a child map (with a nested
    // list). An op can only hold the child it creates, so the element gets a
    // copy with B's contents, as a map key does.
    let a = peer(3);
    let b = peer(2);
    a.get_movable_list("l").push("base").unwrap();
    a.commit();
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    a.get_movable_list("l").set(0, "red").unwrap();
    a.commit();
    let child = b
        .get_movable_list("l")
        .set_container(0, LoroMap::new())
        .unwrap();
    child.insert("x", 1).unwrap();
    let nested = child
        .insert_container("list", loro::LoroList::new())
        .unwrap();
    nested.push("n").unwrap();
    b.commit();
    sync(&b, &a);
    sync(&a, &b);
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["red"]}));

    undo.undo().unwrap();
    let theirs = json!({"l": [{"x": 1, "list": ["n"]}]});
    assert_eq!(a.get_deep_value().to_json_value(), theirs);
    sync(&a, &b);
    assert_eq!(b.get_deep_value().to_json_value(), theirs);
    undo.redo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), json!({"l": ["red"]}));
    undo.undo().unwrap();
    assert_eq!(a.get_deep_value().to_json_value(), theirs);
    sync(&a, &b);
    assert_eq!(b.get_deep_value().to_json_value(), theirs);
}

#[test]
fn a_losing_child_container_comes_back_with_its_writers_later_edits() {
    // B keeps editing its child before it learns that A's write won. What A
    // has imported of that by the time it undoes comes back with the copy.
    for in_list in [false, true] {
        let a = peer(3);
        let b = peer(2);
        a.get_movable_list("l").push("base").unwrap();
        a.commit();
        sync(&a, &b);
        let mut undo = undo_manager(&a);
        if in_list {
            a.get_movable_list("l").set(0, "red").unwrap();
        } else {
            a.get_map("m").insert("k", "red").unwrap();
        }
        a.commit();
        let child = if in_list {
            b.get_movable_list("l")
                .set_container(0, LoroMap::new())
                .unwrap()
        } else {
            b.get_map("m")
                .insert_container("k", LoroMap::new())
                .unwrap()
        };
        child.insert("x", 1).unwrap();
        b.commit();
        sync(&b, &a);
        child.insert("y", 2).unwrap();
        b.commit();
        sync(&b, &a);

        undo.undo().unwrap();
        let value = a.get_deep_value().to_json_value();
        let restored = if in_list {
            &value["l"][0]
        } else {
            &value["m"]["k"]
        };
        assert_eq!(restored, &json!({"x": 1, "y": 2}), "in_list {in_list}");
        sync(&a, &b);
        assert_eq!(b.get_deep_value(), a.get_deep_value());
    }
}

/// A tree that undo recreates (its holder was deleted) comes back whole, with
/// the nodes other peers made: the rule is about a live tree's nodes.
#[test]
fn undo_of_deleting_a_tree_container_keeps_other_peers_nodes() {
    use loro::{ContainerTrait, LoroTree, TreeParentId};
    let a = peer(1);
    let b = peer(2);
    let tree = a
        .get_map("m")
        .insert_container("t", LoroTree::new())
        .unwrap();
    let mine = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(mine).unwrap().insert("name", "mine").unwrap();
    a.commit();
    sync(&a, &b);
    let tree_b = b.get_tree(tree.id());
    let theirs = tree_b.create(TreeParentId::Root).unwrap();
    tree_b
        .get_meta(theirs)
        .unwrap()
        .insert("name", "theirs")
        .unwrap();
    b.commit();
    sync(&b, &a);

    let mut undo = undo_manager(&a);
    a.get_map("m").delete("t").unwrap();
    a.commit();
    undo.undo().unwrap();

    let restored = a
        .get_map("m")
        .get("t")
        .unwrap()
        .into_container()
        .unwrap()
        .into_tree()
        .unwrap();
    let mut names: Vec<String> = restored
        .roots()
        .into_iter()
        .map(|n| {
            restored
                .get_meta(n)
                .unwrap()
                .get_deep_value()
                .to_json_value()
                .to_string()
        })
        .collect();
    names.sort();
    assert_eq!(names, [r#"{"name":"mine"}"#, r#"{"name":"theirs"}"#]);
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

#[test]
fn undo_of_deleting_a_tree_container_with_my_node_under_a_peers_node() {
    use loro::{ContainerTrait, LoroTree, TreeParentId};
    let a = peer(1);
    let b = peer(2);
    let tree = a
        .get_map("m")
        .insert_container("t", LoroTree::new())
        .unwrap();
    a.commit();
    sync(&a, &b);
    let theirs = b.get_tree(tree.id()).create(TreeParentId::Root).unwrap();
    b.commit();
    sync(&b, &a);
    tree.create(theirs).unwrap();
    a.commit();

    let mut undo = undo_manager(&a);
    a.get_map("m").delete("t").unwrap();
    a.commit();
    undo.undo().unwrap();
    let restored = a
        .get_map("m")
        .get("t")
        .unwrap()
        .into_container()
        .unwrap()
        .into_tree()
        .unwrap();
    assert_eq!(restored.roots().len(), 1);
    assert_eq!(restored.children(restored.roots()[0]).unwrap().len(), 1);
}

/// A place a peer gave a node stays theirs through a recreation of the whole
/// tree: the copy's nodes are made by this peer's ops, each recorded as
/// restoring the op that had placed the original.
#[test]
fn undo_keeps_a_peers_position_inside_a_recreated_tree() {
    use loro::{ContainerTrait, LoroTree, TreeParentId};
    let a = peer(1);
    let b = peer(2);
    let tree = a
        .get_map("m")
        .insert_container("t", LoroTree::new())
        .unwrap();
    let p = tree.create(TreeParentId::Root).unwrap();
    let q = tree.create(TreeParentId::Root).unwrap();
    let n = tree.create(TreeParentId::Root).unwrap();
    for (node, name) in [(p, "p"), (q, "q"), (n, "n")] {
        tree.get_meta(node).unwrap().insert("name", name).unwrap();
    }
    a.commit();
    sync(&a, &b);
    let mut undo = undo_manager(&a);
    tree.mov(n, q).unwrap();
    a.commit();
    sync(&a, &b);
    b.get_tree(tree.id()).mov(n, p).unwrap();
    b.commit();
    sync(&b, &a);
    a.get_map("m").delete("t").unwrap();
    a.commit();
    undo.undo().unwrap();
    // The old move: the node is where B put it.
    undo.undo().unwrap();
    let t = a
        .get_map("m")
        .get("t")
        .unwrap()
        .into_container()
        .unwrap()
        .into_tree()
        .unwrap();
    let name = |id| {
        t.get_meta(id)
            .unwrap()
            .get("name")
            .unwrap()
            .into_value()
            .unwrap()
    };
    let under_p: Vec<_> = t
        .roots()
        .into_iter()
        .filter(|r| name(*r) == "p".into())
        .flat_map(|r| t.children(r).unwrap_or_default())
        .collect();
    assert_eq!(under_p.len(), 1, "n stays under p");
    sync(&a, &b);
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}
