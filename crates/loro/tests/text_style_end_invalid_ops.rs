//! A text `StyleEnd` op whose previous op is not its `StyleStart` used to panic in
//! the richtext diff calculator (`style_for_end_anchor`) while the doc held its
//! locks, leaving the doc unusable (loro-dev/loro#1254). Such imports are now
//! rejected with `Err` and leave the document untouched and usable.

mod invalid_ops_support;

use invalid_ops_support::{
    assert_rejected_any_err, assert_rejected_decode_err, assert_remote_sync, decode_base64,
    doc_with_peer, json_op, single_change, DocSnapshot,
};
use loro::{ExportMode, IdSpan, LoroDoc};
use serde_json::{json, Value};

/// Peer 1 inserts "hello" into root text "t" (counters/lamports 0..=4).
fn base() -> LoroDoc {
    let doc = doc_with_peer(1);
    doc.get_text("t").insert(0, "hello").unwrap();
    doc.commit();
    doc
}

/// A single change by peer 1, causally after `base()`, holding `ops` from counter 5.
fn forged(ops: Vec<Value>) -> String {
    let ops: Vec<Value> = ops
        .into_iter()
        .enumerate()
        .map(|(i, mut op)| {
            op["counter"] = json!(5 + i);
            op
        })
        .collect();
    single_change(&["1"], "5@0", &["4@0"], 5, ops)
}

fn mark_end_on(container: &str) -> Value {
    json!({"container": container, "content": {"type": "mark_end"}})
}

fn mark_on(container: &str) -> Value {
    json!({
        "container": container,
        "content": {
            "type": "mark",
            "start": 0,
            "end": 2,
            "style_key": "bold",
            "style_value": true,
            "info": 0,
        }
    })
}

/// The doc still accepts local edits and valid remote updates after a rejected import.
fn assert_usable(doc: &LoroDoc) {
    let text = doc.get_text("t");
    let len = text.len_unicode();
    text.insert(0, "x").unwrap();
    doc.commit();
    assert_eq!(text.len_unicode(), len + 1);

    assert_remote_sync(doc, ExportMode::Snapshot, Some(9), |remote| {
        remote.get_text("t").insert(0, "remote").unwrap();
    });
}

fn assert_json_rejected(doc: &LoroDoc, json: String) {
    let before = DocSnapshot::of(doc);
    let result = doc.import_json_updates(json);
    assert_rejected_decode_err(doc, result, &before, assert_usable);
}

/// One peer inserts "hello" into root text "t".
const ISSUE_1254_BASE: &str =
    "bG9ybwAAAAAAAAAAAAAAAM2Gk5MABD4ABQAFARABAQAAAAAAAAABAQAAAAAABQEAAAEABgEEAQIAAAIBdAAOAQQCAQACAQACAQUCAQUABgVoZWxsbw==";
/// The next update from that peer (insert "ab" at 0) with byte 74 changed from
/// 0x05 to 0x00 and the checksum recomputed.
const ISSUE_1254_UPDATE: &str =
    "bG9ybwAAAAAAAAAAAAAAAPGPTawABDwFAgUCAREBAQAAAAAAAAAAAQEAAAAAAAUBAAABAAYBBAECAAACAXQADgEEAgEAAgEAAgEAAgECAAMCYWI=";

/// The malformed update from loro-dev/loro#1254, imported on top of its base.
#[test]
fn issue_1254_malformed_update_is_rejected() {
    let base = decode_base64(ISSUE_1254_BASE);
    let update = decode_base64(ISSUE_1254_UPDATE);

    let doc = LoroDoc::new();
    doc.import(&base).unwrap();
    let before = DocSnapshot::of(&doc);
    assert_rejected_any_err(&doc, doc.import(&update), &before, assert_usable);
}

#[test]
fn style_end_after_insert_is_rejected() {
    assert_json_rejected(&base(), forged(vec![mark_end_on("cid:root-t:Text")]));
}

#[test]
fn style_end_after_insert_is_rejected_when_detached() {
    let doc = base();
    doc.detach();
    assert_json_rejected(&doc, forged(vec![mark_end_on("cid:root-t:Text")]));
}

#[test]
fn style_end_after_style_start_in_other_text_is_rejected() {
    assert_json_rejected(
        &base(),
        forged(vec![
            mark_on("cid:root-other:Text"),
            mark_end_on("cid:root-t:Text"),
        ]),
    );
}

#[test]
fn style_end_after_map_op_is_rejected() {
    assert_json_rejected(
        &base(),
        forged(vec![
            json!({
                "container": "cid:root-m:Map",
                "content": {"type": "insert", "key": "k", "value": 1}
            }),
            mark_end_on("cid:root-t:Text"),
        ]),
    );
}

#[test]
fn style_end_as_first_op_of_peer_is_rejected() {
    let doc = doc_with_peer(2);
    let json = single_change(
        &["1"],
        "0@0",
        &[],
        0,
        vec![json_op("cid:root-t:Text", 0, json!({"type": "mark_end"}))],
    );
    assert_json_rejected(&doc, json);
}

/// An honest mark whose `StyleStart` and `StyleEnd` arrive in different updates is
/// still accepted, attached and detached.
#[test]
fn style_end_split_from_its_start_is_accepted() {
    let src = base();
    src.get_text("t").mark(0..2, "bold", true).unwrap();
    src.commit();
    // Counter 5 is the StyleStart, counter 6 the StyleEnd.
    let start = src
        .export(ExportMode::updates_in_range(vec![IdSpan::new(1, 5, 6)]))
        .unwrap();
    let end = src
        .export(ExportMode::updates_in_range(vec![IdSpan::new(1, 6, 7)]))
        .unwrap();

    for detached in [false, true] {
        let doc = base();
        if detached {
            doc.detach();
        }
        doc.import(&start).unwrap();
        doc.import(&end).unwrap();
        doc.try_attach().unwrap();
        assert_eq!(doc.get_deep_value(), src.get_deep_value());
        assert_eq!(
            doc.get_text("t").get_richtext_value(),
            src.get_text("t").get_richtext_value()
        );
    }
}
