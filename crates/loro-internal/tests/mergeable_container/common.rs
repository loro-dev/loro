//! Shared helpers for the mergeable-container integration tests.

#![allow(dead_code)]

#[path = "../common/mod.rs"]
mod shared;
pub use shared::*;

use std::borrow::Cow;

use loro_common::{ContainerID, ContainerType, LoroError, LoroResult, LoroValue};
#[cfg(feature = "counter")]
use loro_internal::handler::counter::CounterHandler;
use loro_internal::{
    cursor::PosType,
    event::Index,
    handler::{Handler, MapHandler},
    loro::ExportMode,
    LoroDoc, TreeParentId,
};
use serde_json::Value;

pub const MERGEABLE_KINDS: &[ContainerType] = &[
    ContainerType::Map,
    ContainerType::List,
    ContainerType::MovableList,
    ContainerType::Text,
    ContainerType::Tree,
    #[cfg(feature = "counter")]
    ContainerType::Counter,
];

pub fn ensure_by_kind(map: &MapHandler, key: &str, kind: ContainerType) -> LoroResult<Handler> {
    Ok(match kind {
        ContainerType::Map => Handler::Map(map.ensure_mergeable_map(key)?),
        ContainerType::List => Handler::List(map.ensure_mergeable_list(key)?),
        ContainerType::MovableList => Handler::MovableList(map.ensure_mergeable_movable_list(key)?),
        ContainerType::Text => Handler::Text(map.ensure_mergeable_text(key)?),
        ContainerType::Tree => Handler::Tree(map.ensure_mergeable_tree(key)?),
        #[cfg(feature = "counter")]
        ContainerType::Counter => Handler::Counter(map.ensure_mergeable_counter(key)?),
        other => panic!("unsupported mergeable container kind: {other:?}"),
    })
}

pub fn write_sample_op(handler: &Handler, tag: &str) -> LoroResult<()> {
    match handler {
        Handler::Map(m) => m.insert(tag, tag),
        Handler::List(l) => l.insert(0, tag),
        Handler::MovableList(ml) => ml.insert(0, tag),
        Handler::Text(t) => t.insert(0, tag, PosType::Unicode),
        Handler::Tree(tr) => {
            let id = tr.create(TreeParentId::Root)?;
            tr.get_meta(id)?.insert("tag", tag)
        }
        #[cfg(feature = "counter")]
        Handler::Counter(c) => c.increment(1.0),
        other => panic!("unsupported mergeable handler: {other:?}"),
    }
}

pub fn shallow_snapshot_of(doc: &LoroDoc) -> Vec<u8> {
    let frontiers = doc.state_frontiers();
    doc.export(ExportMode::ShallowSnapshot(Cow::Owned(frontiers)))
        .unwrap()
}

pub fn assert_container_path(doc: &LoroDoc, cid: &ContainerID, keys: &[&str], msg: &str) {
    let path = doc.get_path_to_container(cid).expect(msg);
    let indexes: Vec<Index> = path.into_iter().map(|(_, idx)| idx).collect();
    let expected: Vec<Index> = keys.iter().map(|k| Index::Key((*k).into())).collect();
    assert_eq!(indexes, expected, "{msg}");
}

pub fn advance_clock(doc: &LoroDoc, map: &MapHandler, prefix: &str, steps: usize) {
    for i in 0..steps {
        map.insert(&format!("{prefix}_{i}"), i as i64).unwrap();
        doc.commit_then_renew();
    }
}

pub fn sync_all(docs: &[&LoroDoc]) {
    for _ in 0..2 {
        for i in 0..docs.len() {
            for j in (i + 1)..docs.len() {
                sync(docs[i], docs[j]);
            }
        }
    }
}

pub fn assert_all_converged(docs: &[&LoroDoc]) -> Value {
    let first = deep_json(docs[0]);
    for (idx, d) in docs.iter().enumerate().skip(1) {
        assert_eq!(deep_json(d), first, "peer {idx} diverged");
    }
    first
}

pub fn assert_arg_err<T: std::fmt::Debug>(res: LoroResult<T>, msg: &str) {
    let err = res.expect_err(msg);
    assert!(matches!(err, LoroError::ArgErr(_)), "{msg}; got {err:?}");
}

pub fn expect_container(value: Option<LoroValue>, label: &str) -> ContainerID {
    match value {
        Some(LoroValue::Container(id)) => id,
        other => panic!("expected {label} to be a container value, got {other:?}"),
    }
}

#[cfg(feature = "counter")]
pub fn seed_counter_doc(peer: u64, delta: f64) -> (LoroDoc, MapHandler, CounterHandler) {
    let d = doc(peer);
    let root = d.get_map("state");
    let counter = root.ensure_mergeable_counter("revision").unwrap();
    counter.increment(delta).unwrap();
    d.commit_then_renew();
    (d, root, counter)
}
