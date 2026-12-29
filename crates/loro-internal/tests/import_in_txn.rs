//! Imports while a manual [`Transaction`] is open return `ImportWhenInTxn`. The
//! transaction's ops are in the version vector but not in the change store, and it took
//! its next id before the import. See `context/import-peer-id-reuse.md`.

mod common;

use common::{deep_json, doc, export_all, snapshot_of};
use loro_common::{IdSpan, LoroError, LoroResult, LoroValue};
use loro_internal::{
    cursor::PosType,
    loro::{CommitOptions, ExportMode},
    txn::Transaction,
    HandlerTrait, LoroDoc,
};

fn map_entry_update(peer: u64, container: &str, key: &str, value: i64) -> Vec<u8> {
    let other = doc(peer);
    other.get_map(container).insert(key, value).unwrap();
    other.commit_then_renew();
    export_all(&other)
}

/// `1@0`, and `7@0..2` on top of it.
struct Parked {
    dep: Vec<u8>,
    update: Vec<u8>,
}

fn parked() -> Parked {
    let source = doc(1);
    source
        .get_text("t")
        .insert(0, &"a".repeat(100), PosType::Unicode)
        .unwrap();
    source.commit_then_renew();
    let dep = export_all(&source);
    let peer7 = doc(7);
    peer7.import(&dep).unwrap();
    peer7
        .get_text("t")
        .insert(0, "bc", PosType::Unicode)
        .unwrap();
    peer7.commit_then_renew();
    let update = peer7
        .export(ExportMode::updates_in_range(vec![IdSpan::new(7, 0, 2)]))
        .unwrap();
    Parked { dep, update }
}

fn assert_import_rejected(result: LoroResult<impl std::fmt::Debug>) {
    assert!(
        matches!(result, Err(LoroError::ImportWhenInTxn)),
        "expected ImportWhenInTxn, got {result:?}"
    );
}

#[test]
fn import_that_would_park_is_rejected_in_a_transaction() {
    let Parked { dep, update } = parked();
    let doc = LoroDoc::new();
    doc.set_peer_id(7).unwrap();
    let mut txn = doc.txn().unwrap();
    assert_import_rejected(doc.import(&update));
    doc.get_text("t")
        .insert_with_txn(&mut txn, 0, "x", PosType::Unicode)
        .unwrap();
    txn.commit().unwrap();

    doc.import(&dep).unwrap();
    assert_eq!(
        doc.get_text("t").get_value().as_string().unwrap().len(),
        101
    );
    assert!(matches!(
        doc.import(&update),
        Err(LoroError::UsedOpID { .. })
    ));
}

#[test]
fn import_over_uncommitted_ops_is_rejected() {
    let updates = map_entry_update(7, "m", "k", 2);

    let doc = LoroDoc::new();
    doc.set_peer_id(7).unwrap();
    let mut txn = doc.txn().unwrap();
    doc.get_map("m")
        .insert_with_txn(&mut txn, "k", LoroValue::from(1))
        .unwrap();
    assert_import_rejected(doc.import(&updates));
    txn.commit().unwrap();

    assert!(matches!(
        doc.import(&updates),
        Err(LoroError::UsedOpID { .. })
    ));
}

#[test]
fn every_import_entry_is_rejected_in_a_transaction() {
    let other = doc(5);
    other.get_map("m").insert("k", 2).unwrap();
    other.commit_then_renew();
    let updates = export_all(&other);
    let snapshot = snapshot_of(&other);
    let json = other
        .export_json_updates(&Default::default(), &other.oplog_vv(), false)
        .unwrap();

    let doc = LoroDoc::new();
    doc.set_peer_id(7).unwrap();
    let mut txn = doc.txn().unwrap();
    assert_import_rejected(doc.import(&updates));
    assert_import_rejected(doc.import(&snapshot));
    assert_import_rejected(doc.import_json_updates(json));
    assert_import_rejected(doc.import_batch(&[updates.clone(), snapshot.clone()]));
    assert_import_rejected(doc.import_batch(std::slice::from_ref(&updates)));
    assert_import_rejected(doc.import_batch_detailed(&[updates.clone(), snapshot]));
    assert_import_rejected(doc.import_batch_detailed(std::slice::from_ref(&updates)));
    assert_import_rejected(doc.import_batch_detailed(&[updates.clone(), vec![1, 2, 3]]));
    doc.get_map("m")
        .insert_with_txn(&mut txn, "local", LoroValue::from(1))
        .unwrap();
    txn.commit().unwrap();

    doc.import(&updates).unwrap();
    assert_eq!(deep_json(&doc)["m"].as_object().map(|m| m.len()), Some(2));
}

fn auto_commit_doc_without_its_transaction() -> LoroDoc {
    let doc = LoroDoc::new_auto_commit();
    doc.commit_with(CommitOptions::new().immediate_renew(false));
    doc
}

#[test]
fn import_in_a_transaction_of_an_auto_commit_doc_is_rejected() {
    let updates = map_entry_update(5, "m", "k", 2);

    let doc = auto_commit_doc_without_its_transaction();
    let txn = doc.txn().unwrap();
    assert_import_rejected(doc.import(&updates));
    assert_import_rejected(doc.import_batch(&[updates.clone(), updates.clone()]));
    assert_import_rejected(doc.import_batch_detailed(&[updates.clone(), updates.clone()]));
    assert_import_rejected(doc.import_batch_detailed(std::slice::from_ref(&updates)));
    assert!(matches!(
        doc.get_map("m").insert("k", 1),
        Err(LoroError::DuplicatedTransactionError)
    ));
    txn.commit().unwrap();

    doc.import(&updates).unwrap();
    doc.get_map("n").insert("k", 1).unwrap();
    doc.commit_then_renew();
}

#[test]
fn batch_in_a_transaction_with_detached_editing_is_rejected() {
    let updates = map_entry_update(5, "m", "k", 2);

    for doc in [LoroDoc::new(), auto_commit_doc_without_its_transaction()] {
        doc.set_detached_editing(true);
        let txn = doc.txn().unwrap();
        assert_import_rejected(doc.import_batch(&[updates.clone(), updates.clone()]));
        assert_import_rejected(doc.import_batch_detailed(&[updates.clone(), updates.clone()]));
        assert!(!doc.is_detached());
        txn.commit().unwrap();
        let status = doc
            .import_batch(&[updates.clone(), updates.clone()])
            .unwrap();
        assert!(status.pending.is_none());
        let detail = doc
            .import_batch_detailed(&[updates.clone(), updates.clone()])
            .unwrap();
        assert!(detail.rollback_error.is_none() && detail.status.pending.is_none());
    }
}

#[test]
fn transaction_cannot_start_under_parked_ids() {
    let Parked { dep, update } = parked();
    let doc = LoroDoc::new();
    doc.set_peer_id(7).unwrap();
    doc.import(&update).unwrap();
    match doc.txn() {
        Err(LoroError::ConcurrentOpsWithSamePeerID { peer: 7, .. }) => {}
        other => panic!(
            "expected ConcurrentOpsWithSamePeerID, got {:?}",
            other.err()
        ),
    }
    doc.import(&dep).unwrap();
    assert!(doc.txn().is_ok());
}

fn for_each_permutation(items: &mut [usize], start: usize, f: &mut impl FnMut(&[usize])) {
    if start == items.len() {
        f(items);
        return;
    }
    for i in start..items.len() {
        items.swap(start, i);
        for_each_permutation(items, start + 1, f);
        items.swap(start, i);
    }
}

#[test]
fn manual_transaction_with_imports_in_every_order() {
    let Parked { dep, update } = parked();
    let conflicting = map_entry_update(7, "m", "k", 1);
    let many_deps = {
        let source = doc(9);
        source.import(&dep).unwrap();
        source.import(&conflicting).unwrap();
        source.get_map("m").insert("x", 9).unwrap();
        source.commit_then_renew();
        source
            .export(ExportMode::updates_in_range(vec![IdSpan::new(9, 0, 1)]))
            .unwrap()
    };
    let failing = r#"{"schema_version":1,"start_version":{},"peers":["3"],"changes":[{
        "id":"0@0","timestamp":0,"deps":[],"lamport":0,"msg":null,"ops":[{
        "container":"cid:root-l:List","counter":0,
        "content":{"type":"insert","pos":5,"value":[0]}}]}]}"#;

    let error = LoroDoc::new().import_json_updates(failing).unwrap_err();
    assert!(error.to_string().contains("retains"), "{error}");

    let batch = [conflicting, dep.clone()];
    for (auto_commit, parked_update) in [
        (false, &update),
        (false, &many_deps),
        (true, &update),
        (true, &many_deps),
    ] {
        let mut steps = [0, 1, 2, 3, 4, 5, 6];
        for_each_permutation(&mut steps, 0, &mut |order| {
            let doc = if auto_commit {
                auto_commit_doc_without_its_transaction()
            } else {
                LoroDoc::new()
            };
            doc.set_peer_id(7).unwrap();
            let mut txn: Option<Transaction> = None;
            for &step in order {
                match step {
                    0 => txn = doc.txn().ok(),
                    1 => {
                        if let Some(txn) = txn.as_mut() {
                            doc.get_map("m")
                                .insert_with_txn(txn, "local", LoroValue::from(1))
                                .unwrap();
                        }
                    }
                    2 => {
                        if let Some(txn) = txn.take() {
                            txn.commit().unwrap();
                        }
                    }
                    3 => {
                        let _ = doc.import(parked_update);
                    }
                    4 => {
                        let _ = doc.import_batch(&batch);
                    }
                    5 => {
                        let _ = doc.import(&dep);
                    }
                    _ => {
                        let _ = doc.import_json_updates(failing);
                    }
                }
            }
            if let Some(txn) = txn.take() {
                txn.commit().unwrap();
            }
            if auto_commit {
                let _ = doc.get_map("m").insert("auto", 1);
                doc.commit_then_renew();
            }

            let _ = doc.import(parked_update);
            let _ = doc.import(&dep);
            let replay = LoroDoc::new();
            replay.import(&export_all(&doc)).unwrap();
            for d in [&replay, &doc] {
                d.get_map("m");
                d.get_list("l");
                d.get_text("t");
            }
            assert_eq!(
                deep_json(&replay),
                deep_json(&doc),
                "{order:?} auto_commit={auto_commit}"
            );
        });
    }
}

type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

fn call_back_into(doc: &LoroDoc, update: &[u8], seen: &Seen) {
    let json = {
        let source = LoroDoc::new();
        source.import(update).unwrap();
        source
            .export_json_updates(&Default::default(), &source.oplog_vv(), false)
            .unwrap()
    };
    let txn = doc.txn().map(|_| ());
    let import = doc.import(update).map(|_| ());
    let json = doc.import_json_updates(json).map(|_| ());
    let batch = doc
        .import_batch(&[update.to_vec(), update.to_vec()])
        .map(|_| ());
    let detailed = doc
        .import_batch_detailed(&[update.to_vec(), update.to_vec()])
        .map(|_| ());
    let detailed_one = doc.import_batch_detailed(&[update.to_vec()]).map(|_| ());
    seen.lock().unwrap().push(format!(
        "{txn:?} {import:?} {json:?} {batch:?} {detailed:?} {detailed_one:?}"
    ));
}

const REFUSED: &str = "Err(DuplicatedTransactionError) Err(ImportWhenInTxn) Err(ImportWhenInTxn) \
     Err(ImportWhenInTxn) Err(ImportWhenInTxn) Err(ImportWhenInTxn)";

#[test]
fn event_callbacks_can_import() {
    let source = doc(5);
    source.get_map("m").insert("k", 1).unwrap();
    source.commit_then_renew();
    let first = export_all(&source);
    source.get_map("m").insert("k", 2).unwrap();
    source.commit_then_renew();
    let second = source
        .export(ExportMode::updates(&source.oplog_vv()))
        .unwrap();
    let all = export_all(&source);
    let other = map_entry_update(6, "n", "k", 1);
    let third = map_entry_update(8, "o", "k", 1);

    for auto_commit in [false, true] {
        let doc = if auto_commit {
            LoroDoc::new_auto_commit()
        } else {
            LoroDoc::new()
        };
        let seen = Seen::default();
        let (d, s, o) = (doc.clone(), seen.clone(), other.clone());
        let _sub = doc.subscribe_root(std::sync::Arc::new(move |_| call_back_into(&d, &o, &s)));

        let calls = || seen.lock().unwrap().len();
        let mut counts = Vec::new();
        doc.import(&first).unwrap();
        counts.push(calls());
        doc.checkout(&Default::default()).unwrap();
        counts.push(calls());
        doc.checkout_to_latest();
        counts.push(calls());
        doc.detach();
        doc.import_batch(&[second.clone(), all.clone()]).unwrap();
        doc.checkout_to_latest();
        counts.push(calls());
        doc.attach();
        doc.import_batch(&[second.clone(), other.clone()]).unwrap();
        counts.push(calls());
        doc.import_batch_detailed(&[second.clone(), third.clone()])
            .unwrap();
        counts.push(calls());
        // The first callback imports `other`, whose own event calls back as well. The batch
        // in step 5 then brings nothing new.
        assert_eq!(counts, [2, 3, 4, 5, 5, 6], "auto_commit={auto_commit}");

        // The transaction lock is released before the callbacks run.
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().all(|s| !s.contains("ImportWhenInTxn")),
            "{seen:?}"
        );
        assert_eq!(deep_json(&doc)["n"]["k"], 1);
        drop(seen);
        doc.import(&other).unwrap();
        assert!(doc.txn().is_ok() || auto_commit);
    }
}

#[test]
fn pre_commit_callback_gets_errors_instead_of_waiting_for_itself() {
    let other = map_entry_update(6, "n", "k", 1);
    let doc = LoroDoc::new_auto_commit();
    let seen = Seen::default();
    let (d, s, o) = (doc.clone(), seen.clone(), other.clone());
    let _sub = doc.subscribe_pre_commit(Box::new(move |_| {
        call_back_into(&d, &o, &s);
        true
    }));
    doc.get_map("m").insert("k", 1).unwrap();
    doc.commit_then_renew();

    assert_eq!(*seen.lock().unwrap(), vec![REFUSED.to_string()]);
    doc.import(&other).unwrap();
    doc.get_map("m").insert("k", 2).unwrap();
    doc.commit_then_renew();
}
