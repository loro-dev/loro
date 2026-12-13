//! A tree `Create`/`Move` op whose parent node is not in the op's causal history used
//! to be applied on the import fast path without the parent check. The orphan entered
//! the tree state, and with a subscriber the event computation panicked while the doc
//! held its locks (`is_node_deleted(..).unwrap()` in `tree_state.rs`), leaving the doc
//! unusable. Such imports are now rejected with `Err` and leave the doc untouched and
//! usable, whichever way they arrive and whatever the importing doc has seen.

mod common;
mod invalid_ops_support;

use std::sync::Arc;

use common::send;
use invalid_ops_support::{
    assert_decode_err, assert_rejected_decode_err, assert_remote_sync, decode_base64,
    doc_from_all_updates, doc_from_snapshot, doc_with_peer, json_op, single_change, DocSnapshot,
    Victim,
};
use loro::{
    ExportMode, IdSpan, ImportStatus, LoroDoc, LoroError, LoroValue, Subscription, TreeID,
    TreeParentId, UndoManager, VersionVector,
};
use serde_json::{json, Value};

/// Peer 1 creates the root node `0@1` in root tree "tree" (counter 0, lamport 0).
fn base() -> LoroDoc {
    let doc = doc_with_peer(1);
    doc.get_tree("tree").create(None).unwrap();
    doc.commit();
    doc
}

const TREE: &str = "cid:root-tree:Tree";

fn tree_op(counter: i64, content: Value) -> Value {
    json_op(TREE, counter, content)
}

fn tree_victim(subscribed: bool, concurrent_edit: bool) -> Victim {
    let doc = doc_from_snapshot(3, &base());
    if concurrent_edit {
        doc.get_tree("tree").create(None).unwrap();
        doc.commit();
    }
    Victim::from_doc(doc, subscribed)
}

/// The shapes of an op naming a parent that exists in no history.
#[derive(Clone, Copy, Debug)]
#[allow(clippy::enum_variant_names)]
enum Shape {
    /// Peer 1 extends its own head: the import fast path (`Linear`).
    CreateSamePeer,
    /// A new peer: the "greater updates" path.
    CreateNewPeer,
    /// Peer 1 moves an existing node under the unknown parent.
    MoveSamePeer,
}

const SHAPES: [Shape; 3] = [
    Shape::CreateSamePeer,
    Shape::CreateNewPeer,
    Shape::MoveSamePeer,
];

impl Shape {
    /// The change as JSON updates. The peer index 1 / 2 is the peer that holds the
    /// unknown parent id `999999@<peer>`.
    fn json(self) -> String {
        match self {
            Shape::CreateSamePeer => single_change(
                &["1", "4242"],
                "1@0",
                &["0@0"],
                1,
                vec![tree_op(
                    1,
                    json!({"type": "create", "target": "1@0", "parent": "999999@1",
                           "fractional_index": "80"}),
                )],
            ),
            Shape::CreateNewPeer => single_change(
                &["1", "2", "4242"],
                "0@1",
                &["0@0"],
                1,
                vec![tree_op(
                    0,
                    json!({"type": "create", "target": "0@1", "parent": "999999@2",
                           "fractional_index": "80"}),
                )],
            ),
            Shape::MoveSamePeer => single_change(
                &["1", "4242"],
                "1@0",
                &["0@0"],
                1,
                vec![tree_op(
                    1,
                    json!({"type": "move", "target": "0@0", "parent": "999999@1",
                           "fractional_index": "80"}),
                )],
            ),
        }
    }

    /// The same change as a binary update on top of `base()`, and a snapshot of a doc
    /// that holds it. Both were exported by a build that accepted the change: the
    /// current build cannot produce them through its public API.
    fn blobs(self) -> (Vec<u8>, Vec<u8>) {
        let (update, snapshot) = match self {
            Shape::CreateSamePeer => (SAME_PEER_UPDATE, SAME_PEER_SNAPSHOT),
            Shape::CreateNewPeer => (NEW_PEER_UPDATE, NEW_PEER_SNAPSHOT),
            Shape::MoveSamePeer => (MOVE_UPDATE, MOVE_SNAPSHOT),
        };
        (decode_base64(update), decode_base64(snapshot))
    }
}

const SAME_PEER_UPDATE: &str = "bG9ybwAAAAAAAAAAAAAAAK6zV9IABFUBAQEBARkCAQAAAAAAAACSEAAAAAAAAAABAQAAAAAABQEAAAEABgEEAQMAAAUEdHJlZQkBAgIBAAMBAYAOAQQCAQACAQACARACAQEACAABAAABv4Q9";
const SAME_PEER_SNAPSHOT: &str = "bG9ybwAAAAAAAAAAAAAAACjg3kIAA5wAAABMT1JPAAACAAIBGAIBAAAAAAAAAJIQAAAAAAAAAQEAAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgQAAgQAAgQQAgQBAAwAAAABAAEAAAG/hD0AAgBmcgEBAgACAHZ2AQEEAABYAGAAAwAUw9z+AQAAAAUAAAAMAAAAAAAAAAABAAAAAAACAHZ2lijVh3kAAACMAAAATE9STwAEIk0YYECCTAAAAPkFAAIBAAR0cmVlBAAAAAkEAAEAAAAUAEEABgCDIQBBAwEAAR4AcAAAAAQCAgE6ABIFBwAFBgDwBAkBAgIBAAMBAYAAAAANACEAAwAAAAAAsBcRCAEAAAAFAAAADQAAAQAAAAAAAAAAAAAAAQYAgwR0cmVlcZYma2QAAAAAAAAA";
const NEW_PEER_UPDATE: &str = "bG9ybwAAAAAAAAAAAAAAAFQzRM4ABF8AAQEBASMDAgAAAAAAAACSEAAAAAAAAAEAAAAAAAAAAQEBAQIBAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgEAAgEAAgEQAgEBAAgAAAAAAb+EPQ==";
const NEW_PEER_SNAPSHOT: &str = "bG9ybwAAAAAAAAAAAAAAAPeekiYAA8gAAABMT1JPAAQiTRhgQIKNAAAAkgABAAEBEAEBAAEAAwkA8ScFAQAAAQAGAQQBAwAABQR0cmVlCQECAgEAAwEBgA4BBAIBAAIBAAIBEAIBAQAEAAAAAQcFAAJDAGIBAQEBIwMMAEIAAJIQCQAGYAAxAQECDQAPYwAa8BYIAAAAAAG/hD0AAgBmcgECAAACAHZ2AgICAQIAAEgArwC3AAQAAAAAAPFXg0ABAAAABQAAAAwAAAAAAAAAAAEAAAAAAQIAdnZG62fcpQAAAIsAAABMT1JPAAQiTRhgQIJLAAAA9wMAAgEABHRyZWUEAAAAAQwAAgABAAgcAEEABgCDKQBTAwEAAQElAEAEAgIBQgASBQcABQYA8AQJAQICAQADAQGAAAAADQApAAMAAAAAAOUCLnMBAAAABQAAAA0AAAEAAAAAAAAAAAAAAAEGAIMEdHJlZXGWJmtjAAAAAAAAAA==";
const MOVE_UPDATE: &str = "bG9ybwAAAAAAAAAAAAAAAGeuUC4ABFUBAQEBARkCAQAAAAAAAACSEAAAAAAAAAABAQAAAAAABQEAAAEABgEEAQMAAAUEdHJlZQkBAgIBAAMBAYAOAQQCAQACAQACARACAQEACAAAAAABv4Q9";
const MOVE_SNAPSHOT: &str = "bG9ybwAAAAAAAAAAAAAAAHONYmEAA5wAAABMT1JPAAACAAIBGAIBAAAAAAAAAJIQAAAAAAAAAQEAAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgQAAgQAAgQQAgQBAAwAAAABAAAAAAG/hD0AAgBmcgEBAgACAHZ2AQEEAABYAGAAAwC2bBUQAQAAAAUAAAAMAAAAAAAAAAABAAAAAAACAHZ2lijVh3kAAABjAAAATE9STwAAAgEABHRyZWUEAAAAAAYAgwR0cmVlAwEAAAQCAAAFAAAAAAEABQECAAEAAAAADQACANmL6eUBAAAABQAAAA0AAAEAAAAAAAAAAAAAAAAGAIMEdHJlZXHVz2Y7AAAAAAAAAA==";

/// The doc still accepts local edits, exports, and a valid remote update.
fn assert_usable(doc: &LoroDoc) {
    let tree = doc.get_tree("tree");
    let nodes = tree.nodes().len();
    let parent = tree.roots()[0];
    let local = tree.create(parent).unwrap();
    doc.commit();
    assert_eq!(tree.nodes().len(), nodes + 1);
    assert!(tree.contains(local));
    tree.get_value();
    doc.get_deep_value();
    doc.export(ExportMode::updates(&VersionVector::default()))
        .unwrap();

    assert_remote_sync(doc, ExportMode::Snapshot, Some(9), |remote| {
        remote.get_tree("tree").create(local).unwrap();
    });
}

fn assert_rejected(v: &Victim, result: Result<ImportStatus, LoroError>, before: &DocSnapshot) {
    assert_rejected_decode_err(&v.doc, result, before, assert_usable);
}

fn assert_all_shapes_rejected(import: impl Fn(&LoroDoc, Shape) -> Result<ImportStatus, LoroError>) {
    for shape in SHAPES {
        for subscribed in [true, false] {
            for concurrent_edit in [false, true] {
                let v = tree_victim(subscribed, concurrent_edit);
                let before = DocSnapshot::of_victim(&v);
                let result = import(&v.doc, shape);
                assert_rejected(&v, result, &before);
            }
        }
    }
}

#[test]
fn update_is_rejected_with_and_without_subscriber() {
    assert_all_shapes_rejected(|doc, shape| doc.import(&shape.blobs().0));
}

#[test]
fn json_updates_are_rejected_with_and_without_subscriber() {
    assert_all_shapes_rejected(|doc, shape| doc.import_json_updates(shape.json()));
}

#[test]
fn snapshot_is_rejected_with_and_without_subscriber() {
    // The doc is not empty, so the snapshot is imported as changes.
    assert_all_shapes_rejected(|doc, shape| doc.import(&shape.blobs().1));
}

#[test]
fn rejected_when_detached() {
    for shape in SHAPES {
        for use_json in [false, true] {
            let v = tree_victim(false, false);
            v.doc.detach();
            let before = DocSnapshot::of_victim(&v);
            let result = if use_json {
                v.doc.import_json_updates(shape.json())
            } else {
                v.doc.import(&shape.blobs().0)
            };
            assert_rejected(&v, result, &before);
        }
    }
}

#[test]
fn rejected_batch_keeps_the_doc_unchanged() {
    for shape in SHAPES {
        for subscribed in [true, false] {
            let v = tree_victim(subscribed, false);
            let before = DocSnapshot::of_victim(&v);
            // A valid update from another peer, then the hostile one.
            let peer = doc_from_snapshot(9, &v.doc);
            peer.get_tree("tree").create(None).unwrap();
            peer.commit();
            let valid = peer.export(ExportMode::updates(&v.doc.oplog_vv())).unwrap();
            let (hostile, _) = shape.blobs();
            let result = v.doc.import_batch(&[valid, hostile]);
            assert_rejected(&v, result, &before);
        }
    }
}

#[test]
fn hostile_change_in_a_multi_change_update_rolls_everything_back() {
    let v = tree_victim(true, false);
    let before = DocSnapshot::of_victim(&v);
    // One change by peer 9: an honest create under peer 1's root node, then a create
    // under a parent that never existed.
    let json = single_change(
        &["9", "1", "4242"],
        "0@0",
        &["0@1"],
        1,
        vec![
            tree_op(
                0,
                json!({"type": "create", "target": "0@0", "parent": "0@1",
                       "fractional_index": "80"}),
            ),
            tree_op(
                1,
                json!({"type": "create", "target": "1@0", "parent": "999999@2",
                       "fractional_index": "80"}),
            ),
        ],
    );
    let result = v.doc.import_json_updates(json);
    assert_rejected(&v, result, &before);
}

/// Whether the parent is acceptable is decided by the op's own causal history, never by
/// what the importing doc happens to have: the parent exists only in a change that is
/// concurrent with the hostile one.
#[test]
fn parent_known_only_through_a_concurrent_change_is_rejected_on_every_peer() {
    // Peer 2 creates `0@2` under the root; the hostile change (peer 1, depends on the
    // base only) creates a child of `0@2`.
    let peer2 = doc_from_snapshot(2, &base());
    let node = peer2
        .get_tree("tree")
        .create(TreeParentId::Node(TreeID::new(1, 0)))
        .unwrap();
    assert_eq!(node, TreeID::new(2, 0));
    peer2.commit();
    let concurrent = peer2
        .export(ExportMode::updates(&base().oplog_vv()))
        .unwrap();
    let hostile = single_change(
        &["1", "2"],
        "1@0",
        &["0@0"],
        1,
        vec![tree_op(
            1,
            json!({"type": "create", "target": "1@0", "parent": "0@1",
                   "fractional_index": "80"}),
        )],
    );

    for subscribed in [true, false] {
        // Peer A already has the concurrent change; peer B does not.
        let a = tree_victim(subscribed, false);
        a.doc.import(&concurrent).unwrap();
        let before_a = DocSnapshot::of_victim(&a);
        let result = a.doc.import_json_updates(hostile.clone());
        assert_rejected(&a, result, &before_a);

        let b = tree_victim(subscribed, false);
        let before_b = DocSnapshot::of_victim(&b);
        let result = b.doc.import_json_updates(hostile.clone());
        assert_rejected(&b, result, &before_b);
        b.doc.import(&concurrent).unwrap();
        // Arriving in the other order changes nothing.
        assert!(b.doc.import_json_updates(hostile.clone()).is_err());
    }
}

/// Two peers get the same valid and hostile updates in different orders and end in
/// the same state.
#[test]
fn peers_converge_whatever_the_arrival_order() {
    let base_doc = base();
    let base_vv = base_doc.oplog_vv();

    let p2 = doc_from_snapshot(2, &base_doc);
    let n2 = p2
        .get_tree("tree")
        .create(TreeParentId::Node(TreeID::new(1, 0)))
        .unwrap();
    p2.commit();
    let valid1 = p2.export(ExportMode::updates(&base_vv)).unwrap();
    let p2_vv = p2.oplog_vv();

    let p4 = doc_from_snapshot(4, &base_doc);
    p4.import(&valid1).unwrap();
    p4.get_tree("tree").create(n2).unwrap();
    p4.commit();
    let valid2 = p4.export(ExportMode::updates(&p2_vv)).unwrap();

    let mut updates = vec![valid1, valid2];
    for shape in SHAPES {
        updates.push(shape.blobs().0);
    }

    fn permutations(items: &mut Vec<usize>, k: usize, out: &mut Vec<Vec<usize>>) {
        if k == items.len() {
            out.push(items.clone());
            return;
        }
        for i in k..items.len() {
            items.swap(k, i);
            permutations(items, k + 1, out);
            items.swap(k, i);
        }
    }
    let mut orders = Vec::new();
    permutations(&mut (0..updates.len()).collect(), 0, &mut orders);
    assert_eq!(orders.len(), 120);

    let mut expected: Option<(LoroValue, VersionVector)> = None;
    for (n, order) in orders.iter().enumerate() {
        let v = tree_victim(n % 2 == 0, false);
        for &i in order {
            let result = v.doc.import(&updates[i]);
            if i >= 2 {
                assert!(result.is_err(), "hostile update {i} must be rejected");
            } else {
                result.unwrap();
            }
        }
        let state = (v.doc.get_deep_value(), v.doc.oplog_vv());
        assert_eq!(v.doc.state_vv(), state.1);
        match &expected {
            None => expected = Some(state),
            Some(e) => assert_eq!(&state, e, "order {order:?}"),
        }
        assert_usable(&v.doc);
    }
    let (_, vv) = expected.unwrap();
    assert_eq!(vv.get(&2), Some(&1));
    assert_eq!(vv.get(&4), Some(&1));
}

fn assert_accepted_on_paths(
    from: &LoroDoc,
    subscribers: &[bool],
    json: bool,
    extra_unsubscribed: bool,
) {
    let updates = from
        .export(ExportMode::updates(&VersionVector::default()))
        .unwrap();
    let snapshot = from.export(ExportMode::Snapshot).unwrap();
    let check_tree = |doc: &LoroDoc| {
        assert_eq!(
            doc.get_tree("tree").get_value(),
            from.get_tree("tree").get_value()
        );
    };
    for &subscribed in subscribers {
        if json {
            let schema = from
                .export_json_updates(&VersionVector::default(), &from.oplog_vv())
                .unwrap();
            let doc = doc_with_peer(77);
            let _sub = subscribed.then(|| doc.subscribe_root(Arc::new(|_| {})));
            doc.import_json_updates(schema).unwrap();
            if extra_unsubscribed {
                check_tree(&doc);
            } else {
                assert_eq!(doc.get_deep_value(), from.get_deep_value());
            }
        }
        for blob in [&updates, &snapshot] {
            let doc = doc_with_peer(77);
            let _sub = subscribed.then(|| doc.subscribe_root(Arc::new(|_| {})));
            doc.import(blob).unwrap();
            if extra_unsubscribed {
                check_tree(&doc);
            } else {
                assert_eq!(doc.get_deep_value(), from.get_deep_value());
            }
            // And through the non-empty path.
            let doc = doc_with_peer(78);
            let _sub = subscribed.then(|| doc.subscribe_root(Arc::new(|_| {})));
            doc.get_tree("other").create(None).unwrap();
            doc.commit();
            doc.import(blob).unwrap();
            check_tree(&doc);
            if extra_unsubscribed && !subscribed {
                let doc = doc_with_peer(79);
                doc.detach();
                doc.import(blob).unwrap();
                doc.try_checkout_to_latest().unwrap();
                check_tree(&doc);
            }
        }
    }
    if extra_unsubscribed {
        let doc = doc_with_peer(81);
        doc.import_batch(std::slice::from_ref(&updates)).unwrap();
        check_tree(&doc);
        // One op at a time, in reverse: everything waits as pending until the first.
        let doc = doc_with_peer(82);
        let mut parts = Vec::new();
        for (&peer, &end) in from.oplog_vv().iter() {
            for c in 0..end {
                parts.push(
                    from.export(ExportMode::updates_in_range(vec![IdSpan::new(
                        peer,
                        c,
                        c + 1,
                    )]))
                    .unwrap(),
                );
            }
        }
        for part in parts.iter().rev() {
            doc.import(part).unwrap();
        }
        check_tree(&doc);
    }
}

/// Syncs `from` into a fresh subscribed doc and an unsubscribed one, by updates, by
/// snapshot, and by JSON when `json` is set, and checks all of them equal `from`.
fn assert_accepted_everywhere(from: &LoroDoc, json: bool) {
    assert_accepted_on_paths(from, &[true, false], json, false);
}

#[test]
fn parent_created_earlier_in_the_same_change_is_accepted() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap();
    let b = tree.create(a).unwrap();
    let c = tree.create(b).unwrap();
    // Create, then move under a node created in the same change.
    let d = tree.create(None).unwrap();
    tree.mov(d, c).unwrap();
    doc.commit();
    assert_accepted_everywhere(&doc, true);
}

#[test]
fn parent_created_by_another_peer_earlier_in_history_is_accepted() {
    let doc1 = base();
    let doc2 = doc_from_snapshot(2, &doc1);
    let n2 = doc2
        .get_tree("tree")
        .create(TreeParentId::Node(TreeID::new(1, 0)))
        .unwrap();
    doc2.commit();
    let doc3 = doc_from_snapshot(3, &doc2);
    let n3 = doc3.get_tree("tree").create(n2).unwrap();
    doc3.commit();
    // Peer 1 moves its own node under a node created by peer 3.
    doc1.import(&doc3.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    doc1.get_tree("tree").create(n3).unwrap();
    doc1.commit();
    assert_accepted_everywhere(&doc1, true);
}

#[test]
fn moves_to_root_and_into_deleted_nodes_are_accepted() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap();
    let b = tree.create(a).unwrap();
    let c = tree.create(b).unwrap();
    tree.mov(c, None).unwrap();
    tree.mov(c, b).unwrap();
    doc.commit();
    tree.delete(a).unwrap();
    doc.commit();
    // A node moved under a deleted parent keeps its current semantics.
    let _moved_into_deleted = tree.mov(c, a);
    doc.commit();
    assert_accepted_everywhere(&doc, true);
}

#[test]
fn concurrent_delete_of_the_parent_is_accepted() {
    let doc1 = base();
    let doc2 = doc_from_snapshot(2, &doc1);
    let doc3 = doc_from_snapshot(3, &doc1);
    let root = TreeID::new(1, 0);

    // Peer 2 deletes the parent while peer 3 creates a child in it.
    doc2.get_tree("tree").delete(root).unwrap();
    doc2.commit();
    doc3.get_tree("tree").create(root).unwrap();
    doc3.commit();

    for subscribed in [true, false] {
        let fresh: Vec<LoroDoc> = [(50, &doc2), (51, &doc3)]
            .into_iter()
            .map(|(p, d)| {
                let f = doc_from_snapshot(p, &doc1);
                f.import(&d.export(ExportMode::updates(&doc1.oplog_vv())).unwrap())
                    .unwrap();
                f
            })
            .collect();
        let subs: Vec<Subscription> = if subscribed {
            fresh
                .iter()
                .map(|f| f.subscribe_root(Arc::new(|_| {})))
                .collect()
        } else {
            vec![]
        };
        // Cross-import in both directions.
        send(&doc3, &fresh[0]);
        send(&doc2, &fresh[1]);
        assert_eq!(fresh[0].get_deep_value(), fresh[1].get_deep_value());
        drop(subs);
    }
}

/// A node revived by undo gets a new `Create` op that carries its old id. A later
/// change naming it as its parent is honest.
#[test]
fn parent_revived_by_undo_is_accepted() {
    let doc = doc_with_peer(1);
    let mut undo = UndoManager::new(&doc);
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap();
    let b = tree.create(a).unwrap();
    doc.commit();
    tree.delete(a).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());
    assert!(tree.contains(b));
    let child = tree.create(b).unwrap();
    doc.commit();
    tree.create(a).unwrap();
    doc.commit();
    assert_eq!(tree.parent(child), Some(TreeParentId::Node(b)));
    assert_accepted_everywhere(&doc, false);
}

/// `apply_diff` creates nodes with ids of its own ops.
#[test]
fn parent_created_by_apply_diff_is_accepted() {
    let src = doc_with_peer(1);
    let tree = src.get_tree("tree");
    let n1 = tree.create(None).unwrap();
    tree.create(n1).unwrap();
    src.commit();
    let diff = src
        .diff(&Default::default(), &src.state_frontiers())
        .unwrap();

    let doc = doc_with_peer(20);
    doc.apply_diff(diff).unwrap();
    doc.commit();
    let tree = doc.get_tree("tree");
    let created = tree.nodes()[1];
    // A separate change, so the parent is resolved through the history.
    tree.create(created).unwrap();
    doc.commit();
    assert_accepted_everywhere(&doc, false);
}

/// A parent created before the shallow root is only known through the root state.
#[test]
fn parent_before_a_shallow_root_is_accepted_and_an_unknown_one_is_rejected() {
    let src = base();
    let tree = src.get_tree("tree");
    let root = TreeID::new(1, 0);
    let kept = tree.create(root).unwrap();
    let deleted = tree.create(root).unwrap();
    tree.delete(deleted).unwrap();
    src.commit();
    let shallow = src
        .export(ExportMode::shallow_snapshot(&src.oplog_frontiers()))
        .unwrap();

    let doc = doc_with_peer(5);
    doc.import(&shallow).unwrap();
    let _sub = doc.subscribe_root(Arc::new(|_| {}));

    // Honest changes after the shallow root, under nodes created before it.
    let editor = doc_from_snapshot(6, &src);
    editor.get_tree("tree").create(kept).unwrap();
    editor.get_tree("tree").create(root).unwrap();
    editor.commit();
    send(&editor, &doc);
    assert_eq!(
        doc.get_tree("tree").get_value(),
        editor.get_tree("tree").get_value()
    );

    // The same change shape under a parent that never existed.
    let last = doc.oplog_frontiers();
    let counter = doc.oplog_vv().get(&6).copied().unwrap_or(0);
    let hostile = single_change(
        &["6", "4242"],
        &format!("{counter}@0"),
        &[&format!("{}@0", counter - 1)],
        100,
        vec![tree_op(
            counter as i64,
            json!({"type": "create", "target": format!("{counter}@0"),
                   "parent": "999999@1", "fractional_index": "80"}),
        )],
    );
    let before = DocSnapshot::of(&doc);
    assert_decode_err(doc.import_json_updates(hostile));
    before.assert_unchanged(&doc);
    assert_eq!(doc.oplog_frontiers(), last);
    doc.get_tree("tree").create(root).unwrap();
    doc.commit();
}

/// Builds before loro-dev/loro#468 made `apply_diff` (and so undo) re-create a node
/// that the doc had never seen with the diff's own `TreeID`, by a `Create` whose op id
/// is not that id. The encoding stores it as a `Move` of a target with no `Create` in
/// history. A node is therefore also known through any earlier `Create`/`Move` on it,
/// not only through the op that has its id.
///
/// No subscriber: the event of such a `Move` panics on its own, before and after the
/// parent check (its metadata container has no known parent).
fn legacy_reused_target_doc() -> LoroDoc {
    let doc = doc_with_peer(7);
    // Peer 2 brings back node `5@99`, whose original `Create` it never had.
    let revive = single_change(
        &["2", "99"],
        "0@0",
        &[],
        0,
        vec![tree_op(
            0,
            json!({"type": "move", "target": "5@1", "parent": null,
                   "fractional_index": "80"}),
        )],
    );
    doc.import_json_updates(revive).unwrap();
    // A later change of peer 2 creates a child under it.
    let child = single_change(
        &["2", "99"],
        "1@0",
        &["0@0"],
        1,
        vec![tree_op(
            1,
            json!({"type": "create", "target": "1@0", "parent": "5@1",
                   "fractional_index": "80"}),
        )],
    );
    doc.import_json_updates(child).unwrap();
    assert_eq!(
        doc.get_tree("tree").parent(TreeID::new(2, 1)),
        Some(TreeParentId::Node(TreeID::new(99, 5)))
    );
    doc
}

/// Imports `from` into fresh docs by updates, snapshot, JSON, a batch, and detached,
/// without subscribers, and checks they equal `from`.
fn assert_accepted_unsubscribed(from: &LoroDoc) {
    assert_accepted_on_paths(from, &[false], true, true);
}

#[test]
fn parent_known_only_through_an_earlier_op_on_it_is_accepted() {
    let doc = legacy_reused_target_doc();
    assert_accepted_unsubscribed(&doc);
    // A third peer, which has the history, moves a node under it and creates one.
    let editor = doc_from_snapshot(8, &doc);
    let tree = editor.get_tree("tree");
    let n = tree.create(TreeID::new(99, 5)).unwrap();
    tree.mov(TreeID::new(2, 1), n).unwrap();
    editor.commit();
    assert_accepted_unsubscribed(&editor);
    send(&editor, &doc);
    assert_eq!(doc.get_deep_value(), editor.get_deep_value());
}

/// An op on the parent that the naming op cannot see does not make it valid.
#[test]
fn parent_known_only_through_a_concurrent_op_on_it_is_rejected() {
    let doc = legacy_reused_target_doc();
    // Peer 3, concurrent to all of peer 2, names `5@99` as its parent.
    let hostile = single_change(
        &["3", "99"],
        "0@0",
        &[],
        0,
        vec![tree_op(
            0,
            json!({"type": "create", "target": "0@0", "parent": "5@1",
                   "fractional_index": "80"}),
        )],
    );
    let before = DocSnapshot::of(&doc);
    assert_decode_err(doc.import_json_updates(hostile));
    before.assert_unchanged(&doc);
    doc.get_tree("tree").create(None).unwrap();
    doc.commit();
}

/// Undo, redo and `revert_to` bring deleted nodes back with ops whose ids are not the
/// nodes' ids (`TreeHandler::revive_for_apply_diff`). Changes under the revived nodes,
/// and under their revived children, are honest on every peer.
#[test]
fn parents_revived_by_undo_redo_and_revert_are_accepted() {
    let doc = doc_with_peer(1);
    let mut undo = UndoManager::new(&doc);
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap();
    let b = tree.create(a).unwrap();
    let c = tree.create(b).unwrap();
    doc.commit();
    let kept = doc.state_frontiers();
    tree.delete(a).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());
    assert!(undo.redo().unwrap());
    assert!(undo.undo().unwrap());
    tree.create(c).unwrap();
    doc.commit();
    tree.delete(a).unwrap();
    doc.commit();
    doc.revert_to(&kept).unwrap();
    doc.commit();
    assert!(tree.contains(c));

    // Another peer that has only the exported history writes under them.
    let other = doc_with_peer(2);
    other
        .import(
            &doc.export(ExportMode::updates(&VersionVector::default()))
                .unwrap(),
        )
        .unwrap();
    other.get_tree("tree").create(b).unwrap();
    other.get_tree("tree").mov(a, c).unwrap_err();
    other.get_tree("tree").create(c).unwrap();
    other.commit();
    assert_accepted_everywhere(&doc, true);
    assert_accepted_everywhere(&other, true);
    send(&other, &doc);
    assert_eq!(doc.get_deep_value(), other.get_deep_value());
}

/// A `Delete` of a node that exists in no history used to panic in the event
/// conversion (`is_node_deleted(&target).unwrap()` in `tree_state.rs`). It is rejected
/// like an unknown parent.
#[test]
fn delete_of_an_unknown_node_is_rejected() {
    for (subscribed, detached) in [(true, false), (false, false), (false, true)] {
        let v = tree_victim(subscribed, false);
        if detached {
            v.doc.detach();
        }
        let before = DocSnapshot::of_victim(&v);
        let hostile = single_change(
            &["1", "4242"],
            "1@0",
            &["0@0"],
            1,
            vec![tree_op(1, json!({"type": "delete", "target": "999999@1"}))],
        );
        let result = v.doc.import_json_updates(hostile);
        assert_rejected(&v, result, &before);
    }
}

/// Deletes of nodes created earlier in the change, by another peer, or before a
/// shallow root are honest.
#[test]
fn deletes_of_known_nodes_are_accepted() {
    let src = base();
    let root = TreeID::new(1, 0);
    let tree = src.get_tree("tree");
    let a = tree.create(root).unwrap();
    let b = tree.create(root).unwrap();
    tree.delete(b).unwrap();
    src.commit();
    let shallow = src
        .export(ExportMode::shallow_snapshot(&src.oplog_frontiers()))
        .unwrap();

    let editor = doc_from_snapshot(6, &src);
    let tree = editor.get_tree("tree");
    tree.delete(a).unwrap();
    let c = tree.create(None).unwrap();
    tree.delete(c).unwrap();
    editor.commit();
    assert_accepted_everywhere(&editor, true);

    let doc = doc_with_peer(5);
    doc.import(&shallow).unwrap();
    let _sub = doc.subscribe_root(Arc::new(|_| {}));
    send(&editor, &doc);
    assert_eq!(
        doc.get_tree("tree").get_value(),
        editor.get_tree("tree").get_value()
    );
}

#[test]
fn concurrent_moves_that_compete_for_parent_are_accepted() {
    let left = LoroDoc::new();
    left.set_peer_id(1).unwrap();
    let tree = left.get_tree("tree");
    let a = tree.create(None).unwrap();
    let b = tree.create(None).unwrap();
    left.commit();
    let base = left.oplog_vv();
    let right = left.fork();
    right.set_peer_id(2).unwrap();
    let _left_sub = left.subscribe_root(Arc::new(|_| {}));
    let _right_sub = right.subscribe_root(Arc::new(|_| {}));

    tree.mov(a, b).unwrap();
    right.get_tree("tree").mov(b, a).unwrap();
    let left_update = left.export(ExportMode::updates(&base)).unwrap();
    let right_update = right.export(ExportMode::updates(&base)).unwrap();
    left.import(&right_update).unwrap();
    right.import(&left_update).unwrap();
    assert_eq!(tree.roots(), vec![b]);
    assert_eq!(tree.parent(a), Some(TreeParentId::Node(b)));
    assert_eq!(left.get_deep_value(), right.get_deep_value());

    let fresh = LoroDoc::new();
    fresh
        .import(&left.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(fresh.get_deep_value(), left.get_deep_value());
}

/// Sequential move validation on a large tree history hits the live-state `O(depth)`
/// fast path (avoiding cold `history_cache` replay) while still rejecting cycles.
#[test]
fn sequential_move_on_large_history_validates_fast_and_rejects_cycles() {
    let source = LoroDoc::new();
    source.set_peer_id(1).unwrap();
    let tree = source.get_tree("tree");
    let root = tree.create(None).unwrap();
    let mut parent = root;
    let mut last_child = root;
    for i in 0..10_000 {
        let node = tree.create(parent).unwrap();
        if i < 16 {
            parent = node;
        }
        last_child = node;
    }
    source.commit();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();

    // Replica loads snapshot and warms the tree container.
    let replica = LoroDoc::new();
    replica.set_peer_id(2).unwrap();
    replica.import(&snapshot).unwrap();
    let _ = replica.get_tree("tree").nodes();
    let base_vv = replica.oplog_vv();

    // Valid sequential move of `last_child` under `root`.
    source.get_tree("tree").mov(last_child, root).unwrap();
    source.commit();
    let valid_update = source.export(ExportMode::updates(&base_vv)).unwrap();
    replica.import(&valid_update).unwrap();
    assert_eq!(
        replica.get_tree("tree").parent(last_child),
        Some(TreeParentId::Node(root))
    );

    // Forged sequential cyclic move (`root` moved under its descendant `parent`).
    let next_counter = replica.oplog_vv().get(&1).copied().unwrap_or(0);
    let prev_counter = next_counter - 1;
    let cyclic_move = single_change(
        &["1"],
        &format!("{next_counter}@0"),
        &[&format!("{prev_counter}@0")],
        (next_counter as u64) + 100,
        vec![tree_op(
            next_counter as i64,
            json!({
                "type": "move",
                "target": format!("{}@0", root.counter),
                "parent": format!("{}@0", parent.counter),
                "fractional_index": "80"
            }),
        )],
    );
    let vv_before = replica.oplog_vv();
    let err = replica.import_json_updates(cyclic_move).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert_eq!(replica.oplog_vv(), vv_before);
}

/// Concurrent/out-of-order cyclic moves (where `before != live_vv`) still fall back to
/// history-cache checkout and are rejected accurately, while forged `Create` ops with
/// `target != op_id` cannot bypass cycle validation.
#[test]
fn concurrent_and_forged_create_cycles_are_rejected_via_fallback() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let tree = doc.get_tree("tree");
    let a = tree.create(None).unwrap(); // 0@1
    let b = tree.create(a).unwrap(); // 1@1
    doc.commit();
    let base_snapshot = doc.export(ExportMode::Snapshot).unwrap();

    // Advance replica with a concurrent local op so live_vv != hostile op's `before`.
    let replica = LoroDoc::new();
    replica.set_peer_id(3).unwrap();
    replica.import(&base_snapshot).unwrap();
    replica.get_tree("tree").create(None).unwrap();
    replica.commit();
    let before_vv = replica.oplog_vv();

    // Peer 2 (depends only on 1@1, concurrent to peer 3) tries to move `a` under `b`.
    let concurrent_cycle = single_change(
        &["1", "2"],
        "0@1",
        &["1@0"],
        5,
        vec![tree_op(
            0,
            json!({
                "type": "move",
                "target": format!("{}@0", a.counter),
                "parent": format!("{}@0", b.counter),
                "fractional_index": "80"
            }),
        )],
    );
    let err = replica.import_json_updates(concurrent_cycle).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert_eq!(replica.oplog_vv(), before_vv);

    // Forged `Create` whose target != op_id (`target = a`, `parent = b`, `op_id = 0@2`).
    let forged_create_cycle = single_change(
        &["1", "2"],
        "0@1",
        &["1@0"],
        5,
        vec![tree_op(
            0,
            json!({
                "type": "create",
                "target": format!("{}@0", a.counter),
                "parent": format!("{}@0", b.counter),
                "fractional_index": "80"
            }),
        )],
    );
    let err = replica
        .import_json_updates(forged_create_cycle)
        .unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert_eq!(replica.oplog_vv(), before_vv);
}

/// Peer 1's chain `top (0@1) -> middle (1@1) -> bottom (2@1)`.
fn chain_doc() -> LoroDoc {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let top = tree.create(None).unwrap();
    let middle = tree.create(top).unwrap();
    tree.create(middle).unwrap();
    doc.commit();
    doc
}

/// One change by peer 1 on top of [`chain_doc`]: `ops` are `(target, parent)` moves,
/// as node counters of peer 1 (`None` = root).
fn chain_moves(ops: &[(i64, Option<i64>)]) -> String {
    let ops = ops
        .iter()
        .enumerate()
        .map(|(i, (target, parent))| {
            tree_op(
                3 + i as i64,
                json!({
                    "type": "move",
                    "target": format!("{target}@0"),
                    "parent": parent.map(|p| format!("{p}@0")),
                    "fractional_index": "80"
                }),
            )
        })
        .collect();
    single_change(&["1"], "3@0", &["2@0"], 3, ops)
}

/// Moving `middle` to the root first makes placing `top` under `bottom` valid in the
/// same change. Every import path, with and without a subscriber, accepts it, emits
/// events, and round-trips through a snapshot.
#[test]
fn reparent_made_valid_earlier_in_the_same_change_is_accepted() {
    let doc = chain_doc();
    let tree = doc.get_tree("tree");
    let [top, middle, bottom] = [0, 1, 2].map(|c| TreeID::new(1, c));
    tree.mov(middle, None).unwrap();
    tree.mov(top, bottom).unwrap();
    doc.commit();
    assert_accepted_on_paths(&doc, &[true, false], true, true);

    // The forged JSON form of the same change goes through the validator directly.
    let v = Victim::from_doc(doc_from_snapshot(3, &chain_doc()), true);
    v.doc
        .import_json_updates(chain_moves(&[(1, None), (0, Some(2))]))
        .unwrap();
    assert!(v.events.load(std::sync::atomic::Ordering::SeqCst) > 0);
    let v_tree = v.doc.get_tree("tree");
    assert_eq!(v_tree.parent(top), Some(TreeParentId::Node(bottom)));
    assert_eq!(v_tree.parent(middle), Some(TreeParentId::Root));
    let round_trip = LoroDoc::new();
    round_trip
        .import(&v.doc.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    assert_eq!(round_trip.get_deep_value(), v.doc.get_deep_value());
    assert_eq!(round_trip.get_tree("tree").nodes().len(), 3);
}

/// The same two moves in the opposite order: placing `top` under its grandchild
/// closes a cycle in the author's tree before `middle` leaves. A subscribed or
/// detached doc rejects the whole change, fires no event, stays usable, and its
/// snapshot keeps every node.
#[test]
fn cycle_closed_before_a_later_reparent_in_the_same_change_is_rejected() {
    for subscribed in [true, false] {
        for detached in [false, true] {
            let v = Victim::from_doc(doc_from_snapshot(3, &chain_doc()), subscribed);
            if detached {
                v.doc.detach();
            }
            let before = DocSnapshot::of_victim(&v);
            let result = v
                .doc
                .import_json_updates(chain_moves(&[(0, Some(2)), (1, None)]));
            assert_rejected(&v, result, &before);
            let round_trip = LoroDoc::new();
            round_trip
                .import(&v.doc.export(ExportMode::Snapshot).unwrap())
                .unwrap();
            assert_eq!(round_trip.get_deep_value(), v.doc.get_deep_value());
        }
    }
}

/// [`chain_moves`]`(&[(0, Some(2)), (1, None)])` as a binary update on top of
/// [`chain_doc`], exported by a build without the cycle check.
const CHAIN_CYCLE_UPDATE: &str = "bG9ybwAAAAAAAAAAAAAAAMv0xXUABE8DAgMCAREBAQAAAAAAAAAAAQEAAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgQAAgQAAgQQAgQBAAoAAAAAAAIAAQAB";

/// A detached doc with a memory budget imports a multi-blob batch inside one
/// batch-wide rollback scope, so the blobs skip their own op reference checks. The
/// batch must still reject a hostile blob (an unknown parent, a cycle) as a whole,
/// stay detached and silent, and accept the same batch with a legal blob instead.
#[test]
fn detached_budgeted_import_batch_validates_tree_refs() {
    fn update_from(base: &LoroDoc, peer: u64, edit: impl FnOnce(&LoroDoc)) -> Vec<u8> {
        let doc = doc_from_snapshot(peer, base);
        edit(&doc);
        doc.commit();
        doc.export(ExportMode::updates(&base.oplog_vv())).unwrap()
    }
    let budgets = [
        loro::MemoryBudget::new().with_max_doc_bytes(1 << 30),
        loro::MemoryBudget::new().with_max_pending_bytes(1 << 20),
    ];
    let chain_legal = {
        let doc = chain_doc();
        let tree = doc.get_tree("tree");
        tree.mov(TreeID::new(1, 1), None).unwrap();
        tree.mov(TreeID::new(1, 0), TreeID::new(1, 2)).unwrap();
        doc.commit();
        doc.export(ExportMode::updates(&chain_doc().oplog_vv()))
            .unwrap()
    };
    let cases: [(LoroDoc, Vec<u8>, Vec<u8>); 2] = [
        (
            base(),
            Shape::MoveSamePeer.blobs().0,
            update_from(&base(), 10, |d| {
                d.get_tree("tree").create(None).unwrap();
            }),
        ),
        (chain_doc(), decode_base64(CHAIN_CYCLE_UPDATE), chain_legal),
    ];
    for budget in budgets {
        for (source, hostile, legal) in &cases {
            let valid = update_from(source, 9, |d| {
                d.get_tree("tree").create(None).unwrap();
            });
            let v = Victim::from_doc(doc_from_snapshot(3, source), true);
            v.doc.set_memory_budget(budget.clone());
            v.doc.detach();
            let before = DocSnapshot::of_victim(&v);
            let result = v.doc.import_batch(&[valid.clone(), hostile.clone()]);
            assert_decode_err(result);
            before.assert_unchanged(&v.doc);
            assert!(v.doc.is_detached());

            v.doc.import_batch(&[valid, legal.clone()]).unwrap();
            assert!(v.doc.is_detached());
            v.doc.checkout_to_latest();
            let expected = doc_from_snapshot(11, source);
            expected.import(legal).unwrap();
            assert_eq!(
                v.doc.get_tree("tree").nodes().len(),
                expected.get_tree("tree").nodes().len() + 1
            );
            assert_usable(&v.doc);
        }
    }
}

/// Peer 99's change of [`create_reusing_a_legacy_node_id_is_cycle_checked`] that puts
/// `5@99` under `1@2`, as a binary update on top of [`legacy_reused_target_doc`],
/// exported by a build without the cycle check.
const LEGACY_CYCLE_UPDATE: &str = "bG9ybwAAAAAAAAAAAAAAAJHOaY8ABGkABgIGARsCYwAAAAAAAAACAAAAAAAAAAEBAQEBAQIAAAAFAQAAAQAGAQQBAwAABQR0cmVlCQECAgEAAwEBgA4BBAIMAAIMAAIMEAIMAQAaAAAAAQABAAEAAgABAAMAAQAEAAEABQAAAQE=";

/// In [`legacy_reused_target_doc`], node `5@99` exists (made by op `0@2`) with child
/// `1@2`. Peer 99's op `5@99` is a `Create` whose target is its own id, yet the node
/// is not new: placing it under its own child closes a cycle and is rejected on every
/// path, while placing it under the root is accepted.
#[test]
fn create_reusing_a_legacy_node_id_is_cycle_checked() {
    let peer99 = |parent: Option<&str>| {
        let mut ops: Vec<Value> = (0..5)
            .map(|c| {
                tree_op(
                    c,
                    json!({"type": "create", "target": format!("{c}@1"), "parent": null,
                           "fractional_index": "80"}),
                )
            })
            .collect();
        ops.push(tree_op(
            5,
            json!({"type": "create", "target": "5@1", "parent": parent,
                   "fractional_index": "80"}),
        ));
        single_change(&["2", "99"], "0@1", &["1@0"], 2, ops)
    };
    let cycle = peer99(Some("1@0"));
    assert!(legacy_reused_target_doc()
        .get_tree("tree")
        .contains(TreeID::new(99, 5)));

    for detached in [false, true] {
        let doc = legacy_reused_target_doc();
        if detached {
            doc.detach();
        }
        let before = DocSnapshot::of(&doc);
        assert_decode_err(doc.import_json_updates(cycle.clone()));
        before.assert_unchanged(&doc);
    }

    // The same change in a batch: peer 99's ops arrive as a second blob.
    let legal = {
        let doc = legacy_reused_target_doc();
        doc.import_json_updates(peer99(None)).unwrap();
        assert_eq!(
            doc.get_tree("tree").parent(TreeID::new(99, 5)),
            Some(TreeParentId::Root)
        );
        assert_eq!(
            doc.get_tree("tree").parent(TreeID::new(2, 1)),
            Some(TreeParentId::Node(TreeID::new(99, 5)))
        );
        doc
    };
    let base = legacy_reused_target_doc();
    let update = legal.export(ExportMode::updates(&base.oplog_vv())).unwrap();
    let other = doc_from_all_updates(12, &base);
    other.get_tree("tree").create(None).unwrap();
    other.commit();
    let other_update = other.export(ExportMode::updates(&base.oplog_vv())).unwrap();
    let hostile = decode_base64(LEGACY_CYCLE_UPDATE);
    let doc = legacy_reused_target_doc();
    let before = DocSnapshot::of(&doc);
    assert_decode_err(doc.import(&hostile));
    before.assert_unchanged(&doc);
    assert_decode_err(doc.import_batch(&[other_update.clone(), hostile]));
    before.assert_unchanged(&doc);
    assert!(!doc.is_detached());

    doc.import_batch(&[other_update, update]).unwrap();
    assert_eq!(
        doc.get_tree("tree").parent(TreeID::new(99, 5)),
        Some(TreeParentId::Root)
    );
}
