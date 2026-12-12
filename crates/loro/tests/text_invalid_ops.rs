//! Forged Text ops whose positions lie past the end of the text used to panic
//! inside the doc locks (loro-dev/loro#1160). They are now rejected with `Err`
//! and leave the document untouched and usable, like out-of-bounds List and
//! MovableList ops.

mod invalid_ops_support;

use invalid_ops_support::{
    assert_rejected_any_err, assert_rejected_decode_err, assert_remote_sync,
    assert_same_result_on_every_import_path, decode_base64, doc_with_peer,
    forged_json_to_binary_update, json_change, json_op, json_updates, single_change, DocSnapshot,
};
use loro::{ExportMode, Frontiers, IdSpan, LoroDoc, LoroError, LoroValue, ToJson, ID};
use serde_json::{json, Value};

const TEXT: &str = "cid:root-t:Text";

/// Peer 1 writes `"ab"` (counters/lamports 0..=1).
fn base() -> LoroDoc {
    let doc = doc_with_peer(1);
    doc.get_text("t").insert(0, "ab").unwrap();
    doc.commit();
    doc
}

/// `base()` plus a concurrent edit by peer 2, so the forged op is not a plain
/// fast-forward of the state.
fn base_with_concurrent_edit() -> LoroDoc {
    let doc = doc_with_peer(2);
    doc.get_text("t").insert(0, "xy").unwrap();
    doc.commit();
    doc.import(&base().export(ExportMode::all_updates()).unwrap())
        .unwrap();
    doc
}

/// A single change by peer 1, causally after `base()`, holding `ops`, plus the next counter.
fn forged_ops_with_end(ops: &[Value]) -> (String, i32) {
    let mut counter = 2;
    let ops: Vec<Value> = ops
        .iter()
        .map(|content| {
            let op = json_op(TEXT, counter, content.clone());
            counter += match content["type"].as_str().unwrap() {
                "insert" => content["text"].as_str().unwrap().chars().count() as i64,
                "delete" => content["len"].as_i64().unwrap().abs(),
                _ => 1,
            };
            op
        })
        .collect();
    (
        single_change(&["1"], "2@0", &["1@0"], 2, ops),
        counter as i32,
    )
}

fn forged_ops(ops: &[Value]) -> String {
    forged_ops_with_end(ops).0
}

fn forged(op: Value) -> String {
    forged_ops(&[op])
}

fn mark(start: u32, end: u32) -> Vec<Value> {
    vec![
        json!({"type": "mark", "start": start, "end": end, "style_key": "bold", "style_value": true, "info": 0}),
        json!({"type": "mark_end"}),
    ]
}

/// The doc still accepts local edits and valid remote updates after a rejected import.
fn assert_usable(doc: &LoroDoc) {
    let text = doc.get_text("t");
    let len = text.len_unicode();
    text.insert(len, "!").unwrap();
    text.mark(0..1, "italic", true).unwrap();
    text.delete(0, 1).unwrap();
    doc.commit();
    assert_eq!(text.len_unicode(), len);

    assert_remote_sync(doc, ExportMode::all_updates(), None, |remote| {
        remote.get_text("t").insert(0, "r").unwrap();
    });
}

fn assert_rejected(doc: &LoroDoc, json: String) {
    let before = DocSnapshot::of_text(doc, "t");
    let result = doc.import_json_updates(json);
    assert_rejected_decode_err(doc, result, &before, assert_usable);
}

fn assert_json_rejected_on_bases(json: &str, also_detached: bool) {
    assert_rejected(&base(), json.to_string());
    assert_rejected(&base_with_concurrent_edit(), json.to_string());
    if also_detached {
        let detached = base();
        detached.detach();
        let before = DocSnapshot::of_text(&detached, "t");
        let res = detached.import_json_updates(json);
        assert_rejected_any_err(&detached, res, &before, assert_usable);
    }
}

fn assert_binary_rejected(bytes: &[u8], include_empty_and_detached: bool) {
    let blob = bytes.to_vec();
    for (doc, batch) in [
        (base(), false),
        (base(), true),
        (base_with_concurrent_edit(), false),
        (base_with_concurrent_edit(), true),
    ] {
        let before = DocSnapshot::of_text(&doc, "t");
        let res = if batch {
            doc.import_batch(std::slice::from_ref(&blob))
        } else {
            doc.import(bytes)
        };
        assert!(!doc.is_detached());
        assert_rejected_any_err(&doc, res, &before, assert_usable);
    }
    if include_empty_and_detached {
        let empty = LoroDoc::new();
        assert!(empty.import(bytes).is_err());
        assert!(empty.import_batch(std::slice::from_ref(&blob)).is_err());
        assert_eq!(empty.get_deep_value(), LoroValue::Map(Default::default()));
        assert_usable(&empty);

        let detached = base();
        detached.detach();
        let before = DocSnapshot::of_text(&detached, "t");
        assert_rejected_any_err(&detached, detached.import(bytes), &before, assert_usable);
    }
}

fn out_of_bounds_ops() -> Vec<Vec<Value>> {
    vec![
        // loro-dev/loro#1160
        vec![json!({"type": "insert", "pos": 3, "text": "x"})],
        vec![json!({"type": "insert", "pos": 100, "text": "x"})],
        vec![json!({"type": "delete", "pos": 1, "len": 2, "start_id": "1@0"})],
        vec![json!({"type": "delete", "pos": 2, "len": 1, "start_id": "1@0"})],
        // A reversed delete removes `pos + len + 1..=pos`.
        vec![json!({"type": "delete", "pos": 2, "len": -2, "start_id": "1@0"})],
        vec![json!({"type": "delete", "pos": 5, "len": -2, "start_id": "1@0"})],
        mark(0, 3),
        mark(3, 4),
        mark(1, 9),
        // Out of bounds only after an earlier op of the same change.
        vec![
            json!({"type": "delete", "pos": 0, "len": 2, "start_id": "0@0"}),
            json!({"type": "insert", "pos": 1, "text": "x"}),
        ],
    ]
}

#[test]
fn text_insert_past_end_is_rejected() {
    // The exact repro from loro-dev/loro#1160.
    assert_rejected(
        &base(),
        forged(json!({"type": "insert", "pos": 3, "text": "x"})),
    );
}

#[test]
fn out_of_bounds_text_ops_are_rejected() {
    for ops in out_of_bounds_ops() {
        assert_json_rejected_on_bases(&forged_ops(&ops), false);
    }
}

#[test]
fn out_of_bounds_text_ops_are_rejected_in_binary_imports() {
    let base_doc = base();
    for ops in out_of_bounds_ops() {
        let update = forged_json_to_binary_update(&base_doc, forged_ops(&ops));
        assert_binary_rejected(&update, false);
    }
}

#[test]
fn in_bounds_text_ops_still_import() {
    let cases = [
        (
            vec![json!({"type": "insert", "pos": 2, "text": "x"})],
            "abx",
        ),
        (
            vec![json!({"type": "delete", "pos": 0, "len": 2, "start_id": "0@0"})],
            "",
        ),
        (
            vec![json!({"type": "delete", "pos": 1, "len": -2, "start_id": "1@0"})],
            "",
        ),
        (mark(0, 2), "ab"),
        (mark(1, 2), "ab"),
    ];
    for (ops, expected) in cases {
        let (json, end) = forged_ops_with_end(&ops);
        assert_same_result_on_every_import_path(
            base,
            IdSpan::new(1, 2, end),
            json.clone(),
            json!({"t": expected}),
            assert_usable,
        );

        let doc = base_with_concurrent_edit();
        doc.import_json_updates(json).unwrap();
        assert_usable(&doc);
    }
}

fn map_and_oob_text_changes() -> (Value, Value) {
    (
        json_change(
            "2@0",
            &["1@0"],
            2,
            vec![json_op(
                "cid:root-meta:Map",
                2,
                json!({"type": "insert", "key": "k", "value": 1}),
            )],
        ),
        json_change(
            "3@0",
            &["2@0"],
            3,
            vec![json_op(
                TEXT,
                3,
                json!({"type": "insert", "pos": 3, "text": "x"}),
            )],
        ),
    )
}

#[test]
fn out_of_bounds_text_op_after_map_change_in_same_import_is_rejected() {
    // The forged change depends on a map-only change of the same import, so its
    // deps are not in the DAG when the import starts.
    let (map_change, forged_text) = map_and_oob_text_changes();
    assert_rejected(&base(), json_updates(&["1"], vec![map_change, forged_text]));
}

#[test]
fn map_only_import_that_unlocks_parked_out_of_bounds_text_op_is_rejected() {
    let (map_change, forged_text) = map_and_oob_text_changes();
    let doc = base();
    // Its dep is missing, so the forged change is parked, not validated yet.
    let status = doc
        .import_json_updates(json_updates(&["1"], vec![forged_text]))
        .unwrap();
    assert!(status.pending.is_some());
    // It stays parked under this doc's own peer, which cannot write under it. The
    // rejected import must leave the doc usable for any other peer.
    assert!(matches!(
        doc.get_text("t").insert(0, "z"),
        Err(LoroError::ConcurrentOpsWithSamePeerID { peer: 1, .. })
    ));
    doc.set_peer_id(2).unwrap();
    // The map-only import unlocks it, so it must still get a rollback scope.
    assert_rejected(&doc, json_updates(&["1"], vec![map_change]));
}

#[test]
fn legacy_split_character_mark_preserves_later_edits() {
    // loro-crdt 1.20.0, peer 1: insert "a😀b", mark_utf16(2..3, "bold", true),
    // insert "X" before b, delete b at entity index 5, insert "!". The original
    // writer saw plain text. The two style anchors still count towards index 5.
    let bytes = decode_base64(
        "bG9ybwAAAAAAAAAAAAAAAC82cfAABGMACAAIARABAQAAAAAAAAABAQAAAAAABQEAAAEABgEEAQIAAgcEYm9sZAF0ABoBBAIMAAcLAAQDBAYDBwsFDAAFCQUEAQMKAQsBAwIBAAIBBAIBAg8GYfCfmIBihAAAAQFYASE=",
    );
    let doc = doc_with_peer(2);
    doc.import(&bytes).unwrap();
    let text = doc.get_text("t");
    let expected = json!([{"insert": "a😀X!"}]);
    assert_eq!(text.get_richtext_value().to_json_value(), expected);
    assert_eq!(doc.oplog_frontiers(), Frontiers::from_id(ID::new(1, 7)));

    // Just before, between and after the two anchors.
    for counter in 2..=4 {
        doc.checkout(&Frontiers::from_id(ID::new(1, counter)))
            .unwrap();
        assert_eq!(
            text.get_richtext_value().to_json_value(),
            json!([{"insert": "a😀b"}])
        );
    }
    doc.try_attach().unwrap();
    assert_eq!(text.get_richtext_value().to_json_value(), expected);
    doc.import(&bytes).unwrap();
    let copy = LoroDoc::new();
    let history = doc
        .export_json_updates(&Default::default(), &doc.oplog_vv())
        .unwrap();
    copy.import_json_updates(history).unwrap();
    assert_eq!(copy.oplog_vv(), doc.oplog_vv());
    assert_eq!(copy.get_text("t").to_delta(), text.to_delta());
    assert!(text.mark(2..2, "bold", true).is_err());
    assert_usable(&doc);
}

#[test]
fn noncanonical_empty_and_inverted_text_mark_ranges_are_rejected() {
    for ops in [mark(0, 0), mark(1, 1), mark(2, 2), mark(1, 0), mark(2, 1)] {
        assert_json_rejected_on_bases(&forged_ops(&ops), true);
    }

    // Even with legacy writer flags, a pair past the last entity must fail
    // state validation and roll back the entire import.
    let mut ops = mark(3, 3);
    ops[0]["info"] = json!(0x84);
    let update = forged_ops(&ops);
    assert_json_rejected_on_bases(&update, false);
    assert_binary_rejected(&forged_json_to_binary_update(&base(), update), false);
}

#[test]
fn malformed_binary_mark_start_length_overflow_is_rejected() {
    // 124-byte FastUpdates payload found by checksum-aware fuzzing:
    // decodes a Text MarkStart with prop = -1 (start = u32::MAX) and mark.len = 2,
    // which used to overflow `prop as u32 + mark.len` during decode_op.
    const FUZZ_CRASH_HEX: &str = concat!(
        "6c6f726f000000000000030000000000959fddf1000465110511380111011500",
        "0000000100000001010000000000050100000100060104010200040d04626f6c",
        "6402686c0474657874001e01040609000000000006090607030a090609050c00",
        "0c00060901010101010011012184020000860a01050679656c6c6f77",
    );
    let bytes: Vec<u8> = (0..FUZZ_CRASH_HEX.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&FUZZ_CRASH_HEX[i..i + 2], 16).unwrap())
        .collect();

    assert_binary_rejected(&bytes, true);
}
