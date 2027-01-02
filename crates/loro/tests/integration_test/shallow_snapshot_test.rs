use std::sync::{atomic::AtomicBool, Arc};

use super::gen_action;
use crate::common::{from_shallow, from_snapshot, peer, send};
use loro::{
    cursor::CannotFindRelativePosition, ContainerID, ContainerType, ExpandType, ExportMode,
    Frontiers, LoroDoc, LoroValue, StyleConfig, StyleConfigMap, ID,
};

/// Byte-level scan of an exported blob. Only used for *absence* checks, and
/// even those are best-effort: state KV blocks may be LZ4-compressed, which can
/// hide a retained secret from this scan. The authoritative leak assertions
/// decode the exported state structurally — see the tests in
/// `loro-internal/src/encoding/shallow_snapshot.rs`.
fn bytes_contain(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn import_bytes(bytes: &[u8]) -> anyhow::Result<LoroDoc> {
    let doc = LoroDoc::new();
    doc.import(bytes)?;
    Ok(doc)
}

#[test]
fn state_only_at_concurrent_frontiers_excludes_later_ops() -> anyhow::Result<()> {
    let doc = peer(0);
    doc.set_detached_editing(true);

    doc.get_list("list").insert(0, "Counter")?;
    let list_frontiers = doc.oplog_frontiers();

    doc.checkout(&Frontiers::default())?;
    let tree = doc.get_tree("tree");
    tree.enable_fractional_index(0);
    let root = tree.create(None)?;
    let mut target_frontiers = list_frontiers;
    target_frontiers.merge_with_greater(&doc.state_frontiers());
    let target_frontiers = doc
        .minimize_frontiers(&target_frontiers)
        .expect("target frontiers should be reachable");

    doc.checkout(&target_frontiers)?;
    let expected = doc.get_deep_value();

    doc.get_tree("tree").create(Some(root))?;
    assert_ne!(expected, doc.get_deep_value());

    let bytes = doc.export(ExportMode::state_only(Some(&target_frontiers)))?;
    let new_doc = import_bytes(&bytes)?;
    assert_eq!(new_doc.get_deep_value(), expected);
    Ok(())
}

#[test]
fn test_gc() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 32);
    doc.commit();
    let frontiers = doc.oplog_frontiers();
    gen_action(&doc, 123, 10);
    doc.commit();
    let new_doc = from_shallow(&doc, &frontiers);
    assert_eq!(doc.get_deep_value(), new_doc.get_deep_value());
    Ok(())
}

#[test]
fn test_shallow_1() -> anyhow::Result<()> {
    let doc = peer(1);
    let text = doc.get_text("text");
    for s in ["1", "2", "3"] {
        text.insert(0, s)?;
    }
    doc.commit();
    let frontiers = doc.oplog_frontiers();
    text.insert(3, "4")?;
    doc.commit();
    let new_doc = from_shallow(&doc, &frontiers);
    assert_eq!(doc.get_deep_value(), new_doc.get_deep_value());
    Ok(())
}

fn check_checkout_before_gc(
    setup: impl FnOnce(&LoroDoc) -> anyhow::Result<()>,
    delete: impl FnOnce(&LoroDoc) -> anyhow::Result<()>,
    verify: impl FnOnce(&LoroDoc),
) -> anyhow::Result<()> {
    let doc = peer(1);
    setup(&doc)?;
    doc.commit();
    let frontiers = doc.oplog_frontiers();
    delete(&doc)?;
    let new_doc = from_shallow(&doc, &frontiers);
    new_doc.checkout(&frontiers)?;
    verify(&new_doc);
    Ok(())
}

#[test]
fn test_checkout_to_text_that_were_created_before_gc() -> anyhow::Result<()> {
    check_checkout_before_gc(
        |doc| {
            let t = doc.get_text("text");
            for (pos, ch) in [(0, "0"), (0, "1"), (0, "2"), (1, "3")] {
                t.insert(pos, ch)?;
            }
            Ok(())
        },
        |doc| Ok(doc.get_text("text").delete(0, 3)?),
        |new_doc| assert_eq!(new_doc.get_text("text").to_string(), "2310"),
    )
}

#[test]
fn test_checkout_to_list_that_were_created_before_gc() -> anyhow::Result<()> {
    check_checkout_before_gc(
        |doc| {
            let l = doc.get_list("list");
            for (pos, v) in [(0, 0), (1, 1), (2, 2), (1, 3)] {
                l.insert(pos, v)?;
            }
            Ok(())
        },
        |doc| Ok(doc.get_list("list").delete(0, 3)?),
        |new_doc| {
            assert_eq!(
                new_doc.get_list("list").to_vec(),
                vec![0.into(), 3.into(), 1.into(), 2.into()]
            );
        },
    )
}

#[test]
fn test_checkout_to_movable_list_that_were_created_before_gc() -> anyhow::Result<()> {
    check_checkout_before_gc(
        |doc| {
            let l = doc.get_movable_list("list");
            for (pos, v) in [(0, 0), (1, 1), (2, 2), (1, 3)] {
                l.insert(pos, v)?;
            }
            Ok(())
        },
        |doc| Ok(doc.get_movable_list("list").delete(0, 3)?),
        |new_doc| {
            assert_eq!(
                new_doc.get_movable_list("list").to_vec(),
                vec![0.into(), 3.into(), 1.into(), 2.into()]
            );
        },
    )
}

#[test]
fn shallow_on_the_given_version_when_feasible() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 64);
    doc.commit();
    let bytes = doc.export(ExportMode::shallow_snapshot_since(ID::new(1, 31)))?;
    let new_doc = import_bytes(&bytes)?;
    assert_eq!(new_doc.shallow_since_vv().get(&1).copied().unwrap(), 31);
    Ok(())
}

fn assert_shallow_snapshot_roundtrip(
    shallow_doc: &LoroDoc,
    shallow_frontiers: &Frontiers,
    shallow_value: &LoroValue,
    latest_value: &LoroValue,
) -> anyhow::Result<LoroDoc> {
    let restored = from_snapshot(shallow_doc);
    assert!(restored.is_shallow());
    assert_eq!(&restored.shallow_since_frontiers(), shallow_frontiers);
    assert_eq!(&restored.get_deep_value(), latest_value);
    restored.checkout(shallow_frontiers)?;
    assert_eq!(&restored.get_deep_value(), shallow_value);
    restored.checkout_to_latest();
    assert_eq!(&restored.get_deep_value(), latest_value);
    Ok(restored)
}

#[test]
fn export_snapshot_on_a_shallow_doc() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 32);
    doc.commit();

    let frontiers = doc.oplog_frontiers();
    let old_value = doc.get_deep_value();
    gen_action(&doc, 123, 32);
    doc.commit();

    let shallow_doc = from_shallow(&doc, &frontiers);
    assert_eq!(shallow_doc.shallow_since_vv().get(&1).copied().unwrap(), 31);
    let new_doc = assert_shallow_snapshot_roundtrip(
        &shallow_doc,
        &frontiers,
        &old_value,
        &doc.get_deep_value(),
    )?;
    assert_eq!(new_doc.shallow_since_vv().get(&1).copied().unwrap(), 31);
    Ok(())
}

#[test]
fn export_snapshot_on_shallow_doc_with_small_tail_updates() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 32);
    doc.commit();

    let shallow_frontiers = doc.oplog_frontiers();
    let shallow_value = doc.get_deep_value();
    gen_action(&doc, 456, 4);
    doc.commit();

    let shallow_doc = from_shallow(&doc, &shallow_frontiers);
    assert_shallow_snapshot_roundtrip(
        &shallow_doc,
        &shallow_frontiers,
        &shallow_value,
        &doc.get_deep_value(),
    )?;
    Ok(())
}

#[test]
fn export_snapshot_on_shallow_doc_with_large_tail_updates() -> anyhow::Result<()> {
    let doc = peer(1);
    doc.get_text("text").insert(0, &"a".repeat(64))?;
    doc.commit();

    let shallow_frontiers = doc.oplog_frontiers();
    let shallow_value = doc.get_deep_value();
    let shallow_doc = from_shallow(&doc, &shallow_frontiers);
    let text = shallow_doc.get_text("text");
    text.delete(0, text.len_unicode())?;
    text.insert(0, &format!("{}{}", "b".repeat(64), "c".repeat(64)))?;
    shallow_doc.commit();
    assert!(shallow_doc.len_ops() > 16);

    assert_shallow_snapshot_roundtrip(
        &shallow_doc,
        &shallow_frontiers,
        &shallow_value,
        &shallow_doc.get_deep_value(),
    )?;
    Ok(())
}

#[test]
fn test_richtext_gc() -> anyhow::Result<()> {
    let doc = peer(1);
    let text = doc.get_text("text");
    for s in ["1", "2", "3"] {
        text.insert(0, s)?; // 0, 1, 2
    }
    text.mark(0..2, "bold", "value")?; // 3, 4
    doc.commit();
    text.insert(3, "456")?; // 5, 6, 7
    let bytes = doc.export(ExportMode::shallow_snapshot_since(ID::new(1, 3)))?;
    let new_doc = import_bytes(&bytes)?;
    new_doc.checkout(&Frontiers::from(ID::new(1, 4)))?;
    assert_eq!(new_doc.get_text("text").to_string(), "321");
    new_doc.checkout_to_latest();
    assert_eq!(new_doc.get_text("text").to_string(), "321456");
    Ok(())
}

#[test]
fn import_updates_depend_on_shallow_history_should_raise_error() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 4);
    doc.commit();
    let doc2 = doc.fork();
    doc2.get_text("text").insert(0, "1")?;
    doc2.commit();
    gen_action(&doc, 123, 2);
    doc.commit();
    let new_doc = from_shallow(&doc, &doc.oplog_frontiers());
    doc.get_text("hello").insert(0, "world").unwrap();
    send(&doc, &doc2);

    let ran = Arc::new(AtomicBool::new(false));
    let ran_clone = ran.clone();
    let _sub = new_doc.subscribe_root(Arc::new(move |e| {
        ran_clone.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(e.events.len() == 1);
        assert!(matches!(e.events[0].diff, loro::event::Diff::Text(_)));
    }));
    let result = new_doc.import(&doc2.export(ExportMode::updates_owned(new_doc.oplog_vv()))?);
    assert!(result.is_err());
    // But updates from doc should be fine ("hello": "world")
    assert_eq!(new_doc.get_text("hello").to_string(), "world");
    assert!(ran.load(std::sync::atomic::Ordering::Relaxed));
    Ok(())
}

#[test]
fn the_vv_on_shallow_doc() -> anyhow::Result<()> {
    let doc = LoroDoc::new();
    gen_action(&doc, 0, 10);
    doc.commit();
    let new_doc = from_shallow(&doc, &doc.oplog_frontiers());
    assert!(!new_doc.shallow_since_vv().is_empty());
    let assert_matches = || {
        assert_eq!(new_doc.oplog_vv(), new_doc.state_vv());
        assert_eq!(new_doc.oplog_vv(), doc.state_vv());
        assert_eq!(new_doc.oplog_frontiers(), doc.oplog_frontiers());
        assert_eq!(new_doc.oplog_frontiers(), new_doc.state_frontiers());
        assert_eq!(new_doc.get_deep_value(), doc.get_deep_value());
    };
    assert_matches();

    gen_action(&doc, 0, 10);
    doc.commit();
    let bytes = doc.export(ExportMode::all_updates());
    new_doc.import(&bytes.unwrap()).unwrap();
    assert_matches();
    Ok(())
}

#[test]
fn no_event_when_exporting_shallow_snapshot() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 0, 10);
    doc.commit();
    let _id = doc.subscribe_root(Arc::new(|_diff| {
        panic!("should not emit event");
    }));
    let _snapshot = doc.export(ExportMode::shallow_snapshot_since(ID::new(1, 3)))?;
    Ok(())
}

fn setup_cursor_doc(commit_before_cursor: bool) -> anyhow::Result<(LoroDoc, loro::cursor::Cursor)> {
    let doc = peer(1);
    doc.get_text("text").insert(0, "Hello world")?;
    if commit_before_cursor {
        doc.commit();
    }
    let c = doc
        .get_text("text")
        .get_cursor(3, loro::cursor::Side::Left)
        .unwrap();
    doc.get_text("text").delete(0, 5)?;
    doc.commit();
    Ok((doc, c))
}

#[test]
fn test_cursor_that_cannot_be_found_when_exporting_shallow_snapshot() -> anyhow::Result<()> {
    let (doc, c) = setup_cursor_doc(false)?;
    let new_doc = from_shallow(&doc, &doc.oplog_frontiers());
    assert!(matches!(
        new_doc.get_cursor_pos(&c),
        Err(CannotFindRelativePosition::HistoryCleared)
    ));
    Ok(())
}

#[test]
fn test_cursor_deleted_by_shallow_root_op_reports_history_cleared() -> anyhow::Result<()> {
    // https://github.com/loro-dev/loro/issues/1384
    // The character under the cursor is deleted by the op at the shallow root,
    // so the deps of that delete op are no longer in the history.
    for (deletes, cursor_pos) in [
        (&[(2, 1)][..], 2),
        (&[(2, 2)][..], 3),
        (&[(4, 1), (2, 1)][..], 2),
    ] {
        let doc = LoroDoc::new();
        doc.set_peer_id(1)?;
        let text = doc.get_text("text");
        text.insert(0, "abcdef")?;
        doc.commit();
        let c = text
            .get_cursor(cursor_pos, loro::cursor::Side::Left)
            .unwrap();
        for &(pos, len) in deletes {
            text.delete(pos, len)?;
            doc.commit();
        }
        let snapshot = doc.export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))?;
        let new_doc = LoroDoc::new();
        new_doc.import(&snapshot)?;
        assert!(
            matches!(
                new_doc.get_cursor_pos(&c),
                Err(CannotFindRelativePosition::HistoryCleared)
            ),
            "deletes={deletes:?} cursor_pos={cursor_pos}"
        );
    }
    Ok(())
}

#[test]
fn test_cursor_deleted_after_a_shallow_root_inside_one_delete_op() -> anyhow::Result<()> {
    // A shallow root may fall inside a delete op that spans several atoms. A character
    // deleted by an atom after the root can still be traced back, as with the full
    // history; only one deleted at or before the root reports HistoryCleared (#1384).
    type Run = fn(&loro::LoroText) -> loro::LoroResult<()>;
    // How "cde" of "abcdefgh" is deleted in one op, and the atom deleting c, d and e.
    let runs: [(&str, Run, [i32; 3]); 3] = [
        ("delete(2, 3)", |t| t.delete(2, 3), [0, 1, 2]),
        (
            "backspace x3",
            |t| {
                t.delete(4, 1)?;
                t.delete(3, 1)?;
                t.delete(2, 1)
            },
            [2, 1, 0],
        ),
        (
            "delete key x3",
            |t| {
                t.delete(2, 1)?;
                t.delete(2, 1)?;
                t.delete(2, 1)
            },
            [0, 1, 2],
        ),
    ];
    for (name, run, atoms) in runs {
        let writer = LoroDoc::new();
        writer.set_peer_id(1)?;
        writer.get_text("text").insert(0, "abcdefgh")?;
        writer.commit();
        let cursors: Vec<_> = (2..5)
            .map(|i| {
                writer
                    .get_text("text")
                    .get_cursor(i, loro::cursor::Side::Left)
                    .unwrap()
            })
            .collect();
        let doc = LoroDoc::new();
        doc.set_peer_id(2)?;
        doc.import(&writer.export(ExportMode::Snapshot)?)?;
        run(&doc.get_text("text"))?;
        doc.commit();
        for root in 0..3 {
            let snapshot = doc.export(ExportMode::shallow_snapshot(&Frontiers::from(ID::new(
                2, root,
            ))))?;
            let shallow = LoroDoc::new();
            shallow.import(&snapshot)?;
            for (c, atom) in cursors.iter().zip(atoms) {
                let full = doc.get_cursor_pos(c).unwrap().current.pos;
                let got = shallow.get_cursor_pos(c);
                if atom > root {
                    assert_eq!(
                        got.map(|r| r.current.pos).ok(),
                        Some(full),
                        "{name}, root {root}, atom {atom}"
                    );
                } else {
                    assert!(
                        matches!(got, Err(CannotFindRelativePosition::HistoryCleared)),
                        "{name}, root {root}, atom {atom}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn test_cursor_deleted_at_shallow_root_atom_of_multi_atom_delete() -> anyhow::Result<()> {
    // The shallow root is the first atom of a delete op that removes "cde".
    // `c` is deleted by the root atom itself, so it is cleared; `d` and `e` are
    // deleted after the root and are placed as in the full history.
    let a = LoroDoc::new();
    a.set_peer_id(1)?;
    a.get_text("t").insert(0, "abcdefgh")?;
    a.commit();
    let c = a
        .get_text("t")
        .get_cursor(2, loro::cursor::Side::Left)
        .unwrap();
    let d = a
        .get_text("t")
        .get_cursor(3, loro::cursor::Side::Left)
        .unwrap();
    let e = a
        .get_text("t")
        .get_cursor(4, loro::cursor::Side::Left)
        .unwrap();

    let b = LoroDoc::new();
    b.set_peer_id(2)?;
    b.import(&a.export(ExportMode::Snapshot)?)?;
    b.get_text("t").delete(2, 3)?;
    b.commit();

    let full = LoroDoc::new();
    full.import(&a.export(ExportMode::Snapshot)?)?;
    full.import(&b.export(ExportMode::all_updates())?)?;

    let shallow = LoroDoc::new();
    shallow.import(
        &full.export(ExportMode::shallow_snapshot(&Frontiers::from(ID::new(
            2, 0,
        ))))?,
    )?;
    assert_eq!(shallow.get_text("t").to_string(), "abfgh");

    assert!(matches!(
        shallow.get_cursor_pos(&c),
        Err(CannotFindRelativePosition::HistoryCleared)
    ));
    assert_eq!(full.get_cursor_pos(&d)?.current.pos, 2);
    assert_eq!(full.get_cursor_pos(&e)?.current.pos, 2);
    assert_eq!(shallow.get_cursor_pos(&d)?.current.pos, 2);
    assert_eq!(shallow.get_cursor_pos(&e)?.current.pos, 2);
    Ok(())
}

#[test]
fn test_cursor_that_can_be_found_when_exporting_shallow_snapshot() -> anyhow::Result<()> {
    let (doc, c) = setup_cursor_doc(true)?;
    let bytes = doc.export(ExportMode::shallow_snapshot_since(ID::new(1, 10)))?;
    let new_doc = import_bytes(&bytes)?;
    assert_eq!(new_doc.get_cursor_pos(&c).unwrap().current.pos, 0);
    Ok(())
}

#[test]
fn test_export_shallow_snapshot_from_shallow_doc() -> anyhow::Result<()> {
    let doc = peer(1);
    gen_action(&doc, 123, 32);
    doc.commit();
    let frontiers = doc.oplog_frontiers();
    gen_action(&doc, 123, 32);
    doc.commit();

    let shallow_doc = from_shallow(&doc, &frontiers);
    let err = shallow_doc
        .export(ExportMode::shallow_snapshot_since(ID::new(1, 16)))
        .expect_err("frontiers before shallow version must error");
    assert!(matches!(err, loro::LoroEncodeError::FrontiersNotFound(..)));
    Ok(())
}

/// Regression for a branch-specific import bug on `feat/diff-text-lca-review`.
///
/// The incoming change is generated normally after a retained post-root
/// change, then the public JSON-update fixture adds its shallow-boundary
/// ancestor as a redundant dependency. This is valid causal history, but ordinary
/// local commits canonicalize redundant frontier ids and cannot create it.
/// Import must use its boundary-aware guard: checkout's conservative guard
/// rejects any mixed dependency set that directly touches the shallow root.
#[test]
fn shallow_doc_accepts_cross_peer_op_whose_deps_include_boundary() -> anyhow::Result<()> {
    let source = peer(9);
    source.get_text("t").insert(0, "r")?;
    source.commit();
    source.get_text("t").insert(1, "o")?;
    source.commit();
    let shallow_root = source.oplog_frontiers();
    let boundary = shallow_root
        .as_single()
        .expect("fixture must have one shallow-boundary id");

    source.set_peer_id(1)?;
    source.get_text("t").insert(2, " retained")?;
    source.commit();
    let retained = source
        .oplog_frontiers()
        .as_single()
        .expect("fixture must have one retained post-root dependency");
    let before_incoming = source.oplog_vv();

    let s = from_shallow(&source, &shallow_root);
    assert!(
        !s.shallow_since_vv().is_empty(),
        "test setup must produce a real shallow trim"
    );
    assert_eq!(s.shallow_since_frontiers(), shallow_root);
    assert!(
        s.get_change(ID::new(9, 0)).is_none(),
        "trimmed history must be absent"
    );
    assert!(
        s.get_change(retained).is_some(),
        "additional dependency must be retained"
    );

    let incoming = source.fork();
    incoming.set_peer_id(2)?;
    let incoming_text = incoming.get_text("t");
    incoming_text.insert(incoming_text.len_unicode(), " Y")?;
    incoming.commit();
    let incoming_id = incoming
        .oplog_frontiers()
        .as_single()
        .expect("incoming change must have one id");
    let mut update = incoming
        .export_json_updates_without_peer_compression(&before_incoming, &incoming.oplog_vv())
        .unwrap();
    assert_eq!(update.changes.len(), 1);
    let actual_deps = &mut update.changes[0].deps;
    assert_eq!(actual_deps.as_slice(), &[retained]);
    actual_deps.push(boundary);

    assert!(actual_deps.contains(&boundary));
    assert!(actual_deps.contains(&retained));
    assert!(actual_deps.len() >= 2);
    assert_ne!(actual_deps.as_slice(), &[boundary]);

    s.import_json_updates(update).expect(
        "shallow doc should accept an update depending on the boundary and retained history",
    );
    let imported = s
        .get_change(incoming_id)
        .expect("the incoming change must be added to the oplog");
    assert_eq!(imported.deps.len(), 2);
    assert_ne!(imported.deps, shallow_root);
    assert!(imported.deps.contains(&boundary));
    assert!(imported.deps.contains(&retained));
    assert_eq!(s.get_deep_value(), incoming.get_deep_value());
    assert!(s.get_text("t").to_string().ends_with(" Y"));

    Ok(())
}

fn doc_with_deleted_styled_text(
    initial: &str,
    secret: &str,
) -> anyhow::Result<(LoroDoc, Frontiers)> {
    let doc = peer(1);
    let text = doc.get_text("text");
    text.insert(0, initial)?;
    let len = initial.chars().count();
    text.mark(0..len, "comment", LoroValue::String(secret.into()))?;
    doc.commit();
    let root_frontiers = doc.oplog_frontiers();
    text.delete(0, len)?;
    doc.commit();
    Ok((doc, root_frontiers))
}

/// Shallow snapshots are documented as a content-redaction mechanism: exporting at the
/// current frontiers is supposed to drop the trimmed history, leaving only the live state.
/// The value of a rich-text style op whose whole range has been deleted must be dropped
/// just like deleted character content is.
///
/// Regression test contributed in <https://github.com/loro-dev/loro/pull/1057> by @nightscape.
#[test]
fn shallow_snapshot_drops_deleted_text_and_dead_style_values() -> anyhow::Result<()> {
    const SECRET_STYLE_VALUE: &str = "SECRET-STYLE-VALUE-e5f1";
    const SECRET_TEXT: &str = "SECRET-TEXT-a7b2";

    let (doc, _) = doc_with_deleted_styled_text(SECRET_TEXT, SECRET_STYLE_VALUE)?;

    // Both secrets are unreachable through every read API.
    assert_eq!(doc.get_text("text").to_string(), "");
    let live_state = format!("{:?}", doc.get_deep_value());
    assert!(!live_state.contains(SECRET_TEXT));
    assert!(!live_state.contains(SECRET_STYLE_VALUE));

    let shallow = doc.export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))?;
    assert!(
        !bytes_contain(&shallow, SECRET_TEXT),
        "deleted text content must not survive a shallow snapshot"
    );
    assert!(
        !bytes_contain(&shallow, SECRET_STYLE_VALUE),
        "style value of a fully deleted range must not survive a shallow snapshot"
    );

    // Re-export from the imported shallow doc (the reuse-existing-root-bytes path)
    // must stay clean and importable.
    let imported = import_bytes(&shallow)?;
    let reexported = imported.export(ExportMode::shallow_snapshot(&imported.oplog_frontiers()))?;
    assert!(
        !bytes_contain(&reexported, SECRET_STYLE_VALUE),
        "style value must not survive re-export of an imported shallow snapshot"
    );
    let imported_again = import_bytes(&reexported)?;
    assert_eq!(imported_again.get_deep_value(), doc.get_deep_value());
    Ok(())
}

fn hl_style_cfg(expand: ExpandType) -> StyleConfigMap {
    let mut map = StyleConfigMap::new();
    map.insert("hl".into(), StyleConfig { expand });
    map
}

fn assert_collapsed_style_roundtrip(
    expand: ExpandType,
    style_val: &str,
    expect_kept: bool,
) -> anyhow::Result<()> {
    let a = peer(1);
    a.config_text_style(hl_style_cfg(expand));
    let ta = a.get_text("text");
    ta.insert(0, "abcd")?;
    ta.mark(1..3, "hl", LoroValue::String(style_val.into()))?;
    a.commit();
    ta.delete(1, 2)?;
    a.commit();

    let bytes = a.export(ExportMode::shallow_snapshot(&a.oplog_frontiers()))?;
    if !expect_kept {
        assert!(
            !bytes_contain(&bytes, style_val),
            "expand={expand:?}: dead style value must be redacted"
        );
    }

    let b = LoroDoc::new();
    b.config_text_style(hl_style_cfg(expand));
    b.import(&bytes)?;

    // Typing into the collapsed range picks up live styles (or stays clean when redacted).
    ta.insert(1, "x")?;
    a.commit();
    send(&a, &b);

    let rendered_a = format!("{:?}", ta.get_richtext_value());
    let rendered_b = format!("{:?}", b.get_text("text").get_richtext_value());
    assert_eq!(rendered_a, rendered_b, "expand={expand:?}");
    if expect_kept {
        assert!(rendered_b.contains(style_val));
    }
    Ok(())
}

/// An empty both-expand style pair still captures future inserts, so its value is
/// live data: redacting it would diverge from full-history replicas. It must be
/// kept, and both replicas must agree after typing into the collapsed range.
#[test]
fn shallow_snapshot_keeps_live_both_expand_style_value() -> anyhow::Result<()> {
    assert_collapsed_style_roundtrip(ExpandType::Both, "BOTH-EXPAND-VALUE", true)
}

/// A style that is alive at the requested shallow root and only dies in the
/// retained tail must keep its value: the imported doc can check out back to the
/// root and must render it. Re-exporting at the tip then drops it.
#[test]
fn shallow_snapshot_keeps_style_alive_at_root_and_redacts_on_reexport() -> anyhow::Result<()> {
    let (doc, root_frontiers) = doc_with_deleted_styled_text("hello", "KEEP-ME-42")?;

    let imported = from_shallow(&doc, &root_frontiers);
    assert_eq!(imported.get_text("text").to_string(), "");
    imported.checkout(&root_frontiers)?;
    let styled = format!("{:?}", imported.get_text("text").get_richtext_value());
    assert!(styled.contains("KEEP-ME-42"));
    imported.checkout_to_latest();

    // At the imported doc's tip the pair is dead, so a re-export rooted there
    // must drop the value.
    let reexported = imported.export(ExportMode::shallow_snapshot(&imported.oplog_frontiers()))?;
    assert!(!bytes_contain(&reexported, "KEEP-ME-42"));
    Ok(())
}

/// When the retained-op count exceeds the threshold the export also carries the
/// encoded latest state, which contains the same dead anchors and must be
/// redacted with the same pair set.
#[test]
fn shallow_snapshot_with_latest_state_bytes_redacts_dead_style_values() -> anyhow::Result<()> {
    let (doc, _) = doc_with_deleted_styled_text("secret", "SECRET-STYLE-9d3c")?;
    let start = doc.oplog_frontiers();

    // Make the latest text state differ from the root state so its entry
    // survives `remove_same` and must be redacted via the whitelist, and push
    // the retained-op count above the no-latest-state threshold.
    doc.get_text("text").insert(0, "later")?;
    let list = doc.get_list("filler");
    for i in 0..300 {
        list.push(i)?;
    }
    doc.commit();

    let bytes = doc.export(ExportMode::shallow_snapshot(&start))?;
    assert!(!bytes_contain(&bytes, "SECRET-STYLE-9d3c"));
    assert_eq!(import_bytes(&bytes)?.get_deep_value(), doc.get_deep_value());
    Ok(())
}

#[test]
fn state_only_snapshot_redacts_dead_style_values() -> anyhow::Result<()> {
    let (doc, _) = doc_with_deleted_styled_text("abc", "SECRET-SO-77")?;
    let f = doc.oplog_frontiers();
    let bytes = doc.export(ExportMode::state_only(Some(&f)))?;
    assert!(!bytes_contain(&bytes, "SECRET-SO-77"));
    assert_eq!(import_bytes(&bytes)?.get_text("text").to_string(), "");
    Ok(())
}

/// Dead pairs of every non-both expand kind are redacted, and typing at the
/// collapsed position behaves identically on the exporter and the shallow
/// replica afterwards.
#[test]
fn shallow_snapshot_redacts_dead_styles_for_all_non_both_expands() -> anyhow::Result<()> {
    for expand in [ExpandType::After, ExpandType::Before, ExpandType::None] {
        assert_collapsed_style_roundtrip(expand, "SECRET-EXP-11", false)?;
    }
    Ok(())
}

fn export_fast_and_checkout_shallow(
    doc: &LoroDoc,
    f: &Frontiers,
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let fast = doc.export(ExportMode::shallow_snapshot(f))?;
    doc.checkout(&Frontiers::default())?;
    let old = doc.export(ExportMode::shallow_snapshot(f))?;
    doc.checkout_to_latest();
    Ok((fast, old))
}

/// The forward-replay fast path (attached doc at latest) and the checkout
/// path (detached doc) must produce shallow snapshots that are semantically
/// identical: both import to the same state with the same shallow metadata.
/// They are not required to be byte-identical.
#[test]
fn shallow_export_forward_replay_matches_checkout_path() -> anyhow::Result<()> {
    let doc = peer(1);

    // Phase 1 (before the shallow root F): content on every container type,
    // plus an accessed-but-op-less root container and a text whose content is
    // deleted before F — these are the cases where the replay doc's store can
    // diverge from the live store.
    doc.get_map("map").insert("a", 1)?;
    doc.get_list("list").insert(0, "l0")?;
    doc.get_text("text").insert(0, "hello")?;
    let movable = doc.get_movable_list("movable");
    movable.insert(0, "m0")?;
    movable.insert(1, "m1")?;
    let tree = doc.get_tree("tree");
    tree.enable_fractional_index(0);
    let root = tree.create(loro::TreeParentId::Root)?;
    tree.create(root)?;
    let _accessed_but_empty = doc.get_text("empty_text");
    doc.get_text("text").delete(0, 2)?;
    doc.commit();
    let f = doc.oplog_frontiers();

    // Phase 2 (after F): one big-atom insert pushes the tail past both the
    // 256-op overlay threshold and the 65536-op forward-replay gate
    // (`MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE` in
    // loro-internal/src/encoding/shallow_snapshot.rs), so the attached export
    // really exercises the fast path with a latest-state overlay. A big-atom
    // insert keeps the test cheap: 70k atomic ops in a single change.
    doc.get_text("text").insert(3, &"y".repeat(70_000))?;
    doc.get_map("map").insert("b", 2)?;
    doc.get_list("list").insert(1, "l1")?;
    doc.get_text("text").insert(3, " world")?;
    movable.mov(0, 1)?;
    doc.commit();

    let (fast, old) = export_fast_and_checkout_shallow(&doc, &f)?;

    // Full metadata and retained history must match, not just the state.
    let fast_meta = LoroDoc::decode_import_blob_meta(&fast, false)?;
    let old_meta = LoroDoc::decode_import_blob_meta(&old, false)?;
    assert_eq!(fast_meta.mode, old_meta.mode);
    assert_eq!(fast_meta.start_frontiers, f);
    assert_eq!(old_meta.start_frontiers, f);
    assert_eq!(fast_meta.change_num, old_meta.change_num);
    assert_eq!(
        format!("{:?}", fast_meta.partial_start_vv),
        format!("{:?}", old_meta.partial_start_vv)
    );
    assert_eq!(
        format!("{:?}", fast_meta.partial_end_vv),
        format!("{:?}", old_meta.partial_end_vv)
    );

    let fast_doc = import_bytes(&fast)?;
    let old_doc = import_bytes(&old)?;

    assert_eq!(fast_doc.get_deep_value(), doc.get_deep_value(), "forward");
    assert_eq!(old_doc.get_deep_value(), doc.get_deep_value(), "checkout");
    assert_eq!(fast_doc.get_deep_value(), old_doc.get_deep_value());
    assert_eq!(fast_doc.shallow_since_frontiers(), f);
    assert_eq!(old_doc.shallow_since_frontiers(), f);
    assert_eq!(fast_doc.len_changes(), old_doc.len_changes());
    assert_eq!(fast_doc.len_ops(), old_doc.len_ops());
    assert_eq!(fast_doc.oplog_vv(), old_doc.oplog_vv());
    assert_eq!(fast_doc.oplog_frontiers(), old_doc.oplog_frontiers());

    let vv_pairs = |d: &LoroDoc| {
        let mut pairs: Vec<(u64, i32)> = d
            .shallow_since_vv()
            .iter()
            .map(|(peer, counter)| (*peer, *counter))
            .collect();
        pairs.sort_unstable();
        pairs
    };
    assert_eq!(vv_pairs(&fast_doc), vv_pairs(&old_doc));
    assert!(fast_doc.is_shallow() && old_doc.is_shallow());
    // The accessed-but-op-less root container must survive both paths. Check
    // existence BEFORE materializing it: `get_text` would create the root on
    // access and prove nothing.
    for (name, d) in [("forward", &fast_doc), ("checkout", &old_doc)] {
        assert!(d.is_shallow(), "{name}");
        assert!(
            d.has_container(&ContainerID::new_root("empty_text", ContainerType::Text)),
            "{name}: op-less root container must survive the shallow export"
        );
        assert_eq!(d.get_text("empty_text").to_string(), "", "{name}");
    }

    Ok(())
}

/// A root container deleted before the shallow root must stay deleted in the
/// exported root state: the forward-replay path mirrors the live doc's
/// deleted-root set, so the replay doc's flush drops the empty entry instead
/// of resurrecting it.
///
/// Covers deleted-before-F and deleted-after-F, each with and without the
/// latest-state overlay (>256 tail ops).
#[test]
fn shallow_export_deleted_root_containers_match_checkout_path() -> anyhow::Result<()> {
    for with_overlay in [false, true] {
        // `doomed_before` is deleted before F; `doomed_after` is deleted after
        // F but has content at F that must survive in the root state.
        let doc = peer(1);
        doc.get_text("doomed_before").insert(0, "secret")?;
        doc.get_text("doomed_after").insert(0, "at-f-content")?;
        doc.get_map("kept").insert("before", 1)?;
        doc.commit();
        doc.delete_root_container(ContainerID::new_root("doomed_before", ContainerType::Text));
        doc.commit();
        let f = doc.oplog_frontiers();

        // The forward-replay gate (`MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE`
        // in loro-internal/src/encoding/shallow_snapshot.rs) requires >= 65536
        // retained ops, which always implies an overlay; the no-overlay case
        // below therefore exercises the checkout path's absolute semantics,
        // and the overlay case exercises fast-path vs checkout-path parity.
        // The big-atom variant keeps the test cheap: 70k atomic ops in a
        // single change.
        if with_overlay {
            doc.get_text("kept_text").insert(0, &"t".repeat(70_000))?;
        } else {
            for i in 0..4 {
                doc.get_map("kept").insert(&format!("k{i}"), i as i64)?;
            }
        }
        doc.commit();
        doc.delete_root_container(ContainerID::new_root("doomed_after", ContainerType::Text));
        doc.commit();

        let (fast, slow) = export_fast_and_checkout_shallow(&doc, &f)?;

        let fast_doc = LoroDoc::from_snapshot(&fast)?;
        let slow_doc = LoroDoc::from_snapshot(&slow)?;
        assert_eq!(
            fast_doc.get_deep_value(),
            slow_doc.get_deep_value(),
            "with_overlay={with_overlay}"
        );
        // Imported docs don't carry the source's deleted-root display config
        // (both export paths behave the same here): a root deleted after F
        // replays to an empty value and shows up as such, while the live doc
        // hides it. A root deleted before F must not appear at all.
        let live = doc.get_deep_value();
        let live_map = live.as_map().unwrap();
        let fast_latest = fast_doc.get_deep_value();
        let fast_map = fast_latest.as_map().unwrap();
        for (k, v) in live_map.iter() {
            assert_eq!(
                fast_map.get(k),
                Some(v),
                "with_overlay={with_overlay} key {k}"
            );
        }
        assert_eq!(fast_map.len(), live_map.len() + 1);
        if !with_overlay {
            // The retained tail replays the deletion's clear ops, so the root
            // ends up empty at the latest version.
            assert_eq!(
                fast_map.get("doomed_after"),
                Some(&LoroValue::String("".into())),
            );
        }
        assert!(
            !fast_map.contains_key("doomed_before"),
            "with_overlay={with_overlay}: root deleted before F must not be resurrected"
        );

        // The root state at F must still render the after-F-deleted content:
        // check out both imported docs to F and compare.
        fast_doc.checkout(&f)?;
        slow_doc.checkout(&f)?;
        assert_eq!(fast_doc.get_deep_value(), slow_doc.get_deep_value());
        if !with_overlay {
            assert_eq!(
                fast_doc.get_text("doomed_after").to_string(),
                "at-f-content",
                "root state must keep content deleted after F"
            );
        }
        // NOTE: with the overlay, a checkout back to F on the imported doc
        // doubles the after-F-deleted content on BOTH paths — a pre-existing
        // overlay/checkout quirk reproduced on the base commit, unrelated to
        // the forward-replay path.
        assert!(
            !fast_doc
                .get_deep_value()
                .as_map()
                .unwrap()
                .contains_key("doomed_before"),
            "with_overlay={with_overlay}: root deleted before F must not be resurrected"
        );
        fast_doc.checkout_to_latest();
        slow_doc.checkout_to_latest();

        // Same retained history and shallow metadata.
        let fast_meta = LoroDoc::decode_import_blob_meta(&fast, false)?;
        let slow_meta = LoroDoc::decode_import_blob_meta(&slow, false)?;
        assert_eq!(fast_meta.start_frontiers, slow_meta.start_frontiers);
        assert_eq!(fast_meta.change_num, slow_meta.change_num);
        assert_eq!(fast_doc.len_changes(), slow_doc.len_changes());
        assert_eq!(fast_doc.len_ops(), slow_doc.len_ops());
        assert_eq!(fast_doc.oplog_vv(), slow_doc.oplog_vv());
        assert_eq!(fast_doc.oplog_vv(), doc.oplog_vv());
    }

    Ok(())
}

/// Regression test for loro-dev/loro#1361 (Section D) at the public `loro` API
/// layer with >= 65,536 retained ops (the release-build forward-replay threshold).
#[test]
fn shallow_export_forward_replay_with_post_root_tree_mergeable_child() -> anyhow::Result<()> {
    let doc = peer(1);
    let tree = doc.get_tree("t");
    let pre_node = tree.create(loro::TreeParentId::Root)?;
    tree.get_meta(pre_node)?.insert("name", "a")?;
    doc.commit();
    let root = doc.oplog_frontiers();

    // Post-root tree node with nested mergeable containers.
    let post_node = tree.create(loro::TreeParentId::Root)?;
    let props = tree.get_meta(post_node)?.ensure_mergeable_map("props")?;
    props.insert("w", 1)?;
    let nested = props.ensure_mergeable_map("nested")?;
    nested.insert("h", 2)?;
    // Push retained ops past 65,536 in a single cheap op to trigger forward replay.
    doc.get_text("filler").insert(0, &"x".repeat(70_000))?;
    doc.commit();

    let (fast, slow) = export_fast_and_checkout_shallow(&doc, &root)?;
    let expected = doc.get_deep_value();

    let fast_doc = import_bytes(&fast)?;
    let slow_doc = import_bytes(&slow)?;
    assert_eq!(fast_doc.get_deep_value(), expected);
    assert_eq!(slow_doc.get_deep_value(), expected);
    assert_eq!(fast_doc.shallow_since_frontiers(), root);
    assert_eq!(fast_doc.oplog_vv(), doc.oplog_vv());

    // Source doc stays usable after export.
    doc.get_map("after").insert("ok", true)?;
    doc.commit();
    assert_eq!(
        doc.get_map("after")
            .get_deep_value()
            .as_map()
            .unwrap()
            .get("ok"),
        Some(&LoroValue::Bool(true))
    );

    Ok(())
}
