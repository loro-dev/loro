//! End-to-end real-allocator (`GlobalAlloc`) memory ceiling tests covering
//! Loro's unified low-memory paths:
//!
//! 1. Plain-text compact storage (`TextStorage::Packed`) across edits,
//!    snapshots, remote plain-text imports, reads, and checkouts.
//! 2. Shallow and state-only snapshot lazy loading (zero eager materialization).
//! 3. Repeated large-map overwrites + cold checkouts without pinning cold blocks.
//! 4. Cold multi-peer sequential and concurrent map imports without eager DAG /
//!    history materialization.
//! 5. Multi-doc shared KV block cache global byte cap, dynamic shrink, and
//!    `reclaim_global_memory` real heap reclamation.
//! 6. Streaming text edits + periodic `updates`/`Snapshot` exports without
//!    unbounded `StrArena` or `ChangeStore` retention.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{
    atomic::{AtomicIsize, Ordering::Relaxed},
    Mutex,
};

use loro::{
    global_memory_stats, reclaim_global_memory, set_global_memory_budget, ExportMode,
    GlobalMemoryBudget, LoroDoc, LoroList, LoroMap, LoroText, StyleConfig, StyleConfigMap,
};

struct TrackingAlloc;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
/// Serialize tests in this binary because they share process-global `LIVE`/`PEAK`
/// counters and `GlobalMemoryBudget`.
static SERIAL: Mutex<()> = Mutex::new(());

#[inline]
fn update_peak(now: isize) {
    let mut prev = PEAK.load(Relaxed);
    while now > prev {
        match PEAK.compare_exchange_weak(prev, now, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(cur) => prev = cur,
        }
    }
}

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(layout.size() as isize, Relaxed) + layout.size() as isize;
        update_peak(now);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Relaxed);
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let delta = size as isize - layout.size() as isize;
        let now = LIVE.fetch_add(delta, Relaxed) + delta;
        if delta > 0 {
            update_peak(now);
        }
        System.realloc(ptr, layout, size)
    }
}

// Own test binary so unrelated test suites cannot perturb `LIVE`/`PEAK`.
#[global_allocator]
static ALLOCATOR: TrackingAlloc = TrackingAlloc;

struct ResetGlobalBudgetGuard;

impl Drop for ResetGlobalBudgetGuard {
    fn drop(&mut self) {
        set_global_memory_budget(GlobalMemoryBudget::default());
    }
}

fn lock_test() -> (std::sync::MutexGuard<'static, ()>, ResetGlobalBudgetGuard) {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    set_global_memory_budget(GlobalMemoryBudget::default());
    (guard, ResetGlobalBudgetGuard)
}

struct HeapDelta {
    live_bytes: isize,
    peak_bytes: isize,
}

fn measure_heap<R>(f: impl FnOnce() -> R) -> (R, HeapDelta) {
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let out = f();
    let end = LIVE.load(Relaxed);
    let peak = PEAK.load(Relaxed);
    (
        out,
        HeapDelta {
            live_bytes: end - base,
            peak_bytes: peak - base,
        },
    )
}

/// End-to-end plain text stays compact (`TextStorage::Packed`) across local
/// edits, snapshot reopen, remote plain-text import, reads, and plain checkout.
/// Accidental unpacking to `TextStorage::Rich` blows up state & live heap by ~5-10x.
#[test]
fn plain_text_e2e_memory_stays_compact_across_edits_snapshots_imports_and_checkout() {
    let _guard = lock_test();

    // 500 commits of 1 KiB distinct plain text chunks (~500 KiB total).
    const COMMITS: usize = 500;
    const CHUNK_LEN: usize = 1024;
    const TOTAL_TEXT_BYTES: usize = COMMITS * CHUNK_LEN;

    let (snapshot, mid_frontiers, expected_mid_len, expected_full) = {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let text = doc.get_text("body");
        let mut mid_frontiers = None;
        for i in 0..COMMITS {
            let chunk = format!("{i:04}:{}", "a".repeat(CHUNK_LEN - 5));
            text.insert(text.len_unicode(), &chunk).unwrap();
            doc.commit();
            if i == COMMITS / 2 - 1 {
                mid_frontiers = Some(doc.oplog_frontiers());
            }
        }
        let expected_full = text.to_string();
        assert_eq!(expected_full.len(), TOTAL_TEXT_BYTES);
        let snap = doc.export(ExportMode::Snapshot).unwrap();
        (
            snap,
            mid_frontiers.unwrap(),
            (COMMITS / 2) * CHUNK_LEN,
            expected_full,
        )
    };

    // Build a remote plain-text update on top of the snapshot.
    let remote_update = {
        let peer2 = LoroDoc::from_snapshot(&snapshot).unwrap();
        peer2.set_peer_id(2).unwrap();
        let vv_before = peer2.oplog_vv();
        let text = peer2.get_text("body");
        text.insert(text.len_unicode(), "remote-plain-tail")
            .unwrap();
        peer2.commit();
        peer2.export(ExportMode::updates(&vv_before)).unwrap()
    };

    // Reopen cold, apply remote plain-text update, slice/cursor/read, and
    // perform a plain checkout + return to latest, measuring real allocator bytes.
    let ((reopened, stats_after_ops), delta) = measure_heap(|| {
        let doc = LoroDoc::from_snapshot(&snapshot).unwrap();
        doc.set_peer_id(3).unwrap();
        doc.import(&remote_update).unwrap();

        let text = doc.get_text("body");
        assert_eq!(
            text.len_utf8(),
            TOTAL_TEXT_BYTES + "remote-plain-tail".len()
        );
        assert_eq!(text.slice(0, 16).unwrap(), "0000:aaaaaaaaaaa");
        let cursor = text.get_cursor(100, loro::cursor::Side::Middle).unwrap();
        assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 100);

        // Plain-text checkout & return to latest must stay compact.
        doc.checkout(&mid_frontiers).unwrap();
        assert_eq!(doc.get_text("body").len_utf8(), expected_mid_len);
        doc.try_checkout_to_latest().unwrap();
        assert!(doc.get_text("body").to_string().starts_with(&expected_full));
        assert!(doc
            .get_text("body")
            .to_string()
            .ends_with("remote-plain-tail"));

        let stats = doc.memory_stats();
        (doc, stats)
    });

    // Packed plain text keeps ~512 KiB of text well under 2.5x in state_bytes
    // and under 3.5 MiB live heap (Rich fugue rope would be far larger).
    assert!(
        stats_after_ops.state_bytes < 1_400_000,
        "plain-text state_bytes regressed (possible Packed->Rich promotion): {:?}",
        stats_after_ops
    );
    assert!(
        delta.live_bytes < 3_500_000,
        "plain-text e2e live heap regressed: live={} peak={} stats={:?}",
        delta.live_bytes,
        delta.peak_bytes,
        stats_after_ops
    );

    // Styling via `mark` still promotes cleanly and preserves exact text.
    let mut style_cfg = StyleConfigMap::new();
    style_cfg.insert("bold".into(), StyleConfig::default());
    reopened.config_text_style(style_cfg);
    reopened.get_text("body").mark(0..5, "bold", true).unwrap();
    reopened.commit();
    assert_eq!(
        reopened.get_text("body").len_utf8(),
        TOTAL_TEXT_BYTES + "remote-plain-tail".len()
    );
}

/// End-to-end shallow and state-only snapshots stay lazy on open (zero eager
/// container materialization) and keep real heap proportional to compressed KV.
#[test]
fn shallow_and_state_only_snapshots_stay_lazy_with_bounded_real_heap() {
    let _guard = lock_test();

    const CONTAINERS: usize = 400;
    const PAYLOAD_LEN: usize = 4096;

    let (shallow_snap, state_only_snap, target_key_0_val) = {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        for i in 0..CONTAINERS {
            let map = doc.get_map(format!("m_{i:04}"));
            let payload = format!("doc-{i:04}-{}", "p".repeat(PAYLOAD_LEN));
            map.insert("payload", payload).unwrap();
            let list = map.insert_container("items", LoroList::new()).unwrap();
            list.push(i as i64).unwrap();
            let text = map.insert_container("note", LoroText::new()).unwrap();
            text.insert(0, &format!("note-{i}")).unwrap();
        }
        doc.commit();
        let frontiers = doc.oplog_frontiers();
        let shallow = doc
            .export(ExportMode::shallow_snapshot(&frontiers))
            .unwrap();
        let state_only = doc.export(ExportMode::state_only(None)).unwrap();
        let expected0 = doc
            .get_map("m_0000")
            .get("payload")
            .unwrap()
            .into_value()
            .unwrap()
            .into_string()
            .unwrap()
            .to_string();
        (shallow, state_only, expected0)
    };

    for (label, bytes) in [
        ("shallow_snapshot", &shallow_snap),
        ("state_only_snapshot", &state_only_snap),
    ] {
        let ((doc, stats_cold), open_delta) = measure_heap(|| {
            let d = LoroDoc::from_snapshot(bytes).unwrap();
            let s = d.memory_stats();
            (d, s)
        });
        assert_eq!(
            stats_cold.state_bytes, 0,
            "{label}: expected 0 materialized state_bytes before reads, got {stats_cold:?}"
        );
        assert_eq!(
            stats_cold.value_cache_bytes, 0,
            "{label}: expected 0 value_cache_bytes before reads, got {stats_cold:?}"
        );
        assert_eq!(
            stats_cold.change_cache_bytes, 0,
            "{label}: expected 0 change_cache_bytes before reads, got {stats_cold:?}"
        );
        // 400 containers * ~4 KiB raw = ~1.6 MiB uncompressed; compressed lazy
        // open should stay far below materialized size.
        assert!(
            open_delta.live_bytes < 512 * 1024,
            "{label}: lazy open retained {} bytes (peak {})",
            open_delta.live_bytes,
            open_delta.peak_bytes
        );

        // Reading 4 containers should not materialize the other 396.
        let (_, read_delta) = measure_heap(|| {
            for i in 0..4 {
                let map = doc.get_map(format!("m_{i:04}"));
                let val = map
                    .get("payload")
                    .unwrap()
                    .into_value()
                    .unwrap()
                    .into_string()
                    .unwrap();
                if i == 0 {
                    assert_eq!(val.as_str(), target_key_0_val);
                }
            }
        });
        assert!(
            read_delta.live_bytes < 256 * 1024,
            "{label}: reading 4 of {CONTAINERS} containers retained {} bytes",
            read_delta.live_bytes
        );
        drop(doc);
    }
}

/// Repeated large-map overwrites + cold checkouts keep real heap and
/// `change_cache_bytes` bounded (no pinning every historical payload in RAM).
#[test]
fn repeated_large_map_overwrites_and_cold_checkouts_keep_real_heap_bounded() {
    let _guard = lock_test();

    const ROUNDS: usize = 6;
    const PAYLOAD_SIZE: usize = 1024 * 1024; // 1 MiB per round

    let (snapshot, round_frontiers) = {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let mut versions = Vec::with_capacity(ROUNDS);
        for r in 0..ROUNDS {
            // Moderately incompressible pseudo-random bytes so KV storage is real.
            let mut buf = vec![0u8; PAYLOAD_SIZE];
            let mut x = (r as u32 + 1).wrapping_mul(0x9E37_79B9);
            for chunk in buf.chunks_exact_mut(4) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                chunk.copy_from_slice(&x.to_le_bytes());
            }
            doc.get_map("blob").insert("data", buf).unwrap();
            doc.commit();
            versions.push(doc.oplog_frontiers());
        }
        (doc.export(ExportMode::Snapshot).unwrap(), versions)
    };

    let ((doc, stats), delta) = measure_heap(|| {
        let d = LoroDoc::from_snapshot(&snapshot).unwrap();
        // Jump across historical versions and back to latest.
        for f in [
            &round_frontiers[0],
            &round_frontiers[3],
            &round_frontiers[1],
        ] {
            d.checkout(f).unwrap();
            let v = d.get_map("blob").get("data").unwrap().into_value().unwrap();
            assert_eq!(v.into_binary().unwrap().len(), PAYLOAD_SIZE);
        }
        d.try_checkout_to_latest().unwrap();
        let _ = d.reclaim_memory();
        let s = d.memory_stats();
        (d, s)
    });

    // After checkouts + reclaim, at most the single latest head block (~1 MiB)
    // stays warm — never all 6 historical 1 MiB payloads (~6 MiB).
    assert!(
        stats.change_cache_bytes <= PAYLOAD_SIZE + 128 * 1024,
        "expected at most 1 warm block after reclaim (not all {ROUNDS} rounds): {stats:?}"
    );
    assert_eq!(
        stats.state_bytes, 0,
        "expected state_bytes to be demoted after reclaim: {stats:?}"
    );
    assert_eq!(
        stats.block_cache_bytes, 0,
        "expected block_cache_bytes to be cleared after reclaim: {stats:?}"
    );
    assert!(
        delta.live_bytes < (snapshot.len() as isize) + 3 * 1024 * 1024,
        "cold large-map checkouts retained too much heap: live={} peak={} snap={} stats={:?}",
        delta.live_bytes,
        delta.peak_bytes,
        snapshot.len(),
        stats
    );
    drop(doc);
}

/// Cold multi-peer sequential and concurrent map imports keep `AppDag`,
/// `ChangeStore`, and real heap bounded without loading full history.
#[test]
fn cold_multi_peer_sequential_and_concurrent_map_imports_keep_real_heap_bounded() {
    let _guard = lock_test();

    const PEERS: u64 = 64;
    const ROUNDS_PER_PEER: usize = 3;

    let (snapshot, seq_update, concurrent_map_update, expected_after_both) = {
        let hub = LoroDoc::new();
        let mut near_head_snap = Vec::new();
        for round in 0..ROUNDS_PER_PEER {
            for peer in 1..=PEERS {
                let p = LoroDoc::new();
                p.set_peer_id(peer).unwrap();
                p.import(&hub.export(ExportMode::all_updates()).unwrap())
                    .unwrap();
                let map = p.get_map("shared");
                map.insert(
                    &format!("k_{peer}_{round}"),
                    format!("val_{peer}_{round}_{}", "z".repeat(2048)),
                )
                .unwrap();
                p.commit();
                hub.import(&p.export(ExportMode::all_updates()).unwrap())
                    .unwrap();
                if round == ROUNDS_PER_PEER - 1 && peer == PEERS - 2 {
                    near_head_snap = hub.export(ExportMode::Snapshot).unwrap();
                }
            }
        }
        let snap = hub.export(ExportMode::Snapshot).unwrap();

        // Sequential update on top of snapshot head.
        let seq_doc = LoroDoc::from_snapshot(&snap).unwrap();
        seq_doc.set_peer_id(1000).unwrap();
        let base_vv = seq_doc.oplog_vv();
        seq_doc
            .get_map("shared")
            .insert("seq_key", "seq_val")
            .unwrap();
        seq_doc.commit();
        let seq_upd = seq_doc.export(ExportMode::updates(&base_vv)).unwrap();

        // Concurrent map update branching 2 turns behind head (realistic sync).
        let conc_peer = LoroDoc::from_snapshot(&near_head_snap).unwrap();
        conc_peer.set_peer_id(2000).unwrap();
        let conc_vv = conc_peer.oplog_vv();
        conc_peer
            .get_map("shared")
            .insert("conc_key", "conc_val")
            .unwrap();
        conc_peer.commit();
        let conc_upd = conc_peer.export(ExportMode::updates(&conc_vv)).unwrap();

        seq_doc.import(&conc_upd).unwrap();
        (snap, seq_upd, conc_upd, seq_doc.get_deep_value())
    };

    let ((cold, stats_seq, stats_both), delta) = measure_heap(|| {
        let d = LoroDoc::from_snapshot(&snapshot).unwrap();
        d.import(&seq_update).unwrap();
        let s1 = d.memory_stats();
        d.import(&concurrent_map_update).unwrap();
        let s2 = d.memory_stats();
        (d, s1, s2)
    });

    assert!(
        stats_seq.change_cache_bytes < 64 * 1024,
        "sequential cold import parsed too much history: {stats_seq:?}"
    );
    assert!(
        stats_seq.dag_bytes < 32 * 1024,
        "sequential cold import materialized too much DAG: {stats_seq:?}"
    );
    assert!(
        stats_both.change_cache_bytes < 128 * 1024,
        "recent concurrent map import pinned too much cold history: {stats_both:?}"
    );
    assert!(
        stats_both.dag_bytes < 64 * 1024,
        "recent concurrent map import materialized too much DAG: {stats_both:?}"
    );
    assert!(
        delta.live_bytes < 2_500_000,
        "cold multi-peer imports retained excessive heap: live={} peak={} snap={} stats={:?}",
        delta.live_bytes,
        delta.peak_bytes,
        snapshot.len(),
        stats_both
    );
    assert_eq!(cold.get_deep_value(), expected_after_both);

    // Reclaiming after cold imports drops live heap well below materialized state.
    let live_before_reclaim = LIVE.load(Relaxed);
    let _ = cold.reclaim_memory();
    let live_after_reclaim = LIVE.load(Relaxed);
    assert!(
        live_after_reclaim < live_before_reclaim - 512 * 1024,
        "expected reclaim_memory to release decoded map + block cache: before={live_before_reclaim} after={live_after_reclaim}"
    );
}

/// Multi-doc shared KV block cache enforces global byte cap across many
/// tables/docs, evicts immediately on dynamic shrink, and `reclaim_global_memory`
/// actually frees real heap bytes.
#[test]
fn multi_doc_shared_block_cache_cap_dynamic_shrink_and_global_reclaim_reduce_real_heap() {
    let _guard = lock_test();

    const DOCS: usize = 8;
    const MAPS_PER_DOC: usize = 80;
    const CAP_INITIAL: usize = 64 * 1024;
    const CAP_SHRUNK: usize = 16 * 1024;

    // Build 8 distinct multi-block snapshots (~300 KiB raw each).
    let snapshots: Vec<(Vec<u8>, serde_json::Value)> = (0..DOCS)
        .map(|d| {
            let src = LoroDoc::new();
            src.set_peer_id(d as u64 + 1).unwrap();
            for i in 0..MAPS_PER_DOC {
                let map = src.get_map(format!("d{d}_m{i:03}"));
                // Distinct incompressible-ish strings so multiple KV blocks exist.
                let body = format!(
                    "doc={d}:idx={i}:{}",
                    ((i * 31 + d) % 97).to_string().repeat(400)
                );
                map.insert("body", body).unwrap();
            }
            src.commit();
            let expected = serde_json::to_value(src.get_deep_value()).unwrap();
            (src.export(ExportMode::Snapshot).unwrap(), expected)
        })
        .collect();

    set_global_memory_budget(
        GlobalMemoryBudget::new()
            .with_max_heap_bytes(64 * 1024 * 1024)
            .with_max_kv_block_cache_bytes(CAP_INITIAL),
    );

    let docs: Vec<LoroDoc> = snapshots
        .iter()
        .enumerate()
        .map(|(idx, (snap, _))| {
            let doc = LoroDoc::from_snapshot(snap).unwrap();
            doc.set_peer_id(1000 + idx as u64).unwrap();
            doc
        })
        .collect();

    // Touch every container across all 8 docs to exercise the shared block cache
    // (> 64 blocks total) and materialize state in RAM.
    for (d_idx, doc) in docs.iter().enumerate() {
        for i in 0..MAPS_PER_DOC {
            let map = doc.get_map(format!("d{d_idx}_m{i:03}"));
            let _ = map.get("body");
            map.insert("touched", i as i64).unwrap();
        }
        doc.commit();
        let g = global_memory_stats();
        assert!(
            g.global_block_cache_bytes <= CAP_INITIAL,
            "shared block cache exceeded cap {CAP_INITIAL}: {g:?}"
        );
    }

    // Dynamically shrink the shared block cache cap and verify immediate eviction.
    set_global_memory_budget(
        GlobalMemoryBudget::new()
            .with_max_heap_bytes(64 * 1024 * 1024)
            .with_max_kv_block_cache_bytes(CAP_SHRUNK),
    );
    let after_shrink = global_memory_stats();
    assert!(
        after_shrink.global_block_cache_bytes <= CAP_SHRUNK,
        "shared block cache did not shrink to {CAP_SHRUNK}: {after_shrink:?}"
    );

    let live_before_reclaim = LIVE.load(Relaxed);
    let state_before_reclaim: usize = docs.iter().map(|d| d.memory_stats().state_bytes).sum();
    assert!(state_before_reclaim > 200 * 1024);

    let freed_reported = reclaim_global_memory(None);
    let live_after_reclaim = LIVE.load(Relaxed);
    let state_after_reclaim: usize = docs.iter().map(|d| d.memory_stats().state_bytes).sum();

    assert!(
        freed_reported > 100 * 1024,
        "freed_reported={freed_reported}"
    );
    assert_eq!(state_after_reclaim, 0, "expected all cold state demoted");
    assert!(
        live_after_reclaim < live_before_reclaim - 100 * 1024,
        "expected real allocator live bytes to drop substantially after global reclaim: before={live_before_reclaim} after={live_after_reclaim}"
    );

    // Every doc rehydrates exact data after reclamation.
    for (d_idx, (doc, (_, expected_base))) in docs.iter().zip(snapshots.iter()).enumerate() {
        let map0 = doc.get_map(format!("d{d_idx}_m000"));
        assert_eq!(
            map0.get("touched")
                .unwrap()
                .into_value()
                .unwrap()
                .into_i64()
                .unwrap(),
            0
        );
        let expected_body = expected_base[format!("d{d_idx}_m000")]["body"]
            .as_str()
            .unwrap();
        assert_eq!(
            map0.get("body")
                .unwrap()
                .into_value()
                .unwrap()
                .into_string()
                .unwrap()
                .as_str(),
            expected_body
        );
    }
}

/// Streaming text commits + periodic `updates` and `Snapshot` exports keep
/// real live heap bounded (catches `StrArena` duplication, uncompacted
/// `ChangeStore` retention, or replaced-table leaks).
#[test]
fn streaming_text_commits_with_periodic_exports_keep_real_heap_bounded() {
    let _guard = lock_test();

    const COMMITS: usize = 400;
    const CHUNK_LEN: usize = 2048; // 800 KiB total raw text

    let ((doc, stats), delta) = measure_heap(|| {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let text = doc.get_text("stream");
        let mut last_vv = doc.oplog_vv();
        for i in 0..COMMITS {
            let chunk = format!("{i:04}:{}", "s".repeat(CHUNK_LEN - 5));
            text.insert(text.len_unicode(), &chunk).unwrap();
            doc.commit();
            if i % 20 == 19 {
                let upd = doc.export(ExportMode::updates(&last_vv)).unwrap();
                assert!(!upd.is_empty());
                last_vv = doc.oplog_vv();
            }
            if i % 80 == 79 {
                let snap = doc.export(ExportMode::Snapshot).unwrap();
                assert!(!snap.is_empty());
            }
        }
        assert_eq!(text.len_utf8(), COMMITS * CHUNK_LEN);
        let stats = doc.memory_stats();
        (doc, stats)
    });

    // 800 KiB raw text + history should not multiply into multi-MiB duplicated
    // arenas or retained snapshot buffers.
    assert!(
        stats.arena_bytes < 2 * 1024 * 1024,
        "arena_bytes grew excessively during streaming text exports: {stats:?}"
    );
    assert!(
        delta.live_bytes < 4 * 1024 * 1024,
        "streaming text commits + exports retained excessive heap: live={} peak={} stats={:?}",
        delta.live_bytes,
        delta.peak_bytes,
        stats
    );

    // Sanity check a fresh reopen from final snapshot.
    let final_snap = doc.export(ExportMode::Snapshot).unwrap();
    let reopened = LoroDoc::from_snapshot(&final_snap).unwrap();
    assert_eq!(reopened.get_text("stream").len_utf8(), COMMITS * CHUNK_LEN);
    let _ = LoroMap::new();
}
