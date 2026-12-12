//! Unreadable lazy history must come back as `DecodeError` from the public
//! reads that used to unwrap it: version, JSON export, cursors, `apply_diff`
//! rollback, the next shallow import, and `fork_at`.

mod common;

use common::{diff_batch, peer, send, td_ins};
use loro::event::Diff;
use loro::{
    ContainerID, ContainerType, ExportMode, Frontiers, LoroDoc, LoroError, LoroValue,
    VersionVector, ID,
};

const FIXTURE: &[u8] =
    include_bytes!("../../loro-wasm/tests/fixtures/unparsable-history.snapshot.bin");

fn import_doc(bytes: &[u8]) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(bytes).unwrap();
    doc
}

fn assert_decode(err: &LoroError) {
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );
}

fn assert_unchanged(doc: &LoroDoc, frontiers: &Frontiers, value: &LoroValue, ctx: &str) {
    assert_eq!(&doc.state_frontiers(), frontiers, "{ctx}");
    assert_eq!(&doc.oplog_frontiers(), frontiers, "{ctx}");
    assert_eq!(&doc.get_deep_value(), value, "{ctx}");
}

fn append_pad_commits(doc: &LoroDoc, steps: usize) {
    for i in 0..steps {
        doc.get_text("text")
            .insert(0, &format!("line-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxx"))
            .unwrap();
        doc.get_map("map").insert("key", i as i64).unwrap();
        doc.commit();
    }
}

fn snapshot_with_truncated_peer1_block(snapshot: &[u8]) -> (Vec<u8>, ID) {
    use loro_kv_store::{mem_store::MemKvConfig, MemKvStore};
    use std::ops::Bound;
    let mut at = 22;
    let mut sections = Vec::new();
    for _ in 0..3 {
        let len = u32::from_le_bytes(snapshot[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        sections.push(snapshot[at..at + len].to_vec());
        at += len;
    }
    let mut kv = MemKvStore::new(MemKvConfig::new());
    kv.import_all(sections[0].clone().into()).unwrap();
    let blocks: Vec<_> = kv
        .scan(Bound::Unbounded, Bound::Unbounded)
        .filter(|(key, _)| key.len() == 12 && ID::from_bytes(key).peer == 1)
        .collect();
    assert!(
        blocks.len() >= 3,
        "need a non-frontier peer-1 block, found {}",
        blocks.len()
    );
    let (key, bytes) = &blocks[0];
    let id = ID::from_bytes(key).inc(1);
    kv.set(key, bytes.slice(..bytes.len() / 2));
    sections[0] = kv.export_all().to_vec();
    let mut forged = snapshot[..22].to_vec();
    for section in sections {
        forged.extend_from_slice(&(section.len() as u32).to_le_bytes());
        forged.extend_from_slice(&section);
    }
    let checksum = xxhash_rust::xxh32::xxh32(&forged[20..], u32::from_le_bytes(*b"LORO"));
    forged[16..20].copy_from_slice(&checksum.to_le_bytes());
    (forged, id)
}

#[test]
fn state_vv_of_the_fixture_uses_the_cached_oplog_vv() {
    let doc = import_doc(FIXTURE);
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
    assert_eq!(doc.state_vv(), doc.oplog_vv());
    assert_eq!(doc.try_state_vv().unwrap(), doc.oplog_vv());

    // The tip fast path does not walk this non-frontier id. The block that
    // contains `1@1` is truncated, so the walk must fail closed.
    let target = Frontiers::from(ID::new(1, 1));
    assert_decode(&doc.try_frontiers_to_vv(&target).unwrap_err());
    assert_decode(&doc.checkout(&target).unwrap_err());
    assert_eq!(doc.state_frontiers(), doc.oplog_frontiers());
}

#[test]
fn json_export_of_a_truncated_peer_returns_decode_error() {
    let doc = import_doc(FIXTURE);
    let mut start = VersionVector::default();
    start.set_end(ID::new(1, 2));
    start.set_end(ID::new(2, 1));
    assert_decode(
        &doc.try_export_json_updates(&start, &doc.oplog_vv())
            .unwrap_err(),
    );
    assert_decode(
        &doc.export_json_updates(&start, &doc.oplog_vv())
            .unwrap_err(),
    );
}

#[test]
fn apply_diff_does_not_panic_or_advance_the_doc_when_history_is_unreadable() {
    let doc = import_doc(FIXTURE);
    let frontiers = doc.state_frontiers();
    let value = doc.get_deep_value();
    let batch = diff_batch([
        (
            ContainerID::new_root("text", ContainerType::Text),
            Diff::Text(vec![td_ins("x", None)]),
        ),
        (
            ContainerID::new_normal(ID::new(99, 0), ContainerType::Text),
            Diff::Text(vec![]),
        ),
    ]);
    let err = doc.apply_diff(batch).unwrap_err();
    assert!(err.to_string().contains("Decode error"), "{err:?}");
    assert_unchanged(&doc, &frontiers, &value, "apply_diff");
    doc.get_text("text").insert(0, "still works").unwrap();
}

#[test]
fn deleted_cursor_reports_unreadable_history() {
    let source = peer(1);
    source.set_change_merge_interval(-1);
    let text = source.get_text("text");
    text.insert(0, "cursor target").unwrap();
    source.commit();
    let cursor = text.get_cursor(0, Default::default()).unwrap();
    text.delete(0, text.len_unicode()).unwrap();
    source.commit();
    append_pad_commits(&source, 600);
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let (forged, _) = snapshot_with_truncated_peer1_block(&snapshot);
    let doc = import_doc(&forged);
    let err = doc.get_cursor_pos(&cursor).unwrap_err();
    assert!(
        matches!(err, loro::CannotFindRelativePosition::HistoryUnreadable),
        "{err:?}"
    );
    assert_decode(&doc.try_get_cursor_pos(&cursor).unwrap_err());
}

#[test]
fn shallow_import_of_a_later_update_returns_decode_error_without_advancing() {
    let root = peer(2);
    root.get_map("root").insert("key", 0).unwrap();
    root.commit();
    let shallow_root = root.oplog_frontiers();
    let source = peer(1);
    source.set_change_merge_interval(-1);
    send(&root, &source);
    append_pad_commits(&source, 600);
    let shallow = source
        .export(ExportMode::shallow_snapshot(&shallow_root))
        .unwrap();
    let (forged, id) = snapshot_with_truncated_peer1_block(&shallow);
    let remote = source.fork_at(&Frontiers::from(id)).unwrap();
    remote.set_peer_id(9).unwrap();
    remote.get_map("incoming").insert("key", 1).unwrap();
    let update = remote
        .export(ExportMode::updates(&source.oplog_vv()))
        .unwrap();

    let doc = import_doc(&forged);
    assert!(doc.is_shallow());
    let frontiers = doc.state_frontiers();
    let value = doc.get_deep_value();
    assert_eq!(doc.oplog_frontiers(), frontiers);
    assert_decode(&doc.import(&update).unwrap_err());
    assert_unchanged(&doc, &frontiers, &value, "shallow import");
}

#[test]
fn fork_at_returns_decode_error_not_unknown() {
    let doc = import_doc(FIXTURE);
    assert_decode(&doc.fork_at(&Frontiers::from(ID::new(1, 1))).unwrap_err());
    assert_eq!(doc.oplog_frontiers(), doc.state_frontiers());
}

#[test]
fn many_concurrent_peers_register_only_import_detects_corrupt_cold_history() {
    // Construct a snapshot with 10 concurrent peers (exceeding the >8 peer
    // fast-path threshold in `register_only_concurrency`) where peer 1 has
    // multiple blocks and its oldest (non-frontier) cold block is truncated.
    // Both same-container and unrelated-container concurrent Map imports must
    // fail closed with DecodeError and roll back cleanly.
    let hub = LoroDoc::new();
    for peer_id in 1..=10u64 {
        let p = peer(peer_id);
        p.set_change_merge_interval(-1);
        let steps = if peer_id == 1 { 600 } else { 2 };
        for i in 0..steps {
            if peer_id == 1 {
                p.get_text("pad")
                    .insert(0, &format!("line-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxx"))
                    .unwrap();
            }
            p.get_map("shared")
                .insert("winner", format!("peer-{peer_id}-step-{i}"))
                .unwrap();
            p.commit();
        }
        send(&p, &hub);
    }
    let snapshot = hub.export(ExportMode::Snapshot).unwrap();
    let (forged, _) = snapshot_with_truncated_peer1_block(&snapshot);

    let make_update = |peer_id: u64, map: &str, key: &str, val: &str| {
        let r = peer(peer_id);
        r.get_map(map).insert(key, val).unwrap();
        r.commit();
        r.export(ExportMode::all_updates()).unwrap()
    };
    let same_container_update = make_update(99, "shared", "winner", "loser");
    let unrelated_container_update = make_update(100, "unrelated", "k", "v");

    for (label, update) in [
        ("same-container", &same_container_update),
        ("unrelated-container", &unrelated_container_update),
    ] {
        for via_batch in [false, true] {
            let mode = if via_batch { "import_batch" } else { "import" };
            let doc = import_doc(&forged);
            let before_frontiers = doc.state_frontiers();
            let before_value = doc.get_deep_value();
            let err = if via_batch {
                doc.import_batch(std::slice::from_ref(update)).unwrap_err()
            } else {
                doc.import(update).unwrap_err()
            };
            assert_decode(&err);
            assert_unchanged(
                &doc,
                &before_frontiers,
                &before_value,
                &format!("{label} {mode}"),
            );
        }
    }
}
