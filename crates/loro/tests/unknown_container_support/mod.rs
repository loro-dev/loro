//! Forging containers of a type unknown to this version (written by a newer
//! Loro) for tests: Counters stand in for them, and their ids and ops are
//! rewritten to `Unknown(9)`.

#![allow(dead_code)]

use loro::{
    event::{Diff, DiffBatch, ListDiffItem, MapDelta},
    ContainerID, ContainerType, JsonFutureOp, JsonListOp, JsonMapOp, JsonMovableListOp,
    JsonOpContent, LoroCounter, LoroDoc, LoroError, LoroResult, LoroValue, ToJson,
    ValueOrContainer, ID,
};
use rustc_hash::FxHashMap;
use std::borrow::Cow;

pub const UNKNOWN: ContainerType = ContainerType::Unknown(9);

pub fn forge_value(v: &mut LoroValue) {
    match v {
        LoroValue::Container(c) => forge_id(c),
        LoroValue::List(l) => l.make_mut().iter_mut().for_each(forge_value),
        LoroValue::Map(m) => m.make_mut().values_mut().for_each(forge_value),
        _ => {}
    }
}

pub fn forge_id(id: &mut ContainerID) {
    if id.container_type() == ContainerType::Counter {
        *id = match id {
            ContainerID::Root { name, .. } => ContainerID::new_root(name, UNKNOWN),
            ContainerID::Normal { peer, counter, .. } => {
                ContainerID::new_normal(ID::new(*peer, *counter), UNKNOWN)
            }
        };
    }
}

/// Replays `build`'s history into a new doc with every Counter turned into an
/// `Unknown(9)` container, as if a newer Loro had written it. Mergeable
/// markers survive because the typed JSON is edited in memory.
pub fn forge(build: impl FnOnce(&LoroDoc)) -> LoroDoc {
    forge_as(build, true)
}

pub fn forge_as(build: impl FnOnce(&LoroDoc), unknown: bool) -> LoroDoc {
    let src = LoroDoc::new();
    src.set_peer_id(1).unwrap();
    build(&src);
    src.commit();
    let mut json = src
        .export_json_updates_without_peer_compression(&Default::default(), &src.oplog_vv())
        .unwrap();
    for change in json.changes.iter_mut().filter(|_| unknown) {
        for op in change.ops.iter_mut() {
            forge_id(&mut op.container);
            match &mut op.content {
                JsonOpContent::Future(f) => {
                    if let JsonFutureOp::Counter(v) = &f.value {
                        f.value = JsonFutureOp::Unknown(v.clone());
                    }
                }
                JsonOpContent::Map(JsonMapOp::Insert { value, .. }) => forge_value(value),
                JsonOpContent::List(JsonListOp::Insert { value, .. })
                | JsonOpContent::MovableList(JsonMovableListOp::Insert { value, .. }) => {
                    value.iter_mut().for_each(forge_value)
                }
                JsonOpContent::MovableList(JsonMovableListOp::Set { value, .. }) => {
                    forge_value(value)
                }
                _ => {}
            }
        }
    }
    let doc = LoroDoc::new();
    doc.set_peer_id(2).unwrap();
    doc.import_json_updates(json).unwrap();
    doc
}

pub fn counter() -> LoroCounter {
    LoroCounter::new()
}

pub fn edited_counter(c: LoroCounter) {
    c.increment(1.0).unwrap();
}

pub fn state(doc: &LoroDoc) -> (serde_json::Value, loro::VersionVector) {
    doc.commit();
    (doc.get_deep_value().to_json_value(), doc.oplog_vv())
}

pub fn is_unknown_err(e: &LoroError) -> bool {
    matches!(e, LoroError::ArgErr(msg) if msg.contains("Unknown(9)") && msg.contains("unknown to this version"))
}

/// Runs `f` and checks it either succeeds or fails without changing `doc`.
/// Returns whether it failed on an unknown container.
pub fn atomic<T>(doc: &LoroDoc, f: impl FnOnce(&LoroDoc) -> LoroResult<T>) -> bool {
    let before = state(doc);
    match f(doc) {
        Ok(_) => false,
        Err(e) => {
            assert_eq!(state(doc), before, "partially applied before {e:?}");
            is_unknown_err(&e)
        }
    }
}

pub fn unknown_value(id: &ContainerID) -> ValueOrContainer {
    ValueOrContainer::Value(LoroValue::Container(id.clone()))
}

pub fn list_insert_diff(v: ValueOrContainer) -> Diff<'static> {
    Diff::List(vec![ListDiffItem::Insert {
        insert: vec![v],
        is_move: false,
    }])
}

pub fn map_set_diff(key: &str, v: ValueOrContainer) -> Diff<'static> {
    Diff::Map(MapDelta {
        updated: FxHashMap::from_iter([(Cow::Owned(key.to_string()), Some(v))]),
    })
}

pub fn doc_with_unknown_in(setup: impl FnOnce(&LoroDoc) -> ContainerID) -> (LoroDoc, ContainerID) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let text_id = setup(&doc);
    doc.commit();
    let json = serde_json::to_string(
        &doc.export_json_updates_without_peer_compression(&Default::default(), &doc.oplog_vv())
            .unwrap(),
    )
    .unwrap();
    let text_cid = text_id.to_string();
    let unknown_cid = text_cid.replace(":Text", ":Unknown(9)");
    assert!(json.contains(&text_cid));
    let patched = json.replace(&text_cid, &unknown_cid);
    let doc2 = LoroDoc::new();
    doc2.set_peer_id(2).unwrap();
    doc2.import_json_updates(patched.as_str()).unwrap();
    (doc2, ContainerID::try_from(unknown_cid.as_str()).unwrap())
}

pub fn assert_batch_rejected(doc: &LoroDoc, mut batch: DiffBatch) {
    let mut first = DiffBatch::default();
    first
        .push(
            ContainerID::new_root("witness", ContainerType::Text),
            Diff::Text(vec![loro::TextDelta::Insert {
                insert: "witness".into(),
                attributes: None,
            }]),
        )
        .unwrap();
    for (id, diff) in batch.iter() {
        first.push(id.clone(), diff.clone()).unwrap();
    }
    let _ = &mut batch;
    let before = state(doc);
    let err = doc.apply_diff(first).unwrap_err();
    assert!(is_unknown_err(&err), "unexpected error: {err:?}");
    assert_eq!(state(doc), before);
}
