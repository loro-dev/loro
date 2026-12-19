use loro::{
    event::Diff, Container, ExportMode, LoroDoc, LoroMap, LoroText, MemoryBudget, TextDelta,
    ValueOrContainer,
};
use std::sync::{Arc, Mutex};

fn nested_text(doc: &LoroDoc) -> LoroText {
    let Some(ValueOrContainer::Container(Container::Map(m))) = doc.get_movable_list("body").get(0)
    else {
        panic!("missing map in movable list")
    };
    let Some(ValueOrContainer::Container(Container::Text(t))) = m.get("text") else {
        panic!("missing text in map")
    };
    t
}

fn apply_text_delta(shadow: &mut String, delta: &[TextDelta]) {
    let doc = LoroDoc::new();
    let text = doc.get_text("shadow");
    text.insert(0, shadow).unwrap();
    text.apply_delta(delta).unwrap();
    *shadow = text.to_string();
}

/// Regression test for #1437:
/// - `fork()` followed by concurrent `import()` (`lag=1` and `lag=0`) on nested text
/// - `detach()` + 100 changes + `attach()` on a fresh snapshot
/// - verifies convergence, history checkout, and event delta accuracy.
#[test]
fn issue_1437_fork_and_detach_attach_concurrent_text_convergence_and_events() {
    for lag in [0usize, 1] {
        let root = LoroDoc::new();
        root.set_peer_id(1).unwrap();
        let m = root
            .get_movable_list("body")
            .insert_container(0, LoroMap::new())
            .unwrap();
        m.insert_container("text", LoroText::new()).unwrap();
        root.commit();
        let snap = root.export(ExportMode::Snapshot).unwrap();

        let peers: Vec<LoroDoc> = [11u64, 12]
            .iter()
            .map(|&p| {
                let d = LoroDoc::from_snapshot(&snap).unwrap();
                d.set_peer_id(p).unwrap();
                d
            })
            .collect();
        let server = LoroDoc::from_snapshot(&snap).unwrap();
        let server_shadow = Arc::new(Mutex::new(String::new()));
        let shadow_clone = Arc::clone(&server_shadow);
        let _sub = server.subscribe_root(Arc::new(move |event| {
            let mut s = shadow_clone.lock().unwrap();
            for e in event.events {
                if let Diff::Text(delta) = e.diff {
                    apply_text_delta(&mut s, &delta);
                }
            }
        }));

        let mut inbox: [Vec<Vec<u8>>; 2] = [vec![], vec![]];
        let mut all_updates = Vec::new();
        let mut mid_frontiers = None;
        let mut mid_text = None;

        for round in 0..80 {
            let edit = |doc: &LoroDoc, tag: char, n: usize| -> Vec<u8> {
                let before = doc.oplog_vv();
                let t = nested_text(doc);
                let s = t.to_string();
                let mark = format!("#{tag}-");
                if s.matches(&mark).count() > 20 {
                    let pos = s.find(&mark).unwrap();
                    let end = pos + s[pos..].find(';').unwrap() + 1;
                    t.delete(pos, end - pos).unwrap();
                }
                t.insert(t.len_unicode(), &format!("#{tag}-{n};")).unwrap();
                doc.commit();
                doc.export(ExportMode::updates(&before)).unwrap()
            };

            let ua = edit(&peers[0], 'a', round);
            let ub = edit(&peers[1], 'b', round);
            for u in [&ua, &ub] {
                let fork = server.fork();
                fork.import(u).unwrap();
                server.import(u).unwrap();
                assert_eq!(
                    nested_text(&fork).to_string(),
                    nested_text(&server).to_string()
                );
                assert_eq!(
                    *server_shadow.lock().unwrap(),
                    nested_text(&server).to_string()
                );
            }
            all_updates.push(ua.clone());
            all_updates.push(ub.clone());
            inbox[0].push(ub);
            inbox[1].push(ua);
            for i in 0..2 {
                while inbox[i].len() > lag {
                    let u = inbox[i].remove(0);
                    peers[i].import(&u).unwrap();
                }
            }
            if round == 40 {
                mid_frontiers = Some(server.oplog_frontiers());
                mid_text = Some(nested_text(&server).to_string());
            }
        }

        // Drain remaining in-flight updates on both peers.
        for i in 0..2 {
            for u in inbox[i].drain(..) {
                peers[i].import(&u).unwrap();
            }
        }

        // Verify full convergence against batch import and detach/attach replay on a fresh snapshot.
        let batch_doc = LoroDoc::from_snapshot(&snap).unwrap();
        batch_doc.import_batch(&all_updates).unwrap();

        let detach_doc = LoroDoc::from_snapshot(&snap).unwrap();
        detach_doc.detach();
        for u in &all_updates {
            detach_doc.import(u).unwrap();
        }
        detach_doc.try_attach().unwrap();

        let expected = nested_text(&batch_doc).to_string();
        assert_eq!(nested_text(&server).to_string(), expected);
        assert_eq!(nested_text(&peers[0]).to_string(), expected);
        assert_eq!(nested_text(&peers[1]).to_string(), expected);
        assert_eq!(nested_text(&detach_doc).to_string(), expected);
        assert_eq!(*server_shadow.lock().unwrap(), expected);

        // Verify checkout to an intermediate frontier matches historical text.
        let mid_f = mid_frontiers.unwrap();
        let checkout_doc = server.fork();
        checkout_doc.checkout(&mid_f).unwrap();
        assert_eq!(nested_text(&checkout_doc).to_string(), mid_text.unwrap());
        checkout_doc.try_attach().unwrap();
        assert_eq!(nested_text(&checkout_doc).to_string(), expected);
    }
}

/// Regression test for #1430:
/// - Continuous interleaved edits (never in sync) vs periodic sync on root text
/// - Both peers and a 3rd-party server copy
/// - Marks/styles, deletes, emoji, 3rd peer late-arriving op below base_vv,
///   mixed concurrent containers, and hard MemoryBudget import rollback.
#[test]
fn issue_1430_continuous_interleaved_text_convergence_events_history_and_edge_cases() {
    for sync_every in [0usize, 15] {
        let a = LoroDoc::new();
        let b = LoroDoc::new();
        let c = LoroDoc::new();
        a.set_peer_id(1).unwrap();
        b.set_peer_id(2).unwrap();
        c.set_peer_id(3).unwrap();
        a.get_text("text")
            .insert(0, "hello 🌍 world! initial text for concurrent edits")
            .unwrap();
        a.commit();
        let snap = a.export(ExportMode::Snapshot).unwrap();
        b.import(&snap).unwrap();
        c.import(&snap).unwrap();
        let server = LoroDoc::from_snapshot(&snap).unwrap();

        let a_shadow = Arc::new(Mutex::new(a.get_text("text").to_string()));
        let a_shadow_c = Arc::clone(&a_shadow);
        let _sub_a = a.subscribe_root(Arc::new(move |event| {
            let mut s = a_shadow_c.lock().unwrap();
            for e in event.events {
                if let Diff::Text(delta) = e.diff {
                    apply_text_delta(&mut s, &delta);
                }
            }
        }));

        let srv_shadow = Arc::new(Mutex::new(server.get_text("text").to_string()));
        let srv_shadow_c = Arc::clone(&srv_shadow);
        let _sub_srv = server.subscribe_root(Arc::new(move |event| {
            let mut s = srv_shadow_c.lock().unwrap();
            for e in event.events {
                if let Diff::Text(delta) = e.diff {
                    apply_text_delta(&mut s, &delta);
                }
            }
        }));

        // Peer C makes an offline edit based on genesis snapshot (arrives late!).
        let vc0 = c.oplog_vv();
        c.get_text("text").insert(0, "[C-late]").unwrap();
        c.commit();
        let uc_late = c.export(ExportMode::updates(&vc0)).unwrap();

        let ta = a.get_text("text");
        let tb = b.get_text("text");
        let mut to_a: Option<Vec<u8>> = None;
        let mut to_b: Option<Vec<u8>> = None;
        let mut all_updates = Vec::new();
        let mut mid_frontiers = None;
        let mut mid_text = None;

        for k in 0..80 {
            let va = a.oplog_vv();
            ta.insert(5, if k % 5 == 0 { "🚀" } else { "a" }).unwrap();
            if k % 7 == 0 && ta.len_unicode() > 20 {
                ta.delete(12, 2).unwrap();
            }
            if k % 11 == 0 && ta.len_unicode() > 10 {
                ta.mark(2..8, "bold", true).unwrap();
            }
            if k % 13 == 0 {
                // Mix in a concurrent map edit on another container.
                a.get_map("meta").insert("ka", k as i64).unwrap();
            }
            a.commit();
            let ua = a.export(ExportMode::updates(&va)).unwrap();

            let vb = b.oplog_vv();
            tb.insert(tb.len_unicode().saturating_sub(5), "b").unwrap();
            if k % 9 == 0 && tb.len_unicode() > 20 {
                tb.delete(tb.len_unicode() - 10, 2).unwrap();
            }
            if k % 13 == 0 {
                b.get_map("meta").insert("kb", k as i64).unwrap();
            }
            b.commit();
            let ub = b.export(ExportMode::updates(&vb)).unwrap();

            all_updates.push(ua.clone());
            all_updates.push(ub.clone());

            server.import(&ua).unwrap();
            server.import(&ub).unwrap();
            assert_eq!(
                *srv_shadow.lock().unwrap(),
                server.get_text("text").to_string()
            );

            if let Some(u) = to_a.replace(ub) {
                a.import(&u).unwrap();
                assert_eq!(*a_shadow.lock().unwrap(), ta.to_string());
            }
            if let Some(u) = to_b.replace(ua) {
                b.import(&u).unwrap();
            }
            if sync_every > 0 && k % sync_every == sync_every - 1 {
                if let Some(u) = to_a.take() {
                    a.import(&u).unwrap();
                }
                if let Some(u) = to_b.take() {
                    b.import(&u).unwrap();
                }
            }
            if k == 45 {
                // Inject C's late-arriving op whose causal parents are below any cached base_vv.
                a.import(&uc_late).unwrap();
                b.import(&uc_late).unwrap();
                server.import(&uc_late).unwrap();
                all_updates.push(uc_late.clone());
                assert_eq!(*a_shadow.lock().unwrap(), ta.to_string());
                assert_eq!(
                    *srv_shadow.lock().unwrap(),
                    server.get_text("text").to_string()
                );
            }
            if k == 60 {
                mid_frontiers = Some(server.oplog_frontiers());
                mid_text = Some(server.get_text("text").to_string());
            }
        }

        if let Some(u) = to_a.take() {
            a.import(&u).unwrap();
        }
        if let Some(u) = to_b.take() {
            b.import(&u).unwrap();
        }

        let oracle = LoroDoc::from_snapshot(&snap).unwrap();
        oracle.import_batch(&all_updates).unwrap();

        let expected_delta = oracle.get_text("text").to_delta();
        let expected_str = oracle.get_text("text").to_string();
        assert_eq!(ta.to_string(), expected_str);
        assert_eq!(tb.to_string(), expected_str);
        assert_eq!(server.get_text("text").to_string(), expected_str);
        assert_eq!(ta.to_delta(), expected_delta);
        assert_eq!(tb.to_delta(), expected_delta);
        assert_eq!(server.get_text("text").to_delta(), expected_delta);
        assert_eq!(*a_shadow.lock().unwrap(), expected_str);
        assert_eq!(*srv_shadow.lock().unwrap(), expected_str);
        assert_eq!(a.get_deep_value(), oracle.get_deep_value());
        assert_eq!(b.get_deep_value(), oracle.get_deep_value());
        assert_eq!(server.get_deep_value(), oracle.get_deep_value());

        // Verify history checkout matches recorded mid-stream state.
        let mid_f = mid_frontiers.unwrap();
        server.checkout(&mid_f).unwrap();
        assert_eq!(server.get_text("text").to_string(), mid_text.unwrap());
        server.try_attach().unwrap();
        assert_eq!(server.get_text("text").to_string(), expected_str);

        // Verify hard MemoryBudget import rejection on a warm doc with active
        // ConcurrentImportCache actually rejects, rolls back state/vv and clears
        // the cache, and allows retry to succeed and converge.
        let warm_a = LoroDoc::new();
        let warm_b = LoroDoc::new();
        warm_a.set_peer_id(101).unwrap();
        warm_b.set_peer_id(102).unwrap();
        warm_a.get_text("text").insert(0, "seed").unwrap();
        warm_a.commit();
        warm_b
            .import(&warm_a.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        let mut inflight_a: Option<Vec<u8>> = None;
        let mut inflight_b: Option<Vec<u8>> = None;
        for _ in 0..6 {
            let va = warm_a.oplog_vv();
            warm_a.get_text("text").insert(1, "a").unwrap();
            warm_a.commit();
            let ua = warm_a.export(ExportMode::updates(&va)).unwrap();
            let vb = warm_b.oplog_vv();
            warm_b.get_text("text").insert(1, "b").unwrap();
            warm_b.commit();
            let ub = warm_b.export(ExportMode::updates(&vb)).unwrap();
            if let Some(u) = inflight_a.replace(ub) {
                warm_a.import(&u).unwrap();
            }
            if let Some(u) = inflight_b.replace(ua) {
                warm_b.import(&u).unwrap();
            }
        }
        let cache_bytes_before = warm_a.memory_stats().diff_calc_bytes;
        assert!(cache_bytes_before > 512);
        let vv_before = warm_a.oplog_vv();
        let delta_before = warm_a.get_text("text").to_delta();
        let reject_update = inflight_a.take().unwrap();
        warm_a.set_memory_budget(MemoryBudget {
            max_doc_bytes: Some(1),
            ..Default::default()
        });
        assert!(warm_a.import(&reject_update).is_err());
        assert_eq!(warm_a.oplog_vv(), vv_before);
        assert_eq!(warm_a.get_text("text").to_delta(), delta_before);
        assert!(
            warm_a.memory_stats().diff_calc_bytes < cache_bytes_before,
            "hard-budget rollback must clear concurrent_import_cache"
        );
        warm_a.set_memory_budget(MemoryBudget::default());
        warm_a.import(&reject_update).unwrap();
        let retry_oracle = LoroDoc::new();
        retry_oracle
            .import(&warm_a.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(
            warm_a.get_text("text").to_delta(),
            retry_oracle.get_text("text").to_delta()
        );
    }
}

/// Regression for periodic full-sync memory retention:
/// When two peers fully sync between rounds and then each edit concurrently,
/// `ConcurrentImportCache` must detect the sync point at `covered_vv` and reset
/// its base instead of accumulating unbounded tracker history.
#[test]
fn periodic_full_sync_resets_concurrent_import_cache_memory() {
    let a = LoroDoc::new();
    let b = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let replace_all = |doc: &LoroDoc, k: usize| -> Vec<u8> {
        let vv = doc.oplog_vv();
        let t = doc.get_text("t0");
        if t.len_unicode() > 0 {
            t.delete(0, t.len_unicode()).unwrap();
        }
        t.insert(0, &format!("{:04}{k:04}", doc.peer_id()).repeat(4))
            .unwrap();
        doc.commit();
        doc.export(ExportMode::updates(&vv)).unwrap()
    };
    let init = replace_all(&a, 0);
    b.import(&init).unwrap();

    for k in 1..=256 {
        let ua = replace_all(&a, k);
        let ub = replace_all(&b, k);
        a.import(&ub).unwrap();
        b.import(&ua).unwrap();
        assert_eq!(a.oplog_vv(), b.oplog_vv());
        assert_eq!(a.get_deep_value(), b.get_deep_value());
    }
    let cache_bytes = a.memory_stats().diff_calc_bytes;
    assert!(
        cache_bytes < 32_768,
        "periodic sync must not accumulate unbounded diff_calc_bytes, got {cache_bytes}"
    );
}

/// Regression for Stage 1 soft-watermark reclamation:
/// `ConcurrentImportCache` must be dropped as a whole when soft-watermark
/// reclamation runs (`keep_hot > 0`), without requiring manual `reclaim_memory()`.
#[test]
fn soft_watermark_reclaims_concurrent_import_cache() {
    let a = LoroDoc::new();
    let b = LoroDoc::new();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    let edit_many = |doc: &LoroDoc, n: usize, size: usize, k: usize| -> Vec<u8> {
        let vv = doc.oplog_vv();
        for i in 0..n {
            let t = doc.get_text(format!("t{i}"));
            if t.len_unicode() > 0 {
                t.delete(0, t.len_unicode()).unwrap();
            }
            t.insert(0, &format!("{:04}{k:04}", doc.peer_id()).repeat(size))
                .unwrap();
        }
        doc.commit();
        doc.export(ExportMode::updates(&vv)).unwrap()
    };
    let init = edit_many(&a, 1, 1, 0);
    b.import(&init).unwrap();
    for k in 1..=4 {
        let ua = edit_many(&a, 64, 128, k);
        let ub = edit_many(&b, 64, 128, k);
        a.import(&ub).unwrap();
        b.import(&ua).unwrap();
    }
    let pre = a.memory_stats().diff_calc_bytes;
    assert!(
        pre > 64_000,
        "expected populated concurrent cache, got {pre}"
    );

    a.set_memory_budget(MemoryBudget::default().with_watermarks(100_000, 50_000));
    a.get_map("m").insert("a", 1).unwrap();
    a.commit();
    let after_soft = a.memory_stats().diff_calc_bytes;
    assert!(
        after_soft < 1_024,
        "Stage 1 soft-watermark reclamation must clear concurrent_import_cache, pre={pre} after_soft={after_soft}"
    );
}
