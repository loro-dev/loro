//! A local text insert takes, for each style key, what its displayed
//! neighbours and their expand settings imply, whatever style anchors lie
//! between them (loro-dev/loro#1240). See
//! `context/richtext-insert-positions.md`.

use loro::{
    ExpandType, ExportMode, Frontiers, LoroDoc, LoroResult, StyleConfig, StyleConfigMap, ToJson, ID,
};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};

fn doc_with(peer: u64, styles: &[(&str, ExpandType)]) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    let mut config = StyleConfigMap::new();
    for (key, expand) in styles {
        config.insert((*key).into(), StyleConfig { expand: *expand });
    }
    doc.config_text_style(config);
    doc
}

fn delta(doc: &LoroDoc) -> Value {
    doc.get_text("t").get_richtext_value().to_json_value()
}

/// Shape 1: a highlight (expand both) is removed; text typed where it began
/// must not be highlighted.
#[test]
fn insert_after_unmark_of_both_expanding_style_is_plain() -> LoroResult<()> {
    let doc = doc_with(1, &[("hl", ExpandType::Both)]);
    let t = doc.get_text("t");
    t.insert(0, "ab")?;
    doc.commit();
    t.mark(0..2, "hl", true)?;
    doc.commit();
    t.unmark(0..2, "hl")?;
    doc.commit();
    t.insert(0, "X")?;
    doc.commit();
    assert_eq!(delta(&doc), json!([{ "insert": "Xab" }]));
    t.insert(3, "Y")?;
    assert_eq!(delta(&doc), json!([{ "insert": "XabY" }]));
    Ok(())
}

/// Shape 1, deleted variant: the only highlighted character is deleted, and a
/// character typed in its place takes no highlight.
#[test]
fn insert_where_only_styled_char_was_deleted_is_plain() -> LoroResult<()> {
    for expand in [
        ExpandType::Both,
        ExpandType::None,
        ExpandType::After,
        ExpandType::Before,
    ] {
        let doc = doc_with(1, &[("hl", expand)]);
        let t = doc.get_text("t");
        t.insert(0, "abc")?;
        t.mark(1..2, "hl", true)?;
        doc.commit();
        t.delete(1, 1)?;
        t.insert(1, "X")?;
        doc.commit();
        assert_eq!(delta(&doc), json!([{ "insert": "aXc" }]), "{expand:?}");
    }
    Ok(())
}

/// Shape 2: a link (expand none) with a hole; text typed at the left edge of
/// the hole is not linked. A bold (expand after) in the same shape extends.
#[test]
fn insert_at_left_edge_of_unstyled_hole_follows_expand() -> LoroResult<()> {
    let run = |key: &str, expand| -> LoroResult<Value> {
        let doc = doc_with(1, &[(key, expand)]);
        let t = doc.get_text("t");
        t.insert(0, "abc")?;
        doc.commit();
        t.mark(0..3, key, true)?;
        doc.commit();
        t.unmark(1..2, key)?;
        doc.commit();
        t.insert(1, "X")?;
        doc.commit();
        Ok(delta(&doc))
    };
    assert_eq!(
        run("link", ExpandType::None)?,
        json!([
            { "insert": "a", "attributes": { "link": true } },
            { "insert": "Xb" },
            { "insert": "c", "attributes": { "link": true } },
        ])
    );
    assert_eq!(
        run("bold", ExpandType::After)?,
        json!([
            { "insert": "aX", "attributes": { "bold": true } },
            { "insert": "b" },
            { "insert": "c", "attributes": { "bold": true } },
        ])
    );
    // A before-expanding style at the right edge of the hole extends left.
    let doc = doc_with(1, &[("sup", ExpandType::Before)]);
    let t = doc.get_text("t");
    t.insert(0, "abc")?;
    t.mark(0..3, "sup", true)?;
    t.unmark(1..2, "sup")?;
    t.insert(2, "X")?;
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "a", "attributes": { "sup": true } },
            { "insert": "b" },
            { "insert": "Xc", "attributes": { "sup": true } },
        ])
    );
    Ok(())
}

/// Shape 3: two adjacent marks with one value display like one mark, and an
/// insert between them is styled in both cases.
#[test]
fn insert_between_split_marks_with_same_value_is_styled() -> LoroResult<()> {
    for split in [true, false] {
        let doc = doc_with(1, &[("link", ExpandType::None)]);
        let t = doc.get_text("t");
        t.insert(0, "ab")?;
        doc.commit();
        if split {
            t.mark(0..1, "link", "u")?;
            t.mark(1..2, "link", "u")?;
        } else {
            t.mark(0..2, "link", "u")?;
        }
        doc.commit();
        assert_eq!(
            delta(&doc),
            json!([{ "insert": "ab", "attributes": { "link": "u" } }])
        );
        t.insert(1, "X")?;
        doc.commit();
        assert_eq!(
            delta(&doc),
            json!([{ "insert": "aXb", "attributes": { "link": "u" } }]),
            "split={split}"
        );
    }

    // Different values on the two sides: a non-expanding style gives neither.
    let doc = doc_with(1, &[("link", ExpandType::None)]);
    let t = doc.get_text("t");
    t.insert(0, "ab")?;
    t.mark(0..1, "link", "u")?;
    t.mark(1..2, "link", "v")?;
    t.insert(1, "X")?;
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "a", "attributes": { "link": "u" } },
            { "insert": "X" },
            { "insert": "b", "attributes": { "link": "v" } },
        ])
    );
    Ok(())
}

/// Shape 4: concurrent bold (expand after) and sup (expand before) on the
/// same character; text typed before it is sup and not bold, whatever the
/// order of the two start anchors.
#[test]
fn insert_before_concurrent_styles_does_not_depend_on_anchor_order() -> LoroResult<()> {
    let config = [("bold", ExpandType::After), ("sup", ExpandType::Before)];
    let run = |k1: &str, k2: &str| -> LoroResult<(Value, usize)> {
        let d1 = doc_with(1, &config);
        d1.get_text("t").insert(0, "y")?;
        d1.commit();
        let d2 = doc_with(2, &config);
        d2.import(&d1.export(ExportMode::Snapshot)?)?;
        d1.get_text("t").mark(0..1, k1, true)?;
        d1.commit();
        d2.get_text("t").mark(0..1, k2, true)?;
        d2.commit();
        d1.import(&d2.export(ExportMode::updates(&d1.oplog_vv()))?)?;
        let ops_before = d1.len_ops();
        d1.get_text("t").insert(0, "X")?;
        d1.commit();
        let insert_ops = d1.len_ops() - ops_before;

        // Remote peers see the same result.
        let d3 = doc_with(3, &config);
        d3.import(&d1.export(ExportMode::Snapshot)?)?;
        assert_eq!(delta(&d3), delta(&d1));
        d2.import(&d1.export(ExportMode::updates(&d2.oplog_vv()))?)?;
        assert_eq!(delta(&d2), delta(&d1));
        Ok((delta(&d1), insert_ops))
    };
    let expected = json!([
        { "insert": "X", "attributes": { "sup": true } },
        { "insert": "y", "attributes": { "bold": true, "sup": true } },
    ]);
    let (a, a_ops) = run("bold", "sup")?;
    let (b, b_ops) = run("sup", "bold")?;
    assert_eq!(a, expected);
    assert_eq!(b, expected);
    // In one order a position between the start anchors gives exactly `sup`;
    // in the other none does, and the insert also writes a `sup` mark (one
    // text op plus a start and an end anchor).
    let mut ops = [a_ops, b_ops];
    ops.sort();
    assert_eq!(ops, [1, 3]);
    Ok(())
}

/// Typing continues a style that expands after, and typing right after a
/// non-expanding one stays plain; every keystroke rechecks (the insert cursor
/// cache must not skip the rule).
#[test]
fn consecutive_typing_next_to_anchors_follows_the_rule() -> LoroResult<()> {
    let doc = doc_with(
        1,
        &[("bold", ExpandType::After), ("link", ExpandType::None)],
    );
    let t = doc.get_text("t");
    t.insert(0, "ab")?;
    t.mark(0..1, "bold", true)?;
    t.mark(0..1, "link", "u")?;
    for (i, ch) in ["1", "2", "3"].into_iter().enumerate() {
        t.insert(1 + i, ch)?;
    }
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "a", "attributes": { "bold": true, "link": "u" } },
            { "insert": "123", "attributes": { "bold": true } },
            { "insert": "b" },
        ])
    );
    Ok(())
}

/// Inserts with explicit attributes still get exactly those attributes.
#[test]
fn insert_with_attributes_is_unchanged() -> LoroResult<()> {
    let config = [("bold", ExpandType::After), ("sup", ExpandType::Before)];
    let d1 = doc_with(1, &config);
    d1.get_text("t").insert(0, "y")?;
    d1.commit();
    let d2 = doc_with(2, &config);
    d2.import(&d1.export(ExportMode::Snapshot)?)?;
    d1.get_text("t").mark(0..1, "bold", true)?;
    d2.get_text("t").mark(0..1, "sup", true)?;
    d1.commit();
    d2.commit();
    d1.import(&d2.export(ExportMode::updates(&d1.oplog_vv()))?)?;
    d1.get_text("t").apply_delta(&[loro::TextDelta::Insert {
        insert: "X".into(),
        attributes: Some([("bold".to_string(), true.into())].into_iter().collect()),
    }])?;
    assert_eq!(
        delta(&d1),
        json!([
            { "insert": "X", "attributes": { "bold": true } },
            { "insert": "y", "attributes": { "bold": true, "sup": true } },
        ])
    );
    Ok(())
}

/// `StyleRangeMap` leaves keep only each key's winner. When the anchor run
/// closes the left neighbour's winner, the planner must still see the older
/// op of the same key that keeps covering the run (Level B); otherwise the
/// gap after the closing anchor looks unstyled and the text takes the older
/// value.
#[test]
fn insert_after_shadowing_winner_ends_sees_the_older_style() -> LoroResult<()> {
    let doc = doc_with(1, &[("link", ExpandType::None)]);
    let t = doc.get_text("t");
    t.insert(0, "abcd")?;
    doc.commit();
    t.mark(0..4, "link", 1)?;
    doc.commit();
    t.mark(0..2, "link", 2)?;
    doc.commit();
    // `b` has link 2 and `c` link 1, and a link expands in neither direction,
    // so `X` typed between them is not linked. Only the newer mark's end
    // anchor lies between them, and the older link covers both of its gaps,
    // so the insert writes an unmark over `X`.
    t.insert(2, "X")?;
    doc.commit();
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "ab", "attributes": { "link": 2 } },
            { "insert": "X" },
            { "insert": "cd", "attributes": { "link": 1 } },
        ])
    );
    Ok(())
}

/// Several keys need a corrective mark. Each mark adds anchors, so every
/// fix must still cover exactly the new text (multi-character and astral
/// text included), and a replica must render the same.
#[test]
fn several_corrective_marks_each_cover_exactly_the_new_text() -> LoroResult<()> {
    for (prefix, typed) in [("", "X"), ("😀", "s"), ("", "XYZ"), ("😀", "😀t")] {
        let doc = doc_with(1, &[("a", ExpandType::None), ("b", ExpandType::None)]);
        let t = doc.get_text("t");
        t.insert(0, &format!("{prefix}abcd"))?;
        doc.commit();
        let n = prefix.chars().count();
        for key in ["a", "b"] {
            t.mark(n..n + 4, key, 1)?;
            t.mark(n..n + 2, key, 2)?;
        }
        doc.commit();
        t.insert(n + 2, typed)?;
        doc.commit();
        let mut expected = Vec::new();
        if !prefix.is_empty() {
            expected.push(json!({ "insert": prefix }));
        }
        expected.push(json!({ "insert": "ab", "attributes": { "a": 2, "b": 2 } }));
        expected.push(json!({ "insert": typed }));
        expected.push(json!({ "insert": "cd", "attributes": { "a": 1, "b": 1 } }));
        let expected = Value::Array(expected);
        assert_eq!(delta(&doc), expected, "{prefix:?} {typed:?}");
        let replica = doc_with(2, &[("a", ExpandType::None), ("b", ExpandType::None)]);
        replica.import(&doc.export(ExportMode::Snapshot)?)?;
        assert_eq!(delta(&replica), expected, "{prefix:?} {typed:?}");
    }
    Ok(())
}

/// One key needs a mark and another an unmark over the same new text.
#[test]
fn corrective_mark_and_unmark_together_cover_exactly_the_new_text() -> LoroResult<()> {
    let doc = doc_with(
        1,
        &[("link", ExpandType::None), ("sup", ExpandType::Before)],
    );
    let t = doc.get_text("t");
    t.insert(0, "abcd")?;
    doc.commit();
    t.mark(0..4, "link", 1)?;
    t.mark(0..2, "link", 2)?;
    t.mark(2..4, "sup", 1)?;
    doc.commit();
    t.insert(2, "XY")?;
    doc.commit();
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "ab", "attributes": { "link": 2 } },
            { "insert": "XY", "attributes": { "sup": 1 } },
            { "insert": "cd", "attributes": { "link": 1, "sup": 1 } },
        ])
    );
    Ok(())
}

/// A version addressed by op-level frontiers can hold a style's start anchor
/// without its end (loro-dev/loro#1165). That style applies to nothing, so the
/// planner must not count it as covering the gaps after its start; it still
/// counts as an entity position. Here the unclosed start is an unmark, and
/// counting it made the gap after it look plain, so `X` took the older link.
#[test]
fn unclosed_style_start_does_not_cover_insert_gaps() -> LoroResult<()> {
    let styles = [("l", ExpandType::None)];
    let doc = doc_with(1, &styles);
    let t = doc.get_text("t");
    t.insert(0, "abcd")?; // ops 0..=3
    t.mark(0..4, "l", 1)?; // 4, 5
    t.mark(0..2, "l", 2)?; // 6, 7
    doc.commit();
    t.unmark(2..4, "l")?; // start 8, end 9
    doc.commit();
    let mid = Frontiers::from_id(ID::new(1, 8));
    let expected = json!([
        { "insert": "ab", "attributes": { "l": 2 } },
        { "insert": "X" },
        { "insert": "cd", "attributes": { "l": 1 } },
    ]);

    // A fork at the version, and a shallow snapshot of it.
    let fork = doc.fork_at(&mid)?;
    fork.set_peer_id(2)?;
    fork.config_text_style({
        let mut c = StyleConfigMap::new();
        c.insert(
            "l".into(),
            StyleConfig {
                expand: ExpandType::None,
            },
        );
        c
    });
    let shallow = doc_with(3, &styles);
    shallow.import(&fork.export(ExportMode::shallow_snapshot(&fork.oplog_frontiers()))?)?;
    for (name, d) in [("fork", &fork), ("shallow", &shallow)] {
        assert_eq!(
            delta(d),
            json!([
                { "insert": "ab", "attributes": { "l": 2 } },
                { "insert": "cd", "attributes": { "l": 1 } },
            ]),
            "{name} before typing"
        );
        d.get_text("t").insert(2, "X")?;
        d.commit();
        assert_eq!(delta(d), expected, "{name}");
    }

    // Once the unmark's end arrives, the fork converges with the source and
    // `X` stays plain. (The shallow replica does not: see
    // `shallow_replica_with_unclosed_start_applies_tail_after_local_edit`.)
    fork.import(&doc.export(ExportMode::updates(&fork.oplog_vv()))?)?;
    doc.import(&fork.export(ExportMode::updates(&doc.oplog_vv()))?)?;
    assert_eq!(delta(&fork), delta(&doc));
    assert_eq!(
        delta(&doc),
        json!([
            { "insert": "ab", "attributes": { "l": 2 } },
            { "insert": "Xcd" },
        ])
    );
    Ok(())
}

/// Known divergence, also on main before loro-dev/loro#1240's fix (not caused
/// by the insert planner): a replica loaded from a shallow snapshot whose root
/// holds an unclosed style start, then edited locally, does not apply that
/// style's end when the tail arrives, so `cd` keeps the older link while the
/// source shows the unmark. Without the local edit it converges.
#[test]
#[ignore = "pre-existing shallow-root unclosed-style divergence; see doc comment"]
fn shallow_replica_with_unclosed_start_applies_tail_after_local_edit() -> LoroResult<()> {
    let styles = [("l", ExpandType::None)];
    let doc = doc_with(1, &styles);
    let t = doc.get_text("t");
    t.insert(0, "abcd")?;
    t.mark(0..4, "l", 1)?;
    t.mark(0..2, "l", 2)?;
    doc.commit();
    t.unmark(2..4, "l")?;
    doc.commit();
    let fork = doc.fork_at(&Frontiers::from_id(ID::new(1, 8)))?;
    let shallow = doc_with(3, &styles);
    shallow.import(&fork.export(ExportMode::shallow_snapshot(&fork.oplog_frontiers()))?)?;
    shallow.get_text("t").insert(2, "X")?;
    shallow.commit();
    shallow.import(&doc.export(ExportMode::updates(&shallow.oplog_vv()))?)?;
    doc.import(&shallow.export(ExportMode::updates(&doc.oplog_vv()))?)?;
    assert_eq!(delta(&shallow), delta(&doc));
    Ok(())
}

/// Typing next to many anchors (loro-dev/loro#1420 review). Prints the
/// first keystroke (the one that plans over the whole anchor run) and the
/// median of the four after it. Shapes: `n` marks of one key on `a`, then
/// typing after `a`; and `n` marks on `b` of `azb` plus one on `a`
/// (`far`), typing after `a`. Run in release:
/// `cargo test --release -p loro --test richtext_insert_styles perf_typing_next_to_many_anchors -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn perf_typing_next_to_many_anchors() -> LoroResult<()> {
    for (key, expand, shape) in [
        ("b", ExpandType::After, "a"),
        ("l", ExpandType::None, "a"),
        ("l", ExpandType::None, "az"),
        ("s", ExpandType::Before, "az"),
        ("l", ExpandType::None, "far"),
        ("s", ExpandType::Before, "far"),
    ] {
        for n in [4000, 8000, 16000] {
            let doc = doc_with(1, &[(key, expand)]);
            let t = doc.get_text("t");
            if shape == "far" {
                t.insert(0, "azb")?;
                for i in 0..n {
                    t.mark(2..3, key, i as i64)?;
                }
                t.mark(0..1, key, -1)?;
            } else {
                t.insert(0, shape)?;
                for i in 0..n {
                    t.mark(0..1, key, i as i64)?;
                }
            }
            doc.commit();
            let mut times = Vec::new();
            for i in 0..5 {
                let started = std::time::Instant::now();
                t.insert(1 + i, "X")?;
                times.push(started.elapsed());
            }
            let first = times[0];
            let mut rest = times[1..].to_vec();
            rest.sort();
            println!(
                "{key} {expand:?} {shape} n={n}: first {first:?}, then median {:?}",
                rest[2]
            );
        }
    }
    Ok(())
}

/// The attributes of each displayed character.
fn per_char_attributes(doc: &LoroDoc) -> Vec<serde_json::Map<String, Value>> {
    let mut ans = Vec::new();
    for span in delta(doc).as_array().unwrap() {
        let attrs = span
            .get("attributes")
            .and_then(|a| a.as_object())
            .cloned()
            .unwrap_or_default();
        for _ in span["insert"].as_str().unwrap().chars() {
            ans.push(attrs.clone());
        }
    }
    ans
}

/// What a character typed between two displayed characters should get
/// (`context/richtext-insert-positions.md`), from their attributes alone.
fn implied_attributes(
    styles: &[(&str, ExpandType)],
    left: Option<&serde_json::Map<String, Value>>,
    right: Option<&serde_json::Map<String, Value>>,
) -> serde_json::Map<String, Value> {
    let mut ans = serde_json::Map::new();
    for (key, expand) in styles {
        let l = left.and_then(|m| m.get(*key));
        let r = right.and_then(|m| m.get(*key));
        let chosen = match (l, r) {
            (Some(l), Some(r)) if l == r => Some(l),
            _ => l
                .filter(|_| matches!(expand, ExpandType::After | ExpandType::Both))
                .or(r.filter(|_| matches!(expand, ExpandType::Before | ExpandType::Both))),
        };
        if let Some(v) = chosen {
            ans.insert((*key).to_string(), v.clone());
        }
    }
    ans
}

/// A local insert never goes between the two anchors of a style whose whole
/// range was deleted, so a dead style never comes back by typing, and a
/// replica that imported a shallow snapshot (which redacts dead values of
/// non-both styles) renders typed text the same as a full replica. Random
/// marks, unmarks and deletes, then one character typed on either replica,
/// which must also get what its displayed neighbours imply.
#[test]
fn typing_renders_the_same_on_full_and_shallow_replicas() -> LoroResult<()> {
    const STYLES: [(&str, ExpandType); 4] = [
        ("b", ExpandType::After),
        ("l", ExpandType::None),
        ("s", ExpandType::Before),
        ("h", ExpandType::Both),
    ];
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |n: usize| -> usize {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let rounds = std::env::var("LORO_INSERT_STYLE_ROUNDS")
        .ok()
        .and_then(|x| x.parse().ok())
        .unwrap_or(600);
    for round in 0..rounds {
        let full = doc_with(1, &STYLES);
        let t = full.get_text("t");
        t.insert(0, "abcdefgh")?;
        for _ in 0..1 + next(8) {
            let len = t.len_unicode();
            if len < 2 {
                t.insert(0, "xyz")?;
                continue;
            }
            let start = next(len);
            let end = start + 1 + next(len - start);
            let (key, _) = STYLES[next(STYLES.len())];
            match next(4) {
                0 => t.unmark(start..end, key)?,
                1 => t.delete(start, (end - start).min(2))?,
                _ => t.mark(start..end, key, next(3) as i64)?,
            }
            full.commit();
        }
        let shallow = doc_with(2, &STYLES);
        shallow.import(&full.export(ExportMode::shallow_snapshot(&full.oplog_frontiers()))?)?;
        let pos = next(t.len_unicode() + 1);
        let on_full = next(2) == 0;
        let typing = if on_full { &full } else { &shallow };
        let before = per_char_attributes(typing);
        typing.get_text("t").insert(pos, "X")?;
        typing.commit();
        // The rule itself, read off the display alone.
        let expected = implied_attributes(
            &STYLES,
            pos.checked_sub(1).map(|i| &before[i]),
            before.get(pos),
        );
        assert_eq!(
            per_char_attributes(typing)[pos],
            expected,
            "round {round}: typed at {pos}"
        );
        full.import(&shallow.export(ExportMode::updates(&full.oplog_vv()))?)?;
        shallow.import(&full.export(ExportMode::updates(&shallow.oplog_vv()))?)?;
        assert_eq!(
            delta(&full),
            delta(&shallow),
            "round {round}: typed at {pos} on the {} replica",
            if on_full { "full" } else { "shallow" }
        );
    }
    Ok(())
}
