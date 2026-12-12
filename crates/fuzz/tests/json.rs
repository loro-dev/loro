#![allow(unexpected_cfgs)]
#![allow(deprecated)]
use fuzz::shorthand::*;

#[ctor::ctor]
fn init() {
    dev_utils::setup_test_log();
}

#[test]
fn unknown_json() {
    let doc = loro::LoroDoc::new();
    let doc_with_unknown = loro_without_counter::LoroDoc::new();
    let counter = doc.get_counter("counter");
    counter.increment(5.).unwrap();
    counter.increment(1.).unwrap();
    doc.commit();
    // json format with counter
    let json = doc
        .export_json_updates(&Default::default(), &doc.oplog_vv())
        .unwrap();
    // Test1: old version import newer version json
    if doc_with_unknown
        .import_json_updates(serde_json::to_string(&json).unwrap())
        .is_ok()
    {
        panic!("json schema don't support forward compatibility");
    }

    let snapshot_with_counter = doc.export(loro::ExportMode::Snapshot).unwrap();
    let doc3_without_counter = loro_without_counter::LoroDoc::new();
    // Test2: older version import newer version snapshot with counter
    doc3_without_counter.import(&snapshot_with_counter).unwrap();
    let unknown_json_from_snapshot = doc3_without_counter
        .export_json_updates(&Default::default(), &doc3_without_counter.oplog_vv());
    // {
    //       "container": "cid:root-counter:Unknown(5)",
    //       "content": {
    //         "type": "unknown",
    //         "value_type": "unknown",
    //         "value": {"kind":16,"data":[]},
    //         "prop": 5
    //       },
    //       "counter": 0
    //     }
    // Test3: older version export json with binary unknown
    let _json_with_binary_unknown = doc3_without_counter
        .export_json_updates(&Default::default(), &doc3_without_counter.oplog_vv());
    let new_doc = loro::LoroDoc::new();
    // Test4: newer version import older version json with counter unknown
    // TODO: need one more test case for binary unknown
    new_doc
        .import_json_updates(serde_json::to_string(&unknown_json_from_snapshot).unwrap())
        .unwrap();
}

fuzz_case!(sub_container => run_all;
    h!(0, 1, 0; Container(Text), true, 4293853225; 18446744073709551615, 4625477192774582511, 18446744073428216116),
    sy(0, 1),
    h!(0, 0, 0; I32(0), false, 0; 0, 0, 0),
);
