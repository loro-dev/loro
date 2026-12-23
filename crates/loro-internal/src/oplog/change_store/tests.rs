use std::ops::Bound;
use std::sync::{atomic::AtomicI64, Arc};

use bytes::Bytes;
use loro_common::{
    ContainerID, Counter, FxHashSet, HasCounterSpan, IdLp, IdSpan, Lamport, LoroError, PeerID, ID,
};
use rle::HasLength;

use super::block::{
    BlockOwner, BlockStorage, ChangesBlock, ParsedBytesCache, BLOCK_PARSES, PARSED_BYTES_RECOMPUTES,
};
use super::replay_cache::extract_replay_window;
use super::*;
use crate::cursor::PosType;
use crate::tests::{exchange, peer};
use crate::{
    loro::ExportMode, oplog::convert_change_to_remote, state::TreeParentId, ListHandler, LoroDoc,
    MovableListHandler, TextHandler, TreeHandler, VersionVector,
};

fn parsed_bytes_recomputes() -> usize {
    PARSED_BYTES_RECOMPUTES.with(|n| n.get())
}

fn doc_from_snapshot(snapshot: &[u8]) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(snapshot).unwrap();
    doc
}

fn doc_with_truncated_block(snapshot: &[u8], peer: PeerID) -> LoroDoc {
    let doc = doc_from_snapshot(snapshot);
    truncate_block(&doc.oplog().lock().change_store, ID::new(peer, 0));
    doc
}

fn encode_oplog_and_end(doc: &LoroDoc) -> (Bytes, Counter) {
    let oplog = doc.oplog().lock();
    let end = oplog.vv().get(&1).copied().unwrap();
    let bytes = oplog
        .change_store
        .encode_all(oplog.vv(), oplog.dag.frontiers());
    (bytes, end)
}

fn stored_block_count(store: &ChangeStore) -> usize {
    store
        .external_kv
        .lock()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .filter(|(key, _)| key.len() == 12)
        .count()
}

fn block_of(r: &BlockChangeRef) -> &Arc<ChangesBlock> {
    match &r.owner {
        BlockOwner::Store(b) => b,
        BlockOwner::Window(_) => panic!("expected Store block"),
    }
}

enum WeakOwner {
    Store(std::sync::Weak<ChangesBlock>),
    Window(std::sync::Weak<Vec<Change>>),
}

impl WeakOwner {
    fn from_ref(r: &BlockChangeRef) -> Self {
        match &r.owner {
            BlockOwner::Store(b) => Self::Store(Arc::downgrade(b)),
            BlockOwner::Window(w) => Self::Window(Arc::downgrade(w)),
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Self::Store(w) => w.upgrade().is_some(),
            Self::Window(w) => w.upgrade().is_some(),
        }
    }
}

fn owner_ptr_eq(a: &BlockChangeRef, b: &BlockChangeRef) -> bool {
    match (&a.owner, &b.owner) {
        (BlockOwner::Store(x), BlockOwner::Store(y)) => Arc::ptr_eq(x, y),
        (BlockOwner::Window(x), BlockOwner::Window(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

#[test]
fn snapshot_checks_the_retained_end_of_a_non_frontier_peer() {
    let doc = peer(1);
    let text = doc.get_text("caption");
    text.insert_unicode(0, "hi").unwrap();
    doc.commit_then_renew();
    doc.set_peer_id(2).unwrap();
    text.insert_unicode(0, "hi").unwrap();
    doc.commit_then_renew();
    let frontiers = doc.oplog_frontiers();
    assert_eq!(frontiers, Frontiers::from_id(ID::new(2, 1)));
    let mut vv = doc.oplog_vv();
    let (bytes, end) = encode_oplog_and_end(&doc);
    let mut kv = crate::kv_store::MemKvStore::new(Default::default());
    kv.import_all(bytes).unwrap();
    for claimed in [end - 1, end + 1] {
        vv.insert(1, claimed);
        kv.set(VV_KEY, vv.encode().into());
        let copy = LoroDoc::new();
        assert!(matches!(
            copy.oplog().lock().change_store.import_all(kv.export_all()),
            Err(LoroError::DecodeDataCorruptionError)
        ));
    }
}

fn kv_only_store_with_truncated_first_block() -> (ChangeStore, Counter) {
    let (store, end, _) = kv_only_store_and_next_change();
    truncate_block(&store, ID::new(1, 0));
    (store, end)
}

fn assert_corrupt<T, E: std::fmt::Display>(res: Result<T, E>) {
    let err = res.err().expect("expected corrupt block error");
    assert!(
        err.to_string().contains("cannot parse change block"),
        "{err}"
    );
}

/// Statistics include the boxed payload of parsed ops, and only blocks whose
/// content changed since the last statistics read are walked again.
#[test]
fn parsed_block_statistics_count_payloads_and_walk_only_changed_blocks() {
    let doc = peer(1);
    for i in 0..8 {
        doc.get_map("m")
            .insert("k", format!("{i:08}").repeat(8 * 1024).as_str())
            .unwrap();
        doc.commit_then_renew();
    }
    let first = doc.memory_stats();
    assert!(
        first.change_cache_bytes >= 8 * 64 * 1024,
        "the overwritten values held by parsed history ops must be counted: {}",
        first.change_cache_bytes
    );

    for peer in 2..=8u64 {
        doc.set_peer_id(peer).unwrap();
        doc.get_map("m").insert("p", peer as i64).unwrap();
        doc.commit_then_renew();
    }
    let first = doc.memory_stats();
    let before = parsed_bytes_recomputes();
    let again = doc.memory_stats();
    assert_eq!(
        parsed_bytes_recomputes(),
        before,
        "clean blocks reuse their sums"
    );
    assert_eq!(again.change_cache_bytes, first.change_cache_bytes);

    doc.get_map("m").insert("k", 1).unwrap();
    doc.commit_then_renew();
    let before = parsed_bytes_recomputes();
    let _ = doc.memory_stats();
    assert_eq!(
        parsed_bytes_recomputes() - before,
        1,
        "only the appended block"
    );
}

#[test]
fn ordinary_export_preserves_warm_parsed_blocks_and_lazy_metadata() {
    let doc = LoroDoc::new_auto_commit();
    {
        let oplog = doc.oplog().lock();
        assert!(oplog.change_store.inner.lock().flushed_meta.is_none());
    }
    doc.get_text("t")
        .insert(0, "hello", PosType::Unicode)
        .unwrap();
    doc.commit_then_renew();
    let oplog = doc.oplog().lock();
    let store = &oplog.change_store;
    let id = oplog.frontiers().iter().next().unwrap();
    let before = block_of(&store.get_change(id).unwrap()).clone();
    let first = store.encode_all(oplog.vv(), oplog.frontiers());
    let after = block_of(&store.get_change(id).unwrap()).clone();
    assert!(matches!(
        after.storage(),
        BlockStorage::FlushedParsed { .. }
    ));
    let second = store.encode_all(oplog.vv(), oplog.frontiers());
    assert!(Arc::ptr_eq(
        &after,
        block_of(&store.get_change(id).unwrap())
    ));
    assert_eq!(first, second);
    assert_eq!(before.counter_range, after.counter_range);
}

#[test]
fn pushing_to_full_flushed_block_keeps_it_flushed() {
    let (store, end, next) = kv_only_store_and_next_change();
    // Load the tail block into mem_parsed_kv as flushed, then force it full.
    let tail_id = {
        let last = store.get_change(ID::new(1, end - 1)).unwrap();
        let b = block_of(&last);
        ID::new(b.peer, b.counter_range.0)
    };
    {
        let mut inner = store.inner.lock();
        let b = Arc::make_mut(inner.mem_parsed_kv.get_mut(&tail_id).unwrap());
        b.estimated_size = MAX_BLOCK_SIZE;
    }
    store.insert_change(next, true, false);
    let inner = store.inner.lock();
    let tail = inner.mem_parsed_kv.get(&tail_id).unwrap();
    assert!(
        tail.is_flushed(),
        "rejected append on full flushed block must not strip wire bytes or dirty the block"
    );
    assert!(matches!(
        tail.storage(),
        BlockStorage::FlushedBytes(_) | BlockStorage::FlushedParsed { .. }
    ));
}

fn test_encode_decode(doc: LoroDoc) {
    doc.commit_then_renew();
    let oplog = doc.oplog().lock();
    let bytes = oplog
        .change_store
        .encode_all(oplog.vv(), oplog.dag.frontiers());
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(bytes.clone()).unwrap();
    assert_eq!(store.external_kv.lock().export_all(), bytes);
    let mut changes_parsed = Vec::new();
    let a = store.arena.clone();
    store.visit_all_changes(&mut |c| {
        changes_parsed.push(convert_change_to_remote(&a, c));
    });
    let mut changes = Vec::new();
    oplog.change_store.visit_all_changes(&mut |c| {
        changes.push(convert_change_to_remote(&oplog.arena, c));
    });
    assert_eq!(changes_parsed, changes);
}

#[test]
fn identical_encoded_block_stays_lazy_and_dirty_cache_shadows_kv() {
    let source = peer(1);
    source.set_change_merge_interval(-1);
    for _ in 0..40 {
        let text = source.get_text("t");
        text.insert(text.len_unicode(), "abcd", PosType::Unicode)
            .unwrap();
        source.commit_then_renew();
    }
    let bytes = {
        let oplog = source.oplog().lock();
        oplog.change_store.encode_all(oplog.vv(), oplog.frontiers())
    };
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(bytes).unwrap();
    let (id, block_bytes) = store
        .external_kv
        .lock()
        .scan(Bound::Unbounded, Bound::Unbounded)
        .find(|(key, _)| key.len() == 12)
        .map(|(key, bytes)| (ID::from_bytes(&key), bytes))
        .unwrap();
    assert!(!store.inner.lock().mem_parsed_kv.contains_key(&id));
    let before = store.arena.utf16_len();
    assert!(store
        .decode_update_block(block_bytes.clone(), &source.oplog_vv())
        .unwrap()
        .is_empty());
    assert_eq!(store.arena.utf16_len(), before);
    assert!(!store.inner.lock().mem_parsed_kv.contains_key(&id));

    let original = store.get_change(id).unwrap();
    let mut dirty = block_of(&original).as_ref().clone();
    // Model an unflushed mutation. Its stale KV copy must not authorize a
    // shortcut, even if the imported bytes match that old copy exactly.
    let mut changes = dirty.storage().try_changes().unwrap().clone();
    changes[0].deps = Frontiers::from_id(ID::new(9, 0));
    *dirty.storage_mut() = BlockStorage::Dirty(Arc::new(changes));
    store.inner.lock().mem_parsed_kv.insert(id, Arc::new(dirty));
    assert!(!store.contains_encoded_block(id, &block_bytes));
    assert!(!store
        .decode_update_block(block_bytes, &source.oplog_vv())
        .unwrap()
        .is_empty());
}

#[test]
fn merged_cold_text_overlap_is_accepted_without_parsing_the_known_block() {
    let history = peer(1);
    history.set_change_merge_interval(-1);
    for i in 0..40 {
        history.get_text("t").insert_unicode(i * 2, "a😀").unwrap();
        history.commit_then_renew();
    }
    let target = doc_from_snapshot(&history.export(ExportMode::Snapshot).unwrap());

    let merged = peer(1);
    merged
        .get_text("t")
        .insert_unicode(0, &("a😀".repeat(40) + "Z"))
        .unwrap();
    merged.commit_then_renew();
    {
        let incoming = merged.oplog().lock();
        let change = (*incoming.get_change_at(ID::new(1, 0)).unwrap()).clone();
        let local = target.oplog().lock();
        let id = ID::new(1, 0);
        let bytes = local.change_store.unparsed_block_bytes(id).unwrap();
        assert_ne!(
            bytes.as_ref(),
            block_encode::encode_block(std::slice::from_ref(&change), &incoming.arena)
        );
        let suffix = local
            .check_and_trim_known_part_in_arena(
                vec![change],
                crate::oplog::known_history::ImportedValues::Exact,
                &incoming.arena,
            )
            .unwrap();
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].id, ID::new(1, 80));
        // A general comparison would have populated the parsed cache.
        assert!(local.change_store.unparsed_block_bytes(id).is_some());
    }
    target
        .import(&merged.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(target.get_deep_value(), merged.get_deep_value());
    assert_eq!(target.oplog_vv(), merged.oplog_vv());
}

#[test]
fn repeated_snapshot_updates_allocate_only_the_new_text_and_list_values() {
    let source = peer(1);
    source.set_change_merge_interval(-1);
    for i in 0..40 {
        let text = source.get_text("t");
        text.insert(text.len_unicode(), "wörld 😀", PosType::Unicode)
            .unwrap();
        source.get_list("l").push(i).unwrap();
        source.commit_then_renew();
    }
    let target = doc_from_snapshot(&source.export(ExportMode::Snapshot).unwrap());
    target
        .oplog()
        .lock()
        .change_store
        .visit_all_changes(&mut |_| {});
    let text_before = target.oplog().lock().arena.utf16_len();
    for i in 0..4 {
        let text = source.get_text("t");
        text.insert(text.len_unicode(), "Z", PosType::Unicode)
            .unwrap();
        source.get_list("l").push(100 + i).unwrap();
        source.commit_then_renew();
        target
            .import(&source.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        // Snapshot updates keep decoded text in block-owned slices without growing the
        // permanent doc-wide string arena.
        assert_eq!(target.oplog().lock().arena.utf16_len(), text_before);
    }
    assert_eq!(target.get_deep_value(), source.get_deep_value());
}

#[test]
fn repeated_snapshot_suffix_does_not_pin_known_prefixes() {
    use crate::HandlerTrait;
    use crate::{container::list::list_op::InnerListOp, op::InnerContent};
    // Keep each stream contiguous so trimming splits an insert, even
    // when the new suffix contains only a single value.
    for batch in [0, 1, 2] {
        let source = peer(1);
        let target = peer(2);
        target.get_map("seed").insert("k", 1).unwrap();
        target.commit_then_renew();
        let text = source.get_text("t");
        let list = source.get_list("l");
        for i in 0..15 {
            if batch == 0 {
                text.insert(i, "z", PosType::Unicode).unwrap();
            }
            for j in 0..batch {
                list.push((i * batch + j) as i64).unwrap();
            }
            source.commit_then_renew();
            target
                .import(&source.export(ExportMode::Snapshot).unwrap())
                .unwrap();
        }
        let mut bytes = 0;
        let mut values = 0;
        target
            .oplog()
            .lock()
            .change_store
            .visit_all_changes(&mut |change| {
                for op in change.ops.iter() {
                    match &op.content {
                        InnerContent::List(InnerListOp::InsertText { slice, .. }) => {
                            bytes += slice.end()
                        }
                        InnerContent::List(InnerListOp::Insert { slice, .. }) => {
                            values += slice.backing_len()
                        }
                        _ => {}
                    }
                }
            });
        assert_eq!(bytes, if batch == 0 { 15 } else { 0 });
        assert_eq!(values, 15 * batch);
        assert_eq!(target.get_text("t").to_string(), text.to_string());
        assert_eq!(target.get_list("l").get_value(), list.get_value());
    }
}

#[test]
fn decoded_block_lamport_range_matches_counter_range() {
    let doc = peer(1);
    for i in 0..100 {
        let text = doc.get_text(format!("t{i}").as_str());
        text.insert(0, &"x".repeat(30), PosType::Unicode).unwrap();
    }
    doc.commit_then_renew();

    let (bytes, end_counter) = encode_oplog_and_end(&doc);

    let store = ChangeStore::new_for_test();
    let _ = store.import_all(bytes).unwrap();
    let mut c = 0;
    while c < end_counter {
        let change = store.get_change(ID::new(1, c)).unwrap();
        c = change.id.counter + change.atom_len() as Counter;
    }

    {
        let inner = store.inner.lock();
        assert!(
            inner.mem_parsed_kv.len() > 1,
            "the change should be split into multiple blocks"
        );
        for (id, block) in inner.mem_parsed_kv.iter() {
            assert_eq!(id.counter, block.counter_range.0);
            assert_eq!(block.lamport_range.0 as Counter, block.counter_range.0);
            assert_eq!(block.lamport_range.1 as Counter, block.counter_range.1);
        }
    }

    for l in (0..end_counter as Lamport).step_by(7) {
        let change = store.get_change_by_lamport_lte(IdLp::new(1, l)).unwrap();
        assert!(change.lamport <= l);
        assert!(l < change.lamport + change.atom_len() as Lamport);
    }
}

/// Peer 1 history split into many blocks, encoded into a fresh store's KV only
/// (nothing parsed into `mem_parsed_kv`), plus the change that comes next.
fn kv_only_store_and_next_change() -> (ChangeStore, Counter, Change) {
    let doc = peer(1);
    for i in 0..100 {
        let text = doc.get_text(format!("t{i}").as_str());
        text.insert(0, &"x".repeat(30), PosType::Unicode).unwrap();
        doc.commit_then_renew();
    }
    let (bytes, end) = encode_oplog_and_end(&doc);
    doc.get_text("t0").insert(0, "y", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let next = {
        let oplog = doc.oplog().lock();
        let change = oplog.get_change_at(ID::new(1, end)).unwrap();
        (*change).clone()
    };
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(bytes).unwrap();
    debug_assert!(store.inner.lock().mem_parsed_kv.is_empty());
    (store, end, next)
}

#[test]
fn lamport_lookup_reads_kv_only_blocks() {
    let (store, end, _) = kv_only_store_and_next_change();
    for l in (0..end as Lamport).step_by(13) {
        store.inner.lock().mem_parsed_kv.clear();
        let change = store
            .get_change_by_lamport_lte(IdLp::new(1, l))
            .unwrap_or_else(|| panic!("lamport {l} should be found"));
        assert!(change.lamport <= l);
        assert!(l < change.lamport + change.atom_len() as Lamport);
    }
}

#[test]
fn rollback_drops_only_blocks_parsed_after_the_checkpoint() {
    let (store, end, _) = kv_only_store_and_next_change();
    let is_parsed = |id: ID| {
        let inner = store.inner.lock();
        let (_, block) = inner.block_containing(id).unwrap();
        matches!(block.storage(), BlockStorage::FlushedParsed { .. })
    };
    let early = ID::new(1, 0);
    let late = ID::new(1, end - 1);
    store.get_change(early).unwrap();
    let checkpoint = store.arena.checkpoint_for_rollback();
    store.arena.register_container(&ContainerID::new_root(
        "new",
        loro_common::ContainerType::Map,
    ));
    store.get_change(late).unwrap();
    assert!(is_parsed(early) && is_parsed(late));
    store.rollback_arena(checkpoint);
    assert!(is_parsed(early));
    assert!(!is_parsed(late));
    assert!(store.get_change(late).is_some());
}

#[test]
fn a_retired_store_resolves_nothing() {
    let (store, _, _) = kv_only_store_and_next_change();
    let resolve = store.creator_resolver();
    let checkpoint = store.arena.checkpoint_for_rollback();
    assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Loaded);
    store.retire(checkpoint);
    assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Absent);
    assert!(store.inner.lock().mem_parsed_kv.is_empty());
    assert_eq!(store.change_num(), 0);
}

/// Truncates the stored bytes of the block holding `id`: its header still names the
/// counter range, but the body no longer parses.
fn truncate_block(store: &ChangeStore, id: ID) {
    let mut kv = store.external_kv.lock();
    let (key, bytes) = kv
        .scan(Bound::Unbounded, Bound::Included(&id.to_bytes()))
        .rfind(|(key, _)| key.len() == 12)
        .unwrap();
    assert_eq!(ID::from_bytes(&key).peer, id.peer);
    kv.set(&key, bytes.slice(..bytes.len() / 2));
    drop(kv);
    store.inner.lock().mem_parsed_kv.clear();
}

#[test]
fn unflushed_range_does_not_pull_in_the_previous_block() {
    let (store, end, next) = kv_only_store_and_next_change();
    store.insert_change(next, true, false);
    let fresh = IdSpan::new(1, end, end + 1);
    assert_eq!(store.try_iter_changes(fresh).unwrap().count(), 1);
    assert_eq!(store.inner.lock().mem_parsed_kv.len(), 1);
    let both = IdSpan::new(1, end - 1, end + 1);
    assert_eq!(store.try_iter_changes(both).unwrap().count(), 2);
    assert!(store.inner.lock().mem_parsed_kv.len() > 1);
    truncate_block(&store, ID::new(1, 0));
    assert_corrupt(store.try_iter_changes(IdSpan::new(1, 0, end + 1)));
}

/// Covers ReplayCache recency eviction, oversized-block bypass, header streaming
/// without pinning `mem_parsed_kv`, backward seeking, and parse-error recording.
#[test]
fn replay_reader_eviction_headers_and_error_recording() {
    // 1. Recency eviction and oversized-block skip.
    let source = peer(1);
    for id in 1..=4 {
        source.set_peer_id(id).unwrap();
        let value = if id == 4 {
            "x".repeat(65536)
        } else {
            id.to_string()
        };
        source.get_map("m").insert("key", value).unwrap();
        source.commit_then_renew();
    }
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(encode_oplog_and_end(&source).0).unwrap();
    let id = |p| ID::new(p, 0);
    let sizes = [1, 2, 3]
        .map(|p| block_of(&store.replay_reader()(id(p)).unwrap()).estimated_memory_bytes());
    let budget = sizes[0] + sizes[1].max(sizes[2]);
    let mut read = store.replay_reader_with_budget(budget);
    let first_ref = read(id(1)).unwrap();
    let first = WeakOwner::from_ref(&first_ref);
    let second = WeakOwner::from_ref(&read(id(2)).unwrap());
    assert!(owner_ptr_eq(&first_ref, &read(id(1)).unwrap()));
    drop(first_ref);
    let third = WeakOwner::from_ref(&read(id(3)).unwrap());
    assert!(!second.is_alive());
    let large = WeakOwner::from_ref(&read(id(4)).unwrap());
    assert!(!large.is_alive());
    assert!(first.is_alive() && third.is_alive());
    drop(read);
    assert!(!first.is_alive() && !third.is_alive());
    assert!(store.inner.lock().mem_parsed_kv.is_empty());

    // 2. Cold header streaming, multi-block stepping, reverse seek, and error recording.
    let (store, end, _) = kv_only_store_and_next_change();
    {
        let full = store
            .try_iter_change_headers(IdSpan::new(1, 0, end))
            .unwrap();
        let partial = store.try_iter_change_headers(IdSpan::new(1, 1, 2)).unwrap();
        assert_eq!(partial, full[..1]);
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
        let mut read = store.replay_reader();
        let first = read(ID::new(1, 0)).unwrap();
        let same = read(ID::new(1, 1)).unwrap();
        assert!(Arc::ptr_eq(block_of(&first), block_of(&same)));
        let weak = Arc::downgrade(block_of(&first));
        let next = block_of(&first).counter_range.1;
        assert!(next < end);
        drop((first, same));
        assert!(read(ID::new(1, next)).is_some());
        assert!(weak.upgrade().is_none());
        for counter in (0..end).rev().step_by(17) {
            let change = read(ID::new(1, counter)).unwrap();
            assert!(change.id.counter <= counter && counter < change.ctr_end());
        }
        assert!(read(ID::new(2, 0)).is_none());
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
        store.corrupt_block_error().unwrap();
    }
    let id = ID::new(1, 0);
    truncate_block(&store, id);
    assert!(store.replay_reader()(id).is_none());
    assert_corrupt(store.corrupt_block_error());
}

/// Covers both exact single-decode interleaved replay (2 peers) and multi-peer
/// budget windowing (24 / 40 / 64 peers) without populating `mem_parsed_kv`.
#[test]
fn interleaved_replay_decodes_efficiently_and_shares_budget_across_peers() {
    // 2 peers within budget: each cold block decoded exactly once.
    let a = peer(1);
    let b = peer(2);
    let ta = a.get_text("body");
    let tb = b.get_text("body");
    for _ in 0..128 {
        ta.insert_unicode(ta.len_unicode(), "a").unwrap();
        tb.insert_unicode(tb.len_unicode(), "b").unwrap();
        a.commit_then_renew();
        b.commit_then_renew();
        exchange(&a, &b);
    }
    let doc = LoroDoc::from_snapshot(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let oplog = doc.oplog().lock();
    let store = oplog.change_store();
    let blocks = stored_block_count(store);
    let before = BLOCK_PARSES.with(|n| n.get());
    let mut read = store.replay_reader();
    for counter in 0..128 {
        for p in [1, 2] {
            let id = ID::new(p, counter);
            assert_eq!(read(id).unwrap().id, id);
        }
    }
    assert!(blocks > 2 && blocks < 256);
    assert_eq!(BLOCK_PARSES.with(|n| n.get()) - before, blocks);
    assert!(store.inner.lock().mem_parsed_kv.is_empty());

    // Many peers under budget pressure: window slicing avoids thrashing.
    for peers in [24u64, 40, 64] {
        let doc = peer(1);
        let text = doc.get_text("body");
        let rounds = 32;
        for _ in 0..rounds {
            for p in 1..=peers {
                doc.set_peer_id(p).unwrap();
                text.push_str("a🦊").unwrap();
                doc.commit_then_renew();
            }
        }
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(encode_oplog_and_end(&doc).0).unwrap();
        let first = store.replay_reader()(ID::new(1, 0)).unwrap();
        let budget = block_of(&first).estimated_memory_bytes() * 16;
        let blocks = stored_block_count(&store);
        let before = BLOCK_PARSES.with(|n| n.get());
        let mut read = store.replay_reader_with_budget(budget);
        for i in 0..rounds {
            for p in 1..=peers {
                let c = read(ID::new(p, 2 * i + 1)).unwrap();
                assert_eq!(c.id, ID::new(p, 2 * i));
                assert_eq!(c.lamport, (i as u64 * peers + p - 1) as u32 * 2);
                assert!(c.get_op_with_counter(2 * i + 1).is_some());
            }
        }
        let parses = BLOCK_PARSES.with(|n| n.get()) - before;
        assert!(
            parses <= blocks * 6,
            "{peers} peers: {parses} parses for {blocks} blocks"
        );
        assert_eq!(read(ID::new(1, 0)).unwrap().id, first.id);
        assert_eq!(read(ID::new(1, 1)).unwrap().ctr_end(), first.ctr_end());
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
    }
}

#[test]
fn map_checkout_reads_cold_winners_in_block_order() {
    for count in [1usize, 100] {
        let doc = peer(1);
        let maps: Vec<_> = (0..count).map(|n| doc.get_map(format!("m{n}"))).collect();
        let keys = 2000;
        for i in 0..keys {
            maps[i % count].insert(&i.to_string(), i as i64).unwrap();
            doc.commit_then_renew();
        }
        let early = doc.state_frontiers();
        for i in 0..keys {
            maps[i % count]
                .insert(&i.to_string(), (i + keys) as i64)
                .unwrap();
            doc.commit_then_renew();
        }
        let reopened = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
        let blocks = {
            let oplog = reopened.oplog().lock();
            stored_block_count(oplog.change_store())
        };
        let before = BLOCK_PARSES.with(|n| n.get());
        reopened.checkout(&early).unwrap();
        let parses = BLOCK_PARSES.with(|n| n.get()) - before;
        assert!(
            blocks > 2 && parses <= blocks * 4,
            "{parses} parses for {blocks} blocks"
        );
        let reopened_maps: Vec<_> = (0..count)
            .map(|n| reopened.get_map(format!("m{n}")))
            .collect();
        for i in 0..keys {
            assert_eq!(
                reopened_maps[i % count].get(&i.to_string()),
                Some((i as i64).into())
            );
        }
    }
}

#[test]
fn replay_window_detaches_insert_buffers_and_preserves_positions() {
    use crate::{container::list::list_op::InnerListOp, op::InnerContent};

    let doc = peer(1);
    let text = doc.get_text("body");
    let list = doc.get_list("rows");
    for _ in 0..4 {
        for p in [1, 2] {
            doc.set_peer_id(p).unwrap();
            text.push_str("🦊x").unwrap();
            list.push("a").unwrap();
            list.push("b").unwrap();
            doc.commit_then_renew();
        }
    }
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(encode_oplog_and_end(&doc).0).unwrap();
    let mut block = store.get_block_that_contains(ID::new(1, 5)).unwrap();
    block.ensure_changes(&store.arena).unwrap();
    let i = block.get_change_index_by_counter(5).unwrap();
    let original = block.storage().try_changes().unwrap()[i].clone();
    let limit = std::mem::size_of::<Vec<Change>>() + 64 + ParsedBytesCache::change_bytes(&original);
    let shared = block.clone();
    let block = extract_replay_window(block, i, limit).unwrap_err();
    drop(shared);
    let window = extract_replay_window(block, i, limit).unwrap();
    assert_eq!(window.counter_range, (4, 8));
    assert!(window.bytes <= limit);
    let kept = &window.changes[0];
    assert_eq!(kept.id, original.id);
    assert_eq!(kept.deps, original.deps);
    assert_eq!(kept.ops.len(), 2);
    let inserts = |c: &Change| {
        let InnerContent::List(InnerListOp::InsertText { slice: text, .. }) = &c.ops[0].content
        else {
            panic!()
        };
        let InnerContent::List(InnerListOp::Insert { slice: list, .. }) = &c.ops[1].content else {
            panic!()
        };
        (text.clone(), list.clone())
    };
    let (t, l) = inserts(kept);
    let (old_t, old_l) = inserts(&original);
    assert_eq!(t, old_t);
    assert_eq!(l, old_l);
    assert_ne!(t.as_bytes().as_ptr(), old_t.as_bytes().as_ptr());
    assert_ne!(l.as_slice().as_ptr(), old_l.as_slice().as_ptr());
}

#[test]
fn streamed_index_matches_history_order_and_keeps_only_resident_changes() {
    let source = peer(7);
    for peer_id in [7, 11, 3] {
        source.set_peer_id(peer_id).unwrap();
        for i in 0..8 {
            source
                .get_map("values")
                .insert(&format!("key{i}"), peer_id.to_string().repeat(6000))
                .unwrap();
            source.commit_then_renew();
        }
    }
    let target = LoroDoc::new_auto_commit();
    target
        .import(&source.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    target.set_peer_id(5).unwrap();
    target.get_map("values").insert("other", 5).unwrap();
    target.commit_then_renew();
    let oplog = target.oplog().lock();
    let store = &oplog.change_store;
    assert!(store.get_change(ID::new(3, 2)).is_some());
    let before = store.inner.lock().mem_parsed_kv.len();
    let mut indexed = Vec::new();
    store.visit_all_changes_cold(&mut |c| indexed.push((c.id, c.ctr_end())));
    assert_eq!(before, store.inner.lock().mem_parsed_kv.len());
    // A clean full cold pass verifies all bodies without pinning cold blocks.
    assert!(!store.may_have_unparsed_bodies());
    let mut expected = Vec::new();
    store.visit_all_changes(&mut |c| expected.push((c.id, c.ctr_end())));
    assert_eq!(indexed, expected);
    assert_eq!(indexed.len(), 25);
    truncate_block(store, ID::new(7, 3));
    store.visit_all_changes_cold(&mut |_| {});
    assert_corrupt(store.corrupt_block_error());
}

#[test]
fn cold_spans_project_only_overlapping_ops_and_do_not_pin_history() {
    let source = peer(1);
    for i in 0..48 {
        source
            .get_text(format!("t{i}").as_str())
            .insert_unicode(0, &"x".repeat(512))
            .unwrap();
    }
    source.commit_then_renew();
    let snapshot = source.export(ExportMode::Snapshot).unwrap();
    let target = LoroDoc::from_snapshot_source(Arc::new(Bytes::from(snapshot))).unwrap();
    let oplog = target.oplog().lock();
    let store = &oplog.change_store;
    let before = store.inner.lock().mem_parsed_kv.len();
    let span = IdSpan::new(1, 512 + 51, 512 * 44 + 1);
    let mut found = FxHashSet::default();
    assert_eq!(
        store.collect_cold_span(span, &mut found).unwrap(),
        IdSpan::new(1, span.counter.end, span.counter.end)
    );
    assert_eq!(found.len(), 44);
    assert_eq!(store.inner.lock().mem_parsed_kv.len(), before);
    assert_eq!(store.inner.lock().scans.as_ref().unwrap().span_count(), 1);
    assert_eq!(
        oplog
            .try_containers_in_spans(std::iter::once(span))
            .unwrap(),
        found
    );
    assert_eq!(store.inner.lock().scans.as_ref().unwrap().span_count(), 1);

    for s in [
        IdSpan::new(1, 2000, 1000),
        IdSpan::new(1, 512 * 48, 512 * 48 + 8),
    ] {
        assert_eq!(
            store
                .collect_cold_span(s, &mut FxHashSet::default())
                .unwrap(),
            s
        );
    }
    let mut extended = FxHashSet::default();
    store
        .collect_cold_span(IdSpan::new(1, span.counter.start, 512 * 47), &mut extended)
        .unwrap();
    assert_eq!(extended.len(), 46);
    assert!(extended.is_superset(&found));
    assert_eq!(store.inner.lock().scans.as_ref().unwrap().entry_count(), 46);
    let suffix = store
        .collect_cold_span(IdSpan::new(1, 51, 512 * 48 + 8), &mut FxHashSet::default())
        .unwrap();
    assert_eq!(suffix, IdSpan::new(1, 512 * 48, 512 * 48 + 8));
    let mut expected = FxHashSet::default();
    for change in store.try_iter_changes(span).unwrap() {
        for op in change.ops.iter() {
            if op.ctr_last() >= span.counter.start && op.counter < span.counter.end {
                expected.insert(op.container);
            }
        }
    }
    assert_eq!(found, expected);
    store.compact_parsed_blocks();
    assert!(store.inner.lock().scans.is_none());
    let mut second = FxHashSet::default();
    assert_eq!(
        store.collect_cold_span(span, &mut second).unwrap(),
        IdSpan::new(1, span.counter.end, span.counter.end)
    );
    assert_eq!(second, found);

    // Even an identical span must be checked after a KV mutation.
    truncate_block(store, ID::new(1, 512 * 20));
    let mut failed = FxHashSet::default();
    assert_corrupt(store.collect_cold_span(span, &mut failed));
    assert!(failed.is_empty());
    assert!(store.inner.lock().scans.is_none());
    assert_corrupt(store.corrupt_block_error());
}

#[test]
fn legacy_block_iteration_skips_only_the_broken_block() {
    for position in 0..3 {
        let (store, end, _) = kv_only_store_and_next_change();
        let ids: Vec<_> = store
            .external_kv
            .lock()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .filter(|(key, _)| key.len() == 12)
            .map(|(key, _)| ID::from_bytes(&key))
            .collect();
        assert!(ids.len() >= 3);
        let broken = ids[match position {
            0 => 0,
            1 => ids.len() / 2,
            _ => ids.len() - 1,
        }];
        truncate_block(&store, broken);
        let span = IdSpan::new(1, 0, end);
        let blocks = store.iter_blocks_inner(span, false).unwrap();
        assert_eq!(blocks.len(), ids.len() - 1, "position={position}");
        assert!(blocks
            .iter()
            .all(|(block, _, _)| block.counter_range.0 != broken.counter));
        assert_corrupt(store.corrupt_block_error());
        assert!(store.iter_changes(span).count() > 0);
        assert_corrupt(store.iter_blocks_inner(span, true));
    }
}

#[test]
fn body_validation_stays_lazy_after_header_reads_and_can_be_reset_by_rollback() {
    let (store, _end, _) = kv_only_store_and_next_change();
    assert!(store.may_have_unparsed_bodies());
    assert!(store.get_dag_nodes_that_contains(ID::new(1, 0)).is_some());
    assert!(store.may_have_unparsed_bodies());
    let arena = store.arena.checkpoint_for_rollback();
    store.visit_all_changes_cold(&mut |_| {});
    assert!(!store.may_have_unparsed_bodies());
    let post_cold = store.arena.checkpoint_for_rollback();
    store.rollback_arena(post_cold);
    assert!(!store.may_have_unparsed_bodies());
    store.rollback_arena(arena);
    assert!(store.may_have_unparsed_bodies());

    let (store, end, _) = kv_only_store_and_next_change();
    assert!(store.may_have_unparsed_bodies());
    let arena = store.arena.checkpoint_for_rollback();
    store.visit_all_changes(&mut |_| {});
    assert!(!store.may_have_unparsed_bodies());
    store.rollback_arena(arena);
    assert!(store.may_have_unparsed_bodies());
    assert!(store.get_change(ID::new(1, end - 1)).is_some());
    store.visit_all_changes(&mut |_| {});
    assert!(!store.may_have_unparsed_bodies());
}

#[test]
fn the_creator_resolver_reports_an_unparsable_block_instead_of_panicking() {
    let (store, _) = kv_only_store_with_truncated_first_block();
    let resolve = store.creator_resolver();
    assert!(store.corrupt_block_error().is_ok());
    assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Corrupt);
    let err = store.corrupt_block_error().unwrap_err();
    assert!(
        matches!(&err, LoroError::DecodeError(msg) if msg.contains("cannot parse change block")),
        "{err}"
    );
}

#[test]
fn every_reader_records_an_unparsable_block() {
    let (store, end) = kv_only_store_with_truncated_first_block();
    assert!(store.get_change(ID::new(1, end - 1)).is_some());
    assert!(store.corrupt_block_error().is_ok());
    assert!(store.get_change(ID::new(1, 0)).is_none());
    assert!(store.corrupt_block_error().is_err());

    let (store, _) = kv_only_store_with_truncated_first_block();
    let mut visited = 0;
    store.visit_all_changes(&mut |_| visited += 1);
    assert!(visited > 0);
    assert!(store.corrupt_block_error().is_err());

    let (store, _) = kv_only_store_with_truncated_first_block();
    assert!(store.get_change_by_lamport_lte(IdLp::new(1, 0)).is_none());
    assert!(store.corrupt_block_error().is_err());
}

fn snapshot_with_a_container_only_the_history_knows() -> (Vec<u8>, ContainerID, PeerID) {
    let a = peer(1);
    let tree = a.get_tree("tree");
    let parent = tree.create(TreeParentId::Root).unwrap();
    a.commit_then_renew();
    let b = a.fork();
    b.set_peer_id(2).unwrap();
    let child = b
        .get_tree("tree")
        .create(TreeParentId::Node(parent))
        .unwrap();
    b.commit_then_renew();
    for _ in 0..60 {
        b.get_text("filler")
            .insert(0, &"x".repeat(30), PosType::Unicode)
            .unwrap();
        b.commit_then_renew();
    }
    tree.delete(parent).unwrap();
    a.commit_then_renew();
    a.import(&b.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let snapshot = a.export(ExportMode::Snapshot).unwrap();
    (snapshot, child.associated_meta_container(), 2)
}

#[test]
fn a_doc_with_an_unparsable_block_neither_panics_nor_exports_partial_history() {
    let (snapshot, meta, peer_id) = snapshot_with_a_container_only_the_history_knows();
    assert!(doc_from_snapshot(&snapshot).has_container(&meta));

    let doc = doc_with_truncated_block(&snapshot, peer_id);
    let value = doc.get_deep_value();
    assert!(!doc.has_container(&meta));
    assert_eq!(doc.get_deep_value(), value);

    let mid = Frontiers::from(ID::new(peer_id, 10));
    assert_corrupt(doc.checkout(&mid));
    assert_corrupt(doc.diff(&mid, &doc.oplog_frontiers()));
    assert_corrupt(doc.import(&snapshot));
    assert_corrupt(doc.fork_at(&doc.oplog_frontiers()).map(|_| ()));
    assert!(doc.export(ExportMode::all_updates()).is_err());
    assert!(doc.export(ExportMode::Snapshot).is_err());
    assert!(LoroDoc::new().merge(&doc).is_err());
    assert_eq!(doc.get_deep_value(), value);
}

#[test]
fn the_first_dag_reader_reports_unparsable_tree_history_without_changing_state() {
    let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
    for api in ["checkout", "diff", "revert", "frontiers", "travel", "cmp"] {
        let doc = doc_with_truncated_block(&snapshot, peer_id);
        assert!(doc.oplog().lock().check_history_parsable().is_ok());
        let value = doc.get_deep_value();
        let state_frontiers = doc.state_frontiers();
        let mid = Frontiers::from(ID::new(peer_id, 10));
        let result = match api {
            "checkout" => doc.checkout(&mid).map_err(|err| err.to_string()),
            "diff" => doc
                .diff(&mid, &state_frontiers)
                .map(|_| ())
                .map_err(|err| err.to_string()),
            "revert" => doc.revert_to(&mid).map_err(|err| err.to_string()),
            "frontiers" => doc
                .try_frontiers_to_vv(&mid)
                .map(|_| ())
                .map_err(|err| err.to_string()),
            "travel" => doc
                .travel_change_ancestors(&[ID::new(peer_id, 10)], &mut |_| {
                    std::ops::ControlFlow::Continue(())
                })
                .map_err(|err| err.to_string()),
            "cmp" => doc
                .cmp_frontiers(&mid, &state_frontiers)
                .map(|_| ())
                .map_err(|err| err.to_string()),
            _ => unreachable!(),
        };
        assert!(
            result.unwrap_err().contains("cannot parse change block"),
            "{api}"
        );
        assert_eq!(doc.get_deep_value(), value, "{api}");
        assert_eq!(doc.state_frontiers(), state_frontiers, "{api}");
        assert!(matches!(
            doc.oplog().lock().check_history_parsable(),
            Err(LoroError::DecodeError(_))
        ));
    }
}

#[test]
fn a_detached_fork_records_unparsable_history_before_its_infallible_boundary_panics() {
    let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
    let doc = doc_with_truncated_block(&snapshot, peer_id);
    let value = doc.get_deep_value();
    doc.detach();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| doc.fork())).is_err());
    assert_eq!(doc.get_deep_value(), value);
    assert_corrupt(doc.checkout(&doc.oplog_frontiers()));
}

#[test]
fn a_recorded_parse_failure_does_not_panic_where_no_error_can_be_returned() {
    let (snapshot, _, _) = snapshot_with_a_container_only_the_history_knows();
    let doc = doc_from_snapshot(&snapshot);
    doc.set_peer_id(9).unwrap();
    doc.start_auto_commit();
    let undo = crate::UndoManager::new(&doc);
    doc.get_text("new")
        .insert(0, "edit", PosType::Unicode)
        .unwrap();
    doc.commit_then_renew();
    let latest = doc.oplog_frontiers();
    doc.oplog()
        .lock()
        .change_store
        .parse_failures
        .record(ID::new(2, 0), &LoroError::DecodeDataCorruptionError);

    assert!(doc.checkout(&latest).is_err());
    assert!(doc.export(ExportMode::Snapshot).is_err());
    assert!(doc.fork_at(&latest).is_err());
    assert!(doc.diff(&latest, &latest).is_err());
    assert!(doc.revert_to(&latest).is_err());

    doc.detach();
    let fork = doc.fork();
    assert_eq!(fork.get_deep_value(), doc.get_deep_value());
    doc.checkout_to_latest();
    assert!(!doc.is_detached());
    assert_eq!(doc.fork().get_deep_value(), doc.get_deep_value());
    assert!(undo.undo().unwrap());
    assert_eq!(doc.get_text("new").to_string(), "");
}

#[test]
fn an_export_that_finds_an_unparsable_block_fails_instead_of_skipping_it() {
    let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
    let doc = doc_with_truncated_block(&snapshot, peer_id);
    assert_corrupt(doc.export(ExportMode::all_updates()));
}

#[test]
fn rollback_evicts_older_blocks_cached_during_the_scope() {
    let (store, end, next) = kv_only_store_and_next_change();
    let mut old_vv = VersionVector::new();
    old_vv.insert(1, end);
    let mut rollback = ChangeStoreRollback::new(Arc::new(old_vv));
    let arena = store.arena.checkpoint_for_rollback();
    store.insert_change_with_rollback(next.clone(), true, false, &mut rollback);
    assert!(store.get_change(ID::new(1, 0)).is_some());
    store.rollback_import(rollback, arena);
    store.insert_change(next, true, false);
    assert!(store.get_change(ID::new(1, end)).is_some());
    assert!(store.get_change(ID::new(1, 0)).is_some());
}

#[test]
fn insert_after_caching_early_block_skips_stale_merge() {
    let (store, end, next) = kv_only_store_and_next_change();
    assert!(store.get_change(ID::new(1, 0)).is_some());
    assert_eq!(store.inner.lock().mem_parsed_kv.len(), 1);
    assert!(
        store
            .inner
            .lock()
            .mem_parsed_kv
            .values()
            .next()
            .unwrap()
            .counter_range
            .1
            < end
    );

    store.insert_change(next.clone(), true, false);
    assert!(store.get_change(ID::new(1, end)).is_some());
    assert!(store.get_change(ID::new(1, end / 2)).is_some());

    let mut vv = VersionVector::new();
    vv.insert(1, end + next.atom_len() as Counter);
    let frontiers = Frontiers::from_id(next.id_last());
    let encoded = store.encode_all(&vv, &frontiers);

    let reopened = ChangeStore::new_for_test();
    let _ = reopened.import_all(encoded).unwrap();
    assert!(reopened.get_change(ID::new(1, 0)).is_some());
    assert!(reopened.get_change(ID::new(1, end / 2)).is_some());
    assert!(reopened.get_change(ID::new(1, end)).is_some());
}

#[test]
fn rollback_restores_unflushed_block_that_was_appended_to() {
    let doc = peer(1);
    doc.set_change_merge_interval(-1);
    let text = doc.get_text("t");
    for i in 0..40 {
        text.insert(i, "a", PosType::Unicode).unwrap();
        if i % 3 == 0 {
            doc.get_map("m").insert("k", i as i64).unwrap();
        }
        doc.commit_then_renew();
    }
    let mut changes = Vec::new();
    let arena = {
        let oplog = doc.oplog().lock();
        oplog
            .change_store
            .visit_all_changes(&mut |c| changes.push(c.clone()));
        oplog.arena.clone()
    };
    let new_store = || ChangeStore::new_mem(&arena, Arc::new(AtomicI64::new(0)));
    assert!(changes.len() > 10);
    let (first, rest) = changes.split_at(changes.len() / 2);
    let vv_of = |cs: &[Change]| {
        let mut vv = VersionVector::new();
        vv.insert(1, cs.last().unwrap().ctr_end());
        vv
    };

    let rolled_back = new_store();
    for c in first {
        rolled_back.insert_change(c.clone(), true, false);
    }
    let mut rollback = ChangeStoreRollback::new(Arc::new(vv_of(first)));
    let arena_checkpoint = arena.checkpoint_for_rollback();
    for c in &rest[..rest.len() / 2] {
        rolled_back.insert_change_with_rollback(c.clone(), true, false, &mut rollback);
    }
    rolled_back.rollback_import(rollback, arena_checkpoint);
    assert!(rolled_back
        .get_change(ID::new(1, vv_of(first)[&1]))
        .is_none());
    for c in rest {
        rolled_back.insert_change(c.clone(), true, false);
    }

    let direct = new_store();
    for c in &changes {
        direct.insert_change(c.clone(), true, false);
    }
    let vv = vv_of(&changes);
    let frontiers = Frontiers::from_id(changes.last().unwrap().id_last());
    assert_eq!(
        rolled_back.encode_all(&vv, &frontiers),
        direct.encode_all(&vv, &frontiers)
    );
}

#[test]
fn lamport_lookup_finds_unflushed_mem_blocks() {
    let doc = peer(1);
    let text = doc.get_text("t");
    text.insert(0, &"x".repeat(500), PosType::Unicode).unwrap();
    doc.commit_then_renew();

    let doc2 = peer(2);
    let text2 = doc2.get_text("t2");
    text2
        .insert(0, &"y".repeat(3000), PosType::Unicode)
        .unwrap();
    doc2.commit_then_renew();
    doc.import(&doc2.export(ExportMode::all_updates()).unwrap())
        .unwrap();

    let text = doc.get_text("t");
    text.insert(0, &"z".repeat(500), PosType::Unicode).unwrap();
    doc.commit_then_renew();

    let oplog = doc.oplog().lock();
    let change = oplog
        .change_store
        .get_change_by_lamport_lte(IdLp::new(1, 700))
        .expect("the change should be found in the unflushed mem blocks");
    assert_eq!(change.id.peer, 1);
    assert!(change.lamport <= 700);
    assert_eq!(change.id.counter + change.atom_len() as Counter, 500);
}

#[test]
fn root_history_names_reject_oversized_name_without_retaining_it() {
    let mut names = FxHashSet::default();
    let mut name_bytes = 0;
    let oversized_name = "x".repeat(MAX_ROOT_HISTORY_NAME_BYTES + 1);
    let oversized = ContainerID::new_root(&oversized_name, crate::ContainerType::Map);

    assert!(!record_root_name(&mut names, &mut name_bytes, &oversized));
    assert!(names.is_empty());
    assert_eq!(name_bytes, 0);
}

#[test]
fn test_change_store() {
    let doc = LoroDoc::new_auto_commit();
    doc.set_record_timestamp(true);
    let t = doc.get_text("t");
    t.insert(0, "hello", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let t = doc.get_list("t");
    t.insert(0, "hello").unwrap();
    test_encode_decode(doc);
}

#[test]
fn test_synced_doc() -> LoroResult<()> {
    let doc_a = LoroDoc::new_auto_commit();
    let doc_b = LoroDoc::new_auto_commit();
    let doc_c = LoroDoc::new_auto_commit();

    {
        let map = doc_a.get_map("root");
        map.insert_container("text", TextHandler::new_detached())?;
        map.insert_container("list", ListHandler::new_detached())?;
        map.insert_container("tree", TreeHandler::new_detached())?;
    }

    {
        let initial_state = doc_a.export(ExportMode::all_updates()).unwrap();
        doc_b.import(&initial_state)?;
        doc_c.import(&initial_state)?;
    }

    {
        let map = doc_b.get_map("root");
        let text = map
            .insert_container("text", TextHandler::new_detached())
            .unwrap();
        text.insert(0, "Hello, ", PosType::Unicode)?;

        let list = map
            .insert_container("list", ListHandler::new_detached())
            .unwrap();
        list.push("world")?;
    }

    {
        let map = doc_c.get_map("root");
        let tree = map
            .insert_container("tree", TreeHandler::new_detached())
            .unwrap();
        let node_id = tree.create(TreeParentId::Root)?;
        tree.get_meta(node_id)?.insert("key", "value")?;
        let node_b = tree.create(TreeParentId::Root)?;
        tree.move_to(node_b, TreeParentId::Root, 0).unwrap();

        let movable_list = map
            .insert_container("movable", MovableListHandler::new_detached())
            .unwrap();
        movable_list.push("item1".into())?;
        movable_list.push("item2".into())?;
        movable_list.mov(0, 1)?;
    }

    exchange(&doc_a, &doc_b);
    exchange(&doc_a, &doc_c);

    test_encode_decode(doc_a);
    Ok(())
}

/// Regression for #1437: repeated single-change header lookups on cold blocks
/// (as performed by `try_latest_critical_version_below_meet` after `fork()`)
/// must decode and body-verify each cold block at most once without inserting
/// cold blocks into `mem_parsed_kv`, and still fail closed on corrupt blocks.
#[test]
fn header_reader_caches_cold_block_headers_and_verifies_body_once() {
    // Build a 2-peer interleaved history so each peer has dozens of distinct
    // non-mergeable changes packed into a small number of cold KV blocks.
    let doc_a = peer(1);
    let doc_b = peer(2);
    for i in 0..60 {
        let va = doc_a.oplog_vv();
        doc_a
            .get_text("t")
            .insert(0, &format!("a{i}"), PosType::Unicode)
            .unwrap();
        doc_a.commit_then_renew();
        let ua = doc_a
            .export(crate::encoding::ExportMode::updates(&va))
            .unwrap();

        let vb = doc_b.oplog_vv();
        doc_b
            .get_text("t")
            .insert(0, &format!("b{i}"), PosType::Unicode)
            .unwrap();
        doc_b.commit_then_renew();
        let ub = doc_b
            .export(crate::encoding::ExportMode::updates(&vb))
            .unwrap();

        doc_a.import(&ub).unwrap();
        doc_b.import(&ua).unwrap();
    }
    let (bytes, end_a) = encode_oplog_and_end(&doc_a);
    let store = ChangeStore::new_for_test();
    let _ = store.import_all(bytes).unwrap();
    assert!(store.inner.lock().mem_parsed_kv.is_empty());

    let expected = store
        .try_iter_change_headers(IdSpan::new(1, 0, end_a))
        .unwrap();
    assert!(expected.len() >= 40);

    let before_parses = BLOCK_PARSES.with(|n| n.get());
    let mut reader = store.header_reader();
    for (id, deps) in expected.iter().rev() {
        let got = reader
            .try_iter_change_headers(IdSpan::new(id.peer, id.counter, id.counter + 1))
            .unwrap();
        assert_eq!(got, vec![(*id, deps.clone())]);
    }
    let parses = BLOCK_PARSES.with(|n| n.get()) - before_parses;
    // 60 small changes pack into ~6 cold blocks; repeated per-change lookups
    // must parse/verify each cold block once, not once per change (which was 60).
    assert!(
        parses <= expected.len() / 5,
        "header_reader re-parsed cold blocks per change: parses={parses}, changes={}",
        expected.len()
    );
    drop(reader);
    assert!(store.inner.lock().mem_parsed_kv.is_empty());

    // Corrupt cold block still fails closed through header_reader.
    let id = ID::new(1, 0);
    truncate_block(&store, id);
    let mut corrupt_reader = store.header_reader();
    assert_corrupt(corrupt_reader.try_iter_change_headers(IdSpan::new(1, 0, 1)));
    assert_corrupt(store.corrupt_block_error());
}
