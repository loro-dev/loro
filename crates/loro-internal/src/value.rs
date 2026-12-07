use crate::{
    container::richtext::richtext_state::{unicode_to_utf8_index, utf16_to_utf8_index},
    event::{Diff, Index, Path, TextDiff, TextDiffItem, TextMeta},
    handler::ValueOrHandler,
};
use generic_btree::rle::HasLength;
use loro_common::ContainerType;
pub use loro_common::LoroValue;

mod to_json_impl {
    use super::*;

    // TODO: rename this trait
    pub trait ToJson {
        fn to_json_value(&self) -> serde_json::Value;
        fn to_json(&self) -> String {
            self.to_json_value().to_string()
        }
        fn to_json_pretty(&self) -> String {
            serde_json::to_string_pretty(&self.to_json_value()).unwrap()
        }
        fn from_json(s: &str) -> Self;
    }

    impl ToJson for LoroValue {
        fn to_json_value(&self) -> serde_json::Value {
            serde_json::to_value(self).unwrap()
        }

        fn to_json(&self) -> String {
            serde_json::to_string(self).unwrap()
        }

        fn to_json_pretty(&self) -> String {
            serde_json::to_string_pretty(self).unwrap()
        }

        #[allow(unused)]
        fn from_json(s: &str) -> Self {
            serde_json::from_str(s).unwrap()
        }
    }

    pub(super) fn diff_item_to_json_value(
        item: &TextDiffItem,
    ) -> (serde_json::Value, Option<serde_json::Value>) {
        match item {
            loro_delta::DeltaItem::Retain { len, attr } => {
                let mut map = serde_json::Map::new();
                map.insert("retain".into(), serde_json::to_value(len).unwrap());
                if !attr.is_empty() {
                    map.insert("attributes".into(), attr.to_json_value());
                }
                (serde_json::Value::Object(map), None)
            }
            loro_delta::DeltaItem::Replace {
                value,
                attr,
                delete,
            } => {
                let mut a = None;
                let mut b = None;
                if value.rle_len() > 0 {
                    let mut map = serde_json::Map::new();
                    map.insert("insert".into(), serde_json::to_value(value).unwrap());
                    if !attr.is_empty() {
                        map.insert("attributes".into(), attr.to_json_value());
                    }
                    a = Some(serde_json::Value::Object(map));
                }
                if *delete > 0 {
                    let mut map = serde_json::Map::new();
                    map.insert("delete".into(), serde_json::to_value(delete).unwrap());
                    b = Some(serde_json::Value::Object(map));
                }

                if a.is_none() {
                    a = std::mem::take(&mut b);
                    if a.is_none() {
                        let mut map = serde_json::Map::new();
                        map.insert("retain".into(), serde_json::to_value(0).unwrap());
                        a = Some(serde_json::Value::Object(map));
                    }
                }
                (a.unwrap(), b)
            }
        }
    }

    fn diff_item_from_json(v: serde_json::Value) -> TextDiffItem {
        let serde_json::Value::Object(map) = v else {
            panic!("Invalid delta item: {:?}", v);
        };
        if map.contains_key("retain") {
            let len = map["retain"].as_u64().unwrap();
            let meta = if let Some(meta) = map.get("attributes") {
                TextMeta::from_json(meta.to_string().as_str())
            } else {
                TextMeta::default()
            };
            TextDiffItem::Retain {
                len: len as usize,
                attr: meta,
            }
        } else if map.contains_key("insert") {
            let value = map["insert"].as_str().unwrap().to_string().into();
            let meta = if let Some(meta) = map.get("attributes") {
                TextMeta::from_json(meta.to_string().as_str())
            } else {
                TextMeta::default()
            };
            TextDiffItem::Replace {
                value,
                attr: meta,
                delete: 0,
            }
        } else if map.contains_key("delete") {
            let len = map["delete"].as_u64().unwrap();
            TextDiffItem::new_delete(len as usize)
        } else {
            panic!("Invalid delta item: {:?}", map);
        }
    }

    impl ToJson for TextDiff {
        fn to_json_value(&self) -> serde_json::Value {
            let mut vec = Vec::new();
            for item in self.iter() {
                let (a, b) = diff_item_to_json_value(item);
                vec.push(a);
                if let Some(b) = b {
                    vec.push(b);
                }
            }
            serde_json::Value::Array(vec)
        }

        fn from_json(s: &str) -> Self {
            let vec: Vec<serde_json::Value> = serde_json::from_str(s).unwrap();
            let mut ans = TextDiff::new();
            for item in vec.into_iter() {
                ans.push(diff_item_from_json(item));
            }
            ans
        }
    }
}

pub use to_json_impl::ToJson;
#[cfg(test)]
use to_json_impl::diff_item_to_json_value;

#[derive(Debug, PartialEq, Eq)]
enum TypeHint {
    Map,
    Text,
    List,
    Tree,
    #[cfg(feature = "counter")]
    Counter,
}

pub trait ApplyDiff {
    fn apply_diff_shallow(&mut self, diff: &[Diff]);
    fn apply_diff(&mut self, diff: &[Diff]);
    fn apply(&mut self, path: &Path, diff: &[Diff]);
}

fn apply_diff_inner(target: &mut LoroValue, diff: &[Diff], shallow: bool) {
    let resolve = |v: &ValueOrHandler| {
        if shallow {
            v.to_value()
        } else {
            unresolved_to_collection(v)
        }
    };
    match target {
        LoroValue::String(value) => {
            let mut s = value.to_string();
            for item in diff.iter() {
                let delta = item.as_text().unwrap();
                let mut index = 0;
                for delta_item in delta.iter() {
                    match delta_item {
                        loro_delta::DeltaItem::Retain { len, .. } => index += len,
                        loro_delta::DeltaItem::Replace { value, delete, .. } => {
                            let (start, end) = if !shallow {
                                (index, index + *delete)
                            } else if cfg!(feature = "wasm") {
                                (
                                    utf16_to_utf8_index(&s, index).unwrap(),
                                    utf16_to_utf8_index(&s, index + *delete).unwrap(),
                                )
                            } else {
                                (
                                    unicode_to_utf8_index(&s, index).unwrap(),
                                    unicode_to_utf8_index(&s, index + *delete).unwrap(),
                                )
                            };
                            s.replace_range(start..end, value.as_str());
                            index += value.len_bytes();
                        }
                    }
                }
            }
            *value = s.into();
        }
        LoroValue::List(seq) => {
            if matches!(diff.first(), Some(Diff::Tree(_))) {
                unimplemented!()
            }
            let seq = seq.make_mut();
            for item in diff.iter() {
                let delta = item.as_list().unwrap();
                let mut index = 0;
                for delta_item in delta.iter() {
                    match delta_item {
                        loro_delta::DeltaItem::Retain { len, .. } => index += len,
                        loro_delta::DeltaItem::Replace { value, delete, .. } => {
                            seq.splice(index..index + *delete, value.iter().map(&resolve));
                            index += value.len();
                        }
                    }
                }
            }
        }
        LoroValue::Map(map) => {
            for item in diff.iter() {
                let Diff::Map(diff) = item else {
                    unreachable!();
                };
                let map = map.make_mut();
                for (key, value) in diff.updated.iter() {
                    match &value.value {
                        Some(value) => {
                            map.insert(key.to_string(), resolve(value));
                        }
                        None => {
                            map.remove(key.as_str());
                        }
                    }
                }
            }
        }
        _ => unreachable!(),
    }
}

impl ApplyDiff for LoroValue {
    fn apply_diff_shallow(&mut self, diff: &[Diff]) {
        apply_diff_inner(self, diff, true);
    }

    fn apply_diff(&mut self, diff: &[Diff]) {
        apply_diff_inner(self, diff, false);
    }

    fn apply(&mut self, path: &Path, diff: &[Diff]) {
        if diff.is_empty() {
            return;
        }

        let hint = match diff[0] {
            Diff::List(_) => TypeHint::List,
            Diff::Text(_) => TypeHint::Text,
            Diff::Map(_) => TypeHint::Map,
            Diff::Tree(_) => TypeHint::Tree,
            #[cfg(feature = "counter")]
            Diff::Counter(_) => TypeHint::Counter,
            Diff::Unknown => unreachable!(),
        };
        let value = {
            let mut hints = Vec::with_capacity(path.len());
            for item in path.iter().skip(1) {
                match item {
                    Index::Key(_) => hints.push(TypeHint::Map),
                    Index::Seq(_) => hints.push(TypeHint::List),
                    Index::Node(_) => hints.push(TypeHint::Tree),
                }
            }

            hints.push(hint);
            let mut value: &mut LoroValue = self;
            for (item, hint) in path.iter().zip(hints.iter()) {
                match item {
                    Index::Key(key) => {
                        let m = value.as_map_mut().unwrap();
                        let map = m.make_mut();
                        value = map.entry(key.to_string()).or_insert_with(|| match hint {
                            TypeHint::Map => LoroValue::Map(Default::default()),
                            TypeHint::Text => LoroValue::String(Default::default()),
                            TypeHint::List => LoroValue::List(Default::default()),
                            TypeHint::Tree => LoroValue::List(Default::default()),
                            #[cfg(feature = "counter")]
                            TypeHint::Counter => LoroValue::Double(0.),
                        })
                    }
                    Index::Seq(index) => {
                        let l = value.as_list_mut().unwrap();
                        let list = l.make_mut();
                        value = list.get_mut(*index).unwrap();
                    }
                    Index::Node(tree_id) => {
                        let l = value.as_list_mut().unwrap();
                        let list = l.make_mut();
                        let Some(map) = list.iter_mut().find(|x| {
                            let id = x.as_map().unwrap().get("id").unwrap().as_string().unwrap();
                            id.as_ref() == tree_id.to_string()
                        }) else {
                            // delete node first
                            return;
                        };
                        let map_mut = map.as_map_mut().unwrap().make_mut();
                        let meta = map_mut.get_mut("meta").unwrap();
                        if meta.is_container() {
                            *meta = ContainerType::Map.default_value();
                        }
                        value = meta
                    }
                }
            }
            value
        };
        value.apply_diff(diff);
    }
}

pub(crate) fn unresolved_to_collection(v: &ValueOrHandler) -> LoroValue {
    match v {
        ValueOrHandler::Value(v) => v.clone(),
        ValueOrHandler::Handler(c) => c.c_type().default_value(),
    }
}

#[cfg(test)]
mod tests {
    use loro_common::IdLp;
    use loro_delta::{array_vec::ArrayVec, DeltaItem as EventDeltaItem};
    use loro_common::FxHashMap;

    use crate::{
        event::{ListDeltaMeta, ListDiff, ListDiffInsertItem},
        handler::{Handler, HandlerTrait},
        utils::string_slice::StringSlice,
        LoroDoc,
    };

    use super::*;

    fn text_diff(items: Vec<TextDiffItem>) -> TextDiff {
        let mut diff = TextDiff::new();
        for item in items {
            diff.push(item);
        }
        diff
    }

    fn list_values(values: Vec<LoroValue>) -> ListDiffInsertItem {
        let mut array = ArrayVec::new();
        for value in values {
            array.push(ValueOrHandler::Value(value)).unwrap();
        }
        array
    }

    fn list_diff(items: Vec<crate::event::ListDiffItem>) -> ListDiff {
        let mut diff = ListDiff::new();
        for item in items {
            diff.push(item);
        }
        diff
    }

    fn map_value(value: Option<LoroValue>, lamport: u32) -> crate::delta::ResolvedMapValue {
        crate::delta::ResolvedMapValue {
            value: value.map(ValueOrHandler::Value),
            idlp: IdLp::new(1, lamport),
        }
    }

    #[test]
    fn text_diff_json_splits_replace_with_insert_and_delete_entries() {
        let diff = text_diff(vec![TextDiffItem::Replace {
            value: StringSlice::from("new"),
            attr: TextMeta::default(),
            delete: 2,
        }]);

        assert_eq!(
            diff.to_json_value(),
            serde_json::json!([{"insert": "new"}, {"delete": 2}])
        );
        assert_eq!(
            TextDiff::from_json(r#"[{"retain":1},{"insert":"x"},{"delete":2}]"#).to_json_value(),
            serde_json::json!([{"retain": 1}, {"insert": "x"}, {"delete": 2}])
        );

        let (empty_replace, follow_up) = diff_item_to_json_value(&TextDiffItem::Replace {
            value: StringSlice::from(""),
            attr: TextMeta::default(),
            delete: 0,
        });
        assert_eq!(empty_replace, serde_json::json!({"retain": 0}));
        assert_eq!(follow_up, None);
    }

    #[test]
    fn apply_diff_updates_string_list_and_map_values() {
        let mut text = LoroValue::String("aéz".into());
        text.apply_diff_shallow(&[Diff::Text(text_diff(vec![
            TextDiffItem::Retain {
                len: 1,
                attr: TextMeta::default(),
            },
            TextDiffItem::Replace {
                value: StringSlice::from("bc"),
                attr: TextMeta::default(),
                delete: 1,
            },
        ]))]);
        assert_eq!(text, LoroValue::String("abcz".into()));

        let mut list =
            LoroValue::List(vec![LoroValue::I64(1), LoroValue::I64(2), LoroValue::I64(3)].into());
        list.apply_diff(&[Diff::List(list_diff(vec![
            EventDeltaItem::Retain {
                len: 1,
                attr: ListDeltaMeta::default(),
            },
            EventDeltaItem::Replace {
                value: list_values(vec![LoroValue::I64(20), LoroValue::I64(21)]),
                attr: ListDeltaMeta::default(),
                delete: 1,
            },
        ]))]);
        assert_eq!(
            list,
            LoroValue::List(
                vec![
                    LoroValue::I64(1),
                    LoroValue::I64(20),
                    LoroValue::I64(21),
                    LoroValue::I64(3),
                ]
                .into()
            )
        );

        let mut map = LoroValue::Map(
            FxHashMap::from_iter([
                ("keep".to_string(), LoroValue::I64(1)),
                ("remove".to_string(), LoroValue::I64(2)),
            ])
            .into(),
        );
        map.apply_diff(&[Diff::Map(
            crate::delta::ResolvedMapDelta::new()
                .with_entry("add".into(), map_value(Some(LoroValue::I64(3)), 1))
                .with_entry("remove".into(), map_value(None, 2)),
        )]);
        let map = map.as_map().unwrap();
        assert_eq!(map.get("keep"), Some(&LoroValue::I64(1)));
        assert_eq!(map.get("add"), Some(&LoroValue::I64(3)));
        assert_eq!(map.get("remove"), None);
    }

    #[test]
    fn apply_creates_missing_nested_values_from_path_and_diff_hint() {
        let mut root = LoroValue::Map(Default::default());
        let mut title_path = Path::new();
        title_path.push(Index::Key("doc".into()));
        title_path.push(Index::Key("title".into()));
        root.apply(
            &title_path,
            &[Diff::Text(text_diff(vec![TextDiffItem::Replace {
                value: StringSlice::from("Loro"),
                attr: TextMeta::default(),
                delete: 0,
            }]))],
        );

        assert_eq!(
            root.to_json_value(),
            serde_json::json!({"doc": {"title": "Loro"}})
        );

        let mut tags_path = Path::new();
        tags_path.push(Index::Key("doc".into()));
        tags_path.push(Index::Key("tags".into()));
        root.apply(
            &tags_path,
            &[Diff::List(list_diff(vec![EventDeltaItem::Replace {
                value: list_values(vec![
                    LoroValue::String("crdt".into()),
                    LoroValue::String("rust".into()),
                ]),
                attr: ListDeltaMeta::default(),
                delete: 0,
            }]))],
        );
        assert_eq!(
            root.to_json_value(),
            serde_json::json!({"doc": {"title": "Loro", "tags": ["crdt", "rust"]}})
        );
    }

    #[test]
    fn unresolved_container_handlers_apply_as_default_collection_values() {
        let doc = LoroDoc::new_auto_commit();
        let map_handler = Handler::new_unattached(ContainerType::Map).unwrap();
        let text_handler = Handler::new_unattached(ContainerType::Text).unwrap();
        let attached_list = doc.get_list("list").to_handler();

        assert_eq!(
            unresolved_to_collection(&ValueOrHandler::Handler(map_handler)),
            LoroValue::Map(Default::default())
        );
        assert_eq!(
            unresolved_to_collection(&ValueOrHandler::Handler(text_handler)),
            LoroValue::String(Default::default())
        );
        assert_eq!(
            unresolved_to_collection(&ValueOrHandler::Handler(attached_list)),
            LoroValue::List(Default::default())
        );
        assert_eq!(
            unresolved_to_collection(&ValueOrHandler::Value(LoroValue::Bool(true))),
            LoroValue::Bool(true)
        );
    }
}

#[cfg(feature = "wasm")]
pub mod wasm {
    use crate::{
        delta::{StyleMeta, TreeDiff, TreeDiffItem, TreeExternalDiff},
        event::{Index, TextDiff, TextDiffItem, TextMeta},
        TreeParentId,
    };
    use fractional_index::FractionalIndex;
    use generic_btree::rle::HasLength;
    use js_sys::{Array, Object};
    use loro_common::{LoroValue, TreeID};
    use wasm_bindgen::{__rt::IntoJsResult, JsCast, JsValue};

    impl From<Index> for JsValue {
        fn from(value: Index) -> Self {
            match value {
                Index::Key(key) => JsValue::from_str(&key),
                Index::Seq(num) => JsValue::from_f64(num as f64),
                Index::Node(node) => node.into(),
            }
        }
    }

    fn set_prop(obj: &Object, key: &str, val: &JsValue) {
        js_sys::Reflect::set(obj, &JsValue::from_str(key), val).unwrap();
    }

    fn set_parent_pos(
        obj: &Object,
        parent: &TreeParentId,
        index: usize,
        position: &FractionalIndex,
    ) {
        set_prop(obj, "parent", &JsValue::from(parent.tree_id()));
        set_prop(obj, "index", &index.into());
        set_prop(obj, "fractionalIndex", &position.to_string().into());
    }

    fn set_old_parent(obj: &Object, old_parent: &TreeParentId, old_index: usize) {
        set_prop(obj, "oldParent", &JsValue::from(old_parent.tree_id()));
        set_prop(obj, "oldIndex", &old_index.into());
    }

    fn get_prop(obj: &Object, key: &str) -> Result<JsValue, String> {
        js_sys::Reflect::get(obj, &JsValue::from_str(key))
            .map_err(|e| format!("Failed to get {key}: {e:?}"))
    }

    fn get_string(obj: &Object, key: &str) -> Result<String, String> {
        get_prop(obj, key)?
            .as_string()
            .ok_or_else(|| format!("{key} is not a string"))
    }

    fn get_usize(obj: &Object, key: &str) -> Result<usize, String> {
        Ok(get_prop(obj, key)?
            .as_f64()
            .ok_or_else(|| format!("{key} is not a number"))? as usize)
    }

    fn get_parent(obj: &Object, key: &str) -> Result<TreeParentId, String> {
        let v = get_prop(obj, key)?;
        let id = if v.is_null() || v.is_undefined() {
            None
        } else {
            Some(TreeID::try_from(v).map_err(|e| format!("Failed to parse {key}: {e}"))?)
        };
        Ok(TreeParentId::from(id))
    }

    impl From<&TreeDiff> for JsValue {
        fn from(value: &TreeDiff) -> Self {
            let array = Array::new();
            for diff in value.diff.iter() {
                let obj = Object::new();
                set_prop(&obj, "target", &diff.target.into());
                match &diff.action {
                    TreeExternalDiff::Create {
                        parent,
                        index,
                        position,
                    } => {
                        set_prop(&obj, "action", &"create".into());
                        set_parent_pos(&obj, parent, *index, position);
                    }
                    TreeExternalDiff::Delete {
                        old_parent,
                        old_index,
                    } => {
                        set_prop(&obj, "action", &"delete".into());
                        set_old_parent(&obj, old_parent, *old_index);
                    }
                    TreeExternalDiff::Move {
                        parent,
                        index,
                        position,
                        old_parent,
                        old_index,
                    } => {
                        set_prop(&obj, "action", &"move".into());
                        set_parent_pos(&obj, parent, *index, position);
                        set_old_parent(&obj, old_parent, *old_index);
                    }
                }
                array.push(&obj);
            }
            array.into_js_result().unwrap()
        }
    }

    impl TryFrom<&JsValue> for TreeDiff {
        type Error = String;

        fn try_from(value: &JsValue) -> Result<Self, Self::Error> {
            if !value.is_array() {
                return Err("Expected an array".to_string());
            }

            let len_val = js_sys::Reflect::get(value, &JsValue::from_str("length"))
                .map_err(|e| format!("Failed to read array length: {e:?}"))?;
            let Some(len_f64) = len_val.as_f64() else {
                return Err("Expected array length to be a number".to_string());
            };
            if !len_f64.is_finite() || len_f64 < 0.0 || len_f64 > u32::MAX as f64 {
                return Err("Array length out of range".to_string());
            }
            let len = len_f64 as u32;
            let mut diff = Vec::with_capacity((len as usize).min(1024));

            for i in 0..len {
                let item = js_sys::Reflect::get(value, &JsValue::from_f64(i as f64))
                    .map_err(|e| format!("Failed to read item at index {i}: {e:?}"))?;
                if !item.is_object() || item.is_null() {
                    return Err(format!("Item at index {i} is not an object"));
                }

                let obj = js_sys::Object::from(item);
                let target = TreeID::try_from(get_prop(&obj, "target")?)
                    .map_err(|e| format!("Failed to parse target: {e}"))?;
                let action = get_string(&obj, "action")?;

                let action = match action.as_str() {
                    "create" => TreeExternalDiff::Create {
                        parent: get_parent(&obj, "parent")?,
                        index: get_usize(&obj, "index")?,
                        position: FractionalIndex::from_hex_string(get_string(
                            &obj,
                            "fractionalIndex",
                        )?),
                    },
                    "move" => TreeExternalDiff::Move {
                        parent: get_parent(&obj, "parent")?,
                        index: get_usize(&obj, "index")?,
                        position: FractionalIndex::from_hex_string(get_string(
                            &obj,
                            "fractionalIndex",
                        )?),
                        old_parent: get_parent(&obj, "oldParent")?,
                        old_index: get_usize(&obj, "oldIndex")?,
                    },
                    "delete" => TreeExternalDiff::Delete {
                        old_parent: get_parent(&obj, "oldParent")?,
                        old_index: get_usize(&obj, "oldIndex")?,
                    },
                    action => Err(format!("Unknown tree diff action: {action}"))?,
                };

                diff.push(TreeDiffItem { target, action });
            }

            Ok(TreeDiff { diff })
        }
    }

    pub fn text_diff_to_js_value(diff: &TextDiff) -> JsValue {
        let arr = Array::new();
        let mut i = 0;
        for v in diff.iter() {
            let (a, b) = text_diff_item_to_js_value(v);
            arr.set(i as u32, a);
            i += 1;
            if let Some(b) = b {
                arr.set(i as u32, b);
                i += 1;
            }
        }

        arr.into_js_result().unwrap()
    }

    fn text_diff_item_to_js_value(value: &TextDiffItem) -> (JsValue, Option<JsValue>) {
        let make_obj = |key: &str, val: JsValue, attr: Option<&TextMeta>| {
            let obj = Object::new();
            set_prop(&obj, key, &val);
            if let Some(attr) = attr.filter(|a| !a.is_empty()) {
                set_prop(&obj, "attributes", &JsValue::from(attr));
            }
            obj.into_js_result().unwrap()
        };
        match value {
            loro_delta::DeltaItem::Retain { len, attr } => (
                make_obj("retain", JsValue::from_f64(*len as f64), Some(attr)),
                None,
            ),
            loro_delta::DeltaItem::Replace {
                value,
                attr,
                delete,
            } => {
                let mut a = (value.rle_len() > 0)
                    .then(|| make_obj("insert", JsValue::from_str(value.as_str()), Some(attr)));
                let mut b = (*delete > 0)
                    .then(|| make_obj("delete", JsValue::from_f64(*delete as f64), None));
                if a.is_none() {
                    a = std::mem::take(&mut b);
                }
                (a.unwrap(), b)
            }
        }
    }

    impl From<&StyleMeta> for JsValue {
        fn from(value: &StyleMeta) -> Self {
            let obj = Object::new();
            for (key, style) in value.iter() {
                set_prop(&obj, &key, &JsValue::from(style.data));
            }
            obj.into_js_result().unwrap()
        }
    }

    impl From<&TextMeta> for JsValue {
        fn from(value: &TextMeta) -> Self {
            let obj = Object::new();
            for (key, value) in value.0.iter() {
                set_prop(&obj, key, &JsValue::from(value.clone()));
            }
            obj.into_js_result().unwrap()
        }
    }

    impl TryFrom<&JsValue> for TextMeta {
        type Error = JsValue;

        fn try_from(value: &JsValue) -> Result<Self, Self::Error> {
            if value.is_null() || value.is_undefined() {
                return Ok(TextMeta::default());
            }

            let obj = value.dyn_ref::<Object>().ok_or("Expected an object")?;
            let mut meta = TextMeta::default();

            let entries = Object::entries(obj);
            for i in 0..entries.length() {
                let entry = entries.get(i);
                let entry_arr = entry.dyn_ref::<Array>().ok_or("Expected an array")?;
                let key = entry_arr
                    .get(0)
                    .as_string()
                    .ok_or("Expected a string key")?;
                let value = entry_arr.get(1);
                meta.0.insert(key, LoroValue::from(value));
            }

            Ok(meta)
        }
    }
}
