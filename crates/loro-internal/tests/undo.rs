use std::borrow::Cow;

use loro_internal::{
    cursor::PosType, handler::UpdateOptions, loro::ExportMode, LoroDoc, UndoManager,
};

/// Items that remote edits left with no effect are skipped by the undo call
/// that meets them, without a pop callback, and the call performs the first
/// item that has an effect (context/undo-history-boundaries.md, "Dead steps
/// are skipped"). Nothing happens to them before that.
#[test]
fn dead_items_are_skipped_without_pop_callbacks() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let pops = Arc::new(AtomicUsize::new(0));
    let popped = pops.clone();
    undo.set_on_pop(Some(Box::new(move |_, _, _| {
        popped.fetch_add(1, Ordering::Relaxed);
    })));
    doc.get_map("map").insert("prior", 42).unwrap();
    doc.commit_then_renew();
    let text = doc.get_text("text");
    text.insert(0, "a", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    text.insert(1, "b", PosType::Unicode).unwrap();
    doc.commit_then_renew();

    let other = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    other.set_peer_id(2).unwrap();
    other
        .get_text("text")
        .delete(0, 2, PosType::Unicode)
        .unwrap();
    doc.import(&other.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let before = doc.get_deep_value();
    // The import leaves the stack as it is.
    assert_eq!(undo.undo_count(), 3);
    assert_eq!(pops.load(Ordering::Relaxed), 0);

    // One call skips both text items and undoes the map edit.
    assert!(undo.undo().unwrap());
    assert!(doc.get_map("map").get("prior").is_none());
    assert_eq!(pops.load(Ordering::Relaxed), 1);
    assert!(!undo.can_undo());
    assert_eq!(undo.redo_count(), 1);
    assert!(!undo.undo().unwrap());
    assert_eq!(pops.load(Ordering::Relaxed), 1);
    assert!(undo.redo().unwrap());
    assert_eq!(doc.get_deep_value(), before);
}

/// Items that cannot be judged without reading history are never skipped:
/// each undo performs one of them, with one pop callback, also when it
/// writes nothing (text marks are not recorded).
#[test]
fn consecutive_noops_consume_one_item_and_notify_once() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();
    let text = doc.get_text("text");
    text.insert(0, "ab", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let pops = Arc::new(AtomicUsize::new(0));
    let popped = pops.clone();
    undo.set_on_pop(Some(Box::new(move |_, _, _| {
        popped.fetch_add(1, Ordering::Relaxed);
    })));
    doc.get_map("map").insert("prior", 42).unwrap();
    doc.commit_then_renew();
    text.mark(0, 1, "bold", true.into(), PosType::Unicode)
        .unwrap();
    doc.commit_then_renew();
    text.mark(1, 2, "bold", true.into(), PosType::Unicode)
        .unwrap();
    doc.commit_then_renew();

    let other = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
    other.set_peer_id(2).unwrap();
    other
        .get_text("text")
        .delete(0, 2, PosType::Unicode)
        .unwrap();
    doc.import(&other.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let before = doc.get_deep_value();
    assert_eq!(undo.undo_count(), 3);
    for remaining in [2, 1] {
        assert!(!undo.undo().unwrap());
        assert_eq!(undo.undo_count(), remaining);
        assert_eq!(undo.redo_count(), 0);
        assert_eq!(pops.load(Ordering::Relaxed), 3 - remaining);
        assert_eq!(doc.get_deep_value(), before);
    }
    assert!(undo.undo().unwrap());
    assert_eq!(pops.load(Ordering::Relaxed), 3);
    assert!(!undo.can_undo());
    assert!(!undo.undo().unwrap());
    assert_eq!(pops.load(Ordering::Relaxed), 3);
    assert!(undo.redo().unwrap());
    assert_eq!(doc.get_deep_value(), before);
}

#[test]
fn top_span_identifies_the_pushed_item_at_the_stack_limit() {
    use std::sync::{Arc, Mutex};

    use loro_internal::{undo::UndoOrRedo, CounterSpan};

    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    undo.set_max_undo_steps(3);
    let pushed = Arc::new(Mutex::new(Vec::<(UndoOrRedo, CounterSpan)>::new()));
    let record = pushed.clone();
    undo.set_on_push(Some(Box::new(move |kind, span, _| {
        record.lock().unwrap().push((kind, span));
        Default::default()
    })));
    let last_pushed = || *pushed.lock().unwrap().last().unwrap();

    let text = doc.get_text("text");
    for i in 0..10 {
        text.insert(i, "x", PosType::Unicode).unwrap();
        doc.commit_then_renew();
        let (kind, span) = last_pushed();
        assert!(matches!(kind, UndoOrRedo::Undo));
        assert_eq!(undo.top_undo_span(), Some(span));
    }
    assert_eq!(undo.undo_count(), 3);

    assert!(undo.undo().unwrap());
    let (kind, span) = last_pushed();
    assert!(matches!(kind, UndoOrRedo::Redo));
    assert_eq!(undo.top_redo_span(), Some(span));

    undo.set_merge_interval(i64::MAX);
    text.insert(0, "a", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let (_, first) = last_pushed();
    text.insert(0, "b", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let (_, merged) = last_pushed();
    assert_eq!(
        undo.top_undo_span(),
        Some(CounterSpan::new(first.start, merged.end)),
        "a merged push extends the previous item"
    );
}

#[test]
fn test_basic_undo_group_checkpoint() {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");

    text.update("0", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    undo_manager.group_start().unwrap();
    text.update("1", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    text.update("12", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    undo_manager.group_end();
    undo_manager.undo().unwrap();
    assert_eq!(
        text.to_string(),
        "0",
        "undo should undo the grouped updates"
    );
    undo_manager.redo().unwrap();
    assert_eq!(
        text.to_string(),
        "12",
        "redo should redo the grouped updates"
    );
}

#[test]
fn test_undo_group_survives_peer_id_change() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let text = doc.get_text("text");
    text.update("x", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();

    let undo_manager = UndoManager::new(&doc);
    undo_manager.set_merge_interval(0);
    undo_manager.group_start().unwrap();
    doc.set_peer_id(2).unwrap();
    text.update("xa", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    text.update("xab", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    undo_manager.group_end();

    undo_manager.undo().unwrap();
    assert_eq!(
        text.to_string(),
        "x",
        "undo should undo both edits the new peer made in the group"
    );
    assert!(!undo_manager.can_undo());
}

#[test]
fn test_invalid_nested_group() {
    let doc = LoroDoc::new();

    let undo_manager = UndoManager::new(&doc);

    assert!(
        undo_manager.group_start().is_ok(),
        "group start should succeed"
    );
    assert!(
        undo_manager.group_start().is_err(),
        "nested group start should fail"
    );
    undo_manager.group_end();
    assert!(
        undo_manager.group_start().is_ok(),
        "nested group end should fail"
    );
}

#[test]
fn test_simulate_intersecting_remote_undo() {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");
    undo_manager.group_start().unwrap();
    println!("pushing 1");
    text.update("1", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    println!("pushing 2");
    text.update("12", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();

    // At this point, the doc has state of "12" in the "text" container

    let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    let doc2 = LoroDoc::from_snapshot(&snapshot).unwrap();
    let text2 = doc2.get_text("text");
    let vv = doc2.state_vv();
    text2.update("123", UpdateOptions::default()).unwrap();
    doc2.commit_then_renew();

    let update = doc2
        .export(ExportMode::Updates {
            from: Cow::Borrowed(&vv),
        })
        .unwrap();

    println!("importing 3");
    doc.import(&update).unwrap();

    // At this point, the doc has state of "123" in the "text" container

    text.update("1234", UpdateOptions::default()).unwrap();
    println!("pushing 4");
    doc.commit_then_renew();
    println!("ending group");
    undo_manager.group_end();

    undo_manager.undo().unwrap();

    assert_eq!(text.to_string(), "123");
}

#[test]
fn test_simulate_non_intersecting_remote_undo() {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");
    undo_manager.group_start().unwrap();
    text.update("1", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    text.update("12", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    // At the point the first doc has state of "12" in the "text" container

    // Doc 2 makes changes to a separate container
    // The doc 2 has state of "123" in the "text2" container
    let doc2 = LoroDoc::from_snapshot(&snapshot).unwrap();
    let text2 = doc2.get_text("text2");
    let vv = doc2.state_vv();
    text2.update("123", UpdateOptions::default()).unwrap();
    doc2.commit_then_renew();
    let update = doc2
        .export(ExportMode::Updates {
            from: Cow::Borrowed(&vv),
        })
        .unwrap();
    doc.import(&update).unwrap();

    text.update("123", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    undo_manager.group_end();

    undo_manager.undo().unwrap();

    assert_eq!(text.to_string(), "");
}

#[test]
fn test_undo_group_start_with_remote_ops() {
    let doc = LoroDoc::new();
    let doc2 = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    doc.get_text("text")
        .insert(0, "hi", PosType::Unicode)
        .unwrap();
    doc2.import(&doc.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    doc2.get_text("text")
        .insert(0, "test", PosType::Unicode)
        .unwrap();
    doc.import(&doc2.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    undo_manager.group_start().unwrap();
    doc.get_text("text")
        .insert(0, "t", PosType::Unicode)
        .unwrap();
    undo_manager.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "testhi");
    undo_manager.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "test");
    undo_manager.redo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "testhi");
    undo_manager.redo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "ttesthi");
    undo_manager.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "testhi");
    undo_manager.undo().unwrap();
    assert_eq!(doc.get_text("text").to_string(), "test");
}

#[test]
fn test_clear_redo() {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");

    // Make some edits
    text.update("hello", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    text.update("hello world", UpdateOptions::default())
        .unwrap();
    doc.commit_then_renew();

    // Undo to create redo stack
    undo_manager.undo().unwrap();
    assert_eq!(text.to_string(), "hello");
    assert!(undo_manager.can_redo(), "should be able to redo");
    assert!(undo_manager.can_undo(), "should be able to undo");

    // Clear only redo stack
    undo_manager.clear_redo();
    assert!(!undo_manager.can_redo(), "redo stack should be empty");
    assert!(
        undo_manager.can_undo(),
        "undo stack should still have items"
    );

    // Verify undo still works
    undo_manager.undo().unwrap();
    assert_eq!(text.to_string(), "");
}

#[test]
fn test_clear_undo() {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");

    // Make some edits
    text.update("hello", UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
    text.update("hello world", UpdateOptions::default())
        .unwrap();
    doc.commit_then_renew();

    // Undo to create redo stack
    undo_manager.undo().unwrap();
    assert_eq!(text.to_string(), "hello");
    assert!(undo_manager.can_redo(), "should be able to redo");
    assert!(undo_manager.can_undo(), "should be able to undo");

    // Clear only undo stack
    undo_manager.clear_undo();
    assert!(
        undo_manager.can_redo(),
        "redo stack should still have items"
    );
    assert!(!undo_manager.can_undo(), "undo stack should be empty");

    // Verify redo still works
    undo_manager.redo().unwrap();
    assert_eq!(text.to_string(), "hello world");
}

#[test]
fn redo_respects_reduced_undo_limit() {
    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    for (i, ch) in ["a", "b"].into_iter().enumerate() {
        text.insert(i, ch, PosType::Unicode).unwrap();
        doc.commit_then_renew();
    }
    assert!(undo.undo().unwrap());
    undo.set_max_undo_steps(1);
    assert!(undo.redo().unwrap());
    assert_eq!(undo.undo_count(), 1);
    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "a");
    assert!(!undo.can_undo());
}

#[test]
fn shrinking_undo_limit_preserves_latest_metadata() {
    use std::sync::{Arc, Mutex};

    use loro_internal::{
        cursor::Side,
        undo::{UndoItemMeta, UndoOrRedo},
    };

    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let cursor_text = text.clone();
    let mut_id = Arc::new(Mutex::new(0i32));
    let id = mut_id.clone();
    undo.set_on_push(Some(Box::new(move |_, _, _| {
        let mut id = id.lock().unwrap();
        *id += 1;
        let mut meta = UndoItemMeta::new();
        meta.set_value((*id).into());
        meta.add_cursor(&cursor_text.get_cursor(0, Side::Left).unwrap());
        meta
    })));
    let popped = Arc::new(Mutex::new(Vec::new()));
    let record = popped.clone();
    undo.set_on_pop(Some(Box::new(move |kind, _, meta| {
        assert_eq!(meta.cursors.len(), 1);
        assert_eq!(meta.cursors[0].pos.pos, 0);
        record.lock().unwrap().push((kind, meta.value));
    })));
    for i in 0..3 {
        text.insert(i, "x", PosType::Unicode).unwrap();
        doc.commit_then_renew();
    }
    undo.set_max_undo_steps(1);
    assert_eq!(undo.undo_count(), 1);
    assert!(popped.lock().unwrap().is_empty());
    assert!(undo.undo().unwrap());
    assert!(!undo.can_undo());
    assert!(undo.redo().unwrap());
    assert!(undo.undo().unwrap());
    let popped = popped.lock().unwrap();
    assert_eq!(popped.len(), 3);
    for ((kind, value), (is_undo, id)) in popped.iter().zip([(true, 3), (false, 4), (true, 5)]) {
        assert_eq!(matches!(kind, UndoOrRedo::Undo), is_undo);
        assert_eq!(*value, id.into());
    }
}

#[test]
fn zero_undo_limit_discards_existing_and_redone_items() {
    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    for i in 0..3 {
        text.insert(i, "x", PosType::Unicode).unwrap();
        doc.commit_then_renew();
    }
    assert!(undo.undo().unwrap());
    undo.set_max_undo_steps(0);
    assert_eq!(undo.undo_count(), 0);
    assert_eq!(undo.redo_count(), 1);
    assert!(undo.redo().unwrap());
    assert_eq!(text.to_string(), "xxx");
    assert!(!undo.can_undo());
    assert!(!undo.undo().unwrap());
    for i in 3..6 {
        text.insert(i, "x", PosType::Unicode).unwrap();
        doc.commit_then_renew();
        assert_eq!(undo.undo_count(), 0);
    }
    undo.set_max_undo_steps(1);
    text.insert(6, "y", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "xxxxxx");
    assert!(!undo.can_undo());
}
