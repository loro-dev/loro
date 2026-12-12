#![allow(dead_code)]

use fractional_index::FractionalIndex;
use loro_delta::array_vec::ArrayVec;
use loro_internal::{
    delta::{ResolvedMapDelta, ResolvedMapValue, TreeDiff, TreeDiffItem, TreeExternalDiff},
    event::{ListDeltaMeta, ListDiff, ListDiffInsertItem, TextDiff, TextMeta},
    handler::ValueOrHandler,
    HandlerTrait, IdLp, LoroValue, StringSlice, TextHandler, ToJson, TreeID, TreeParentId,
};
use serde_json::Value;

pub fn value_or_handler_json(value: ValueOrHandler) -> Value {
    match value {
        ValueOrHandler::Value(value) => value.to_json_value(),
        ValueOrHandler::Handler(handler) => handler.get_deep_value().to_json_value(),
    }
}

pub fn richtext_json(text: &TextHandler) -> Value {
    text.get_richtext_value().to_json_value()
}

pub fn first_text_chunk(text: &TextHandler) -> String {
    let mut first = String::new();
    text.iter(|chunk| {
        first.push_str(chunk);
        false
    });
    first
}

pub fn list_values(values: impl IntoIterator<Item = LoroValue>) -> ListDiffInsertItem {
    let mut array = ArrayVec::new();
    for value in values {
        array.push(ValueOrHandler::Value(value)).unwrap();
    }
    array
}

pub fn list_insert(values: impl IntoIterator<Item = LoroValue>, from_move: bool) -> ListDiff {
    let mut diff = ListDiff::new();
    diff.push_insert(list_values(values), ListDeltaMeta { from_move });
    diff
}

pub fn text_insert(value: &str) -> TextDiff {
    let mut diff = TextDiff::new();
    diff.push_insert(StringSlice::from(value), TextMeta::default());
    diff
}

pub fn map_diff(key: &str, value: Option<LoroValue>, lamport: u32) -> ResolvedMapDelta {
    ResolvedMapDelta::new().with_entry(
        key.into(),
        ResolvedMapValue {
            value: value.map(ValueOrHandler::Value),
            idlp: IdLp::new(1, lamport),
        },
    )
}

pub fn tree_create(target: TreeID, index: usize) -> TreeDiff {
    TreeDiff {
        diff: vec![TreeDiffItem {
            target,
            action: TreeExternalDiff::Create {
                parent: TreeParentId::Root,
                index,
                position: FractionalIndex::default(),
            },
        }],
    }
}
