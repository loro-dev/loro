use crate::common::{byte_pos, peer, send, td_del, td_ins, td_ret, utf16_pos};
use loro::{
    cursor::{PosType, Side},
    ExpandType, ExportMode, LoroDoc, LoroResult, LoroText, StyleConfig, StyleConfigMap, TextDelta,
    ToJson,
};
use pretty_assertions::assert_eq;
use serde_json::json;

fn doc_with_styles(default_config: bool, specs: &[(&str, ExpandType)]) -> LoroDoc {
    let doc = LoroDoc::new();
    let mut styles = if default_config {
        StyleConfigMap::default_rich_text_config()
    } else {
        StyleConfigMap::new()
    };
    for &(key, expand) in specs {
        styles.insert(key.into(), StyleConfig::new().expand(expand));
    }
    doc.config_text_style(styles);
    doc
}

fn assert_delta_runs(delta: &[TextDelta], expected: &[(&str, &[&str], &[&str])]) {
    assert_eq!(delta.len(), expected.len());
    for (item, &(text, present, absent)) in delta.iter().zip(expected) {
        let TextDelta::Insert { insert, attributes } = item else {
            unreachable!("expected insert delta, got {item:?}");
        };
        assert_eq!(insert, text);
        if present.is_empty() && absent.is_empty() {
            assert!(attributes.is_none());
        } else {
            let attrs = attributes.as_ref().expect("run should carry attributes");
            for key in present {
                assert!(attrs.contains_key(*key), "missing key {key} on {text:?}");
            }
            for key in absent {
                assert!(
                    !attrs.contains_key(*key),
                    "unexpected key {key} on {text:?}"
                );
            }
        }
    }
}

fn assert_editors(text: &LoroText, expected: &[u64]) {
    for (i, &peer_id) in expected.iter().enumerate() {
        assert_eq!(text.get_editor_at_unicode_pos(i), Some(peer_id));
    }
}

#[test]
fn apply_delta_mixes_retain_insert_delete_and_ignores_empty_inserts() -> LoroResult<()> {
    let doc = LoroDoc::new();
    let text = doc.get_text("text");
    text.insert(0, "ABCDE")?;

    text.apply_delta(&[
        td_ret(1, &[("bold", true.into())]),
        td_ins("", &[("ghost", true.into())]),
        td_ins("😀", &[("italic", true.into())]),
        td_ret(2, &[("code", true.into())]),
        td_del(1),
        td_ret(1, &[("underline", true.into())]),
    ])?;

    assert_eq!(text.to_string(), "A😀BCE");
    assert_eq!(
        text.to_delta(),
        vec![
            td_ins("A", &[("bold", true.into())]),
            td_ins("😀", &[("italic", true.into())]),
            td_ins("BC", &[("code", true.into())]),
            td_ins("E", &[("underline", true.into())]),
        ]
    );

    Ok(())
}

#[test]
fn richtext_mark_slice_unmark_and_encoding_conversions_follow_contract() -> LoroResult<()> {
    let doc = doc_with_styles(
        true,
        &[
            ("after", ExpandType::After),
            ("underline", ExpandType::After),
            ("none", ExpandType::None),
        ],
    );

    let text = doc.get_text("text");
    let content = "a😀文b";
    text.insert(0, content)?;

    text.mark(1..2, "after", true)?;
    text.mark_utf8(byte_pos(content, 2)..byte_pos(content, 3), "none", true)?;
    text.mark_utf16(0..utf16_pos(content, 2), "underline", true)?;

    assert_eq!(text.slice(1, 3)?, "😀文");
    assert_eq!(text.slice_utf16(1, 4)?, "😀文");
    let byte_delta = text.slice_delta(1, byte_pos(content, 3), PosType::Bytes)?;
    assert_delta_runs(
        &byte_delta,
        &[
            ("😀", &["after", "underline"], &[]),
            ("文", &["none"], &["after", "underline"]),
        ],
    );

    let unicode_delta = text.slice_delta(0, text.len_unicode(), PosType::Unicode)?;
    assert_delta_runs(
        &unicode_delta,
        &[
            ("a", &["underline"], &[]),
            ("😀", &["after", "underline"], &[]),
            ("文", &["none"], &["after"]),
            ("b", &[], &[]),
        ],
    );
    for (pos, from, to, expected) in [
        (1, PosType::Unicode, PosType::Utf16, Some(1)),
        (2, PosType::Unicode, PosType::Utf16, Some(3)),
        (3, PosType::Utf16, PosType::Unicode, Some(2)),
        (5, PosType::Bytes, PosType::Unicode, Some(2)),
        (9, PosType::Bytes, PosType::Utf16, Some(5)),
        (99, PosType::Unicode, PosType::Bytes, None),
    ] {
        assert_eq!(text.convert_pos(pos, from, to), expected);
    }

    let after_doc = doc_with_styles(true, &[("after", ExpandType::After)]);
    let after_text = after_doc.get_text("text");
    after_text.insert(0, content)?;
    after_text.mark(1..2, "after", true)?;
    after_text.insert(2, "X")?;
    assert_eq!(
        after_text.slice_delta(0, after_text.len_unicode(), PosType::Unicode)?,
        vec![
            td_ins("a", &[]),
            td_ins("😀X", &[("after", true.into())]),
            td_ins("文b", &[]),
        ]
    );

    let none_doc = doc_with_styles(true, &[("none", ExpandType::None)]);
    let none_text = none_doc.get_text("text");
    none_text.insert(0, content)?;
    none_text.mark_utf8(byte_pos(content, 2)..byte_pos(content, 3), "none", true)?;
    none_text.insert(3, "Y")?;
    assert_eq!(
        none_text.slice_delta(0, none_text.len_unicode(), PosType::Unicode)?,
        vec![
            td_ins("a😀", &[]),
            td_ins("文", &[("none", true.into())]),
            td_ins("Yb", &[]),
        ]
    );

    let unmark_doc = LoroDoc::new();
    let unmark_text = unmark_doc.get_text("text");
    unmark_text.insert(0, "Hello world!")?;
    unmark_text.mark(0..5, "bold", true)?;
    unmark_text.unmark(3..5, "bold")?;
    assert_eq!(
        unmark_text.to_delta(),
        vec![
            td_ins("Hel", &[("bold", true.into())]),
            td_ins("lo world!", &[]),
        ]
    );

    Ok(())
}

#[test]
fn cursor_editor_and_checkout_survive_remote_imports() -> LoroResult<()> {
    let doc = peer(1);
    let text = doc.get_text("text");
    text.insert(0, "abcd")?;
    doc.commit();

    let checkpoint = doc.state_frontiers();
    let cursor = text.get_cursor(2, Side::Middle).unwrap();
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 2);
    assert_editors(&text, &[1, 1, 1]);

    let remote = doc.fork();
    remote.set_peer_id(2)?;
    remote.get_text("text").insert(0, "zz")?;
    remote.commit();

    send(&remote, &doc);
    assert_eq!(text.to_string(), "zzabcd");
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 4);
    assert_editors(&text, &[2, 2, 1]);

    doc.checkout(&checkpoint)?;
    assert_eq!(text.to_string(), "abcd");
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 2);
    assert_editors(&text, &[1, 1, 1]);

    doc.try_checkout_to_latest().unwrap();
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, 4);

    Ok(())
}

#[test]
fn richtext_expand_modes_apply_at_documented_boundaries() -> LoroResult<()> {
    let doc = doc_with_styles(
        false,
        &[("after", ExpandType::After), ("none", ExpandType::None)],
    );

    let after = doc.get_text("after");
    after.insert(0, "ab")?;
    after.mark(0..2, "after", true)?;
    doc.commit();
    after.insert(2, "R")?;
    assert_eq!(
        after.to_delta(),
        vec![td_ins("abR", &[("after", true.into())])]
    );

    let none = doc.get_text("none");
    none.insert(0, "ab")?;
    none.mark(0..2, "none", true)?;
    doc.commit();
    none.insert(0, "L")?;
    none.insert(none.len_unicode(), "R")?;
    assert_eq!(
        none.to_delta(),
        vec![
            td_ins("L", &[]),
            td_ins("ab", &[("none", true.into())]),
            td_ins("R", &[]),
        ]
    );

    Ok(())
}

#[test]
fn richtext_before_and_both_expand_types_follow_documented_boundaries() -> LoroResult<()> {
    let styles = [("before", ExpandType::Before), ("both", ExpandType::Both)];
    let before_doc = doc_with_styles(true, &styles);

    let before = before_doc.get_text("before");
    before.insert(0, "ab")?;
    before.mark(0..2, "before", true)?;
    before_doc.commit();
    before.insert(0, "L")?;
    before.insert(before.len_unicode(), "R")?;
    assert_eq!(
        before.to_delta(),
        vec![td_ins("Lab", &[("before", true.into())]), td_ins("R", &[])]
    );

    let both_doc = doc_with_styles(true, &styles);
    let both = both_doc.get_text("both");
    both.insert(0, "ab")?;
    both.mark(0..2, "both", true)?;
    both_doc.commit();
    both.insert(0, "L")?;
    both.insert(both.len_unicode(), "R")?;
    assert_eq!(
        both.to_delta(),
        vec![td_ins("LabR", &[("both", true.into())])]
    );
    assert_eq!(
        both.get_richtext_value().to_json_value(),
        json!([{ "insert": "LabR", "attributes": { "both": true } }])
    );

    let restored = LoroDoc::from_snapshot(&both_doc.export(ExportMode::Snapshot)?)?;
    assert_eq!(restored.get_text("both").to_delta(), both.to_delta());

    Ok(())
}

#[test]
fn richtext_default_style_config_applies_to_unconfigured_marks() -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.config_default_text_style(Some(StyleConfig::new().expand(ExpandType::Both)));

    let text = doc.get_text("text");
    text.insert(0, "ab")?;
    text.mark(0..2, "custom_mark", true)?;
    doc.commit();

    text.insert(0, "L")?;
    text.insert(text.len_unicode(), "R")?;
    assert_eq!(
        text.to_delta(),
        vec![td_ins("LabR", &[("custom_mark", true.into())])]
    );

    let restored = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot)?)?;
    assert_eq!(restored.get_text("text").to_delta(), text.to_delta());

    Ok(())
}

#[test]
fn richtext_partial_unmark_unicode_and_snapshot_roundtrip_preserve_spans() -> LoroResult<()> {
    let doc = doc_with_styles(false, &[("note", ExpandType::After)]);

    let text = doc.get_text("text");
    text.insert(0, "a😀b文c")?;
    text.mark(0..text.len_unicode(), "note", "whole")?;
    text.unmark(1..4, "note")?;
    assert_eq!(
        text.to_delta(),
        vec![
            td_ins("a", &[("note", "whole".into())]),
            td_ins("😀b文", &[]),
            td_ins("c", &[("note", "whole".into())]),
        ]
    );

    let restored = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot)?)?;
    let restored_text = restored.get_text("text");
    assert_eq!(restored_text.to_delta(), text.to_delta());
    assert_eq!(
        restored_text.get_richtext_value().to_json_value(),
        text.get_richtext_value().to_json_value()
    );

    Ok(())
}

#[test]
fn richtext_delete_across_overlapping_style_boundaries_keeps_public_delta_clean() -> LoroResult<()>
{
    let doc = LoroDoc::new();
    doc.config_text_style(StyleConfigMap::default_rich_text_config());

    let text = doc.get_text("text");
    text.insert(0, "abcdefghi")?;
    text.mark(1..7, "bold", true)?;
    text.mark(3..9, "link", "https://example.com")?;

    text.delete(2, 4)?;
    let expected = vec![
        td_ins("a", &[]),
        td_ins("b", &[("bold", true.into())]),
        td_ins(
            "g",
            &[
                ("bold", true.into()),
                ("link", "https://example.com".into()),
            ],
        ),
        td_ins("hi", &[("link", "https://example.com".into())]),
    ];

    assert_eq!(text.to_string(), "abghi");
    assert_eq!(text.to_delta(), expected);
    assert_eq!(
        text.get_richtext_value().to_json_value(),
        json!([
            { "insert": "a" },
            { "insert": "b", "attributes": { "bold": true } },
            { "insert": "g", "attributes": { "bold": true, "link": "https://example.com" } },
            { "insert": "hi", "attributes": { "link": "https://example.com" } }
        ])
    );

    Ok(())
}

#[test]
fn richtext_overlapping_styles_keep_neighbor_intersections_after_insert_and_snapshot(
) -> LoroResult<()> {
    let doc = LoroDoc::new();
    doc.config_text_style(StyleConfigMap::default_rich_text_config());

    let text = doc.get_text("text");
    text.insert(0, "abcd")?;
    text.mark(0..4, "bold", true)?;
    text.mark(1..3, "link", "https://example.com")?;
    text.unmark(2..3, "bold")?;
    assert_eq!(
        text.to_delta(),
        vec![
            td_ins("a", &[("bold", true.into())]),
            td_ins(
                "b",
                &[
                    ("bold", true.into()),
                    ("link", "https://example.com".into())
                ],
            ),
            td_ins("c", &[("link", "https://example.com".into())]),
            td_ins("d", &[("bold", true.into())]),
        ]
    );
    assert_eq!(
        text.get_richtext_value().to_json_value(),
        json!([
            { "insert": "a", "attributes": { "bold": true } },
            { "insert": "b", "attributes": { "bold": true, "link": "https://example.com" } },
            { "insert": "c", "attributes": { "link": "https://example.com" } },
            { "insert": "d", "attributes": { "bold": true } }
        ])
    );

    let restored = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot)?)?;
    let restored_text = restored.get_text("text");
    assert_eq!(restored_text.to_string(), text.to_string());
    assert_eq!(restored_text.to_delta(), text.to_delta());
    assert_eq!(
        restored_text.get_richtext_value().to_json_value(),
        text.get_richtext_value().to_json_value()
    );

    Ok(())
}

#[test]
fn insert_position_near_style_anchors_does_not_depend_on_cursor_cache() -> LoroResult<()> {
    let expected = vec![td_ins("b", &[("em", "y".into())]), td_ins("a", &[])];
    for skipped_unmark in [false, true] {
        let doc = doc_with_styles(
            false,
            &[("em", ExpandType::Before), ("bold", ExpandType::After)],
        );
        let text = doc.get_text("text");
        text.insert(0, "b")?;
        text.mark(0..1, "em", "y")?;
        if skipped_unmark {
            // Writes nothing, but its position lookups used to leave a cursor
            // cache that put the next insert before em's end anchor.
            text.unmark(0..1, "bold")?;
        }
        // em does not expand after, so the insert goes after its end anchor.
        text.insert(1, "a")?;
        assert_eq!(
            text.to_delta(),
            expected,
            "skipped unmark: {skipped_unmark}"
        );
    }
    Ok(())
}
