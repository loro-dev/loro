//! Reverting to a version where a mergeable child was visible must restore the child's
//! content exactly once.
//!
//! A mergeable child keeps its state at a deterministic cid while the parent marker is
//! gone. Revert and undo apply the child's actual change, which keeps char/element/TreeID
//! identity. `LoroDoc::diff` reports a re-activated child with its full state and marks the
//! batch (`DiffBatch::is_full_state`), so `apply_diff` aligns it with whatever hidden state
//! the target has. Local events keep main's shape (increments), so forwarding them needs a
//! target that shares the hidden state. See `context/mergeable-containers.md`.

mod common;

use common::{deep_json, from_updates, send, strip_empty_roots, sync, EventRecorder};
use loro::{
    event::DiffBatch, ExpandType, Frontiers, LoroDoc, LoroList, LoroMap, LoroMovableList, LoroText,
    LoroTree, StyleConfig, ToJson, TreeParentId, UndoManager,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// Runs `op` on `source` and forwards the local events it emits to `mirror` through
/// `apply_diff`. `mirror` must start in the same state as `source`.
fn forward_events(source: &LoroDoc, mirror: &LoroDoc, op: impl FnOnce(&LoroDoc)) {
    let recorder = EventRecorder::subscribe(source);
    op(source);
    source.commit();
    recorder.drain_to(mirror);
}

/// A new doc with `d`'s visible state and none of its history or hidden state.
fn visible_copy(d: &LoroDoc) -> LoroDoc {
    let copy = common::peer(9);
    copy.apply_diff(d.diff(&Frontiers::default(), &d.state_frontiers()).unwrap())
        .unwrap();
    copy.commit();
    copy
}

fn apply_to_absent(diff: DiffBatch) -> LoroDoc {
    let absent = LoroDoc::new();
    absent.get_map("m");
    absent.apply_diff(diff).unwrap();
    absent.commit();
    absent
}

fn doc() -> LoroDoc {
    let d = common::peer(1);
    d.config_default_text_style(Some(StyleConfig {
        expand: ExpandType::After,
    }));
    d
}

fn fork_peer(d: &LoroDoc, id: u64) -> LoroDoc {
    let f = d.fork();
    f.set_peer_id(id).unwrap();
    f
}

fn m_text(d: &LoroDoc, key: &str) -> LoroText {
    d.get_map("m").ensure_mergeable_text(key).unwrap()
}

fn m_list(d: &LoroDoc, key: &str) -> LoroList {
    d.get_map("m").ensure_mergeable_list(key).unwrap()
}

fn m_mlist(d: &LoroDoc, key: &str) -> LoroMovableList {
    d.get_map("m").ensure_mergeable_movable_list(key).unwrap()
}

fn m_map(d: &LoroDoc, key: &str) -> LoroMap {
    d.get_map("m").ensure_mergeable_map(key).unwrap()
}

fn m_tree(d: &LoroDoc, key: &str) -> LoroTree {
    d.get_map("m").ensure_mergeable_tree(key).unwrap()
}

#[cfg(feature = "counter")]
fn m_counter(d: &LoroDoc, key: &str) -> loro::LoroCounter {
    d.get_map("m").ensure_mergeable_counter(key).unwrap()
}

/// Deep JSON with tree node ids and empty roots stripped: reviving a deleted regular tree
/// node through `apply_diff` creates a fresh node id, which is unrelated to this bug.
fn json(d: &LoroDoc) -> Value {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(o) => {
                if o.contains_key("fractional_index") {
                    o.remove("id");
                    o.remove("parent");
                }
                o.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    let mut v = deep_json(d);
    strip(&mut v);
    strip_empty_roots(v)
}

fn assert_replays_to(d: &LoroDoc, expected: &Value, what: &str) {
    assert_eq!(&json(d), expected, "{what}: wrong state");
    let replay = from_updates(d);
    assert_eq!(
        json(&replay),
        strip_empty_roots(expected.clone()),
        "{what}: ops replay to a different state"
    );
}

/// Runs `setup`, records version `a`, runs `mutate`, then checks that every way of
/// going back to `a` (revert_to, diff + apply_diff, undo, checkout) yields `a`'s state.
///
/// With `reuses_children`, the reverted subtree hangs off a mergeable root, so revert must
/// reuse the hidden containers: reverting to `a` a second time emits no ops. (Regular
/// containers revived by `apply_diff` get fresh ids, so a second revert rewrites them.)
fn check(setup: impl Fn(&LoroDoc), mutate: impl Fn(&LoroDoc), reuses_children: bool) {
    let d = doc();
    setup(&d);
    d.commit();
    let a = d.state_frontiers();
    let expected_a = json(&d);
    mutate(&d);
    d.commit();
    let b = d.state_frontiers();
    let expected_b = json(&d);
    assert_ne!(expected_a, expected_b, "mutation must change the state");

    // revert_to
    let r = d.fork();
    r.revert_to(&a).unwrap();
    r.commit();
    assert_replays_to(&r, &expected_a, "revert_to");
    let len = r.len_ops();
    r.revert_to(&a).unwrap();
    r.commit();
    if reuses_children {
        assert_eq!(r.len_ops(), len, "second revert_to must not emit ops");
    }
    assert_replays_to(&r, &expected_a, "revert_to twice");
    r.revert_to(&b).unwrap();
    r.commit();
    assert_replays_to(&r, &expected_b, "revert_to back to b");

    // Local events of a revert, forwarded to a doc that shares the hidden state.
    let source = d.fork();
    let mirror = d.fork();
    forward_events(&source, &mirror, |s| s.revert_to(&a).unwrap());
    assert_eq!(json(&source), expected_a, "event forwarding: source");
    assert_eq!(json(&mirror), expected_a, "event forwarding: mirror");

    // Public (full-state) diff applied to a doc that only has the visible state,
    // both with full_state=true and with full_state=false (incremental).
    for (full_state, label) in [
        (true, "diff to visible-only doc"),
        (false, "incremental diff to visible-only doc"),
    ] {
        let visible_only = visible_copy(&d);
        let mut diff = d.diff(&b, &a).unwrap();
        if !full_state {
            diff.set_full_state(false);
        }
        visible_only.apply_diff(diff).unwrap();
        visible_only.commit();
        assert_eq!(json(&visible_only), expected_a, "{label}");
    }

    // diff + apply_diff
    let r = d.fork();
    let diff = r.diff(&b, &a).unwrap();
    r.apply_diff(diff).unwrap();
    r.commit();
    assert_replays_to(&r, &expected_a, "diff + apply_diff");

    // checkout
    let r = d.fork();
    r.checkout(&a).unwrap();
    assert_eq!(json(&r), expected_a, "checkout a");
    r.checkout(&b).unwrap();
    assert_eq!(json(&r), expected_b, "checkout b");
    r.try_checkout_to_latest().unwrap();
    assert_eq!(json(&r), expected_b, "checkout latest");

    // undo / redo
    let u = doc();
    setup(&u);
    u.commit();
    let mut undo = UndoManager::new(&u);
    mutate(&u);
    u.commit();
    assert_eq!(json(&u), expected_b);
    assert!(undo.undo().unwrap());
    u.commit();
    assert_replays_to(&u, &expected_a, "undo");
    assert!(undo.redo().unwrap());
    u.commit();
    assert_replays_to(&u, &expected_b, "redo");
    assert!(undo.undo().unwrap());
    u.commit();
    assert_replays_to(&u, &expected_a, "undo after redo");
}

fn delete_s(d: &LoroDoc) {
    d.get_map("m").delete("s").unwrap();
}

#[test]
fn mergeable_text_revert_after_delete() {
    check(
        |d| m_text(d, "s").insert(0, "hello").unwrap(),
        delete_s,
        true,
    );
}

#[test]
fn mergeable_text_with_styles_revert_after_delete() {
    check(
        |d| {
            let t = m_text(d, "s");
            t.insert(0, "hello world").unwrap();
            t.mark(0..5, "bold", true).unwrap();
        },
        delete_s,
        true,
    );
}

#[test]
#[cfg(feature = "counter")]
fn mergeable_counter_revert_after_delete() {
    check(
        |d| m_counter(d, "s").increment(7.0).unwrap(),
        delete_s,
        true,
    );
}

#[test]
fn mergeable_list_revert_after_delete() {
    check(|d| m_list(d, "s").push("keep").unwrap(), delete_s, true);
}

#[test]
fn mergeable_movable_list_revert_after_delete() {
    check(
        |d| {
            let l = m_mlist(d, "s");
            l.push("keep").unwrap();
            l.push("second").unwrap();
            l.mov(1, 0).unwrap();
        },
        delete_s,
        true,
    );
}

#[test]
fn mergeable_map_revert_after_delete() {
    check(
        |d| {
            let m = m_map(d, "s");
            m.insert("k", "v").unwrap();
            m.insert_container("t", LoroText::new())
                .unwrap()
                .insert(0, "inner")
                .unwrap();
            m.insert_container("l", LoroList::new())
                .unwrap()
                .push(1)
                .unwrap();
        },
        delete_s,
        true,
    );
}

#[test]
fn mergeable_tree_revert_after_delete() {
    check(
        |d| {
            let tree = m_tree(d, "s");
            let root = tree.create(TreeParentId::Root).unwrap();
            let child = tree.create(root).unwrap();
            tree.get_meta(root).unwrap().insert("name", "root").unwrap();
            tree.get_meta(child)
                .unwrap()
                .insert_container("t", LoroText::new())
                .unwrap()
                .insert(0, "child text")
                .unwrap();
        },
        delete_s,
        true,
    );
}

#[test]
fn nested_mergeable_revert_after_outer_delete() {
    check(
        |d| {
            let outer = m_map(d, "s");
            outer
                .ensure_mergeable_text("inner")
                .unwrap()
                .insert(0, "hi")
                .unwrap();
            outer
                .ensure_mergeable_map("deeper")
                .unwrap()
                .ensure_mergeable_list("items")
                .unwrap()
                .push("x")
                .unwrap();
        },
        delete_s,
        true,
    );
}

#[test]
fn nested_mergeable_revert_after_inner_delete() {
    check(
        |d| {
            m_map(d, "s")
                .ensure_mergeable_text("inner")
                .unwrap()
                .insert(0, "hi")
                .unwrap();
        },
        |d| m_map(d, "s").delete("inner").unwrap(),
        true,
    );
}

#[test]
fn mergeable_under_list_element_revert_after_delete() {
    check(
        |d| {
            d.get_list("l")
                .insert_container(0, LoroMap::new())
                .unwrap()
                .ensure_mergeable_text("s")
                .unwrap()
                .insert(0, "hello")
                .unwrap();
        },
        |d| d.get_list("l").delete(0, 1).unwrap(),
        false,
    );
}

#[test]
fn mergeable_under_movable_list_element_revert_after_delete() {
    check(
        |d| {
            d.get_movable_list("l")
                .insert_container(0, LoroMap::new())
                .unwrap()
                .ensure_mergeable_counter("s")
                .unwrap()
                .increment(3.0)
                .unwrap();
        },
        |d| d.get_movable_list("l").delete(0, 1).unwrap(),
        false,
    );
}

#[test]
fn mergeable_under_tree_node_revert_after_delete() {
    check(
        |d| {
            let tree = d.get_tree("tree");
            let node = tree.create(TreeParentId::Root).unwrap();
            tree.get_meta(node)
                .unwrap()
                .ensure_mergeable_text("s")
                .unwrap()
                .insert(0, "hello")
                .unwrap();
        },
        |d| {
            let tree = d.get_tree("tree");
            let node = tree.roots()[0];
            tree.delete(node).unwrap();
        },
        false,
    );
}

#[test]
fn mergeable_text_edited_before_delete() {
    check(
        |d| m_text(d, "s").insert(0, "hello").unwrap(),
        |d| {
            let t = m_text(d, "s");
            t.insert(5, " world").unwrap();
            t.delete(0, 1).unwrap();
            delete_s(d);
        },
        // The hidden text differs from the target, so the first revert rewrites it and a
        // second revert re-syncs character identity like any text revert.
        false,
    );
}

#[test]
fn empty_mergeable_text_revert_after_edit_and_delete() {
    check(
        |d| {
            m_text(d, "s");
        },
        |d| {
            m_text(d, "s").insert(0, "hi").unwrap();
            delete_s(d);
        },
        true,
    );
}

#[test]
#[cfg(feature = "counter")]
fn mergeable_kind_change_revert() {
    check(
        |d| m_text(d, "s").insert(0, "hello").unwrap(),
        |d| m_counter(d, "s").increment(3.0).unwrap(),
        true,
    );
}

#[test]
fn mergeable_overwritten_by_value_revert() {
    check(
        |d| m_list(d, "s").push("keep").unwrap(),
        |d| d.get_map("m").insert("s", "plain").unwrap(),
        true,
    );
}

/// The exact reproduction from the loro-js cross-check.
#[test]
fn revert_restores_mergeable_text_once() {
    let d = doc();
    let m = d.get_map("m");
    m.ensure_mergeable_text("s")
        .unwrap()
        .insert(0, "hello")
        .unwrap();
    d.commit();
    let a: Frontiers = d.state_frontiers();
    m.delete("s").unwrap();
    d.commit();
    let before = d.len_ops();
    d.revert_to(&a).unwrap();
    d.commit();
    assert_eq!(d.get_deep_value(), loro::loro_value!({"m": {"s": "hello"}}));
    // Only the parent marker is rewritten; unchanged hidden content is reused as-is.
    assert_eq!(d.len_ops() - before, 1);
}

/// A doc whose mergeable children under `m` were visible with `target` content, then got
/// `diverge` applied and their keys deleted. Returns the doc and the target version.
fn deleted_after_divergence(
    target: impl Fn(&LoroDoc),
    diverge: impl Fn(&LoroDoc),
) -> (LoroDoc, Frontiers, Value) {
    let d = doc();
    target(&d);
    d.commit();
    let a = d.state_frontiers();
    let expected = json(&d);
    diverge(&d);
    d.commit();
    let keys: Vec<String> = d.get_map("m").keys().map(|k| k.to_string()).collect();
    for k in keys {
        d.get_map("m").delete(&k).unwrap();
    }
    d.commit();
    (d, a, expected)
}

fn diverged_children() -> (LoroDoc, Frontiers, Value) {
    deleted_after_divergence(
        |d| {
            m_text(d, "t").insert(0, "hello").unwrap();
            m_list(d, "l").push("keep").unwrap();
            m_mlist(d, "ml").push("keep").unwrap();
            m_map(d, "nested")
                .ensure_mergeable_text("t")
                .unwrap()
                .insert(0, "hello")
                .unwrap();
            let tree = m_tree(d, "tree");
            let n = tree.create(TreeParentId::Root).unwrap();
            tree.get_meta(n).unwrap().insert("v", "keep").unwrap();
        },
        |d| {
            m_text(d, "t").insert(5, "!").unwrap();
            m_list(d, "l").push("extra").unwrap();
            m_mlist(d, "ml").push("extra").unwrap();
            m_map(d, "nested")
                .ensure_mergeable_text("t")
                .unwrap()
                .insert(5, "!")
                .unwrap();
            m_tree(d, "tree").create(TreeParentId::Root).unwrap();
        },
    )
}

fn tree_ids(d: &LoroDoc) -> Vec<loro::TreeID> {
    let tree = m_tree(d, "tree");
    tree.nodes()
        .into_iter()
        .filter(|n| !tree.is_node_deleted(n).unwrap())
        .collect()
}

/// Revert rewrites hidden content that differs from the target with identity-preserving
/// edits: only `!` / `extra` / the extra tree node are removed.
#[test]
fn revert_diverged_hidden_children_keeps_identity() {
    let (d, a, expected) = diverged_children();
    let tree_before = d.fork();
    tree_before.checkout(&a).unwrap();
    let original_node = tree_ids(&tree_before);
    let before = d.len_ops();
    d.revert_to(&a).unwrap();
    d.commit();
    assert_replays_to(&d, &expected, "revert");
    assert_eq!(tree_ids(&d), original_node, "tree node identity is kept");
    // Markers (5), plus deleting "!" twice, "extra" twice and one tree node.
    assert_eq!(d.len_ops() - before, 10);
}

/// Local revert events forwarded to another doc through `apply_diff` reproduce the source
/// state, including hidden children whose content matched or differed from the target.
#[test]
fn revert_events_forward_through_apply_diff() {
    let (d, a, expected) = diverged_children();
    let source = d.fork();
    let mirror = d.fork();
    forward_events(&source, &mirror, |s| s.revert_to(&a).unwrap());
    assert_eq!(json(&source), expected);
    assert_eq!(json(&mirror), expected);
}

#[test]
#[cfg(feature = "counter")]
fn revert_counter_events_forward_through_apply_diff() {
    // Hidden value equal to the target (7) and larger than it (10).
    for extra in [0.0, 3.0] {
        let (d, a, expected) = deleted_after_divergence(
            |d| m_counter(d, "c").increment(7.0).unwrap(),
            |d| {
                if extra != 0.0 {
                    m_counter(d, "c").increment(extra).unwrap();
                }
            },
        );
        assert_eq!(expected, json!({"m": {"c": 7.0}}));
        let source = d.fork();
        let mirror = d.fork();
        forward_events(&source, &mirror, |s| s.revert_to(&a).unwrap());
        assert_eq!(json(&source), expected, "source, hidden extra {extra}");
        assert_eq!(json(&mirror), expected, "mirror, hidden extra {extra}");
    }
}

/// Two peers revert the same deleted state concurrently. Identity-preserving edits make
/// the two reverts delete the same elements, so the merge equals the target.
#[test]
fn concurrent_reverts_of_diverged_hidden_children_converge_to_target() {
    let (a, target, expected) = diverged_children();
    let b = fork_peer(&a, 2);
    a.revert_to(&target).unwrap();
    a.commit();
    b.revert_to(&target).unwrap();
    b.commit();
    sync(&a, &b);
    assert_replays_to(&a, &expected, "peer a");
    assert_replays_to(&b, &expected, "peer b");
    assert_eq!(tree_ids(&a).len(), 1);
}

/// A revert that keeps a tree node must keep its TreeID, so a concurrent edit to that node
/// on another peer survives the merge.
#[test]
fn revert_keeps_tree_node_for_concurrent_meta_edit() {
    let a = doc();
    let tree = m_tree(&a, "tree");
    let n = tree.create(TreeParentId::Root).unwrap();
    tree.get_meta(n).unwrap().insert("v", "keep").unwrap();
    a.commit();
    let target = a.state_frontiers();
    tree.create(TreeParentId::Root).unwrap();
    a.commit();
    let b = fork_peer(&a, 2);

    a.get_map("m").delete("tree").unwrap();
    a.commit();
    a.revert_to(&target).unwrap();
    a.commit();
    m_tree(&b, "tree")
        .get_meta(n)
        .unwrap()
        .insert("remote", "REMOTE")
        .unwrap();
    b.commit();
    sync(&a, &b);

    for d in [&a, &b] {
        assert_eq!(tree_ids(d), vec![n]);
        let meta = m_tree(d, "tree").get_meta(n).unwrap();
        assert_eq!(
            meta.get_deep_value().to_json_value(),
            json!({"v": "keep", "remote": "REMOTE"})
        );
    }
}

/// Undoing a local delete only restores the parent marker, so a remote edit made to the
/// hidden child survives regardless of whether it arrives before or after the undo.
#[test]
fn undo_delete_keeps_concurrent_remote_edit_in_either_order() {
    for import_before_undo in [true, false] {
        let a = doc();
        m_text(&a, "s").insert(0, "hello").unwrap();
        a.commit();
        let b = fork_peer(&a, 2);
        let mut undo = UndoManager::new(&a);
        delete_s(&a);
        a.commit();
        m_text(&b, "s").insert(5, "!").unwrap();
        b.commit();
        if import_before_undo {
            send(&b, &a);
            assert_eq!(json(&a), json!({}));
        }
        assert!(undo.undo().unwrap());
        a.commit();
        if !import_before_undo {
            send(&b, &a);
        }
        assert_replays_to(
            &a,
            &json!({"m": {"s": "hello!"}}),
            &format!("undo, import_before_undo={import_before_undo}"),
        );
    }
}

/// `revert_to` targets a version: a remote edit already observed is reverted, one that
/// arrives afterwards merges, exactly as for a root text.
#[test]
fn revert_after_remote_edit_to_hidden_child_behaves_like_root_text() {
    for import_before_revert in [true, false] {
        let a = doc();
        m_text(&a, "s").insert(0, "hello").unwrap();
        a.commit();
        let target = a.state_frontiers();
        let b = fork_peer(&a, 2);
        delete_s(&a);
        a.commit();
        m_text(&b, "s").insert(5, "!").unwrap();
        b.commit();
        if import_before_revert {
            send(&b, &a);
        }
        a.revert_to(&target).unwrap();
        a.commit();
        if !import_before_revert {
            send(&b, &a);
        }
        let expected = if import_before_revert {
            "hello"
        } else {
            "hello!"
        };
        assert_replays_to(&a, &json!({"m": {"s": expected}}), "revert");
    }
}

/// `diff` keeps reporting a re-activated mergeable child with its full state, so applying it
/// restores the target content on docs whose hidden state is absent, the same, or different.
#[test]
fn public_diff_restores_children_whatever_the_target_hidden_state() {
    let (d, target, expected) = diverged_children();
    let deleted = d.state_frontiers();
    let diff = || d.diff(&deleted, &target).unwrap();

    // Never saw the children.
    let absent = apply_to_absent(diff());
    assert_eq!(json(&absent), expected, "absent hidden state");

    // Same hidden state.
    let same = d.fork();
    same.apply_diff(diff()).unwrap();
    same.commit();
    assert_replays_to(&same, &expected, "same hidden state");
    assert_eq!(tree_ids(&same).len(), 1);

    // Different hidden state at the same deterministic cids.
    let (other, _, _) = deleted_after_divergence(
        |d| {
            m_text(d, "t").insert(0, "xhellz").unwrap();
            m_list(d, "l").push("other").unwrap();
            m_mlist(d, "ml").push(1).unwrap();
            m_map(d, "nested")
                .ensure_mergeable_text("t")
                .unwrap()
                .insert(0, "zz")
                .unwrap();
            m_tree(d, "tree").create(TreeParentId::Root).unwrap();
        },
        |_| {},
    );
    other.set_peer_id(3).unwrap();
    other.apply_diff(diff()).unwrap();
    other.commit();
    assert_replays_to(&other, &expected, "different hidden state");
}

#[test]
#[cfg(feature = "counter")]
fn public_diff_restores_counter_whatever_the_target_hidden_state() {
    for extra in [0.0, 3.0] {
        let (d, target, expected) = deleted_after_divergence(
            |d| m_counter(d, "c").increment(7.0).unwrap(),
            |d| m_counter(d, "c").increment(extra).unwrap(),
        );
        let diff = d.diff(&d.state_frontiers(), &target).unwrap();
        let absent = apply_to_absent(diff.clone());
        assert_eq!(json(&absent), expected, "absent, extra {extra}");
        let same = d.fork();
        same.apply_diff(diff).unwrap();
        same.commit();
        assert_eq!(json(&same), expected, "same, extra {extra}");
    }
}

/// A local re-activation (`ensure_mergeable_*` over a deleted key) keeps main's event shape:
/// only the parent marker, plus the transaction's own ops on the child. Forwarded to a doc that
/// shares the hidden state, the default (incremental) `apply_diff` reproduces the source.
#[test]
fn local_reensure_event_keeps_main_shape() {
    let d = doc();
    m_text(&d, "s").insert(0, "hello").unwrap();
    m_list(&d, "l").push("keep").unwrap();
    #[cfg(feature = "counter")]
    m_counter(&d, "c").increment(7.0).unwrap();
    d.commit();
    let m = d.get_map("m");
    for key in ["s", "l", "c"] {
        m.delete(key).unwrap();
    }
    d.commit();
    let mirror = d.fork();
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let sink = seen.clone();
    let sub = d.subscribe_root(Arc::new(move |e| {
        for ev in e.events {
            sink.lock().unwrap().push(format!("{:?}", ev.target));
        }
    }));
    forward_events(&d, &mirror, |d| {
        m_text(d, "s");
        #[cfg(feature = "counter")]
        m_counter(d, "c");
        m_list(d, "l").push("more").unwrap();
    });
    drop(sub);
    let mut expected = json!({"m": {"s": "hello", "l": ["keep", "more"]}});
    #[cfg(feature = "counter")]
    {
        expected["m"]["c"] = json!(7.0);
    }
    assert_eq!(json(&d), expected);
    assert_eq!(json(&mirror), expected);
    // The unchanged text and counter get no entry of their own; the list only its push.
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().all(|t| !t.contains(">s") && !t.contains(">c")),
        "{seen:?}"
    );
}

/// A re-activates a child that B edited while it was hidden. B's import event reports the
/// child's full state, but its content did not change, so B can still undo its own edit.
#[test]
fn peer_can_undo_own_edit_after_remote_undo_reactivates_child() {
    type Edit = fn(&LoroDoc);
    let cases: [(&str, Edit, Edit, Value, Value); 4] = [
        (
            "text",
            |d| m_text(d, "s").insert(0, "hello").unwrap(),
            |d| m_text(d, "s").insert(5, "!").unwrap(),
            json!({"m": {"s": "hello!"}}),
            json!({"m": {"s": "hello"}}),
        ),
        (
            "list",
            |d| m_list(d, "s").push("keep").unwrap(),
            |d| m_list(d, "s").push("mine").unwrap(),
            json!({"m": {"s": ["keep", "mine"]}}),
            json!({"m": {"s": ["keep"]}}),
        ),
        (
            "movable list",
            |d| m_mlist(d, "s").push("keep").unwrap(),
            |d| m_mlist(d, "s").push("mine").unwrap(),
            json!({"m": {"s": ["keep", "mine"]}}),
            json!({"m": {"s": ["keep"]}}),
        ),
        (
            "nested text",
            |d| {
                m_map(d, "s")
                    .ensure_mergeable_text("t")
                    .unwrap()
                    .insert(0, "hello")
                    .unwrap()
            },
            |d| {
                m_map(d, "s")
                    .ensure_mergeable_text("t")
                    .unwrap()
                    .insert(5, "!")
                    .unwrap()
            },
            json!({"m": {"s": {"t": "hello!"}}}),
            json!({"m": {"s": {"t": "hello"}}}),
        ),
    ];
    for (name, setup, edit, merged, after_undo) in cases {
        for delete_arrives_first in [false, true] {
            let a = doc();
            setup(&a);
            a.commit();
            let b = fork_peer(&a, 2);
            let mut ua = UndoManager::new(&a);
            let mut ub = UndoManager::new(&b);
            delete_s(&a);
            a.commit();
            edit(&b);
            b.commit();
            if delete_arrives_first {
                send(&a, &b);
            }
            send(&b, &a);
            assert!(ua.undo().unwrap(), "{name}: A undoes its delete");
            a.commit();
            send(&a, &b);
            let what = format!("{name}, delete_arrives_first={delete_arrives_first}");
            assert_eq!(json(&a), merged, "{what}: A");
            assert_eq!(json(&b), merged, "{what}: B");
            assert!(ub.can_undo(), "{what}");
            assert!(ub.undo().unwrap(), "{what}: B undoes its edit");
            b.commit();
            assert_replays_to(&b, &after_undo, &what);
            sync(&a, &b);
            assert_eq!(json(&a), after_undo, "{what}: A after sync");
        }
    }
}

fn ml_len(d: &LoroDoc, movable: bool) -> usize {
    if movable {
        m_mlist(d, "s").len()
    } else {
        m_list(d, "s").len()
    }
}

fn ml_delete(d: &LoroDoc, movable: bool, idx: usize) {
    if movable {
        m_mlist(d, "s").delete(idx, 1).unwrap();
    } else {
        m_list(d, "s").delete(idx, 1).unwrap();
    }
}

fn ml_insert_text(d: &LoroDoc, movable: bool, idx: usize, s: &str) {
    let t = if movable {
        m_mlist(d, "s").insert_container(idx, LoroText::new())
    } else {
        m_list(d, "s").insert_container(idx, LoroText::new())
    }
    .unwrap();
    t.insert(0, s).unwrap();
}

/// Container children of a mergeable (movable) list, reordered/removed/added after the target
/// version and then hidden. The full-state `diff` restores them on docs with the same hidden
/// state, none, or a different one: movable-list children that exist in both are moved and keep
/// their content (no loss, no duplication).
#[test]
fn public_diff_restores_reordered_container_children() {
    type Mutation = fn(&LoroDoc, bool);
    let mutations: [(&str, Mutation); 5] = [
        ("swap first two", |d, movable| {
            if movable {
                m_mlist(d, "s").mov(0, 1).unwrap();
            } else {
                ml_delete(d, false, 0);
            }
        }),
        ("rotate", |d, movable| {
            if movable {
                m_mlist(d, "s").mov(2, 0).unwrap();
            }
        }),
        ("reverse", |d, movable| {
            if movable {
                let l = m_mlist(d, "s");
                l.mov(2, 0).unwrap();
                l.mov(2, 1).unwrap();
            }
        }),
        ("delete middle", |d, movable| ml_delete(d, movable, 1)),
        ("insert new child", |d, movable| {
            ml_insert_text(d, movable, 1, "new")
        }),
    ];
    for movable in [true, false] {
        for texts in [false, true] {
            for (name, mutate) in mutations {
                let setup = |d: &LoroDoc| {
                    for (i, v) in ["A", "B", "C"].into_iter().enumerate() {
                        if texts {
                            ml_insert_text(d, movable, i, v);
                        } else {
                            let c = if movable {
                                m_mlist(d, "s").insert_container(i, LoroMap::new())
                            } else {
                                m_list(d, "s").insert_container(i, LoroMap::new())
                            }
                            .unwrap();
                            c.insert("v", v).unwrap();
                        }
                    }
                };
                let (d, target, expected) = deleted_after_divergence(setup, |d| mutate(d, movable));
                let what = format!("movable={movable} texts={texts} {name}");
                let diff = || d.diff(&d.state_frontiers(), &target).unwrap();

                let same = d.fork();
                same.apply_diff(diff()).unwrap();
                same.commit();
                assert_replays_to(&same, &expected, &format!("{what}: same hidden"));
                assert_eq!(ml_len(&same, movable), 3, "{what}");

                let absent = apply_to_absent(diff());
                assert_eq!(json(&absent), expected, "{what}: absent hidden");

                let (other, _, _) = deleted_after_divergence(
                    |d| {
                        if movable {
                            m_mlist(d, "s").push(1).unwrap();
                        } else {
                            m_list(d, "s").push(1).unwrap();
                        }
                    },
                    |_| {},
                );
                other.set_peer_id(3).unwrap();
                other.apply_diff(diff()).unwrap();
                other.commit();
                assert_replays_to(&other, &expected, &format!("{what}: different hidden"));

                let r = d.fork();
                r.revert_to(&target).unwrap();
                r.commit();
                assert_replays_to(&r, &expected, &format!("{what}: revert_to"));
            }
        }
    }
}

/// The default `apply_diff` is incremental, as on main: a full-state batch applied without the
/// flag to a doc that keeps the child's hidden state appends to it. `LoroDoc::diff` sets the
/// flag, so this only happens to batches whose flag was cleared (or rebuilt from JS without
/// `{ fullState: true }`).
#[test]
fn default_apply_diff_is_incremental() {
    let d = doc();
    m_text(&d, "s").insert(0, "hello").unwrap();
    d.commit();
    let target = d.state_frontiers();
    delete_s(&d);
    d.commit();
    let mut diff = d.diff(&d.state_frontiers(), &target).unwrap();
    assert!(diff.is_full_state());
    diff.set_full_state(false);
    d.apply_diff(diff).unwrap();
    d.commit();
    assert_eq!(json(&d), json!({"m": {"s": "hellohello"}}));
}

/// Aligning text compares content and styles separately: kept chars whose style differs are
/// re-marked, not deleted and re-inserted, so a concurrent edit to them survives.
#[test]
fn public_diff_restyles_kept_chars() {
    let d = doc();
    let t = m_text(&d, "s");
    t.insert(0, "hello").unwrap();
    d.commit();
    let b = fork_peer(&d, 3);
    t.mark(0..5, "bold", true).unwrap();
    d.commit();
    let bold = d.state_frontiers();
    t.unmark(0..5, "bold").unwrap();
    d.commit();
    delete_s(&d);
    d.commit();

    let r = fork_peer(&d, 4);
    let before = r.len_ops();
    r.apply_diff(d.diff(&d.state_frontiers(), &bold).unwrap())
        .unwrap();
    r.commit();
    let restored = m_text(&r, "s");
    assert_eq!(
        restored.get_richtext_value().to_json_value(),
        json!([{"insert": "hello", "attributes": {"bold": true}}])
    );
    // The marker and the mark: no text is rewritten.
    assert!(r.len_ops() - before <= 3, "{} ops", r.len_ops() - before);

    // B concurrently replaces the old "h" with "H".
    let bt = m_text(&b, "s");
    bt.delete(0, 1).unwrap();
    bt.insert(0, "H").unwrap();
    b.commit();
    sync(&r, &b);
    assert_eq!(restored.to_string(), "Hello");
}

/// Committing many new mergeable children with a subscriber attached stays linear. A previous
/// revision rebuilt local events per re-activated child and scanned the whole transaction for
/// each (20k children: ~50 ms -> ~1.3-2.2 s).
///
/// `cargo test -p loro --test mergeable_revert perf_commit_many_mergeable_children -- --ignored --nocapture`
#[test]
#[ignore]
fn perf_commit_many_mergeable_children_with_subscriber() {
    for n in [5_000usize, 20_000] {
        let d = doc();
        let _sub = d.subscribe_root(Arc::new(|_| {}));
        let m = d.get_map("m");
        for i in 0..n {
            m.ensure_mergeable_text(&i.to_string())
                .unwrap()
                .insert(0, "x")
                .unwrap();
        }
        let start = std::time::Instant::now();
        d.commit();
        println!("{n} children: commit {:?}", start.elapsed());
    }
}

/// Text alignment with multi-byte chars (emoji, combining marks, CJK) and styles, against the
/// same hidden text, a different one, and none.
#[test]
fn public_diff_aligns_non_ascii_styled_text() {
    let cases: [(&str, &str); 6] = [
        ("a😀b", "a😀c"),
        ("😀😀", "😀😃"),
        ("é中文x", "é中文"),
        ("👍🏽ok", "👍🏾ok"),
        ("", "😀"),
        ("😀", ""),
    ];
    for (target_text, hidden_text) in cases {
        let d = doc();
        let t = m_text(&d, "s");
        t.insert(0, target_text).unwrap();
        if !target_text.is_empty() {
            t.mark(0..1, "bold", true).unwrap();
        }
        d.commit();
        let target = d.state_frontiers();
        let expected = t.get_richtext_value().to_json_value();
        t.delete(0, t.len_unicode()).unwrap();
        t.insert(0, hidden_text).unwrap();
        d.commit();
        delete_s(&d);
        d.commit();
        let diff = || d.diff(&d.state_frontiers(), &target).unwrap();
        let what = format!("{target_text:?} over {hidden_text:?}");

        let same = d.fork();
        same.apply_diff(diff()).unwrap();
        same.commit();
        let (other, _, _) =
            deleted_after_divergence(|d| m_text(d, "s").insert(0, "x😀y").unwrap(), |_| {});
        other.config_default_text_style(Some(StyleConfig {
            expand: ExpandType::After,
        }));
        other.apply_diff(diff()).unwrap();
        other.commit();
        let absent = apply_to_absent(diff());
        for (name, r) in [("same", &same), ("different", &other), ("absent", &absent)] {
            assert_eq!(
                m_text(r, "s").get_richtext_value().to_json_value(),
                expected,
                "{what}: {name}"
            );
        }
    }
}

fn hidden_hello() -> (LoroDoc, Frontiers) {
    let d = doc();
    m_text(&d, "s").insert(0, "hello").unwrap();
    d.commit();
    let visible = d.state_frontiers();
    delete_s(&d);
    d.commit();
    (d, visible)
}

/// Composing keeps the full-state flag: an empty batch adopts it, two full-state batches stay
/// full-state, and `clear` resets it.
#[test]
fn diff_batch_compose_keeps_full_state() {
    use loro_internal::undo::DiffBatch as InnerDiffBatch;
    let (d, visible) = hidden_hello();
    let deleted = d.state_frontiers();
    let full: InnerDiffBatch = d.diff(&deleted, &visible).unwrap().into();
    assert!(full.full_state);

    let mut joined = InnerDiffBatch::default();
    joined.compose(&full);
    assert!(joined.full_state);
    let mirror = d.fork();
    mirror.apply_diff(joined.clone().into()).unwrap();
    mirror.commit();
    assert_eq!(json(&mirror), json!({"m": {"s": "hello"}}));

    // full-state after full-state: another edit of the visible text.
    let later = d.fork();
    later.checkout(&visible).unwrap();
    later.set_detached_editing(true);
    m_text(&later, "s").insert(5, "!").unwrap();
    later.commit();
    let next: InnerDiffBatch = later
        .diff(&visible, &later.state_frontiers())
        .unwrap()
        .into();
    assert!(next.full_state);
    joined.compose(&next);
    assert!(joined.full_state);
    let mirror = d.fork();
    mirror.apply_diff(joined.clone().into()).unwrap();
    mirror.commit();
    assert_eq!(json(&mirror), json!({"m": {"s": "hello!"}}));

    joined.clear();
    assert!(!joined.full_state);
}

#[test]
#[should_panic(expected = "cannot compose a full-state DiffBatch with an incremental one")]
fn diff_batch_compose_rejects_mixed_modes() {
    use loro_internal::undo::DiffBatch as InnerDiffBatch;
    let (d, visible) = hidden_hello();
    let full: InnerDiffBatch = d.diff(&d.state_frontiers(), &visible).unwrap().into();
    let mut incremental = full.clone();
    incremental.full_state = false;
    incremental.compose(&full);
}

/// Import events report a revived mergeable child with its full state, so a batch built from
/// them may be applied with the full-state flag, like a `diff` result.
#[test]
fn import_events_may_be_applied_as_full_state() {
    let (d, visible) = hidden_hello();
    let b = fork_peer(&d, 2);
    // A re-activates the child; B imports it and forwards its import events.
    d.revert_to(&visible).unwrap();
    d.commit();
    for full_state in [false, true] {
        let b = b.fork();
        let mirror = b.fork();
        let recorder = EventRecorder::subscribe(&b);
        send(&d, &b);
        for mut batch in recorder.batches.lock().unwrap().drain(..) {
            batch.set_full_state(full_state);
            mirror.apply_diff(batch).unwrap();
        }
        mirror.commit();
        assert_eq!(json(&b), json!({"m": {"s": "hello"}}));
        let expected = if full_state { "hello" } else { "hellohello" };
        assert_eq!(
            json(&mirror),
            json!({"m": {"s": expected}}),
            "full_state={full_state}"
        );
    }
}

// #1255: undo must remove the child's edits before hiding its deterministic id.
fn fill_mergeable(map: &LoroMap, kind: &str) {
    match kind {
        "text" => map
            .ensure_mergeable_text("child")
            .unwrap()
            .insert(0, "Hello\n")
            .unwrap(),
        "map" => map
            .ensure_mergeable_map("child")
            .unwrap()
            .insert("value", 1)
            .unwrap(),
        "list" => map.ensure_mergeable_list("child").unwrap().push(1).unwrap(),
        "movable" => map
            .ensure_mergeable_movable_list("child")
            .unwrap()
            .push(1)
            .unwrap(),
        "tree" => {
            map.ensure_mergeable_tree("child")
                .unwrap()
                .create(None)
                .unwrap();
        }
        #[cfg(feature = "counter")]
        "counter" => map
            .ensure_mergeable_counter("child")
            .unwrap()
            .increment(1.0)
            .unwrap(),
        _ => unreachable!(),
    }
}

fn assert_mergeable_empty(map: &LoroMap, kind: &str) {
    match kind {
        "text" => assert_eq!(map.ensure_mergeable_text("child").unwrap().to_string(), ""),
        "map" => assert_eq!(map.ensure_mergeable_map("child").unwrap().len(), 0),
        "list" => assert_eq!(map.ensure_mergeable_list("child").unwrap().len(), 0),
        "movable" => assert_eq!(map.ensure_mergeable_movable_list("child").unwrap().len(), 0),
        "tree" => assert!(map
            .ensure_mergeable_tree("child")
            .unwrap()
            .roots()
            .is_empty()),
        #[cfg(feature = "counter")]
        "counter" => assert_eq!(
            map.ensure_mergeable_counter("child").unwrap().get_value(),
            0.0
        ),
        _ => unreachable!(),
    }
}

fn nested_parent(doc: &LoroDoc, nesting: usize) -> LoroMap {
    let root = doc.get_map("m");
    match nesting {
        0 => root,
        1 => root
            .ensure_mergeable_map("outer")
            .unwrap()
            .ensure_mergeable_map("inner")
            .unwrap(),
        _ => root
            .ensure_mergeable_map("outer")
            .unwrap()
            .insert_container("normal", LoroMap::new())
            .unwrap(),
    }
}

#[test]
fn undo_mergeable_creation_clears_content_before_reensure() {
    for kind in ["text", "map", "list", "movable", "tree", "counter"] {
        if kind == "counter" && !cfg!(feature = "counter") {
            continue;
        }
        for nesting in 0..3 {
            let d = doc();
            let mut undo = common::undo_mgr(&d);
            let root = d.get_map("m");
            fill_mergeable(&nested_parent(&d, nesting), kind);
            d.commit();
            let expected = json(&d);
            let replica = d.fork();
            for _ in 0..2 {
                assert!(undo.undo().unwrap(), "{kind}, nesting {nesting}");
                assert_eq!(root.len(), 0);
                assert!(undo.redo().unwrap());
                assert_eq!(json(&d), expected, "{kind}, nesting {nesting}");
            }
            assert!(undo.undo().unwrap());
            send(&d, &replica);
            assert_eq!(json(&d), json(&replica));
            // Revive on a different peer, then sync the marker and a concurrent local edit.
            let parent = nested_parent(&replica, nesting);
            assert_mergeable_empty(&parent, kind);
            fill_mergeable(&parent, kind);
            d.get_map("concurrent").insert("value", 2).unwrap();
            sync(&replica, &d);
            assert_eq!(json(&d), json(&replica));
            assert_replays_to(&d, &json(&d), "mergeable creation undo and peer revival");
        }
    }
}

#[test]
fn undo_mergeable_creation_preserves_concurrent_text_edits() {
    let d = doc();
    let mut undo = UndoManager::new(&d);
    m_text(&d, "child").insert(0, "Hello\n").unwrap();
    d.commit();
    let remote = fork_peer(&d, 2);
    m_text(&remote, "child").insert(0, "World\n").unwrap();
    remote.commit();
    assert!(undo.undo().unwrap());
    sync(&d, &remote);
    assert_eq!(m_text(&d, "child").to_string(), "World\n");
    sync(&d, &remote);
    assert_eq!(json(&d), json(&remote));
}

// #1361: the same map update hides one child and brings back another.
// The outgoing child needs its edit before that update, the incoming one after.
#[test]
fn swap_mergeable_children_and_edit_both() {
    check(
        |d| m_mlist(d, "x").insert(0, "a").unwrap(),
        |d| {
            m_list(d, "rest").insert(0, "b").unwrap();
            m_mlist(d, "x").delete(0, 1).unwrap();
            d.get_map("m").delete("x").unwrap();
        },
        false,
    );
}

#[test]
fn undo_restores_nested_content_before_hiding_its_list() {
    let d = doc();
    let map = d.get_map("m");
    m_list(&d, "rest")
        .insert_container(0, LoroMap::new())
        .unwrap()
        .ensure_mergeable_map("data")
        .unwrap()
        .insert("value", 1)
        .unwrap();
    m_mlist(&d, "x").insert(0, "a").unwrap();
    d.commit();
    let original = json(&d);
    let mut undo = common::undo_mgr(&d);
    map.delete("rest").unwrap();
    d.commit();
    let hidden = json(&d);

    m_list(&d, "rest").delete(0, 1).unwrap();
    m_mlist(&d, "x").delete(0, 1).unwrap();
    map.delete("x").unwrap();
    d.commit();

    // The first undo recreates the item and hides its list in one batch.
    // Only the second undo makes that item's contents visible again.
    assert!(undo.undo().unwrap());
    assert_replays_to(&d, &hidden, "restore x and hide rest");
    assert!(undo.undo().unwrap());
    assert_replays_to(&d, &original, "reveal rest");
}

#[test]
fn undo_reensure_restores_prior_hidden_content() {
    let d = doc();
    let map = d.get_map("m");
    map.ensure_mergeable_text("child")
        .unwrap()
        .insert(0, "old")
        .unwrap();
    map.delete("child").unwrap();
    d.commit();
    let mut undo = UndoManager::new(&d);
    map.ensure_mergeable_text("child")
        .unwrap()
        .insert(0, "new")
        .unwrap();
    d.commit();
    assert!(undo.undo().unwrap());
    assert_eq!(
        map.ensure_mergeable_text("child").unwrap().to_string(),
        "old"
    );
}

#[test]
fn undo_mergeable_creation_clears_nested_normal_descendants() {
    for kind in ["map", "list", "movable", "tree"] {
        let d = doc();
        let mut undo = UndoManager::new(&d);
        let root = d.get_map("m");
        let parent = match kind {
            "map" => root
                .ensure_mergeable_map("child")
                .unwrap()
                .insert_container("normal", LoroMap::new())
                .unwrap(),
            "list" => root
                .ensure_mergeable_list("child")
                .unwrap()
                .push_container(LoroMap::new())
                .unwrap(),
            "movable" => root
                .ensure_mergeable_movable_list("child")
                .unwrap()
                .push_container(LoroMap::new())
                .unwrap(),
            "tree" => {
                let tree = root.ensure_mergeable_tree("child").unwrap();
                let node = tree.create(None).unwrap();
                tree.get_meta(node).unwrap()
            }
            _ => unreachable!(),
        };
        parent
            .insert_container("text", LoroText::new())
            .unwrap()
            .insert(0, "normal")
            .unwrap();
        parent
            .ensure_mergeable_text("nested")
            .unwrap()
            .insert(0, "mergeable")
            .unwrap();
        d.commit();
        let expected = json(&d);
        for _ in 0..2 {
            assert!(undo.undo().unwrap());
            assert_eq!(root.len(), 0);
            assert!(undo.redo().unwrap());
            assert_eq!(json(&d), expected, "{kind}");
        }
        assert!(undo.undo().unwrap());
        assert_mergeable_empty(&root, kind);
    }
}
