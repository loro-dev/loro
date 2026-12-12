use loro::{ExportMode, LoroDoc, LoroText, LoroValue, TextDelta};

fn doc_with_emoji() -> (LoroDoc, LoroText) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let text = doc.get_text("t");
    // UTF-16: 'a' = 0, '😀' = 1..3, 'b' = 3. UTF-8: 'a' = 0, '😀' = 1..5, 'b' = 5.
    text.insert(0, "a😀b\n").unwrap();
    doc.commit();
    (doc, text)
}

fn bold_attr<M: FromIterator<(String, LoroValue)>>() -> M {
    [("bold".to_string(), LoroValue::Bool(true))]
        .into_iter()
        .collect()
}

#[test]
fn mark_utf16_inside_surrogate_pair_snaps_to_code_point_boundaries() {
    let (a, text) = doc_with_emoji();
    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::all_updates()).unwrap())
        .unwrap();

    // start=2 is mid-'😀' (1..3); rounds down to 1 -> marks "😀"
    text.mark_utf16(2..3, "bold", true).unwrap();
    a.commit();
    assert_eq!(
        text.to_delta(),
        vec![
            TextDelta::Insert {
                insert: "a".into(),
                attributes: None,
            },
            TextDelta::Insert {
                insert: "😀".into(),
                attributes: Some(bold_attr()),
            },
            TextDelta::Insert {
                insert: "b\n".into(),
                attributes: None,
            },
        ]
    );
    b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
        .unwrap();
    assert_eq!(a.get_deep_value(), b.get_deep_value());

    // unmark with mid-'😀' start rounds down to 1 -> clears bold on "😀"
    text.unmark_utf16(2..3, "bold").unwrap();
    a.commit();
    assert_eq!(
        text.to_delta(),
        vec![TextDelta::Insert {
            insert: "a😀b\n".into(),
            attributes: None,
        }]
    );

    // end=2 is mid-'😀' (1..3); rounds up to 3 -> marks "a😀"
    text.mark_utf16(0..2, "bold", true).unwrap();
    a.commit();
    assert_eq!(
        text.to_delta(),
        vec![
            TextDelta::Insert {
                insert: "a😀".into(),
                attributes: Some(bold_attr()),
            },
            TextDelta::Insert {
                insert: "b\n".into(),
                attributes: None,
            },
        ]
    );
    b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
        .unwrap();
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}

#[test]
fn mark_utf16_zero_to_one_on_leading_emoji_snaps_to_full_emoji() {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let text = doc.get_text("t");
    text.insert(0, "😀😀").unwrap();
    // Matches mergeable.test.ts: mark(0..1) on leading emoji rounds end up to 2.
    text.mark_utf16(0..1, "bold", true).unwrap();
    doc.commit();

    assert_eq!(
        text.to_delta(),
        vec![
            TextDelta::Insert {
                insert: "😀".into(),
                attributes: Some(bold_attr()),
            },
            TextDelta::Insert {
                insert: "😀".into(),
                attributes: None,
            },
        ]
    );

    let peer = LoroDoc::new();
    peer.import(&doc.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(peer.get_text("t").to_delta(), text.to_delta());
}

#[test]
fn mark_utf8_inside_code_point_snaps_to_code_point_boundaries() {
    let (a, text) = doc_with_emoji();
    // Both ends inside '😀' (UTF-8 bytes 1..5): 2..4 snaps to 1..5.
    text.mark_utf8(2..4, "bold", true).unwrap();
    a.commit();
    assert_eq!(
        text.to_delta(),
        vec![
            TextDelta::Insert {
                insert: "a".into(),
                attributes: None,
            },
            TextDelta::Insert {
                insert: "😀".into(),
                attributes: Some(bold_attr()),
            },
            TextDelta::Insert {
                insert: "b\n".into(),
                attributes: None,
            },
        ]
    );

    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    assert_eq!(b.get_text("t").to_delta(), text.to_delta());
}

#[test]
fn detached_mark_utf16_inside_surrogate_pair_snaps_to_code_point_boundaries() {
    let text = LoroText::new();
    text.insert(0, "a😀b").unwrap();
    text.mark_utf16(2..3, "bold", true).unwrap();
    assert_eq!(
        text.to_delta(),
        vec![
            TextDelta::Insert {
                insert: "a".into(),
                attributes: None,
            },
            TextDelta::Insert {
                insert: "😀".into(),
                attributes: Some(bold_attr()),
            },
            TextDelta::Insert {
                insert: "b".into(),
                attributes: None,
            },
        ]
    );
}
