//! Undo and redo of tree edits on a document opened from a snapshot with a
//! long history (loro-dev/loro#1361): the time of each step, and whether it
//! left history caches or diff trackers behind (the step checked the document
//! out instead of using the inverse recorded at commit; see
//! context/undo-log.md). Run with
//! `cargo run -p loro --release --example undo_tree_bench [quick]`.
use loro::{ExportMode, LoroDoc, LoroTree, TreeID, TreeParentId, UndoManager};
use std::time::Instant;

fn ms(f: impl FnOnce()) -> f64 {
    let start = Instant::now();
    f();
    start.elapsed().as_secs_f64() * 1e3
}

struct Opened {
    doc: LoroDoc,
    undo: UndoManager,
    tree: LoroTree,
    all: Vec<TreeID>,
}

/// A tree of `nodes` nodes, 8 wide, then `commits` commits of `per_commit`
/// renames each; exported as a snapshot.
fn snapshot(
    nodes: usize,
    commits: usize,
    per_commit: usize,
    styles: bool,
) -> (Vec<u8>, Vec<TreeID>) {
    let src = LoroDoc::new();
    src.set_peer_id(1).unwrap();
    let tree = src.get_tree("scene");
    let mut all = vec![tree.create(TreeParentId::Root).unwrap()];
    for i in 1..nodes {
        all.push(tree.create(all[(i - 1) / 8]).unwrap());
    }
    if styles {
        for (i, node) in all.iter().enumerate() {
            let meta = tree.get_meta(*node).unwrap();
            meta.insert("name", format!("n{i}")).unwrap();
            if i + 100 < nodes {
                meta.ensure_mergeable_map("style")
                    .unwrap()
                    .insert("opacity", 1)
                    .unwrap();
            }
        }
    }
    src.commit();
    for c in 0..commits {
        for k in 0..per_commit {
            tree.get_meta(all[(c * per_commit + k) % nodes])
                .unwrap()
                .insert("name", format!("n{c}.{k}"))
                .unwrap();
        }
        src.commit();
    }
    (src.export(ExportMode::Snapshot).unwrap(), all)
}

fn open(bytes: &[u8], all: &[TreeID]) -> Opened {
    let doc = LoroDoc::new();
    doc.import(bytes).unwrap();
    doc.set_peer_id(2).unwrap();
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    undo.set_max_undo_steps(500);
    let tree = doc.get_tree("scene");
    Opened {
        doc,
        undo,
        tree,
        all: all.to_vec(),
    }
}

/// What a checkout leaves behind: history caches and diff trackers.
fn history_bytes(doc: &LoroDoc) -> usize {
    let stats = doc.memory_stats();
    stats.history_cache_bytes + stats.diff_calc_bytes
}

/// `label: undo .. ms [checks out] · redo .. ms [checks out] ...`
fn run(label: &str, bytes: &[u8], all: &[TreeID], rounds: usize, step: impl FnOnce(&mut Opened)) {
    let mut w = open(bytes, all);
    step(&mut w);
    let mut out = Vec::new();
    for _ in 0..rounds {
        for is_undo in [true, false] {
            let before = history_bytes(&w.doc);
            let t = ms(|| {
                let done = if is_undo {
                    w.undo.undo().unwrap()
                } else {
                    w.undo.redo().unwrap()
                };
                assert!(done);
            });
            let path = if history_bytes(&w.doc) > before {
                " (checks out)"
            } else {
                ""
            };
            out.push(format!(
                "{} {t:.2} ms{path}",
                if is_undo { "undo" } else { "redo" }
            ));
        }
    }
    println!("{label:<44} {}", out.join(" · "));
}

fn main() {
    let quick = std::env::args().any(|a| a == "quick");
    // The issue's sections A and B: delete a node that has children.
    let rows: &[(usize, usize, usize)] = if quick {
        &[(5_000, 100, 1_000), (30_000, 100, 1_000)]
    } else {
        &[
            (5_000, 100, 1_000),
            (5_000, 400, 1_000),
            (5_000, 1_200, 1_000),
            (30_000, 100, 1_000),
        ]
    };
    println!("## A/B: delete a node with children, then undo/redo/undo/redo");
    for &(nodes, commits, per_commit) in rows {
        let (bytes, all) = snapshot(nodes, commits, per_commit, false);
        run(
            &format!("{nodes} nodes, {} ops of history", commits * per_commit),
            &bytes,
            &all,
            2,
            |w| {
                let root = w.tree.roots()[0];
                let child = w.tree.children(root).unwrap()[0];
                let node = w.tree.children(child).unwrap()[0];
                w.tree.delete(node).unwrap();
                w.doc.commit();
            },
        );
        let w = open(&bytes, &all);
        let f = w.doc.oplog_frontiers();
        let deps = w.doc.get_change(f.as_single().unwrap()).unwrap().deps;
        let t = ms(|| {
            w.doc.diff(&deps, &f).unwrap();
        });
        println!("{:<44} {t:.2} ms", "  a diff over the last change");
    }

    let (commits, nodes) = if quick { (100, 5_000) } else { (1_200, 5_000) };
    let (bytes, all) = snapshot(nodes, commits, 1_000, false);
    println!(
        "\n## Steps that built the history cache on 1.19.1 ({nodes} nodes, {} ops)",
        commits * 1_000
    );
    run("create + set, delete", &bytes, &all, 1, |w| {
        let node = w.tree.create(w.tree.roots()[0]).unwrap();
        w.tree
            .get_meta(node)
            .unwrap()
            .insert("name", "new")
            .unwrap();
        w.doc.commit();
        w.tree.delete(node).unwrap();
        w.doc.commit();
    });
    run("create (no set), delete", &bytes, &all, 1, |w| {
        let node = w.tree.create(w.tree.roots()[0]).unwrap();
        w.doc.commit();
        w.tree.delete(node).unwrap();
        w.doc.commit();
    });
    run("delete a leaf", &bytes, &all, 1, |w| {
        w.tree.delete(w.all[nodes - 1]).unwrap();
        w.doc.commit();
    });
    run("delete a node with children", &bytes, &all, 1, |w| {
        w.tree.delete(w.all[9]).unwrap();
        w.doc.commit();
    });
    run("delete, undo, delete again", &bytes, &all, 1, |w| {
        w.tree.delete(w.all[nodes - 1]).unwrap();
        w.doc.commit();
        w.undo.undo().unwrap();
        w.tree.delete(w.all[nodes - 1]).unwrap();
        w.doc.commit();
    });

    let commits = if quick { 50 } else { 300 };
    let (bytes, all) = snapshot(2_000, commits, 1_000, true);
    println!(
        "\n## The follow-up comment's shapes (2000 nodes with mergeable style maps, {} ops)",
        commits * 1_000
    );
    run("ungroup", &bytes, &all, 1, |w| {
        for child in w.tree.children(w.all[9]).unwrap() {
            w.tree.mov(child, w.all[1]).unwrap();
        }
        w.tree.delete(w.all[9]).unwrap();
        w.doc.commit();
    });
    run("rename a child, delete its parent", &bytes, &all, 1, |w| {
        let child = w.tree.children(w.all[10]).unwrap()[0];
        w.tree.get_meta(child).unwrap().insert("name", "z").unwrap();
        w.tree.delete(w.all[10]).unwrap();
        w.doc.commit();
    });
    run("merged item with a delete", &bytes, &all, 1, |w| {
        w.undo.group_start().unwrap();
        let copy = w.tree.create(w.all[1]).unwrap();
        w.tree
            .get_meta(copy)
            .unwrap()
            .insert("name", "copy")
            .unwrap();
        w.doc.commit();
        w.tree.mov(copy, w.all[2]).unwrap();
        w.doc.commit();
        w.tree.delete(copy).unwrap();
        w.tree
            .get_meta(w.all[11])
            .unwrap()
            .insert("name", "moved")
            .unwrap();
        w.doc.commit();
        w.undo.group_end();
    });
    run("edit a mergeable map", &bytes, &all, 1, |w| {
        let meta = w.tree.get_meta(w.all[12]).unwrap();
        meta.ensure_mergeable_map("style")
            .unwrap()
            .insert("opacity", 0.5)
            .unwrap();
        w.doc.commit();
    });
    run(
        "first write creates the mergeable map",
        &bytes,
        &all,
        1,
        |w| {
            let meta = w.tree.get_meta(w.all[1_950]).unwrap();
            meta.ensure_mergeable_map("style")
                .unwrap()
                .insert("opacity", 0.5)
                .unwrap();
            w.doc.commit();
        },
    );
    run("hide and ensure again", &bytes, &all, 1, |w| {
        let meta = w.tree.get_meta(w.all[13]).unwrap();
        meta.ensure_mergeable_map("style").unwrap().clear().unwrap();
        meta.delete("style").unwrap();
        meta.ensure_mergeable_map("style")
            .unwrap()
            .insert("opacity", 0.4)
            .unwrap();
        w.doc.commit();
    });
    run("control: a plain rename", &bytes, &all, 1, |w| {
        w.tree
            .get_meta(w.all[14])
            .unwrap()
            .insert("name", "renamed")
            .unwrap();
        w.doc.commit();
    });
}
