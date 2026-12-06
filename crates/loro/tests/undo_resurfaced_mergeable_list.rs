//! Undo of a step that resurfaces a hidden mergeable container and deletes a
//! regular child of it whose content includes a mergeable container.
//!
//! The undo writes the child back (recreated under a new id) and hides the
//! parent again in the same batch. The child's content must be applied before
//! the parent is hidden, otherwise it is skipped as unreachable: the parent
//! later resurfaces with an empty child, or the undo fails with
//! `ContainersNotFound` when the content's entries end up on both sides of the
//! hiding entry. See `context/mergeable-containers.md`, "Undoing creation and
//! content together".

use loro::{
    ExportMode, LoroDoc, LoroList, LoroMap, LoroMovableList, LoroResult, ToJson, UndoManager,
};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug)]
enum Holder {
    List,
    MovableList,
    Map,
}

const HOLDERS: [Holder; 3] = [Holder::List, Holder::MovableList, Holder::Map];

fn deep(doc: &LoroDoc) -> Value {
    doc.get_deep_value().to_json_value()
}

/// Ensures the mergeable holder under `m.H` and adds a regular child map whose
/// mergeable child `b` holds `c = 1`.
fn add_child(m: &LoroMap, holder: Holder) -> LoroResult<()> {
    let child = match holder {
        Holder::List => m
            .ensure_mergeable_list("H")?
            .insert_container(0, LoroMap::new())?,
        Holder::MovableList => m
            .ensure_mergeable_movable_list("H")?
            .insert_container(0, LoroMap::new())?,
        Holder::Map => m
            .ensure_mergeable_map("H")?
            .insert_container("child", LoroMap::new())?,
    };
    child.ensure_mergeable_map("b")?.insert("c", 1)?;
    Ok(())
}

/// Re-ensures the holder (resurfacing its kept state) and deletes the child.
fn resurface_and_delete_child(m: &LoroMap, holder: Holder) -> LoroResult<()> {
    match holder {
        Holder::List => m.ensure_mergeable_list("H")?.delete(0, 1),
        Holder::MovableList => m.ensure_mergeable_movable_list("H")?.delete(0, 1),
        Holder::Map => m.ensure_mergeable_map("H")?.delete("child"),
    }
}

fn three_deep_chain(m: &LoroMap) -> LoroResult<()> {
    m.ensure_mergeable_map("X")?
        .ensure_mergeable_map("Y")?
        .ensure_mergeable_text("t")?
        .insert(0, "a")
}

struct Steps {
    doc: LoroDoc,
    undo: UndoManager,
    /// The state after each of the three commits, oldest first
    states: [Value; 3],
}

/// 1. add the child; 2. delete the holder's key (hides it, state kept);
/// 3. re-ensure the holder and delete the child, optionally creating a
///    three-deep mergeable chain in the same commit.
fn steps(holder: Holder, with_chain: bool) -> Steps {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let m = doc.get_map("m");
    add_child(&m, holder).unwrap();
    doc.commit();
    let s1 = deep(&doc);
    m.delete("H").unwrap();
    doc.commit();
    let s2 = deep(&doc);
    if with_chain {
        three_deep_chain(&m).unwrap();
    }
    resurface_and_delete_child(&m, holder).unwrap();
    doc.commit();
    let s3 = deep(&doc);
    Steps {
        doc,
        undo,
        states: [s1, s2, s3],
    }
}

#[test]
fn undo_keeps_the_mergeable_content_of_a_child_of_a_resurfaced_container() {
    for holder in HOLDERS {
        for with_chain in [false, true] {
            let Steps {
                doc,
                mut undo,
                states: [s1, s2, s3],
            } = steps(holder, with_chain);
            let case = format!("{holder:?}, three-deep chain: {with_chain}");
            assert!(s1["m"]["H"].to_string().contains("\"c\":1"), "{case}");

            assert!(undo.undo().unwrap(), "{case}");
            assert_eq!(deep(&doc), s2, "{case}: first undo");
            assert!(undo.undo().unwrap(), "{case}");
            assert_eq!(deep(&doc), s1, "{case}: second undo");

            assert!(undo.redo().unwrap(), "{case}");
            assert_eq!(deep(&doc), s2, "{case}: first redo");
            assert!(undo.redo().unwrap(), "{case}");
            assert_eq!(deep(&doc), s3, "{case}: second redo");

            assert!(undo.undo().unwrap(), "{case}");
            assert!(undo.undo().unwrap(), "{case}");
            assert_eq!(deep(&doc), s1, "{case}: undo after redo");
        }
    }
}

#[test]
fn a_peer_converges_and_resurfaces_the_restored_content() {
    for holder in HOLDERS {
        let Steps {
            doc,
            mut undo,
            states,
        } = steps(holder, true);
        let peer = LoroDoc::new();
        peer.set_peer_id(2).unwrap();
        peer.import(&doc.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert!(undo.undo().unwrap());
        assert!(undo.undo().unwrap());
        peer.import(&doc.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(deep(&peer), states[0], "{holder:?}");
        assert_eq!(deep(&peer), deep(&doc), "{holder:?}");
        let replay = LoroDoc::new();
        replay
            .import(&doc.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(deep(&replay), deep(&doc), "{holder:?}");
    }
}

#[test]
fn undo_keeps_content_nested_below_a_recreated_child() {
    // The deleted item holds a regular list whose item holds the mergeable map.
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let m = doc.get_map("m");
    let item = m
        .ensure_mergeable_list("H")
        .unwrap()
        .insert_container(0, LoroMap::new())
        .unwrap();
    let inner = item.insert_container("rows", LoroList::new()).unwrap();
    let row = inner.insert_container(0, LoroMap::new()).unwrap();
    row.ensure_mergeable_map("b")
        .unwrap()
        .insert("c", 1)
        .unwrap();
    let mv = item
        .insert_container("order", LoroMovableList::new())
        .unwrap();
    mv.push(7).unwrap();
    doc.commit();
    let s1 = deep(&doc);
    m.delete("H").unwrap();
    doc.commit();
    three_deep_chain(&m).unwrap();
    m.ensure_mergeable_list("H").unwrap().delete(0, 1).unwrap();
    doc.commit();

    assert!(undo.undo().unwrap());
    assert!(undo.undo().unwrap());
    assert_eq!(deep(&doc), s1);
    assert_eq!(
        deep(&doc),
        json!({ "m": { "H": [{ "rows": [{ "b": { "c": 1 } }], "order": [7] }] } })
    );
}
