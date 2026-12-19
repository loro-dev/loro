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
    let mut chars: Vec<char> = shadow.chars().collect();
    let mut idx = 0usize;
    for item in delta {
        match item {
            TextDelta::Retain { retain, .. } => {
                idx += *retain;
            }
            TextDelta::Insert { insert, .. } => {
                let inserted: Vec<char> = insert.chars().collect();
                chars.splice(idx..idx, inserted.iter().copied());
                idx += inserted.len();
            }
            TextDelta::Delete { delete } => {
                chars.drain(idx..idx + *delete);
            }
        }
    }
    *shadow = chars.into_iter().collect();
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

        // Verify hard MemoryBudget import rejection rolls back cleanly and keeps doc usable.
        let budgeted = server.fork();
        budgeted.set_memory_budget(MemoryBudget {
            max_doc_bytes: Some(1),
            ..Default::default()
        });
        let va = a.oplog_vv();
        a.get_text("text").insert(0, "extra").unwrap();
        a.commit();
        let extra = a.export(ExportMode::updates(&va)).unwrap();
        let _ = budgeted.import(&extra); // may reject under 1-byte hard limit
        budgeted.set_memory_budget(MemoryBudget::default());
        budgeted.import(&extra).unwrap();
        assert_eq!(
            budgeted.get_text("text").to_string(),
            a.get_text("text").to_string()
        );
    }
}
