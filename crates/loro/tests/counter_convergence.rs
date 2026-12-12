//! Counter convergence across delivery orders, checkout and snapshot boundaries.

#![cfg(feature = "counter")]

use loro::{ExportMode, LoroDoc, VersionVector, ID};

fn replica(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc
}

fn fork(seed: f64, left: f64, right: f64) -> (LoroDoc, LoroDoc, [Vec<u8>; 3]) {
    let a = replica(1);
    let b = replica(2);
    let ca = a.get_counter("n");
    let cb = b.get_counter("n");
    ca.increment(seed).unwrap();
    a.commit();
    let initial = a.export(ExportMode::all_updates()).unwrap();
    b.import(&initial).unwrap();
    let base = a.oplog_vv();

    ca.increment(left).unwrap();
    cb.increment(right).unwrap();
    a.commit();
    b.commit();
    let da = a.export(ExportMode::updates(&base)).unwrap();
    let db = b.export(ExportMode::updates(&base)).unwrap();
    (a, b, [initial, da, db])
}

fn exchange_increments(seed: f64, left: f64, right: f64) -> (f64, f64) {
    let (a, b, [_, da, db]) = fork(seed, left, right);
    a.import(&db).unwrap();
    b.import(&da).unwrap();
    assert_eq!(a.oplog_vv(), b.oplog_vv());
    assert_eq!(a.oplog_vv().get(&1), Some(&2));
    assert_eq!(a.oplog_vv().get(&2), Some(&1));
    assert_eq!(a.state_vv(), b.state_vv());
    assert_eq!(a.state_vv(), a.oplog_vv());
    assert_eq!(a.state_frontiers(), b.state_frontiers());
    assert_eq!(a.oplog_frontiers(), b.oplog_frontiers());
    assert_eq!(a.oplog_frontiers(), a.state_frontiers());
    (a.get_counter("n").get(), b.get_counter("n").get())
}

#[test]
fn counter_exact_intermediate_sum() {
    let big = ((1_u64 << 53) - 1) as f64;
    assert_eq!(exchange_increments(big, -big, 1.), (1., 1.));
}

/// All six orders and all four partitions of the three updates. The sum
/// of absolute deltas is exactly 2^53. Re-send every batch, including
/// when one or both increments are still waiting for the seed.
#[test]
fn counter_at_mass_bound() {
    let seed = (1_i64 << 53) - 3;
    let (_, _, blobs) = fork(seed as f64, -1., 2.);
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        for cuts in 0..4 {
            let doc = replica(3);
            let mut seen = [false; 3];
            let mut batch = Vec::new();
            for (i, index) in order.into_iter().enumerate() {
                batch.push(blobs[index].clone());
                seen[index] = true;
                if i < 2 && cuts & (1 << i) == 0 {
                    continue;
                }
                let mut version = VersionVector::new();
                let mut expected = 0;
                if seen[0] {
                    version.set_end(ID::new(1, 1 + i32::from(seen[1])));
                    if seen[2] {
                        version.set_end(ID::new(2, 1));
                    }
                    expected = seed - i64::from(seen[1]) + 2 * i64::from(seen[2]);
                }
                for _ in 0..2 {
                    doc.import_batch(&batch).unwrap();
                    assert_eq!(doc.oplog_vv(), version);
                    assert_eq!(doc.state_vv(), version);
                    assert_eq!(doc.get_counter("n").get(), expected as f64);
                }
                batch.clear();
            }
        }
    }
}

/// All inputs are representable. Rounding B's intermediate sum would lose 1.
#[test]
fn counter_concurrent_increments_converge() {
    let big = (1_u64 << 53) as f64;
    let (a, b) = exchange_increments(big, -big, 1.);
    assert_eq!((a, b), (1., 1.));
}

#[test]
fn counter_small_increments_converge() {
    let (a, b) = exchange_increments(0.2, 0.1, 0.3);
    assert_eq!((a, b), (0.6, 0.6));
}

#[test]
fn counter_retreat_restores_prior_value() {
    let doc = replica(1);
    let counter = doc.get_counter("n");
    counter.increment(1.).unwrap();
    doc.commit();
    let first = doc.state_frontiers();
    let version = doc.state_vv();
    let expected = counter.get();
    assert_eq!(expected, 1.);

    counter.increment((1_u64 << 53) as f64).unwrap();
    doc.commit();
    doc.checkout(&first).unwrap();
    assert_eq!(doc.state_frontiers(), first);
    assert_eq!(doc.state_vv(), version);
    assert_eq!(counter.get(), expected);
}

const BIG: f64 = (1_u64 << 53) as f64;

fn add(doc: &LoroDoc, increment: f64) {
    doc.get_counter("n").increment(increment).unwrap();
    doc.commit();
}

fn check_low_bit(doc: &LoroDoc) {
    assert_eq!(doc.get_counter("n").get(), BIG);
    add(doc, -BIG);
    assert_eq!(doc.get_counter("n").get(), 1.);
}

#[test]
fn counter_low_bit_survives_all_snapshot_kinds_and_forks() {
    let doc = replica(1);
    add(&doc, BIG);
    add(&doc, 1.);
    let at = doc.state_frontiers();
    for mode in [
        ExportMode::snapshot(),
        ExportMode::snapshot_at(&at),
        ExportMode::shallow_snapshot(&at),
        ExportMode::state_only(None),
    ] {
        let bytes = doc.export(mode).unwrap();
        let copy = LoroDoc::from_snapshot(&bytes).unwrap();
        // Populate the lazy value cache before reading the full state.
        assert_eq!(copy.get_counter("n").get(), BIG);
        let second = copy.export(ExportMode::snapshot()).unwrap();
        check_low_bit(&LoroDoc::from_snapshot(&second).unwrap());
        check_low_bit(&copy);
    }
    check_low_bit(&doc.fork());
    check_low_bit(&doc.fork_at(&at).unwrap());
    check_low_bit(&doc);
}

#[test]
fn counter_shallow_root_and_overlay_keep_different_low_bits() {
    for tail in [0, 300] {
        let doc = replica(1);
        add(&doc, BIG);
        add(&doc, 1.);
        let root = doc.state_frontiers();
        // Both sides read BIG. Only the tail distinguishes their state.
        add(&doc, -0.5);
        doc.get_text("filler").insert(0, &"a".repeat(tail)).unwrap();
        doc.commit();
        let latest = doc.state_frontiers();
        let bytes = doc.export(ExportMode::shallow_snapshot(&root)).unwrap();
        let copy = LoroDoc::from_snapshot(&bytes).unwrap();
        assert_eq!(copy.state_frontiers(), latest);
        copy.checkout(&root).unwrap();
        copy.try_checkout_to_latest().unwrap();
        add(&copy, -BIG);
        assert_eq!(copy.get_counter("n").get(), 0.5);
        // Reimporting the same history must not add the remainder again.
        let tail_only = doc
            .export(ExportMode::updates(&doc.frontiers_to_vv(&root).unwrap()))
            .unwrap();
        copy.import(&tail_only).unwrap();
        assert_eq!(copy.get_counter("n").get(), 0.5);
    }
}

#[test]
fn counter_signed_batch_survives_duplicate_delivery_and_checkout() {
    let (_, _, blobs) = fork(BIG, 1., -BIG);
    for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2], [0, 2, 1]] {
        for split in 0..=3 {
            let doc = replica(3);
            let batch = order.map(|i| blobs[i].clone());
            for part in [&batch[..split], &batch[split..]] {
                if !part.is_empty() {
                    doc.import_batch(part).unwrap();
                    doc.import_batch(part).unwrap();
                }
            }
            let c = doc.get_counter("n");
            assert_eq!(c.get(), 1.);
            doc.checkout(&ID::new(1, 1).into()).unwrap();
            assert_eq!(c.get(), BIG);
            doc.checkout(&ID::new(2, 0).into()).unwrap();
            assert_eq!(c.get(), 0.);
            doc.try_checkout_to_latest().unwrap();
            assert_eq!(c.get(), 1.);
        }
    }
}

#[test]
fn counter_overflow_and_nonfinite_ops_are_reversible() {
    for special in [f64::MAX, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        let doc = replica(1);
        add(&doc, f64::MAX);
        add(&doc, f64::from_bits(1));
        let first = doc.state_frontiers();
        add(&doc, special);
        assert!(!doc.get_counter("n").get().is_finite());
        let copy = LoroDoc::from_snapshot(&doc.export(ExportMode::snapshot()).unwrap()).unwrap();
        copy.checkout(&first).unwrap();
        assert_eq!(copy.get_counter("n").get(), f64::MAX);
        if special.is_finite() {
            copy.try_checkout_to_latest().unwrap();
            add(&copy, -f64::MAX);
            add(&copy, -f64::MAX);
            assert_eq!(copy.get_counter("n").get().to_bits(), 1);
        }
    }
}

#[test]
fn counter_undo_redo_revert_and_apply_keep_the_whole_delta() {
    let doc = replica(1);
    let start = doc.state_frontiers();
    let c = doc.get_counter("n");
    let mut undo = loro::UndoManager::new(&doc);
    c.increment(BIG).unwrap();
    c.increment(1.).unwrap();
    doc.commit();
    let at = doc.state_frontiers();
    let diff = doc.diff(&start, &at).unwrap();
    let mirror = replica(2);
    mirror.apply_diff(diff).unwrap();
    check_low_bit(&mirror);
    assert!(undo.undo().unwrap());
    assert_eq!(c.get(), 0.);
    assert!(undo.redo().unwrap());
    assert_eq!(c.get(), BIG);
    let copy = doc.fork();
    check_low_bit(&copy);
    doc.revert_to(&start).unwrap();
    doc.commit();
    assert_eq!(c.get(), 0.);
}

#[test]
fn counter_detached_and_nested_child_keeps_precision() {
    let doc = replica(1);
    let detached = loro::LoroCounter::new();
    detached.increment(BIG).unwrap();
    detached.increment(1.).unwrap();
    let child = doc
        .get_map("root")
        .insert_container("child", detached)
        .unwrap();
    doc.commit();
    let bytes = doc.export(ExportMode::state_only(None)).unwrap();
    let copy = LoroDoc::from_snapshot(&bytes).unwrap();
    let nested = copy
        .get_map("root")
        .get("child")
        .unwrap()
        .into_container()
        .unwrap()
        .into_counter()
        .unwrap();
    child.decrement(BIG).unwrap();
    nested.decrement(BIG).unwrap();
    assert_eq!((child.get(), nested.get()), (1., 1.));
}

#[test]
fn local_counter_event_sums_before_rounding() {
    use std::sync::{Arc, Mutex};
    let doc = replica(1);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let _sub = doc.subscribe_root(Arc::new(move |event| {
        for item in event.events {
            if let loro::event::Diff::Counter(delta) = item.diff {
                captured.lock().unwrap().push(delta);
            }
        }
    }));
    for delta in [BIG, 1., -BIG] {
        doc.get_counter("n").increment(delta).unwrap();
    }
    doc.commit();
    assert_eq!(*seen.lock().unwrap(), [1.]);
}

#[test]
fn finite_overflow_survives_undo_redo_and_diff() {
    let doc = replica(1);
    let mut undo = loro::UndoManager::new(&doc);
    let counter = doc.get_counter("n");
    for delta in [f64::MAX, 1., f64::MAX] {
        counter.increment(delta).unwrap();
    }
    doc.commit();
    let mirror = replica(2);
    let batch = doc
        .diff(&Default::default(), &doc.state_frontiers())
        .unwrap();
    mirror.apply_diff(batch).unwrap();
    assert!(undo.undo().unwrap());
    assert_eq!(counter.get(), 0.);
    assert!(undo.redo().unwrap());
    for target in [&doc, &mirror] {
        assert_eq!(target.get_counter("n").get(), f64::INFINITY);
        add(target, -f64::MAX);
        add(target, -f64::MAX);
        assert_eq!(target.get_counter("n").get(), 1.);
    }
}

#[test]
fn mergeable_revival_aligns_even_when_the_displayed_values_match() {
    let doc = replica(1);
    let map = doc.get_map("map");
    let counter = map.ensure_mergeable_counter("c").unwrap();
    counter.increment(BIG).unwrap();
    counter.increment(1.).unwrap();
    doc.commit();
    let target = doc.state_frontiers();
    counter.decrement(1.).unwrap();
    doc.commit();
    map.delete("c").unwrap();
    doc.commit();
    let batch = doc.diff(&doc.state_frontiers(), &target).unwrap();
    doc.apply_diff(batch).unwrap();
    assert_eq!(counter.get(), BIG);
    counter.decrement(BIG).unwrap();
    assert_eq!(counter.get(), 1.);
}
