//! A tree `Move` can name a node whose `Create` is later in replay order. Import
//! accepts such history, so checkout, `diff` and `revert_to` have to replay it:
//! retreating the `Create` used to assert that the node did not exist before it, which
//! panicked with the doc locks held.

mod invalid_ops_support;

use invalid_ops_support::{
    doc_with_peer, json_change, json_op, json_updates, single_change, Victim,
};
use loro::{Frontiers, LoroDoc, LoroValue, ID};
use serde_json::{json, Value};

fn tree_op(counter: i64, content: Value) -> Value {
    json_op("cid:root-tree:Tree", counter, content)
}

fn create(counter: i64, target: &str, position: &str) -> Value {
    tree_op(
        counter,
        json!({"type": "create", "target": target, "parent": null,
               "fractional_index": position}),
    )
}

fn move_under(counter: i64, target: &str, parent: &str, position: &str) -> Value {
    tree_op(
        counter,
        json!({"type": "move", "target": target, "parent": parent,
               "fractional_index": position}),
    )
}

/// Create `0@1`, move `2@1` under it, then create `2@1` and move it under `0@1` again.
fn ops() -> Vec<Value> {
    vec![
        create(0, "0@0", "80"),
        move_under(1, "2@0", "0@0", "80"),
        create(2, "2@0", "8180"),
        move_under(3, "2@0", "0@0", "8180"),
    ]
}

/// The first `len` ops, imported into an empty doc.
fn doc_with_ops(len: usize) -> LoroDoc {
    let doc = doc_with_peer(9);
    if len == 0 {
        return doc;
    }
    doc.import_json_updates(single_change(
        &["1"],
        "0@0",
        &[],
        0,
        ops().into_iter().take(len).collect(),
    ))
    .unwrap();
    doc
}

/// Checks out each version in turn and compares it with the value expected there.
fn assert_versions(doc: &LoroDoc, versions: &[(Frontiers, LoroValue)]) {
    for (frontiers, value) in versions {
        doc.checkout(frontiers).unwrap();
        assert_eq!(&doc.get_deep_value(), value, "at {frontiers:?}");
    }
}

#[test]
fn checkout_replays_a_move_that_precedes_the_create_of_its_target() {
    // The value at each version is what importing that prefix of the ops gives.
    let versions: Vec<(Frontiers, LoroValue)> = (1..=ops().len())
        .map(|len| {
            let frontiers = Frontiers::from(ID::new(1, len as i32 - 1));
            (frontiers, doc_with_ops(len).get_deep_value())
        })
        .collect();

    for subscribed in [true, false] {
        let v = Victim::from_doc(doc_with_ops(ops().len()), subscribed);
        v.doc.checkout(&Frontiers::default()).unwrap();
        assert!(v.doc.get_tree("tree").nodes().is_empty());
        assert_versions(&v.doc, &versions);
        for version in versions.iter().rev() {
            assert_versions(&v.doc, std::slice::from_ref(version));
        }
        v.doc.try_checkout_to_latest().unwrap();
        assert_eq!(v.doc.get_deep_value(), versions.last().unwrap().1);
    }
}

#[test]
fn diff_and_revert_to_cross_a_move_that_precedes_the_create_of_its_target() {
    let doc = doc_with_ops(ops().len());
    let latest = doc.state_frontiers();
    doc.diff(&latest, &Frontiers::default()).unwrap();
    doc.revert_to(&Frontiers::default()).unwrap();
    assert!(doc.get_tree("tree").roots().is_empty());
}

#[test]
fn checkout_replays_a_concurrent_move_ordered_before_the_create_of_its_target() {
    // Peer 2 has seen `0@1` only, yet moves `2@1`, which peer 1 creates concurrently
    // and at a higher lamport.
    let doc = doc_with_peer(9);
    doc.import_json_updates(json_updates(
        &["1", "2"],
        vec![
            json_change(
                "0@0",
                &[],
                0,
                vec![
                    create(0, "0@0", "80"),
                    create(1, "1@0", "8180"),
                    create(2, "2@0", "8280"),
                ],
            ),
            json_change("0@1", &["0@0"], 1, vec![move_under(0, "2@0", "0@0", "80")]),
        ],
    ))
    .unwrap();
    let latest = doc.get_deep_value();

    doc.checkout(&Frontiers::default()).unwrap();
    assert!(doc.get_tree("tree").nodes().is_empty());
    doc.try_checkout_to_latest().unwrap();
    assert_eq!(doc.get_deep_value(), latest);
}
