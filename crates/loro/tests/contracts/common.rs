#![allow(dead_code)]

use loro::{
    Container, LoroDoc, LoroList, LoroMovableList, LoroResult, LoroText, LoroTree, LoroValue,
    TextDelta, ToJson, ValueOrContainer,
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
