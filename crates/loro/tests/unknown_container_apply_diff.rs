//! Diffs and container inserts that would make this version create a container
//! of an unknown type (e.g. `cid:0@1:Unknown(9)`) must return `Err` without
//! modifying the doc, while docs that already hold unknown containers (written
//! by a newer Loro) keep working.

mod common;
mod unknown_container_support;

use common::{deep_json, diff_batch, from_snapshot, from_updates, ld_ins, peer};
use loro::{
    event::{Diff, DiffBatch, MapDelta},
    ContainerID, ContainerTrait, ContainerType, ExportMode, JsonMapOp, JsonOpContent, JsonSchema,
    LoroDoc, LoroList, LoroMap, ValueOrContainer, ID,
};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use unknown_container_support::{
    assert_batch_rejected, doc_with_unknown_in, is_unknown_err, list_insert_diff, map_set_diff,
    unknown_value, UNKNOWN,
};

fn unknown_ids() -> Vec<ContainerID> {
    vec![
        ContainerID::try_from("cid:0@1:Unknown(9)").unwrap(),
        ContainerID::new_normal(ID::new(1, 0), UNKNOWN),
        ContainerID::new_root("future", UNKNOWN),
    ]
}

fn assert_unknown_ids_rejected(build: impl Fn(&LoroDoc, &ContainerID) -> Vec<DiffBatch>) {
    for id in unknown_ids() {
        let doc = LoroDoc::new();
        for batch in build(&doc, &id) {
            assert_batch_rejected(&doc, batch);
        }
    }
}

#[test]
fn apply_diff_rejects_inserting_unknown_container_into_list() {
    assert_unknown_ids_rejected(|doc, id| {
        doc.get_list("list").push(1).unwrap();
        vec![diff_batch([(
            ContainerID::new_root("list", ContainerType::List),
            list_insert_diff(unknown_value(id)),
        )])]
    });
}

#[test]
fn apply_diff_rejects_inserting_unknown_container_into_movable_list() {
    assert_unknown_ids_rejected(|doc, id| {
        doc.get_movable_list("list").push(1).unwrap();
        let target = ContainerID::new_root("list", ContainerType::MovableList);
        vec![
            diff_batch([(target.clone(), list_insert_diff(unknown_value(id)))]),
            // A move of an element that is not in the list creates it
            diff_batch([(
                target,
                Diff::List(vec![ld_ins(vec![unknown_value(id)], true)]),
            )]),
        ]
    });
}

#[test]
fn apply_diff_rejects_setting_unknown_container_in_map() {
    assert_unknown_ids_rejected(|doc, id| {
        doc.get_map("map").insert("a", 1).unwrap();
        vec![diff_batch([(
            ContainerID::new_root("map", ContainerType::Map),
            map_set_diff("k", unknown_value(id)),
        )])]
    });
}

#[test]
fn apply_diff_rejects_unknown_container_in_tree_meta() {
    assert_unknown_ids_rejected(|doc, id| {
        let tree = doc.get_tree("tree");
        let node = tree.create(None).unwrap();
        tree.get_meta(node).unwrap().insert("a", 1).unwrap();
        vec![diff_batch([(
            node.associated_meta_container(),
            map_set_diff("k", unknown_value(id)),
        )])]
    });
}

#[test]
fn apply_diff_rejects_unknown_container_in_nested_new_containers() {
    assert_unknown_ids_rejected(|doc, id| {
        doc.get_map("map").insert("a", 1).unwrap();
        // `map.k` becomes a new list, and the new list gets an unknown child
        let new_list = ContainerID::new_normal(ID::new(100, 0), ContainerType::List);
        let new_mlist = ContainerID::new_normal(ID::new(100, 1), ContainerType::MovableList);
        vec![diff_batch([
            (
                ContainerID::new_root("map", ContainerType::Map),
                Diff::Map(MapDelta {
                    updated: FxHashMap::from_iter([
                        (Cow::Borrowed("k"), Some(unknown_value(&new_list))),
                        (Cow::Borrowed("m"), Some(unknown_value(&new_mlist))),
                    ]),
                }),
            ),
            (
                new_list,
                list_insert_diff(ValueOrContainer::Value(1.into())),
            ),
            (new_mlist, list_insert_diff(unknown_value(id))),
        ])]
    });
}

#[test]
fn insert_container_rejects_copying_unknown_container() {
    let (doc, unknown) = doc_with_unknown_in(|doc| {
        doc.get_map("map")
            .insert_container("k", loro::LoroText::new())
            .unwrap()
            .id()
    });
    let map = doc.get_map("map");
    let loro::ValueOrContainer::Container(loro::Container::Unknown(u)) = map.get("k").unwrap()
    else {
        panic!("expected an unknown container");
    };
    assert_eq!(u.id(), unknown);

    let list = doc.get_list("list");
    let mlist = doc.get_movable_list("mlist");
    let other = doc.get_map("other");
    mlist.insert(0, 1).unwrap();
    doc.commit();
    let before = doc.get_deep_value();
    let vv = doc.oplog_vv();
    let expect_err = |r: Result<(), loro::LoroError>| {
        let err = r.unwrap_err();
        assert!(is_unknown_err(&err), "{err:?}");
    };
    expect_err(map.insert_container("k2", u.clone()).map(|_| ()));
    expect_err(list.insert_container(0, u.clone()).map(|_| ()));
    expect_err(mlist.insert_container(0, u.clone()).map(|_| ()));
    expect_err(mlist.set_container(0, u.clone()).map(|_| ()));

    // Nested in a detached container
    let detached = LoroMap::new();
    detached.insert("x", 1).unwrap();
    detached.insert_container("u", u.clone()).unwrap();
    expect_err(list.push_container(detached).map(|_| ()));

    // Copying an attached container that holds an unknown child
    expect_err(list.push_container(map.clone()).map(|_| ()));
    let detached_list = LoroList::new();
    detached_list.push_container(map.clone()).unwrap();
    expect_err(other.insert_container("l", detached_list).map(|_| ()));

    doc.commit();
    assert_eq!(doc.get_deep_value(), before);
    assert_eq!(doc.oplog_vv(), vv);
}

/// Docs holding unknown containers keep importing, exporting, checking out,
/// moving and reverting as before; only creating an unknown container fails.
#[test]
fn existing_unknown_containers_keep_working() {
    let (doc, unknown) = doc_with_unknown_in(|doc| {
        let list = doc.get_movable_list("mlist");
        list.push("a").unwrap();
        let id = list
            .insert_container(0, loro::LoroText::new())
            .unwrap()
            .id();
        list.push("b").unwrap();
        id
    });
    let mlist = doc.get_movable_list("mlist");
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": [null, "a", "b"]})
    );

    // Export / import / checkout
    let v0 = doc.state_frontiers();
    for doc2 in [from_snapshot(&doc), from_updates(&doc)] {
        assert_eq!(deep_json(&doc2), deep_json(&doc));
        assert_eq!(
            doc2.get_movable_list("mlist")
                .get(0)
                .unwrap()
                .as_container()
                .unwrap()
                .id(),
            unknown
        );
    }

    // Moving an unknown element, then reverting and undoing the move, only
    // moves it and never creates a new container
    let mut undo = loro::UndoManager::new(&doc);
    mlist.mov(0, 2).unwrap();
    doc.commit();
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": ["a", "b", null]})
    );
    let v1 = doc.state_frontiers();
    doc.checkout(&v0).unwrap();
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": [null, "a", "b"]})
    );
    doc.try_checkout_to_latest().unwrap();

    doc.revert_to(&v0).unwrap();
    doc.commit();
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": [null, "a", "b"]})
    );
    doc.revert_to(&v1).unwrap();
    doc.commit();
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": ["a", "b", null]})
    );
    assert!(undo.undo().unwrap());
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": [null, "a", "b"]})
    );
    let diff = doc.diff(&v0, &v1).unwrap();
    doc.apply_diff(diff).unwrap();
    assert_eq!(
        deep_json(&doc),
        serde_json::json!({"mlist": ["a", "b", null]})
    );
    let only_unknown = |doc: &LoroDoc| {
        let list = doc.get_movable_list("mlist");
        (0..list.len())
            .filter_map(|i| list.get(i).unwrap().into_container().ok())
            .map(|c| c.id())
            .collect::<Vec<_>>()
    };
    assert_eq!(only_unknown(&doc), vec![unknown.clone()]);

    // Reverting to before the unknown element was deleted would recreate it:
    // rejected before any change.
    let v2 = doc.state_frontiers();
    mlist.delete(2, 1).unwrap();
    mlist.push("c").unwrap();
    doc.commit();
    let before = deep_json(&doc);
    let vv = doc.oplog_vv();
    let err = doc.revert_to(&v2).unwrap_err();
    assert!(is_unknown_err(&err), "{err:?}");
    doc.commit();
    assert_eq!(deep_json(&doc), before);
    assert_eq!(doc.oplog_vv(), vv);

    // Undoing the deletion fails without changes and drops that step
    let undo_count = undo.undo_count();
    let err = undo.undo().unwrap_err();
    assert!(is_unknown_err(&err), "{err:?}");
    doc.commit();
    assert_eq!(deep_json(&doc), before);
    assert_eq!(doc.oplog_vv(), vv);
    assert_eq!(undo.undo_count(), undo_count - 1);
}

/// JSON updates in which a newer Loro creates an unknown container under
/// `map.k` and edits it in the same change.
fn edited_unknown_child_updates() -> String {
    let doc = peer(1);
    let counter = doc
        .get_map("map")
        .insert_container("k", loro::LoroCounter::new())
        .unwrap();
    counter.increment(2.0).unwrap();
    doc.commit();
    let json = serde_json::to_string(
        &doc.export_json_updates_without_peer_compression(&Default::default(), &doc.oplog_vv())
            .unwrap(),
    )
    .unwrap();
    assert!(json.contains("cid:0@1:Counter") && json.contains(r#""type":"counter""#));
    json.replace("cid:0@1:Counter", "cid:0@1:Unknown(9)")
        .replace(r#""type":"counter""#, r#""type":"unknown""#)
}

/// Importing or checking out a change that creates and edits an unknown
/// container used to hit `unreachable!()` in `UnknownState::apply_diff`.
#[test]
fn import_and_checkout_unknown_container_created_and_edited_together() {
    let src = LoroDoc::new();
    let _sub = src.subscribe_root(std::sync::Arc::new(|_| {}));
    src.import_json_updates(edited_unknown_child_updates().as_str())
        .unwrap();
    let expected = serde_json::json!({"map": {"k": null}});
    assert_eq!(deep_json(&src), expected);

    for mode in [ExportMode::all_updates(), ExportMode::snapshot()] {
        let doc = LoroDoc::new();
        let _sub = doc.subscribe_root(std::sync::Arc::new(|_| {}));
        doc.import(&src.export(mode).unwrap()).unwrap();
        assert_eq!(deep_json(&doc), expected);
        doc.checkout(&Default::default()).unwrap();
        assert!(doc.get_map("map").get("k").is_none());
        doc.try_checkout_to_latest().unwrap();
        assert_eq!(deep_json(&doc), expected);
    }
}

/// A future container's type must survive both the snapshot key and its
/// state header, including after a lazy read and a subsequent checkout.
#[test]
fn snapshots_keep_unknown_container_types_above_four_bits() {
    let fixture = unknown_container_support::forge(|doc| {
        doc.get_counter("future").increment(1.0).unwrap();
        let child = doc
            .get_map("map")
            .insert_container("child", loro::LoroCounter::new())
            .unwrap();
        child.increment(2.0).unwrap();
        doc.get_map("map").insert("known", 42).unwrap();
    });
    let updates = serde_json::to_string(
        &fixture
            .export_json_updates_without_peer_compression(&Default::default(), &fixture.oplog_vv())
            .unwrap(),
    )
    .unwrap();
    let expected = deep_json(&fixture);
    for k in 6..=127 {
        let kind = ContainerType::Unknown(k);
        let doc = LoroDoc::new();
        let json = updates.replace(":Unknown(9)", &format!(":Unknown({k})"));
        doc.import_json_updates(json.as_str()).unwrap();
        let root = ContainerID::new_root("future", kind);
        let child = ContainerID::new_normal(ID::new(1, 1), kind);
        for source in [&doc, &from_updates(&doc)] {
            let reopened = from_snapshot(source);
            assert_eq!(deep_json(&reopened), expected);
            assert!(reopened.has_container(&root));
            let value = reopened.get_map("map").get("child").unwrap();
            assert_eq!(value.as_container().unwrap().id(), child);
            let preserved = reopened
                .export_json_updates_without_peer_compression(
                    &Default::default(),
                    &reopened.oplog_vv(),
                )
                .unwrap();
            assert_eq!(serde_json::to_string(&preserved).unwrap(), json);
            reopened.checkout(&Default::default()).unwrap();
            reopened.try_checkout_to_latest().unwrap();
            assert_eq!(deep_json(&from_snapshot(&reopened)), expected);
        }
    }
}

#[test]
fn json_rejects_unrepresentable_container_types_atomically() {
    let valid = JsonSchema::try_from(edited_unknown_child_updates()).unwrap();
    let doc = peer(2);
    doc.get_map("other").insert("k", 1).unwrap();
    doc.commit();
    let before = (doc.get_deep_value(), doc.oplog_vv());
    // 0 already means Map. The top bit of 128 and 255 is the root flag.
    for k in [0, 128, 255] {
        let id = ContainerID::new_normal(ID::new(1, 0), ContainerType::Unknown(k));
        let mut creation = valid.clone();
        let mut edit = valid.clone();
        let JsonOpContent::Map(JsonMapOp::Insert { value, .. }) =
            &mut creation.changes[0].ops[0].content
        else {
            unreachable!()
        };
        *value = id.clone().into();
        edit.changes[0].ops[1].container = id;
        for json in [creation, edit] {
            let err = doc.import_json_updates(json).unwrap_err();
            assert!(err
                .to_string()
                .contains("cannot be preserved in a snapshot"));
            assert_eq!((doc.get_deep_value(), doc.oplog_vv()), before);
        }
    }
    doc.import_json_updates(valid).unwrap();
    assert_eq!(deep_json(&from_snapshot(&doc)), deep_json(&doc));
}

/// Cursors only resolve in Text/List/MovableList; other container types,
/// including unknown ones, used to hit `unreachable!()`.
#[test]
fn cursor_on_non_sequence_container_is_not_found() {
    use loro::cursor::{CannotFindRelativePosition, Cursor, Side};
    let doc = LoroDoc::new();
    doc.get_map("map").insert("a", 1).unwrap();
    doc.commit();
    for container in [
        ContainerID::new_root("x", UNKNOWN),
        ContainerID::new_root("map", ContainerType::Map),
        ContainerID::new_root("tree", ContainerType::Tree),
    ] {
        for id in [None, Some(ID::new(1, 0))] {
            for side in [Side::Left, Side::Middle, Side::Right] {
                let cursor = Cursor::new(id, container.clone(), side, 0);
                assert!(matches!(
                    doc.get_cursor_pos(&cursor),
                    Err(CannotFindRelativePosition::IdNotFound)
                ));
            }
        }
    }
}

/// An undo cursor on a missing (e.g. unknown) container is left as is instead
/// of panicking when undo transforms it.
#[test]
fn undo_cursor_on_missing_container_does_not_panic() {
    use loro::cursor::{Cursor, Side};
    use loro::undo::CursorWithPos;
    let doc = LoroDoc::new();
    let mut undo = loro::UndoManager::new(&doc);
    undo.set_on_push(Some(Box::new(|_, _, _| {
        let mut meta = loro::UndoItemMeta::new();
        meta.cursors.push(CursorWithPos {
            cursor: Cursor::new(
                Some(ID::new(1, 0)),
                ContainerID::new_normal(ID::new(99, 1), UNKNOWN),
                Side::Left,
                0,
            ),
            pos: loro::cursor::AbsolutePosition {
                pos: 0,
                side: Side::Left,
            },
        });
        meta
    })));
    undo.set_on_pop(Some(Box::new(|_, _, _| {})));
    doc.get_text("text").insert(0, "a").unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(doc.get_text("text").to_string(), "a");
}
