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
///
/// `hidden`: mostly edits of containers that can be hidden and come back
/// (below tree nodes, below a mergeable map), and of what hides them.
fn random_edit(docs: &[&LoroDoc], rng: &mut Rng, hidden: bool) {
    let doc = docs[0];
    let pick = if hidden {
        // Tree create, move, delete, node content, the mergeable map, the
        // child text, plain text.
        [
            80, 80, 85, 85, 85, 90, 90, 93, 93, 93, 93, 97, 97, 97, 97, 97, 98, 0, 20, 30,
        ][rng.next(20)]
    } else {
        rng.next(100)
    };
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
            // Only a key that is there. (Deleting a key that is already
            // deleted writes an op, and the undo log's verification then
            // finds the recorded inverse and the checkout naming different
            // delete ops for the key: unrelated to dropping.)
            let key = ["x", "y", "z"][rng.next(3)];
            if doc.get_map("map").get(key).is_some() {
                each(&|d| d.get_map("map").delete(key));
            }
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
            // A key of a node's metadata, or a text below the node.
            let nodes = live_nodes(doc);
            if !nodes.is_empty() {
                let node = nodes[rng.next(nodes.len())];
                let v = rng.next(100) as i64;
                if rng.next(2) == 0 {
                    each(&|d| d.get_tree("tree").get_meta(node)?.insert("title", v));
                } else {
                    each(&|d| {
                        let meta = d.get_tree("tree").get_meta(node)?;
                        let text = match meta
                            .get_child_handler("t")
                            .ok()
                            .and_then(|h| h.into_text().ok())
                        {
                            Some(text) => text,
                            None => meta.insert_container("t", TextHandler::new_detached())?,
                        };
                        text.insert(0, "n", PosType::Unicode)
                    });
                }
            }
        }
        97 => {
            // A plain text under a mergeable map. Deleting the map's key
            // hides it; ensuring the map again brings it back with its id.
            // Only the collaborators hide and restore the map. (A step of
            // this peer that writes the marker key trips the undo log's
            // verification on its own, with or without dropping: the
            // recorded inverse and the checkout name different ops for the
            // deleted key.)
            let text_in = |d: &LoroDoc| {
                d.get_map("map")
                    .get_child_handler("box")
                    .ok()?
                    .into_map()
                    .ok()?
                    .get_child_handler("t")
                    .ok()?
                    .into_text()
                    .ok()
            };
            let local = docs.len() > 1;
            if local || rng.next(3) == 0 {
                each(&|d| match text_in(d) {
                    Some(text) => text.insert(0, "m", PosType::Unicode),
                    None => Ok(()),
                });
            } else if rng.next(2) == 0 {
                each(&|d| d.get_map("map").delete("box"));
            } else {
                each(&|d| {
                    let holder = d.get_map("map").ensure_mergeable_map("box")?;
                    if holder.get_child_handler("t").is_err() {
                        holder.insert_container("t", TextHandler::new_detached())?;
                    }
                    Ok(())
                });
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

/// Two replicas of one peer get the same edits and the same imports from two
/// collaborators. One manager drops dead steps, the other keeps every step.
/// "Press until something happens" must leave both replicas the same.
/// Returns how many steps were dropped, and the calls that changed nothing
/// (dropping manager, keeping manager).
fn compare_with_a_manager_that_keeps_every_step(
    seeds: std::ops::Range<u64>,
    hidden: bool,
) -> (usize, (usize, usize)) {
    let mut dropped = 0;
    let mut idle_calls = (0, 0);
    for seed in seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let a = LoroDoc::new_auto_commit();
        let kept = LoroDoc::new_auto_commit();
        let b = LoroDoc::new_auto_commit();
        let c = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        kept.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        c.set_peer_id(3).unwrap();
        // Every root is visible on every replica from the start (an
        // acquired handle shows an empty root).
        for doc in [&a, &kept, &b, &c] {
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
                "seed {seed} hidden {hidden}: {what}"
            );
            assert_eq!(
                a.oplog_vv(),
                kept.oplog_vv(),
                "seed {seed} hidden {hidden}: {what}"
            );
            assert_eq!(
                a.get_text("text").get_richtext_value(),
                kept.get_text("text").get_richtext_value(),
                "seed {seed} hidden {hidden}: {what}"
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
                        random_edit(&[&a, &kept], &mut rng, hidden);
                        a.commit_then_renew();
                        kept.commit_then_renew();
                    }
                    if grouped {
                        ua.group_end();
                        ukept.group_end();
                    }
                }
                4..=6 => {
                    // A collaborator edits, sometimes without having seen
                    // this peer's latest ops or the other collaborator's:
                    // one deletes a node, the other's concurrent move brings
                    // it back.
                    let r = if rng.next(3) == 0 { &c } else { &b };
                    if rng.next(3) != 0 {
                        send(&a, r);
                    }
                    for _ in 0..1 + rng.next(3) {
                        random_edit(&[r], &mut rng, hidden);
                    }
                    r.commit_then_renew();
                    send(r, &a);
                    send(r, &kept);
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
        for (from, to) in [(&a, &b), (&c, &b), (&b, &a), (&b, &c)] {
            send(from, to);
        }
        assert_eq!(a.get_deep_value(), b.get_deep_value(), "seed {seed}");
        assert_eq!(a.get_deep_value(), c.get_deep_value(), "seed {seed}");
        dropped += ua.dropped_dead_steps();
        assert_eq!(ukept.dropped_dead_steps(), 0);
    }
    (dropped, idle_calls)
}

/// If the dropping manager ever dropped a step that still had an effect, the
/// keeping manager would undo it and the two documents would differ. And the
/// dropping manager spares its user the calls that do nothing.
#[test]
fn dropping_dead_steps_is_the_same_as_consuming_them() {
    let (dropped, idle_calls) = compare_with_a_manager_that_keeps_every_step(0..400, false);
    println!("dropped {dropped} steps; idle calls (dropping, keeping): {idle_calls:?}");
    assert!(dropped > 100, "only {dropped} steps were dropped");
    assert!(
        idle_calls.0 * 4 < idle_calls.1,
        "idle calls: {idle_calls:?}"
    );
}

/// The same on edits of containers that are hidden and come back: a step
/// inside one must survive the time its container is away.
#[test]
fn steps_in_hidden_containers_survive_until_the_container_is_back() {
    let (dropped, idle_calls) = compare_with_a_manager_that_keeps_every_step(0..400, true);
    println!("dropped {dropped} steps; idle calls (dropping, keeping): {idle_calls:?}");
    assert!(dropped > 20, "only {dropped} steps were dropped");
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

/// Events on a movable list do not name elements. The watch looks at the
/// elements the step touched: other peers' edits elsewhere in the list judge
/// nothing, and edits of the step's element that leave the step alive ask
/// for the judge a bounded number of times.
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
    // The step sets the last element: other peers' moves of it leave the
    // value this peer's.
    a.get_movable_list("mlist").set(599, -1).unwrap();
    a.commit_then_renew();
    send(&a, &b);

    JUDGED.with(|n| n.set(0));
    for _ in 0..300 {
        b.get_movable_list("mlist").delete(0, 1).unwrap();
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(undo.undo_count(), 1);
    // The first event reads the step once.
    assert!(
        JUDGED.with(|n| n.get()) <= 1,
        "{}",
        JUDGED.with(|n| n.get())
    );

    JUDGED.with(|n| n.set(0));
    for i in 0..200 {
        let list = b.get_movable_list("mlist");
        let last = list.len() - 1;
        if i % 2 == 0 {
            list.mov(last, 0).unwrap();
        } else {
            list.mov(0, last).unwrap();
        }
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(undo.undo_count(), 1, "the value is still this peer's");
    let judged = JUDGED.with(|n| n.get());
    assert!(judged <= 64, "{judged}");
    assert!(undo.undo().unwrap());
}

/// When other peers keep changing a step's element without killing it, the
/// watch stops asking for the judge on import. `can_undo` can then be stale,
/// but an undo judges first and performs a step that has an effect.
#[test]
fn undo_judges_a_step_the_watch_gave_up_on() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    for i in 0..10 {
        a.get_movable_list("mlist").insert(i, i as i64).unwrap();
    }
    a.commit_then_renew();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_map("map").insert("base", 1).unwrap();
    a.commit_then_renew();
    a.get_movable_list("mlist").set(9, -1).unwrap();
    a.commit_then_renew();
    send(&a, &b);
    // More moves of the element than the watch asks the judge about.
    for i in 0..80 {
        let list = b.get_movable_list("mlist");
        if i % 2 == 0 {
            list.mov(9, 0).unwrap();
        } else {
            list.mov(0, 9).unwrap();
        }
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(undo.undo_count(), 2);
    // Now the collaborator's value decides the element: the step is dead,
    // and no import says so any more.
    b.get_movable_list("mlist").set(9, -2).unwrap();
    b.commit_then_renew();
    send(&b, &a);
    assert_eq!(undo.undo_count(), 2);
    assert!(undo.undo().unwrap());
    assert!(a.get_map("map").get("base").is_none());
    assert!(!undo.can_undo());
}

/// One remote change judges a bounded number of steps, however many it
/// killed; the next ones go on, and an undo finishes.
#[test]
fn one_import_judges_a_bounded_number_of_steps() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    for i in 0..1000 {
        a.get_text("text").insert(i, "x", PosType::Unicode).unwrap();
        a.commit_then_renew();
    }
    send(&a, &b);
    b.get_text("text")
        .delete(0, 1000, PosType::Unicode)
        .unwrap();
    b.commit_then_renew();
    JUDGED.with(|n| n.set(0));
    send(&b, &a);
    let per_event = dead_steps::MAX_JUDGED_STEPS_PER_EVENT;
    assert_eq!(JUDGED.with(|n| n.get()), per_event);
    assert_eq!(undo.undo_count(), 1000 - per_event);
    for round in 2..=5 {
        b.get_map("map").insert("k", round as i64).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        assert_eq!(undo.undo_count(), 1000 - round * per_event);
    }
    assert!(!undo.undo().unwrap());
    assert_eq!(undo.undo_count(), 0);
}

/// A step is only judged when its recorded inverse still fits in the bytes
/// the remote change has left: two steps of about 40 KiB each are not both
/// judged by one import (the budget is 64 KiB).
#[test]
fn the_byte_budget_is_checked_before_a_step_is_judged() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let big = "x".repeat(40_000);
    a.get_map("map").insert("k1", big.as_str()).unwrap();
    a.get_map("map").insert("k2", big.as_str()).unwrap();
    a.commit_then_renew();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    // Each step's inverse holds the 40 KiB value it replaced.
    for key in ["k1", "k2"] {
        a.get_map("map").insert(key, 1).unwrap();
        a.commit_then_renew();
    }
    assert!(undo.used_bytes() > 80_000);
    send(&a, &b);
    b.get_map("map").insert("k1", 2).unwrap();
    b.get_map("map").insert("k2", 2).unwrap();
    b.commit_then_renew();
    JUDGED.with(|n| n.set(0));
    send(&b, &a);
    // Both steps are dead; the second one's inverse does not fit any more.
    assert_eq!(JUDGED.with(|n| n.get()), 1);
    assert_eq!(undo.undo_count(), 1);
    // The next remote change that reaches the manager goes on.
    b.get_map("other").insert("k", 1).unwrap();
    b.commit_then_renew();
    send(&b, &a);
    assert_eq!(JUDGED.with(|n| n.get()), 2);
    assert_eq!(undo.undo_count(), 0);
}

/// The budget is one per remote change for all undo managers of the
/// document, not one per manager.
#[test]
fn all_managers_of_a_document_share_one_budget_per_import() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let managers: Vec<_> = (0..8)
        .map(|_| {
            let undo = UndoManager::new(&a);
            undo.set_merge_interval(0);
            undo
        })
        .collect();
    for i in 0..100 {
        a.get_text("text").insert(i, "x", PosType::Unicode).unwrap();
        a.commit_then_renew();
    }
    send(&a, &b);
    b.get_text("text").delete(0, 100, PosType::Unicode).unwrap();
    b.commit_then_renew();
    JUDGED.with(|n| n.set(0));
    send(&b, &a);
    let per_event = dead_steps::MAX_JUDGED_STEPS_PER_EVENT;
    assert_eq!(JUDGED.with(|n| n.get()), per_event);
    let dropped: usize = managers.iter().map(|m| m.dropped_dead_steps()).sum();
    assert_eq!(dropped, per_event);
    // Each manager finishes its own stack when it is used.
    for undo in &managers {
        assert!(!undo.undo().unwrap());
        assert!(!undo.can_undo());
    }
}

/// Two managers judge at the same time (`resume()` on two threads): the
/// document's dead-container cache is as usable afterwards as without any
/// manager. (A switch that the dry run turned off and on again was left off
/// by such a race.)
#[test]
fn concurrent_judges_leave_the_dead_container_cache_usable() {
    let run = |managers: usize| {
        let a = LoroDoc::new_auto_commit();
        let b = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        let managers: Vec<_> = (0..managers)
            .map(|_| {
                let undo = UndoManager::new(&a);
                undo.set_merge_interval(0);
                undo
            })
            .collect();
        let texts: Vec<_> = ["x", "y"]
            .into_iter()
            .map(|key| {
                let text = a
                    .get_map("map")
                    .insert_container(key, TextHandler::new_detached())
                    .unwrap();
                a.commit_then_renew();
                text.insert(0, "mine", PosType::Unicode).unwrap();
                a.commit_then_renew();
                text
            })
            .collect();
        send(&a, &b);
        // The changes arrive while the document is detached: the managers
        // learn of them, and judge, in `resume()`.
        for undo in &managers {
            undo.pause();
        }
        a.detach();
        b.get_map("map").insert("x", 0).unwrap();
        b.get_map("map").insert("y", 0).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        a.checkout_to_latest();
        let barrier = std::sync::Barrier::new(managers.len().max(1));
        let managers: Vec<UndoManager> = std::thread::scope(|scope| {
            let handles: Vec<_> = managers
                .into_iter()
                .map(|undo| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        undo.resume();
                        undo
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(!a.is_detached(), "a resume left the document detached");
        let after_judging = a.state.lock().dead_cache_len();
        // Ordinary queries cache what they find.
        for text in &texts {
            assert!(text.is_deleted());
        }
        let after_queries = a.state.lock().dead_cache_len();
        let left: Vec<_> = managers.iter().map(|m| m.undo_count()).collect();
        (after_judging, after_queries, left)
    };
    let (plain_before, plain_after, _) = run(0);
    assert!(plain_after > plain_before);
    for round in 0..24 {
        let (before, after, left) = run(2);
        assert_eq!(
            (before, after),
            (plain_before, plain_after),
            "round {round}"
        );
        // Both managers caught up and dropped their four dead steps.
        assert_eq!(left, vec![0, 0], "round {round}");
    }
}

/// Judging is a dry run: it adds nothing to the document's dead-container
/// cache. Two replicas get the same edits and imports; only one has an undo
/// manager, whose steps are judged when their container goes away.
#[test]
fn judging_leaves_the_dead_container_cache_alone() {
    let run = |with_manager: bool| {
        let a = LoroDoc::new_auto_commit();
        let b = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        let undo = with_manager.then(|| {
            let undo = UndoManager::new(&a);
            undo.set_merge_interval(0);
            undo
        });
        let tree = a.get_tree("tree");
        let node = tree.create(TreeParentId::Root).unwrap();
        for (i, key) in ["z", "y", "x"].into_iter().enumerate() {
            // A text under a tree node, under a list, and under a map key
            // (the last one's steps are on top).
            let text = match i {
                0 => tree
                    .get_meta(node)
                    .unwrap()
                    .insert_container(key, TextHandler::new_detached())
                    .unwrap(),
                1 => a
                    .get_list("list")
                    .insert_container(0, TextHandler::new_detached())
                    .unwrap(),
                _ => a
                    .get_map("map")
                    .insert_container(key, TextHandler::new_detached())
                    .unwrap(),
            };
            a.commit_then_renew();
            text.insert(0, "mine", PosType::Unicode).unwrap();
            a.commit_then_renew();
        }
        send(&a, &b);
        b.get_map("map").insert("x", 0).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        b.get_list("list").delete(0, 1).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        b.get_tree("tree").delete(node).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        let cached = a.state.lock().dead_cache_len();
        (
            cached,
            undo.map(|u| (u.undo_count(), u.dropped_dead_steps())),
        )
    };
    let (plain, _) = run(false);
    let (managed, stacks) = run(true);
    assert_eq!(managed, plain);
    // The manager did judge: the steps in the removed map and list children
    // are gone, the ones under the deleted tree node (which a move can bring
    // back) stay.
    assert_eq!(stacks, Some((2, 4)));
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
