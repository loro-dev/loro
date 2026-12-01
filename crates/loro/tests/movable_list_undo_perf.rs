use loro::{LoroDoc, UndoManager};
use std::time::{Duration, Instant};

/// Run with `cargo test --release -p loro --test movable_list_undo_perf -- --ignored --nocapture`.
#[test]
#[ignore]
fn one_move_undo_in_a_large_list() {
    let mut ten_thousand = Duration::ZERO;
    for n in [10_000, 100_000] {
        let mut timings = Vec::new();
        for _ in 0..5 {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            let list = doc.get_movable_list("list");
            for i in 0..n {
                list.push(i as i64).unwrap();
            }
            doc.commit();
            let mut undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            list.mov(0, n - 1).unwrap();
            doc.commit();
            let start = Instant::now();
            assert!(undo.undo().unwrap());
            assert!(undo.redo().unwrap());
            timings.push(start.elapsed());
            assert_eq!(list.get(n - 1).unwrap().into_value().unwrap(), 0.into());
            assert_eq!(list.len(), n);
        }
        timings.sort();
        let median = timings[2];
        println!("single move undo+redo n={n}: median={median:?}");
        if n == 10_000 {
            ten_thousand = median;
        } else if !cfg!(debug_assertions) {
            assert!(median < Duration::from_millis(10));
        }
    }
    // Separate from the default suite so a loaded CI host does not make
    // correctness tests flaky. In optimized builds main takes about 0.5 ms
    // for 10k; the regression was about 4.5 ms (and grows with list length).
    let budget = if cfg!(debug_assertions) { 40 } else { 2 };
    assert!(ten_thousand < Duration::from_millis(budget));
}

#[test]
#[ignore]
fn import_into_unrelated_lists_with_many_remaps() {
    use loro::ExportMode;

    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let big = doc.get_movable_list("big");
    for i in 0..10_000 {
        big.push(i as i64).unwrap();
    }
    for i in 0..8 {
        doc.get_movable_list(format!("u{i}")).push(0).unwrap();
    }
    doc.commit();

    let remote = LoroDoc::new();
    remote.set_peer_id(2).unwrap();
    remote
        .import(&doc.export(ExportMode::Snapshot).unwrap())
        .unwrap();

    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    // Delete all 10k elements and undo to populate 10k entries in element_remap.
    big.delete(0, 10_000).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());

    let mut updates = Vec::new();
    for iter in 0..50 {
        let from = remote.oplog_vv();
        for i in 0..8 {
            remote
                .get_movable_list(format!("u{i}"))
                .push(iter as i64 + 1)
                .unwrap();
        }
        remote.commit();
        updates.push(remote.export(ExportMode::updates(&from)).unwrap());
    }

    let mut timings = Vec::with_capacity(updates.len());
    for update in &updates {
        let start = Instant::now();
        doc.import(update).unwrap();
        timings.push(start.elapsed());
    }
    timings.sort();
    let median = timings[timings.len() / 2];
    let p90 = timings[(timings.len() * 9) / 10];
    println!("import 8 unrelated lists with 10k remaps: median={median:?}, p90={p90:?}");
}

#[test]
#[ignore]
fn revive_deep_chain_tree_under_movable_list() {
    use loro::ExportMode;

    const N: usize = 4_000;
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let list = doc.get_movable_list("list");
    list.push(0).unwrap();
    let tree = list.insert_container(1, loro::LoroTree::new()).unwrap();
    let mut parent = None;
    for _ in 0..N {
        parent = Some(tree.create(parent).unwrap());
    }
    doc.commit();

    let remote = LoroDoc::new();
    remote.set_peer_id(2).unwrap();
    remote
        .import(&doc.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    let from = remote.oplog_vv();
    remote.get_movable_list("list").mov(1, 0).unwrap();
    remote.commit();
    let revive_update = remote.export(ExportMode::updates(&from)).unwrap();

    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    list.delete(1, 1).unwrap();
    doc.commit();
    assert!(undo.undo().unwrap());

    let start = Instant::now();
    doc.import(&revive_update).unwrap();
    let elapsed = start.elapsed();
    println!("revive {N}-node chain tree with UndoManager: {elapsed:?}");
    if !cfg!(debug_assertions) {
        assert!(
            elapsed < Duration::from_millis(15),
            "reviving {N}-node chain tree took {elapsed:?}"
        );
    }
}

#[test]
#[ignore]
fn concurrent_move_undo_in_a_large_list() {
    use loro::ExportMode;

    const N: usize = 100_000;
    let mut timings = Vec::new();
    for _ in 0..5 {
        let a = LoroDoc::new();
        a.set_peer_id(2).unwrap();
        let list_a = a.get_movable_list("list");
        for i in 0..N {
            list_a.push(i as i64).unwrap();
        }
        a.commit();

        let b = LoroDoc::new();
        b.set_peer_id(1).unwrap();
        b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();

        let mut undo_a = UndoManager::new(&a);
        undo_a.set_merge_interval(0);

        // Concurrent moves of element 0: A (peer 2) wins over B (peer 1).
        list_a.mov(0, N - 1).unwrap();
        a.commit();

        let from_b = b.oplog_vv();
        b.get_movable_list("list").mov(0, N / 2).unwrap();
        b.commit();
        a.import(&b.export(ExportMode::updates(&from_b)).unwrap())
            .unwrap();

        let start = Instant::now();
        assert!(undo_a.undo().unwrap());
        timings.push(start.elapsed());
        assert_eq!(list_a.get(N / 2).unwrap().into_value().unwrap(), 0.into());
    }
    timings.sort();
    let median = timings[2];
    println!("concurrent move undo (fallback to losing move) n={N}: median={median:?}");
    if !cfg!(debug_assertions) {
        assert!(
            median < Duration::from_millis(2),
            "concurrent move undo n={N} took {median:?}"
        );
    }
}

/// An import that changes nothing visible (a concurrent move that loses)
/// emits no event, but it moves the document's version. The undo manager must
/// not take that for a stretch of changes it missed and read history for it:
/// the undo after it has to cost the same whatever the size of the history.
#[test]
#[ignore]
fn undo_after_an_import_with_no_visible_change_on_a_large_history() {
    use loro::ExportMode;

    const N: usize = 100_000;
    const ROUNDS: usize = 7;
    let mut medians = Vec::new();
    for history_ops in [0, 1_200_000, 2_400_000] {
        let a = LoroDoc::new();
        a.set_peer_id(2).unwrap();
        let list_a = a.get_movable_list("list");
        for i in 0..N {
            list_a.push(i as i64).unwrap();
        }
        a.commit();
        // History that has nothing to do with the list.
        let other = a.get_map("other");
        for commit in 0..history_ops / 1_000 {
            for k in 0..1_000 {
                other.insert("name", (commit * 1_000 + k) as i64).unwrap();
            }
            a.commit();
        }

        let b = LoroDoc::new();
        b.set_peer_id(1).unwrap();
        b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
        let mut undo_a = UndoManager::new(&a);
        undo_a.set_merge_interval(0);

        let mut timings = Vec::new();
        for round in 0..ROUNDS {
            b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
                .unwrap();
            // Concurrent moves of one element: A (peer 2) wins over B (peer 1),
            // so importing B's move changes nothing A can see.
            let from = round * 10;
            list_a.mov(from, N - 1).unwrap();
            a.commit();
            let before = a.get_movable_list("list").get(N / 2).unwrap();
            let from_b = b.oplog_vv();
            b.get_movable_list("list").mov(from, N / 2).unwrap();
            b.commit();
            a.import(&b.export(ExportMode::updates(&from_b)).unwrap())
                .unwrap();
            assert_eq!(
                a.get_movable_list("list")
                    .get(N / 2)
                    .unwrap()
                    .into_value()
                    .unwrap(),
                before.into_value().unwrap()
            );

            let start = Instant::now();
            assert!(undo_a.undo().unwrap());
            timings.push(start.elapsed());
        }
        timings.sort();
        let median = timings[ROUNDS / 2];
        println!(
            "undo after an invisible import, {history_ops} history ops: median={median:?}, max={:?}",
            timings[ROUNDS - 1]
        );
        medians.push(median);
    }
    if !cfg!(debug_assertions) {
        for median in &medians {
            assert!(
                *median < Duration::from_millis(1),
                "undo after an invisible import took {median:?}"
            );
        }
        // No growth with the history: the largest is within a small factor of
        // the smallest (both are tens of microseconds).
        assert!(medians[2] < medians[0] * 4 + Duration::from_micros(200));
    }
}
