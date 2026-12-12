//! Importing ops on mergeable children whose causal dependencies have not arrived yet.

use super::common::{doc, export_all};

use loro_internal::{cursor::PosType, handler::MapHandler, loro::ExportMode};

#[test]
fn import_edit_on_mergeable_child_under_normal_map_before_creation() {
    let a = doc(1);
    let m = a
        .get_map("root")
        .insert_container("m", MapHandler::new_detached())
        .unwrap();
    a.commit_then_renew();
    let after_create = a.oplog_vv();
    let creation_only = export_all(&a);

    m.ensure_mergeable_text("body")
        .unwrap()
        .insert(0, "hi", PosType::Unicode)
        .unwrap();
    a.commit_then_renew();
    let edit_only = a.export(ExportMode::updates(&after_create)).unwrap();

    let b = doc(2);
    let status = b.import(&edit_only).unwrap();
    assert!(
        status.pending.is_some(),
        "edit on a mergeable child whose creation is missing must be buffered as pending"
    );

    b.import(&creation_only).unwrap();
    assert_eq!(a.get_deep_value(), b.get_deep_value());
}
