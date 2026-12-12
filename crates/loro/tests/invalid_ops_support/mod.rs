#![allow(dead_code)]

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use base64::Engine;
use loro::{
    ExportMode, Frontiers, IdSpan, ImportStatus, LoroDoc, LoroError, LoroValue, Subscription,
    ToJson, VersionVector,
};
use serde_json::{json, Value};

pub fn doc_with_peer(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc
}

pub fn doc_from_snapshot(peer: u64, src: &LoroDoc) -> LoroDoc {
    let doc = doc_with_peer(peer);
    doc.import(&src.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    doc
}

pub fn doc_from_all_updates(peer: u64, src: &LoroDoc) -> LoroDoc {
    let doc = doc_with_peer(peer);
    doc.import(&src.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    doc
}

pub fn decode_base64(encoded: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap()
}

pub fn json_op(container: &str, counter: i64, content: Value) -> Value {
    json!({"container": container, "content": content, "counter": counter})
}

pub fn json_change(id: &str, deps: &[&str], lamport: u64, ops: Vec<Value>) -> Value {
    json!({
        "id": id,
        "timestamp": 0,
        "deps": deps,
        "lamport": lamport,
        "msg": null,
        "ops": ops,
    })
}

pub fn json_updates(peers: &[&str], changes: Vec<Value>) -> String {
    json!({
        "schema_version": 1,
        "start_version": {},
        "peers": peers,
        "changes": changes,
    })
    .to_string()
}

pub fn single_change(
    peers: &[&str],
    id: &str,
    deps: &[&str],
    lamport: u64,
    ops: Vec<Value>,
) -> String {
    json_updates(peers, vec![json_change(id, deps, lamport, ops)])
}

pub struct Victim {
    pub doc: LoroDoc,
    pub events: Arc<AtomicUsize>,
    _sub: Option<Subscription>,
}

impl Victim {
    pub fn from_doc(doc: LoroDoc, subscribed: bool) -> Self {
        let events = Arc::new(AtomicUsize::new(0));
        let sub = subscribed.then(|| {
            let events = events.clone();
            doc.subscribe_root(Arc::new(move |_| {
                events.fetch_add(1, Ordering::SeqCst);
            }))
        });
        Self {
            doc,
            events,
            _sub: sub,
        }
    }
}

pub struct DocSnapshot {
    value: LoroValue,
    vv: VersionVector,
    state_vv: VersionVector,
    oplog_frontiers: Frontiers,
    state_frontiers: Frontiers,
    text_key: Option<&'static str>,
    richtext: Option<LoroValue>,
    events: Option<(Arc<AtomicUsize>, usize)>,
}

impl DocSnapshot {
    pub fn of(doc: &LoroDoc) -> Self {
        Self {
            value: doc.get_deep_value(),
            vv: doc.oplog_vv(),
            state_vv: doc.state_vv(),
            oplog_frontiers: doc.oplog_frontiers(),
            state_frontiers: doc.state_frontiers(),
            text_key: None,
            richtext: None,
            events: None,
        }
    }

    pub fn of_text(doc: &LoroDoc, key: &'static str) -> Self {
        let mut s = Self::of(doc);
        s.text_key = Some(key);
        s.richtext = Some(doc.get_text(key).get_richtext_value());
        s
    }

    pub fn of_victim(v: &Victim) -> Self {
        let mut s = Self::of(&v.doc);
        s.events = Some((v.events.clone(), v.events.load(Ordering::SeqCst)));
        s
    }

    pub fn assert_unchanged(&self, doc: &LoroDoc) {
        assert_eq!(doc.get_deep_value(), self.value);
        assert_eq!(doc.oplog_vv(), self.vv);
        assert_eq!(doc.state_vv(), self.state_vv);
        assert_eq!(doc.oplog_frontiers(), self.oplog_frontiers);
        assert_eq!(doc.state_frontiers(), self.state_frontiers);
        if let (Some(key), Some(richtext)) = (self.text_key, &self.richtext) {
            assert_eq!(&doc.get_text(key).get_richtext_value(), richtext);
        }
        if let Some((counter, count)) = &self.events {
            assert_eq!(counter.load(Ordering::SeqCst), *count, "no event fires");
        }
    }
}

pub fn assert_remote_sync(
    doc: &LoroDoc,
    export_mode: ExportMode,
    peer_id: Option<u64>,
    remote_edit: impl FnOnce(&LoroDoc),
) {
    let remote = LoroDoc::new();
    if let Some(peer) = peer_id {
        remote.set_peer_id(peer).unwrap();
    }
    remote.import(&doc.export(export_mode).unwrap()).unwrap();
    remote_edit(&remote);
    remote.commit();
    doc.import(&remote.export(ExportMode::updates(&doc.oplog_vv())).unwrap())
        .unwrap();
    assert_eq!(doc.get_deep_value(), remote.get_deep_value());
}

pub fn assert_decode_err(result: Result<ImportStatus, LoroError>) {
    let err = result.expect_err("the import must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "unexpected error: {err:?}"
    );
}

pub fn assert_rejected_decode_err(
    doc: &LoroDoc,
    result: Result<ImportStatus, LoroError>,
    before: &DocSnapshot,
    check_usable: impl FnOnce(&LoroDoc),
) {
    assert_decode_err(result);
    before.assert_unchanged(doc);
    if doc.is_detached() {
        doc.try_attach().unwrap();
    }
    check_usable(doc);
}

pub fn assert_rejected_any_err(
    doc: &LoroDoc,
    result: Result<ImportStatus, LoroError>,
    before: &DocSnapshot,
    check_usable: impl FnOnce(&LoroDoc),
) {
    result.expect_err("the import must be rejected");
    before.assert_unchanged(doc);
    if doc.is_detached() {
        doc.try_attach().unwrap();
    }
    check_usable(doc);
}

/// Imports `json` on a detached clone of `base` and exports the forged binary range update.
pub fn forged_json_to_binary_update(base: &LoroDoc, json: String) -> Vec<u8> {
    let carrier = LoroDoc::new();
    carrier
        .import(&base.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    carrier.detach();
    carrier.import_json_updates(json).unwrap();
    carrier
        .export(ExportMode::updates(&base.oplog_vv()))
        .unwrap()
}

pub fn assert_same_result_on_every_import_path(
    base: impl Fn() -> LoroDoc,
    span: IdSpan,
    json: String,
    expected: Value,
    assert_usable: impl Fn(&LoroDoc),
) {
    let carrier = base();
    carrier.detach();
    carrier.import_json_updates(json.clone()).unwrap();
    let update = carrier
        .export(ExportMode::updates_in_range(vec![span]))
        .unwrap();
    let all = carrier.export(ExportMode::all_updates()).unwrap();

    let replayed = LoroDoc::new();
    replayed.import(&all).unwrap();
    assert_eq!(replayed.get_deep_value().to_json_value(), expected);

    let from_snapshot = doc_from_snapshot(1, &base());
    let detached = base();
    detached.detach();
    let docs = [base(), base(), base(), from_snapshot, detached];
    docs[0].import_json_updates(json.clone()).unwrap();
    docs[1].import(&update).unwrap();
    docs[2].import_batch(std::slice::from_ref(&update)).unwrap();
    docs[3].import_json_updates(json).unwrap();
    docs[4].import(&update).unwrap();
    docs[4].try_attach().unwrap();
    for doc in docs {
        assert_eq!(doc.get_deep_value(), replayed.get_deep_value());
        assert_eq!(doc.oplog_vv(), replayed.oplog_vv());
        assert_usable(&doc);
    }
}
