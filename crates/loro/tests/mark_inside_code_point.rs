use loro::{ExportMode, LoroDoc, LoroError, LoroText};

fn doc_with_emoji() -> (LoroDoc, LoroText) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let text = doc.get_text("t");
    // UTF-16: 'a' = 0, '😀' = 1..3, 'b' = 3. UTF-8: 'a' = 0, '😀' = 1..5, 'b' = 5.
    text.insert(0, "a😀b\n").unwrap();
    doc.commit();
    (doc, text)
}

#[test]
fn mark_utf16_inside_surrogate_pair_is_rejected() {
    let (a, text) = doc_with_emoji();
    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::all_updates()).unwrap())
        .unwrap();

    assert!(matches!(
        text.mark_utf16(2..3, "bold", true),
        Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
    ));
    assert!(matches!(
        text.mark_utf16(0..2, "bold", true),
        Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
    ));
    assert!(matches!(
        text.unmark_utf16(2..3, "bold"),
        Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
    ));
    a.commit();

    // Valid boundaries still work and the update stays importable.
    text.mark_utf16(1..3, "bold", true).unwrap();
    a.commit();
    b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
        .unwrap();
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

#[test]
fn mark_utf8_inside_code_point_is_rejected() {
    let (_a, text) = doc_with_emoji();
    assert!(matches!(
        text.mark_utf8(2..5, "bold", true),
        Err(LoroError::UTF8InUnicodeCodePoint { pos: 2 })
    ));
    assert!(matches!(
        text.mark_utf8(1..3, "bold", true),
        Err(LoroError::UTF8InUnicodeCodePoint { pos: 3 })
    ));
    text.mark_utf8(1..5, "bold", true).unwrap();
}

#[test]
fn detached_mark_utf16_inside_surrogate_pair_is_rejected() {
    let text = LoroText::new();
    text.insert(0, "a😀b").unwrap();
    assert!(matches!(
        text.mark_utf16(2..3, "bold", true),
        Err(LoroError::UTF16InUnicodeCodePoint { pos: 2 })
    ));
    text.mark_utf16(1..3, "bold", true).unwrap();
}
