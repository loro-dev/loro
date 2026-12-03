//! What skipping dead undo steps costs
//! (context/undo-history-boundaries.md, "Dead steps are skipped").
//!
//! `cargo run --release -p loro --example undo_dead_steps_bench`
//!
//! - One `undo()` with N steps on top that would change nothing: it skips
//!   them all and performs the step below.
//! - Imports with an undo manager attached, which skipping does not touch:
//!   each scenario builds a document, records a few undo steps, and imports
//!   small updates of a collaborator one by one. Printed: microseconds per
//!   import without an undo manager and with one.
//!
//! Only public API is used, so the same file runs on a build without
//! skipping for comparison.
use std::time::Instant;

use loro::{ExportMode, LoroDoc, TreeID, UndoManager};

const RUNS: usize = 3;

fn doc(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc
}

fn load(peer: u64, snapshot: &[u8]) -> LoroDoc {
    let doc = doc(peer);
    doc.import(snapshot).unwrap();
    doc
}

/// A scenario: `base` builds the shared document, `steps` are this peer's
/// recorded edits, `remote` makes the collaborator's `n`-th small edit.
struct Scenario {
    name: &'static str,
    updates: usize,
    base: fn(&LoroDoc),
    steps: fn(&LoroDoc),
    remote: fn(&LoroDoc, usize),
}

/// Microseconds per import: (without a manager, with one), best of `RUNS`,
/// and how many undo steps were left with a manager.
fn run(s: &Scenario) -> (f64, f64, usize) {
    let base = {
        let d = doc(9);
        (s.base)(&d);
        d.commit();
        d.export(ExportMode::Snapshot).unwrap()
    };
    // The collaborator's updates, made once: this peer's steps are the same
    // ops in every run.
    let updates = {
        let a = load(1, &base);
        (s.steps)(&a);
        a.commit();
        let b = load(2, &base);
        b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
            .unwrap();
        let mut updates = Vec::with_capacity(s.updates);
        for n in 0..s.updates {
            let from = b.oplog_vv();
            (s.remote)(&b, n);
            b.commit();
            updates.push(b.export(ExportMode::updates(&from)).unwrap());
        }
        updates
    };
    let mut best = [f64::MAX; 2];
    let mut left = 0;
    for _ in 0..RUNS {
        for with_manager in [false, true] {
            let a = load(1, &base);
            let manager = with_manager.then(|| {
                let mut m = UndoManager::new(&a);
                m.set_merge_interval(0);
                m
            });
            (s.steps)(&a);
            a.commit();
            let start = Instant::now();
            for update in &updates {
                a.import(update).unwrap();
            }
            let us = start.elapsed().as_secs_f64() * 1e6 / updates.len() as f64;
            let slot = &mut best[with_manager as usize];
            *slot = slot.min(us);
            if let Some(m) = &manager {
                left = m.undo_count();
            }
        }
    }
    (best[0], best[1], left)
}

fn step(doc: &LoroDoc, f: impl FnOnce(&LoroDoc)) {
    f(doc);
    doc.commit();
}

/// The nodes of the base document (500 parents, each followed by its 99
/// children), in creation order.
fn nodes(doc: &LoroDoc) -> Vec<TreeID> {
    let mut nodes: Vec<TreeID> = doc
        .get_tree("tree")
        .nodes()
        .into_iter()
        .filter(|n| n.peer == 9)
        .collect();
    nodes.sort_by_key(|n| n.counter);
    nodes
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "text 10k chars, 50 typed steps; remote types and deletes all over",
            updates: 2000,
            base: |d| {
                d.get_text("t")
                    .insert(0, &"lorem ipsum ".repeat(834))
                    .unwrap()
            },
            steps: |d| {
                for i in 0..50 {
                    step(d, |d| {
                        let t = d.get_text("t");
                        t.insert(i * 197 % t.len_unicode(), "word").unwrap();
                    });
                }
            },
            remote: |d, n| {
                let t = d.get_text("t");
                let len = t.len_unicode();
                if n % 2 == 0 {
                    t.insert(n * 31 % len, "x").unwrap();
                } else {
                    t.delete(n * 17 % len, 1).unwrap();
                }
            },
        },
        Scenario {
            name: "text: the top step typed 5000 chars; remote deletes inside it",
            updates: 2000,
            base: |d| {
                d.get_text("t")
                    .insert(0, &"lorem ipsum ".repeat(834))
                    .unwrap()
            },
            steps: |d| d.get_text("t").insert(100, &"y".repeat(5000)).unwrap(),
            remote: |d, n| d.get_text("t").delete(100 + n * 7 % 2000, 1).unwrap(),
        },
        Scenario {
            name: "list of 100k; the top step inserted 10 items; remote inserts and deletes",
            updates: 2000,
            base: |d| {
                let l = d.get_list("l");
                for i in 0..100_000 {
                    l.push(i).unwrap();
                }
            },
            steps: |d| {
                for i in 0..10 {
                    d.get_list("l").insert(50_000 + i, -1).unwrap();
                }
            },
            remote: |d, n| {
                let l = d.get_list("l");
                if n % 2 == 0 {
                    l.insert(n * 37 % l.len(), 0).unwrap();
                } else {
                    l.delete(n * 91 % l.len(), 1).unwrap();
                }
            },
        },
        Scenario {
            name: "text of 1M chars with 10k marks; remote types and deletes",
            updates: 500,
            base: |d| {
                let t = d.get_text("t");
                t.insert(0, &"0123456789".repeat(100_000)).unwrap();
                for i in 0..10_000 {
                    t.mark(i * 100..i * 100 + 10, "bold", true).unwrap();
                }
            },
            steps: |d| d.get_text("t").insert(500_000, "hello").unwrap(),
            remote: |d, n| {
                let t = d.get_text("t");
                if n % 2 == 0 {
                    t.insert(n * 7919 % 900_000, "x").unwrap();
                } else {
                    t.delete(n * 7919 % 900_000, 1).unwrap();
                }
            },
        },
        Scenario {
            name: "tree of 50k nodes; the top step moved a node; remote moves, creates, deletes",
            updates: 1000,
            base: |d| {
                let tree = d.get_tree("tree");
                for _ in 0..500 {
                    let parent = tree.create(None).unwrap();
                    for _ in 0..99 {
                        tree.create(parent).unwrap();
                    }
                }
            },
            steps: |d| {
                let nodes = nodes(d);
                d.get_tree("tree").mov(nodes[1], nodes[100]).unwrap();
            },
            remote: |d, n| {
                let tree = d.get_tree("tree");
                let nodes = nodes(d);
                // A child and a parent away from the step's nodes.
                let leaf = nodes[(2 + n * 13 % 400) * 100 + 1 + n % 98];
                let parent = nodes[(402 + n % 90) * 100];
                let gone = tree.is_node_deleted(&leaf).unwrap();
                match n % 3 {
                    0 if !gone => tree.mov(leaf, parent).unwrap(),
                    2 if !gone => tree.delete(leaf).unwrap(),
                    _ => {
                        tree.create(parent).unwrap();
                    }
                }
            },
        },
        Scenario {
            name: "map: the top step set 20 keys; remote writes other keys of the map",
            updates: 2000,
            base: |d| {
                for i in 0..1000 {
                    d.get_map("m").insert(&format!("k{i}"), i).unwrap();
                }
            },
            steps: |d| {
                for i in 0..20 {
                    d.get_map("m").insert(&format!("mine{i}"), i).unwrap();
                }
            },
            remote: |d, n| {
                d.get_map("m")
                    .insert(&format!("k{}", n % 1000), -1)
                    .unwrap()
            },
        },
        Scenario {
            name: "movable list of 10k; the top step moved an item; remote moves and deletes",
            updates: 2000,
            base: |d| {
                let l = d.get_movable_list("ml");
                for i in 0..10_000 {
                    l.push(i).unwrap();
                }
            },
            steps: |d| d.get_movable_list("ml").mov(5, 5000).unwrap(),
            remote: |d, n| {
                let l = d.get_movable_list("ml");
                if n % 2 == 0 {
                    l.mov(n * 37 % 4000, 6000 + n % 1000).unwrap();
                } else {
                    l.delete(6000 + n % 1000, 1).unwrap();
                }
            },
        },
    ]
}

/// 10k containers an undo recreated (the manager's remap has 10k entries),
/// then a collaborator edits the copies.
fn remaps() -> (f64, usize) {
    let mut best = f64::MAX;
    let mut left = 0;
    for _ in 0..RUNS {
        let a = doc(1);
        let mut undo = UndoManager::new(&a);
        undo.set_merge_interval(0);
        let list = a.get_list("l");
        for i in 0..10_000 {
            let child = list.insert_container(i, loro::LoroMap::new()).unwrap();
            child.insert("v", i as i64).unwrap();
        }
        a.commit();
        let first = list
            .get(0)
            .unwrap()
            .into_container()
            .unwrap()
            .into_map()
            .unwrap();
        first.insert("v", -1).unwrap();
        a.commit();
        list.delete(0, 10_000).unwrap();
        a.commit();
        assert!(undo.undo().unwrap());
        let b = doc(2);
        b.import(&a.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let mut updates = Vec::new();
        for n in 0..1000 {
            let from = b.oplog_vv();
            let child = b.get_list("l").get(1 + n * 7 % 9_000).unwrap();
            child
                .into_container()
                .unwrap()
                .into_map()
                .unwrap()
                .insert("v", -2)
                .unwrap();
            b.commit();
            updates.push(b.export(ExportMode::updates(&from)).unwrap());
        }
        let start = Instant::now();
        for update in &updates {
            a.import(update).unwrap();
        }
        best = best.min(start.elapsed().as_secs_f64() * 1e6 / updates.len() as f64);
        left = undo.undo_count();
    }
    (best, left)
}

/// Imports that change nothing visible (moves that lose to this peer's), on
/// a document with `history_ops` unrelated ops. Returns microseconds per
/// import, and for the undo after one such import and after 40 in a row
/// (more than the 32 versions the state remembers, so that undo reads the
/// stretch from history).
fn invisible(history_ops: usize) -> (f64, f64, f64) {
    const N: usize = 100_000;
    let a = doc(2);
    let list = a.get_movable_list("list");
    for i in 0..N {
        list.push(i as i64).unwrap();
    }
    a.commit();
    let other = a.get_map("other");
    for commit in 0..history_ops / 1_000 {
        for k in 0..1_000 {
            other.insert("name", (commit * 1_000 + k) as i64).unwrap();
        }
        a.commit();
    }
    let b = doc(1);
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let mut undo = UndoManager::new(&a);
    undo.set_merge_interval(0);

    let sync_b = |a: &LoroDoc, b: &LoroDoc| {
        b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
            .unwrap();
    };
    let mut imports = Vec::new();
    let mut undos = Vec::new();
    for round in 0..21 {
        sync_b(&a, &b);
        let from = round * 10;
        list.mov(from, N - 1).unwrap();
        a.commit();
        let from_b = b.oplog_vv();
        b.get_movable_list("list").mov(from, N / 2).unwrap();
        b.commit();
        let update = b.export(ExportMode::updates(&from_b)).unwrap();
        let start = Instant::now();
        a.import(&update).unwrap();
        imports.push(start.elapsed().as_secs_f64() * 1e6);
        let start = Instant::now();
        assert!(undo.undo().unwrap());
        undos.push(start.elapsed().as_secs_f64() * 1e6);
    }
    // 40 losing moves in a row: this peer moves the element 50 times (the
    // last move has the highest lamport), the collaborator 40 times from the
    // version before them.
    sync_b(&a, &b);
    for i in 0..50 {
        list.mov(1000 + i, 1001 + i).unwrap();
        a.commit();
    }
    let mut updates = Vec::new();
    for i in 0..40 {
        let from_b = b.oplog_vv();
        b.get_movable_list("list").mov(1000, 2000 + i).unwrap();
        b.commit();
        updates.push(b.export(ExportMode::updates(&from_b)).unwrap());
    }
    for update in &updates {
        a.import(update).unwrap();
    }
    let start = Instant::now();
    assert!(undo.undo().unwrap());
    let after_40 = start.elapsed().as_secs_f64() * 1e6;
    imports.sort_by(|x, y| x.total_cmp(y));
    undos.sort_by(|x, y| x.total_cmp(y));
    (imports[imports.len() / 2], undos[undos.len() / 2], after_40)
}

/// `n` steps with no effect on top of one that has an effect: this peer
/// typed `n` characters, one step each, and the collaborator deleted them
/// all. Returns the median milliseconds of the import that kills them and of
/// the undo after it, how many steps the import left on the stack, and how
/// many that undo left.
fn dead_on_top(n: usize) -> (f64, f64, usize, usize) {
    let mut imports = Vec::new();
    let mut undos = Vec::new();
    let mut left = (0, 0);
    for _ in 0..7 {
        let a = doc(1);
        let mut undo = UndoManager::new(&a);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(n + 1);
        a.get_map("m").insert("base", 1).unwrap();
        a.commit();
        for i in 0..n {
            a.get_text("t").insert(i, "x").unwrap();
            a.commit();
        }
        let b = doc(2);
        b.import(&a.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let from = b.oplog_vv();
        b.get_text("t").delete(0, n).unwrap();
        b.commit();
        let update = b.export(ExportMode::updates(&from)).unwrap();
        let start = Instant::now();
        a.import(&update).unwrap();
        imports.push(start.elapsed().as_secs_f64() * 1e3);
        left.0 = undo.undo_count();
        let start = Instant::now();
        let _ = undo.undo().unwrap();
        undos.push(start.elapsed().as_secs_f64() * 1e3);
        left.1 = undo.undo_count();
    }
    imports.sort_by(|x, y| x.total_cmp(y));
    undos.sort_by(|x, y| x.total_cmp(y));
    (
        imports[imports.len() / 2],
        undos[undos.len() / 2],
        left.0,
        left.1,
    )
}

fn main() {
    for n in [100, 1_000, 10_000] {
        let (import, undo, after_import, after_undo) = dead_on_top(n);
        println!(
            "{n} dead steps on top: the import that kills them {import:.3} ms (median), \
             {after_import} steps on the stack after it; one undo {undo:.3} ms, \
             {after_undo} steps left"
        );
    }
    println!("us per import: no manager | with manager | undo steps left");
    for s in scenarios() {
        let (plain, managed, left) = run(&s);
        println!("{plain:>9.2} | {managed:>9.2} | {left:>3} | {}", s.name);
    }
    let (us, left) = remaps();
    println!("      n/a | {us:>9.2} | {left:>3} | 10k recreated containers (remaps); remote edits the copies");
    for history_ops in [0, 1_200_000] {
        let (import, undo, after_40) = invisible(history_ops);
        println!(
            "invisible imports, {history_ops} history ops: import {import:.1} us (median), \
             undo after one {undo:.1} us (median), undo after 40 in a row {after_40:.1} us"
        );
    }
}
