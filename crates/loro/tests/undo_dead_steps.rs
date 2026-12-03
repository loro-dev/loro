//! Each `undo()`/`redo()` call skips the steps that would change nothing and
//! performs the first step that has an effect
//! (context/undo-history-boundaries.md, "Dead steps are skipped"). Nothing
//! happens to a dead step before a call meets it: `can_undo`/`undo_count`
//! report what is on the stack.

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
fn text_insert_deleted_remotely_is_skipped() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(4, "XYZ").unwrap());
    assert_eq!(undo.undo_count(), 2);

    remote(&a, &b, |b| b.get_text("t").delete(4, 3).unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    // Nothing happens to the dead step when the change arrives.
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.can_undo());

    // One call skips it and undoes the step before it.
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
    assert!(undo.redo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    // The skipped step is not on the redo stack.
    assert!(!undo.can_redo());
}

#[test]
fn a_partially_dead_text_step_undoes_what_is_left() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(2, "XYZ").unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(3, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "baXZse");
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 1);
}

#[test]
fn a_step_that_puts_text_back_is_never_skipped() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "hello world").unwrap());
    step(&a, |a| a.get_text("t").delete(0, 6).unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(0, 5).unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "hello ");
    assert_eq!(undo.undo_count(), 1);
}

#[test]
fn list_insert_deleted_remotely_is_skipped() {
    let (a, mut undo, b) = pair(|a| a.get_list("l").insert(0, "base").unwrap());
    step(&a, |a| {
        a.get_list("l").insert(1, 1).unwrap();
        a.get_list("l").insert(2, 2).unwrap();
    });
    remote(&a, &b, |b| b.get_list("l").delete(1, 2).unwrap());
    assert_eq!(value(&a), json!({"l": ["base"]}));
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a), json!({"l": []}));
    assert!(!undo.can_undo());
}

#[test]
fn a_step_whose_map_keys_another_peer_won_is_skipped() {
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 0).unwrap());
    step(&a, |a| {
        a.get_map("m").insert("x", 1).unwrap();
        a.get_map("m").insert("y", 1).unwrap();
    });
    remote(&a, &b, |b| b.get_map("m").insert("x", 2).unwrap());
    remote(&a, &b, |b| b.get_map("m").delete("y").unwrap());
    assert_eq!(undo.undo_count(), 2);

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
fn a_tree_move_is_skipped_when_another_peer_moved_or_deleted_the_node() {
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

        remote(&a, &b, |b| {
            let tree = b.get_tree("tree");
            if delete {
                tree.delete(node).unwrap();
            } else {
                tree.mov(node, None).unwrap();
            }
        });
        assert_eq!(undo.undo_count(), 2, "delete: {delete}");

        // Undoing the move would change nothing: the node is where the
        // collaborator put it. The call undoes the step before it, which
        // created the three nodes; the collaborator decides `node` now, so
        // the other two go.
        assert!(undo.undo().unwrap());
        assert!(tree.is_node_deleted(&root).unwrap());
        assert!(tree.is_node_deleted(&other).unwrap());
        assert_eq!(tree.is_node_deleted(&node).unwrap(), delete);
        assert!(!undo.can_undo());
    }
}

#[test]
fn a_tree_step_with_one_node_left_is_performed() {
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
    assert!(undo.undo().unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert_eq!(tree.parent(y), Some(TreeParentId::Root));
    assert!(tree.is_node_deleted(&x).unwrap());
}

#[test]
fn tree_metadata_won_by_another_peer_is_skipped() {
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
    remote(&a, &b, |b| {
        b.get_tree("tree")
            .get_meta(node)
            .unwrap()
            .insert("title", "theirs")
            .unwrap()
    });
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert!(tree.is_node_deleted(&node).unwrap());
    assert!(!undo.can_undo());
}

#[test]
fn movable_list_steps_are_skipped_when_their_element_is_no_longer_theirs() {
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
    for (name, mine, theirs, dead) in cases {
        let (a, mut undo, b) = pair(|a| {
            let list = a.get_movable_list("l");
            for (i, v) in ["a", "b", "c"].into_iter().enumerate() {
                list.insert(i, v).unwrap();
            }
        });
        step(&a, mine);
        remote(&a, &b, theirs);
        assert_eq!(undo.undo_count(), 2, "{name}");
        let before = value(&a);
        // Whatever the call performs has an effect.
        assert!(undo.undo().unwrap(), "{name}");
        assert_ne!(value(&a), before, "{name}");
        // A dead step went with the one that was performed.
        assert_eq!(undo.undo_count(), if dead { 0 } else { 1 }, "{name}");
    }
}

#[test]
fn a_counter_step_is_only_skipped_when_its_container_is_gone() {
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
    assert!(
        undo.undo().unwrap(),
        "another peer's increment takes nothing"
    );
    assert_eq!(counter(&a).get_value(), 10.0);
    assert!(undo.redo().unwrap());

    // The collaborator removes the counter: the increment has nothing to
    // revert, and neither has the step that put the counter under the key.
    remote(&a, &b, |b| b.get_map("m").delete("c").unwrap());
    assert_eq!(undo.undo_count(), 3);
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
}

/// `can_undo` reports whether any step remains, which may all be dead: the
/// call then skips them all and returns `false`.
#[test]
fn undo_returns_false_when_only_dead_steps_were_left() {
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

    // The collaborator replaces the key: the text is not in the document,
    // and the key is theirs.
    remote(&a, &b, |b| b.get_map("m").insert("child", "gone").unwrap());
    assert_eq!(value(&a), json!({"m": {"child": "gone"}}));
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.can_undo());

    assert!(!undo.undo().unwrap());
    assert_eq!(value(&a), json!({"m": {"child": "gone"}}));
    assert_eq!(undo.undo_count(), 0);
    assert!(!undo.can_undo());
    assert!(!undo.can_redo());
}

#[test]
fn a_grouped_step_is_skipped_only_when_all_of_it_is_dead() {
    for kill_all in [false, true] {
        let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
        undo.group_start().unwrap();
        step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
        step(&a, |a| a.get_map("m").insert("k", 1).unwrap());
        undo.group_end();
        assert_eq!(undo.undo_count(), 2);

        remote(&a, &b, |b| b.get_text("t").delete(4, 1).unwrap());
        if kill_all {
            remote(&a, &b, |b| b.get_map("m").insert("k", 2).unwrap());
            assert!(undo.undo().unwrap());
            assert_eq!(value(&a), json!({"t": "", "m": {"k": 2}}));
            assert_eq!(undo.undo_count(), 0);
        } else {
            // The map key is still mine.
            assert!(undo.undo().unwrap());
            assert_eq!(value(&a), json!({"t": "base", "m": {}}));
            assert_eq!(undo.undo_count(), 1);
        }
    }
}

#[test]
fn redo_steps_are_skipped_too() {
    // Redoing a deletion deletes the text the undo put back. The collaborator
    // deletes that text: nothing is left to redo.
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "hello").unwrap());
    step(&a, |a| a.get_text("t").delete(1, 3).unwrap());
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "hello");
    remote(&a, &b, |b| b.get_text("t").delete(1, 3).unwrap());
    assert_eq!(a.get_text("t").to_string(), "ho");
    assert_eq!(undo.redo_count(), 1);
    assert!(undo.can_redo());
    assert!(!undo.redo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "ho");
    assert!(!undo.can_redo());
    assert_eq!(undo.undo_count(), 1, "the undo stack is not affected");

    // Redoing a map write that another peer overwrote after the undo.
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("k", 0).unwrap());
    step(&a, |a| a.get_map("m").insert("k", 1).unwrap());
    assert!(undo.undo().unwrap());
    remote(&a, &b, |b| b.get_map("m").insert("k", 2).unwrap());
    assert!(undo.can_redo());
    assert!(!undo.redo().unwrap());
    assert!(!undo.can_redo());
    assert_eq!(value(&a), json!({"m": {"k": 2}}));
    // The step under it wrote the same key: it is dead as well.
    assert!(!undo.undo().unwrap());
    assert!(!undo.can_undo());
}

#[test]
fn a_dead_step_below_the_top_is_skipped_when_a_call_meets_it() {
    let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    step(&a, |a| a.get_text("t").insert(5, "Y").unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(0, 1).unwrap());
    assert_eq!(a.get_text("t").to_string(), "baseY");

    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    assert_eq!(undo.undo_count(), 2);
    // The step that inserted `X` is skipped.
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert_eq!(undo.undo_count(), 0);

    // Redo brings back what was undone, not the skipped step.
    assert!(undo.redo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "baseY");
    assert!(!undo.can_redo());
}

/// An import whose ops all lose changes nothing visible. The losing write
/// shows when the step above it is undone, and the steps below, which it
/// outranks, are dead from then on.
#[test]
fn steps_that_an_undo_leaves_with_no_effect_are_skipped() {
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

    assert!(undo.undo().unwrap());
    // Without A's third write, B's decides the key.
    assert_eq!(value(&a), json!({"m": {"k": "b"}}));
    // A's earlier writes lost to B's: the next call finds nothing to undo.
    assert_eq!(undo.undo_count(), 2);
    assert!(!undo.undo().unwrap());
    assert_eq!(value(&a), json!({"m": {"k": "b"}}));
    assert!(!undo.can_undo());
    assert!(undo.redo().unwrap());
    assert_eq!(value(&a), json!({"m": {"k": "a3"}}));
}

#[test]
fn skipped_steps_fire_no_on_pop() {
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
    assert_eq!(pops.load(Ordering::SeqCst), 0);

    // The call skips the dead step and performs the one before it: one pop,
    // for the step that was performed, and one push for its redo step.
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert_eq!(pops.load(Ordering::SeqCst), 1);
    assert_eq!(pushes.load(Ordering::SeqCst), 2);
}

/// An edit the manager does not record (an excluded origin, or made while
/// paused) is a remote change for its stacks.
#[test]
fn unrecorded_local_edits_leave_steps_dead_like_remote_ones() {
    let (a, mut undo, _b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
    undo.add_exclude_origin_prefix("sys:");
    step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
    a.get_text("t").delete(4, 1).unwrap();
    a.commit_with(loro::CommitOptions::new().origin("sys:cleanup"));
    step(&a, |a| a.get_text("t").insert(0, "Y").unwrap());
    undo.pause();
    step(&a, |a| a.get_text("t").delete(0, 1).unwrap());
    undo.resume();
    assert_eq!(undo.undo_count(), 3);
    // Both later steps are dead: the call undoes the first one.
    assert!(undo.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!undo.can_undo());
}

/// Changes that arrived while the manager was paused and the document
/// detached are caught up with before a step is judged.
#[test]
fn steps_killed_while_paused_and_detached_are_skipped() {
    for detach in [false, true] {
        let (a, mut undo, b) = pair(|a| a.get_text("t").insert(0, "base").unwrap());
        let old = a.oplog_frontiers();
        step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
        sync(&a, &b);
        b.get_text("t").delete(0, 1).unwrap();
        b.commit();

        undo.pause();
        if detach {
            a.detach();
        } else {
            a.checkout(&old).unwrap();
        }
        sync(&b, &a);
        a.try_checkout_to_latest().unwrap();
        undo.resume();
        assert_eq!(a.get_text("t").to_string(), "base");
        assert_eq!(undo.undo_count(), 2);
        assert!(undo.undo().unwrap(), "detach: {detach}");
        assert_eq!(a.get_text("t").to_string(), "");
        assert!(!undo.can_undo());
    }
}

#[test]
fn two_managers_skip_each_on_their_own() {
    let a = peer(1);
    let mut first = manager(&a);
    let mut second = manager(&a);
    step(&a, |a| a.get_text("t").insert(0, "base").unwrap());
    step(&a, |a| a.get_text("t").insert(4, "X").unwrap());
    let b = peer(2);
    remote(&a, &b, |b| b.get_text("t").delete(4, 1).unwrap());

    // The first manager's undo is a local edit that the second records as a
    // step of its own.
    assert!(first.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!first.can_undo());
    assert_eq!(second.undo_count(), 3);
    assert!(second.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "base");
    // The second manager's own step for `X` is dead too.
    assert!(second.undo().unwrap());
    assert_eq!(a.get_text("t").to_string(), "");
    assert!(!second.can_undo());
}

/// A step is skipped only when its undo would provably write nothing. A step
/// that cannot be judged without reading history is performed as before,
/// alone, and the call returns `false` when it wrote nothing
/// (context/undo-history-boundaries.md, loro-dev/loro#1183).
#[test]
fn steps_that_cannot_be_judged_are_never_skipped() {
    // Text marks are not recorded (context/undo-log.md, "Not recorded yet").
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 1).unwrap());
    step(&a, |a| a.get_text("t").insert(0, "text").unwrap());
    step(&a, |a| a.get_text("t").mark(0..4, "bold", true).unwrap());
    remote(&a, &b, |b| b.get_text("t").delete(0, 4).unwrap());
    assert_eq!(undo.undo_count(), 3);

    // The mark's step is performed, and writes nothing.
    assert!(!undo.undo().unwrap());
    assert_eq!(undo.undo_count(), 2);
    assert_eq!(value(&a)["m"], json!({"base": 1}));
    // The step under it inserted the deleted text: skipped.
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a)["m"], json!({}));
    assert!(!undo.can_undo());
}

/// Many remote edits next to a live step, deletions included, leave it alone.
#[test]
fn a_live_step_survives_many_remote_edits_next_to_it() {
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
    }
    assert!(a.get_text("t").to_string().contains("MINE"));
    assert!(undo.undo().unwrap());
    assert!(!a.get_text("t").to_string().contains("MINE"));
    assert_eq!(undo.undo_count(), 1);
}

/// One call skips however many dead steps are on top.
#[test]
fn one_undo_skips_all_the_dead_steps_on_top() {
    let (a, mut undo, b) = pair(|a| a.get_map("m").insert("base", 1).unwrap());
    for i in 0..50 {
        step(&a, |a| a.get_text("t").insert(i, "x").unwrap());
    }
    remote(&a, &b, |b| b.get_text("t").delete(0, 50).unwrap());
    assert_eq!(undo.undo_count(), 51);
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a)["m"], json!({}));
    assert!(!undo.can_undo());
    assert_eq!(undo.redo_count(), 1);
}

/// A container that is only hidden can come back with its own id, and a step
/// inside it with it: the step is kept while the container is away
/// (context/mergeable-containers.md, context/dead-container-cache.md). Here
/// a plain text under a mergeable map: the collaborator deletes the map's key
/// (the map is hidden) and ensures the same map again.
#[test]
fn a_step_under_a_hidden_mergeable_map_still_works_when_the_map_is_back() {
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
            // Undoing now would write nothing, but the map can come back:
            // such a step is never skipped.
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

/// While its container is hidden, such a step is not skipped either: undoing
/// it writes nothing, so the call performs it alone and returns `false`. It
/// does not go on to the step before it.
#[test]
fn a_step_in_a_hidden_container_is_performed_not_skipped() {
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
    step(&a, |a| a.get_map("other").insert("base", 1).unwrap());
    step(&a, |_| text.insert(1, "X").unwrap());
    remote(&a, &b, |b| b.get_map("m").delete("box").unwrap());
    assert_eq!(undo.undo_count(), 2);

    assert!(!undo.undo().unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert_eq!(value(&a)["other"], json!({"base": 1}));
    assert!(undo.undo().unwrap());
    assert_eq!(value(&a)["other"], json!({}));
}

/// Nothing is skipped while the document is detached: its state is behind,
/// so it cannot tell a container that is gone from one that was created
/// after its version. A step that a paused local edit in detached editing
/// left with no effect is performed, and the call returns `false`.
#[test]
fn nothing_is_skipped_while_the_document_is_detached() {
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
    step(&a, |a| a.get_map("m").insert("base", 1).unwrap());
    step(&a, |a| a.get_text("t").insert(0, "X").unwrap());
    undo.pause();
    step(&a, |a| a.get_text("t").delete(0, 1).unwrap());
    undo.resume();
    assert_eq!(undo.undo_count(), 2);
    // Attached, this call would skip the dead step and undo the map write.
    assert!(!undo.undo().unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert_eq!(value(&a)["m"], json!({"base": 1}));
    assert!(undo.undo().unwrap());
}
