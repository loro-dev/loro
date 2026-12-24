use crate::common::peer;
use loro::{
    event::{Diff, ListDiffItem},
    CommitOptions, ContainerID, ContainerTrait, EventTriggerKind, ExportMode, Index, LoroDoc,
    LoroList, LoroMovableList, LoroText, LoroTree, Subscription, Timestamp, ID,
};
use pretty_assertions::assert_eq;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CapturedDiffKind {
    Map,
    Text,
    Tree,
    List { has_move: bool },
    Counter,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedContainerDiff {
    target: ContainerID,
    path: Vec<(ContainerID, Index)>,
    kind: CapturedDiffKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedEvent {
    triggered_by: EventTriggerKind,
    origin: String,
    current_target: Option<ContainerID>,
    diffs: Vec<CapturedContainerDiff>,
}

fn capture_event(event: loro::event::DiffEvent<'_>) -> CapturedEvent {
    CapturedEvent {
        triggered_by: event.triggered_by,
        origin: event.origin.to_owned(),
        current_target: event.current_target,
        diffs: event
            .events
            .into_iter()
            .map(|diff| CapturedContainerDiff {
                target: diff.target.clone(),
                path: diff.path.to_vec(),
                kind: match diff.diff {
                    Diff::Map(_) => CapturedDiffKind::Map,
                    Diff::Text(_) => CapturedDiffKind::Text,
                    Diff::Tree(_) => CapturedDiffKind::Tree,
                    Diff::Counter(_) => CapturedDiffKind::Counter,
                    Diff::List(items) => CapturedDiffKind::List {
                        has_move: items
                            .iter()
                            .any(|item| matches!(item, ListDiffItem::Insert { is_move: true, .. })),
                    },
                    Diff::Unknown => CapturedDiffKind::Unknown,
                },
            })
            .collect(),
    }
}

fn assert_diff(event: &CapturedEvent, target: &ContainerID, kind: CapturedDiffKind) {
    let diff = event
        .diffs
        .iter()
        .find(|diff| &diff.target == target)
        .unwrap_or_else(|| panic!("missing diff for target {target:?}: {event:?}"));
    assert_eq!(diff.kind, kind);
}

fn assert_path_contains(
    event: &CapturedEvent,
    target: &ContainerID,
    segment: (ContainerID, Index),
) {
    let diff = event
        .diffs
        .iter()
        .find(|diff| &diff.target == target)
        .unwrap_or_else(|| panic!("missing diff for target {target:?}: {event:?}"));
    assert!(
        diff.path.iter().any(|item| item == &segment),
        "missing path segment {segment:?} in {diff:?}"
    );
}

fn record_root_origins(doc: &LoroDoc) -> (Subscription, Arc<Mutex<Vec<String>>>) {
    let origins = Arc::new(Mutex::new(Vec::new()));
    let origins_clone = Arc::clone(&origins);
    let sub = doc.subscribe_root(Arc::new(move |event| {
        origins_clone.lock().unwrap().push(event.origin.to_owned());
    }));
    (sub, origins)
}

fn record_trigger_kinds(doc: &LoroDoc) -> (Subscription, Arc<Mutex<Vec<EventTriggerKind>>>) {
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let kinds_clone = Arc::clone(&kinds);
    let sub = doc.subscribe_root(Arc::new(move |event| {
        kinds_clone.lock().unwrap().push(event.triggered_by);
    }));
    (sub, kinds)
}

#[test]
fn root_and_container_subscriptions_expose_current_target_and_diff_shapes() -> loro::LoroResult<()>
{
    let doc = peer(7);

    let root = doc.get_map("root");
    let root_id = root.id();

    let text = root.insert_container("text", LoroText::new())?;
    let list = root.insert_container("list", LoroList::new())?;
    let movable_list = root.insert_container("mov", LoroMovableList::new())?;
    let tree = root.insert_container("tree", LoroTree::new())?;
    doc.commit();

    let root_events = Arc::new(Mutex::new(Vec::new()));
    let root_events_clone = Arc::clone(&root_events);
    let _root_sub = doc.subscribe_root(Arc::new(move |event| {
        root_events_clone.lock().unwrap().push(capture_event(event));
    }));
    let container_events = Arc::new(Mutex::new(Vec::new()));
    let container_events_clone = Arc::clone(&container_events);
    let _container_sub = doc.subscribe(
        &root_id,
        Arc::new(move |event| {
            container_events_clone
                .lock()
                .unwrap()
                .push(capture_event(event));
        }),
    );

    text.insert(0, "Hi")?;
    list.push(1)?;
    list.push(2)?;
    movable_list.push(10)?;
    movable_list.push(20)?;
    movable_list.mov(0, 1)?;
    let root_node = tree.create(None)?;
    let child_node = tree.create(root_node)?;
    tree.mov(child_node, None)?;
    root.insert("plain", 7)?;
    doc.commit();

    let root_event = root_events.lock().unwrap().first().cloned().unwrap();
    assert_eq!(root_event.triggered_by, EventTriggerKind::Local);
    assert_eq!(root_event.origin, "");
    assert_eq!(root_event.current_target, None);
    for (id, kind, key) in [
        (&root_id, CapturedDiffKind::Map, "root"),
        (&text.id(), CapturedDiffKind::Text, "text"),
        (
            &list.id(),
            CapturedDiffKind::List { has_move: false },
            "list",
        ),
        (
            &movable_list.id(),
            CapturedDiffKind::List { has_move: true },
            "mov",
        ),
        (&tree.id(), CapturedDiffKind::Tree, "tree"),
    ] {
        assert_diff(&root_event, id, kind);
        assert_path_contains(&root_event, id, (id.clone(), Index::Key(key.into())));
    }

    let container_event = container_events.lock().unwrap().first().cloned().unwrap();
    assert_eq!(container_event.triggered_by, EventTriggerKind::Local);
    assert_eq!(container_event.origin, "");
    assert_eq!(container_event.current_target, Some(root_id.clone()));
    assert_diff(&container_event, &root_id, CapturedDiffKind::Map);
    assert_path_contains(
        &container_event,
        &root_id.clone(),
        (root_id, Index::Key("root".into())),
    );

    Ok(())
}

#[test]
fn root_subscription_reports_import_and_checkout_trigger_kinds() -> loro::LoroResult<()> {
    let doc = peer(11);
    let (_sub, kinds) = record_trigger_kinds(&doc);

    doc.get_text("text").insert(0, "a")?;
    doc.commit();
    let f1 = doc.state_frontiers();

    doc.get_text("text").insert(1, "b")?;
    doc.commit();
    doc.checkout(&f1)?;

    assert_eq!(
        kinds.lock().unwrap().as_slice(),
        &[
            EventTriggerKind::Local,
            EventTriggerKind::Local,
            EventTriggerKind::Checkout
        ]
    );

    let imported = LoroDoc::new();
    let (_import_sub, import_kinds) = record_trigger_kinds(&imported);
    imported.import(&doc.export(ExportMode::Snapshot)?)?;

    assert_eq!(
        import_kinds.lock().unwrap().as_slice(),
        &[EventTriggerKind::Import]
    );

    Ok(())
}

#[test]
fn pre_commit_can_rewrite_commit_metadata() -> loro::LoroResult<()> {
    let doc = peer(13);

    let pre_commit_payloads = Arc::new(Mutex::new(Vec::<(String, String, Timestamp)>::new()));
    let pre_commit_payloads_clone = Arc::clone(&pre_commit_payloads);
    let _pre_commit = doc.subscribe_pre_commit(Box::new(move |payload| {
        pre_commit_payloads_clone.lock().unwrap().push((
            payload.origin.clone(),
            payload.change_meta.message().to_owned(),
            payload.change_meta.timestamp(),
        ));
        payload.modifier.set_message("hooked").set_timestamp(4242);
        true
    }));

    let (_root, root_origins) = record_root_origins(&doc);

    doc.set_next_commit_options(
        CommitOptions::new()
            .origin("ui")
            .commit_msg("from options")
            .timestamp(7),
    );
    doc.get_text("text").insert(0, "x")?;
    doc.commit();

    let first_change = doc.get_change(ID::new(13, 0)).unwrap();
    assert_eq!(first_change.message(), "hooked");
    assert_eq!(first_change.timestamp(), 4242);
    assert_eq!(
        pre_commit_payloads.lock().unwrap().as_slice(),
        &[("ui".to_string(), "from options".to_string(), 7)]
    );
    assert_eq!(root_origins.lock().unwrap().as_slice(), &["ui".to_string()]);

    Ok(())
}

#[test]
fn empty_commits_do_not_carry_explicit_options_but_barriers_preserve_message_and_timestamp(
) -> loro::LoroResult<()> {
    let doc = peer(17);
    let (_root, root_origins) = record_root_origins(&doc);

    doc.commit_with(
        CommitOptions::new()
            .origin("discard")
            .commit_msg("discard")
            .timestamp(11),
    );
    doc.get_text("text").insert(0, "a")?;
    doc.commit();

    let first_change = doc.get_change(ID::new(17, 0)).unwrap();
    assert_eq!(first_change.message(), "");
    assert_eq!(root_origins.lock().unwrap().as_slice(), &["".to_string()]);

    doc.set_next_commit_options(CommitOptions::new().commit_msg("carry").timestamp(99));
    let _ = doc.export(ExportMode::all_updates())?;
    doc.get_text("text").insert(1, "b")?;
    doc.commit();

    let second_change = doc.get_change(ID::new(17, 1)).unwrap();
    assert_eq!(second_change.message(), "carry");
    assert_eq!(second_change.timestamp(), 99);
    assert_eq!(
        root_origins.lock().unwrap().as_slice(),
        &["".to_string(), "".to_string()]
    );

    doc.set_record_timestamp(true);
    doc.get_text("text").insert(2, "c")?;
    doc.commit();

    let third_change = doc.get_change(ID::new(17, 2)).unwrap();
    assert!(third_change.timestamp() > 100_000);

    Ok(())
}

#[test]
fn local_update_peer_id_and_first_commit_subscriptions_follow_their_contracts(
) -> loro::LoroResult<()> {
    let doc = peer(21);

    let local_update_count = Arc::new(AtomicUsize::new(0));
    let local_update_count_clone = Arc::clone(&local_update_count);
    let local_updates = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let local_updates_clone = Arc::clone(&local_updates);
    let _local_update = doc.subscribe_local_update(Box::new(move |bytes| {
        local_update_count_clone.fetch_add(1, Ordering::SeqCst);
        local_updates_clone.lock().unwrap().push(bytes.clone());
        false
    }));

    let peer_changes = Arc::new(Mutex::new(Vec::<ID>::new()));
    let peer_changes_clone = Arc::clone(&peer_changes);
    let _peer_id = doc.subscribe_peer_id_change(Box::new(move |id| {
        peer_changes_clone.lock().unwrap().push(*id);
        false
    }));

    let first_commit_peers = Arc::new(Mutex::new(Vec::<u64>::new()));
    let first_commit_peers_clone = Arc::clone(&first_commit_peers);
    let _first_commit = doc.subscribe_first_commit_from_peer(Box::new(move |payload| {
        first_commit_peers_clone.lock().unwrap().push(payload.peer);
        true
    }));

    doc.get_text("text").insert(0, "hello")?;
    doc.commit();
    assert_eq!(local_update_count.load(Ordering::SeqCst), 1);
    assert_eq!(first_commit_peers.lock().unwrap().as_slice(), &[21]);

    let receiver = LoroDoc::new();
    receiver.import(&local_updates.lock().unwrap()[0])?;
    assert_eq!(receiver.get_text("text").to_string(), "hello");

    doc.set_peer_id(22)?;
    assert_eq!(peer_changes.lock().unwrap().as_slice(), &[ID::new(22, 0)]);

    doc.get_text("text").insert(5, " world")?;
    doc.commit();
    assert_eq!(local_update_count.load(Ordering::SeqCst), 1);
    assert_eq!(first_commit_peers.lock().unwrap().as_slice(), &[21, 22]);

    doc.set_peer_id(23)?;
    assert_eq!(peer_changes.lock().unwrap().as_slice(), &[ID::new(22, 0)]);

    Ok(())
}

#[test]
fn subscriptions_auto_unsubscribe_and_drop_follow_contract() -> loro::LoroResult<()> {
    let doc = peer(29);
    let text = doc.get_text("text");

    let one_shot_roots = Arc::new(AtomicUsize::new(0));
    let one_shot_roots_clone = Arc::clone(&one_shot_roots);
    let _root = doc.subscribe_root(Arc::new(move |_| {
        one_shot_roots_clone.fetch_add(1, Ordering::SeqCst);
    }));
    let one_shot_pre_commit = Arc::new(AtomicUsize::new(0));
    let one_shot_pre_commit_clone = Arc::clone(&one_shot_pre_commit);
    let _pre_commit = doc.subscribe_pre_commit(Box::new(move |_| {
        one_shot_pre_commit_clone.fetch_add(1, Ordering::SeqCst);
        false
    }));

    text.insert(0, "a")?;
    doc.commit();
    text.insert(1, "b")?;
    doc.commit();
    assert_eq!(one_shot_roots.load(Ordering::SeqCst), 2);
    assert_eq!(one_shot_pre_commit.load(Ordering::SeqCst), 1);

    let container_events = Arc::new(AtomicUsize::new(0));
    let container_events_clone = Arc::clone(&container_events);
    let sub = doc.subscribe(
        &text.id(),
        Arc::new(move |_| {
            container_events_clone.fetch_add(1, Ordering::SeqCst);
        }),
    );
    text.insert(2, "c")?;
    doc.commit();
    assert_eq!(container_events.load(Ordering::SeqCst), 1);

    drop(sub);
    text.insert(3, "d")?;
    doc.commit();
    assert_eq!(container_events.load(Ordering::SeqCst), 1);

    Ok(())
}

#[test]
fn subscription_callbacks_can_queue_recursive_document_changes() -> loro::LoroResult<()> {
    let doc = peer(30);
    let text = doc.get_text("text");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let doc_clone = doc.clone();
    let text_clone = text.clone();
    let _sub = doc.subscribe_root(Arc::new(move |_| {
        let call_index = calls_clone.fetch_add(1, Ordering::SeqCst);
        if call_index < 2 {
            let len = text_clone.len_unicode();
            text_clone.insert(len, "x").unwrap();
            doc_clone.commit();
        }
    }));

    text.insert(0, "x")?;
    doc.commit();

    assert_eq!(text.to_string(), "xxx");
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    Ok(())
}

fn record_receipt(doc: &LoroDoc, key: &str) {
    doc.get_map("sync").insert(key, true).unwrap();
    doc.set_next_commit_origin(key);
    doc.commit();
}

/// A text subscription commits a receipt for an import. The import and the
/// first receipt were queued together by the root callback. Both must reach
/// the undo manager before the text subscription's second receipt.
#[test]
fn queued_receipts_keep_their_undo_boundaries() -> loro::LoroResult<()> {
    for (excluded, paused) in [
        (&[][..], false),
        (&["first"], false),
        (&["second"], false),
        (&["first", "second"], false),
        (&[], true),
    ] {
        let (doc, peer2) = (peer(1), peer(2));
        let text = doc.get_text("text");
        text.insert(0, "ab")?;
        doc.commit();
        let mut undo = loro::UndoManager::new(&doc);
        undo.set_merge_interval(0);
        text.insert(1, "X")?;
        doc.commit();
        crate::common::send(&doc, &peer2);
        peer2.get_text("text").insert(0, "P")?;
        let update = peer2.export(ExportMode::updates(&doc.oplog_vv()))?;

        for key in excluded {
            undo.add_exclude_origin_prefix(key);
        }
        if paused {
            undo.pause();
        }
        let root = doc.clone();
        let fetch = doc.subscribe_root(Arc::new(move |event| {
            if event.origin == "fetch" {
                root.import(&update).unwrap();
                record_receipt(&root, "first");
            }
        }));
        let recipient = doc.clone();
        let receipt = doc.subscribe(
            &text.id(),
            Arc::new(move |event| {
                if event.triggered_by == EventTriggerKind::Import {
                    record_receipt(&recipient, "second");
                }
            }),
        );
        record_receipt(&doc, "fetch");
        drop((fetch, receipt));
        if paused {
            undo.resume();
        }
        let map = doc.get_map("sync");
        let keys: Vec<_> = ["fetch", "first", "second"]
            .into_iter()
            .filter(|key| !paused && !excluded.contains(key))
            .collect();
        assert_eq!(text.to_string(), "PaXb");
        assert_eq!(map.len(), 3);
        for key in keys.iter().rev() {
            assert!(undo.undo()?);
            assert!(map.get(key).is_none());
        }
        assert_eq!(map.len(), 3 - keys.len());
        assert!(undo.undo()?);
        assert_eq!(text.to_string(), "Pab");
        assert!(!undo.can_undo());
        assert!(undo.redo()?);
        assert_eq!(text.to_string(), "PaXb");
        for key in keys {
            assert!(undo.redo()?);
            assert!(map.get(key).is_some());
        }
        assert!(!undo.can_redo());
        assert_eq!(map.len(), 3);
    }
    Ok(())
}

/// The receipt is committed while the import notification is still being
/// delivered. Its history must be available before the callback returns.
#[test]
fn undo_inside_an_import_callback_uses_the_receipt_just_committed() -> loro::LoroResult<()> {
    for mode in ["undo", "pause", "exclude", "group"] {
        let (doc, other) = (peer(1), peer(2));
        other.get_text("text").insert(0, "R")?;
        let update = other.export(ExportMode::all_updates())?;
        let root = doc.clone();
        let fetch = doc.subscribe_root(Arc::new(move |event| {
            if event.origin == "fetch" {
                root.import(&update).unwrap();
            }
        }));

        let mut undo = loro::UndoManager::new(&doc);
        undo.set_merge_interval(0);
        if mode == "exclude" {
            undo.add_exclude_origin_prefix("receipt");
        }
        let undo = Arc::new(Mutex::new(undo));
        let manager = undo.clone();
        let recipient = doc.clone();
        let receipt = doc.subscribe(
            &doc.get_text("text").id(),
            Arc::new(move |event| {
                assert_eq!(event.triggered_by, EventTriggerKind::Import);
                let mut undo = manager.lock().unwrap();
                match mode {
                    "pause" => undo.pause(),
                    "group" => undo.group_start().unwrap(),
                    _ => {}
                }
                record_receipt(&recipient, "receipt");
                if mode == "pause" {
                    undo.resume();
                } else if mode == "group" {
                    record_receipt(&recipient, "receipt2");
                    undo.group_end();
                }

                let sync = recipient.get_map("sync");
                let skip = matches!(mode, "pause" | "exclude");
                assert!(undo.undo().unwrap(), "{mode}");
                assert_eq!(sync.get("fetch").is_none(), skip);
                assert_eq!(sync.get("receipt").is_some(), skip);
                assert!(sync.get("receipt2").is_none());
                assert!(undo.redo().unwrap(), "{mode}");
                assert!(sync.get("fetch").is_some());
                assert!(sync.get("receipt").is_some());
                assert_eq!(sync.get("receipt2").is_some(), mode == "group");
            }),
        );

        record_receipt(&doc, "fetch");
        drop((fetch, receipt));
        let mut undo = undo.lock().unwrap();
        if matches!(mode, "undo" | "group") {
            assert!(undo.undo()?);
        }
        assert!(undo.undo()?);
        assert!(!undo.can_undo());
        assert!(doc.get_map("sync").get("fetch").is_none());
        assert_eq!(doc.get_text("text").to_string(), "R");
    }
    Ok(())
}

#[test]
fn recording_a_commit_precedes_even_earlier_public_subscriptions() -> loro::LoroResult<()> {
    let doc = peer(1);
    let text = doc.get_text("text");
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let _root = doc.subscribe_root(Arc::new(move |_| seen.lock().unwrap().push("root")));
    let seen = log.clone();
    let _container = doc.subscribe(
        &text.id(),
        Arc::new(move |_| seen.lock().unwrap().push("text")),
    );

    let mut undo = loro::UndoManager::new(&doc);
    let seen = log.clone();
    undo.set_on_push(Some(Box::new(move |_, _, event| {
        assert!(event.is_some());
        seen.lock().unwrap().push("push");
        loro::UndoItemMeta::new()
    })));
    text.insert(0, "a")?;
    doc.commit();
    assert_eq!(log.lock().unwrap().as_slice(), ["push", "text", "root"]);
    Ok(())
}

#[test]
fn commits_from_pop_and_opposite_push_follow_the_undo() -> loro::LoroResult<()> {
    for (nested, excluded) in [(true, false), (true, true), (false, false)] {
        let doc = peer(1);
        let map = doc.get_map("sync");
        let mut undo = loro::UndoManager::new(&doc);
        undo.set_merge_interval(0);
        if excluded {
            undo.add_exclude_origin_prefix("hook");
        }
        let pop = doc.clone();
        undo.set_on_pop(Some(Box::new(move |_, _, _| {
            record_receipt(&pop, "hook-pop");
        })));
        let push = doc.clone();
        undo.set_on_push(Some(Box::new(move |kind, _, _| {
            if kind == loro::UndoOrRedo::Redo {
                record_receipt(&push, "hook-push");
            }
            loro::UndoItemMeta::new()
        })));
        record_receipt(&doc, "before");

        let undo = Arc::new(Mutex::new(undo));
        let manager = undo.clone();
        let (_log, events) = record_root_origins(&doc);
        let trigger = doc.subscribe_root(Arc::new(move |event| {
            if nested && event.origin == "start" {
                assert!(manager.lock().unwrap().undo().unwrap());
            }
        }));
        record_receipt(&doc, "start");
        drop(trigger);
        let mut undo = undo.lock().unwrap();
        if !nested {
            assert!(undo.undo()?);
        }
        undo.set_on_pop(None);
        undo.set_on_push(None);
        assert_eq!(
            events.lock().unwrap().as_slice(),
            ["start", "undo", "hook-pop", "hook-push"]
        );
        assert!(map.get("start").is_none());
        assert!(map.get("hook-pop").is_some());
        assert!(map.get("hook-push").is_some());

        if excluded {
            assert_eq!((undo.undo_count(), undo.redo_count()), (1, 1));
            assert!(undo.redo()?);
            assert!(map.get("start").is_some());
            assert_eq!(map.len(), 4);
        } else {
            assert_eq!((undo.undo_count(), undo.redo_count()), (3, 0));
            for key in ["hook-push", "hook-pop", "before"] {
                assert!(undo.undo()?);
                assert!(map.get(key).is_none());
            }
            assert!(!undo.undo()?);
            for key in ["before", "hook-pop", "hook-push"] {
                assert!(undo.redo()?);
                assert!(map.get(key).is_some());
            }
            assert!(!undo.redo()?);
        }
    }
    Ok(())
}

#[test]
fn uncommitted_pop_edits_follow_the_same_origin_rules() -> loro::LoroResult<()> {
    for excluded in [false, true] {
        let doc = peer(1);
        let text = doc.get_text("text");
        text.insert(0, "A")?;
        doc.commit();
        let mut undo = loro::UndoManager::new(&doc);
        if excluded {
            undo.add_exclude_origin_prefix("receipt");
        }
        let hook = doc.clone();
        undo.set_on_pop(Some(Box::new(move |_, _, _| {
            hook.get_map("sync").insert("seen", true).unwrap();
            hook.set_next_commit_origin("receipt");
        })));
        text.insert(1, "B")?;
        doc.commit();
        assert!(undo.undo()?);
        undo.set_on_pop(None);
        assert_eq!(undo.redo()?, excluded);
        assert_eq!(text.to_string(), if excluded { "AB" } else { "A" });
        assert!(doc.get_map("sync").get("seen").is_some());
    }
    Ok(())
}

#[test]
fn commits_from_on_push_reach_both_managers_in_order() -> loro::LoroResult<()> {
    let doc = peer(1);
    let mut a = loro::UndoManager::new(&doc);
    let mut b = loro::UndoManager::new(&doc);
    let log = Arc::new(Mutex::new(Vec::new()));
    for (name, manager) in [("a", &mut a), ("b", &mut b)] {
        manager.set_merge_interval(0);
        let nested = doc.clone();
        let seen = log.clone();
        manager.set_on_push(Some(Box::new(move |_, _, event| {
            if let Some(e) = event {
                seen.lock().unwrap().push(format!("{name}/{}", e.origin));
                if name == "a" && e.origin == "first" {
                    record_receipt(&nested, "second");
                }
            }
            loro::UndoItemMeta::new()
        })));
    }
    let seen = log.clone();
    let _root = doc.subscribe_root(Arc::new(move |event| {
        seen.lock().unwrap().push(event.origin.to_owned());
    }));
    record_receipt(&doc, "first");
    assert_eq!(
        log.lock().unwrap().as_slice(),
        ["a/first", "b/first", "a/second", "b/second", "first", "second"]
    );
    assert_eq!((a.undo_count(), b.undo_count()), (2, 2));
    assert!(b.undo()?);
    assert!(doc.get_map("sync").get("second").is_none());
    assert!(b.undo()?);
    assert_eq!(doc.get_map("sync").len(), 0);
    Ok(())
}

#[test]
fn detached_subscription_handle_keeps_callback_registered_for_document_lifetime(
) -> loro::LoroResult<()> {
    let doc = peer(32);
    let text = doc.get_text("text");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let sub = doc.subscribe_root(Arc::new(move |_| {
        calls_clone.fetch_add(1, Ordering::SeqCst);
    }));
    sub.detach();

    text.insert(0, "a")?;
    doc.commit();
    text.insert(1, "b")?;
    doc.commit();

    assert_eq!(calls.load(Ordering::SeqCst), 2);

    Ok(())
}

#[test]
fn change_merge_interval_merges_adjacent_changes_with_matching_metadata() -> loro::LoroResult<()> {
    let doc = peer(31);
    doc.set_change_merge_interval(1);

    doc.get_text("text").insert(0, "a")?;
    doc.commit_with(CommitOptions::new().timestamp(10));
    doc.get_text("text").insert(1, "b")?;
    doc.commit_with(CommitOptions::new().timestamp(11));

    assert_eq!(doc.len_changes(), 1);

    let change = doc.get_change(ID::new(31, 0)).unwrap();
    assert_eq!(change.len, 2);
    assert_eq!(change.message(), "");
    assert_eq!(change.timestamp(), 10);

    Ok(())
}
