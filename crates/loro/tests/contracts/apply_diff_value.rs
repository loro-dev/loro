use crate::common::{ld_del, ld_ins, ld_ret, td_del, td_ins, td_ret};
use std::borrow::Cow;

use loro::event::{Diff, DiffBatch, MapDelta};
use loro::{
    ApplyDiff, Container, ContainerID, ContainerType, Index, LoroDoc, LoroValue, ToJson,
    TreeParentId, ValueOrContainer, ID,
};
use serde_json::json;

fn map_diff(entries: &[(&'static str, Option<ValueOrContainer>)]) -> Diff<'static> {
    Diff::Map(MapDelta {
        updated: entries
            .iter()
            .map(|(k, v)| (Cow::Borrowed(*k), v.clone()))
            .collect(),
    })
}

#[test]
fn apply_diff_shallow_updates_strings_lists_and_maps() -> anyhow::Result<()> {
    let mut text = LoroValue::from("abcdef");
    let mut list = LoroValue::from(vec![1, 2, 3, 4]);
    let mut map = LoroValue::from(std::collections::HashMap::from([
        ("keep".to_string(), "old".into()),
        ("remove".to_string(), "gone".into()),
    ]));

    let text_diff = Diff::Text(vec![
        td_ret(2, &[]),
        td_del(2),
        td_ins("XY", &[("bold", true.into())]),
        td_ret(2, &[]),
    ]);
    text.apply_diff_shallow(&[text_diff.into()]);
    assert_eq!(text.to_json_value(), json!("abXYef"));

    let list_diff = Diff::List(vec![
        ld_ret(1),
        ld_del(1),
        ld_ins(
            vec![
                ValueOrContainer::Value(9.into()),
                ValueOrContainer::Value(8.into()),
            ],
            false,
        ),
        ld_ret(1),
    ]);
    list.apply_diff_shallow(&[list_diff.into()]);
    assert_eq!(list.to_json_value(), json!([1, 9, 8, 3, 4]));

    let map_diff = map_diff(&[
        ("keep", Some(ValueOrContainer::Value("updated".into()))),
        ("added", Some(ValueOrContainer::Value(42.into()))),
        ("remove", None),
    ]);
    map.apply_diff_shallow(&[map_diff.into()]);
    assert_eq!(map.to_json_value(), json!({"keep": "updated", "added": 42}));

    Ok(())
}

#[test]
fn apply_diff_roundtrips_container_values_and_diff_batches() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let embedded_map = doc.get_map("embedded_map");
    embedded_map.insert("kind", "map")?;
    let embedded_text = doc.get_text("embedded_text");
    embedded_text.insert(0, "nested")?;
    doc.commit();

    let mut batch = DiffBatch::default();
    let text_cid = ContainerID::new_normal(ID::new(1, 1), ContainerType::Text);
    let list_cid = ContainerID::new_normal(ID::new(1, 2), ContainerType::List);
    let map_cid = ContainerID::new_normal(ID::new(1, 3), ContainerType::Map);

    let text_diff = Diff::Text(vec![
        td_ret(1, &[]),
        td_del(2),
        td_ins("Z", &[]),
        td_ret(1, &[]),
    ]);
    let list_diff = Diff::List(vec![ld_ins(
        vec![
            ValueOrContainer::Container(Container::Map(embedded_map)),
            ValueOrContainer::Value(1.into()),
        ],
        false,
    )]);
    let map_diff = map_diff(&[
        (
            "nested",
            Some(ValueOrContainer::Container(Container::Text(embedded_text))),
        ),
        ("keep", Some(ValueOrContainer::Value(true.into()))),
        ("remove", None),
    ]);

    batch.push(text_cid.clone(), text_diff.clone()).unwrap();
    batch.push(list_cid, list_diff.clone()).unwrap();
    batch.push(map_cid, map_diff.clone()).unwrap();
    assert!(batch.push(text_cid, text_diff.clone()).is_err());
    assert_eq!(
        batch
            .iter()
            .map(|(cid, _)| cid.container_type())
            .collect::<Vec<_>>(),
        vec![ContainerType::Text, ContainerType::List, ContainerType::Map]
    );

    let mut text = LoroValue::from("abcd");
    text.apply_diff(&[text_diff.into()]);
    assert_eq!(text.to_json_value(), json!("aZd"));

    let mut list = LoroValue::from(Vec::<LoroValue>::new());
    list.apply_diff(&[list_diff.into()]);
    assert_eq!(list.to_json_value(), json!([{}, 1]));

    let mut map = LoroValue::from(std::collections::HashMap::<String, LoroValue>::new());
    map.apply_diff(&[map_diff.into()]);
    assert_eq!(map.to_json_value(), json!({"nested": "", "keep": true}));

    Ok(())
}

#[test]
fn apply_path_creates_nested_containers_and_updates_tree_nodes() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    let embedded_map = doc.get_map("embedded_map");
    embedded_map.insert("kind", "map")?;
    let embedded_text = doc.get_text("embedded_text");
    embedded_text.insert(0, "nested")?;
    doc.commit();

    let mut root = LoroValue::from(std::collections::HashMap::<String, LoroValue>::new());
    let title_path = vec![Index::Key("doc".into()), Index::Key("title".into())].into();
    root.apply(
        &title_path,
        &[Diff::Text(vec![td_ins("Hello", &[])]).into()],
    );

    let items_path = vec![Index::Key("doc".into()), Index::Key("items".into())].into();
    root.apply(
        &items_path,
        &[Diff::List(vec![ld_ins(
            vec![ValueOrContainer::Container(Container::Map(embedded_map))],
            false,
        )])
        .into()],
    );

    let meta_path = vec![Index::Key("doc".into()), Index::Key("meta".into())].into();
    root.apply(
        &meta_path,
        &[map_diff(&[(
            "label",
            Some(ValueOrContainer::Container(Container::Text(embedded_text))),
        )])
        .into()],
    );

    assert_eq!(
        root.to_json_value(),
        json!({
            "doc": {
                "title": "Hello",
                "items": [{}],
                "meta": {"label": ""}
            }
        })
    );

    let tree = doc.get_tree("tree");
    let root_id = tree.create(TreeParentId::Root)?;
    tree.get_meta(root_id)?.insert("kind", "tree")?;
    doc.commit();
    let fractional_index = tree.fractional_index(root_id).unwrap();

    let mut tree_value = tree.get_value_with_meta();
    let node_path = vec![Index::Node(root_id)].into();
    tree_value.apply(
        &node_path,
        &[map_diff(&[("flag", Some(ValueOrContainer::Value(true.into())))]).into()],
    );

    assert_eq!(
        tree_value.to_json_value(),
        json!([{
            "id": root_id.to_string(),
            "parent": null,
            "meta": {"kind": "tree", "flag": true},
            "index": 0,
            "children": [],
            "fractional_index": fractional_index
        }])
    );

    Ok(())
}
