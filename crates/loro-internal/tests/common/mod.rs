#![allow(dead_code)]

use loro_common::{LoroError, LoroResult, LoroValue};
use loro_internal::{handler::TextDelta, loro::ExportMode, FxHashMap, LoroDoc, ToJson};
use serde_json::Value;

pub fn doc(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(peer).unwrap();
    doc
}

pub fn export_all(doc: &LoroDoc) -> Vec<u8> {
    doc.export(ExportMode::all_updates()).unwrap()
}

pub fn snapshot_of(doc: &LoroDoc) -> Vec<u8> {
    doc.export(ExportMode::Snapshot).unwrap()
}

pub fn send(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

pub fn sync(a: &LoroDoc, b: &LoroDoc) {
    send(b, a);
    send(a, b);
}

pub fn deep_json(doc: &LoroDoc) -> Value {
    doc.get_deep_value().to_json_value()
}

pub fn assert_oob<T: std::fmt::Debug>(res: LoroResult<T>) {
    assert!(
        matches!(res, Err(LoroError::OutOfBound { .. })),
        "expected OutOfBound, got {res:?}"
    );
}

#[derive(Debug, Clone, Copy)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn gen_range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next() as usize) % upper
        }
    }
}

pub fn attrs(
    pairs: impl IntoIterator<Item = (&'static str, LoroValue)>,
) -> FxHashMap<String, LoroValue> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn td_ins(insert: &str, attributes: Option<FxHashMap<String, LoroValue>>) -> TextDelta {
    TextDelta::Insert {
        insert: insert.to_string(),
        attributes,
    }
}

pub fn td_ret(retain: usize, attributes: Option<FxHashMap<String, LoroValue>>) -> TextDelta {
    TextDelta::Retain { retain, attributes }
}

pub fn td_del(delete: usize) -> TextDelta {
    TextDelta::Delete { delete }
}
