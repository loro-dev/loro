//! Undo/redo of text styles next to a collaborator's concurrent edits
//! (loro-dev/loro#1229, and the undo half of loro-dev/loro#1009).

use loro::{ExpandType, LoroDoc, StyleConfig, StyleConfigMap, ToJson};
use serde_json::json;

mod common;
use common::{map_child_text, peer, send, undo_mgr};

fn styled_doc(peer_id: u64, key: &str, expand: ExpandType) -> LoroDoc {
    let doc = peer(peer_id);
    let mut styles = StyleConfigMap::new();
    styles.insert(key.into(), StyleConfig::new().expand(expand));
    doc.config_text_style(styles);
    doc
}

fn styled_text_pair(
    peer_a: u64,
    peer_b: u64,
    key: &str,
    expand: ExpandType,
    initial: &str,
) -> (LoroDoc, LoroDoc) {
    let a = styled_doc(peer_a, key, expand);
    let b = styled_doc(peer_b, key, expand);
    a.get_text("text").insert(0, initial).unwrap();
    a.commit();
    send(&a, &b);
    (a, b)
}

fn delta(doc: &LoroDoc) -> serde_json::Value {
    doc.get_text("text").get_richtext_value().to_json_value()
}

/// #1229 case 1: A marks red, B overwrites with blue, A undoes its red.
#[test]
fn undo_keeps_concurrent_remote_style_value() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "x");
    let mut undo = undo_mgr(&a);

    a.get_text("text").mark(0..1, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(0..1, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);

    let expected = json!([{ "insert": "x", "attributes": { "color": "blue" } }]);
    assert_eq!(delta(&a), expected);
    // The inverse is a no-op: B's blue wins over A's red and over the undo.
    undo.undo().unwrap();
    assert_eq!(delta(&a), expected);
    undo.redo().unwrap();
    assert_eq!(delta(&a), expected);
    send(&a, &b);
    assert_eq!(delta(&b), expected);
}

/// The undo only drops the keys the remote set, and only on the remote's range.
#[test]
fn undo_drops_only_overlapping_keys_and_ranges() {
    let a = peer(1);
    let mut styles = StyleConfigMap::new();
    styles.insert("color".into(), StyleConfig::new().expand(ExpandType::After));
    styles.insert("bold".into(), StyleConfig::new().expand(ExpandType::After));
    a.config_text_style(styles.clone());
    let b = peer(2);
    b.config_text_style(styles);
    a.get_text("text").insert(0, "abcd").unwrap();
    a.commit();
    send(&a, &b);
    let mut undo = undo_mgr(&a);

    a.get_text("text").mark(0..4, "color", "red").unwrap();
    a.get_text("text").mark(0..4, "bold", true).unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(1..3, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);

    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([
            { "insert": "a" },
            { "insert": "bc", "attributes": { "color": "blue" } },
            { "insert": "d" },
        ])
    );
}

/// #1229 case 2: B removes A's red while A undoes it; A's redo must not bring red back.
#[test]
fn redo_keeps_concurrent_remote_style_removal() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "x");
    let mut undo = undo_mgr(&a);

    a.get_text("text").mark(0..1, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").unmark(0..1, "color").unwrap();
    b.commit();

    assert!(undo.undo().unwrap());
    let plain = json!([{ "insert": "x" }]);
    assert_eq!(delta(&a), plain);
    send(&b, &a);
    assert_eq!(delta(&a), plain);
    undo.redo().unwrap();
    assert_eq!(delta(&a), plain);
    send(&a, &b);
    assert_eq!(delta(&b), plain);
}

/// Without concurrent style edits undo/redo of a mark still round-trips.
#[test]
fn undo_redo_mark_without_conflict() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "xy");
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();
    b.get_text("text").insert(2, "z").unwrap();
    b.commit();
    send(&b, &a);
    let red = json!([
        { "insert": "xy", "attributes": { "color": "red" } },
        { "insert": "z" },
    ]);
    assert_eq!(delta(&a), red);
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), json!([{ "insert": "xyz" }]));
    assert!(undo.redo().unwrap());
    assert_eq!(delta(&a), red);
}

fn bold_after_concurrent_insert_at_start(peer_a: u64, peer_b: u64) {
    let a = styled_doc(peer_a, "bold", ExpandType::After);
    let b = styled_doc(peer_b, "bold", ExpandType::After);
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(0, "important note").unwrap();
    a.commit();
    send(&a, &b);

    a.get_text("text").mark(0..9, "bold", true).unwrap();
    a.commit();
    b.get_text("text").insert(0, "very ").unwrap();
    b.commit();
    send(&b, &a);
    // Whether "very " takes the bold is decided by peer order (by design, #1009).
    let merged = delta(&a);
    assert!(
        merged
            == json!([
                { "insert": "very important", "attributes": { "bold": true } },
                { "insert": " note" },
            ])
            || merged
                == json!([
                    { "insert": "very " },
                    { "insert": "important", "attributes": { "bold": true } },
                    { "insert": " note" },
                ]),
        "{merged}"
    );

    assert!(undo.undo().unwrap());
    let plain = json!([{ "insert": "very important note" }]);
    assert_eq!(delta(&a), plain, "peers {peer_a} {peer_b}");
    assert!(undo.redo().unwrap());
    assert_eq!(delta(&a), merged, "peers {peer_a} {peer_b}");
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), plain, "peers {peer_a} {peer_b}");
    send(&a, &b);
    assert_eq!(delta(&b), plain);
}

/// #1009: undoing a mark that absorbed a concurrent insert leaves no residue.
#[test]
fn undo_mark_removes_style_from_absorbed_concurrent_insert() {
    bold_after_concurrent_insert_at_start(1, 2);
    bold_after_concurrent_insert_at_start(2, 1);
}

/// The remote's own style next to the undone range is not the undone style:
/// undo must leave it alone.
#[test]
fn undo_mark_keeps_adjacent_remote_style() {
    let a = styled_doc(1, "bold", ExpandType::After);
    let b = styled_doc(2, "bold", ExpandType::After);
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(0, "xximportant").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(0..2, "bold", true).unwrap();
    b.commit();
    send(&b, &a);

    a.get_text("text").mark(2..11, "bold", true).unwrap();
    a.commit();
    // B types at the end of its own bold word (expand after keeps it bold).
    b.get_text("text").insert(2, "y").unwrap();
    b.commit();
    send(&b, &a);
    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([
            { "insert": "xxy", "attributes": { "bold": true } },
            { "insert": "important" },
        ])
    );
}

/// Text a collaborator typed inside the marked range (after seeing the mark) took
/// the style; undoing the mark removes it there too, with astral characters
/// around so event lengths (Unicode or UTF-16) matter.
#[test]
fn undo_mark_removes_style_from_remote_text_typed_inside() {
    let a = styled_doc(1, "bold", ExpandType::After);
    let b = styled_doc(2, "bold", ExpandType::After);
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(0, "😀ab😀cd😀").unwrap();
    a.commit();
    send(&a, &b);
    a.get_text("text").mark(1..6, "bold", true).unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").insert(3, "🎉x").unwrap();
    b.get_text("text").mark(0..1, "bold", true).unwrap();
    b.commit();
    send(&b, &a);
    assert_eq!(
        delta(&a),
        json!([{ "insert": "😀ab🎉x😀cd", "attributes": { "bold": true } }, { "insert": "😀" }])
    );

    assert!(undo.undo().unwrap());
    // B's own bold on the first emoji stays.
    let undone = json!([
        { "insert": "😀", "attributes": { "bold": true } },
        { "insert": "ab🎉x😀cd😀" },
    ]);
    assert_eq!(delta(&a), undone);
    assert!(undo.redo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "😀ab🎉x😀cd", "attributes": { "bold": true } }, { "insert": "😀" }])
    );
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), undone);
    send(&a, &b);
    assert_eq!(delta(&b), undone);
}

/// Only text that took the style is left: a collaborator typed inside the marked
/// range and deleted everything A marked. The positional undo has no styled
/// retain left, so the texts to fix come from the undone style ops.
fn undo_mark_when_only_inherited_text_remains(original: &str, inserted: &str) {
    let a = styled_doc(1, "bold", ExpandType::After);
    let b = styled_doc(2, "bold", ExpandType::After);
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(0, original).unwrap();
    a.commit();
    send(&a, &b);
    let len = a.get_text("text").len_unicode();
    a.get_text("text").mark(0..len, "bold", true).unwrap();
    a.commit();
    send(&a, &b);
    let text_b = b.get_text("text");
    let first = original.chars().next().unwrap().to_string();
    text_b.insert(first.chars().count(), inserted).unwrap();
    text_b.delete(0, first.chars().count()).unwrap();
    let rest = len - first.chars().count();
    text_b.delete(inserted.chars().count(), rest).unwrap();
    b.commit();
    send(&b, &a);
    assert_eq!(
        delta(&a),
        json!([{ "insert": inserted, "attributes": { "bold": true } }])
    );

    assert!(undo.undo().unwrap());
    let plain = json!([{ "insert": inserted }]);
    assert_eq!(delta(&a), plain);
    assert!(undo.redo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": inserted, "attributes": { "bold": true } }])
    );
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), plain);
    send(&a, &b);
    assert_eq!(delta(&b), plain);
}

#[test]
fn undo_mark_removes_style_when_only_inherited_text_remains() {
    undo_mark_when_only_inherited_text_remains("ab", "x");
    undo_mark_when_only_inherited_text_remains("😀a😀", "🎉x🎉");
}

/// Undo of plain typing reads no history for styles: a step served by its
/// recorded inverse has no style ops.
#[test]
fn typing_undo_next_to_styles_is_unchanged() {
    let a = styled_doc(1, "bold", ExpandType::After);
    a.get_text("text").insert(0, "abc").unwrap();
    a.get_text("text").mark(0..3, "bold", true).unwrap();
    a.commit();
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(3, "de").unwrap();
    a.commit();
    assert_eq!(
        delta(&a),
        json!([{ "insert": "abcde", "attributes": { "bold": true } }])
    );
    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "abc", "attributes": { "bold": true } }])
    );
    assert!(undo.redo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "abcde", "attributes": { "bold": true } }])
    );
}

/// A style value an undo wrote back keeps its writer (the shared provenance
/// rule): A marks red, B marks blue, A marks red again. Undoing A's second red
/// writes B's blue back; undoing A's first red must leave that blue alone.
#[test]
fn undo_leaves_a_restored_collaborator_style_alone() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "xy");
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(0..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();

    let blue = json!([{ "insert": "xy", "attributes": { "color": "blue" } }]);
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), blue);
    undo.undo().unwrap();
    assert_eq!(delta(&a), blue);
    // Redoing everything brings A's own red back.
    while undo.can_redo() {
        undo.redo().unwrap();
    }
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "red" } }])
    );
    send(&a, &b);
    assert_eq!(delta(&b), delta(&a));
}

/// A red, B yellow, A green, A blue. Undoing blue writes a fresh green
/// op. Undoing green must still credit B for the yellow it restores.
#[test]
fn successive_undos_keep_the_original_style_writer() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::None, "x");
    let mut undo = undo_mgr(&a);
    let text = a.get_text("text");
    text.mark(0..1, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(0..1, "color", "yellow").unwrap();
    b.commit();
    send(&b, &a);
    for color in ["green", "blue"] {
        text.mark(0..1, "color", color).unwrap();
        a.commit();
    }

    let expected = |color| json!([{ "insert": "x", "attributes": { "color": color } }]);
    for _ in 0..2 {
        for color in ["green", "yellow"] {
            assert!(undo.undo().unwrap());
            assert_eq!(delta(&a), expected(color));
        }
        let before = a.oplog_vv();
        assert!(!undo.undo().unwrap());
        assert_eq!(a.oplog_vv(), before);
        send(&a, &b);
        assert_eq!(delta(&b), expected("yellow"));

        for color in ["green", "blue"] {
            assert!(undo.redo().unwrap());
            assert_eq!(delta(&a), expected(color));
        }
    }
}

/// A and B concurrently chose the same red for "a". A's undo cannot
/// broadcast another red: it would compete with B's next edit.
#[test]
fn undo_equal_concurrent_marks_does_not_override_a_later_clear() {
    for expand in [
        ExpandType::None,
        ExpandType::After,
        ExpandType::Before,
        ExpandType::Both,
    ] {
        let (a, b) = styled_text_pair(3, 1, "color", expand, "ab");
        let mut undo = undo_mgr(&a);
        for doc in [&a, &b] {
            doc.get_text("text").mark(0..1, "color", "red").unwrap();
            doc.commit();
        }
        send(&a, &b);
        send(&b, &a);
        let before = a.oplog_vv();
        let changed = undo.undo().unwrap();
        // B hasn't received A's undo.
        b.get_text("text").unmark(0..1, "color").unwrap();
        b.commit();
        let after = a.oplog_vv();
        send(&b, &a);
        send(&a, &b);
        assert_eq!(delta(&a), json!([{ "insert": "ab" }]));
        assert_eq!(delta(&b), delta(&a));
        assert!(!changed);
        assert_eq!(after, before);
    }
}

/// In undoing the extension to "ab", "a" stays red. It still needs to
/// refer back to the preceding local step so the next undo restores B's
/// yellow with B's authorship, even after another undo/redo cycle.
#[test]
fn undo_equal_color_extension_preserves_the_underlying_writer() {
    for group in [false, true] {
        let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "ab");
        let t = a.get_text("text");
        let mut undo = undo_mgr(&a);
        for (writer, other, color) in [(&a, &b, "red"), (&b, &a, "yellow"), (&a, &b, "red")] {
            writer.get_text("text").mark(0..1, "color", color).unwrap();
            writer.commit();
            send(writer, other);
        }
        let first = delta(&a);
        if group {
            undo.group_start().unwrap();
            t.mark(0..1, "color", "green").unwrap();
            a.commit();
        }
        t.mark(0..2, "color", "red").unwrap();
        a.commit();
        if group {
            undo.group_end();
        }
        send(&a, &b);
        let end = delta(&a);
        let yellow = json!([
            { "insert": "a", "attributes": { "color": "yellow" } },
            { "insert": "b" },
        ]);
        for _ in 0..2 {
            for (redo, expected) in [
                (false, &first),
                (false, &yellow),
                (true, &first),
                (true, &end),
            ] {
                assert!(if redo { undo.redo() } else { undo.undo() }.unwrap());
                assert_eq!(delta(&a), *expected);
                if !redo && expected == &yellow {
                    let before = a.oplog_vv();
                    assert!(!undo.undo().unwrap());
                    assert_eq!(a.oplog_vv(), before);
                }
                send(&a, &b);
                assert_eq!(delta(&b), *expected);
            }
        }
    }
}

/// A's extension still wins physically on "a" after the first undo. B's
/// concurrent edit arrives later and should decide the color when A undoes
/// the original red. The older gray step must then leave B's write alone.
#[test]
fn undo_equal_extension_restores_a_late_concurrent_style() {
    for clear in [false, true] {
        let (a, b) = styled_text_pair(3, 1, "color", ExpandType::After, "ab");
        let mut undo = undo_mgr(&a);
        let t = a.get_text("text");
        for color in ["gray", "red"] {
            t.mark(0..1, "color", color).unwrap();
            a.commit();
        }
        let red = delta(&a);
        send(&a, &b);
        t.mark(0..2, "color", "red").unwrap();
        a.commit();
        let both_red = delta(&a);
        let other = b.get_text("text");
        if clear {
            other.unmark(0..1, "color").unwrap();
        } else {
            other.mark(0..1, "color", "yellow").unwrap();
        }
        b.commit();
        let remote = delta(&b);

        assert!(undo.undo().unwrap());
        send(&b, &a);
        assert_eq!(delta(&a), red);
        for _ in 0..2 {
            assert!(undo.undo().unwrap());
            assert_eq!(delta(&a), remote);
            send(&a, &b);
            assert_eq!(delta(&b), remote);
            let before = a.oplog_vv();
            assert!(!undo.undo().unwrap());
            assert_eq!(a.oplog_vv(), before);

            assert!(undo.redo().unwrap());
            assert_eq!(delta(&a), red);
            assert!(undo.redo().unwrap());
            assert_eq!(delta(&a), both_red);
            assert!(undo.undo().unwrap());
            assert_eq!(delta(&a), red);
        }
    }
}

/// Redoing the deletion of "a" must not also clear the color that "z"
/// inherited on insertion. Its new id lies inside the restored mark on "a".
#[test]
fn redo_delete_keeps_the_inserted_neighbors_color() {
    for grouped in [false, true] {
        let doc = styled_doc(1, "color", ExpandType::After);
        let text = doc.get_text("text");
        text.insert(0, "abc").unwrap();
        doc.commit();
        let mut undo = undo_mgr(&doc);
        let mut states = vec![delta(&doc)];
        if grouped {
            undo.group_start().unwrap();
        }
        text.mark(0..3, "color", "red").unwrap();
        doc.commit();
        if !grouped {
            states.push(delta(&doc));
        }
        text.insert(1, "z").unwrap();
        doc.commit();
        if grouped {
            undo.group_end();
        }
        states.push(delta(&doc));
        text.delete(0, 1).unwrap();
        doc.commit();
        states.push(delta(&doc));

        for _ in 0..2 {
            for expected in states.iter().rev().skip(1) {
                assert!(undo.undo().unwrap());
                assert_eq!(delta(&doc), *expected);
            }
            for expected in states.iter().skip(1) {
                assert!(undo.redo().unwrap());
                assert_eq!(delta(&doc), *expected);
            }
        }
    }
}

/// Undoing green restores a mark on "a". Undoing the deletion then
/// inserts a new "b" inside that restored mark's anchors.
#[test]
fn undo_restored_style_keeps_the_reinserted_suffix_as_a_separate_step() {
    for (expand, initial, paint) in [
        (ExpandType::After, 0..1, false),
        (ExpandType::Both, 0..1, false),
        (ExpandType::None, 0..2, false),
        (ExpandType::Before, 0..2, true),
        (ExpandType::After, 1..2, false),
    ] {
        let doc = styled_doc(1, "color", expand);
        let text = doc.get_text("text");
        text.insert(0, "ab").unwrap();
        doc.commit();
        let mut undo = undo_mgr(&doc);
        let mut states = vec![delta(&doc)];
        let clear = initial == (0..2);
        text.mark(initial, "color", "red").unwrap();
        doc.commit();
        states.push(delta(&doc));
        if clear {
            text.unmark(0..2, "color").unwrap();
        } else {
            text.mark(0..2, "color", "red").unwrap();
        }
        doc.commit();
        states.push(delta(&doc));
        if paint {
            text.mark(0..2, "color", "orange").unwrap();
            doc.commit();
            states.push(delta(&doc));
        }
        text.delete(1, 1).unwrap();
        doc.commit();
        states.push(delta(&doc));
        text.mark(0..1, "color", "green").unwrap();
        doc.commit();
        states.push(delta(&doc));

        check_two_style_cycles(&doc, &mut undo, &states);
    }
}

fn check_two_style_cycles(
    doc: &LoroDoc,
    undo: &mut loro::UndoManager,
    states: &[serde_json::Value],
) {
    for _ in 0..2 {
        for expected in states.iter().rev().skip(1) {
            assert!(undo.undo().unwrap());
            assert_eq!(delta(doc), *expected);
        }
        for expected in states.iter().skip(1) {
            assert!(undo.redo().unwrap());
            assert_eq!(delta(doc), *expected);
        }
    }
}

/// Bold splits the two characters into separate runs. In the second
/// cycle the inverse changes only "a", leaving "b" red.
#[test]
fn undo_restored_style_preserves_copies_across_an_unrelated_key() {
    let doc = peer(1);
    let mut styles = StyleConfigMap::new();
    styles.insert("color".into(), StyleConfig::new().expand(ExpandType::After));
    styles.insert("bold".into(), StyleConfig::new().expand(ExpandType::None));
    doc.config_text_style(styles);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    text.mark(0..1, "bold", true).unwrap();
    doc.commit();

    let mut undo = undo_mgr(&doc);
    let mut states = vec![delta(&doc)];
    for range in [1..2, 0..2] {
        text.mark(range, "color", "red").unwrap();
        doc.commit();
        states.push(delta(&doc));
    }
    text.delete(1, 1).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.mark(0..1, "color", "green").unwrap();
    doc.commit();
    states.push(delta(&doc));
    check_two_style_cycles(&doc, &mut undo, &states);
}

/// Undoing an equal extension can expose a different writer for each
/// character. The reinserted character can lie inside a neighbor's mark.
#[test]
fn undo_equal_extensions_after_reinserting_a_character() {
    for (expand, marks, deleted) in [
        (
            ExpandType::Both,
            [(0..1, "green"), (1..2, "red"), (1..3, "red")],
            1,
        ),
        (
            ExpandType::None,
            [(2..3, "red"), (1..3, "red"), (0..3, "red")],
            2,
        ),
        (
            ExpandType::After,
            [(2..3, "red"), (1..3, "red"), (0..3, "red")],
            2,
        ),
        (
            ExpandType::Both,
            [(1..2, "red"), (2..3, "red"), (0..3, "red")],
            2,
        ),
    ] {
        let doc = styled_doc(1, "color", expand);
        let text = doc.get_text("text");
        text.insert(0, "abc").unwrap();
        doc.commit();
        let mut undo = undo_mgr(&doc);
        let mut states = vec![delta(&doc)];
        for (range, color) in marks {
            text.mark(range, "color", color).unwrap();
            doc.commit();
            states.push(delta(&doc));
        }
        text.delete(deleted, 1).unwrap();
        doc.commit();
        states.push(delta(&doc));
        check_two_style_cycles(&doc, &mut undo, &states);
    }
}

/// When the extension is undone, "x" still inherits the original red.
/// It has a newer id but was typed while paused, so undoing red clears it.
#[test]
fn undo_equal_extension_preserves_the_origin_of_a_paused_insertion() {
    let doc = styled_doc(1, "color", ExpandType::After);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    doc.commit();
    let mut undo = undo_mgr(&doc);
    for range in [0..1, 0..2] {
        text.mark(range, "color", "red").unwrap();
        doc.commit();
    }
    undo.pause();
    text.insert(1, "x").unwrap();
    doc.commit();
    undo.resume();
    check_two_style_cycles(
        &doc,
        &mut undo,
        &[
            json!([{ "insert": "axb" }]),
            json!([{ "insert": "ax", "attributes": { "color": "red" } }, { "insert": "b" }]),
            json!([{ "insert": "axb", "attributes": { "color": "red" } }]),
        ],
    );
}

/// A local character typed while paused can inherit the restored mark.
/// Its color still belongs to that mark when the original step is undone.
#[test]
fn undo_restored_style_also_clears_a_paused_insertion() {
    let doc = styled_doc(1, "color", ExpandType::After);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    doc.commit();
    let mut undo = undo_mgr(&doc);
    for color in ["red", "green"] {
        text.mark(0..2, "color", color).unwrap();
        doc.commit();
    }
    assert!(undo.undo().unwrap());
    undo.pause();
    text.insert(1, "x").unwrap();
    doc.commit();
    undo.resume();
    let red = json!([{ "insert": "axb", "attributes": { "color": "red" } }]);
    assert_eq!(delta(&doc), red);
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&doc), json!([{ "insert": "axb" }]));
    assert!(undo.redo().unwrap());
    assert_eq!(delta(&doc), red);
}

/// A suffix typed while tracking is paused is not a copy of the "b"
/// reinserted by undo. It must not change which character keeps red.
#[test]
fn undo_restored_style_ignores_insertions_outside_the_mark() {
    let doc = styled_doc(1, "color", ExpandType::After);
    let text = doc.get_text("text");
    text.insert(0, "[ab]").unwrap();
    text.mark(2..3, "color", "red").unwrap();
    doc.commit();

    let mut undo = undo_mgr(&doc);
    text.mark(1..3, "color", "red").unwrap();
    doc.commit();
    text.delete(2, 1).unwrap();
    doc.commit();
    text.mark(1..2, "color", "green").unwrap();
    doc.commit();

    for tail in ["]", "]x"] {
        if tail == "]x" {
            undo.pause();
            text.insert(text.len_unicode(), "x").unwrap();
            doc.commit();
            undo.resume();
        }
        for _ in 0..3 {
            assert!(undo.undo().unwrap());
        }
        assert_eq!(
            delta(&doc),
            json!([
                { "insert": "[a" },
                { "insert": "b", "attributes": { "color": "red" } },
                { "insert": tail },
            ])
        );
        for _ in 0..3 {
            assert!(undo.redo().unwrap());
        }
    }
}

/// One mark covers all of "abc". Under the equal red on "bc", the
/// earlier red belongs to A on "b" and to B on "c".
#[test]
fn undo_equal_mark_resolves_each_characters_previous_writer() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::Both, "abc");
    let mut undo = undo_mgr(&a);
    undo.set_max_undo_bytes(16 * 1024);
    for (writer, other, range, value) in [
        (&a, &b, 0..3, "gray"),
        (&b, &a, 1..3, "yellow"),
        (&a, &b, 1..2, "red"),
        (&b, &a, 2..3, "red"),
        (&a, &b, 0..3, "red"),
        (&a, &b, 1..3, "blue"),
    ] {
        writer.get_text("text").mark(range, "color", value).unwrap();
        writer.commit();
        send(writer, other);
    }
    let end = delta(&a);
    // Keep the oldest step alive while the same two authors alternate.
    // Repeating this sequence should fit in the same small history budget.
    for _ in 0..64 {
        for _ in 0..3 {
            assert!(undo.undo().unwrap());
        }
        for _ in 0..3 {
            assert!(undo.redo().unwrap());
        }
        assert_eq!(undo.undo_count(), 4);
    }
    for _ in 0..2 {
        for _ in 0..4 {
            assert!(undo.undo().unwrap());
            send(&a, &b);
        }
        assert_eq!(
            delta(&a),
            json!([
                { "insert": "a" },
                { "insert": "b", "attributes": { "color": "yellow" } },
                { "insert": "c", "attributes": { "color": "red" } },
            ])
        );
        assert_eq!(delta(&a), delta(&b));
        for _ in 0..4 {
            assert!(undo.redo().unwrap());
            send(&a, &b);
        }
        assert_eq!(delta(&a), end);
        assert_eq!(delta(&a), delta(&b));
    }
}

/// Undoing A's red on ab restores B's red on b. Redoing A's red
/// changes the writer back, which lets A redo the yellow or the clear.
#[test]
fn redo_after_equal_colors_restores_the_writer() {
    for clear in [false, true] {
        let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "ab");
        let mut undo = undo_mgr(&a);
        let t = a.get_text("text");
        b.get_text("text").mark(1..2, "color", "red").unwrap();
        b.commit();
        send(&b, &a);
        let theirs = delta(&a);
        t.mark(0..2, "color", "red").unwrap();
        a.commit();
        send(&a, &b);
        let ours = delta(&a);
        if clear {
            t.unmark(1..2, "color").unwrap();
        } else {
            t.mark(1..2, "color", "yellow").unwrap();
        }
        a.commit();
        send(&a, &b);
        let end = delta(&a);

        for _ in 0..2 {
            for (redo, expected) in [
                (false, &ours),
                (false, &theirs),
                (true, &ours),
                (true, &end),
            ] {
                assert!(if redo { undo.redo() } else { undo.undo() }.unwrap());
                assert_eq!(&delta(&a), expected);
                send(&a, &b);
                assert_eq!(&delta(&b), expected);
            }
        }
    }
}

/// A later explicit local edit can have the same value and peer as the
/// original step. Only a recorded restore links it back to that step.
#[test]
fn undo_keeps_an_untracked_same_color_on_a_remote_insert() {
    for pause in [false, true] {
        let (a, b) = styled_text_pair(1, 2, "color", ExpandType::None, "ac");
        let mut undo = undo_mgr(&a);
        undo.add_exclude_origin_prefix("sys:");
        let text = a.get_text("text");
        text.mark(0..2, "color", "red").unwrap();
        a.commit();
        send(&a, &b);
        b.get_text("text").insert(1, "b").unwrap();
        b.commit();
        send(&b, &a);

        if pause {
            undo.pause();
        }
        for color in ["green", "red"] {
            text.mark(1..2, "color", color).unwrap();
            if pause {
                a.commit();
            } else {
                a.commit_with(loro::CommitOptions::new().origin("sys:format"));
            }
        }
        if pause {
            undo.resume();
        }

        assert!(undo.undo().unwrap());
        let expected = json!([
            { "insert": "a" },
            { "insert": "b", "attributes": { "color": "red" } },
            { "insert": "c" }
        ]);
        assert_eq!(delta(&a), expected);
        send(&a, &b);
        assert_eq!(delta(&b), expected);
    }
}

/// Resetting a local mark within one step has no new author to restore.
#[test]
fn undo_of_same_writer_and_value_skips_the_redundant_mark() {
    let a = styled_doc(1, "color", ExpandType::None);
    let t = a.get_text("text");
    t.insert(0, "ab").unwrap();
    t.mark(0..2, "color", "red").unwrap();
    a.commit();
    let mut undo = undo_mgr(&a);
    t.mark(0..1, "color", "blue").unwrap();
    t.mark(0..1, "color", "red").unwrap();
    a.commit();
    let vv = a.oplog_vv();
    assert!(!undo.undo().unwrap());
    assert_eq!(a.oplog_vv(), vv);
}

/// A restored unmark can span both a local and a remote mark. The next
/// undo must split the range and keep the writers of the two marks apart.
#[test]
fn undo_of_a_restored_unmark_preserves_partial_remote_coverage() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "xy");
    let mut undo = undo_mgr(&a);
    let text = a.get_text("text");
    text.mark(0..2, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(1..2, "color", "yellow").unwrap();
    b.commit();
    send(&b, &a);

    text.unmark(0..2, "color").unwrap();
    a.commit();
    text.mark(0..2, "color", "blue").unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), json!([{ "insert": "xy" }]));
    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([
            { "insert": "x", "attributes": { "color": "red" } },
            { "insert": "y", "attributes": { "color": "yellow" } },
        ])
    );
    assert!(undo.undo().unwrap());
    let expected = json!([
        { "insert": "x" },
        { "insert": "y", "attributes": { "color": "yellow" } },
    ]);
    assert_eq!(delta(&a), expected);
    send(&a, &b);
    assert_eq!(delta(&b), expected);
}

/// B's concurrent yellow lost to A's green and is missing from the
/// positional inverse of green. The remaining covering ops must decide.
#[test]
fn undo_of_a_restored_style_lets_a_concurrent_loser_decide() {
    let (a, b) = styled_text_pair(2, 1, "color", ExpandType::None, "x");
    let mut undo = undo_mgr(&a);
    let text = a.get_text("text");
    text.mark(0..1, "color", "green").unwrap();
    a.commit();
    b.get_text("text").mark(0..1, "color", "yellow").unwrap();
    b.commit();
    send(&b, &a);
    let green = json!([{ "insert": "x", "attributes": { "color": "green" } }]);
    assert_eq!(delta(&a), green);

    text.mark(0..1, "color", "blue").unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), green);
    assert!(undo.undo().unwrap());
    let yellow = json!([{ "insert": "x", "attributes": { "color": "yellow" } }]);
    assert_eq!(delta(&a), yellow);
    send(&a, &b);
    assert_eq!(delta(&b), yellow);
}

/// C gave the text a base color. B clears just the middle letter after
/// A colors the whole text. Multiple overlapping local writes on top of
/// the clear must not make an older undo bring C's color back there.
#[test]
fn repeated_undo_redo_keeps_a_collaborators_partial_clear() {
    let c = styled_doc(3, "color", ExpandType::Both);
    c.get_text("text").insert(0, "abc").unwrap();
    c.get_text("text").mark(0..3, "color", "G").unwrap();
    c.commit();
    let a = styled_doc(1, "color", ExpandType::Both);
    let b = styled_doc(2, "color", ExpandType::Both);
    send(&c, &a);
    let mut undo = undo_mgr(&a);
    let text = a.get_text("text");
    text.mark(0..3, "color", "R").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").unmark(1..2, "color").unwrap();
    b.commit();
    send(&b, &a);

    for (range, color) in [(0..2, "X"), (1..3, "Y"), (1..2, "Z")] {
        text.mark(range, "color", color).unwrap();
        a.commit();
    }

    let colors = || {
        let mut out = String::new();
        for run in delta(&a).as_array().unwrap() {
            let color = run["attributes"]["color"].as_str().unwrap_or("_");
            out.push_str(&color.repeat(run["insert"].as_str().unwrap().len()));
        }
        out
    };
    for _ in 0..3 {
        for expected in ["XYY", "XXR", "R_R", "G_G"] {
            assert!(undo.undo().unwrap());
            assert_eq!(colors(), expected);
        }
        send(&a, &b);
        assert_eq!(delta(&a), delta(&b));
        for expected in ["R_R", "XXR", "XYY", "XZY"] {
            assert!(undo.redo().unwrap());
            assert_eq!(colors(), expected);
        }
    }
}

/// Repeatedly restoring B's expandable mark should not evict A's oldest
/// step. A late insertion can still land inside one of the covered marks.
#[test]
fn repeated_style_restores_keep_a_late_insert_under_a_small_undo_budget() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::Both, "ab");
    let mut undo = undo_mgr(&a);
    undo.set_max_undo_bytes(8 * 1024);
    let text = a.get_text("text");
    text.mark(0..2, "color", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(0..1, "color", "yellow").unwrap();
    b.commit();
    send(&b, &a);
    for color in ["green", "blue"] {
        text.mark(0..1, "color", color).unwrap();
        a.commit();
    }

    for round in 0..64 {
        assert!(undo.undo().unwrap());
        assert!(undo.undo().unwrap());
        if round == 3 {
            send(&a, &b);
            b.get_text("text").insert(1, "x").unwrap();
            b.commit();
        }
        assert!(undo.redo().unwrap());
        assert!(undo.redo().unwrap());
        assert_eq!(undo.undo_count(), 3, "lost the red step in round {round}");
    }

    assert!(undo.undo().unwrap());
    assert!(undo.undo().unwrap());
    send(&b, &a);
    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([
            { "insert": "ax", "attributes": { "color": "yellow" } },
            { "insert": "b" },
        ])
    );
    send(&a, &b);
    assert_eq!(delta(&a), delta(&b));
}

/// Adjacent ranges that an undo writes back to the same value from different
/// peers' ops stay separate writes, each with its own writer: A marks `x`
/// blue, B marks `y` blue, A marks `xy` red. The first undo brings both blues
/// back; the second removes only A's blue.
#[test]
fn undo_keeps_writers_of_adjacent_restored_styles_apart() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::None, "xy");
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..1, "color", "blue").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(1..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();

    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "blue" } }])
    );
    assert!(undo.undo().unwrap());
    let expected = json!([
        { "insert": "x" },
        { "insert": "y", "attributes": { "color": "blue" } },
    ]);
    assert_eq!(delta(&a), expected);
    send(&a, &b);
    assert_eq!(delta(&b), expected);
}

/// Redo brings back this peer's own write that its undo removed, although the
/// undo wrote another peer's value back: B blue, A red, A undo (blue), A redo
/// (red).
#[test]
fn redo_reapplies_own_style_over_a_value_its_undo_restored() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "xy");
    b.get_text("text").mark(0..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();

    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "blue" } }])
    );
    assert!(undo.redo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "red" } }])
    );
}

/// ... unless the other peer wrote again after the undo: then redo keeps theirs.
#[test]
fn redo_keeps_a_style_another_peer_wrote_after_the_undo() {
    let (a, b) = styled_text_pair(1, 2, "color", ExpandType::After, "xy");
    b.get_text("text").mark(0..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    send(&a, &b);
    b.get_text("text").mark(0..2, "color", "green").unwrap();
    b.commit();
    send(&b, &a);

    undo.redo().unwrap();
    let green = json!([{ "insert": "xy", "attributes": { "color": "green" } }]);
    assert_eq!(delta(&a), green);
    send(&a, &b);
    assert_eq!(delta(&b), green);
}

fn child_text(doc: &LoroDoc) -> loro::LoroText {
    map_child_text(&doc.get_map("m"), "t")
}

/// A text an earlier undo recreated (a new container, `container_remap`) is
/// checked as it is now: A's older undo leaves the blue B wrote on the copy.
#[test]
fn undo_on_a_recreated_text_keeps_a_style_written_on_the_copy() {
    let a = styled_doc(1, "color", ExpandType::After);
    let b = styled_doc(2, "color", ExpandType::After);
    let mut undo = undo_mgr(&a);
    let text = a
        .get_map("m")
        .insert_container("t", loro::LoroText::new())
        .unwrap();
    text.insert(0, "xy").unwrap();
    a.commit();
    child_text(&a).mark(0..2, "color", "red").unwrap();
    a.commit();
    a.get_map("m").delete("t").unwrap();
    a.commit();
    // Brings the text back as a new container.
    assert!(undo.undo().unwrap());
    assert_eq!(
        child_text(&a).get_richtext_value().to_json_value(),
        json!([{ "insert": "xy", "attributes": { "color": "red" } }])
    );
    send(&a, &b);
    child_text(&b).mark(0..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);

    // Undo A's red: it was written on the old container; the copy's color is
    // B's now.
    undo.undo().unwrap();
    let blue = json!([{ "insert": "xy", "attributes": { "color": "blue" } }]);
    assert_eq!(child_text(&a).get_richtext_value().to_json_value(), blue);
    send(&a, &b);
    assert_eq!(child_text(&b).get_richtext_value().to_json_value(), blue);
}

/// Undo removes this peer's winning write and the remaining writes decide: A
/// marks red while B concurrently marks blue, red wins (same lamport, higher
/// peer); undoing red shows B's blue, not the text before red.
#[test]
fn undo_lets_a_concurrent_losing_style_decide() {
    let (a, b) = styled_text_pair(2, 1, "color", ExpandType::After, "xy");
    let mut undo = undo_mgr(&a);
    a.get_text("text").mark(0..2, "color", "red").unwrap();
    a.commit();
    b.get_text("text").mark(0..2, "color", "blue").unwrap();
    b.commit();
    send(&b, &a);
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "red" } }])
    );

    assert!(undo.undo().unwrap());
    let blue = json!([{ "insert": "xy", "attributes": { "color": "blue" } }]);
    assert_eq!(delta(&a), blue);
    send(&a, &b);
    assert_eq!(delta(&b), blue);
    assert!(undo.redo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "xy", "attributes": { "color": "red" } }])
    );
}

fn pq_doc(peer_id: u64) -> LoroDoc {
    pq_doc_with_expansion(peer_id, ExpandType::None, ExpandType::None)
}

fn pq_doc_with_expansion(peer_id: u64, p: ExpandType, q: ExpandType) -> LoroDoc {
    let doc = peer(peer_id);
    let mut styles = StyleConfigMap::new();
    styles.insert("p".into(), StyleConfig::new().expand(p));
    styles.insert("q".into(), StyleConfig::new().expand(q));
    doc.config_text_style(styles);
    doc
}

/// The style keys of the mark ops written after `before`.
fn marked_keys(doc: &LoroDoc, before: &loro::VersionVector) -> Vec<String> {
    let json =
        serde_json::to_value(doc.export_json_updates(before, &doc.oplog_vv()).unwrap()).unwrap();
    json["changes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|change| change["ops"].as_array().unwrap())
        .filter_map(|op| op["content"]["style_key"].as_str().map(String::from))
        .collect()
}

/// #1447: undoing `q` must not write `p` again where the ranges share a
/// boundary.
#[test]
fn undo_of_one_style_does_not_rewrite_another() {
    for (p, q) in [(2..3, 2..3), (2..4, 2..3), (1..3, 2..3)] {
        let doc = pq_doc(1);
        let text = doc.get_text("text");
        text.insert(0, "ab\ncd").unwrap();
        text.mark(p.clone(), "p", true).unwrap();
        doc.commit();
        let mut undo = undo_mgr(&doc);
        text.mark(q.clone(), "q", true).unwrap();
        doc.commit();

        let before = doc.oplog_vv();
        assert!(undo.undo().unwrap());
        assert_eq!(marked_keys(&doc, &before), ["q"], "undo, p={p:?} q={q:?}");
        let before = doc.oplog_vv();
        assert!(undo.redo().unwrap());
        assert_eq!(marked_keys(&doc, &before), ["q"], "redo, p={p:?} q={q:?}");
    }
}

/// #1447: a collaborator's text restored next to `p` must not take it.
#[test]
fn undo_of_one_style_does_not_spread_another_to_concurrent_text() {
    for seeded_by_a in [true, false] {
        for (id_a, id_b) in [(1, 2), (2, 1)] {
            let (a, b) = (pq_doc(id_a), pq_doc(id_b));
            let seed = if seeded_by_a { &a } else { &b };
            seed.get_text("text").insert(0, "ab\ncd").unwrap();
            seed.get_text("text").mark(2..3, "p", true).unwrap();
            seed.commit();
            send(&a, &b);
            send(&b, &a);
            let mut undo_a = undo_mgr(&a);
            let mut undo_b = undo_mgr(&b);

            a.get_text("text").delete(3, 1).unwrap();
            a.get_text("text").insert(3, "C").unwrap();
            a.commit();
            b.get_text("text").mark(2..3, "q", true).unwrap();
            b.commit();
            send(&a, &b);
            send(&b, &a);
            assert!(undo_a.undo().unwrap());
            assert!(undo_b.undo().unwrap());
            send(&a, &b);
            send(&b, &a);

            let expected = json!([
                { "insert": "ab" },
                { "insert": "\n", "attributes": { "p": true } },
                { "insert": "cd" },
            ]);
            assert_eq!(
                delta(&a),
                expected,
                "seeded_by_a={seeded_by_a} A={id_a} B={id_b}"
            );
            assert_eq!(
                delta(&b),
                expected,
                "seeded_by_a={seeded_by_a} A={id_a} B={id_b}"
            );
        }
    }
}

#[test]
fn undo_unmark_restores_a_reinserted_suffix_without_rewriting_another_style() {
    let doc = pq_doc(1);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    text.mark(0..2, "p", true).unwrap();
    doc.commit();
    let initial = delta(&doc);
    let mut undo = undo_mgr(&doc);
    text.unmark(0..2, "p").unwrap();
    doc.commit();
    text.delete(1, 1).unwrap();
    doc.commit();
    text.mark(0..1, "q", true).unwrap();
    doc.commit();

    let before = doc.oplog_vv();
    assert!(undo.undo().unwrap());
    assert_eq!(marked_keys(&doc, &before), ["q"]);
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&doc), json!([{ "insert": "ab" }]));
    // The new b is inside the unmark but outside the original p mark.
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&doc), initial);
}

#[test]
fn undo_extending_a_mark_keeps_the_reinserted_part_already_styled() {
    let doc = pq_doc_with_expansion(1, ExpandType::After, ExpandType::None);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    text.mark(1..2, "p", true).unwrap();
    doc.commit();
    let mut states = vec![delta(&doc)];
    let undo = undo_mgr(&doc);
    text.mark(0..2, "p", true).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.delete(1, 1).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.mark(0..1, "q", true).unwrap();
    doc.commit();
    states.push(delta(&doc));
    check_two_cycles(&doc, undo, &states);
}

#[test]
fn a_redone_mark_does_not_claim_an_adjacent_reinserted_run() {
    let doc = peer(1);
    let mut styles = StyleConfigMap::new();
    for key in ["p", "q", "r"] {
        styles.insert(key.into(), StyleConfig::new().expand(ExpandType::None));
    }
    doc.config_text_style(styles);
    let text = doc.get_text("text");
    text.insert(0, "a😀bc").unwrap();
    text.mark(1..2, "p", "red").unwrap();
    text.mark(2..4, "p", "blue").unwrap();
    text.mark(0..2, "q", true).unwrap();
    doc.commit();
    let mut states = vec![delta(&doc)];
    let undo = undo_mgr(&doc);
    text.mark(0..4, "p", "blue").unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.delete(1, 3).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.mark(0..1, "r", true).unwrap();
    doc.commit();
    states.push(delta(&doc));
    // Redo only recolors a😀. Undoing it must leave the blue on bc.
    check_two_cycles(&doc, undo, &states);
}

#[test]
fn undo_keeps_the_writer_of_a_style_restored_on_reinserted_text() {
    for unmark in [false, true] {
        let (a, b) = (pq_doc(1), pq_doc(2));
        let text = a.get_text("text");
        text.insert(0, "ab").unwrap();
        a.commit();
        let mut undo = undo_mgr(&a);
        text.mark(0..2, "p", "red").unwrap();
        a.commit();
        send(&a, &b);
        b.get_text("text").mark(1..2, "p", "blue").unwrap();
        b.commit();
        send(&b, &a);
        let mixed = delta(&a);
        if unmark {
            text.unmark(0..2, "p").unwrap();
        } else {
            text.mark(0..2, "p", "green").unwrap();
        }
        a.commit();
        text.delete(1, 1).unwrap();
        a.commit();
        text.mark(0..1, "q", true).unwrap();
        a.commit();

        assert!(undo.undo().unwrap());
        assert!(undo.undo().unwrap());
        assert!(undo.undo().unwrap());
        assert_eq!(delta(&a), mixed);
        // A may undo the red on a. The blue on the new b still belongs to B.
        assert!(undo.undo().unwrap());
        assert_eq!(
            delta(&a),
            json!([{ "insert": "a" }, { "insert": "b", "attributes": { "p": "blue" } }])
        );
        send(&a, &b);
        assert_eq!(delta(&b), delta(&a));
    }
}

#[test]
fn undo_on_a_reinserted_character_keeps_a_shifted_remote_overwrite() {
    let (a, b) = styled_text_pair(1, 2, "p", ExpandType::None, "ab");
    let text = a.get_text("text");
    let mut undo = undo_mgr(&a);
    text.mark(0..2, "p", "red").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(1..2, "p", "blue").unwrap();
    b.commit();
    send(&b, &a);
    text.delete(1, 1).unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    send(&a, &b);
    b.get_text("text").insert(0, "🐈").unwrap();
    b.commit();
    send(&b, &a);
    let shifted = delta(&a);
    assert!(undo.undo().unwrap());
    assert_eq!(
        delta(&a),
        json!([{ "insert": "🐈a" }, { "insert": "b", "attributes": { "p": "blue" } }])
    );
    assert!(undo.redo().unwrap());
    assert_eq!(delta(&a), shifted);
}

#[test]
fn repeated_undo_of_a_mark_on_reinserted_text() {
    let doc = pq_doc_with_expansion(1, ExpandType::None, ExpandType::Before);
    let text = doc.get_text("text");
    text.insert(0, "ab").unwrap();
    doc.commit();
    let undo = undo_mgr(&doc);
    let mut states = vec![delta(&doc)];
    text.mark(1..2, "q", true).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.mark(0..2, "p", true).unwrap();
    doc.commit();
    states.push(delta(&doc));
    text.delete(1, 1).unwrap();
    doc.commit();
    states.push(delta(&doc));
    check_two_cycles(&doc, undo, &states);
}

fn check_two_cycles(doc: &LoroDoc, mut undo: loro::UndoManager, states: &[serde_json::Value]) {
    for _ in 0..2 {
        for expected in states.iter().rev().skip(1) {
            assert!(undo.undo().unwrap());
            assert_eq!(&delta(doc), expected);
        }
        for expected in states.iter().skip(1) {
            assert!(undo.redo().unwrap());
            assert_eq!(&delta(doc), expected);
        }
    }
}

/// Pausing or excluding an origin skips recording a step. It does not turn
/// the local style into another peer's write on the restored character.
#[test]
fn undo_of_a_mark_treats_a_later_local_style_the_same_on_restored_chars() {
    for paused in [false, true] {
        for deleted in [1, 2] {
            let doc = pq_doc(1);
            let text = doc.get_text("text");
            text.insert(0, "#ab#").unwrap();
            doc.commit();
            let plain = delta(&doc);
            let mut undo = undo_mgr(&doc);
            undo.add_exclude_origin_prefix("sys");
            text.mark(1..3, "p", "red").unwrap();
            doc.commit();
            let red = delta(&doc);
            text.delete(deleted, 1).unwrap();
            doc.commit();
            assert!(undo.undo().unwrap());
            assert_eq!(delta(&doc), red);

            if paused {
                undo.pause();
            }
            text.mark(1..3, "p", "blue").unwrap();
            if !paused {
                doc.set_next_commit_origin("sys:style");
            }
            doc.commit();
            if paused {
                undo.resume();
            }
            let blue = delta(&doc);
            for _ in 0..2 {
                assert!(undo.undo().unwrap());
                assert_eq!(delta(&doc), plain, "paused={paused} deleted={deleted}");
                assert!(undo.redo().unwrap());
                assert_eq!(delta(&doc), blue);
            }
        }
    }
}

#[test]
fn undo_of_a_mark_keeps_a_later_remote_style_on_original_and_restored_chars() {
    let (a, b) = styled_text_pair(1, 2, "p", ExpandType::None, "#ab#");
    let text = a.get_text("text");
    let mut undo = undo_mgr(&a);
    text.mark(1..3, "p", "red").unwrap();
    a.commit();
    text.delete(2, 1).unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    send(&a, &b);
    b.get_text("text").mark(1..3, "p", "blue").unwrap();
    b.commit();
    send(&b, &a);
    let blue = delta(&b);
    undo.undo().unwrap();
    assert_eq!(delta(&a), blue);
    send(&a, &b);
    assert_eq!(delta(&b), blue);
}

/// The unrecorded unmark follows both characters across a deletion undo.
/// B's later color on one character still wins after a positional shift.
#[test]
fn undo_after_an_excluded_unmark_and_reinsertion_keeps_a_remote_overwrite() {
    let (a, b) = (pq_doc(1), pq_doc(2));
    let text = a.get_text("text");
    text.insert(0, "ab").unwrap();
    text.mark(0..2, "p", "green").unwrap();
    a.commit();
    let mut undo = undo_mgr(&a);
    undo.add_exclude_origin_prefix("sys");
    undo.group_start().unwrap();
    text.mark(0..2, "q", true).unwrap();
    a.commit();
    text.mark(0..2, "p", "red").unwrap();
    a.commit();
    undo.group_end();

    text.unmark(0..2, "p").unwrap();
    a.set_next_commit_origin("sys:style");
    a.commit();
    send(&a, &b);
    b.get_text("text").mark(1..2, "p", "blue").unwrap();
    b.commit();
    send(&b, &a);

    let before = delta(&a);
    text.delete(0, 2).unwrap();
    a.commit();
    assert!(undo.undo().unwrap());
    assert_eq!(delta(&a), before);
    send(&a, &b);
    b.get_text("text").insert(0, "🐈").unwrap();
    b.commit();
    send(&b, &a);

    let shifted = delta(&a);
    for _ in 0..2 {
        assert!(undo.undo().unwrap());
        assert_eq!(
            delta(&a),
            json!([
                { "insert": "🐈" },
                { "insert": "a", "attributes": { "p": "green" } },
                { "insert": "b", "attributes": { "p": "blue" } },
            ])
        );
        assert!(undo.redo().unwrap());
        assert_eq!(delta(&a), shifted);
    }
    send(&a, &b);
    assert_eq!(delta(&b), shifted);
}

/// B's two marks arrive together. The final color can match either A's
/// skipped mark or A's original step. In the delayed case the old position
/// already holds the next letter when the manager catches up.
#[test]
fn skipped_local_style_does_not_claim_a_matching_remote_color_after_catch_up() {
    // When only b was blue, its replacement can fall inside A's red
    // mark. The original green may belong to a third collaborator.
    for (delayed, color, skipped, other) in [
        (false, "blue", 0..3, false),
        (true, "blue", 0..3, false),
        (false, "red", 0..3, false),
        (true, "red", 0..3, false),
        (false, "red", 1..2, false),
        (true, "red", 1..2, true),
        (false, "red", 0..1, true),
    ] {
        let (a, b) = (pq_doc(1), pq_doc(2));
        let text = a.get_text("text");
        text.insert(0, "abc").unwrap();
        a.commit();
        if other {
            let c = pq_doc(3);
            send(&a, &c);
            c.get_text("text").mark(0..3, "p", "green").unwrap();
            c.commit();
            send(&c, &a);
        } else {
            text.mark(0..3, "p", "green").unwrap();
            a.commit();
        }
        let mut undo = undo_mgr(&a);
        text.mark(0..3, "p", "red").unwrap();
        a.commit();
        undo.pause();
        text.mark(skipped, "p", "blue").unwrap();
        a.commit();
        undo.resume();
        send(&a, &b);
        b.get_text("text").mark(1..2, "p", "yellow").unwrap();
        b.commit();
        b.get_text("text").mark(1..2, "p", color).unwrap();
        b.commit();

        if delayed {
            undo.pause();
            a.detach();
        }
        send(&b, &a);
        if delayed {
            a.try_attach().unwrap();
        }
        let before = delta(&a);
        text.delete(1, 1).unwrap();
        if delayed {
            undo.resume();
        }
        a.commit();
        assert!(undo.undo().unwrap());
        assert_eq!(delta(&a), before);
        assert!(undo.undo().unwrap());
        assert_eq!(
            delta(&a),
            json!([
                { "insert": "a", "attributes": { "p": "green" } },
                { "insert": "b", "attributes": { "p": color } },
                { "insert": "c", "attributes": { "p": "green" } },
            ])
        );
        assert!(undo.redo().unwrap());
        assert_eq!(delta(&a), before);
    }
}

/// A checkout reports p alongside q. Only the group that also changed
/// p on b may undo the later local color there.
#[test]
fn undo_keeps_a_skipped_style_outside_the_range_it_changed() {
    for grouped in [false, true] {
        for paused in [false, true] {
            let doc = pq_doc(1);
            let text = doc.get_text("text");
            text.insert(0, "ab").unwrap();
            text.mark(0..2, "p", "green").unwrap();
            doc.commit();
            let mut undo = undo_mgr(&doc);
            undo.add_exclude_origin_prefix("sys");
            if grouped {
                undo.group_start().unwrap();
                text.mark(1..2, "p", "red").unwrap();
                doc.commit();
            }
            text.mark(0..2, "q", true).unwrap();
            doc.commit();
            if grouped {
                undo.group_end();
            }
            if paused {
                undo.pause();
            }
            text.mark(0..2, "p", "blue").unwrap();
            if !paused {
                doc.set_next_commit_origin("sys:paint");
            }
            doc.commit();
            if paused {
                undo.resume();
            }

            let blue = delta(&doc);
            if grouped {
                text.delete(0, 1).unwrap();
                doc.commit();
                assert!(undo.undo().unwrap());
                assert_eq!(delta(&doc), blue);
            }
            let expected = if grouped {
                json!([
                    {"insert":"a","attributes":{"p":"blue"}},
                    {"insert":"b","attributes":{"p":"green"}}
                ])
            } else {
                json!([{"insert":"ab","attributes":{"p":"blue"}}])
            };
            check_two_cycles(&doc, undo, &[expected, blue]);
        }
    }
}
