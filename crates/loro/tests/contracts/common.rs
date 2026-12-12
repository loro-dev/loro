#![allow(dead_code)]

use loro::{
    event::ListDiffItem, Container, ExportMode, LoroDoc, LoroError, LoroList, LoroMovableList,
    LoroResult, LoroText, LoroTree, LoroValue, TextDelta, ToJson, ValueOrContainer,
};
use rustc_hash::FxHashMap;
use serde_json::Value;

pub fn deep_json(doc: &LoroDoc) -> Value {
    doc.get_deep_value().to_json_value()
}

pub fn results_json(values: impl AsRef<[ValueOrContainer]>) -> Value {
    Value::Array(
        values
            .as_ref()
            .iter()
            .map(|value| value.get_deep_value().to_json_value())
            .collect(),
    )
}

pub fn strings(values: Vec<ValueOrContainer>) -> Vec<String> {
    values
        .into_iter()
        .map(|value| {
            value
                .as_value()
                .expect("result should be a value")
                .as_string()
                .expect("result should be a string")
                .to_string()
        })
        .collect()
}

pub fn sorted_strings(values: Vec<ValueOrContainer>) -> Vec<String> {
    let mut values = strings(values);
    values.sort();
    values
}

pub fn assert_tree_error<T: std::fmt::Debug>(result: LoroResult<T>, expected: &str) {
    let err = result.expect_err("tree operation should fail");
    assert_eq!(err.to_string(), expected);
}

pub fn byte_pos(s: &str, char_index: usize) -> usize {
    s.char_indices()
        .nth(char_index)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

pub fn utf16_pos(s: &str, char_index: usize) -> usize {
    s.chars().take(char_index).map(|c| c.len_utf16()).sum()
}

pub fn expect_text(value: ValueOrContainer) -> LoroText {
    match value {
        ValueOrContainer::Container(Container::Text(text)) => text,
        other => panic!("expected text container, found {other:?}"),
    }
}

pub fn expect_list(value: ValueOrContainer) -> LoroList {
    match value {
        ValueOrContainer::Container(Container::List(list)) => list,
        other => panic!("expected list container, found {other:?}"),
    }
}

pub fn expect_movable_list(value: ValueOrContainer) -> LoroMovableList {
    match value {
        ValueOrContainer::Container(Container::MovableList(list)) => list,
        other => panic!("expected movable list container, found {other:?}"),
    }
}

pub fn expect_tree(value: ValueOrContainer) -> LoroTree {
    match value {
        ValueOrContainer::Container(Container::Tree(tree)) => tree,
        other => panic!("expected tree container, found {other:?}"),
    }
}

pub fn text_insert(insert: &str, attributes: Option<FxHashMap<String, LoroValue>>) -> TextDelta {
    TextDelta::Insert {
        insert: insert.to_string(),
        attributes,
    }
}

pub fn text_insert_plain(insert: &str) -> TextDelta {
    text_insert(insert, None)
}

pub fn text_retain(retain: usize) -> TextDelta {
    TextDelta::Retain {
        retain,
        attributes: None,
    }
}

pub fn peer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

pub fn send(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

pub fn sync(a: &LoroDoc, b: &LoroDoc) {
    send(a, b);
    send(b, a);
}

pub fn attrs(
    pairs: impl IntoIterator<Item = (&'static str, LoroValue)>,
) -> FxHashMap<String, LoroValue> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn td_ins(insert: &str, pairs: &[(&'static str, LoroValue)]) -> TextDelta {
    text_insert(
        insert,
        (!pairs.is_empty()).then(|| attrs(pairs.iter().cloned())),
    )
}

pub fn td_ret(retain: usize, pairs: &[(&'static str, LoroValue)]) -> TextDelta {
    TextDelta::Retain {
        retain,
        attributes: (!pairs.is_empty()).then(|| attrs(pairs.iter().cloned())),
    }
}

pub fn td_del(delete: usize) -> TextDelta {
    TextDelta::Delete { delete }
}

pub fn ld_ins(values: Vec<ValueOrContainer>, is_move: bool) -> ListDiffItem {
    ListDiffItem::Insert {
        insert: values,
        is_move,
    }
}

pub fn ld_del(delete: usize) -> ListDiffItem {
    ListDiffItem::Delete { delete }
}

pub fn ld_ret(retain: usize) -> ListDiffItem {
    ListDiffItem::Retain { retain }
}

pub fn assert_arg_error<T: std::fmt::Debug>(result: LoroResult<T>) {
    let err = result.expect_err("expected ArgErr");
    assert!(
        matches!(err, LoroError::ArgErr(_)),
        "unexpected error: {err:?}"
    );
}

pub fn assert_out_of_bound<T: std::fmt::Debug>(result: LoroResult<T>) {
    let err = result.expect_err("expected OutOfBound");
    assert!(
        matches!(err, LoroError::OutOfBound { .. }),
        "unexpected error: {err:?}"
    );
}

pub fn assert_container_deleted<T: std::fmt::Debug>(result: LoroResult<T>) {
    let err = result.expect_err("expected ContainerDeleted");
    assert!(
        matches!(err, LoroError::ContainerDeleted { .. }),
        "unexpected error: {err:?}"
    );
}

#[cfg(feature = "jsonpath")]
pub fn assert_jp_strs(doc: &LoroDoc, query: &str, expected: &[&str]) {
    let values = strings(doc.jsonpath(query).unwrap());
    let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(values, exp, "query: {query}");
}

#[cfg(feature = "jsonpath")]
pub fn assert_jp_sorted(doc: &LoroDoc, query: &str, expected: &[&str]) {
    let values = sorted_strings(doc.jsonpath(query).unwrap());
    let mut exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
    exp.sort();
    assert_eq!(values, exp, "query: {query}");
}
