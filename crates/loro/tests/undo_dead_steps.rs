//! Undo/redo steps that lost all effect to remote changes are removed from
//! the stacks when those changes arrive (context/undo-history-boundaries.md,
//! "Dead steps are dropped"): `can_undo`/`can_redo` say whether a call would
//! change the document, and each call performs one step that has an effect.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use loro::{ExportMode, LoroDoc, LoroMap, LoroText, ToJson, TreeParentId, UndoManager};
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

fn manager(doc: &LoroDoc) -> UndoManager {
    let mut undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
}

fn value(doc: &LoroDoc) -> serde_json::Value {
    doc.get_deep_value().to_json_value()
}

/// A (peer 1) with its manager, and B (peer 2), in sync after `setup` ran on
/// A as one recorded step.
fn pair(setup: impl FnOnce(&LoroDoc)) -> (LoroDoc, UndoManager, LoroDoc) {
    let a = peer(1);
    let undo = manager(&a);
    setup(&a);
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    (a, undo, b)
}

/// One recorded step on `doc`.
fn step(doc: &LoroDoc, f: impl FnOnce(&LoroDoc)) {
    f(doc);
    doc.commit();
}

/// A change by the collaborator, imported by A.
fn remote(a: &LoroDoc, b: &LoroDoc, f: impl FnOnce(&LoroDoc)) {
    sync(a, b);
    f(b);
    b.commit();
    sync(b, a);
}

#[test]
fn text_insert_deleted_remotely_is_dropped() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(4, "XYZ").unwrap());
    assert_eq!(undo.undo_count(), 2);

    // Part of the step is deleted: it still has an effect.
    remote(&a, &b, |b| b.get_text("t").delete(5, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "baseXZ");
    assert_eq!(undo.undo_count(), 2);

    // The rest is deleted: the step is gone when the change arrives.
    remote(&a, &b, |b| b.get_text("t").delete(4, 2).unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.can_undo());

    // One call undoes the step before it.
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
    assert!(undo.redo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    // The dropped step is not on the redo stack either.
    assert!(!undo.can_redo());
}

#[test]
fn a_partially_dead_text_step_undoes_what_is_left() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(2, "XYZ").unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(3, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "baXZse");
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 1);
}

#[test]
fn a_step_that_puts_text_back_is_never_dropped() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "hello world").unwrap());
    step(&a, |a| a.get_text("t").delete(0, 6).unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(0, 5).unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "hello ");
}

#[test]
fn list_insert_deleted_remotely_is_dropped() {
    let (a, mut undo, b) = pair(|a| a.get_list("l").insert(0, "base").unwrap());
    step(&a, |a| {
        a.get_list("l").insert(1, 1).unwrap();
        a.get_list("l").insert(2, 2).unwrap();
    });
    remote(&a, &b, |b| b.get_list("l").delete(1, 1).unwrap());
    assert_eq!(undo.undo_count(), 2, "one inserted element is left");
    remote(&a, &b, |b| b.get_list("l").delete(1, 1).unwrap());
    assert_eq!(value(&a), json!({"l": ["base"]}));
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a), json!({"l": []}));
    assert!(!undo.can_undo());
}

#[test]
fn map_keys_won_by_another_peer_are_dropped() {
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 0).unwrap());
    step(&a, |a| {
        a.get_map("m").insert("x", 1).unwrap();
        a.get_map("m").insert("y", 1).unwrap();
    });
    // One key overwritten: the step still reverts the other.
    remote(&a, &b, |b| b.get_map("m").insert("x", 2).unwrap());
    assert_eq!(undo.undo_count(), 2);
    // The other key deleted by the collaborator: nothing of the step is left.
    remote(&a, &b, |b| b.get_map("m").delete("y").unwrap());
    assert_eq!(undo.undo_count(), 1);

    assert!(undo.undo().unwrap());
    assert_eq!(value(&a), json!({"m": {"x": 2}}));
    assert!(!undo.can_undo());
}

#[test]
fn a_partially_overwritten_map_step_reverts_its_other_key() {
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 0).unwrap());
    step(&a, |a| {
        a.get_map("m").insert("x", 1).unwrap();
        a.get_map("m").insert("y", 1).unwrap();
    });
    remote(&a, &b, |b| b.get_map("m").insert("x", 2).unwrap());
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a), json!({"m": {"base": 0, "x": 2}}));
    assert_eq!(undo.undo_count(), 1);
}

#[test]
fn tree_steps_die_when_another_peer_moves_or_deletes_the_node() {
    for delete in [false, true] {
        let a = peer(1);
        let mut undo = manager(&a);
        let tree = a.get_tree("tree");
        let root = tree.create(None).unwrap();
        let other = tree.create(None).unwrap();
        let node = tree.create(None).unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);
        step(&a, |_| tree.mov(node, root).unwrap());
        assert_eq!(undo.undo_count(), 2);

        remote(&a, &b, |b| {
            let tree = b.get_tree("tree");
            if delete {
                tree.delete(node).unwrap();
            } else {
                tree.mov(node, None).unwrap();
            }
        });
        // The node is where the collaborator put it; undoing the move would
        // change nothing.
        assert_eq!(undo.undo_count(), 1, "delete: {delete}");
        assert!(undo.can_undo());

        // The step before it created the three nodes. The collaborator
        // decides `node` now, so undo removes the other two.
        assert!(undo.undo().unwrap());
        assert!(tree.is_node_deleted(&root).unwrap());
        assert!(tree.is_node_deleted(&other).unwrap());
        assert_eq!(tree.is_node_deleted(&node).unwrap(), delete);
        assert!(!undo.can_undo());
    }
}

#[test]
fn a_tree_step_with_one_node_left_is_kept() {
    let a = peer(1);
    let mut undo = manager(&a);
    let tree = a.get_tree("tree");
    let root = tree.create(None).unwrap();
    let x = tree.create(None).unwrap();
    let y = tree.create(None).unwrap();
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    step(&a, |_| {
        tree.mov(x, root).unwrap();
        tree.mov(y, root).unwrap();
    });
    remote(&a, &b, |b| b.get_tree("tree").delete(x).unwrap());
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert_eq!(tree.parent(y), Some(TreeParentId::Root));
    assert!(tree.is_node_deleted(&x).unwrap());
}

#[test]
fn tree_metadata_won_by_another_peer_is_dropped() {
    let a = peer(1);
    let mut undo = manager(&a);
    let tree = a.get_tree("tree");
    let node = tree.create(None).unwrap();
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    step(&a, |_| {
        tree.get_meta(node)
            .unwrap()
            .insert("title", "mine")
            .unwrap()
    });
    assert_eq!(undo.undo_count(), 2);
    remote(&a, &b, |b| {
        b.get_tree("tree")
            .get_meta(node)
            .unwrap()
            .insert("title", "theirs")
            .unwrap()
    });
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert!(tree.is_node_deleted(&node).unwrap());
}

#[test]
fn movable_list_steps_die_with_their_element() {
    // What A does to the second element, and what B does after it.
    type Edit = fn(&LoroDoc);
    let cases: [(&str, Edit, Edit, bool); 6] = [
        (
            "move, then deleted",
            |a| a.get_movable_list("l").mov(1, 0).unwrap(),
            |b| b.get_movable_list("l").delete(0, 1).unwrap(),
            true,
        ),
        (
            "move, then moved again",
            |a| a.get_movable_list("l").mov(1, 0).unwrap(),
            |b| b.get_movable_list("l").mov(0, 2).unwrap(),
            true,
        ),
        (
            "set, then set again",
            |a| a.get_movable_list("l").set(1, "mine").unwrap(),
            |b| b.get_movable_list("l").set(1, "theirs").unwrap(),
            true,
        ),
        (
            "set, then deleted",
            |a| a.get_movable_list("l").set(1, "mine").unwrap(),
            |b| b.get_movable_list("l").delete(1, 1).unwrap(),
            true,
        ),
        (
            "insert, then deleted",
            |a| a.get_movable_list("l").insert(1, "mine").unwrap(),
            |b| b.get_movable_list("l").delete(1, 1).unwrap(),
            true,
        ),
        (
            "set, then moved: the value is still mine",
            |a| a.get_movable_list("l").set(1, "mine").unwrap(),
            |b| b.get_movable_list("l").mov(1, 0).unwrap(),
            false,
        ),
    ];
    for (name, mine, theirs, dies) in cases {
        let (a, mut undo, b) = pair(|a| {
            let list = a.get_movable_list("l");
            for (i, v) in ["a", "b", "c"].into_iter().enumerate() {
                list.insert(i, v).unwrap();
            }
        });
        step(&a, mine);
        assert_eq!(undo.undo_count(), 2, "{name}");
        remote(&a, &b, theirs);
        let before = value(&a);
        assert_eq!(undo.undo_count(), if dies { 1 } else { 2 }, "{name}");
        // Whatever is on top has an effect.
        assert!(undo.undo().unwrap(), "{name}");
        assert_ne!(value(&a), before, "{name}");
    }
}

#[test]
fn a_counter_step_only_dies_with_its_container() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| {
        a.get_map("m")
            .insert_container("c", loro::LoroCounter::new())
            .unwrap();
    });
    let counter = |doc: &LoroDoc| {
        doc.get_map("m")
            .get("c")
            .unwrap()
            .into_container()
            .unwrap()
            .into_counter()
            .unwrap()
    };
    step(&a, |a| counter(a).increment(3.0).unwrap());
    remote(&a, &b, |b| counter(b).increment(10.0).unwrap());
    assert_eq!(
        undo.undo_count(),
        3,
        "another peer's increment takes nothing"
    );
    // The collaborator removes the counter: the increment has nothing to
    // revert, and neither has the step that put the counter under the key.
    remote(&a, &b, |b| b.get_map("m").delete("c").unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
}

#[test]
fn a_step_inside_a_container_another_peer_removed_is_dropped() {
    let a = peer(1);
    let mut undo = manager(&a);
    let child: LoroText = a
        .get_map("m")
        .insert_container("child", LoroText::new())
        .unwrap();
    child.insert(0, "base").unwrap();
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    step(&a, |_| child.insert(4, "!").unwrap());
    assert_eq!(undo.undo_count(), 2);

    // The collaborator replaces the key: the text is not in the document.
    remote(&a, &b, |b| b.get_map("m").insert("child", "gone").unwrap());
    assert_eq!(value(&a), json!({"m": {"child": "gone"}}));
    // Both steps wrote the removed text or the key the collaborator won.
    assert_eq!(undo.undo_count(), 0);
    assert!(!undo.can_undo());
    assert!(!undo.undo().unwrap());
    assert_eq!(value(&a), json!({"m": {"child": "gone"}}));
}

#[test]
fn a_grouped_step_is_dropped_only_when_all_of_it_is_dead() {
    for kill_all in [false, true] {
        let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
        undo.group_start().unwrap();
        step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
        step(&a, |a| a.get_map("m").insert("k", 1).unwrap());
        undo.group_end();
        assert_eq!(undo.undo_count(), 2);

        remote(&a, &b, |b| b.get_text("t").delete(4, 1).unwrap());
        assert_eq!(undo.undo_count(), 2, "the map key is still mine");
        if kill_all {
            remote(&a, &b, |b| b.get_map("m").insert("k", 2).unwrap());
            assert_eq!(undo.undo_count(), 1);
            assert!(undo.undo().unwrap());
            assert_eq!(value(&a), json!({"t": "", "m": {"k": 2}}));
        } else {
            assert!(undo.undo().unwrap());
            assert_eq!(value(&a), json!({"t": "base", "m": {}}));
            assert_eq!(undo.undo_count(), 1);
        }
    }
}

#[test]
fn redo_steps_are_dropped_too() {
    // Redoing a deletion deletes the text the undo put back. The collaborator
    // deletes that text: nothing is left to redo.
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "hello").unwrap());
    step(&a, |a| a.get_text("t").delete(1, 3).unwrap());
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "hello");
    assert_eq!(undo.redo_count(), 1);
    remote(&a, &b, |b| b.get_text("t").delete(1, 2).unwrap());
    assert_eq!(undo.redo_count(), 1, "one character of it is left");
    remote(&a, &b, |b| b.get_text("t").delete(1, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "ho");
    assert_eq!(undo.redo_count(), 0);
    assert!(!undo.can_redo());
    assert!(!undo.redo().unwrap());
    assert_eq!(undo.undo_count(), 1, "the undo stack is not affected");

    // Redoing a map write that another peer overwrote after the undo.
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("k", 0).unwrap());
    step(&a, |a| a.get_map("m").insert("k", 1).unwrap());
    assert!(undo.undo().unwrap());
    assert!(undo.can_redo());
    remote(&a, &b, |b| b.get_map("m").insert("k", 2).unwrap());
    assert!(!undo.can_redo());
    assert_eq!(value(&a), json!({"m": {"k": 2}}));
    // The step under it wrote the same key: it is dead as well.
    assert!(!undo.can_undo());
}

/// A dead step under a live one stays until it is the top: only the top
/// step's rebased changes are at hand. It is dropped when the step above it
/// is undone, so that call is still followed by one that has an effect.
#[test]
fn a_dead_step_below_the_top_is_dropped_when_it_becomes_the_top() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    step(&a, |a| a.get_text("t").insert(5, "Y").unwrap());
    assert_eq!(undo.undo_count(), 3);
    remote(&a, &b, |b| b.get_text("t").delete(0, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "baseY");
    assert_eq!(undo.undo_count(), 3);

    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    // The step that inserted `X` went with it.
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");

    // Redo brings back what was undone, not the dropped step.
    assert!(undo.redo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "baseY");
    assert!(!undo.can_redo());
}

/// An import whose ops all lose changes nothing visible and drops nothing.
/// The losing write shows when the step above it is undone, and the steps
/// below, which it outranks, are dropped right then.
#[test]
fn a_step_that_an_undo_leaves_with_no_effect_is_dropped_after_it() {
    let a = peer(1);
    let mut undo = manager(&a);
    step(&a, |a| a.get_map("m").insert("k", "a1").unwrap());
    let b = peer(2);
    sync(&a, &b);
    // B writes concurrently with A's later writes: it outranks the second
    // and loses to the third.
    b.get_map("m").insert("k", "b").unwrap();
    b.commit();
    step(&a, |a| a.get_map("m").insert("k", "a2").unwrap());
    step(&a, |a| a.get_map("m").insert("k", "a3").unwrap());
    sync(&b, &a);
    assert_eq!(value(&a), json!({"m": {"k": "a3"}}));
    assert_eq!(undo.undo_count(), 3);

    assert!(undo.undo().unwrap());
    // Without A's third write, B's decides the key.
    assert_eq!(value(&a), json!({"m": {"k": "b"}}));
    // A's earlier writes lost to B's: nothing left to undo.
    assert!(!undo.can_undo());
    assert_eq!(undo.redo_count(), 1);
    assert!(undo.redo().unwrap());
    assert_eq!(value(&a), json!({"m": {"k": "a3"}}));
}

#[test]
fn dropped_steps_fire_no_on_pop() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    let pops = Arc::new(AtomicUsize::new(0));
    let pushes = Arc::new(AtomicUsize::new(0));
    let (pops2, pushes2) = (pops.clone(), pushes.clone());
    undo.set_on_pop(Some(Box::new(move |_, _, _| {
        pops2.fetch_add(1, Ordering::SeqCst);
    })));
    undo.set_on_push(Some(Box::new(move |_, _, _| {
        pushes2.fetch_add(1, Ordering::SeqCst);
        Default::default()
    })));
    step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
    assert_eq!(pushes.load(Ordering::SeqCst), 1);

    remote(&a, &b, |b| b.get_text("t").delete(4, 1).unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert_eq!(
        pops.load(Ordering::SeqCst),
        0,
        "nothing was popped by the user"
    );
    assert_eq!(pushes.load(Ordering::SeqCst), 1);

    assert!(undo.undo().unwrap());
    assert_eq!(pops.load(Ordering::SeqCst), 1);
    // The undo pushed its redo step.
    assert_eq!(pushes.load(Ordering::SeqCst), 2);
}

/// An edit the manager does not record (an excluded origin, or made while
/// paused) is a remote change for its stacks.
#[test]
fn unrecorded_local_edits_drop_steps_like_remote_ones() {
    let (a, mut undo, _b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    undo.add_exclude_origin_prefix("sys:");
    step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
    assert_eq!(undo.undo_count(), 2);
    a.get_text("t").delete(4, 1).unwrap();
    a.commit_with(loro::CommitOptions::new().origin("sys:cleanup"));
    assert_eq!(undo.undo_count(), 1);

    step(&a, |a| a.get_text("t").insert(0, "Y").unwrap());
    undo.pause();
    step(&a, |a| a.get_text("t").delete(0, 1).unwrap());
    assert_eq!(undo.undo_count(), 1);
    undo.resume();
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
}

/// While the document is detached nothing reaches the state, and so nothing
/// reaches the stacks: the step is dropped when the manager catches up
/// (`resume`, or the next undo/redo).
#[test]
fn steps_killed_while_paused_and_detached_are_dropped_at_catch_up() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    let old = a.oplog_frontiers();
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    sync(&a, &b);

    undo.pause();
    a.checkout(&old).unwrap();
    b.get_text("t").delete(0, 1).unwrap();
    b.commit();
    sync(&b, &a);
    a.try_checkout_to_latest().unwrap();
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 2, "not caught up yet");

    undo.resume();
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
}

/// The same with `detach()`: the import reaches the state when the document
/// is attached again, with no event the manager composes.
#[test]
fn steps_killed_while_detached_are_dropped_at_catch_up() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    sync(&a, &b);
    b.get_text("t").delete(0, 1).unwrap();
    b.commit();

    undo.pause();
    a.detach();
    sync(&b, &a);
    a.try_checkout_to_latest().unwrap();
    assert_eq!(undo.undo_count(), 2, "not caught up yet");
    undo.resume();
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
}

/// A manager that is paused while the document stays attached still gets
/// import events, and drops on them.
#[test]
fn a_paused_manager_still_drops_on_import() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    undo.pause();
    remote(&a, &b, |b| b.get_text("t").delete(0, 1).unwrap());
    assert_eq!(undo.undo_count(), 1);
    undo.resume();
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
}

#[test]
fn two_managers_drop_each_on_their_own() {
    let a = peer(1);
    let mut first = manager(&a);
    let mut second = manager(&a);
    step(&a, |a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
    let b = peer(2);
    remote(&a, &b, |b| b.get_text("t").delete(4, 1).unwrap());
    assert_eq!(first.undo_count(), 1);
    assert_eq!(second.undo_count(), 1);

    // Each keeps its own stacks from here on. The first manager's undo is a
    // local edit that the second records as a step of its own.
    assert!(first.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!first.can_undo());
    assert_eq!(second.undo_count(), 2);
    assert!(second.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert!(second.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!second.can_undo());
}

/// A step is dropped only when its undo would provably write nothing. Steps
/// that cannot be judged without reading history stay, and `undo` consumes
/// them with `false`, as before (context/undo-history-boundaries.md).
#[test]
fn steps_that_cannot_be_judged_cheaply_are_kept() {
    // Text marks are not recorded (context/undo-log.md, "Not recorded yet").
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").mark(0..4, "bold", true).unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(0, 4).unwrap());
    assert_eq!(undo.undo_count(), 2);
    assert!(!undo.undo().unwrap());
    // The step under it inserted the deleted text. It is judged now.
    assert!(!undo.can_undo());
}

/// Many remote edits next to a live step, deletions included, leave it alone.
#[test]
fn undo_keeps_working_after_many_remote_edits_next_to_a_live_step() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "0123456789").unwrap());
    step(&a, |a| a.get_text("t").insert(5, "MINE").unwrap());
    for i in 0..200 {
        remote(&a, &b, |b| {
            let text = b.get_text("t");
            if i % 3 == 0 {
                text.delete(0, 1).unwrap();
            } else {
                text.insert(text.len_unicode(), "z").unwrap();
                text.insert(0, "a").unwrap();
            }
        });
        assert_eq!(undo.undo_count(), 2);
    }
    assert!(a.get_text("t").to_string().contains("MINE"));
    assert!(undo.undo().unwrap());
    assert!(!a.get_text("t").to_string().contains("MINE"));
}

/// A child map's key, and the collaborator removes the child.
#[test]
fn steps_die_with_a_removed_child_map() {
    let a = peer(1);
    let undo = manager(&a);
    let child: LoroMap = a.get_list("l").insert_container(0, LoroMap::new()).unwrap();
    child.insert("k", 0).unwrap();
    a.commit();
    let b = peer(2);
    sync(&a, &b);
    step(&a, |_| child.insert("k", 1).unwrap());
    assert_eq!(undo.undo_count(), 2);
    remote(&a, &b, |b| b.get_list("l").delete(0, 1).unwrap());
    assert_eq!(value(&a), json!({"l": []}));
    // The child is gone: the write to its key has nothing to revert. The
    // step that created the child would delete it again: nothing either.
    assert_eq!(undo.undo_count(), 0);
}

/// A container that is only hidden can come back with its own id, and a step
/// inside it with it: the step is kept while the container is away
/// (context/mergeable-containers.md, context/dead-container-cache.md). Here
/// a plain text under a mergeable map: the collaborator deletes the map's key
/// (the map is hidden) and ensures the same map again.
#[test]
fn a_step_under_a_hidden_mergeable_map_is_kept() {
    for import_at_once in [false, true] {
        let a = peer(1);
        let text = a
            .get_map("m")
            .ensure_mergeable_map("box")
            .unwrap()
            .insert_container("t", LoroText::new())
            .unwrap();
        text.insert(0, "P").unwrap();
        a.commit();
        let b = peer(2);
        sync(&a, &b);
        let mut undo = manager(&a);
        step(&a, |_| text.insert(1, "X").unwrap());
        assert_eq!(undo.undo_count(), 1);

        sync(&a, &b);
        b.get_map("m").delete("box").unwrap();
        b.commit();
        if !import_at_once {
            sync(&b, &a);
            assert_eq!(value(&a), json!({"m": {}}));
            // Undoing now would write nothing, but the map can come back.
            assert_eq!(undo.undo_count(), 1);
        }
        b.get_map("m").ensure_mergeable_map("box").unwrap();
        b.commit();
        sync(&b, &a);
        assert_eq!(value(&a), json!({"m": {"box": {"t": "PX"}}}));
        assert_eq!(undo.undo_count(), 1);
        assert!(undo.undo().unwrap(), "at once: {import_at_once}");
        assert_eq!(value(&a), json!({"m": {"box": {"t": "P"}}}));
    }
}

/// The same for a text below a tree node and below a movable-list element:
/// another peer deletes the node or element, and a third peer's concurrent
/// move brings it back with everything in it. The step is kept while its
/// text is hidden. (After a movable-list element comes back, undoing a text
/// edit inside it fails with `OutOfBound`, with or without dropping: the
/// revival's event is the text's whole content. Only the tree case is undone
/// here.)
#[test]
fn a_step_under_a_deleted_node_or_element_is_kept_and_works_after_a_revival() {
    for in_tree in [true, false] {
        let a = peer(1);
        let node = a.get_tree("tree").create(None).unwrap();
        let other = a.get_tree("tree").create(None).unwrap();
        a.get_movable_list("ml").insert(0, "first").unwrap();
        let text = if in_tree {
            a.get_tree("tree")
                .get_meta(node)
                .unwrap()
                .insert_container("t", LoroText::new())
                .unwrap()
        } else {
            a.get_movable_list("ml")
                .insert_container(1, LoroText::new())
                .unwrap()
        };
        text.insert(0, "P").unwrap();
        a.commit();
        let (b, c) = (peer(2), peer(3));
        sync(&a, &b);
        sync(&a, &c);
        let mut undo = manager(&a);
        step(&a, |_| text.insert(1, "X").unwrap());
        sync(&a, &b);
        sync(&a, &c);

        // B deletes; C, which has not seen that, moves (with later ops).
        if in_tree {
            b.get_tree("tree").delete(node).unwrap();
        } else {
            b.get_movable_list("ml").delete(1, 1).unwrap();
        }
        b.commit();
        for i in 0..4 {
            c.get_map("bump").insert("k", i).unwrap();
        }
        if in_tree {
            c.get_tree("tree").mov(node, other).unwrap();
        } else {
            c.get_movable_list("ml").mov(1, 0).unwrap();
        }
        c.commit();

        sync(&b, &a);
        assert!(text.is_deleted(), "tree: {in_tree}");
        // The text is hidden, not gone: its step stays.
        assert_eq!(undo.undo_count(), 1, "tree: {in_tree}");
        sync(&c, &a);
        assert!(!text.is_deleted(), "tree: {in_tree}");
        assert_eq!(text.to_string(), "PX");
        assert_eq!(undo.undo_count(), 1, "tree: {in_tree}");
        if in_tree {
            assert!(undo.undo().unwrap());
            assert_eq!(text.to_string(), "P");
        }
    }
}

/// One import that kills many steps drops a bounded number of them
/// (`MAX_JUDGED_STEPS_PER_EVENT`, 16); the following imports go on, and an
/// undo finishes the job before it picks its step.
#[test]
fn one_import_drops_a_bounded_number_of_steps() {
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 1).unwrap());
    for i in 0..50 {
        step(&a, |a| a.get_text("t").insert(i, "x").unwrap());
    }
    assert_eq!(undo.undo_count(), 51);
    remote(&a, &b, |b| b.get_text("t").delete(0, 50).unwrap());
    assert_eq!(undo.undo_count(), 51 - 16);
    // Until the rest is judged, `can_undo` does not know they are dead.
    assert!(undo.can_undo());

    // An import that has nothing to do with them goes on.
    remote(&a, &b, |b| b.get_map("other").insert("k", 1).unwrap());
    assert_eq!(undo.undo_count(), 51 - 32);

    // The undo drops the rest and performs the step that has an effect.
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a)["m"], json!({}));
    assert!(!undo.can_undo());
    assert_eq!(undo.redo_count(), 1);
}

/// Deletions of other elements of the list do not use up the judging of a
/// movable-list step: the watch looks at the step's own elements.
#[test]
fn many_unrelated_deletes_do_not_hide_the_death_of_a_movable_list_step() {
    let (a, mut undo, b) = pair(|a| {
        let list = a.get_movable_list("l");
        for i in 0..100 {
            list.insert(i, i as i64).unwrap();
        }
    });
    step(&a, |a| a.get_movable_list("l").mov(0, 99).unwrap());
    assert_eq!(undo.undo_count(), 2);
    for _ in 0..70 {
        remote(&a, &b, |b| b.get_movable_list("l").delete(0, 1).unwrap());
    }
    assert_eq!(undo.undo_count(), 2);
    // The moved element, now the last one.
    remote(&a, &b, |b| {
        let list = b.get_movable_list("l");
        list.delete(list.len() - 1, 1).unwrap();
    });
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert!(!undo.can_undo());
}

/// Nothing is dropped while the document is detached: its state is behind,
/// so it cannot tell a container that is gone from one that was created
/// after its version. A paused local edit in detached editing leaves the
/// step where it is; `undo` consumes it with `false`, as before.
#[test]
fn nothing_is_dropped_while_the_document_is_detached() {
    let a = peer(1);
    a.set_detached_editing(true);
    a.get_text("t").insert(0, "base").unwrap();
    a.commit();
    let old = a.oplog_frontiers();
    a.get_text("t").insert(4, "!").unwrap();
    a.commit();
    a.checkout(&old).unwrap();
    assert!(a.is_detached());

    let mut undo = manager(&a);
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    assert_eq!(undo.undo_count(), 1);
    undo.pause();
    step(&a, |a| a.get_text("t").delete(0, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 1);
    undo.resume();
    assert_eq!(undo.undo_count(), 1);
    assert!(!undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert!(!undo.can_undo());
}

/// What a budget left is only picked up by a remote change that reaches the
/// manager as an event. An import that changes nothing visible emits none:
/// the stack stays as it is until the next visible change or the next
/// undo/redo, which drops the rest before it picks its step.
#[test]
fn an_import_with_no_visible_change_does_not_continue_dropping() {
    for all_dead in [false, true] {
        let a = peer(1);
        // History before the manager: a key this peer wrote with a high
        // lamport, so that the third peer's write to it loses.
        a.get_text("pad").insert(0, "0123456789").unwrap();
        a.get_map("m2").insert("k", "a").unwrap();
        a.commit();
        let c = peer(3);
        c.get_map("m2").insert("k", "c").unwrap();
        c.commit();
        let invisible = c.export(ExportMode::all_updates()).unwrap();

        let mut undo = manager(&a);
        if !all_dead {
            step(&a, |a| a.get_map("m").insert("base", 1).unwrap());
        }
        let live = usize::from(!all_dead);
        for i in 0..50 {
            step(&a, |a| a.get_text("t").insert(i, "x").unwrap());
        }
        let b = peer(2);
        remote(&a, &b, |b| b.get_text("t").delete(0, 50).unwrap());
        assert_eq!(undo.undo_count(), live + 50 - 16);

        let before = value(&a);
        a.import(&invisible).unwrap();
        assert_eq!(value(&a), before, "the import changed nothing visible");
        assert_eq!(undo.undo_count(), live + 50 - 16, "and dropped nothing");
        assert!(undo.can_undo());

        // The undo drops the 34 dead steps first.
        assert_eq!(undo.undo().unwrap(), !all_dead, "all dead: {all_dead}");
        assert_eq!(undo.undo_count(), 0);
        assert!(!undo.can_undo());
        if all_dead {
            // Nothing with an effect was left: the call changed nothing.
            assert_eq!(value(&a), before);
            assert!(!undo.can_redo());
        } else {
            assert_eq!(value(&a)["m"], json!({}));
        }
    }
}
