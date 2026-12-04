//! Tests of `dead_steps`: a manager that skips dead steps against one that
//! performs every step.
//!
//! Skipping a step must be the same as `undo()` performing it with `false`:
//! if a manager ever skipped a step that still had an effect, the manager
//! that performs every step would undo it and the two documents would differ.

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
/// collaborators. One manager skips dead steps, the other performs every
/// step. "Press until something happens" must leave both replicas the same.
/// Returns how many steps were skipped, and the calls that changed nothing
/// (skipping manager, the other one).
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
        ukept.set_skip_dead_steps(false);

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
            // What the other manager has left changes nothing.
            idle_calls.1 += until_effect(&ukept, redo);
            same(&format!("drained redo={redo}"));
        }
        for (from, to) in [(&a, &b), (&c, &b), (&b, &a), (&b, &c)] {
            send(from, to);
        }
        assert_eq!(a.get_deep_value(), b.get_deep_value(), "seed {seed}");
        assert_eq!(a.get_deep_value(), c.get_deep_value(), "seed {seed}");
        dropped += ua.skipped_dead_steps();
        assert_eq!(ukept.skipped_dead_steps(), 0);
    }
    (dropped, idle_calls)
}

/// If the skipping manager ever skipped a step that still had an effect, the
/// manager that performs every step would undo it and the two documents
/// would differ. And the skipping manager spares its user the calls that do
/// nothing.
#[test]
fn skipping_dead_steps_is_the_same_as_performing_them() {
    let (skipped, idle_calls) = compare_with_a_manager_that_keeps_every_step(0..400, false);
    println!("skipped {skipped} steps; idle calls (skipping, performing all): {idle_calls:?}");
    assert!(skipped > 100, "only {skipped} steps were skipped");
    assert!(
        idle_calls.0 * 2 < idle_calls.1,
        "idle calls: {idle_calls:?}"
    );
}

/// The same on edits of containers that are hidden and come back: a step
/// inside one must not be skipped while its container is away.
#[test]
fn steps_in_hidden_containers_are_not_skipped() {
    let (skipped, idle_calls) = compare_with_a_manager_that_keeps_every_step(0..400, true);
    println!("skipped {skipped} steps; idle calls (skipping, performing all): {idle_calls:?}");
    assert!(skipped > 20, "only {skipped} steps were skipped");
}

/// Nothing is judged when a remote change arrives: an import with an undo
/// manager attached does what it did before, and the stacks keep their dead
/// steps until an undo/redo looks at them.
#[test]
fn imports_judge_nothing() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_map("map").insert("base", 1).unwrap();
    a.commit_then_renew();
    for i in 0..50 {
        a.get_text("text").insert(i, "x", PosType::Unicode).unwrap();
        a.commit_then_renew();
    }
    send(&a, &b);
    JUDGED.with(|n| n.set(0));
    for _ in 0..50 {
        b.get_text("text").delete(0, 1, PosType::Unicode).unwrap();
        b.commit_then_renew();
        send(&b, &a);
    }
    assert_eq!(JUDGED.with(|n| n.get()), 0);
    assert_eq!(undo.undo_count(), 51);
    assert!(undo.can_undo());

    // One call looks at the 50 dead steps and at the one it performs.
    assert!(undo.undo().unwrap());
    assert_eq!(JUDGED.with(|n| n.get()), 51);
    assert_eq!(undo.skipped_dead_steps(), 50);
    assert!(a.get_map("map").get("base").is_none());
    assert!(!undo.can_undo());
    assert_eq!(undo.redo_count(), 1);
}

/// A step whose inverse is large is not judged, so it is never skipped: undo
/// performs it, and returns `false` when it wrote nothing.
#[test]
fn a_large_step_is_not_skipped() {
    let a = LoroDoc::new_auto_commit();
    let b = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_map("base").insert("k", 1).unwrap();
    a.commit_then_renew();
    for i in 0..3000 {
        a.get_map("map")
            .insert(&format!("key{i}"), i as i64)
            .unwrap();
    }
    a.commit_then_renew();
    send(&a, &b);
    for i in 0..3000 {
        b.get_map("map").insert(&format!("key{i}"), -1).unwrap();
    }
    b.commit_then_renew();
    send(&b, &a);
    // Every key is another peer's now, but the step is too large to judge.
    assert!(!undo.undo().unwrap());
    assert_eq!(undo.skipped_dead_steps(), 0);
    assert_eq!(undo.undo_count(), 1);
    assert!(a.get_map("base").get("k").is_some());
    assert!(undo.undo().unwrap());
    assert!(a.get_map("base").get("k").is_none());
}

/// `resume()` reads what the manager missed by checking the document out and
/// back. Two managers resumed on two threads must not leave the document
/// detached (the second read used to start between the first one's release
/// of the transaction lock and its re-attaching).
#[test]
fn concurrent_resumes_leave_the_document_attached() {
    for round in 0..24 {
        let a = LoroDoc::new_auto_commit();
        let b = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        let managers: Vec<_> = (0..2)
            .map(|_| {
                let undo = UndoManager::new(&a);
                undo.set_merge_interval(0);
                undo
            })
            .collect();
        a.get_text("text")
            .insert(0, "mine", PosType::Unicode)
            .unwrap();
        a.commit_then_renew();
        send(&a, &b);
        for undo in &managers {
            undo.pause();
        }
        a.detach();
        b.get_text("text").delete(0, 4, PosType::Unicode).unwrap();
        b.commit_then_renew();
        send(&b, &a);
        a.checkout_to_latest();
        let barrier = std::sync::Barrier::new(managers.len());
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
        assert!(!a.is_detached(), "round {round}");
        // Both caught up: the step is dead for each, and skipped.
        for undo in &managers {
            assert!(!undo.undo().unwrap(), "round {round}");
            assert_eq!(undo.skipped_dead_steps(), 1, "round {round}");
        }
    }
}

/// Runs the judge alone on the top undo step of `undo`, as an undo call does
/// before it picks its step, and applies nothing. Returns whether the step
/// is dead.
fn judge_top(undo: &UndoManager) -> bool {
    let (item, later) = {
        let lock = undo.inner.lock();
        let inner = lock.borrow();
        let (items, recorded) = inner
            .undo_stack
            .stack
            .iter()
            .rev()
            .find(|(items, _)| !items.is_empty())
            .expect("a step on the undo stack");
        let later = recorded.lock().clone();
        (items.back().unwrap().clone(), later)
    };
    dead_steps::dead_step_inverse(
        &undo.doc,
        IdSpan {
            peer: undo.peer(),
            counter: item.span,
        },
        item.inverse.as_deref().expect("a recorded step"),
        &later,
        &undo.container_remap.lock(),
        &undo.element_remap.lock(),
    )
    .is_some()
}

/// What a dry run must leave as it found it: the document, its versions,
/// the dead-container cache (as a whole and for the containers of interest),
/// the arena, the history caches and the diff calculators, the loaded state,
/// and the manager's stacks.
#[derive(Debug, PartialEq)]
struct Untouched {
    value: LoroValue,
    state: Frontiers,
    oplog: crate::VersionVector,
    dead_cache_len: usize,
    dead_cache_entries: Vec<Option<bool>>,
    /// How many containers the arena has registered, and how many of them
    /// have a known parent.
    registered: (usize, usize),
    arena_bytes: usize,
    history_cache_bytes: usize,
    diff_calc_bytes: usize,
    dag_bytes: usize,
    change_cache_bytes: usize,
    state_bytes: usize,
    value_cache_bytes: usize,
    undo_bytes: usize,
    stacks: (usize, usize),
    diff_calcs: usize,
}

impl Untouched {
    fn of(doc: &LoroDoc, undo: &UndoManager, containers: &[ContainerID]) -> Self {
        // Nothing here loads or caches anything itself, except the deep
        // value, which is read last.
        let stats = doc.memory_stats();
        let (dead_cache_len, dead_cache_entries) = {
            let state = doc.state.lock();
            (
                state.dead_cache_len(),
                containers
                    .iter()
                    .map(|cid| {
                        doc.arena
                            .id_to_idx(cid)
                            .and_then(|idx| state.dead_cache_entry(idx))
                    })
                    .collect(),
            )
        };
        Self {
            state: doc.state_frontiers(),
            oplog: doc.oplog_vv(),
            dead_cache_len,
            dead_cache_entries,
            registered: (
                doc.arena.export_containers().len(),
                doc.arena
                    .export_parents()
                    .iter()
                    .filter(|p| p.is_some())
                    .count(),
            ),
            arena_bytes: stats.arena_bytes,
            history_cache_bytes: stats.history_cache_bytes,
            diff_calc_bytes: stats.diff_calc_bytes,
            dag_bytes: stats.dag_bytes,
            change_cache_bytes: stats.change_cache_bytes,
            state_bytes: stats.state_bytes,
            value_cache_bytes: stats.value_cache_bytes,
            undo_bytes: stats.undo_bytes,
            stacks: (undo.undo_count(), undo.redo_count()),
            diff_calcs: crate::diff_calc::DIFF_CALCS.with(|n| n.get()),
            value: doc.get_deep_value(),
        }
    }
}

/// The judge is a dry run: tried on its own, it leaves the document and its
/// caches as they were. In particular it adds nothing to the dead-container
/// cache, whether the step's container is gone for good (the step is dead),
/// only hidden (the step is kept), or alive.
#[test]
fn the_judge_alone_changes_no_cache() {
    // What this peer's step is, what the collaborator does to it, and
    // whether the step is dead then.
    type Edit = fn(&LoroDoc);
    let cases: [(&str, Edit, Edit, Edit, bool); 7] = [
        (
            "a key of a child map; the map's key is replaced",
            |d| {
                d.get_map("map")
                    .insert_container("child", crate::handler::MapHandler::new_detached())
                    .unwrap();
            },
            |d| {
                let child = d.get_map("map").get_child_handler("child").unwrap();
                child.into_map().unwrap().insert("k", 1).unwrap();
            },
            |d| d.get_map("map").insert("child", 0).unwrap(),
            true,
        ),
        (
            "a key of a child map; the list item that holds the map is deleted",
            |d| {
                d.get_list("list")
                    .insert_container(0, crate::handler::MapHandler::new_detached())
                    .unwrap();
            },
            |d| {
                let child = d.get_list("list").get_child_handler(0).unwrap();
                child.into_map().unwrap().insert("k", 1).unwrap();
            },
            |d| d.get_list("list").delete(0, 1).unwrap(),
            true,
        ),
        (
            "a key of a node's metadata; the node is deleted (hidden)",
            |d| {
                d.get_tree("tree").create(TreeParentId::Root).unwrap();
            },
            |d| {
                let tree = d.get_tree("tree");
                let node = live_nodes(d)[0];
                tree.get_meta(node).unwrap().insert("k", 1).unwrap();
            },
            |d| d.get_tree("tree").delete(live_nodes(d)[0]).unwrap(),
            false,
        ),
        (
            "text in a child text; the map's key is replaced",
            |d| {
                d.get_map("map")
                    .insert_container("child", TextHandler::new_detached())
                    .unwrap();
            },
            |d| {
                let child = d.get_map("map").get_child_handler("child").unwrap();
                child
                    .into_text()
                    .unwrap()
                    .insert(0, "mine", PosType::Unicode)
                    .unwrap();
            },
            |d| d.get_map("map").insert("child", 0).unwrap(),
            true,
        ),
        (
            "a movable-list set; the element is deleted",
            |d| d.get_movable_list("mlist").insert(0, 0).unwrap(),
            |d| d.get_movable_list("mlist").set(0, 1).unwrap(),
            |d| d.get_movable_list("mlist").delete(0, 1).unwrap(),
            true,
        ),
        (
            "a tree move; the collaborator moves the node again",
            |d| {
                let tree = d.get_tree("tree");
                let parent = tree.create(TreeParentId::Root).unwrap();
                tree.create(TreeParentId::Node(parent)).unwrap();
            },
            |d| {
                let nodes = live_nodes(d);
                d.get_tree("tree")
                    .mov(nodes[1], TreeParentId::Root)
                    .unwrap();
            },
            |d| {
                let nodes = live_nodes(d);
                d.get_tree("tree")
                    .mov(nodes[1], TreeParentId::Node(nodes[0]))
                    .unwrap();
            },
            true,
        ),
        (
            "a key of a root map; the collaborator writes another key",
            |d| d.get_map("map").insert("base", 0).unwrap(),
            |d| d.get_map("map").insert("k", 1).unwrap(),
            |d| d.get_map("map").insert("other", 1).unwrap(),
            false,
        ),
    ];
    for from_snapshot in [false, true] {
        for (name, base, mine, theirs, dead) in cases {
            let case = format!("{name}, from a snapshot: {from_snapshot}");
            let src = LoroDoc::new_auto_commit();
            src.set_peer_id(9).unwrap();
            base(&src);
            src.commit_then_renew();
            // This peer either made the base itself or opened it from a
            // snapshot, with its containers loaded lazily.
            let a = if from_snapshot {
                let a = LoroDoc::new_auto_commit();
                a.import(&src.export(ExportMode::Snapshot).unwrap())
                    .unwrap();
                a
            } else {
                src.fork()
            };
            a.set_peer_id(1).unwrap();
            let b = LoroDoc::new_auto_commit();
            b.set_peer_id(2).unwrap();
            send(&a, &b);
            let undo = UndoManager::new(&a);
            undo.set_merge_interval(0);
            mine(&a);
            a.commit_then_renew();
            send(&a, &b);
            theirs(&b);
            b.commit_then_renew();
            send(&b, &a);
            assert_eq!(undo.undo_count(), 1, "{case}");

            // Every container the document knows of.
            let containers = a.arena.export_containers();
            let before = Untouched::of(&a, &undo, &containers);
            let verdict = judge_top(&undo);
            let after = Untouched::of(&a, &undo, &containers);
            assert_eq!(verdict, dead, "{case}");
            assert_eq!(after, before, "{case}");
            // Judging again changes nothing either, and the call that
            // follows does what the verdict says.
            assert_eq!(judge_top(&undo), dead, "{case}");
            assert_eq!(Untouched::of(&a, &undo, &containers), before, "{case}");
            let wrote = undo.undo().unwrap();
            assert_eq!(undo.skipped_dead_steps(), usize::from(dead), "{case}");
            if dead {
                assert!(!wrote, "{case}");
            }
        }
    }
}

thread_local! {
    /// How many times `dead_steps::dead_step_inverse` ran.
    pub(crate) static JUDGED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
