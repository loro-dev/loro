//! History from before loro-dev/loro#468 can hold a tree node that no `Create` made, only a
//! `Move`. Nothing linked the metadata map of such a node to its tree. Importing the `Move`
//! panicked with a subscriber (loro-dev/loro#1487), and without one the metadata imported
//! with it was dropped from the state.

mod invalid_ops_support;

use invalid_ops_support::{
    assert_decode_err, doc_from_all_updates, doc_from_snapshot, doc_with_peer, json_change,
    json_op, json_updates, single_change, DocSnapshot, Victim,
};
use loro::{ContainerTrait, ExportMode, Frontiers, LoroDoc, ToJson, TreeID, ID};
use serde_json::{json, Value};

const NODE: TreeID = TreeID {
    peer: 2,
    counter: 9,
};
const PEERS: [&str; 2] = ["1", "2"];

fn move_to_root(tree: &str, counter: i64, target: &str) -> Value {
    json_op(
        tree,
        counter,
        json!({"type": "move", "target": target, "parent": null, "fractional_index": "80"}),
    )
}

fn insert(container: &str, counter: i64, key: &str, value: Value) -> Value {
    json_op(
        container,
        counter,
        json!({"type": "insert", "key": key, "value": value}),
    )
}

/// Peer 1 creates the root node `0@1`.
fn base() -> LoroDoc {
    let doc = doc_with_peer(1);
    doc.get_tree("tree").create(None).unwrap();
    doc.commit();
    doc
}

/// Peer 2 moves `9@2`, which no op creates, to the root and optionally writes its metadata.
fn update(with_meta: bool) -> String {
    let mut ops = vec![move_to_root("cid:root-tree:Tree", 0, "9@1")];
    if with_meta {
        ops.push(insert("cid:9@1:Map", 1, "x", json!(2)));
    }
    single_change(&PEERS, "0@1", &["0@0"], 1, ops)
}

fn meta_json(doc: &LoroDoc) -> Value {
    let meta = doc.get_tree("tree").get_meta(NODE).unwrap();
    assert!(!meta.is_deleted());
    meta.get_deep_value().to_json_value()
}

/// The value of `doc`, which every other way to build the same document must agree on.
fn assert_consistent(doc: &LoroDoc) {
    let value = doc.get_deep_value();
    assert_eq!(doc_from_all_updates(20, doc).get_deep_value(), value);
    assert_eq!(doc_from_snapshot(21, doc).get_deep_value(), value);
    assert_eq!(doc.fork().get_deep_value(), value);
    doc.checkout(&Frontiers::from(ID::new(1, 0))).unwrap();
    doc.checkout_to_latest();
    assert_eq!(doc.get_deep_value(), value);
}

#[test]
fn a_node_only_a_move_brings_in_keeps_its_metadata() {
    for with_meta in [false, true] {
        for subscribed in [false, true] {
            for concurrent_edit in [false, true] {
                let doc = doc_from_snapshot(3, &base());
                if concurrent_edit {
                    doc.get_tree("tree").create(None).unwrap();
                    doc.commit();
                }
                let v = Victim::from_doc(doc, subscribed);
                v.doc.import_json_updates(update(with_meta)).unwrap();

                let expected = if with_meta {
                    json!({"x": 2})
                } else {
                    json!({})
                };
                assert_eq!(
                    meta_json(&v.doc),
                    expected,
                    "with_meta={with_meta} subscribed={subscribed} concurrent={concurrent_edit}"
                );
                assert_consistent(&v.doc);

                // The node takes local edits and syncs them.
                let meta = v.doc.get_tree("tree").get_meta(NODE).unwrap();
                meta.insert("y", 3).unwrap();
                v.doc.commit();
                assert_consistent(&v.doc);
            }
        }
    }
}

#[test]
fn an_empty_doc_imports_the_binary_update() {
    let src = base();
    src.import_json_updates(update(true)).unwrap();
    let bytes = src.export(ExportMode::all_updates()).unwrap();
    for subscribed in [false, true] {
        let v = Victim::from_doc(doc_with_peer(3), subscribed);
        v.doc.import(&bytes).unwrap();
        assert_eq!(meta_json(&v.doc), json!({"x": 2}));

        let v = Victim::from_doc(doc_with_peer(3), subscribed);
        v.doc.import_batch(&[bytes.clone()]).unwrap();
        assert_eq!(meta_json(&v.doc), json!({"x": 2}));
    }
}

/// The metadata map has no op of its own when the snapshot is written.
#[test]
fn metadata_written_after_a_snapshot_reaches_the_node() {
    let src = base();
    src.import_json_updates(update(false)).unwrap();
    let writer = doc_from_all_updates(4, &src);
    let meta = writer.get_tree("tree").get_meta(NODE).unwrap();
    meta.insert("x", 2).unwrap();
    writer.commit();

    for subscribed in [false, true] {
        let v = Victim::from_doc(doc_from_snapshot(3, &src), subscribed);
        v.doc
            .import(
                &writer
                    .export(ExportMode::updates(&v.doc.oplog_vv()))
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(
            meta_json(&v.doc),
            json!({"x": 2}),
            "subscribed={subscribed}"
        );
    }
}

/// loro-dev/loro#1487: the same update also writes to the metadata of a node that is in no
/// tree. No path leads to that map, so it stays out of the value.
#[test]
fn metadata_of_a_node_in_no_tree_stays_unreachable() {
    let ops = vec![
        move_to_root("cid:root-tree:Tree", 0, "9@1"),
        insert("cid:0@1:Map", 1, "x", json!(2)),
    ];
    for subscribed in [false, true] {
        let v = Victim::from_doc(doc_from_snapshot(3, &base()), subscribed);
        v.doc
            .import_json_updates(single_change(&PEERS, "0@1", &["0@0"], 1, ops.clone()))
            .unwrap();
        assert_eq!(v.doc.get_tree("tree").nodes().len(), 2);
        assert_eq!(meta_json(&v.doc), json!({}));
        assert_consistent(&v.doc);
    }
}

/// A `Move` in another tree does not take the metadata of a node that has a `Create`, even
/// if the change with the `Create` is not parsed yet.
#[test]
fn a_move_does_not_relink_the_metadata_of_a_created_node() {
    let src = base();
    let node = src.get_tree("tree").roots()[0];
    let expected = {
        let meta = src.get_tree("tree").get_meta(node).unwrap();
        src.get_path_to_container(&meta.id())
    };
    assert!(expected.is_some());
    for doc in [
        doc_from_snapshot(3, &src),
        doc_from_all_updates(3, &src),
        src.fork(),
    ] {
        let ops = vec![move_to_root("cid:root-other:Tree", 0, "0@0")];
        doc.import_json_updates(single_change(&PEERS, "0@1", &["0@0"], 1, ops))
            .unwrap();
        let meta = doc.get_tree("tree").get_meta(node).unwrap();
        assert_eq!(doc.get_path_to_container(&meta.id()), expected);
    }
}

/// Peer 2's op `counter` puts a new tree into the metadata of `9@2`.
fn nest(counter: i64) -> Value {
    let tree = format!("🦜:cid:{counter}@1:Tree");
    insert("cid:9@1:Map", counter, "t", json!(tree))
}

fn move_in_nested(counter: i64, tree_counter: i64) -> Value {
    move_to_root(&format!("cid:{tree_counter}@1:Tree"), counter, "9@1")
}

/// The tree is inside the metadata of the node that the `Move` brings into it.
#[test]
fn a_move_that_closes_a_container_cycle_is_rejected() {
    for ops in [
        [nest(0), move_in_nested(1, 0)],
        [move_in_nested(0, 1), nest(1)],
    ] {
        let first = json_change("0@1", &["0@0"], 1, vec![ops[0].clone()]);
        let second = json_change("1@1", &["0@1"], 2, vec![ops[1].clone()]);
        let one_change = single_change(&PEERS, "0@1", &["0@0"], 1, ops.to_vec());
        let two_changes = json_updates(&PEERS, vec![first.clone(), second.clone()]);
        let two_imports = json_updates(&PEERS, vec![first]);
        for (before, json) in [
            (None, one_change),
            (None, two_changes),
            (Some(two_imports), json_updates(&PEERS, vec![second])),
        ] {
            for subscribed in [false, true] {
                let v = Victim::from_doc(doc_from_snapshot(3, &base()), subscribed);
                if let Some(before) = &before {
                    v.doc.import_json_updates(before.clone()).unwrap();
                }
                let before = DocSnapshot::of_victim(&v);
                assert_decode_err(v.doc.import_json_updates(json.clone()));
                before.assert_unchanged(&v.doc);
                v.doc.get_tree("tree").create(None).unwrap();
                v.doc.commit();
                assert_consistent(&v.doc);
            }
        }
    }
}

/// Changes that wait for a dependency can pass the preflight one by one.
#[test]
fn parked_changes_do_not_close_a_container_cycle() {
    let nest_first = [nest(0), move_in_nested(1, 0)];
    let move_first = [move_in_nested(0, 1), nest(1)];
    let dep = single_change(
        &PEERS,
        "0@0",
        &[],
        0,
        vec![insert("cid:root-m:Map", 0, "k", json!(1))],
    );
    for ops in [nest_first, move_first] {
        let first = single_change(&PEERS, "0@1", &["0@0"], 1, vec![ops[0].clone()]);
        let second = single_change(&PEERS, "1@1", &["0@1"], 2, vec![ops[1].clone()]);
        for order in [
            [&dep, &second, &first],
            [&second, &first, &dep],
            [&first, &second, &dep],
        ] {
            for subscribed in [false, true] {
                let v = Victim::from_doc(doc_with_peer(3), subscribed);
                for json in order {
                    // The preflight may already reject the change that closes the cycle.
                    let result = v.doc.import_json_updates(json.clone());
                    assert!(result.is_ok() || json != &dep);
                }
                v.doc.get_tree("tree").create(None).unwrap();
                v.doc.commit();
                assert_eq!(v.doc.get_map("m").len(), 1);
                v.doc.export(ExportMode::Snapshot).unwrap();
            }
        }
    }
}

/// The op that creates the metadata waits for a gap in its peer's ops. It, not the `Move`,
/// decides where the metadata is.
#[test]
fn a_parked_creator_counts_in_the_cycle_check() {
    const PEERS: [&str; 4] = ["1", "2", "5", "6"];
    let creator = insert("cid:0@3:Map", 9, "m", json!("🦜:cid:9@1:Map"));
    let creator = single_change(&PEERS, "9@1", &["8@1"], 10, vec![creator]);
    let moved = move_to_root("cid:root-tree:Tree", 0, "9@1");
    let moved = single_change(&PEERS, "0@2", &["0@0"], 1, vec![moved]);
    let nested = insert("cid:9@1:Map", 0, "x", json!("🦜:cid:0@3:Map"));
    let nested = single_change(&PEERS, "0@3", &["0@2"], 2, vec![nested]);
    let gap = (0..9)
        .map(|i| insert("cid:root-m:Map", i, "k", json!(i)))
        .collect();
    let gap = single_change(&PEERS, "0@1", &["0@0"], 1, gap);
    for subscribed in [false, true] {
        let v = Victim::from_doc(doc_from_snapshot(3, &base()), subscribed);
        v.doc.import_json_updates(creator.clone()).unwrap();
        v.doc.import_json_updates(moved.clone()).unwrap();
        assert_decode_err(v.doc.import_json_updates(nested.clone()));
        v.doc.import_json_updates(gap.clone()).unwrap();
        v.doc.get_tree("tree").create(None).unwrap();
        v.doc.commit();
        v.doc.export(ExportMode::Snapshot).unwrap();
    }
}

/// Creates a container and then moves a node below a parent that does not exist.
fn rejected_update(tree: &str, id: &str, dep: &str, counter: i64, target: &str) -> String {
    let orphan =
        json!({"type": "move", "target": "0@0", "parent": "77@1", "fractional_index": "80"});
    let child = json!(format!("🦜:cid:{counter}@1:Map"));
    let ops = vec![
        insert("cid:root-m:Map", counter, "child", child),
        move_to_root(tree, counter + 1, target),
        json_op("cid:root-tree:Tree", counter + 2, orphan),
    ];
    single_change(&PEERS, id, &[dep], counter as u64 + 1, ops)
}

#[test]
fn a_rejected_import_keeps_the_link_of_the_metadata() {
    for subscribed in [false, true] {
        let v = Victim::from_doc(doc_from_snapshot(3, &base()), subscribed);
        v.doc.import_json_updates(update(true)).unwrap();
        let rejected = rejected_update("cid:root-other:Tree", "2@1", "1@1", 2, "20@1");
        assert_decode_err(v.doc.import_json_updates(rejected));
        let meta = v.doc.get_tree("tree").get_meta(NODE).unwrap();
        assert!(!meta.is_deleted());
        meta.insert("y", 3).unwrap();
        v.doc.commit();
        assert_eq!(meta_json(&v.doc), json!({"x": 2, "y": 3}));
        assert_consistent(&v.doc);
    }
}

#[test]
fn a_rejected_import_leaves_no_link() {
    let doc = doc_from_snapshot(3, &base());
    // Op 9@2 exists, but it does not create the metadata.
    let mut ops: Vec<_> = (0..12)
        .map(|i| insert("cid:root-m:Map", i, "k", json!(i)))
        .collect();
    ops.push(insert("cid:9@1:Map", 12, "x", json!(1)));
    doc.import_json_updates(single_change(&PEERS, "0@1", &["0@0"], 1, ops))
        .unwrap();
    doc.get_tree("other").create(None).unwrap();
    doc.commit();
    let rejected = rejected_update("cid:root-other:Tree", "13@1", "12@1", 13, "9@1");
    assert_decode_err(doc.import_json_updates(rejected));
    let valid = move_to_root("cid:root-tree:Tree", 13, "9@1");
    doc.import_json_updates(single_change(&PEERS, "13@1", &["12@1"], 14, vec![valid]))
        .unwrap();
    let meta = doc.get_tree("tree").get_meta(NODE).unwrap();
    assert!(!meta.is_deleted());
    meta.insert("y", 3).unwrap();
}
