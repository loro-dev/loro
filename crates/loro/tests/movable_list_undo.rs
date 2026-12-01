use loro::{ContainerTrait, ExportMode, LoroDoc, LoroText, ToJson, UndoManager};
use serde_json::{json, Value};

fn pair(values: &[i32]) -> (LoroDoc, LoroDoc) {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    for (i, x) in values.iter().enumerate() {
        a.get_movable_list("list").insert(i, *x).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();
    send(&a, &b);
    (a, b)
}

fn send(a: &LoroDoc, b: &LoroDoc) {
    b.import_with(&a.export(ExportMode::all_updates()).unwrap(), "import")
        .unwrap();
}

fn sync(a: &LoroDoc, b: &LoroDoc) {
    send(a, b);
    send(b, a);
}

fn undo(a: &LoroDoc) -> UndoManager {
    let mut u = UndoManager::new(a);
    u.add_exclude_origin_prefix("import");
    u.set_merge_interval(0);
    u
}

fn list(a: &LoroDoc) -> Value {
    a.get_movable_list("list").get_value().to_json_value()
}

fn state(a: &LoroDoc) -> Value {
    a.get_deep_value().to_json_value()
}

fn converge(a: &LoroDoc, b: &LoroDoc) {
    sync(a, b);
    assert_eq!(state(a), state(b));
    for mode in [ExportMode::Snapshot, ExportMode::all_updates()] {
        let restored = LoroDoc::new();
        restored.import(&a.export(mode).unwrap()).unwrap();
        assert_eq!(state(a), state(&restored));
    }
}

#[test]
fn undo_recreated_element_after_original_is_remotely_revived() {
    let (a, b) = pair(&[-1, 0, 1]);
    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    // This concurrent move revives the original identity, while undo has
    // already created a replacement and saved an alias to it.
    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([0, -1, 0, 1]));
    a.get_movable_list("list").delete(2, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([0, -1, 0, 1]));
    converge(&a, &b);
}

#[test]
fn revived_original_and_recreated_map_keep_distinct_contents() {
    let (a, b) = pair(&[-1, 1]);
    let child = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    child.insert("value", 7).unwrap();
    a.commit();
    converge(&a, &b);
    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);
    let before = state(&a);
    a.get_movable_list("list").delete(2, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), before);
    assert_eq!(
        a.get_movable_list("list")
            .get(0)
            .unwrap()
            .into_container()
            .unwrap()
            .id(),
        child.id()
    );
    b.get_movable_list("list")
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
        .insert("remote", true)
        .unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(
        state(&a),
        json!({"list":[{"value":7,"remote":true}, -1, {"value":7}, 1]})
    );
}

#[test]
fn removal_searches_past_deleted_neighbours_without_losing_a_moved_anchor() {
    let (a, b) = pair(&(0..64).collect::<Vec<_>>());
    let mut u = undo(&a);
    a.get_movable_list("list").delete(32, 1).unwrap();
    a.commit();
    let remote = b.get_movable_list("list");
    remote.delete(17, 31).unwrap();
    remote.mov(16, remote.len() - 1).unwrap();
    remote.insert(0, 999).unwrap();
    b.commit();
    converge(&a, &b);
    let before = list(&a);
    let mut restored = before.as_array().unwrap().clone();
    restored.push(json!(32));
    for _ in 0..3 {
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), Value::Array(restored.clone()));
        converge(&a, &b);
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), before);
        converge(&a, &b);
    }
}

#[test]
fn undo_same_element_concurrent_move() {
    // Peer 1 (A) moves 0 -> 2, peer 2 (B) concurrently moves 0 -> 1.
    // B's concurrent move wins (higher peer id), so under the provenance rule
    // A's undo leaves B's winning position [1, 0, 2, 3] alone.
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    sync(&a, &b);
    let before = list(&a);
    assert_eq!(before, json!([1, 0, 2, 3]));
    assert_eq!(u.undo(), Ok(false));
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);
    // B's set still names the original element 0 at index 1.
    b.get_movable_list("list").set(1, 99).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([1, 99, 2, 3]));
}

#[test]
fn undo_removal_uses_surviving_element_anchors() {
    // Left neighbour wins if the old neighbours cross. If it disappears, use
    // the nearest surviving right neighbour, then the start of an empty list.
    let cases = [
        (0, json!([2, 3, 0, 1])),
        (1, json!([2, 0, 1, 3])),
        (2, json!([1, 2, 3])),
        (3, json!([1, 3])),
        (4, json!([1])),
        (5, json!([0, 1, 9, 2, 3])),
    ];
    for (case, expected) in cases {
        let (a, b) = pair(&[0, 1, 2, 3]);
        let mut u = undo(&a);
        a.get_movable_list("list").delete(1, 1).unwrap();
        a.commit();
        let remote = b.get_movable_list("list");
        match case {
            0 => remote.mov(0, 3).unwrap(),
            1 => remote.mov(2, 0).unwrap(),
            2 => remote.delete(0, 1).unwrap(),
            3 => {
                remote.delete(2, 1).unwrap();
                remote.delete(0, 1).unwrap();
            }
            4 => {
                remote.delete(2, 2).unwrap();
                remote.delete(0, 1).unwrap();
            }
            5 => remote.insert(1, 9).unwrap(),
            _ => unreachable!(),
        }
        b.commit();
        converge(&a, &b);
        let removed = list(&a);
        assert!(u.undo().unwrap(), "case {case}");
        assert_eq!(list(&a), expected, "case {case}");
        converge(&a, &b);
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), removed, "case {case}");
        converge(&a, &b);
    }
}

#[test]
fn undo_insertion_follows_identity_after_remote_move_with_equal_values() {
    let (a, b) = pair(&[7, 7]);
    let mut u = undo(&a);
    a.get_movable_list("list").insert(1, 7).unwrap();
    a.commit();
    send(&a, &b);
    b.get_movable_list("list").mov(1, 2).unwrap();
    b.commit();
    converge(&a, &b);
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([7, 7]));
    // Edit the two original identities before receiving the undo. Comparing
    // payloads would allow the wrong equal-valued element to be deleted.
    b.get_movable_list("list").set(0, 10).unwrap();
    b.get_movable_list("list").set(1, 20).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([10, 20]));
}

#[test]
fn undo_move_does_not_revive_remotely_deleted_element() {
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    send(&a, &b);
    b.get_movable_list("list").delete(2, 1).unwrap();
    b.commit();
    converge(&a, &b);
    let version = a.oplog_vv();
    // The moved element is gone: the step went with it when the deletion
    // arrived (context/undo-history-boundaries.md, "Dead steps are dropped").
    assert_eq!(u.undo_count(), 0);
    assert!(!u.undo().unwrap());
    assert_eq!(a.oplog_vv(), version);
    assert_eq!(list(&a), json!([1, 2, 3]));
    converge(&a, &b);
}

#[test]
fn older_steps_follow_recreated_scalar_identities() {
    let (a, b) = pair(&[0, 1]);
    let mut u = undo(&a);
    a.get_movable_list("list").insert(1, 7).unwrap();
    a.commit();
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    for _ in 0..3 {
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!([0, 7, 1]));
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!([0, 1]));
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!([0, 7, 1]));
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!([0, 1]));
        converge(&a, &b);
    }
}

#[test]
fn removal_anchors_follow_recreated_neighbour_identities() {
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    a.get_movable_list("list").delete(0, 1).unwrap();
    a.commit();
    b.get_movable_list("list").mov(2, 0).unwrap();
    b.commit();
    converge(&a, &b);
    for _ in 0..3 {
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!([0, 2, 3]));
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!([0, 1, 2, 3]));
        converge(&a, &b);
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!([0, 2, 3]));
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!([2, 3]));
        converge(&a, &b);
    }
}

#[test]
fn undo_removal_does_not_duplicate_element_rescued_by_concurrent_move() {
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    b.get_movable_list("list").mov(1, 3).unwrap();
    b.get_movable_list("list").set(3, 99).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([0, 2, 3, 99]));
    assert!(!u.undo().unwrap());
    assert_eq!(list(&a), json!([0, 2, 3, 99]));
    converge(&a, &b);
}

#[test]
fn undo_move_distinguishes_equal_scalar_identities() {
    // A has higher peer id than B so A's concurrent move wins; undoing A's
    // move lets B's losing move decide (moving element 0 from index 2 to 1)
    // while preserving its identity so B's set on element 0 still lands on it.
    let a = LoroDoc::new();
    a.set_peer_id(2).unwrap();
    for x in [7, 7, 7] {
        a.get_movable_list("list").push(x).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(1).unwrap();
    send(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    sync(&a, &b);
    assert!(u.undo().unwrap());
    // Before receiving A's undo, element 0 is at index 2 on B.
    b.get_movable_list("list").set(2, 99).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([7, 99, 7]));
}

#[test]
fn older_list_step_survives_parent_recreation() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let child = doc
        .get_map("root")
        .insert_container("list", loro::LoroMovableList::new())
        .unwrap();
    child.push(0).unwrap();
    doc.commit();
    let mut u = undo(&doc);
    child.push(1).unwrap();
    doc.commit();
    doc.get_map("root").delete("list").unwrap();
    doc.commit();
    for _ in 0..3 {
        assert!(u.undo().unwrap());
        assert_eq!(state(&doc), json!({"root":{"list":[0,1]}}));
        assert!(u.undo().unwrap());
        assert_eq!(state(&doc), json!({"root":{"list":[0]}}));
        assert!(u.redo().unwrap());
        assert_eq!(state(&doc), json!({"root":{"list":[0,1]}}));
        assert!(u.redo().unwrap());
        assert_eq!(state(&doc), json!({"root":{}}));
    }
}

#[test]
fn concurrent_move_undo_after_parent_recreation_keeps_identity() {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let child = a
        .get_map("root")
        .insert_container("list", loro::LoroMovableList::new())
        .unwrap();
    for value in 0..4 {
        child.push(value).unwrap();
    }
    a.commit();
    let mut u = undo(&a);
    child.mov(0, 2).unwrap();
    a.commit();
    a.get_map("root").delete("list").unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();
    send(&a, &b);
    let remote = b
        .get_map("root")
        .get("list")
        .unwrap()
        .into_container()
        .unwrap()
        .into_movable_list()
        .unwrap();
    remote.mov(2, 1).unwrap();
    b.commit();
    sync(&a, &b);
    // B moved the recreated element 0 after syncing, so B's later move is in
    // effect and A's undo leaves element 0 at index 1 while preserving identity.
    assert!(!u.undo().unwrap());
    assert_eq!(state(&a), json!({"root":{"list":[1,0,2,3]}}));
    remote.set(1, 99).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(state(&a), json!({"root":{"list":[1,99,2,3]}}));
}

#[test]
fn undo_group_spanning_remote_changes_keeps_identity_and_anchors() {
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    u.group_start().unwrap();
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    b.get_map("remote").insert("unrelated", true).unwrap();
    b.commit();
    send(&b, &a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    u.group_end();
    assert_eq!(u.undo_count(), 1);
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([0, 1, 2, 3]));
    assert_eq!(
        a.get_map("remote")
            .get("unrelated")
            .unwrap()
            .get_deep_value()
            .to_json_value(),
        json!(true)
    );
    assert!(u.redo().unwrap());
    assert_eq!(list(&a), json!([2, 3, 0]));
    converge(&a, &b);
}

#[test]
fn undo_concurrent_child_move_preserves_child_identity_and_content() {
    // A has higher peer id than B so A's concurrent move wins; undoing A's
    // move lets B's losing move decide (index 1) while preserving the child
    // container's identity and content.
    let a = LoroDoc::new();
    a.set_peer_id(2).unwrap();
    for x in [0, 1, 2] {
        a.get_movable_list("list").push(x).unwrap();
    }
    let child = a
        .get_movable_list("list")
        .insert_container(0, LoroText::new())
        .unwrap();
    child.insert(0, "content").unwrap();
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(1).unwrap();
    converge(&a, &b);
    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(state(&a), json!({"list":[0,1,"content",2]}));
    assert!(u.undo().unwrap());
    assert_eq!(
        a.get_movable_list("list")
            .get(1)
            .unwrap()
            .into_container()
            .unwrap()
            .id(),
        child.id()
    );
    assert_eq!(child.to_string(), "content");
    assert_eq!(state(&a), json!({"list":[0,"content",1,2]}));
    converge(&a, &b);
}

#[test]
fn concurrent_move_pairs_preserve_all_elements_through_undo_redo() {
    for from_a in 0..4 {
        for to_a in 0..4 {
            if from_a == to_a {
                continue;
            }
            for from_b in 0..4 {
                for to_b in 0..4 {
                    if from_b == to_b {
                        continue;
                    }
                    let (a, b) = pair(&[0, 1, 2, 3]);
                    let mut u = undo(&a);
                    a.get_movable_list("list").mov(from_a, to_a).unwrap();
                    a.commit();
                    b.get_movable_list("list").mov(from_b, to_b).unwrap();
                    b.commit();
                    sync(&a, &b);
                    let merged = list(&a);
                    let changed = u.undo().unwrap();
                    let mut values = list(&a)
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_i64().unwrap())
                        .collect::<Vec<_>>();
                    values.sort();
                    assert_eq!(
                        values,
                        vec![0, 1, 2, 3],
                        "moves {from_a}->{to_a}, {from_b}->{to_b}"
                    );
                    if changed {
                        assert!(u.redo().unwrap());
                        assert_eq!(list(&a), merged);
                    }
                    // B has not received the undo/redo. Its sets still name
                    // the original identities, including the moved scalar.
                    for (index, value) in merged.as_array().unwrap().iter().enumerate() {
                        b.get_movable_list("list")
                            .set(index, value.as_i64().unwrap() + 10)
                            .unwrap();
                    }
                    b.commit();
                    converge(&a, &b);
                    let mut values = list(&a)
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_i64().unwrap())
                        .collect::<Vec<_>>();
                    values.sort();
                    assert_eq!(values, vec![10, 11, 12, 13]);
                }
            }
        }
    }
}

#[test]
fn undo_removal_after_concurrent_neighbour_move() {
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    sync(&a, &b);
    assert_eq!(list(&a), json!([0, 2, 3]));
    let result = u.undo();
    assert_eq!(result, Ok(true));
    println!(
        "CASE4_MINIMAL before=[0,2,3] undo={result:?} after={}",
        list(&a)
    );
    assert_eq!(list(&a), json!([0, 1, 2, 3]));
    sync(&a, &b);
    assert_eq!(state(&a), state(&b));
    for _ in 0..3 {
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!([0, 2, 3]));
        converge(&a, &b);
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!([0, 1, 2, 3]));
        converge(&a, &b);
    }
}

#[test]
fn undo_deleting_revived_original_element_restores_it() {
    // Regression for loro-dev/loro#1234 (case a):
    // Deleting an element, undoing it (creating a replacement and recording
    // original -> replacement), importing a concurrent remote move that revives
    // the original, and then deleting the revived original must allow undo to
    // restore it rather than returning false.
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();

    let list_a = a.get_movable_list("list");
    list_a.insert(0, "a").unwrap();
    list_a.insert(1, "b").unwrap();
    a.commit();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();

    let mut u = UndoManager::new(&a);
    u.set_merge_interval(0);

    list_a.delete(0, 1).unwrap();
    a.commit();

    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();

    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!(["a", "b"]));

    a.import(&b.export(ExportMode::Snapshot).unwrap()).unwrap();
    assert_eq!(list(&a), json!(["a", "b", "a"]));

    // Delete the revived original at index 2, leaving the replacement at index 0.
    list_a.delete(2, 1).unwrap();
    a.commit();
    assert_eq!(list(&a), json!(["a", "b"]));
    assert!(u.can_undo());

    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!(["a", "b", "a"]));

    for _ in 0..2 {
        assert!(u.redo().unwrap());
        assert_eq!(list(&a), json!(["a", "b"]));
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!(["a", "b", "a"]));
    }
    converge(&a, &b);
}

#[test]
fn undo_then_redo_move_anchors_to_revived_original_not_copy() {
    // Regression for loro-dev/loro#1234 (case b):
    // After a remote move revives the original "b" alongside its undo copy,
    // undoing and redoing an earlier move of "a" must anchor to the revived
    // original "b" rather than its copy, restoring ["b", "b", "a"].
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();

    let list_a = a.get_movable_list("list");
    list_a.insert(0, "a").unwrap();
    list_a.insert(1, "b").unwrap();
    a.commit();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();

    let mut u = UndoManager::new(&a);
    u.set_merge_interval(0);

    list_a.mov(0, 1).unwrap(); // ["b", "a"]
    a.commit();

    list_a.delete(0, 1).unwrap(); // ["a"]
    a.commit();
    assert!(u.undo().unwrap()); // ["b'", "a"]

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    a.import(&b.export(ExportMode::Snapshot).unwrap()).unwrap();

    let before = list(&a);
    assert_eq!(before, json!(["b", "b", "a"]));

    assert!(u.undo().unwrap());
    assert!(u.redo().unwrap());
    assert_eq!(list(&a), before);
    converge(&a, &b);
}

#[test]
fn undo_editing_revived_original_child_map_targets_original_not_copy() {
    let (a, b) = pair(&[-1, 1]);
    let child = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    child.insert("value", 7).unwrap();
    a.commit();
    converge(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);

    // Edit the revived original map (at index 0) and undo; undo must revert
    // the original map rather than touching the replacement map (at index 2).
    let revived_map = a
        .get_movable_list("list")
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_eq!(revived_map.id(), child.id());
    revived_map.insert("value", 99).unwrap();
    a.commit();
    assert_eq!(
        state(&a),
        json!({"list":[{"value":99}, -1, {"value":7}, 1]})
    );

    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[{"value":7}, -1, {"value":7}, 1]}));
    converge(&a, &b);
}

#[test]
fn undo_editing_revived_nested_map_targets_original_and_keeps_copy() {
    // MovableList -> Map -> Map:
    // After a remote move revives the original element, collaborator edits the
    // COPY's nested map to 42 while locally the ORIGINAL's nested map changes
    // 7 -> 99. Undo must restore the original to 7 and leave the copy at 42.
    let (a, b) = pair(&[-1, 1]);
    let outer = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    let inner = outer
        .insert_container("nested", loro::LoroMap::new())
        .unwrap();
    inner.insert("v", 7).unwrap();
    a.commit();
    converge(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);

    // Index 0 is the revived original; index 2 is the undo-created copy.
    let copy_outer_b = b
        .get_movable_list("list")
        .get(2)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let copy_inner_b = copy_outer_b
        .get("nested")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_ne!(copy_inner_b.id(), inner.id());
    copy_inner_b.insert("v", 42).unwrap();
    b.commit();
    converge(&a, &b);

    let orig_outer_a = a
        .get_movable_list("list")
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let orig_inner_a = orig_outer_a
        .get("nested")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_eq!(orig_inner_a.id(), inner.id());
    orig_inner_a.insert("v", 99).unwrap();
    a.commit();

    assert_eq!(
        state(&a),
        json!({"list":[{"nested":{"v":99}}, -1, {"nested":{"v":42}}, 1]})
    );

    assert!(u.undo().unwrap());
    assert_eq!(
        state(&a),
        json!({"list":[{"nested":{"v":7}}, -1, {"nested":{"v":42}}, 1]})
    );
    converge(&a, &b);
}

#[test]
fn undo_editing_revived_nested_containers_prunes_whole_subtree() {
    // Verify subtree pruning across List, Tree, and nested MovableList inside a
    // revived MovableList element.
    let (a, b) = pair(&[0]);
    let outer = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    let nested_list = outer
        .insert_container("items", loro::LoroList::new())
        .unwrap();
    let list_map = nested_list
        .insert_container(0, loro::LoroMap::new())
        .unwrap();
    list_map.insert("x", 1).unwrap();

    let nested_tree = outer
        .insert_container("tree", loro::LoroTree::new())
        .unwrap();
    let tree_node = nested_tree.create(None).unwrap();
    nested_tree
        .get_meta(tree_node)
        .unwrap()
        .insert("t", "orig")
        .unwrap();

    let nested_mlist = outer
        .insert_container("mlist", loro::LoroMovableList::new())
        .unwrap();
    nested_mlist.push("m0").unwrap();
    a.commit();
    converge(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);

    // Collaborator edits the copy's nested containers at index 2.
    let copy_outer_b = b
        .get_movable_list("list")
        .get(2)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    copy_outer_b
        .get("items")
        .unwrap()
        .into_container()
        .unwrap()
        .into_list()
        .unwrap()
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
        .insert("x", 100)
        .unwrap();
    let copy_tree_b = copy_outer_b
        .get("tree")
        .unwrap()
        .into_container()
        .unwrap()
        .into_tree()
        .unwrap();
    let copy_node = copy_tree_b.roots()[0];
    copy_tree_b
        .get_meta(copy_node)
        .unwrap()
        .insert("t", "copy")
        .unwrap();
    b.commit();
    converge(&a, &b);

    // Locally edit the revived original's nested List->Map, Tree meta, and
    // nested MovableList element, then undo each.
    list_map.insert("x", 2).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(list_map.get("x").unwrap().into_value().unwrap(), 1.into());

    nested_tree
        .get_meta(tree_node)
        .unwrap()
        .insert("t", "edited")
        .unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(
        nested_tree
            .get_meta(tree_node)
            .unwrap()
            .get("t")
            .unwrap()
            .into_value()
            .unwrap(),
        "orig".into()
    );

    nested_mlist.delete(0, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(nested_mlist.get_value().to_json_value(), json!(["m0"]));

    // Copy's nested containers remain untouched by all three undos.
    let copy_outer_a = a
        .get_movable_list("list")
        .get(2)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_eq!(
        copy_outer_a
            .get("items")
            .unwrap()
            .into_container()
            .unwrap()
            .into_list()
            .unwrap()
            .get(0)
            .unwrap()
            .into_container()
            .unwrap()
            .into_map()
            .unwrap()
            .get("x")
            .unwrap()
            .into_value()
            .unwrap(),
        100.into()
    );
    let copy_tree_a = copy_outer_a
        .get("tree")
        .unwrap()
        .into_container()
        .unwrap()
        .into_tree()
        .unwrap();
    assert_eq!(
        copy_tree_a
            .get_meta(copy_tree_a.roots()[0])
            .unwrap()
            .get("t")
            .unwrap()
            .into_value()
            .unwrap(),
        "copy".into()
    );
    converge(&a, &b);
}

#[test]
fn unpaused_checkout_clears_element_and_container_remaps() {
    let (a, b) = pair(&[20]);
    let child = a
        .get_movable_list("list")
        .insert_container(0, loro::LoroMap::new())
        .unwrap();
    child.insert("v", 7).unwrap();
    a.commit();
    converge(&a, &b);
    let initial = a.oplog_frontiers();
    let mut u = undo(&a);

    // Populate both element_remap and container_remap.
    a.get_movable_list("list").delete(0, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());

    // Checkout to an earlier version (unpaused): clears stacks and both remaps.
    a.checkout(&initial).unwrap();
    assert!(!u.can_undo());
    assert!(!u.can_redo());

    // While detached, import a remote move that revives the original element
    // and its child map.
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    send(&b, &a);

    // Re-attach to latest: emits Checkout (unpaused), ensuring both remaps are
    // clear even though Import did not fire while detached.
    a.try_checkout_to_latest().unwrap();
    assert_eq!(state(&a), json!({"list":[{"v":7}, 20, {"v":7}]}));

    // Edit the revived original child map at index 2 and undo; must target the
    // original map rather than the copy at index 0.
    child.insert("v", 99).unwrap();
    a.commit();
    assert_eq!(state(&a), json!({"list":[{"v":7}, 20, {"v":99}]}));
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[{"v":7}, 20, {"v":7}]}));

    // Delete the revived original element at index 2 and undo; must succeed.
    a.get_movable_list("list").delete(2, 1).unwrap();
    a.commit();
    assert_eq!(state(&a), json!({"list":[{"v":7}, 20]}));
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[{"v":7}, 20, {"v":7}]}));
    converge(&a, &b);
}

#[test]
fn paused_checkout_preserves_element_and_container_remaps() {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let list_a = a.get_movable_list("list");
    let map = list_a.insert_container(0, loro::LoroMap::new()).unwrap();
    map.insert("k", 1).unwrap();
    list_a.push(10).unwrap();
    a.commit();
    let initial = a.oplog_frontiers();

    let mut u = undo(&a);
    // Step 1: edit child map (references original map cid).
    map.insert("k", 2).unwrap();
    a.commit();
    // Step 2: move scalar element 10 to index 0 (references original elem id).
    list_a.mov(1, 0).unwrap();
    a.commit();
    // Step 3: delete both elements, then undo to populate element_remap and container_remap.
    list_a.delete(0, 2).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[10, {"k":2}]}));

    // Pause undo manager and perform a checkout round-trip; both stacks and both
    // remap tables must survive.
    u.pause();
    a.checkout(&initial).unwrap();
    a.try_checkout_to_latest().unwrap();
    u.resume();

    // Undo Step 2 (move of 10): requires element_remap to find recreated 10'.
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[{"k":2}, 10]}));

    // Undo Step 1 (map edit k: 1 -> 2): requires container_remap to find recreated map'.
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list":[{"k":1}, 10]}));
}

#[test]
fn undo_editing_revived_mergeable_child_map_targets_original_and_keeps_copy() {
    // MovableList -> Map -> ensure_mergeable_map:
    // Mergeable children are stored as binary markers in the parent Map.
    // After a remote move revives the original element, collaborator edits the
    // COPY's mergeable child map to 42 while locally the ORIGINAL's mergeable
    // child map changes 7 -> 99. Undo must restore the original to 7 and leave
    // the copy at 42.
    let (a, b) = pair(&[-1, 1]);
    let outer = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    let inner = outer.ensure_mergeable_map("nested").unwrap();
    inner.insert("v", 7).unwrap();
    a.commit();
    converge(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    converge(&a, &b);

    // Index 0 is the revived original; index 2 is the undo-created copy.
    let copy_outer_b = b
        .get_movable_list("list")
        .get(2)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let copy_inner_b = copy_outer_b.ensure_mergeable_map("nested").unwrap();
    assert_ne!(copy_inner_b.id(), inner.id());
    copy_inner_b.insert("v", 42).unwrap();
    b.commit();
    converge(&a, &b);

    let orig_outer_a = a
        .get_movable_list("list")
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let orig_inner_a = orig_outer_a.ensure_mergeable_map("nested").unwrap();
    assert_eq!(orig_inner_a.id(), inner.id());
    orig_inner_a.insert("v", 99).unwrap();
    a.commit();

    assert_eq!(
        state(&a),
        json!({"list":[{"nested":{"v":99}}, -1, {"nested":{"v":42}}, 1]})
    );

    assert!(u.undo().unwrap());
    assert_eq!(
        state(&a),
        json!({"list":[{"nested":{"v":7}}, -1, {"nested":{"v":42}}, 1]})
    );
    converge(&a, &b);
}

#[test]
fn paused_checkout_reconciles_revived_nested_map_on_return_to_latest() {
    // Pause undo, checkout history, import a remote move that revives an
    // original element (plus a collaborator edit to the copy's nested map),
    // checkout back to latest, and resume. Returning to latest must prune
    // revived identities while keeping still-dead remaps for older undo items.
    let (a, b) = pair(&[-1, 1]);
    let outer = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    let inner = outer
        .insert_container("nested", loro::LoroMap::new())
        .unwrap();
    inner.insert("v", 7).unwrap();
    a.commit();
    converge(&a, &b);
    let c = LoroDoc::new();
    c.set_peer_id(3).unwrap();
    send(&a, &c);
    let history = a.oplog_frontiers();

    let mut u = undo(&a);
    // Earlier undo step on element `-1` (at index 0): move it to the end.
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    // Delete both the outer map (now at index 0) and `-1` (now at index 2),
    // then undo to populate remaps for both.
    a.get_movable_list("list").delete(0, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    a.get_movable_list("list").delete(2, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    // Sync the undo-created copies to B so B can edit the copy's nested map.
    send(&a, &b);

    // Pause undo and detach to historical frontiers.
    u.pause();
    a.checkout(&history).unwrap();

    // While A is detached, C (which hasn't seen A's delete) moves the original
    // outer map (reviving it), and B edits the copy's nested map to 42.
    c.get_movable_list("list").mov(1, 0).unwrap();
    c.commit();

    // Edit the copy's nested map on B to 42.
    let copy_outer_b = b
        .get_movable_list("list")
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let copy_inner_b = copy_outer_b
        .get("nested")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_ne!(copy_inner_b.id(), inner.id());
    copy_inner_b.insert("v", 42).unwrap();
    b.commit();

    // Import both B's edit to the copy and C's reviving move while A is detached.
    send(&b, &a);
    send(&c, &a);

    // Return to latest while paused: must prune the revived outer/inner map
    // remaps while keeping the still-dead `-1` element remap intact.
    a.try_checkout_to_latest().unwrap();
    u.resume();

    // Locate the revived original nested map (same cid as `inner`) and edit it 7 -> 99.
    inner.insert("v", 99).unwrap();
    a.commit();

    assert!(u.undo().unwrap());
    // Original nested map reverted to 7; copy's nested map remains 42.
    assert_eq!(inner.get("v").unwrap().into_value().unwrap(), 7.into());
    let copy_inner_a = (0..a.get_movable_list("list").len())
        .filter_map(|i| {
            a.get_movable_list("list")
                .get(i)?
                .into_container()
                .ok()?
                .into_map()
                .ok()?
                .get("nested")?
                .into_container()
                .ok()?
                .into_map()
                .ok()
        })
        .find(|m| m.id() == copy_inner_b.id())
        .expect("copy nested map should still exist");
    assert_eq!(
        copy_inner_a.get("v").unwrap().into_value().unwrap(),
        42.into()
    );

    // Older undo step (moving `-1` from before `outer` to the end) still works
    // via its preserved element remap and anchors `-1` immediately before the
    // revived original `outer`.
    assert!(u.undo().unwrap());
    assert_eq!(
        state(&a),
        json!({"list":[{"nested":{"v":42}}, -1, {"nested":{"v":7}}, 1]})
    );
    converge(&a, &b);
    converge(&a, &c);
}

#[test]
fn paused_checkout_roundtrip_skips_dead_deleted_list_and_keeps_child_undo() {
    // Regression: editing a Map inside a MovableList element 7 -> 99, deleting
    // the whole parent list, undoing the delete (creating a copy), pausing
    // undo, checking out a historical version, returning to latest, resuming,
    // and undoing the 7 -> 99 edit must restore 7 on the visible copy.
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let root = doc.get_map("root");
    let list = root
        .insert_container("list", loro::LoroMovableList::new())
        .unwrap();
    let item = list.insert_container(0, loro::LoroMap::new()).unwrap();
    item.insert("v", 7).unwrap();
    doc.commit();
    let history = doc.oplog_frontiers();

    let mut u = undo(&doc);
    item.insert("v", 99).unwrap();
    doc.commit();

    root.delete("list").unwrap();
    doc.commit();
    assert!(u.undo().unwrap());
    assert_eq!(state(&doc), json!({"root":{"list":[{"v":99}]}}));

    u.pause();
    doc.checkout(&history).unwrap();
    doc.try_checkout_to_latest().unwrap();
    u.resume();

    assert!(u.undo().unwrap());
    assert_eq!(state(&doc), json!({"root":{"list":[{"v":7}]}}));
}

#[test]
fn paused_checkout_to_latest_frontiers_then_attach_reconciles_revived_remaps() {
    // Regression: pause, detach to history, import a remote move that revives
    // the original element (plus a collaborator edit to the copy's nested map),
    // call `checkout(&oplog_frontiers())` (still detached) followed by
    // `try_attach()` (which short-circuits without a checkout event), resume,
    // edit the original 7 -> 99, and undo. Must revert original to 7 and leave
    // copy at 42.
    let (a, b) = pair(&[-1, 1]);
    let outer = a
        .get_movable_list("list")
        .insert_container(1, loro::LoroMap::new())
        .unwrap();
    let inner = outer
        .insert_container("nested", loro::LoroMap::new())
        .unwrap();
    inner.insert("v", 7).unwrap();
    a.commit();
    converge(&a, &b);
    let c = LoroDoc::new();
    c.set_peer_id(3).unwrap();
    send(&a, &c);
    let history = a.oplog_frontiers();

    let mut u = undo(&a);
    a.get_movable_list("list").delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    send(&a, &b);

    u.pause();
    a.checkout(&history).unwrap();

    // C revives the original element; B edits the copy's nested map to 42.
    c.get_movable_list("list").mov(1, 0).unwrap();
    c.commit();
    let copy_outer_b = b
        .get_movable_list("list")
        .get(1)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let copy_inner_b = copy_outer_b
        .get("nested")
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    assert_ne!(copy_inner_b.id(), inner.id());
    copy_inner_b.insert("v", 42).unwrap();
    b.commit();

    send(&b, &a);
    send(&c, &a);

    // Reach latest frontiers while still detached, then re-attach (no-op event).
    let latest = a.oplog_frontiers();
    a.checkout(&latest).unwrap();
    assert!(a.is_detached());
    a.try_attach().unwrap();
    assert!(!a.is_detached());
    u.resume();

    inner.insert("v", 99).unwrap();
    a.commit();

    assert!(u.undo().unwrap());
    assert_eq!(inner.get("v").unwrap().into_value().unwrap(), 7.into());
    let copy_inner_a = (0..a.get_movable_list("list").len())
        .filter_map(|i| {
            a.get_movable_list("list")
                .get(i)?
                .into_container()
                .ok()?
                .into_map()
                .ok()?
                .get("nested")?
                .into_container()
                .ok()?
                .into_map()
                .ok()
        })
        .find(|m| m.id() == copy_inner_b.id())
        .expect("copy nested map should still exist");
    assert_eq!(
        copy_inner_a.get("v").unwrap().into_value().unwrap(),
        42.into()
    );
    converge(&a, &b);
    converge(&a, &c);
}

#[test]
fn undo_set_on_revived_original_respects_provenance_rule() {
    // Case 1: A sets original "a" -> "a1", deletes it, undoes (creating copy "a1").
    // Remote B (unseen delete) revives original by moving it AND overwrites original
    // with "remote_orig", while also overwriting the copy with "remote_copy".
    // Undoing A's older set on original must leave BOTH remote writes alone.
    {
        let a = LoroDoc::new();
        a.set_peer_id(1).unwrap();
        let list_a = a.get_movable_list("list");
        list_a.push("a").unwrap();
        list_a.push("b").unwrap();
        a.commit();

        let b = LoroDoc::new();
        b.set_peer_id(2).unwrap();
        send(&a, &b);

        let mut u = undo(&a);
        list_a.set(0, "a1").unwrap();
        a.commit();
        list_a.delete(0, 1).unwrap();
        a.commit();
        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!(["a1", "b"]));

        // B revives original element 0 and overwrites its value.
        let list_b = b.get_movable_list("list");
        list_b.mov(0, 1).unwrap();
        list_b.set(1, "remote_orig").unwrap();
        b.commit();
        converge(&a, &b);
        assert_eq!(list(&a), json!(["a1", "b", "remote_orig"]));

        // B overwrites the copy at index 0.
        b.get_movable_list("list").set(0, "remote_copy").unwrap();
        b.commit();
        converge(&a, &b);
        assert_eq!(list(&a), json!(["remote_copy", "b", "remote_orig"]));

        // Undo A's older set ("a" -> "a1"): B's write wins on original, so no-op.
        assert!(!u.undo().unwrap());
        assert_eq!(list(&a), json!(["remote_copy", "b", "remote_orig"]));
        converge(&a, &b);
    }

    // Case 2: Same setup, except B only revives original by moving it (does NOT
    // overwrite original's value), while overwriting the copy with "remote_copy".
    // A's "a1" is still the winning op on original, so undo reverts original to
    // "a" while leaving the copy at "remote_copy".
    {
        let a = LoroDoc::new();
        a.set_peer_id(1).unwrap();
        let list_a = a.get_movable_list("list");
        list_a.push("a").unwrap();
        list_a.push("b").unwrap();
        a.commit();

        let b = LoroDoc::new();
        b.set_peer_id(2).unwrap();
        send(&a, &b);

        let mut u = undo(&a);
        list_a.set(0, "a1").unwrap();
        a.commit();
        // Sync A's set to B so B knows "a1", before A deletes.
        send(&a, &b);

        list_a.delete(0, 1).unwrap();
        a.commit();
        assert!(u.undo().unwrap());

        b.get_movable_list("list").mov(0, 1).unwrap();
        b.commit();
        converge(&a, &b);
        assert_eq!(list(&a), json!(["a1", "b", "a1"]));

        b.get_movable_list("list").set(0, "remote_copy").unwrap();
        b.commit();
        converge(&a, &b);
        assert_eq!(list(&a), json!(["remote_copy", "b", "a1"]));

        assert!(u.undo().unwrap());
        assert_eq!(list(&a), json!(["remote_copy", "b", "a"]));
        converge(&a, &b);
    }
}

#[test]
fn undo_move_leaves_later_remote_move_alone() {
    // A moves element 0 -> 2; B syncs and moves element 0 -> 1.
    // B's later move is in effect, so A's undo must leave [1, 0, 2, 3] alone.
    let (a, b) = pair(&[0, 1, 2, 3]);
    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    send(&a, &b);

    b.get_movable_list("list").mov(2, 1).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([1, 0, 2, 3]));

    assert!(!u.undo().unwrap());
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);
}

#[test]
fn undo_winning_move_falls_back_to_losing_concurrent_move_and_redo_rules() {
    // Rule additions (1) & (2) for MovableList positions:
    // - A (peer 2) moves 0 -> 2; B (peer 1) concurrently moves 0 -> 1.
    //   A's move wins ([1, 2, 0, 3]).
    // - A undoes: removing A's winning move lets B's losing move win ([1, 0, 2, 3]).
    // - Redo without B writing in between re-applies A's move ([1, 2, 0, 3]).
    // - Undo again returns to B's [1, 0, 2, 3]; if B then moves 0 -> 3, redo
    //   leaves B's new move ([1, 2, 3, 0]) alone.
    let a = LoroDoc::new();
    a.set_peer_id(2).unwrap();
    for x in [0, 1, 2, 3] {
        a.get_movable_list("list").push(x).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(1).unwrap();
    send(&a, &b);

    let mut u = undo(&a);
    // Earlier move by A (0 -> 3 -> 0? No: move 0 -> 3, then move 3 -> 2).
    // Start with a single move 0 -> 2 to test undo -> redo round-trip first.
    a.get_movable_list("list").mov(0, 2).unwrap();
    a.commit();
    b.get_movable_list("list").mov(0, 1).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([1, 2, 0, 3]));

    // (1) Undo removes A's winning move and shows B's losing move [1, 0, 2, 3].
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);

    // (2a) Redo without B writing in between re-applies A's move [1, 2, 0, 3].
    assert!(u.redo().unwrap());
    assert_eq!(list(&a), json!([1, 2, 0, 3]));
    converge(&a, &b);

    // Undo again returns to [1, 0, 2, 3], then B moves 0 -> 3 in between.
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);

    b.get_movable_list("list").mov(1, 3).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([1, 2, 3, 0]));

    // (2b) Redo after B wrote again leaves B's [1, 2, 3, 0] alone.
    assert!(!u.redo().unwrap());
    assert_eq!(list(&a), json!([1, 2, 3, 0]));
    converge(&a, &b);
}

#[test]
fn earlier_undo_respects_restored_remote_move_provenance() {
    // A (peer 2) moves 0 -> 3 (step 1), syncs to B (peer 1), then A moves
    // 3 -> 2 (step 2) concurrently with B moving 3 -> 1. A's step 2 wins.
    // Undo #1 removes step 2 and restores B's move ([1, 0, 2, 3], recording
    // provenance -> B's move). Undo #2 (for step 1) must see B's restored move
    // as B's and leave [1, 0, 2, 3] alone!
    let a = LoroDoc::new();
    a.set_peer_id(2).unwrap();
    for x in [0, 1, 2, 3] {
        a.get_movable_list("list").push(x).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(1).unwrap();
    send(&a, &b);

    let mut u = undo(&a);
    a.get_movable_list("list").mov(0, 3).unwrap();
    a.commit();
    send(&a, &b);
    assert_eq!(list(&a), json!([1, 2, 3, 0]));

    a.get_movable_list("list").mov(3, 2).unwrap();
    a.commit();
    b.get_movable_list("list").mov(3, 1).unwrap();
    b.commit();
    converge(&a, &b);
    assert_eq!(list(&a), json!([1, 2, 0, 3]));

    // Undo #1 restores B's losing move [1, 0, 2, 3].
    assert!(u.undo().unwrap());
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);

    // Undo #2 (step 1) must NOT overwrite B's restored move!
    assert!(!u.undo().unwrap());
    assert_eq!(list(&a), json!([1, 0, 2, 3]));
    converge(&a, &b);
}

/// Undoing A's winning concurrent move lets B's losing move decide, even when B
/// moved a neighbour of that element afterwards. The result must equal the list
/// B would see if A's move had never happened (pre-merge review of #1353: the
/// old history-based anchor search put the element on the wrong side of the
/// neighbour B moved).
#[test]
fn undo_winning_move_after_remote_neighbour_move_matches_list_without_it() {
    // (A's target, B's losing target) for element 0; afterwards B moves element
    // 1 to just after element 2.
    for (a_to, b_to) in [(4, 2), (3, 2), (4, 1), (3, 1)] {
        let a = LoroDoc::new();
        a.set_peer_id(2).unwrap(); // A wins ties against B (peer 1)
        for x in 0..5 {
            a.get_movable_list("list").push(x).unwrap();
        }
        a.commit();
        let b = LoroDoc::new();
        b.set_peer_id(1).unwrap();
        send(&a, &b);

        let mut u = undo(&a);
        a.get_movable_list("list").mov(0, a_to).unwrap();
        a.commit();
        b.get_movable_list("list").mov(0, b_to).unwrap();
        b.commit();
        sync(&a, &b);

        // B moves element 1 to just after element 2.
        let bl = b.get_movable_list("list");
        let values: Vec<i64> = serde_json::from_value(list(&b)).unwrap();
        let from = values.iter().position(|&v| v == 1).unwrap();
        let after_two = values.iter().position(|&v| v == 2).unwrap();
        let to = if from < after_two {
            after_two
        } else {
            after_two + 1
        };
        bl.mov(from, to).unwrap();
        b.commit();
        converge(&a, &b);
        let before_undo = list(&a);

        // Oracle: B's two moves on the original list, without A's move.
        let mut expected: Vec<i64> = (0..5).collect();
        let e = expected.remove(0);
        expected.insert(b_to, e);
        let one = expected.iter().position(|&v| v == 1).unwrap();
        let e = expected.remove(one);
        let two = expected.iter().position(|&v| v == 2).unwrap();
        expected.insert(two + 1, e);

        assert!(u.undo().unwrap(), "a_to={a_to} b_to={b_to}");
        assert_eq!(list(&a), json!(expected), "a_to={a_to} b_to={b_to}");
        converge(&a, &b);

        assert!(u.redo().unwrap(), "a_to={a_to} b_to={b_to}");
        assert_eq!(list(&a), before_undo, "a_to={a_to} b_to={b_to}");
        converge(&a, &b);
    }
}

/// A remote move revives the original element while its list is deleted here
/// (its tree node is), so no import event names the list, and the node comes
/// back by a local undo. The original is alive again: an edit of its child
/// must undo on the original, not on the copy an earlier undo made.
#[test]
fn remap_of_an_element_revived_while_its_list_was_deleted_is_not_followed() {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let tree = a.get_tree("tree");
    let node = tree.create(loro::TreeParentId::Root).unwrap();
    let list = tree
        .get_meta(node)
        .unwrap()
        .insert_container("list", loro::LoroMovableList::new())
        .unwrap();
    list.push(-1).unwrap();
    let child = list.insert_container(1, loro::LoroMap::new()).unwrap();
    child.insert("value", 7).unwrap();
    list.push(1).unwrap();
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();
    send(&a, &b);
    let items = |doc: &LoroDoc| {
        doc.get_tree("tree")
            .get_meta(node)
            .unwrap()
            .get("list")
            .unwrap()
            .into_container()
            .unwrap()
            .into_movable_list()
            .unwrap()
            .get_deep_value()
            .to_json_value()
    };

    let mut u = undo(&a);
    list.delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(items(&a), json!([-1, {"value": 7}, 1]));
    tree.delete(node).unwrap();
    a.commit();

    // B has seen neither the deletion nor its undo.
    b.get_tree("tree")
        .get_meta(node)
        .unwrap()
        .get("list")
        .unwrap()
        .into_container()
        .unwrap()
        .into_movable_list()
        .unwrap()
        .mov(1, 0)
        .unwrap();
    b.commit();
    send(&b, &a);
    assert!(u.undo().unwrap());
    assert_eq!(items(&a), json!([{"value": 7}, -1, {"value": 7}, 1]));

    child.insert("value", 99).unwrap();
    a.commit();
    assert_eq!(items(&a), json!([{"value": 99}, -1, {"value": 7}, 1]));
    assert!(u.undo().unwrap());
    assert_eq!(items(&a), json!([{"value": 7}, -1, {"value": 7}, 1]));
    converge(&a, &b);
}

/// A remote move revives a tree an undo had copied; a peer then deletes a node
/// in the original. An older step names that node: its copy lives in the
/// copied tree, so its remap must not be followed into the original.
#[test]
fn undo_of_an_old_tree_move_after_the_original_tree_was_revived() {
    for delete_parent in [true, false] {
        let (a, b) = pair(&[0]);
        let tree = a
            .get_movable_list("list")
            .insert_container(1, loro::LoroTree::new())
            .unwrap();
        let p = tree.create(loro::TreeParentId::Root).unwrap();
        let n = if delete_parent {
            tree.create(p).unwrap()
        } else {
            tree.create(loro::TreeParentId::Root).unwrap()
        };
        a.commit();
        converge(&a, &b);

        let mut u = undo(&a);
        // Older than the copy made below.
        if delete_parent {
            tree.mov(n, loro::TreeParentId::Root).unwrap();
        } else {
            tree.mov(n, p).unwrap();
        }
        a.commit();
        send(&a, &b);
        // Delete the element and undo: the tree and its nodes become copies.
        a.get_movable_list("list").delete(1, 1).unwrap();
        a.commit();
        assert!(u.undo().unwrap());
        // B has not seen that: its move revives the original element and tree.
        b.get_movable_list("list").mov(1, 0).unwrap();
        b.commit();
        sync(&a, &b);
        assert!(!tree.is_deleted());
        b.get_tree(tree.id())
            .delete(if delete_parent { p } else { n })
            .unwrap();
        b.commit();
        send(&b, &a);

        // The old move names the original tree, which is alive.
        u.undo().unwrap();
        assert!(
            tree.roots().iter().all(|id| *id == p || *id == n),
            "delete_parent {delete_parent}: undo made a new node in the original tree: {:?}",
            tree.roots()
        );
        if delete_parent {
            assert_eq!(tree.roots(), vec![n]);
        } else {
            assert!(tree.is_node_deleted(&n).unwrap());
        }
        converge(&a, &b);
    }
}

/// A edits a value inside an element's child map, deletes the element and
/// undoes that (the child is a copy now). B's concurrent move brings the
/// original back, and B then deletes it. A's undo of the old edit means the
/// copy again, as it does for a scalar element: what B's revival reported for
/// the original says nothing about the copy.
#[test]
fn undo_of_an_old_child_edit_reaches_the_copy_after_the_original_came_and_went() {
    for kind in ["scalar", "map", "nested map", "mergeable map"] {
        let (a, b) = pair(&[-1, 1]);
        let list = a.get_movable_list("list");
        // The map that holds `v`, if the element is not a scalar.
        let holder = match kind {
            "scalar" => {
                list.insert(1, 7).unwrap();
                None
            }
            "map" => Some(list.insert_container(1, loro::LoroMap::new()).unwrap()),
            "nested map" => Some(
                list.insert_container(1, loro::LoroMap::new())
                    .unwrap()
                    .insert_container("inner", loro::LoroMap::new())
                    .unwrap(),
            ),
            _ => Some(
                list.insert_container(1, loro::LoroMap::new())
                    .unwrap()
                    .ensure_mergeable_map("inner")
                    .unwrap(),
            ),
        };
        if let Some(map) = &holder {
            map.insert("v", 7).unwrap();
        }
        a.commit();
        converge(&a, &b);
        let with_v = |v: i32| match kind {
            "scalar" => json!({"list": [-1, v, 1]}),
            "map" => json!({"list": [-1, {"v": v}, 1]}),
            _ => json!({"list": [-1, {"inner": {"v": v}}, 1]}),
        };

        let mut u = undo(&a);
        match &holder {
            Some(map) => map.insert("v", 99).unwrap(),
            None => list.set(1, 99).unwrap(),
        }
        a.commit();
        send(&a, &b);
        list.delete(1, 1).unwrap();
        a.commit();
        assert!(u.undo().unwrap(), "{kind}");
        assert_eq!(state(&a), with_v(99), "{kind}");

        // B has not seen the deletion: its move revives the original, which
        // B then deletes.
        b.get_movable_list("list").mov(1, 0).unwrap();
        b.commit();
        sync(&a, &b);
        b.get_movable_list("list").delete(0, 1).unwrap();
        b.commit();
        send(&b, &a);
        assert_eq!(state(&a), with_v(99), "{kind}");

        assert!(
            u.undo().unwrap(),
            "{kind}: the old edit is undone on the copy"
        );
        assert_eq!(state(&a), with_v(7), "{kind}");
        converge(&a, &b);
    }
}

/// The same with a text child: the old edit's positions are rebased over what
/// happened to the copy, not over the revival of the original (whose event is
/// its whole content).
#[test]
fn undo_of_an_old_text_edit_reaches_the_copy_after_the_original_came_and_went() {
    let (a, b) = pair(&[-1, 1]);
    let list = a.get_movable_list("list");
    let text = list.insert_container(1, LoroText::new()).unwrap();
    text.insert(0, "hello").unwrap();
    a.commit();
    converge(&a, &b);

    let mut u = undo(&a);
    text.insert(5, " world").unwrap();
    a.commit();
    send(&a, &b);
    list.delete(1, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list": [-1, "hello world", 1]}));

    b.get_movable_list("list").mov(1, 0).unwrap();
    b.commit();
    sync(&a, &b);
    // B types into the copy, then deletes the original it revived.
    let copy = b
        .get_movable_list("list")
        .get(2)
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    copy.insert(0, ">> ").unwrap();
    b.get_movable_list("list").delete(0, 1).unwrap();
    b.commit();
    send(&b, &a);
    assert_eq!(state(&a), json!({"list": [-1, ">> hello world", 1]}));

    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list": [-1, ">> hello", 1]}));
    converge(&a, &b);
}

/// A paused manager, a checkout to an old version, detached editing: the
/// original map is alive there, so an edit of it is undone on it. (When
/// remaps were pruned on import instead of followed lazily, the stale
/// `original -> copy` entry sent the undo to the copy, which does not exist at
/// that version: `undo()` returned false and the edit stayed.)
#[test]
fn undo_in_detached_editing_means_the_original_that_is_alive_there() {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    let list = a.get_movable_list("list");
    let map = list.insert_container(0, loro::LoroMap::new()).unwrap();
    map.insert("k", 1).unwrap();
    a.commit();
    let initial = a.oplog_frontiers();

    let mut u = undo(&a);
    // Delete the element and undo: the map is a copy now, with a remap.
    list.delete(0, 1).unwrap();
    a.commit();
    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list": [{"k": 1}]}));

    u.pause();
    a.checkout(&initial).unwrap();
    a.set_detached_editing(true);
    u.resume();
    assert_eq!(state(&a), json!({"list": [{"k": 1}]}));
    map.insert("k", 4).unwrap();
    a.commit();
    assert_eq!(state(&a), json!({"list": [{"k": 4}]}));

    assert!(u.undo().unwrap());
    assert_eq!(state(&a), json!({"list": [{"k": 1}]}));
}

/// What a child of a list element looks like in these tests: `a`, `b` with
/// this peer's `X` and another peer's `P` in front.
#[derive(Clone, Copy, Debug)]
enum Child {
    Text,
    List,
    Movable,
}

impl Child {
    fn make(self, list: &loro::LoroMovableList) -> loro::Container {
        match self {
            Child::Text => {
                let t = list.insert_container(1, LoroText::new()).unwrap();
                t.insert(0, "ab").unwrap();
                loro::Container::Text(t)
            }
            Child::List => {
                let l = list.insert_container(1, loro::LoroList::new()).unwrap();
                l.push("a").unwrap();
                l.push("b").unwrap();
                loro::Container::List(l)
            }
            Child::Movable => {
                let l = list
                    .insert_container(1, loro::LoroMovableList::new())
                    .unwrap();
                l.push("a").unwrap();
                l.push("b").unwrap();
                loro::Container::MovableList(l)
            }
        }
    }

    fn insert_front(child: &loro::Container, s: &str) {
        match child {
            loro::Container::Text(t) => t.insert(0, s).unwrap(),
            loro::Container::List(l) => l.insert(0, s).unwrap(),
            loro::Container::MovableList(l) => l.insert(0, s).unwrap(),
            _ => unreachable!(),
        }
    }

    fn expect(self, items: &[&str]) -> Value {
        let child = match self {
            Child::Text => json!(items.concat()),
            _ => json!(items),
        };
        json!({"list": [-1, child, 1]})
    }
}

/// The copy of the element's child on `doc` (the only container in the list).
fn only_child(doc: &LoroDoc) -> loro::Container {
    doc.get_movable_list("list")
        .get(1)
        .unwrap()
        .into_container()
        .unwrap()
}

/// A's old insert of `X` lives on a copy (the element was deleted and that
/// was undone). B then inserts `P` in front of it on the copy. However A
/// learns of that, attached, or while its manager is paused and the document
/// is checked out elsewhere, A's undo removes `X`, not `P`: the step is
/// rebased over the copy's history, not over the import events the manager
/// happened to see.
#[test]
fn undo_on_a_copy_is_rebased_over_changes_that_arrived_while_paused_and_detached() {
    for child_kind in [Child::Text, Child::List, Child::Movable] {
        for grouped in [false, true] {
            for detached in [false, true] {
                let case = format!("{child_kind:?} grouped {grouped} detached {detached}");
                let (a, b) = pair(&[-1, 1]);
                let list = a.get_movable_list("list");
                let child = child_kind.make(&list);
                a.commit();
                converge(&a, &b);
                let initial = a.oplog_frontiers();

                let mut u = undo(&a);
                if grouped {
                    u.group_start().unwrap();
                    a.get_map("other").insert("k", 1).unwrap();
                    a.commit();
                }
                Child::insert_front(&child, "X");
                a.commit();
                if grouped {
                    u.group_end();
                }
                list.delete(1, 1).unwrap();
                a.commit();
                assert!(u.undo().unwrap(), "{case}");
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["X", "a", "b"])["list"]
                );
                send(&a, &b);

                Child::insert_front(&only_child(&b), "P");
                b.commit();
                if detached {
                    u.pause();
                    a.checkout(&initial).unwrap();
                    send(&b, &a);
                    a.checkout_to_latest();
                    u.resume();
                } else {
                    send(&b, &a);
                }
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["P", "X", "a", "b"])["list"],
                    "{case}"
                );

                assert!(u.undo().unwrap(), "{case}");
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["P", "a", "b"])["list"],
                    "{case}"
                );
                converge(&a, &b);
            }
        }
    }
}

/// B's insert in front of A's `X` happens on the original, before A deletes
/// the element and undoes that. The copy is born with it, and A's undo of the
/// old insert still removes `X`.
#[test]
fn undo_on_a_copy_is_rebased_over_changes_made_to_the_original_before_it_was_copied() {
    for child_kind in [Child::Text, Child::List, Child::Movable] {
        let (a, b) = pair(&[-1, 1]);
        let list = a.get_movable_list("list");
        let child = child_kind.make(&list);
        a.commit();
        converge(&a, &b);

        let mut u = undo(&a);
        Child::insert_front(&child, "X");
        a.commit();
        send(&a, &b);
        Child::insert_front(&only_child(&b), "Q");
        b.commit();
        send(&b, &a);
        list.delete(1, 1).unwrap();
        a.commit();
        assert!(u.undo().unwrap(), "{child_kind:?}");
        assert_eq!(
            state(&a)["list"],
            child_kind.expect(&["Q", "X", "a", "b"])["list"]
        );

        assert!(u.undo().unwrap(), "{child_kind:?}");
        assert_eq!(
            state(&a)["list"],
            child_kind.expect(&["Q", "a", "b"])["list"],
            "{child_kind:?}"
        );
        converge(&a, &b);
    }
}

/// The same reconnect with a container that was never copied: what arrived
/// while the manager was paused and the document checked out elsewhere still
/// counts when the step is rebased.
#[test]
fn undo_is_rebased_over_changes_that_arrived_while_paused_and_detached() {
    for child_kind in [Child::Text, Child::List, Child::Movable] {
        let (a, b) = pair(&[-1, 1]);
        let list = a.get_movable_list("list");
        let child = child_kind.make(&list);
        a.commit();
        converge(&a, &b);
        let initial = a.oplog_frontiers();

        let mut u = undo(&a);
        Child::insert_front(&child, "X");
        a.commit();
        send(&a, &b);
        Child::insert_front(&only_child(&b), "P");
        b.commit();
        u.pause();
        a.checkout(&initial).unwrap();
        send(&b, &a);
        a.checkout_to_latest();
        u.resume();
        assert_eq!(
            state(&a)["list"],
            child_kind.expect(&["P", "X", "a", "b"])["list"]
        );

        assert!(u.undo().unwrap(), "{child_kind:?}");
        assert_eq!(
            state(&a)["list"],
            child_kind.expect(&["P", "a", "b"])["list"],
            "{child_kind:?}"
        );
        converge(&a, &b);
    }
}

/// How the document got out of sync with the undo manager's events.
#[derive(Clone, Copy, Debug)]
enum Away {
    /// `detach()`: no checkout, no event.
    Detach,
    /// A checkout to an old version.
    Checkout,
}

/// Whatever way changes reached the document without an event the manager
/// composed (`detach()` emits none at all), an undo afterwards is rebased
/// over them: A's `X` goes, B's `P` in front of it stays. With `resume`
/// before or after the document is attached again.
#[test]
fn undo_catches_up_with_changes_it_got_no_event_for() {
    for away in [Away::Detach, Away::Checkout] {
        for resume_while_away in [false, true] {
            for child_kind in [Child::Text, Child::List, Child::Movable] {
                let case = format!("{away:?} resume_while_away {resume_while_away} {child_kind:?}");
                let (a, b) = pair(&[-1, 1]);
                let list = a.get_movable_list("list");
                let child = child_kind.make(&list);
                a.commit();
                converge(&a, &b);
                let initial = a.oplog_frontiers();

                let mut u = undo(&a);
                Child::insert_front(&child, "X");
                a.commit();
                send(&a, &b);
                Child::insert_front(&only_child(&b), "P");
                b.commit();

                u.pause();
                match away {
                    Away::Detach => a.detach(),
                    Away::Checkout => a.checkout(&initial).unwrap(),
                }
                send(&b, &a);
                if resume_while_away {
                    // The manager is paused again before the document moves.
                    u.resume();
                    u.pause();
                }
                a.checkout_to_latest();
                u.resume();
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["P", "X", "a", "b"])["list"],
                    "{case}"
                );

                assert!(u.undo().unwrap(), "{case}");
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["P", "a", "b"])["list"],
                    "{case}"
                );
                assert!(u.redo().unwrap(), "{case}");
                assert_eq!(
                    state(&a)["list"],
                    child_kind.expect(&["P", "X", "a", "b"])["list"],
                    "{case}"
                );
                converge(&a, &b);
            }
        }
    }
}

/// An import into a detached document does not change its state, so it is
/// nothing to catch up with: an edit made there in detached editing is undone
/// as it stands, and the import shows only after the document is attached.
#[test]
fn undo_in_detached_editing_ignores_an_import_that_did_not_reach_the_state() {
    let (a, b) = pair(&[-1, 1]);
    let child = Child::Text.make(&a.get_movable_list("list"));
    a.commit();
    converge(&a, &b);

    a.detach();
    a.set_detached_editing(true);
    let mut u = undo(&a);
    Child::insert_front(&child, "X");
    a.commit();
    Child::insert_front(&only_child(&b), "P");
    b.commit();
    send(&b, &a);
    assert_eq!(
        state(&a)["list"],
        Child::Text.expect(&["X", "a", "b"])["list"]
    );

    assert!(u.undo().unwrap());
    assert_eq!(state(&a)["list"], Child::Text.expect(&["a", "b"])["list"]);
    a.checkout_to_latest();
    assert_eq!(
        state(&a)["list"],
        Child::Text.expect(&["P", "a", "b"])["list"]
    );
}

/// An import whose changes all lose (a concurrent move by the peer that loses
/// the tie) changes nothing visible and emits no event, but it moves the
/// document's version. That is not a stretch of changes the undo manager
/// missed: the undo after it must not check the document out to read history.
/// (`movable_list_undo_perf.rs` has the timing guard on a large history.)
#[test]
fn undo_after_an_import_with_no_visible_change_reads_no_history() {
    // What a checkout leaves behind: the diff calculator's trackers. With
    // `LORO_VERIFY_UNDO_LOG` every undo checks out to compare, so only the
    // result is checked then.
    let verifying = std::env::var_os("LORO_VERIFY_UNDO_LOG").is_some();
    let diff_trackers = |doc: &LoroDoc| doc.memory_stats().diff_calc_bytes;
    let a = LoroDoc::new();
    a.set_peer_id(2).unwrap();
    for i in 0..6 {
        a.get_movable_list("list").push(i).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(1).unwrap();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let mut u = UndoManager::new(&a);
    u.set_merge_interval(0);

    for round in 0..3 {
        b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
            .unwrap();
        // A (peer 2) wins the tie over B (peer 1).
        a.get_movable_list("list").mov(0, 5).unwrap();
        a.commit();
        let before = list(&a);
        let from_b = b.oplog_vv();
        b.get_movable_list("list").mov(0, 2).unwrap();
        b.commit();
        let version = a.state_frontiers();
        a.import(&b.export(ExportMode::updates(&from_b)).unwrap())
            .unwrap();
        assert_eq!(list(&a), before, "round {round}: the import is invisible");
        assert_ne!(a.state_frontiers(), version);

        let cached = diff_trackers(&a);
        assert!(u.undo().unwrap(), "round {round}");
        assert_ne!(list(&a), before, "round {round}");
        if !verifying {
            assert_eq!(
                diff_trackers(&a),
                cached,
                "round {round}: the undo checked out"
            );
        }
    }
    b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
        .unwrap();
    assert_eq!(state(&a), state(&b));
}
