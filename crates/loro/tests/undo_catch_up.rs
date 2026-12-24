//! The undo manager and changes that reached the document state without an
//! event it composed (context/undo-log.md, "Changes that reached the state
//! without an event").

use loro::{LoroDoc, UndoManager};

mod common;
use common::{peer, send, undo_mgr};

fn text(doc: &LoroDoc) -> String {
    doc.get_text("text").to_string()
}

/// What happens between the reconnect and the undo.
#[derive(Clone, Copy, Debug)]
enum Then {
    Nothing,
    /// The collaborator appends `!`, imported after the reconnect.
    RemoteEdit,
    /// This peer appends `!` while the manager is still paused.
    PausedLocalEdit,
    /// This peer appends `!` after `resume()`: a step of its own.
    LocalEdit,
}

/// The collaborator wrote `Pab`; this peer inserts `X` in front. While this
/// peer's manager is paused and the document sits at the older `Pab`, the
/// collaborator deletes `X`. After the reconnect the state reads `Pab` again:
/// the same content as the version the document was checked out at, but not
/// the same as the version the manager is in sync with (`XPab`). Undoing the
/// insert of `X` must find it deleted and leave `P` alone.
#[test]
fn undo_catches_up_when_the_state_returns_to_content_it_had_before() {
    for then in [
        Then::Nothing,
        Then::RemoteEdit,
        Then::PausedLocalEdit,
        Then::LocalEdit,
    ] {
        let a = peer(1);
        let b = peer(2);
        b.get_text("text").insert(0, "Pab").unwrap();
        b.commit();
        send(&b, &a);
        let old = a.oplog_frontiers();

        let mut undo = undo_mgr(&a);
        a.get_text("text").insert(0, "X").unwrap();
        a.commit();
        assert_eq!(text(&a), "XPab");
        send(&a, &b);

        undo.pause();
        a.checkout(&old).unwrap();
        assert_eq!(text(&a), "Pab");
        b.get_text("text").delete(0, 1).unwrap();
        b.commit();
        send(&b, &a);
        a.try_checkout_to_latest().unwrap();
        assert_eq!(text(&a), "Pab", "{then:?}");

        let mut expected = "Pab".to_string();
        match then {
            Then::Nothing => undo.resume(),
            Then::RemoteEdit => {
                b.get_text("text").insert(3, "!").unwrap();
                b.commit();
                send(&b, &a);
                undo.resume();
                expected.push('!');
            }
            Then::PausedLocalEdit => {
                a.get_text("text").insert(3, "!").unwrap();
                a.commit();
                undo.resume();
                expected.push('!');
            }
            Then::LocalEdit => {
                undo.resume();
                a.get_text("text").insert(3, "!").unwrap();
                a.commit();
                assert_eq!(text(&a), "Pab!");
                // The step of its own goes first.
                assert!(undo.undo().unwrap(), "{then:?}");
            }
        }
        assert_eq!(text(&a), expected, "{then:?}: before the undo of X");

        undo.undo().unwrap();
        assert_eq!(text(&a), expected, "{then:?}: X is gone already, P stays");
        send(&a, &b);
        assert_eq!(text(&b), expected, "{then:?}");
    }
}

/// Runs a script on a document whose text starts as the collaborator's `ab`,
/// and returns what each undo/redo did: `who:wrote ops:text`.
///
/// - `1`, `2`: create undo manager 1 or 2;
/// - `x`, `y`: this peer inserts `X` at the front, `Y` at the end;
/// - `p`: the collaborator inserts `P` at the front (imported at once, also
///   while the document is detached);
/// - `P`, `R`: pause, resume both managers; `S`: resume manager 1 only;
/// - `D`: `detach()`; `L`: `checkout_to_latest()`;
/// - `a`, `b`: undo by manager 1, 2; `A`, `B`: redo.
fn run(script: &str) -> String {
    let doc = peer(1);
    let other = peer(2);
    other.get_text("text").insert(0, "ab").unwrap();
    other.commit();
    send(&other, &doc);
    let mut managers: [Option<UndoManager>; 2] = [None, None];
    let mut out = Vec::new();
    for c in script.chars() {
        match c {
            '1' | '2' => managers[(c as u8 - b'1') as usize] = Some(undo_mgr(&doc)),
            'x' => {
                doc.get_text("text").insert(0, "X").unwrap();
                doc.commit();
            }
            'y' => {
                let end = doc.get_text("text").len_unicode();
                doc.get_text("text").insert(end, "Y").unwrap();
                doc.commit();
            }
            'p' => {
                send(&doc, &other);
                other.get_text("text").insert(0, "P").unwrap();
                other.commit();
                send(&other, &doc);
            }
            'P' => managers.iter().flatten().for_each(|m| m.pause()),
            'R' => managers.iter().flatten().for_each(|m| m.resume()),
            'S' => managers[0].as_ref().unwrap().resume(),
            'D' => doc.detach(),
            'L' => doc.try_checkout_to_latest().unwrap(),
            'a' | 'b' | 'A' | 'B' => {
                let m = managers[(c.to_ascii_lowercase() as u8 - b'a') as usize]
                    .as_mut()
                    .unwrap();
                let wrote = if c.is_ascii_lowercase() {
                    m.undo().unwrap()
                } else {
                    m.redo().unwrap()
                };
                out.push(format!("{c}:{wrote}:{}", text(&doc)));
            }
            _ => panic!("unknown step {c}"),
        }
    }
    send(&doc, &other);
    assert_eq!(text(&doc), text(&other), "{script}");
    out.join(" ")
}

/// Two managers on one document, and changes that arrived while both were
/// paused and the document detached. One manager is resumed and undoes; the
/// other, resumed later, still has its own catching up to do, although an
/// event (the first manager's undo) reached it first. The managers also share
/// the document state's record of moves without a visible change, to which
/// `LORO_VERIFY_UNDO_LOG` adds (every undo then checks the document out and
/// back). The results are the same with and without the verification.
#[test]
fn two_managers_catch_up_each_on_its_own() {
    for (script, expected) in [
        // Manager 1 removed Y; manager 2 has nothing left to undo, and must
        // not take `b` for it.
        ("12yPDpLSaRb", "a:true:Pab b:false:Pab"),
        (
            "12yPDpLSaAaRb",
            "a:true:Pab A:true:PabY a:true:Pab b:false:Pab",
        ),
        // Manager 1 removed Y, so manager 2's step for it would change
        // nothing: its undo skips that step and removes its `X`.
        ("12xyPDpLSaRb", "a:true:PXab b:true:Pab"),
        // The same for X; manager 2's undo removes its `Y`, not a `P`.
        ("p12yxPDpLSaRbb", "a:true:PPabY b:true:PPab b:false:PPab"),
        // Both resumed before either undoes: each undoes the other's undo.
        (
            "12yxPDpLRabab",
            "a:true:PabY b:true:PXabY a:true:PabY b:true:PXabY",
        ),
    ] {
        assert_eq!(run(script), expected, "{script}");
    }
}

/// Ops written while paused and committed after `resume()` are one step of
/// this peer's, reached through the commit's event. `resume()` must not also
/// read them from the state, where the open transaction already put them: as
/// a missed stretch they were composed onto the stacks as well, and the undo
/// removed the character before the one typed.
#[test]
fn resume_with_an_open_transaction_does_not_read_its_ops_as_missed() {
    let doc = peer(1);
    let text = doc.get_text("text");
    text.insert(0, "hello").unwrap();
    doc.commit();
    let undo = undo_mgr(&doc);
    undo.pause();

    for (pos, s) in [(0, "X"), (1, "Z")] {
        text.insert(pos, s).unwrap();
        undo.resume();
        doc.commit();
        undo.pause();
    }
    assert_eq!(self::text(&doc), "XZhello");

    undo.resume();
    let mut undo = undo;
    assert!(undo.undo().unwrap());
    assert_eq!(self::text(&doc), "Xhello");
    assert!(undo.undo().unwrap());
    assert_eq!(self::text(&doc), "hello");
    assert!(undo.redo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(self::text(&doc), "XZhello");
}

/// As above, with a stretch to read as well: while paused, the document went
/// to an older version and back, and an edit of the collaborator's arrived in
/// between. Reading that stretch (`LoroDoc::diff_events`) commits the open
/// transaction, so `resume()` must leave it for the next undo/redo, which
/// commits first, instead of reading it with the transaction open.
#[test]
fn resume_with_an_open_transaction_and_a_stretch_to_read() {
    let a = peer(1);
    let b = peer(2);
    b.get_text("text").insert(0, "ab").unwrap();
    b.commit();
    send(&b, &a);
    let old = a.oplog_frontiers();

    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(0, "X").unwrap();
    a.commit();
    send(&a, &b);

    undo.pause();
    a.checkout(&old).unwrap();
    b.get_text("text").insert(0, "P").unwrap();
    b.commit();
    send(&b, &a);
    a.try_checkout_to_latest().unwrap();
    assert_eq!(text(&a), "PXab");

    a.get_text("text").insert(2, "Z").unwrap();
    undo.resume();
    a.commit();
    assert_eq!(text(&a), "PXZab");

    assert!(undo.undo().unwrap());
    assert_eq!(text(&a), "PXab");
    assert!(undo.undo().unwrap());
    assert_eq!(text(&a), "Pab");
    assert!(undo.redo().unwrap());
    assert!(undo.redo().unwrap());
    assert_eq!(text(&a), "PXZab");
}

/// An import in a subscriber queues its event. The text subscriber can then
/// commit another edit before the undo manager receives the import.
#[test]
fn queued_import_keeps_style_writers_and_rebases_the_undo_once() {
    use loro::{ContainerTrait, EventTriggerKind, ExpandType, StyleConfig, StyleConfigMap, ToJson};
    use serde_json::json;
    use std::sync::Arc;

    fn acknowledge(doc: &LoroDoc) {
        doc.get_map("sync").insert("received", true).unwrap();
        doc.set_next_commit_origin("sys:receipt");
        doc.commit();
    }

    for (changes_color, from_text) in [(false, false), (true, false), (false, true), (true, true)] {
        let (a, b) = (peer(1), peer(2));
        for doc in [&a, &b] {
            let mut config = StyleConfigMap::new();
            for key in ["p", "q"] {
                config.insert(key.into(), StyleConfig::new().expand(ExpandType::None));
            }
            doc.config_text_style(config);
        }
        let body = a.get_text("text");
        body.insert(0, "#ab#").unwrap();
        body.mark(1..3, "p", "green").unwrap();
        a.commit();
        let mut undo = undo_mgr(&a);
        undo.add_exclude_origin_prefix("sys");
        body.mark(1..3, "p", "red").unwrap();
        a.commit();
        body.mark(1..3, "p", "blue").unwrap();
        a.set_next_commit_origin("sys:style");
        a.commit();

        send(&a, &b);
        let remote = b.get_text("text");
        let expected = if changes_color {
            remote.mark(2..3, "p", "red").unwrap();
            json!({"p":"red"})
        } else {
            remote.mark(2..3, "q", true).unwrap();
            json!({"p":"green","q":true})
        };
        remote.insert(0, "X").unwrap();
        b.commit();

        let doc = a.clone();
        let _fetch = a.subscribe_root(Arc::new(move |event| {
            if event.origin == "sys:fetch" {
                send(&b, &doc);
                if !from_text {
                    // The import is still queued when the state moves on.
                    acknowledge(&doc);
                }
            }
        }));
        let doc = a.clone();
        let _receipt = a.subscribe(
            &body.id(),
            Arc::new(move |event| {
                if from_text && event.triggered_by == EventTriggerKind::Import {
                    // The receipt reaches the manager before the import.
                    acknowledge(&doc);
                }
            }),
        );
        a.get_map("sync").insert("fetch", true).unwrap();
        a.set_next_commit_origin("sys:fetch");
        a.commit();

        assert!(a.get_map("sync").get("received").is_some());
        body.delete(3, 1).unwrap();
        a.commit();
        assert!(undo.undo().unwrap());
        assert!(undo.undo().unwrap());
        assert_eq!(
            body.get_richtext_value().to_json_value(),
            json!([
                {"insert":"X#"},
                {"insert":"a","attributes":{"p":"green"}},
                {"insert":"b","attributes":expected},
                {"insert":"#"}
            ])
        );
    }
}

/// The import and the local receipt are queued. A preview changes the
/// live version before those two events reach the paused manager.
#[test]
fn queued_local_commit_keeps_its_version_across_a_preview() {
    let (a, b) = (peer(1), peer(2));
    a.get_text("text").insert(0, "abc").unwrap();
    a.commit();
    let mut undo = undo_mgr(&a);
    a.get_text("text").insert(1, "X").unwrap();
    a.commit();
    send(&a, &b);
    b.get_text("text").insert(0, "P").unwrap();
    b.commit();

    undo.pause();
    let preview = a.state_frontiers();
    let doc = a.clone();
    let _fetch = a.subscribe_root(std::sync::Arc::new(move |event| {
        if event.origin == "fetch" {
            send(&b, &doc);
            doc.get_map("sync").insert("received", true).unwrap();
            doc.commit();
            doc.checkout(&preview).unwrap();
        }
    }));
    a.get_map("sync").insert("fetch", true).unwrap();
    a.set_next_commit_origin("fetch");
    a.commit();
    assert_eq!(text(&a), "aXbc");
    a.try_attach().unwrap();
    undo.resume();
    assert_eq!(text(&a), "PaXbc");
    assert!(undo.undo().unwrap());
    assert_eq!(text(&a), "Pabc");
}
