use crate::common::{deep_json, expect_list, expect_movable_list, expect_text, peer};
use std::{
    collections::{BTreeMap, HashSet},
    convert::TryInto,
    ops::Bound::{Included, Unbounded},
};

use loro::{
    kv_store::mem_store::MemKvConfig, CommitOptions, EncodedBlobMode, ExportMode, Frontiers,
    IdSpan, JsonOpContent, JsonSchema, KvStore, LoroDoc, LoroList, LoroMovableList, LoroResult,
    LoroText, LoroTree, MemKvStore, TreeParentId, VersionVector,
};
use pretty_assertions::assert_eq;

fn bytes_pairs<I, K, V>(iter: I) -> Vec<(Vec<u8>, Vec<u8>)>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<[u8]>,
    V: AsRef<[u8]>,
{
    iter.into_iter()
        .map(|(k, v)| (k.as_ref().to_vec(), v.as_ref().to_vec()))
        .collect()
}

fn collect_scan(
    store: &impl KvStore,
    start: std::ops::Bound<&[u8]>,
    end: std::ops::Bound<&[u8]>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    bytes_pairs(KvStore::scan(store, start, end))
}

fn collect_scan_rev(
    store: &impl KvStore,
    start: std::ops::Bound<&[u8]>,
    end: std::ops::Bound<&[u8]>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    bytes_pairs(KvStore::scan(store, start, end).rev())
}

fn import_new(bytes: &[u8]) -> anyhow::Result<LoroDoc> {
    let doc = LoroDoc::new();
    doc.import(bytes)?;
    Ok(doc)
}

fn assert_json_updates_eq(
    input: impl TryInto<JsonSchema, Error = impl std::fmt::Debug>,
    expected: &serde_json::Value,
) -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    doc.import_json_updates(input)?;
    assert_eq!(deep_json(&doc), *expected);
    Ok(())
}

fn build_snapshot_doc() -> LoroResult<(
    LoroDoc,
    LoroText,
    LoroList,
    LoroMovableList,
    LoroTree,
    Frontiers,
    Frontiers,
)> {
    let doc = peer(11);

    let root = doc.get_map("root");
    root.insert("title", "alpha")?;
    root.insert("flag", true)?;
    root.insert("bytes", vec![1u8, 2, 3, 4])?;

    let text = root.insert_container("body", LoroText::new())?;
    text.insert(0, "Hello")?;
    text.mark(0..5, "bold", true)?;

    let list = root.insert_container("items", LoroList::new())?;
    list.insert(0, "seed")?;
    list.insert(1, "branch")?;

    let movable = root.insert_container("order", LoroMovableList::new())?;
    movable.push("draft")?;
    movable.push("published")?;
    movable.mov(0, 1)?;

    let tree = doc.get_tree("tree");
    tree.enable_fractional_index(0);
    let tree_root = tree.create(TreeParentId::Root)?;
    tree.get_meta(tree_root)?.insert("kind", "root")?;

    doc.commit_with(CommitOptions::default().timestamp(11));
    let v1 = doc.state_frontiers();

    text.insert(text.len_unicode(), "!")?;
    list.push("tail")?;
    movable.set(0, "drafted")?;
    let tree_child = tree.create(tree_root)?;
    tree.get_meta(tree_child)?.insert("kind", "child")?;
    doc.commit_with(CommitOptions::default().timestamp(22));
    let v2 = doc.state_frontiers();

    Ok((doc, text, list, movable, tree, v1, v2))
}

#[test]
fn kv_store_trait_and_mem_store_roundtrip_sorted_keys_and_tombstones() -> anyhow::Result<()> {
    let mut btree = BTreeMap::new();
    KvStore::set(&mut btree, b"a", vec![1].into());
    KvStore::set(&mut btree, b"aa", vec![2].into());
    KvStore::set(&mut btree, b"ab", vec![3].into());
    KvStore::set(&mut btree, b"b", vec![4].into());

    assert_eq!(KvStore::get(&btree, b"aa"), Some(vec![2].into()));
    assert!(KvStore::contains_key(&btree, b"ab"));
    assert_eq!(KvStore::len(&btree), 4);
    assert!(!KvStore::is_empty(&btree));
    assert!(KvStore::compare_and_swap(
        &mut btree,
        b"aa",
        Some(vec![2].into()),
        vec![22].into()
    ));
    assert!(!KvStore::compare_and_swap(
        &mut btree,
        b"aa",
        Some(vec![2].into()),
        vec![23].into()
    ));
    assert_eq!(KvStore::remove(&mut btree, b"ab"), Some(vec![3].into()));

    assert_eq!(
        collect_scan(&btree, Unbounded, Unbounded),
        vec![
            (b"a".to_vec(), vec![1]),
            (b"aa".to_vec(), vec![22]),
            (b"b".to_vec(), vec![4]),
        ]
    );
    assert_eq!(
        collect_scan_rev(&btree, Included(b"a"), Included(b"b")),
        vec![
            (b"b".to_vec(), vec![4]),
            (b"aa".to_vec(), vec![22]),
            (b"a".to_vec(), vec![1]),
        ]
    );

    let exported = KvStore::export_all(&mut btree);
    let mut imported = BTreeMap::new();
    KvStore::import_all(&mut imported, exported).map_err(anyhow::Error::msg)?;
    assert_eq!(
        collect_scan(&imported, Unbounded, Unbounded),
        collect_scan(&btree, Unbounded, Unbounded)
    );
    assert_eq!(KvStore::get(&imported, b"aa"), Some(vec![22].into()));
    assert_eq!(KvStore::get(&imported, b"ab"), None);

    let mut mem = MemKvStore::new(MemKvConfig::default());
    KvStore::set(&mut mem, b"a", vec![1].into());
    KvStore::set(&mut mem, b"aa", vec![2].into());
    KvStore::set(&mut mem, b"ab", vec![3].into());
    KvStore::set(&mut mem, b"b", vec![4].into());
    KvStore::set(&mut mem, b"huge", vec![7u8; 100_000].into());
    let first_export = KvStore::export_all(&mut mem);

    KvStore::set(&mut mem, b"aa", vec![22].into());
    assert_eq!(KvStore::remove(&mut mem, b"ab"), Some(vec![3].into()));
    KvStore::set(&mut mem, b"c", vec![5].into());
    assert!(KvStore::compare_and_swap(
        &mut mem,
        b"c",
        Some(vec![5].into()),
        vec![6].into()
    ));
    assert_eq!(KvStore::get(&mem, b"huge"), Some(vec![7u8; 100_000].into()));
    assert_eq!(KvStore::len(&mem), 5);

    let mut imported_first = MemKvStore::new(MemKvConfig::default());
    KvStore::import_all(&mut imported_first, first_export).map_err(anyhow::Error::msg)?;
    assert_eq!(
        collect_scan(&imported_first, Unbounded, Unbounded),
        vec![
            (b"a".to_vec(), vec![1]),
            (b"aa".to_vec(), vec![2]),
            (b"ab".to_vec(), vec![3]),
            (b"b".to_vec(), vec![4]),
            (b"huge".to_vec(), vec![7u8; 100_000]),
        ]
    );

    let second_export = KvStore::export_all(&mut mem);
    let mut imported_second = MemKvStore::new(MemKvConfig::default());
    KvStore::import_all(&mut imported_second, second_export).map_err(anyhow::Error::msg)?;

    assert_eq!(
        collect_scan(&imported_second, Unbounded, Unbounded),
        collect_scan(&mem, Unbounded, Unbounded)
    );
    assert_eq!(
        collect_scan_rev(&imported_second, Included(b"a"), Included(b"huge")),
        collect_scan_rev(&mem, Included(b"a"), Included(b"huge"))
    );
    assert_eq!(KvStore::get(&imported_second, b"ab"), None);
    assert_eq!(
        KvStore::get(&imported_second, b"huge"),
        Some(vec![7u8; 100_000].into())
    );

    Ok(())
}

#[test]
fn storage_blobs_and_json_schema_roundtrip_state_and_metadata() -> anyhow::Result<()> {
    let (doc, _text, _list, _movable, _tree, v1, _v2) = build_snapshot_doc()?;
    let peer_id = doc.peer_id();
    let end_counter = *doc.oplog_vv().get(&peer_id).unwrap();

    let shallow = doc.export(ExportMode::shallow_snapshot(&v1))?;
    let state_only = doc.export(ExportMode::state_only(Some(&v1)))?;
    let snapshot_at = doc.export(ExportMode::snapshot_at(&v1))?;
    let updates = doc.export(ExportMode::updates(&VersionVector::default()))?;
    let updates_range = doc.export(ExportMode::updates_in_range(vec![IdSpan::new(
        peer_id,
        0,
        end_counter,
    )]))?;

    let at_v1_json = deep_json(&doc.fork_at(&v1)?);

    let shallow_meta = LoroDoc::decode_import_blob_meta(&shallow, true)?;
    assert_eq!(shallow_meta.mode, EncodedBlobMode::ShallowSnapshot);
    assert_eq!(shallow_meta.start_frontiers, v1);
    assert_eq!(shallow_meta.start_timestamp, 11);

    let state_only_meta = LoroDoc::decode_import_blob_meta(&state_only, true)?;
    assert_eq!(state_only_meta.mode, EncodedBlobMode::ShallowSnapshot);
    assert_eq!(state_only_meta.start_frontiers, v1);

    let snapshot_at_meta = LoroDoc::decode_import_blob_meta(&snapshot_at, true)?;
    assert_eq!(snapshot_at_meta.mode, EncodedBlobMode::Snapshot);

    let updates_meta = LoroDoc::decode_import_blob_meta(&updates, true)?;
    assert_eq!(updates_meta.mode, EncodedBlobMode::Updates);
    assert_eq!(updates_meta.partial_end_vv, doc.oplog_vv());

    let updates_range_meta = LoroDoc::decode_import_blob_meta(&updates_range, true)?;
    assert_eq!(updates_range_meta.mode, EncodedBlobMode::Updates);
    assert_eq!(updates_range_meta.partial_end_vv, doc.oplog_vv());

    let snapshot_source = peer(41);
    let snapshot_root = snapshot_source.get_map("snapshot");
    snapshot_root.insert("title", "snapshot")?;
    snapshot_root.insert("flag", true)?;
    snapshot_root
        .insert_container("body", LoroText::new())?
        .insert(0, "Hello snapshot")?;
    snapshot_source.commit_with(CommitOptions::default().timestamp(77));

    let snapshot = snapshot_source.export(ExportMode::Snapshot)?;
    let snapshot_meta = LoroDoc::decode_import_blob_meta(&snapshot, true)?;
    assert_eq!(snapshot_meta.mode, EncodedBlobMode::Snapshot);
    assert!(snapshot_meta.start_frontiers.is_empty());

    assert_eq!(
        deep_json(&LoroDoc::from_snapshot(&snapshot)?),
        deep_json(&snapshot_source)
    );
    for bytes in [&shallow, &state_only] {
        let from_snap = LoroDoc::from_snapshot(bytes)?;
        assert!(from_snap.is_shallow());
        assert_eq!(from_snap.shallow_since_frontiers(), v1);
    }
    assert!(LoroDoc::from_snapshot(&updates).is_err());
    let mut corrupted_snapshot = snapshot.clone();
    corrupted_snapshot.truncate(corrupted_snapshot.len().saturating_sub(1));
    assert!(LoroDoc::decode_import_blob_meta(&corrupted_snapshot, true).is_err());
    assert!(LoroDoc::from_snapshot(&corrupted_snapshot).is_err());

    let shallow_doc = import_new(&shallow)?;
    assert!(shallow_doc.is_shallow());
    assert_eq!(shallow_doc.shallow_since_frontiers(), v1);

    let expected_doc_json = deep_json(&doc);
    assert_eq!(deep_json(&import_new(&state_only)?), at_v1_json);
    assert_eq!(deep_json(&import_new(&snapshot_at)?), at_v1_json);
    assert_eq!(deep_json(&import_new(&updates)?), expected_doc_json);
    assert_eq!(deep_json(&import_new(&updates_range)?), expected_doc_json);

    let source = peer(31);
    let root = source.get_map("root");
    root.insert("title", "seed")?;
    root.insert_container("body", LoroText::new())?
        .insert(0, "Hello")?;
    root.insert_container("items", LoroList::new())?
        .insert(0, 1)?;
    root.insert_container("order", LoroMovableList::new())?
        .push("a")?;
    let tree = source.get_tree("tree");
    tree.enable_fractional_index(0);
    let tree_root = tree.create(TreeParentId::Root)?;
    tree.get_meta(tree_root)?.insert("kind", "root")?;
    source.commit_with(CommitOptions::default().timestamp(100));

    let remote = peer(32);
    remote.import(&source.export(ExportMode::Snapshot)?)?;
    let remote_root = remote.get_map("root");
    expect_text(remote_root.get("body").unwrap()).insert(0, "remote ")?;
    expect_list(remote_root.get("items").unwrap()).push(2)?;
    expect_movable_list(remote_root.get("order").unwrap()).push("remote")?;
    remote
        .get_tree("tree")
        .get_meta(tree_root)?
        .insert("remote", true)?;
    remote.commit_with(CommitOptions::default().timestamp(200));

    source.import(&remote.export(ExportMode::all_updates())?)?;

    let start = VersionVector::default();
    let end = source.oplog_vv();
    let compressed = source.export_json_updates(&start, &end).unwrap();
    let uncompressed = source
        .export_json_updates_without_peer_compression(&start, &end)
        .unwrap();

    assert!(compressed.peers.is_some());
    assert!(uncompressed.peers.is_none());

    let mut op_kinds = HashSet::new();
    for change in &compressed.changes {
        for op in &change.ops {
            op_kinds.insert(match &op.content {
                JsonOpContent::List(_) => "list",
                JsonOpContent::MovableList(_) => "movable_list",
                JsonOpContent::Map(_) => "map",
                JsonOpContent::Text(_) => "text",
                JsonOpContent::Tree(_) => "tree",
                JsonOpContent::Future(_) => "future",
            });
        }
    }
    for kind in ["map", "text", "list", "movable_list", "tree"] {
        assert!(op_kinds.contains(kind));
    }

    let compressed_json = serde_json::to_string(&compressed)?;
    let parsed_from_str: JsonSchema = compressed_json.as_str().try_into()?;
    let parsed_from_string: JsonSchema = compressed_json.clone().try_into()?;
    assert_eq!(parsed_from_str.changes.len(), compressed.changes.len());
    assert_eq!(parsed_from_string.changes.len(), compressed.changes.len());

    let expected_source = deep_json(&source);
    let uncompressed_json = serde_json::to_string(&uncompressed)?;
    assert_json_updates_eq(compressed, &expected_source)?;
    assert_json_updates_eq(compressed_json, &expected_source)?;
    assert_json_updates_eq(uncompressed, &expected_source)?;
    assert_json_updates_eq(uncompressed_json, &expected_source)?;

    let changes = source.export_json_in_id_span(IdSpan::new(
        source.peer_id(),
        0,
        *end.get(&source.peer_id()).unwrap(),
    ));
    assert!(!changes.is_empty());
    let encoded_changes = serde_json::to_value(&changes)?;
    assert!(encoded_changes.is_array());

    Ok(())
}
