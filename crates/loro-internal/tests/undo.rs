mod common;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use common::{doc, export_all, snapshot_of};
use loro_internal::{
    cursor::{PosType, Side},
    handler::{TextHandler, UpdateOptions},
    loro::ExportMode,
    undo::{UndoItemMeta, UndoOrRedo},
    CounterSpan, LoroDoc, UndoManager,
};

fn undo_zero(doc: &LoroDoc) -> UndoManager {
    let undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
}

fn undo_with_pops(doc: &LoroDoc) -> (UndoManager, Arc<AtomicUsize>) {
    let undo = undo_zero(doc);
    let pops = Arc::new(AtomicUsize::new(0));
    let popped = pops.clone();
    undo.set_on_pop(Some(Box::new(move |_, _, _| {
        popped.fetch_add(1, Ordering::Relaxed);
    })));
    (undo, pops)
}

fn remote_delete_text_prefix(doc: &LoroDoc, peer: u64, len: usize) {
    let other = LoroDoc::from_snapshot(&snapshot_of(doc)).unwrap();
    other.set_peer_id(peer).unwrap();
    other
        .get_text("text")
        .delete(0, len, PosType::Unicode)
        .unwrap();
    doc.import(&export_all(&other)).unwrap();
}

fn update_commit(doc: &LoroDoc, text: &TextHandler, content: &str) {
    text.update(content, UpdateOptions::default()).unwrap();
    doc.commit_then_renew();
}

fn insert_chars(doc: &LoroDoc, text: &TextHandler, start_pos: usize, chars: &[&str]) {
    for (offset, ch) in chars.iter().enumerate() {
        text.insert(start_pos + offset, ch, PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
    }
}

fn remote_snapshot_update_in(doc: &LoroDoc, container: &str, value: &str) -> Vec<u8> {
    let doc2 = LoroDoc::from_snapshot(&snapshot_of(doc)).unwrap();
    let vv = doc2.state_vv();
    update_commit(&doc2, &doc2.get_text(container), value);
    doc2.export(ExportMode::updates(&vv)).unwrap()
}

fn setup_hello_world_after_undo() -> (LoroDoc, TextHandler, UndoManager) {
    let doc = LoroDoc::new();
    let undo_manager = UndoManager::new(&doc);
    let text = doc.get_text("text");
    update_commit(&doc, &text, "hello");
    update_commit(&doc, &text, "hello world");

    undo_manager.undo().unwrap();
    assert_eq!(text.to_string(), "hello");
    assert!(undo_manager.can_redo(), "should be able to redo");
    assert!(undo_manager.can_undo(), "should be able to undo");
    (doc, text, undo_manager)
}

/// Items that remote edits left with no effect are skipped by the undo call
/// that meets them, without a pop callback, and the call performs the first
/// item that has an effect (context/undo-history-boundaries.md, "Dead steps
/// are skipped"). Nothing happens to them before that.
#[test]
fn dead_items_are_skipped_without_pop_callbacks() {
    let doc = doc(1);
    let (undo, pops) = undo_with_pops(&doc);
    doc.get_map("map").insert("prior", 42).unwrap();
    doc.commit_then_renew();
    let text = doc.get_text("text");
    insert_chars(&doc, &text, 0, &["a", "b"]);

    remote_delete_text_prefix(&doc, 2, 2);
    let before = doc.get_deep_value();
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
    let doc = doc(1);
    let text = doc.get_text("text");
    text.insert(0, "ab", PosType::Unicode).unwrap();
    doc.commit_then_renew();
    let (undo, pops) = undo_with_pops(&doc);
    doc.get_map("map").insert("prior", 42).unwrap();
    doc.commit_then_renew();
    for pos in 0..2 {
        text.mark(pos, pos + 1, "bold", true.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
    }

    remote_delete_text_prefix(&doc, 2, 2);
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
    let doc = doc(1);
    let undo = undo_zero(&doc);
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

    update_commit(&doc, &text, "0");
    undo_manager.group_start().unwrap();
    update_commit(&doc, &text, "1");
    update_commit(&doc, &text, "12");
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
    update_commit(&doc, &text, "x");

    let undo_manager = undo_zero(&doc);
    undo_manager.group_start().unwrap();
    doc.set_peer_id(2).unwrap();
    update_commit(&doc, &text, "xa");
    update_commit(&doc, &text, "xab");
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
    update_commit(&doc, &text, "1");
    update_commit(&doc, &text, "12");

    let update = remote_snapshot_update_in(&doc, "text", "123");
    doc.import(&update).unwrap();

    update_commit(&doc, &text, "1234");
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
    update_commit(&doc, &text, "1");
    update_commit(&doc, &text, "12");

    let update = remote_snapshot_update_in(&doc, "text2", "123");
    doc.import(&update).unwrap();

    update_commit(&doc, &text, "123");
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
    doc2.import(&snapshot_of(&doc)).unwrap();
    doc2.get_text("text")
        .insert(0, "test", PosType::Unicode)
        .unwrap();
    doc.import(&snapshot_of(&doc2)).unwrap();
    undo_manager.group_start().unwrap();
    doc.get_text("text")
        .insert(0, "t", PosType::Unicode)
        .unwrap();

    for (is_undo, expected) in [
        (true, "testhi"),
        (true, "test"),
        (false, "testhi"),
        (false, "ttesthi"),
        (true, "testhi"),
        (true, "test"),
    ] {
        if is_undo {
            undo_manager.undo().unwrap();
        } else {
            undo_manager.redo().unwrap();
        }
        assert_eq!(doc.get_text("text").to_string(), expected);
    }
}

#[test]
fn test_clear_redo() {
    let (_doc, text, undo_manager) = setup_hello_world_after_undo();
    undo_manager.clear_redo();
    assert!(!undo_manager.can_redo(), "redo stack should be empty");
    assert!(
        undo_manager.can_undo(),
        "undo stack should still have items"
    );
    undo_manager.undo().unwrap();
    assert_eq!(text.to_string(), "");
}

#[test]
fn test_clear_undo() {
    let (_doc, text, undo_manager) = setup_hello_world_after_undo();
    undo_manager.clear_undo();
    assert!(
        undo_manager.can_redo(),
        "redo stack should still have items"
    );
    assert!(!undo_manager.can_undo(), "undo stack should be empty");
    undo_manager.redo().unwrap();
    assert_eq!(text.to_string(), "hello world");
}

#[test]
fn redo_respects_reduced_undo_limit() {
    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = undo_zero(&doc);
    insert_chars(&doc, &text, 0, &["a", "b"]);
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
    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = undo_zero(&doc);
    let cursor_text = text.clone();
    let id = Arc::new(Mutex::new(0i32));
    undo.set_on_push(Some(Box::new(move |_, _, _| {
        let mut guard = id.lock().unwrap();
        *guard += 1;
        let mut meta = UndoItemMeta::new();
        meta.set_value((*guard).into());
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
    insert_chars(&doc, &text, 0, &["x", "x", "x"]);
    undo.set_max_undo_steps(1);
    assert_eq!(undo.undo_count(), 1);
    assert!(popped.lock().unwrap().is_empty());
    assert!(undo.undo().unwrap());
    assert!(!undo.can_undo());
    assert!(undo.redo().unwrap());
    assert!(undo.undo().unwrap());
    let popped = popped.lock().unwrap();
    assert_eq!(popped.len(), 3);
    for ((kind, value), (is_undo, expected_id)) in
        popped.iter().zip([(true, 3), (false, 4), (true, 5)])
    {
        assert_eq!(matches!(kind, UndoOrRedo::Undo), is_undo);
        assert_eq!(*value, expected_id.into());
    }
}

#[test]
fn zero_undo_limit_discards_existing_and_redone_items() {
    let doc = LoroDoc::new_auto_commit();
    let text = doc.get_text("text");
    let undo = undo_zero(&doc);
    insert_chars(&doc, &text, 0, &["x", "x", "x"]);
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
