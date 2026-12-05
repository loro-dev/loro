//! The undo manager and changes that reached the document state without an
//! event it composed (context/undo-log.md, "Changes that reached the state
//! without an event").

use loro::{ExportMode, LoroDoc, UndoManager};

fn peer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

fn sync(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

fn text(doc: &LoroDoc) -> String {
    doc.get_text("text").to_string()
}

fn manager(doc: &LoroDoc) -> UndoManager {
    let mut undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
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
        sync(&b, &a);
        let old = a.oplog_frontiers();

        let mut undo = manager(&a);
        a.get_text("text").insert(0, "X").unwrap();
        a.commit();
        assert_eq!(text(&a), "XPab");
        sync(&a, &b);

        undo.pause();
        a.checkout(&old).unwrap();
        assert_eq!(text(&a), "Pab");
        b.get_text("text").delete(0, 1).unwrap();
        b.commit();
        sync(&b, &a);
        a.try_checkout_to_latest().unwrap();
        assert_eq!(text(&a), "Pab", "{then:?}");

        let mut expected = "Pab".to_string();
        match then {
            Then::Nothing => undo.resume(),
            Then::RemoteEdit => {
                b.get_text("text").insert(3, "!").unwrap();
                b.commit();
                sync(&b, &a);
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
        sync(&a, &b);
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
    sync(&other, &doc);
    let mut managers: [Option<UndoManager>; 2] = [None, None];
    let mut out = Vec::new();
    for c in script.chars() {
        match c {
            '1' | '2' => managers[(c as u8 - b'1') as usize] = Some(manager(&doc)),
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
                sync(&doc, &other);
                other.get_text("text").insert(0, "P").unwrap();
                other.commit();
                sync(&other, &doc);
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
    sync(&doc, &other);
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
    let undo = manager(&doc);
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
    sync(&b, &a);
    let old = a.oplog_frontiers();

    let mut undo = manager(&a);
    a.get_text("text").insert(0, "X").unwrap();
    a.commit();
    sync(&a, &b);

    undo.pause();
    a.checkout(&old).unwrap();
    b.get_text("text").insert(0, "P").unwrap();
    b.commit();
    sync(&b, &a);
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
