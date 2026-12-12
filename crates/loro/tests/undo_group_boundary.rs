//! group_start opens a new undo item even inside the merge interval.

use loro::{LoroResult, ToJson, UndoManager};
use serde_json::json;

mod common;
use common::{peer, send};

#[test]
fn group_start_does_not_merge_into_the_previous_item() -> LoroResult<()> {
    let a = peer(1);
    let list = a.get_movable_list("list");
    let mut undo = UndoManager::new(&a);
    undo.set_merge_interval(i64::MAX);

    list.push(10)?;
    a.commit();
    undo.group_start()?;
    list.push(20)?;
    a.commit();
    undo.group_end();

    assert!(undo.undo()?);
    assert_eq!(list.get_value().to_json_value(), json!([10]));
    assert!(undo.can_undo());
    Ok(())
}

#[test]
fn group_start_does_not_merge_after_a_disjoint_remote_edit() -> LoroResult<()> {
    let a = peer(1);
    let b = peer(2);
    a.get_text("text").insert(0, "x")?;
    a.commit();
    send(&a, &b);

    let mut undo = UndoManager::new(&a);
    undo.set_merge_interval(i64::MAX);
    let list = a.get_movable_list("list");
    list.push(10)?;
    a.commit();

    undo.group_start()?;
    b.get_text("text").mark(0..1, "bold", true)?;
    b.commit();
    send(&b, &a);
    let remote = b.get_text("text").get_richtext_value();
    list.push(20)?;
    a.commit();
    undo.group_end();

    assert!(undo.undo()?);
    send(&a, &b);
    assert_eq!(list.get_value().to_json_value(), json!([10]));
    assert_eq!(
        b.get_movable_list("list").get_value().to_json_value(),
        json!([10])
    );
    assert_eq!(a.get_text("text").get_richtext_value(), remote);
    assert!(undo.can_undo());
    Ok(())
}
