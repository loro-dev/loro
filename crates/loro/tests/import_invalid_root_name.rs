use loro::{ExportMode, LoroDoc, LoroError, LoroValue};
use std::collections::HashMap;
use xxhash_rust::xxh32::xxh32;

const ISSUE_1408_UPDATE_HEX: &str = "6c6f726f000000000000000000000000f99397c700047500010101011b020200000000000000010000000000000001010101010100000000050100000100060104010000081d02623106706172656e7404726f6c650474657874086d65730061676573000e010402010002010002010b020101001708030105026131020504757365720305067365636f6e64";

fn decode_hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn resign_loro_blob(bytes: &mut [u8]) {
    let checksum = xxh32(&bytes[20..], u32::from_le_bytes(*b"LORO"));
    bytes[16..20].copy_from_slice(&checksum.to_le_bytes());
}

fn build_base_doc() -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let mut a1 = HashMap::new();
    a1.insert("parent".to_owned(), LoroValue::Null);
    a1.insert("role".to_owned(), LoroValue::from("user"));
    a1.insert("text".to_owned(), LoroValue::from("first"));
    doc.get_map("messages")
        .insert("a1", LoroValue::from(a1))
        .unwrap();
    doc.commit();
    doc
}

/// Mutate the root name `"messages"` inside an exported update and recompute its xxh32 checksum.
fn make_update_with_mutated_root_name(replacement: &[u8]) -> Vec<u8> {
    let src = LoroDoc::new();
    src.set_peer_id(2).unwrap();
    src.get_map("messages").insert("k", "v").unwrap();
    src.commit();
    let mut bytes = src.export(ExportMode::all_updates()).unwrap();
    let needle = b"\x08messages";
    let pos = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("root name length-prefixed entry should be present in update");
    assert!(replacement.len() < 128);
    let mut out = Vec::with_capacity(bytes.len() - needle.len() + 1 + replacement.len());
    out.extend_from_slice(&bytes[..pos]);
    out.push(replacement.len() as u8);
    out.extend_from_slice(replacement);
    out.extend_from_slice(&bytes[pos + needle.len()..]);

    // Also update the length-prefixed keys section inside the change block if the length changed.
    if replacement.len() != b"messages".len() {
        // Re-verify on empty replacement: for same-length mutations we just overwrite in place;
        // for different lengths, update the postcard byte-slice length for `keys` (just before
        // the key count). Instead, build empty root name by mutating a 1-byte root name `"x"`
        // cleanly in `make_update_with_empty_root_name`.
        unreachable!("use make_update_with_empty_root_name for length changes");
    }
    bytes[pos + 1..pos + 1 + replacement.len()].copy_from_slice(replacement);
    resign_loro_blob(&mut bytes);
    bytes
}

fn make_update_with_empty_root_name() -> Vec<u8> {
    // Export a minimal update with root name `"x"` and map key `"k"`, then replace `\x01x`
    // with `\x00` (`""`) and decrement the `keys` slice length (4 -> 3) and outer block
    // length by 1 byte.
    let src = LoroDoc::new();
    src.set_peer_id(2).unwrap();
    src.get_map("x").insert("k", "v").unwrap();
    src.commit();
    let bytes = src.export(ExportMode::all_updates()).unwrap();
    let needle = b"\x04\x01k\x01x";
    let alt_needle = b"\x04\x01x\x01k";
    let (keys_len_idx, x_len_idx) =
        if let Some(i) = bytes.windows(needle.len()).position(|w| w == needle) {
            (i, i + 3)
        } else if let Some(i) = bytes
            .windows(alt_needle.len())
            .position(|w| w == alt_needle)
        {
            (i, i + 1)
        } else {
            panic!("expected 4-byte keys slice containing 'k' and 'x'");
        };

    let mut out = bytes.clone();
    // Shrink keys slice length from 4 to 3, and replace `\x01x` with `\x00`.
    out[keys_len_idx] = 3;
    out[x_len_idx] = 0;
    out.remove(x_len_idx + 1);
    // Decrement the outer block length at byte 22 (`FastUpdates` single-block varint length).
    let block_len_idx = 22;
    assert!(out[block_len_idx] > 1 && out[block_len_idx] < 128);
    out[block_len_idx] -= 1;
    resign_loro_blob(&mut out);
    out
}

#[test]
fn issue_1408_reproducer_returns_err_and_keeps_doc_intact() {
    let doc = build_base_doc();
    let vv_before = doc.oplog_vv();
    let frontiers_before = doc.oplog_frontiers();
    let value_before = doc.get_deep_value();

    let bad_update = decode_hex(ISSUE_1408_UPDATE_HEX);
    let err = doc
        .import(&bad_update)
        .expect_err("update with NUL in root container name must return Err");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );

    assert_eq!(doc.oplog_vv(), vv_before);
    assert_eq!(doc.oplog_frontiers(), frontiers_before);
    assert_eq!(doc.get_deep_value(), value_before);

    // Subsequent valid updates still import cleanly and converge.
    let peer2 = doc.fork();
    peer2.set_peer_id(2).unwrap();
    peer2.get_map("messages").insert("b1", "second").unwrap();
    peer2.commit();
    let valid_update = peer2.export(ExportMode::updates(&vv_before)).unwrap();
    doc.import(&valid_update).unwrap();
    assert_eq!(doc.get_deep_value(), peer2.get_deep_value());
}

#[test]
fn import_rejects_binary_updates_with_invalid_root_names() {
    let cases: [(&str, Vec<u8>); 3] = [
        ("nul", make_update_with_mutated_root_name(b"mes\0ages")),
        ("slash", make_update_with_mutated_root_name(b"mes/ages")),
        ("empty", make_update_with_empty_root_name()),
    ];

    for (label, bytes) in cases {
        for with_base in [false, true] {
            let doc = if with_base {
                build_base_doc()
            } else {
                LoroDoc::new()
            };
            let vv_before = doc.oplog_vv();
            let frontiers_before = doc.oplog_frontiers();
            let value_before = doc.get_deep_value();

            let err = doc
                .import(&bytes)
                .expect_err(&format!("{label} (with_base={with_base}) must return Err"));
            assert!(
                matches!(err, LoroError::DecodeError(_)),
                "{label} (with_base={with_base}): expected DecodeError, got {err:?}"
            );
            assert_eq!(doc.oplog_vv(), vv_before);
            assert_eq!(doc.oplog_frontiers(), frontiers_before);
            assert_eq!(doc.get_deep_value(), value_before);
        }
    }
}

#[test]
fn import_json_updates_rejects_invalid_root_names() {
    for (label, cid) in [
        ("nul", r"cid:root-mes\u0000ages:Map"),
        ("slash", "cid:root-mes/ages:Map"),
        ("empty", "cid:root-:Map"),
    ] {
        let json = format!(
            r#"{{"schema_version":1,"start_version":{{}},"peers":["2"],"changes":[{{"id":"0@0","timestamp":0,"deps":[],"lamport":0,"msg":null,"ops":[{{"container":"{cid}","content":{{"type":"insert","key":"k","value":1}},"counter":0}}]}}]}}"#
        );
        let doc = build_base_doc();
        let vv_before = doc.oplog_vv();
        let value_before = doc.get_deep_value();
        let err = doc
            .import_json_updates(json.as_str())
            .expect_err(&format!("json {label} must return Err"));
        assert!(
            matches!(
                err,
                LoroError::InvalidJsonSchema | LoroError::DecodeError(_)
            ),
            "json {label}: expected InvalidJsonSchema or DecodeError, got {err:?}"
        );
        assert_eq!(doc.oplog_vv(), vv_before);
        assert_eq!(doc.get_deep_value(), value_before);
    }
}

#[test]
fn attached_doc_imports_oversized_mergeable_root_name_without_panicking() {
    // An oversized `🤝:...` name exceeds the mergeable ancestor budget and is treated as an
    // ordinary root (`is_mergeable() == false`). Importing it into an *attached* doc with
    // existing history exercises `isolated_scalar_root_batch` and must not panic in `new_root`.
    let path = vec!["a"; 20_000].join(">");
    let json = format!(
        r#"{{"schema_version":1,"start_version":{{}},"peers":["9"],"changes":[{{"id":"0@0","timestamp":0,"deps":[],"lamport":0,"msg":null,"ops":[{{"container":"cid:root-🤝:$t>{path}:Map","content":{{"type":"insert","key":"y","value":1}},"counter":0}}]}}]}}"#
    );
    let writer = LoroDoc::new();
    writer.detach();
    writer.import_json_updates(json.as_str()).unwrap();
    let updates = writer.export(ExportMode::all_updates()).unwrap();

    let doc = build_base_doc();
    doc.import(&updates).unwrap();
}
