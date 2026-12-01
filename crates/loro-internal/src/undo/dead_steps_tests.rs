//! Tests of `dead_steps`: a manager that drops dead steps against one that
//! keeps every step.
//!
//! Dropping a step must be the same as `undo()` consuming it with `false`:
//! if a manager ever dropped a step that still had an effect, the manager
//! that kept it would undo it and the two documents would differ.

use super::*;
use crate::{cursor::PosType, handler::TextHandler, loro::ExportMode, TreeParentId};

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
}

/// One edit, chosen from `doc`'s state and applied to every doc of `docs`
/// (replicas of the same peer, holding the same state).
fn random_edit(docs: &[&LoroDoc], rng: &mut Rng) {
    let doc = docs[0];
    let pick = rng.next(100);
    // The same op on every replica; an op one replica refuses is refused by
    // all of them.
    let each = |f: &dyn Fn(&LoroDoc) -> LoroResult<()>| {
        let results: Vec<bool> = docs.iter().map(|d| f(d).is_ok()).collect();
        assert!(results.iter().all(|r| *r == results[0]));
    };
    match pick {
        0..=19 => {
            let len = doc.get_text("text").len_unicode();
            let pos = rng.next(len + 1);
            let s = ["a", "bc", "def"][rng.next(3)];
            each(&|d| d.get_text("text").insert(pos, s, PosType::Unicode));
        }
        20..=29 => {
            let len = doc.get_text("text").len_unicode();
            if len > 0 {
                let pos = rng.next(len);
                let n = 1 + rng.next((len - pos).min(3));
                each(&|d| d.get_text("text").delete(pos, n, PosType::Unicode));
            }
        }
        30..=41 => {
            let key = ["x", "y", "z"][rng.next(3)];
            let v = rng.next(100) as i64;
            each(&|d| d.get_map("map").insert(key, v));
        }
        42..=45 => {
            let key = ["x", "y", "z"][rng.next(3)];
            each(&|d| d.get_map("map").delete(key));
        }
        46..=53 => {
            let len = doc.get_list("list").len();
            let pos = rng.next(len + 1);
            let v = rng.next(100) as i64;
            each(&|d| d.get_list("list").insert(pos, v));
        }
        54..=58 => {
            let len = doc.get_list("list").len();
            if len > 0 {
                let pos = rng.next(len);
                each(&|d| d.get_list("list").delete(pos, 1));
            }
        }
        59..=65 => {
            let len = doc.get_movable_list("mlist").len();
            let pos = rng.next(len + 1);
            let v = rng.next(100) as i64;
            each(&|d| d.get_movable_list("mlist").insert(pos, v));
        }
        66..=70 => {
            let len = doc.get_movable_list("mlist").len();
            if len > 0 {
                let pos = rng.next(len);
                each(&|d| d.get_movable_list("mlist").delete(pos, 1));
            }
        }
        71..=75 => {
            let len = doc.get_movable_list("mlist").len();
            if len > 1 {
                let (from, to) = (rng.next(len), rng.next(len));
                each(&|d| d.get_movable_list("mlist").mov(from, to));
            }
        }
        76..=79 => {
            let len = doc.get_movable_list("mlist").len();
            if len > 0 {
                let pos = rng.next(len);
                let v = rng.next(100) as i64;
                each(&|d| d.get_movable_list("mlist").set(pos, v));
            }
        }
        80..=84 => {
            let nodes = live_nodes(doc);
            let parent = if nodes.is_empty() || rng.next(2) == 0 {
                TreeParentId::Root
            } else {
                TreeParentId::Node(nodes[rng.next(nodes.len())])
            };
            each(&|d| d.get_tree("tree").create(parent).map(|_| ()));
        }
        85..=89 => {
            let nodes = live_nodes(doc);
            if nodes.len() > 1 {
                let node = nodes[rng.next(nodes.len())];
                let parent = if rng.next(3) == 0 {
                    TreeParentId::Root
                } else {
                    TreeParentId::Node(nodes[rng.next(nodes.len())])
                };
                // A move under itself or a descendant is refused.
                each(&|d| d.get_tree("tree").mov(node, parent));
            }
        }
        90..=92 => {
            let nodes = live_nodes(doc);
            if !nodes.is_empty() {
                let node = nodes[rng.next(nodes.len())];
                each(&|d| d.get_tree("tree").delete(node));
            }
        }
        93..=96 => {
            let nodes = live_nodes(doc);
            if !nodes.is_empty() {
                let node = nodes[rng.next(nodes.len())];
                let v = rng.next(100) as i64;
                each(&|d| d.get_tree("tree").get_meta(node)?.insert("title", v));
            }
        }
        _ => {
            // A text in a child container: gone when the key is rewritten.
            if doc.get_map("map").get("child").is_none() || rng.next(4) == 0 {
                each(&|d| {
                    d.get_map("map")
                        .insert_container("child", TextHandler::new_detached())
                        .map(|_| ())
                });
            } else if rng.next(5) == 0 {
                each(&|d| d.get_map("map").insert("child", 0));
            } else {
                each(&|d| {
                    let Some(text) = d
                        .get_map("map")
                        .get_child_handler("child")
                        .ok()
                        .and_then(|h| h.into_text().ok())
                    else {
                        return Ok(());
                    };
                    text.insert(0, "q", PosType::Unicode)
                });
            }
        }
    }
}

fn live_nodes(doc: &LoroDoc) -> Vec<loro_common::TreeID> {
    let tree = doc.get_tree("tree");
    let mut nodes: Vec<_> = tree
        .nodes()
        .into_iter()
        .filter(|n| !tree.is_node_deleted(n).unwrap_or(true))
        .collect();
    nodes.sort();
    nodes
}

fn send(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

/// Undo (or redo) until a call changes something or nothing is left: what a
/// user who presses the key until something happens ends up with. Returns
/// how many calls changed nothing.
fn until_effect(manager: &UndoManager, redo: bool) -> usize {
    let mut idle = 0;
    loop {
        let more = if redo {
            manager.can_redo()
        } else {
            manager.can_undo()
        };
        if !more {
            return idle;
        }
        let wrote = if redo { manager.redo() } else { manager.undo() };
        match wrote {
            Ok(true) => return idle,
            Ok(false) => idle += 1,
            Err(e) => panic!("undo/redo failed: {e}"),
        }
    }
}

/// Two replicas of one peer get the same edits and the same imports. One
/// manager drops dead steps, the other keeps every step. "Press until
/// something happens" must leave both replicas the same, and the dropping
/// manager must never need more idle calls.
#[test]
fn dropping_dead_steps_is_the_same_as_consuming_them() {
    let mut dropped = 0;
    let mut idle_calls = (0, 0);
    for seed in 0..400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let a = LoroDoc::new_auto_commit();
        let kept = LoroDoc::new_auto_commit();
        let b = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        kept.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        // Every root is visible on every replica from the start (an
        // acquired handle shows an empty root).
        for doc in [&a, &kept, &b] {
            doc.get_text("text");
            doc.get_map("map");
            doc.get_list("list");
            doc.get_movable_list("mlist");
            doc.get_tree("tree");
        }
        let ua = UndoManager::new(&a);
        let ukept = UndoManager::new(&kept);
        ua.set_merge_interval(0);
        ukept.set_merge_interval(0);
        ukept.set_drop_dead_steps(false);

        let same = |what: &str| {
            assert_eq!(
                a.get_deep_value(),
                kept.get_deep_value(),
                "seed {seed}: {what}"
            );
            assert_eq!(a.oplog_vv(), kept.oplog_vv(), "seed {seed}: {what}");
            assert_eq!(
                a.get_text("text").get_richtext_value(),
                kept.get_text("text").get_richtext_value(),
                "seed {seed}: {what}"
            );
        };
        for round in 0..40 {
            match rng.next(10) {
                0..=3 => {
                    // A recorded step of one or more commits.
                    let grouped = rng.next(4) == 0;
                    if grouped {
                        ua.group_start().unwrap();
                        ukept.group_start().unwrap();
                    }
                    for _ in 0..1 + rng.next(2) {
                        random_edit(&[&a, &kept], &mut rng);
                        a.commit_then_renew();
                        kept.commit_then_renew();
                    }
                    if grouped {
                        ua.group_end();
                        ukept.group_end();
                    }
                }
                4..=6 => {
                    // The collaborator edits, sometimes without having seen
                    // this peer's latest ops.
                    if rng.next(3) != 0 {
                        send(&a, &b);
                    }
                    for _ in 0..1 + rng.next(3) {
                        random_edit(&[&b], &mut rng);
                    }
                    b.commit_then_renew();
                    send(&b, &a);
                    send(&b, &kept);
                }
                7 | 8 => {
                    idle_calls.0 += until_effect(&ua, false);
                    idle_calls.1 += until_effect(&ukept, false);
                }
                _ => {
                    idle_calls.0 += until_effect(&ua, true);
                    idle_calls.1 += until_effect(&ukept, true);
                }
            }
            same(&format!("round {round}"));
        }
        // Undo everything, then redo everything.
        for redo in [false, true] {
            for n in 0.. {
                let more = if redo { ua.can_redo() } else { ua.can_undo() };
                if !more {
                    break;
                }
                idle_calls.0 += until_effect(&ua, redo);
                idle_calls.1 += until_effect(&ukept, redo);
                same(&format!("final redo={redo} #{n}"));
            }
            // What the keeping manager has left changes nothing.
            idle_calls.1 += until_effect(&ukept, redo);
            same(&format!("drained redo={redo}"));
        }
        send(&a, &b);
        send(&b, &a);
        assert_eq!(a.get_deep_value(), b.get_deep_value(), "seed {seed}");
        dropped += ua.dropped_dead_steps();
        assert_eq!(ukept.dropped_dead_steps(), 0);
    }
    // The dropping manager spares its user the calls that do nothing.
    println!("dropped {dropped} steps; idle calls (dropping, keeping): {idle_calls:?}");
    assert!(dropped > 100, "only {dropped} steps were dropped");
    assert!(
        idle_calls.0 * 4 < idle_calls.1,
        "idle calls: {idle_calls:?}"
    );
}

/// The watch asks for the exact judge only when nothing of the top step is
/// known to be alive: remote typing and deleting next to a live step judges
/// nothing.
#[test]
fn a_live_step_is_not_judged_on_every_import() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_text("text")
        .insert(0, "0123456789", PosType::Unicode)
        .unwrap();
    a.commit_then_renew();
    a.get_text("text")
        .insert(5, "MINE", PosType::Unicode)
        .unwrap();
    a.get_map("map").insert("k", 1).unwrap();
    a.commit_then_renew();
    send(&a, &b);

    JUDGED.with(|n| n.set(0));
    for i in 0..300 {
        let text = b.get_text("text");
        if i % 2 == 0 {
            text.delete(0, 1, PosType::Unicode).unwrap();
        } else {
            text.insert(0, "zz", PosType::Unicode).unwrap();
        }
        b.get_map("map").insert("other", i).unwrap();
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(undo.undo_count(), 2);
    assert_eq!(JUDGED.with(|n| n.get()), 0);

    // The text of the step goes: still alive through its map key, and that
    // is found by one judge.
    let at = a.get_text("text").to_string().find("MINE").unwrap();
    b.get_text("text").delete(at, 4, PosType::Unicode).unwrap();
    b.commit_then_renew();
    send(&b, &a);
    assert_eq!(undo.undo_count(), 2);
    b.get_map("map").insert("k", 2).unwrap();
    b.commit_then_renew();
    send(&b, &a);
    assert_eq!(undo.undo_count(), 1);
    assert!(
        JUDGED.with(|n| n.get()) <= 3,
        "{}",
        JUDGED.with(|n| n.get())
    );
}

/// Events on a movable list do not name elements, so each one that removes
/// something may ask for the judge. That is bounded per top step.
#[test]
fn judging_a_movable_list_step_is_bounded() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    for i in 0..600 {
        a.get_movable_list("mlist").insert(i, i as i64).unwrap();
    }
    a.commit_then_renew();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_movable_list("mlist").mov(0, 599).unwrap();
    a.commit_then_renew();
    send(&a, &b);

    JUDGED.with(|n| n.set(0));
    for _ in 0..500 {
        b.get_movable_list("mlist").delete(0, 1).unwrap();
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(undo.undo_count(), 1, "the moved element is still there");
    let judged = JUDGED.with(|n| n.get());
    assert!(judged <= 64, "{judged}");
    assert!(undo.undo().unwrap());
}

/// A step whose inverse is large is not read on import.
#[test]
fn a_large_step_is_not_judged() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    for i in 0..3000 {
        a.get_map("map")
            .insert(&format!("key{i}"), i as i64)
            .unwrap();
    }
    a.commit_then_renew();
    send(&a, &b);
    JUDGED.with(|n| n.set(0));
    for i in 0..3000 {
        b.get_map("map").insert(&format!("key{i}"), -1).unwrap();
    }
    b.commit_then_renew();
    send(&b, &a);
    // Every key is another peer's now, but the step is too large to judge:
    // it stays, and undo consumes it with `false`, as before.
    assert_eq!(undo.undo_count(), 1);
    assert_eq!(JUDGED.with(|n| n.get()), 0);
    assert!(!undo.undo().unwrap());
    assert!(!undo.can_undo());
}

thread_local! {
    /// How many times `dead_steps::dead_step_inverse` ran.
    pub(crate) static JUDGED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
