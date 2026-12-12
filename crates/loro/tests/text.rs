mod common;

use common::{attrs, peer, sync, td_ins};
use loro::cursor::PosType;
use loro::{ExpandType, LoroDoc, StyleConfig, StyleConfigMap, TextDelta};

// Convert a Unicode scalar index into a byte offset.
fn byte_pos(s: &str, char_index: usize) -> usize {
    s.char_indices()
        .nth(char_index)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

// Convert a Unicode scalar index into a UTF-16 code unit offset.
fn utf16_pos(s: &str, char_index: usize) -> usize {
    s.chars().take(char_index).map(|c| c.len_utf16()).sum()
}

fn seg(text: &str, keys: &[&'static str]) -> TextDelta {
    let style = (!keys.is_empty()).then(|| attrs(keys.iter().map(|&k| (k, true.into()))));
    td_ins(text, style)
}

#[test]
fn deleting_near_end_keeps_a_peers_adjacent_insert_and_cursor() {
    use loro::{cursor::Side, UndoManager};

    let doc = peer(1);
    let text = doc.get_text("text");
    let original = "a😀中é𝄞z";
    text.insert(0, original).unwrap();
    doc.commit();
    let other = doc.fork();
    other.set_peer_id(2).unwrap();
    let cursor = text.get_cursor(5, Side::Middle).unwrap(); // z
    let mut undo = UndoManager::new(&doc);

    let start = utf16_pos(original, 4); // 𝄞
    assert!(text.delete_utf16(start + 1, 1).is_err());
    assert!(text.delete_utf8(byte_pos(original, 4) + 1, 1).is_err());
    assert_eq!(text.to_string(), original);
    text.delete_utf16(start, 2).unwrap();
    doc.commit();
    other.get_text("text").insert(5, "!").unwrap();
    other.commit();

    sync(&doc, &other);
    assert_eq!(text.to_string(), "a😀中é!z");
    assert_eq!(other.get_text("text").to_string(), text.to_string());
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 5);
    assert!(undo.undo().unwrap());
    assert_eq!(text.to_string(), "a😀中é𝄞!z");
    assert!(undo.redo().unwrap());
    assert_eq!(text.to_string(), "a😀中é!z");
}

// Regression guard for the second O(n^2) bug: when a subscriber is attached and
// many edits to the same container accumulate in one event batch, `diffs_to_event`
// used to clone the growing accumulated diff on every compose. The fix composes in
// place; this test pins that the resulting event still reflects the final text.
#[test]
fn batched_same_container_edits_emit_correct_event() {
    use std::sync::{Arc, Mutex};

    let doc = LoroDoc::new();
    let last_text = Arc::new(Mutex::new(String::new()));
    let captured = last_text.clone();
    let _sub = doc.subscribe_root(Arc::new(move |e| {
        for container in e.events {
            if let loro::event::Diff::Text(deltas) = &container.diff {
                let mut s = String::new();
                for d in deltas {
                    if let TextDelta::Insert { insert, .. } = d {
                        s.push_str(insert);
                    }
                }
                *captured.lock().unwrap() = s;
            }
        }
    }));

    let text = doc.get_text("text");
    // Many non-adjacent inserts in one batch => many same-container fragments
    // that must be composed correctly into a single event.
    let mut seed: u64 = 1;
    let mut expected = String::new();
    for i in 0..400 {
        let len = text.len_unicode();
        seed = (seed.wrapping_mul(1103515245).wrapping_add(12345)) & 0x7fffffff;
        let pos = (seed as usize) % (len + 1);
        let ch = (b'a' + (i % 26) as u8) as char;
        text.insert(pos, &ch.to_string()).unwrap();
        expected.insert(byte_pos(&expected, pos), ch);
    }
    doc.commit();

    assert_eq!(text.to_string(), expected);
    // The event's reconstructed insert content must equal the final document.
    assert_eq!(*last_text.lock().unwrap(), expected);
}

// Regression guard for the O(n^2) text-edit perf bug: `convert_pos` must map
// every coordinate pair correctly via the O(log n) cursor path. We check the
// result against a reference computed directly from the prefix string for a
// mix of ASCII, multi-byte, and surrogate-pair characters.
#[test]
fn convert_pos_matches_prefix_reference_all_coords() {
    let content = "A😀B汉ñC🎉De";
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, content).unwrap();

    let chars: Vec<char> = content.chars().collect();
    let unicode_len = chars.len();

    // Reference prefix lengths keyed by unicode position.
    let mut uni_to_utf16 = Vec::with_capacity(unicode_len + 1);
    let mut uni_to_bytes = Vec::with_capacity(unicode_len + 1);
    let (mut u16acc, mut byteacc) = (0usize, 0usize);
    uni_to_utf16.push(u16acc);
    uni_to_bytes.push(byteacc);
    for ch in &chars {
        u16acc += ch.len_utf16();
        byteacc += ch.len_utf8();
        uni_to_utf16.push(u16acc);
        uni_to_bytes.push(byteacc);
    }

    for u in 0..=unicode_len {
        let utf16 = uni_to_utf16[u];
        let bytes = uni_to_bytes[u];
        assert_eq!(
            text.convert_pos(u, PosType::Unicode, PosType::Utf16),
            Some(utf16),
            "unicode {u} -> utf16"
        );
        assert_eq!(
            text.convert_pos(u, PosType::Unicode, PosType::Bytes),
            Some(bytes),
            "unicode {u} -> bytes"
        );
        assert_eq!(
            text.convert_pos(utf16, PosType::Utf16, PosType::Unicode),
            Some(u),
            "utf16 {utf16} -> unicode"
        );
        assert_eq!(
            text.convert_pos(bytes, PosType::Bytes, PosType::Unicode),
            Some(u),
            "bytes {bytes} -> unicode"
        );
        assert_eq!(
            text.convert_pos(bytes, PosType::Bytes, PosType::Utf16),
            Some(utf16),
            "bytes {bytes} -> utf16"
        );
        assert_eq!(
            text.convert_pos(utf16, PosType::Utf16, PosType::Bytes),
            Some(bytes),
            "utf16 {utf16} -> bytes"
        );
    }

    // Positions inside a surrogate pair / multi-byte char must be rejected by
    // the editing API (boundary validation), not silently snapped.
    // 😀 is at unicode index 1; its utf16 span is [1, 3) and byte span is [1, 5).
    assert!(text.insert_utf16(2, "x").is_err());
    assert!(text.insert_utf8(2, "x").is_err());
    assert!(text.delete_utf16(2, 1).is_err());
    assert!(text.delete_utf8(2, 1).is_err());
}

#[test]
fn test_slice_delta() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "Hello world!").unwrap();
    text.mark(0..5, "bold", true).unwrap();

    assert_eq!(
        text.slice_delta(0, 12, PosType::Unicode).unwrap(),
        vec![seg("Hello", &["bold"]), seg(" world!", &[])]
    );
    assert_eq!(
        text.slice_delta(2, 8, PosType::Unicode).unwrap(),
        vec![seg("llo", &["bold"]), seg(" wo", &[])]
    );
}

#[test]
fn test_slice_delta_overlapping() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "0123456789").unwrap();
    text.mark(0..5, "bold", true).unwrap();
    text.mark(2..7, "italic", true).unwrap();

    assert_eq!(
        text.slice_delta(1, 8, PosType::Unicode).unwrap(),
        vec![
            seg("1", &["bold"]),
            seg("234", &["bold", "italic"]),
            seg("56", &["italic"]),
            seg("7", &[]),
        ]
    );
}

#[test]
fn test_slice_delta_unicode() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "你好World").unwrap();
    text.mark(0..2, "bold", true).unwrap();

    assert_eq!(
        text.slice_delta(1, 3, PosType::Unicode).unwrap(),
        vec![seg("好", &["bold"]), seg("W", &[])]
    );
}

#[test]
fn test_slice_delta_with_deletion() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "01234").unwrap();
    text.mark(0..5, "bold", true).unwrap();
    text.delete(2, 2).unwrap(); // delete "23" -> "014" (all bold)

    assert_eq!(
        text.slice_delta(0, 3, PosType::Unicode).unwrap(),
        vec![seg("014", &["bold"])]
    );
}

#[test]
fn test_slice_delta_unicode_boundaries() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "A😀B").unwrap();
    text.mark(1..2, "bold", true).unwrap();

    assert_eq!(
        text.slice_delta(0, 3, PosType::Unicode).unwrap(),
        vec![seg("A", &[]), seg("😀", &["bold"]), seg("B", &[])]
    );
}

#[test]
fn test_slice_delta_discontinuous_styles() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "AB").unwrap();
    text.mark(0..1, "bold", true).unwrap();
    text.mark(1..2, "bold", true).unwrap();

    let delta = text.slice_delta(0, 2, PosType::Unicode).unwrap();
    assert!(
        delta == vec![seg("AB", &["bold"])]
            || delta == vec![seg("A", &["bold"]), seg("B", &["bold"])],
        "Expected 1 merged or 2 bold segments, got {delta:?}"
    );
}

#[test]
fn test_slice_delta_out_of_bounds() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "A").unwrap();
    assert!(text.slice_delta(0, 2, PosType::Unicode).is_err());
}

#[test]
fn test_slice_delta_empty() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "A").unwrap();
    assert!(text.slice_delta(0, 0, PosType::Unicode).unwrap().is_empty());
}

#[test]
fn test_slice_delta_utf16_positions() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    let content = "A😀BC💡";
    text.insert(0, content).unwrap();
    let char_len = content.chars().count();
    text.mark(0..2, "bold", true).unwrap(); // A and 😀
    text.mark(4..char_len, "bold", true).unwrap(); // 💡 outside of slice
    text.mark(1..3, "underline", true).unwrap(); // 😀 and B

    let delta = text
        .slice_delta(utf16_pos(content, 1), utf16_pos(content, 4), PosType::Utf16)
        .unwrap();
    assert_eq!(
        delta,
        vec![
            seg("😀", &["bold", "underline"]),
            seg("B", &["underline"]),
            seg("C", &[]),
        ]
    );
}

#[test]
fn utf16_insert_delete_and_slice() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "A😀C").unwrap();

    text.insert_utf16(1, "B").unwrap();
    assert_eq!(text.to_string(), "AB😀C");

    let current = text.to_string();
    text.delete_utf16(utf16_pos(&current, 2), 2).unwrap();
    assert_eq!(text.to_string(), "ABC");

    assert_eq!(text.slice_utf16(1, text.len_utf16()).unwrap(), "BC");
}

#[test]
fn mark_and_unmark_utf16_ranges() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    let content = "A😀BC";
    text.insert(0, content).unwrap();

    let start = utf16_pos(content, 1);
    let end = utf16_pos(content, 3);
    text.mark_utf16(start..end, "bold", true).unwrap();

    assert_eq!(
        text.slice_delta(0, text.len_unicode(), PosType::Unicode)
            .unwrap(),
        vec![seg("A", &[]), seg("😀B", &["bold"]), seg("C", &[])]
    );

    text.unmark_utf16(start..end, "bold").unwrap();
    let delta = text
        .slice_delta(0, text.len_unicode(), PosType::Unicode)
        .unwrap();
    let mut combined = String::new();
    for segment in &delta {
        let TextDelta::Insert { insert, attributes } = segment else {
            panic!("Expected insert segment");
        };
        combined.push_str(insert);
        if let Some(attrs) = attributes {
            if let Some(v) = attrs.get("bold") {
                assert_ne!(
                    v,
                    &true.into(),
                    "expected formatting cleared, got {attrs:?}"
                );
            }
        }
    }
    assert_eq!(combined, content);
}

#[test]
fn convert_pos_across_coord_systems() {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    let content = "A😀BC";
    text.insert(0, content).unwrap();

    // Unicode -> UTF-16
    assert_eq!(
        text.convert_pos(0, PosType::Unicode, PosType::Utf16),
        Some(0)
    );
    assert_eq!(
        text.convert_pos(1, PosType::Unicode, PosType::Utf16),
        Some(1)
    );
    assert_eq!(
        text.convert_pos(2, PosType::Unicode, PosType::Utf16),
        Some(3)
    );

    // UTF-16 -> Unicode
    assert_eq!(
        text.convert_pos(3, PosType::Utf16, PosType::Unicode),
        Some(2)
    );

    // Unicode -> Bytes
    assert_eq!(
        text.convert_pos(1, PosType::Unicode, PosType::Bytes),
        Some(byte_pos(content, 1))
    );

    // Out of bounds yields None
    assert_eq!(text.convert_pos(10, PosType::Unicode, PosType::Utf16), None);
}

#[test]
fn test_slice_delta_bytes_with_mixed_attributes() {
    let doc = LoroDoc::new();
    let mut styles = StyleConfigMap::default_rich_text_config();
    styles.insert(
        "script".into(),
        StyleConfig {
            expand: ExpandType::After,
        },
    );
    doc.config_text_style(styles);
    let text = doc.get_text("text");
    let content = "Rä😀汉字Z";
    text.insert(0, content).unwrap();
    let char_len = content.chars().count();
    text.mark(0..3, "bold", true).unwrap(); // R, ä, 😀
    text.mark(4..char_len, "bold", true).unwrap(); // 字 and beyond
    text.mark(2..4, "script", true).unwrap(); // 😀 and 汉

    let delta = text
        .slice_delta(byte_pos(content, 1), byte_pos(content, 5), PosType::Bytes)
        .unwrap();
    assert_eq!(
        delta,
        vec![
            seg("ä", &["bold"]),
            seg("😀", &["bold", "script"]),
            seg("汉", &["script"]),
            seg("字", &["bold"]),
        ]
    );
}
