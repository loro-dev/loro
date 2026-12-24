use loro::{ContainerTrait, ExportMode, LoroDoc, LoroError, LoroMap, VersionVector};

fn rewrite_loro_checksum(bytes: &mut [u8]) {
    let sum = xxhash_rust::xxh32::xxh32(&bytes[20..], u32::from_le_bytes(*b"LORO"));
    bytes[16..20].copy_from_slice(&sum.to_le_bytes());
}

fn json_update(peer: u64, deps: &str, lamport: u32, ops: &[(&str, &str)]) -> String {
    let ops: Vec<String> = ops
        .iter()
        .enumerate()
        .map(|(i, (container, value))| {
            format!(
                r#"{{"container":"{container}","content":{{"type":"insert","key":"k","value":"🦜:{value}"}},"counter":{i}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"schema_version":1,"start_version":{{}},"peers":null,"changes":[{{"id":"0@{peer}","timestamp":0,"deps":[{deps}],"lamport":{lamport},"msg":null,"ops":[{}]}}]}}"#,
        ops.join(",")
    )
}

#[test]
fn issue_1446_self_parent_cycle_returns_decode_error_without_poisoning() {
    let src = LoroDoc::new();
    src.set_peer_id(6).unwrap();
    let a = src
        .get_map("m")
        .insert_container("a", LoroMap::new())
        .unwrap();
    a.insert_container("b", LoroMap::new())
        .unwrap()
        .insert("k", 1)
        .unwrap();
    src.commit();
    let valid_bytes = src.export(ExportMode::all_updates()).unwrap();
    assert_eq!(valid_bytes.len(), 105);

    let mut malformed = valid_bytes.clone();
    // Byte 62 is the zigzag counter of the update's container-table entry for Map 0@6.
    // 0 -> 2 makes that entry Map 1@6, so the op creating Map 1@6 belongs to Map 1@6 itself.
    assert_eq!(malformed[62], 0x00);
    malformed[62] = 0x02;
    rewrite_loro_checksum(&mut malformed);

    let doc = LoroDoc::new();
    let err = doc
        .import(&malformed)
        .expect_err("self-parent cycle must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );

    // Document locks must not be poisoned and subsequent operations must work.
    let _ = doc.export(ExportMode::Snapshot).unwrap();
    doc.import(&valid_bytes).unwrap();
    doc.get_map("m").insert("local", 42).unwrap();
    doc.commit();
    assert!(doc.get_deep_value().into_map().unwrap().contains_key("m"));
}

#[test]
fn import_batch_rejects_self_parent_cycle_without_poisoning() {
    let src = LoroDoc::new();
    src.set_peer_id(6).unwrap();
    let a = src
        .get_map("m")
        .insert_container("a", LoroMap::new())
        .unwrap();
    a.insert_container("b", LoroMap::new())
        .unwrap()
        .insert("k", 1)
        .unwrap();
    src.commit();
    let valid_bytes = src.export(ExportMode::all_updates()).unwrap();

    let mut malformed = valid_bytes.clone();
    assert_eq!(malformed[62], 0x00);
    malformed[62] = 0x02;
    rewrite_loro_checksum(&mut malformed);

    let doc = LoroDoc::new();
    let err = doc
        .import_batch(&[malformed])
        .expect_err("self-parent cycle in import_batch must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );

    doc.import(&valid_bytes).unwrap();
    let _ = doc.export(ExportMode::Snapshot).unwrap();
}

#[test]
fn two_node_parent_cycle_in_single_update_returns_decode_error() {
    let json = json_update(
        6,
        "",
        0,
        &[
            ("cid:0@6:Map", "cid:1@6:Map"),
            ("cid:1@6:Map", "cid:0@6:Map"),
        ],
    );
    let doc = LoroDoc::new();
    let err = doc
        .import_json_updates(json.as_str())
        .expect_err("two-node parent cycle must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );

    // Document must remain healthy after rejection.
    let _ = doc.export(ExportMode::Snapshot).unwrap();
    doc.get_map("m").insert("ok", 1).unwrap();
    doc.commit();
}

#[test]
fn pending_and_batch_cross_update_cycle_does_not_poison_arena() {
    let base = LoroDoc::new();
    base.set_peer_id(3).unwrap();
    base.get_map("m").insert("z", 1).unwrap();
    base.commit();
    let b3 = base.export(ExportMode::all_updates()).unwrap();

    let make_update = |peer: u64, parent: &str, child: &str| {
        let d = LoroDoc::new();
        d.import(&b3).unwrap();
        let vv: VersionVector = d.oplog_vv();
        d.import_json_updates(json_update(peer, "\"0@3\"", 1, &[(parent, child)]).as_str())
            .unwrap();
        d.export(ExportMode::updates(&vv)).unwrap()
    };

    // x links 0@1 -> 0@2, y links 0@2 -> 0@1; both depend on 0@3.
    let x = make_update(1, "cid:0@2:Map", "cid:0@1:Map");
    let y = make_update(2, "cid:0@1:Map", "cid:0@2:Map");

    // Pending order: x parks in pending, y must be rejected before writing its
    // parent link to the arena, and importing b3 afterwards must succeed.
    let doc = LoroDoc::new();
    doc.import(&x).unwrap();
    let err = doc
        .import(&y)
        .expect_err("cross-update cycle with pending change must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );
    doc.import(&b3).unwrap();

    // x has now applied. Reopen without reading any paths first, so rejecting
    // y requires tracing x's parent link through the lazy history.
    let kept = doc
        .get_map("m")
        .insert_container("kept", LoroMap::new())
        .unwrap();
    let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    let vv = doc.oplog_vv();
    let path = doc.get_path_to_container(&kept.id()).unwrap();
    for reopened in [LoroDoc::from_snapshot(&snapshot).unwrap(), doc.fork()] {
        let err = reopened.import(&y).unwrap_err();
        assert!(matches!(err, LoroError::DecodeError(ref msg) if msg.contains("cycle")));
        assert_eq!(reopened.oplog_vv(), vv);
        assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
        assert_eq!(reopened.get_path_to_container(&kept.id()).unwrap(), path);

        reopened.get_map(kept.id()).insert("edited", true).unwrap();
        let update = reopened.export(ExportMode::updates(&vv)).unwrap();
        let replica = LoroDoc::from_snapshot(&snapshot).unwrap();
        replica.import(&update).unwrap();
        assert_ne!(replica.get_deep_value(), doc.get_deep_value());
        assert_eq!(replica.oplog_vv(), reopened.oplog_vv());
        assert_eq!(replica.get_deep_value(), reopened.get_deep_value());
    }

    // Batch order: import_batch([x, y, b3]) must reject y without poisoning.
    let batch_doc = LoroDoc::new();
    let err = batch_doc
        .import_batch(&[x, y, b3.clone()])
        .expect_err("cross-update cycle in import_batch must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );
    batch_doc.import(&b3).unwrap();
    let _ = batch_doc.export(ExportMode::Snapshot).unwrap();
}

#[test]
fn json_pending_cross_update_cycle_does_not_poison_arena() {
    let base = LoroDoc::new();
    base.set_peer_id(3).unwrap();
    base.get_map("m").insert("z", 1).unwrap();
    base.commit();
    let b3 = base.export(ExportMode::all_updates()).unwrap();

    // x links 0@1 -> 0@2, y links 0@2 -> 0@1; both depend on 0@3 and stay pending.
    let x = json_update(1, "\"0@3\"", 1, &[("cid:0@2:Map", "cid:0@1:Map")]);
    let y = json_update(2, "\"0@3\"", 1, &[("cid:0@1:Map", "cid:0@2:Map")]);

    let doc = LoroDoc::new();
    doc.import_json_updates(x.as_str()).unwrap();
    let err = doc
        .import_json_updates(y.as_str())
        .expect_err("cross-update JSON cycle with pending change must be rejected");
    assert!(
        matches!(err, LoroError::DecodeError(_)),
        "expected DecodeError, got {err:?}"
    );

    doc.import(&b3).unwrap();
    let _ = doc.export(ExportMode::Snapshot).unwrap();
}
