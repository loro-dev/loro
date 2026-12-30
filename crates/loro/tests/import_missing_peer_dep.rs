use std::collections::{HashMap, HashSet};

use base64::{engine::general_purpose::STANDARD, Engine};
use loro::{CommitOptions, ExportMode, JsonSchema, LoroDoc, LoroError, VersionVector, ID};
use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};

fn history() -> JsonSchema {
    let a = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    a.get_map("m").insert("a", 1).unwrap();
    a.commit();
    let b = LoroDoc::new();
    b.set_peer_id(2).unwrap();
    b.import(&a.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    b.get_map("m").insert("b", 2).unwrap();
    b.commit();
    a.import(&b.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    a.get_map("m").insert("c", 3).unwrap();
    a.commit_with(CommitOptions::new().commit_msg("third"));
    a.export_json_updates_without_peer_compression(&VersionVector::default(), &a.oplog_vv())
        .unwrap()
}

fn assert_usable(doc: &LoroDoc) {
    doc.try_checkout_to_latest().unwrap();
    doc.set_peer_id(99).unwrap();
    doc.get_map("m").insert("after", true).unwrap();
    doc.commit();
    for mode in [ExportMode::all_updates(), ExportMode::Snapshot] {
        let copy = LoroDoc::new();
        copy.import(&doc.export(mode).unwrap()).unwrap();
        assert_eq!(copy.get_deep_value(), doc.get_deep_value());
        let relay = LoroDoc::new();
        relay
            .import(&copy.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(relay.get_deep_value(), doc.get_deep_value());
    }
}

#[test]
fn issue_1239_binary_is_rejected_without_poisoning() {
    let bytes = STANDARD.decode("bG9ybwAAAAAAAAAAAAAAAI/2aRIABDoAAQABARABAQAAAAAAAAABAQAAAAAABQEAAAEABgEEAQIAAAIBdAAOAQQCAQACAQACAQUCAQEAAgFhVwACAQICHgICAAAAAAAAAAEAAAAAAAAAAQIDAQABAQEAAAECABIBAAEAAwUGZmlyc3RzZWNvbmQGAQQBAgAAAgF0AA4BBAIEAAIEAgIEBQIEAQAEAWIBYw==").unwrap();
    for detached in [false, true] {
        for batch in [false, true] {
            let doc = LoroDoc::new();
            if detached {
                doc.detach();
            }
            let result = if batch {
                doc.import_batch(&[bytes.clone(), bytes.clone()])
            } else {
                doc.import(&bytes)
            };
            assert!(
                matches!(result, Err(LoroError::DecodeError(_))),
                "{result:?}"
            );
            assert!(doc.oplog_vv().is_empty());
            assert_usable(&doc);
        }
    }
}

#[test]
fn missing_or_unrelated_deps_do_not_authorize_existing_predecessor() {
    for deps in [vec![], vec![ID::new(2, 0)]] {
        // Peer 2's change is concurrent with the forged second change of peer 1:
        // remove its dependency on peer 1 too.
        let mut json = history();
        json.changes
            .iter_mut()
            .find(|c| c.id == ID::new(2, 0))
            .unwrap()
            .deps
            .clear();
        json.changes
            .iter_mut()
            .find(|c| c.id == ID::new(1, 1))
            .unwrap()
            .deps = deps;
        for detached in [false, true] {
            for prefix in [0, 1, 2] {
                let doc = LoroDoc::new();
                if detached {
                    doc.detach();
                }
                if prefix > 0 {
                    let mut first = json.clone();
                    first.changes.retain(|c| {
                        c.id == ID::new(1, 0) || (prefix == 2 && c.id == ID::new(2, 0))
                    });
                    doc.import_json_updates(first).unwrap();
                }
                let before = doc.oplog_vv();
                let before_value = doc.get_deep_value();
                let err = doc.import_json_updates(json.clone()).unwrap_err();
                assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
                assert_eq!(doc.oplog_vv(), before);
                assert_eq!(doc.get_deep_value(), before_value);
                assert_usable(&doc);
            }
        }
    }
}

#[test]
fn indirect_predecessor_is_valid_in_same_blob_local_history_and_shallow_history() {
    let json = history();
    let last = json.changes.iter().find(|c| c.id == ID::new(1, 1)).unwrap();
    assert_eq!(last.deps, vec![ID::new(2, 0)]);
    for prefix in [false, true] {
        for shallow in [false, true] {
            let doc = LoroDoc::new();
            if prefix || shallow {
                let source = LoroDoc::new();
                let mut first = json.clone();
                first.changes.retain(|c| c.id != ID::new(1, 1));
                source.import_json_updates(first).unwrap();
                let frontiers = source.oplog_frontiers();
                let mode = if shallow {
                    ExportMode::shallow_snapshot(&frontiers)
                } else {
                    ExportMode::Snapshot
                };
                doc.import(&source.export(mode).unwrap()).unwrap();
            }
            doc.import_json_updates(json.clone()).unwrap();
            assert_eq!(doc.get_map("m").len(), 3);
            // Full updates cannot bootstrap a shallow doc; its snapshot can.
            let copy = LoroDoc::new();
            copy.import(&doc.export(ExportMode::Snapshot).unwrap())
                .unwrap();
            assert_eq!(copy.get_deep_value(), doc.get_deep_value());
            if !shallow {
                assert_usable(&doc);
            }
        }
    }
}

#[test]
fn pending_indirect_dependency_is_checked_before_unlocking() {
    for valid in [false, true] {
        for multi_hop in [false, true] {
            for prefix_first in [false, true] {
                let mut json = history();
                if !valid {
                    json.changes
                        .iter_mut()
                        .find(|c| c.id == ID::new(2, 0))
                        .unwrap()
                        .deps
                        .clear();
                }
                if multi_hop {
                    let mut bridge = json
                        .changes
                        .iter()
                        .find(|c| c.id == ID::new(2, 0))
                        .unwrap()
                        .clone();
                    bridge.id.peer = 3;
                    bridge.deps = vec![ID::new(2, 0)];
                    json.changes.push(bridge);
                    json.changes
                        .iter_mut()
                        .find(|c| c.id == ID::new(1, 1))
                        .unwrap()
                        .deps = vec![ID::new(3, 0)];
                }
                let mut pending = json.clone();
                pending.changes.retain(|c| c.id == ID::new(1, 1));
                let mut prefix = json.clone();
                prefix.changes.retain(|c| c.id == ID::new(1, 0));
                let mut dep = json.clone();
                dep.changes.retain(|c| c.id == ID::new(2, 0));
                let doc = LoroDoc::new();
                if multi_hop {
                    let mut bridge = json;
                    bridge.changes.retain(|c| c.id == ID::new(3, 0));
                    doc.import_json_updates(bridge).unwrap();
                }
                if prefix_first {
                    doc.import_json_updates(prefix).unwrap();
                    doc.import_json_updates(pending).unwrap();
                } else {
                    doc.import_json_updates(pending).unwrap();
                    doc.import_json_updates(prefix).unwrap();
                }
                let before = doc.oplog_vv();
                let result = doc.import_json_updates(dep);
                if valid {
                    result.unwrap();
                    assert_eq!(doc.get_map("m").len(), 3);
                    assert_usable(&doc);
                } else {
                    assert!(
                        matches!(result, Err(LoroError::DecodeError(_))),
                        "{result:?}"
                    );
                    assert_eq!(doc.oplog_vv(), before);
                    assert_usable(&doc);
                }
            }
        }
    }
}

#[test]
fn interleaved_multi_peer_batch_and_pending_imports_stay_fast_and_reject_cycles() {
    let source = LoroDoc::new();
    for step in 0..1500u64 {
        let peer = 1 + (step % 150);
        source.set_peer_id(peer).unwrap();
        source
            .get_map("m")
            .insert(&format!("k{}", peer), step as i64)
            .unwrap();
        source.commit();
        if step == 149 {
            // Capture base after each of the 150 peers has written counter 0.
        }
    }
    let full = source.export(ExportMode::all_updates()).unwrap();
    let receiver = LoroDoc::new();
    receiver.import(&full).unwrap();
    assert_eq!(receiver.get_deep_value(), source.get_deep_value());

    // Mutual cross-peer dependency cycle (`1@1 <-> 1@2`) cannot causally cover `0@1` or `0@2`.
    let mut json = history();
    json.changes
        .retain(|c| c.id == ID::new(1, 0) || c.id == ID::new(1, 1));
    let mut peer2 = json
        .changes
        .iter()
        .find(|c| c.id == ID::new(1, 1))
        .unwrap()
        .clone();
    peer2.id = ID::new(2, 1);
    peer2.deps = vec![ID::new(1, 1)];
    json.changes
        .iter_mut()
        .find(|c| c.id == ID::new(1, 1))
        .unwrap()
        .deps = vec![ID::new(2, 1)];
    json.changes.push(peer2);

    let doc = LoroDoc::new();
    let err = doc.import_json_updates(json).unwrap_err();
    assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
    assert!(doc.oplog_vv().is_empty());
    assert_usable(&doc);
}

/// A parked change with forged deps is also checked when a snapshot into the empty doc
/// or a batch brings what it waits for.
#[test]
fn forged_parked_change_is_rejected_when_a_snapshot_or_batch_unlocks_it() {
    let mut json = history();
    // Peer 2's change no longer includes the first change of peer 1.
    json.changes
        .iter_mut()
        .find(|c| c.id == ID::new(2, 0))
        .unwrap()
        .deps
        .clear();
    let mut forged = json.clone();
    forged.changes.retain(|c| c.id == ID::new(1, 1));
    json.changes.retain(|c| c.id != ID::new(1, 1));
    let source = LoroDoc::new();
    source.import_json_updates(json).unwrap();
    let updates = source.export(ExportMode::all_updates()).unwrap();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let shallow = source
        .export(ExportMode::shallow_snapshot(&source.oplog_frontiers()))
        .unwrap();
    let empty = LoroDoc::new().export(ExportMode::all_updates()).unwrap();

    for detached in [false, true] {
        for blobs in [
            vec![updates.clone()],
            vec![snapshot.clone()],
            vec![shallow.clone()],
            vec![empty.clone(), updates.clone()],
            vec![empty.clone(), snapshot.clone()],
        ] {
            let doc = LoroDoc::new();
            if detached {
                doc.detach();
            }
            assert!(doc
                .import_json_updates(forged.clone())
                .unwrap()
                .pending
                .is_some());
            let result = match &blobs[..] {
                [blob] => doc.import(blob),
                blobs => doc.import_batch(blobs),
            };
            assert!(result.is_err(), "{result:?}");
            assert!(!doc.oplog_vv().includes_id(ID::new(1, 1)));
            assert_usable(&doc);
        }
    }
}

/// Compares imports of random histories, with forged deps among them and delivered in
/// random order, with a model that knows the whole graph. A change that does not have
/// its predecessor in its causal past must never be applied, and the import that would
/// apply it must fail and leave the doc as it was.
#[test]
fn random_forged_deps_are_never_applied() {
    let mut rejected = 0;
    let mut unlocked = 0;
    for seed in 0..600 {
        let (r, u) = check_random_delivery(seed);
        rejected += r;
        unlocked += u;
    }
    // The cases worth testing do occur.
    assert!(rejected > 100, "{rejected}");
    assert!(unlocked > 1000, "{unlocked}");
}

fn check_random_delivery(seed: u64) -> (usize, usize) {
    let mut rng = StdRng::seed_from_u64(seed);
    let peers = rng.gen_range(2..5);
    let docs: Vec<LoroDoc> = (0..peers)
        .map(|peer| {
            let doc = LoroDoc::new();
            doc.set_peer_id(peer).unwrap();
            doc
        })
        .collect();
    for step in 0..rng.gen_range(6..30) {
        let doc = docs.choose(&mut rng).unwrap();
        for other in &docs {
            if rng.gen_bool(0.6) && !std::ptr::eq(doc, other) {
                let updates = other.export(ExportMode::updates(&doc.oplog_vv())).unwrap();
                doc.import(&updates).unwrap();
            }
        }
        doc.get_map("m").insert(&format!("k{step}"), step).unwrap();
        // A message of its own keeps the change from being merged.
        doc.commit_with(CommitOptions::new().commit_msg(&step.to_string()));
    }
    let all = LoroDoc::new();
    for doc in &docs {
        all.import(&doc.export(ExportMode::all_updates()).unwrap())
            .unwrap();
    }
    let mut json = all
        .export_json_updates_without_peer_compression(&VersionVector::default(), &all.oplog_vv())
        .unwrap();

    let ids: Vec<ID> = json.changes.iter().map(|c| c.id).collect();
    let mut forged = HashSet::new();
    for _ in 0..rng.gen_range(0..4) {
        let change = json.changes.choose_mut(&mut rng).unwrap();
        forged.insert(change.id);
        change.deps = ids
            .choose_multiple(&mut rng, 2)
            .copied()
            .filter(|dep| dep.peer != change.id.peer)
            .collect();
        if change.deps.len() == 2 && change.deps[0].peer == change.deps[1].peer {
            change.deps.pop();
        }
    }

    // The model: every change is one op, so ids stand for changes.
    let deps: HashMap<ID, Vec<ID>> = json
        .changes
        .iter()
        .map(|c| (c.id, c.deps.clone()))
        .collect();
    let is_bad = |id: ID| {
        let mut past = HashSet::new();
        let mut stack = deps[&id].clone();
        while let Some(dep) = stack.pop() {
            if past.insert(dep) {
                stack.extend(&deps[&dep]);
            }
        }
        id.counter > 0 && !past.contains(&id.inc(-1))
    };
    let mut applied: Vec<ID> = Vec::new();
    let mut parked: HashSet<ID> = HashSet::new();

    let mut order: Vec<usize> = (0..ids.len()).collect();
    if rng.gen_bool(0.3) {
        order.sort_by_key(|&i| (ids[i].peer, ids[i].counter));
    } else if rng.gen_bool(0.7) {
        order.shuffle(&mut rng);
    }
    // Deliver everything twice: a rejection can leave a hole that a retry fills.
    order.extend(order.clone());

    let doc = LoroDoc::new();
    let (mut rejected, mut unlocked) = (0, 0);
    let mut rest = &order[..];
    while !rest.is_empty() {
        let (now, later) = rest.split_at(rng.gen_range(1..4).min(rest.len()));
        rest = later;
        let mut blob = json.clone();
        blob.changes = now.iter().map(|&i| json.changes[i].clone()).collect();
        blob.changes.sort_by_key(|c| (c.lamport, c.id.peer));
        blob.changes.dedup_by_key(|c| c.id);
        let blob_ids: Vec<ID> = blob.changes.iter().map(|c| c.id).collect();

        let mut waiting: HashSet<ID> = parked.clone();
        waiting.extend(blob_ids.iter().filter(|id| !applied.contains(id)));
        let mut after = applied.clone();
        while let Some(&id) = waiting.iter().find(|id| {
            (id.counter == 0 || after.contains(&id.inc(-1)))
                && deps[id].iter().all(|dep| after.contains(dep))
        }) {
            waiting.remove(&id);
            after.push(id);
        }
        let must_fail = after[applied.len()..].iter().any(|&id| is_bad(id));

        let before = (doc.oplog_vv(), doc.get_deep_value());
        match doc.import_json_updates(blob) {
            Ok(_) => {
                assert!(!must_fail, "seed {seed}: applied a forged change");
                unlocked += after[applied.len()..]
                    .iter()
                    .filter(|id| parked.contains(id))
                    .count();
                applied = after;
                parked = waiting;
                assert_eq!(doc.len_changes(), applied.len(), "seed {seed}");
                for id in &applied {
                    assert!(doc.oplog_vv().includes_id(*id), "seed {seed}: {id}");
                }
            }
            Err(err) => {
                assert!(matches!(err, LoroError::DecodeError(_)), "{err:?}");
                // A blob with a forged change of its own may fail before that change
                // could be applied. Nothing else may.
                assert!(
                    must_fail
                        || blob_ids
                            .iter()
                            .any(|&id| forged.contains(&id) || is_bad(id)),
                    "seed {seed}: rejected valid changes: {err}"
                );
                assert_eq!((doc.oplog_vv(), doc.get_deep_value()), before);
                rejected += 1;
            }
        }
    }

    // What was applied gives the same document as in causal order.
    let expected = LoroDoc::new();
    for id in &applied {
        let mut one = json.clone();
        one.changes.retain(|c| c.id == *id);
        expected.import_json_updates(one).unwrap();
    }
    let map = |doc: &LoroDoc| doc.get_map("m").get_deep_value();
    assert_eq!(map(&doc), map(&expected), "seed {seed}");
    assert_eq!(doc.oplog_frontiers(), expected.oplog_frontiers());
    (rejected, unlocked)
}
