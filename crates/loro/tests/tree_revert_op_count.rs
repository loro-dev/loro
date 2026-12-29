//! `revert_to` and `diff` report how two versions of a tree differ, not what
//! happened between them. A node that was created and deleted in between
//! used to come back and be deleted again, two ops each time, so the ops
//! written by every revert doubled.

use loro::{
    event::Diff, ContainerTrait, ExportMode, Frontiers, LoroDoc, LoroText, LoroTree, ToJson,
    TreeExternalDiff, TreeID, TreeParentId, UndoManager,
};
use pretty_assertions::assert_eq;
use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};

#[path = "common/tree_mirror.rs"]
mod tree_mirror;
use tree_mirror::{assert_mirror_matches, mirror_events, Mirror};

const ROOT: TreeParentId = TreeParentId::Root;

fn doc_with_peer(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc
}

/// What a version of the tree shows: its nodes in order, each with its depth,
/// parent, fractional index and metadata.
type Content = Vec<(
    usize,
    TreeID,
    TreeParentId,
    Option<String>,
    serde_json::Value,
)>;

fn content(doc: &LoroDoc) -> Content {
    let tree = doc.get_tree("tree");
    let mut out = vec![];
    let mut stack = vec![(0, ROOT)];
    while let Some((depth, parent)) = stack.pop() {
        if let TreeParentId::Node(n) = parent {
            out.push((
                depth,
                n,
                tree.parent(n).unwrap(),
                tree.fractional_index(n),
                tree.get_meta(n).unwrap().get_deep_value().to_json_value(),
            ));
        }
        let children = tree.children(parent).unwrap_or_default();
        stack.extend(children.into_iter().rev().map(|c| (depth + 1, c.into())));
    }
    out
}

/// Reverts to `target` and returns the number of ops that took.
fn revert(doc: &LoroDoc, target: &Frontiers) -> usize {
    doc.commit();
    let before = doc.len_ops();
    doc.revert_to(target).unwrap();
    doc.commit();
    doc.len_ops() - before
}

/// The ops each revert to the version after `base` writes, with `edit` before each.
fn ops_per_revert(base: impl Fn(&LoroTree), edit: impl Fn(&LoroTree)) -> Vec<usize> {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    base(&tree);
    doc.commit();
    let target = doc.state_frontiers();
    let expected = content(&doc);
    let ops = (0..10)
        .map(|_| {
            edit(&tree);
            let ops = revert(&doc, &target);
            assert_eq!(content(&doc), expected);
            assert_eq!(revert(&doc, &target), 0, "the document is at the target");
            ops
        })
        .collect();
    assert_replica(&doc);
    ops
}

fn assert_replica(doc: &LoroDoc) {
    let fresh = LoroDoc::new();
    fresh
        .import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(content(&fresh), content(doc));
    let snapshot = LoroDoc::new();
    snapshot
        .import(&doc.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    assert_eq!(content(&snapshot), content(doc));
}

#[test]
fn reverting_a_creation_writes_one_op_every_time() {
    let ops = ops_per_revert(
        |_| {},
        |t| {
            t.create(ROOT).unwrap();
        },
    );
    assert_eq!(ops, [1; 10]);
}

#[test]
fn reverting_a_deletion_writes_one_op_every_time() {
    let ops = ops_per_revert(
        |t| {
            t.create(ROOT).unwrap();
        },
        |t| t.delete(t.roots()[0]).unwrap(),
    );
    assert_eq!(ops, [1; 10]);
}

/// Each round creates a subtree: one deletion covers it.
#[test]
fn reverting_a_created_subtree_deletes_its_root() {
    let ops = ops_per_revert(
        |_| {},
        |t| {
            let a = t.create(ROOT).unwrap();
            let b = t.create(a).unwrap();
            t.create(b).unwrap();
            t.get_meta(b).unwrap().insert("k", 1).unwrap();
        },
    );
    assert_eq!(ops, [1; 10]);
}

/// Several moves of one node are one move back, however often it moved.
#[test]
fn reverting_moves_writes_one_op_per_node() {
    let ops = ops_per_revert(
        |t| {
            let a = t.create(ROOT).unwrap();
            t.create(ROOT).unwrap();
            t.create(a).unwrap();
        },
        |t| {
            let (a, b) = (t.roots()[0], t.roots()[1]);
            let c = t.children(a).unwrap()[0];
            t.mov(c, b).unwrap();
            t.mov(c, ROOT).unwrap();
            t.mov(c, b).unwrap();
        },
    );
    assert_eq!(ops, [1; 10]);
}

/// The parent and the child trade places, so no order that ignores the tree works.
#[test]
fn reverting_a_swap_of_parent_and_child() {
    let ops = ops_per_revert(
        |t| {
            let a = t.create(ROOT).unwrap();
            let b = t.create(a).unwrap();
            t.create(b).unwrap();
        },
        |t| {
            let a = t.roots()[0];
            let b = t.children(a).unwrap()[0];
            let c = t.children(b).unwrap()[0];
            t.mov(c, ROOT).unwrap();
            t.mov(b, c).unwrap();
            t.mov(a, b).unwrap();
        },
    );
    assert_eq!(ops, [3; 10]);
}

/// A node that lived only between the two versions held a node that survives elsewhere.
#[test]
fn a_child_of_a_transient_parent_survives_with_its_metadata() {
    let ops = ops_per_revert(
        |t| {
            let a = t.create(ROOT).unwrap();
            let meta = t.get_meta(a).unwrap();
            meta.insert("k", "old").unwrap();
            let text = meta.insert_container("text", LoroText::new()).unwrap();
            text.insert(0, "abc").unwrap();
        },
        |t| {
            let a = t.roots()[0];
            let p = t.create(ROOT).unwrap();
            t.mov(a, p).unwrap();
            t.mov(a, ROOT).unwrap();
            t.delete(p).unwrap();
        },
    );
    assert!(ops.iter().all(|&n| n <= 1), "{ops:?}");
}

/// The metadata of a node that died and came back in between is unchanged: it
/// must be neither written again nor cleared.
#[test]
fn metadata_of_a_node_that_died_in_between_is_not_written_again() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let a = tree.create(ROOT).unwrap();
    let meta = tree.get_meta(a).unwrap();
    let text = meta.insert_container("text", LoroText::new()).unwrap();
    text.insert(0, "abc").unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    let expected = content(&doc);

    let mut undo = UndoManager::new(&doc);
    tree.delete(a).unwrap();
    doc.commit();
    undo.undo().unwrap();
    text.insert(3, "d").unwrap();
    doc.commit();
    let from = doc.state_frontiers();

    // `a` is alive in both versions: only the text differs.
    let batch = doc.diff(&from, &target).unwrap();
    assert_eq!(batch.iter().count(), 1, "{batch:?}");
    let fork = doc.fork();
    fork.apply_diff(batch).unwrap();
    assert_eq!(content(&fork), expected);

    assert_eq!(revert(&doc, &target), 1);
    assert_eq!(content(&doc), expected);
    assert_eq!(text.id(), {
        let v = tree.get_meta(a).unwrap().get("text").unwrap();
        v.into_container().unwrap().id()
    });
}

/// The target shows `p`, which is deleted now, but not the child that was
/// added to it before that. Bringing `p` back must not bring the child back.
#[test]
fn a_hidden_child_the_target_lacks_does_not_come_back() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let p = tree.create(ROOT).unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    let expected = content(&doc);
    let c = tree.create(p).unwrap();
    tree.create(c).unwrap();
    for ops in [2, 1, 1, 1] {
        tree.delete(p).unwrap();
        doc.commit();

        let fork = doc.fork();
        let batch = fork.diff(&doc.state_frontiers(), &target).unwrap();
        fork.apply_diff(batch).unwrap();
        assert_eq!(content(&fork), expected);

        assert_eq!(revert(&doc, &target), ops);
        assert_eq!(content(&doc), expected);
    }
    assert_replica(&doc);
}

/// Two peers that add a node at the same place give them the same fractional
/// index. The op decides their order then, and a revert writes a new op.
#[test]
fn siblings_with_the_same_fractional_index_keep_their_order() {
    let docs = [1, 2, 3].map(doc_with_peer);
    for doc in &docs {
        doc.get_tree("tree").create(ROOT).unwrap();
        doc.commit();
    }
    let doc = &docs[0];
    for other in &docs[1..] {
        doc.import(&other.export(ExportMode::all_updates()).unwrap())
            .unwrap();
    }
    let tree = doc.get_tree("tree");
    let target = doc.state_frontiers();
    let expected = content(doc);
    let roots = tree.roots();
    let fi = |i: usize| tree.fractional_index(roots[i]);
    assert_eq!((fi(0), fi(1)), (fi(1), fi(2)), "not the case under test");
    for (i, ops) in [(0, 3), (1, 2), (2, 1)] {
        tree.delete(roots[i]).unwrap();
        doc.commit();
        let mut mirror = mirror_events(doc, &tree);
        assert_eq!(revert(doc, &target), ops);
        assert_eq!(content(doc), expected);
        assert_mirror_matches(&mut mirror, &tree);
        assert_eq!(revert(doc, &target), 0);
    }
    assert_replica(doc);
}

/// The order of hidden siblings does not matter: they are not written.
#[test]
fn tied_siblings_below_a_deleted_node_are_left_alone() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let p = tree.create(ROOT).unwrap();
    doc.commit();
    let other = doc.fork();
    other.set_peer_id(2).unwrap();
    let a = tree.create(p).unwrap();
    other.get_tree("tree").create(p).unwrap();
    doc.commit();
    other.commit();
    doc.import(&other.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    tree.delete(p).unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    tree.mov(a, ROOT).unwrap();
    assert_eq!(revert(&doc, &target), 1);
    assert_eq!(content(&doc), []);
}

/// The history below the root of a shallow document is not needed.
#[test]
fn reverting_in_a_shallow_document() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let a = tree.create(ROOT).unwrap();
    let b = tree.create(a).unwrap();
    tree.create(ROOT).unwrap();
    doc.commit();
    tree.delete(b).unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    let expected = content(&doc);
    tree.mov(a, ROOT).unwrap();
    doc.commit();

    let shallow = LoroDoc::new();
    shallow
        .import(&doc.export(ExportMode::shallow_snapshot(&target)).unwrap())
        .unwrap();
    shallow.set_peer_id(3).unwrap();
    let tree = shallow.get_tree("tree");
    revert(&shallow, &target);
    for _ in 0..5 {
        tree.mov(a, tree.create(ROOT).unwrap()).unwrap();
        assert_eq!(revert(&shallow, &target), 2);
        assert_eq!(content(&shallow), expected);
        tree.delete(a).unwrap();
        assert_eq!(revert(&shallow, &target), 1);
        assert_eq!(content(&shallow), expected);
    }
}

/// A revert is one undo step, and undoing it does not bring transient nodes back.
#[test]
fn undoing_a_revert() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let a = tree.create(ROOT).unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    let old = content(&doc);
    let b = tree.create(ROOT).unwrap();
    let transient = tree.create(b).unwrap();
    tree.mov(a, b).unwrap();
    tree.delete(transient).unwrap();
    doc.commit();
    let new = content(&doc);
    let mut undo = UndoManager::new(&doc);
    assert_eq!(revert(&doc, &target), 2);
    for _ in 0..3 {
        assert_eq!(content(&doc), old);
        assert!(undo.undo().unwrap());
        assert_eq!(content(&doc), new);
        assert!(undo.redo().unwrap());
    }
}

/// `diff` forwards, over nodes that came and went.
#[test]
fn diff_leaves_out_what_neither_version_shows() {
    let doc = doc_with_peer(1);
    let tree = doc.get_tree("tree");
    let kept = tree.create(ROOT).unwrap();
    doc.commit();
    let old = doc.state_frontiers();
    for _ in 0..5 {
        let n = tree.create(ROOT).unwrap();
        tree.get_meta(n).unwrap().insert("k", 1).unwrap();
        tree.delete(n).unwrap();
    }
    tree.mov(kept, tree.create(ROOT).unwrap()).unwrap();
    doc.commit();
    let new = doc.state_frontiers();
    let batch = doc.diff(&old, &new).unwrap();
    let items: Vec<_> = batch
        .iter()
        .filter_map(|(_, d)| d.as_tree())
        .flat_map(|d| d.diff.iter())
        .collect();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(doc.diff(&new, &old).unwrap().iter().count(), 1);
}

/// Undo and redo revert their own ops, so what they write does not grow either.
#[test]
fn undo_and_redo_of_transient_nodes_do_not_grow() {
    // With and without a remote change in the middle of the step, which
    // decides whether undo uses its recorded inverse or checks out.
    for split in [false, true] {
        let doc = doc_with_peer(1);
        let tree = doc.get_tree("tree");
        let mut undo = UndoManager::new(&doc);
        undo.group_start().unwrap();
        let a = tree.create(ROOT).unwrap();
        doc.commit();
        if split {
            let other = doc_with_peer(2);
            other.get_text("other").insert(0, "x").unwrap();
            other.commit();
            doc.import(&other.export(ExportMode::all_updates()).unwrap())
                .unwrap();
        }
        tree.create(a).unwrap();
        tree.delete(a).unwrap();
        tree.create(ROOT).unwrap();
        doc.commit();
        undo.group_end();
        let mut ops = vec![];
        for _ in 0..8 {
            let before = doc.len_ops();
            assert!(undo.undo().unwrap());
            assert!(undo.redo().unwrap());
            ops.push(doc.len_ops() - before);
        }
        assert!(
            ops[1..].iter().all(|n| *n <= ops[0].max(ops[1])),
            "split {split}: {ops:?}"
        );
    }
}

fn random_edit(doc: &LoroDoc, rng: &mut StdRng) {
    let tree = doc.get_tree("tree");
    // Mostly alive nodes; deleted ones may be edited too.
    let mut nodes = tree.nodes();
    if rng.gen_bool(0.8) {
        nodes.retain(|n| !tree.is_node_deleted(n).unwrap());
    }
    let parent = match nodes.choose(rng) {
        Some(n) if rng.gen_bool(0.7) => TreeParentId::Node(*n),
        _ => ROOT,
    };
    let target = nodes.choose(rng).copied();
    // Errors are expected, e.g. moving a node below itself.
    let _ = match (rng.gen_range(0..12), target) {
        (0..=2, _) | (_, None) => {
            let len = tree.children(parent).map_or(0, |c| c.len());
            tree.create_at(parent, rng.gen_range(0..=len)).map(drop)
        }
        (3..=6, Some(t)) => tree.mov(t, parent),
        (7..=8, Some(t)) => tree.delete(t),
        (9, Some(t)) => tree.get_meta(t).and_then(|m| {
            // Regular children only: `revert_to` fails when a mergeable child that is
            // hidden in both versions differs (context/CONTEXT-GAPS.md).
            let text = match m.get("text") {
                Some(text) => text.into_container().unwrap().into_text().unwrap(),
                None => m.insert_container("text", LoroText::new())?,
            };
            text.insert(0, "x")
        }),
        (_, Some(t)) => tree.get_meta(t).and_then(|m| {
            let key = format!("k{}", rng.gen_range(0..3));
            if rng.gen_bool(0.3) {
                m.delete(&key)
            } else {
                m.insert(&key, rng.gen_range(0..100i64))
            }
        }),
    };
    doc.commit();
}

/// Sorts siblings that share a fractional index by id: `apply_diff` does not
/// promise their order, only `revert_to` does.
fn without_tie_order(content: &Content) -> Vec<String> {
    let mut lines: Vec<_> = content
        .iter()
        .map(|(_, n, p, fi, meta)| format!("{p:?} {fi:?} {n:?} {meta}"))
        .collect();
    lines.sort();
    lines
}

fn check_diff(doc: &LoroDoc, from: (&Frontiers, &Content), to: (&Frontiers, &Content)) {
    // The items turn one tree into the other, in order.
    let at = doc.fork_at(from.0).unwrap();
    let mut mirror = Mirror::from_tree(&at.get_tree("tree"));
    let batch = doc.diff(from.0, to.0).unwrap();
    for (_, diff) in batch.iter() {
        if let Diff::Tree(tree) = diff {
            let mut last = None;
            for item in &tree.diff {
                // The only pair for one node: a hidden child that comes back
                // with its parent and is deleted.
                if let Some((node, action)) = last {
                    assert!(
                        node != item.target
                            || (matches!(action, &TreeExternalDiff::Create { .. })
                                && matches!(item.action, TreeExternalDiff::Delete { .. }))
                    );
                }
                last = Some((item.target, &item.action));
                mirror.apply(item.target, &item.action);
            }
        }
    }
    let target = doc.fork_at(to.0).unwrap();
    assert_eq!(
        mirror.children,
        Mirror::from_tree(&target.get_tree("tree")).children
    );
}

fn random_reverts(seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let docs = [doc_with_peer(1), doc_with_peer(2)];
    let mut versions: [Vec<(Frontiers, Content)>; 2] =
        [0, 1].map(|_| vec![(Frontiers::default(), vec![])]);
    for _ in 0..rng.gen_range(10..70) {
        let i = rng.gen_range(0..2);
        let doc = &docs[i];
        match rng.gen_range(0..10) {
            0..=5 => {
                for _ in 0..rng.gen_range(1..5) {
                    random_edit(doc, &mut rng);
                }
            }
            6 => {
                doc.import(
                    &docs[1 - i]
                        .export(ExportMode::updates(&doc.oplog_vv()))
                        .unwrap(),
                )
                .unwrap();
            }
            _ => {
                let (target, expected) = versions[i].choose(&mut rng).unwrap().clone();
                let from = (doc.state_frontiers(), content(doc));
                check_diff(doc, (&from.0, &from.1), (&target, &expected));
                check_diff(doc, (&target, &expected), (&from.0, &from.1));
                let fork = doc.fork();
                fork.apply_diff(doc.diff(&from.0, &target).unwrap())
                    .unwrap();
                assert_eq!(
                    without_tie_order(&content(&fork)),
                    without_tie_order(&expected),
                    "apply_diff"
                );

                let tree = doc.get_tree("tree");
                let nodes = tree.nodes().len();
                let mut mirror = mirror_events(doc, &tree);
                let ops = revert(doc, &target);
                assert_eq!(content(doc), expected, "revert_to");
                assert_mirror_matches(&mut mirror, &tree);
                // At most one op per node, one more to order it among
                // siblings at its place, and its metadata (3 keys, a text of
                // at most 2 ops here).
                assert!(ops <= nodes * 7, "{ops} ops for {nodes} nodes");
                // Maps and texts are still compared by op, not by value: a
                // key that was written back differs from the target's.
                let again = doc.diff(&doc.state_frontiers(), &target).unwrap();
                assert!(
                    again.iter().all(|(_, d)| !matches!(d, Diff::Tree(_))),
                    "the tree is already at the target: {again:?}"
                );
                assert_replica(doc);
            }
        }
        versions[i].push((doc.state_frontiers(), content(doc)));
    }
    // The reverts merge like other edits.
    for i in [0, 1, 0] {
        docs[i]
            .import(
                &docs[1 - i]
                    .export(ExportMode::updates(&docs[i].oplog_vv()))
                    .unwrap(),
            )
            .unwrap();
    }
    assert_eq!(content(&docs[0]), content(&docs[1]));
}

/// `TREE_REVERT_SEEDS=0..3000 cargo test --release -p loro --test tree_revert_op_count`
/// for a wider sweep.
#[test]
fn random_reverts_reach_the_target_without_growing() {
    let seeds: Vec<u64> = match std::env::var("TREE_REVERT_SEEDS") {
        Ok(range) => {
            let (start, end) = range
                .split_once("..")
                .expect("TREE_REVERT_SEEDS=start..end");
            (start.parse().unwrap()..end.parse().unwrap()).collect()
        }
        Err(_) => (0..100).collect(),
    };
    let failed: Vec<u64> = seeds
        .into_iter()
        .filter(|&seed| std::panic::catch_unwind(|| random_reverts(seed)).is_err())
        .collect();
    assert!(failed.is_empty(), "failed seeds: {failed:?}");
}
