//! Retreats (undo, checkout) served from the list trackers, checked against
//! fresh replicas and recorded states.

use loro::{Frontiers, LoroDoc, LoroList, LoroMap, LoroMovableList, LoroValue};

mod common;
use common::{deep_json, from_updates, peer, sync, undo_mgr, Lcg};

/// A fresh replica replays the whole history: the oracle.
fn assert_matches_fresh_replica(doc: &LoroDoc) {
    assert_eq!(deep_json(doc), deep_json(&from_updates(doc)));
}

fn edit(rng: &mut Lcg, step: usize, list: &LoroList, movable: &LoroMovableList) {
    let n = list.len();
    match rng.below(4) {
        0 if n > 0 => list.delete(rng.below(n), 1).unwrap(),
        1 => {
            let map = list
                .insert_container(rng.below(n + 1), LoroMap::new())
                .unwrap();
            map.insert("step", step as i64).unwrap();
        }
        _ => list.insert(rng.below(n + 1), step as i64).unwrap(),
    }
    let n = movable.len();
    match rng.below(6) {
        0 if n > 0 => movable.delete(rng.below(n), 1).unwrap(),
        1 if n > 1 => movable.mov(rng.below(n), rng.below(n)).unwrap(),
        2 if n > 0 => movable.set(rng.below(n), -(step as i64)).unwrap(),
        3 => {
            let map = movable
                .insert_container(rng.below(n + 1), LoroMap::new())
                .unwrap();
            map.insert("step", step as i64).unwrap();
        }
        _ => movable.insert(rng.below(n + 1), step as i64).unwrap(),
    }
}

#[test]
fn checkout_walks_back_through_list_history() {
    let doc = peer(1);
    let list = doc.get_list("l");
    let movable = doc.get_movable_list("m");
    let mut rng = Lcg(7);
    let mut stops: Vec<(Frontiers, LoroValue)> = vec![];
    for step in 0..80 {
        for _ in 0..1 + rng.below(3) {
            edit(&mut rng, step, &list, &movable);
        }
        doc.commit();
        stops.push((doc.oplog_frontiers(), doc.get_deep_value()));
    }

    for (frontiers, value) in stops.iter().rev().chain(stops.iter()) {
        doc.checkout(frontiers).unwrap();
        assert_eq!(&doc.get_deep_value(), value);
    }
    doc.try_checkout_to_latest().unwrap();
    assert_matches_fresh_replica(&doc);
}

#[test]
fn undo_of_a_commit_that_makes_many_lists() {
    let doc = peer(1);
    doc.get_map("root").insert("title", "paths").unwrap();
    doc.commit();
    let mut undo = undo_mgr(&doc);
    let before = doc.get_deep_value();

    let paths = doc
        .get_map("root")
        .insert_container("paths", LoroList::new())
        .unwrap();
    for p in 0..40 {
        let path = paths.push_container(LoroMap::new()).unwrap();
        path.insert("closed", p % 2 == 0).unwrap();
        let anchors = path
            .insert_container("anchors", LoroMovableList::new())
            .unwrap();
        for k in 0..8 {
            let anchor = anchors.push_container(LoroMap::new()).unwrap();
            anchor.insert("x", (p * 10 + k) as f64).unwrap();
            anchor.insert("y", k as f64).unwrap();
        }
        anchors.mov(0, 7).unwrap();
    }
    doc.commit();
    let after = doc.get_deep_value();

    assert!(undo.undo().unwrap());
    assert_eq!(doc.get_deep_value(), before);
    assert_matches_fresh_replica(&doc);
    assert!(undo.redo().unwrap());
    assert_eq!(doc.get_deep_value(), after);
    assert_matches_fresh_replica(&doc);
}

#[test]
fn undo_with_concurrent_peers_converges() {
    let a = peer(1);
    let b = peer(2);
    let mut undo = undo_mgr(&a);
    let mut rng = Lcg(11);
    for round in 0..60 {
        for (doc, d) in [(&a, 0), (&b, 1)] {
            let list = doc.get_list("l");
            let movable = doc.get_movable_list("m");
            for _ in 0..1 + rng.below(3) {
                edit(&mut rng, round * 2 + d, &list, &movable);
            }
            doc.commit();
        }
        match rng.below(4) {
            0 => {
                undo.undo().unwrap();
            }
            1 => {
                undo.redo().unwrap();
            }
            _ => {}
        }
        if round % 2 == 0 {
            sync(&a, &b);
            assert_eq!(a.get_deep_value(), b.get_deep_value(), "round {round}");
            assert_matches_fresh_replica(&a);
        }
    }
}
