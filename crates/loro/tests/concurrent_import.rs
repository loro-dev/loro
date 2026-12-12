//! Black-box convergence tests for concurrent imports.
//!
//! With a multi-head critical replay base, the richtext/list diff
//! calculators serve concurrent imports from a tracker seeded at the last
//! synced version instead of rebuilding from the whole history. These tests
//! pin that incremental path to the results of a fresh replica (whose
//! calculator replays everything from scratch), across sync patterns,
//! checkouts, styles, container mixes, and cursor queries.

mod common;

use common::{deep_json, from_updates, map_child_text, peer, send, sync};
use loro::{ExportMode, Frontiers, LoroDoc, LoroText, LoroValue, ToJson};

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64)
}

fn below(seed: &mut u64, n: usize) -> usize {
    (lcg(seed) * n as f64) as usize
}

fn setup_text_peers(initial: &str) -> (LoroDoc, LoroDoc, LoroText, LoroText) {
    let a = peer(1);
    let b = peer(2);
    let ta = a.get_text("t");
    ta.insert(0, initial).unwrap();
    a.commit();
    send(&a, &b);
    let tb = b.get_text("t");
    (a, b, ta, tb)
}

fn commit_and_sync(a: &LoroDoc, b: &LoroDoc) {
    a.commit();
    b.commit();
    sync(a, b);
}

fn edit_both_texts(
    seed: &mut u64,
    ta: &LoroText,
    tb: &LoroText,
    count: usize,
    ins_a: &str,
    ins_b: &str,
) {
    for _ in 0..count {
        let pa = below(seed, ta.len_unicode() + 1);
        ta.insert(pa, ins_a).unwrap();
        let pb = below(seed, tb.len_unicode() + 1);
        tb.insert(pb, ins_b).unwrap();
    }
}

fn mark_random(
    seed: &mut u64,
    text: &LoroText,
    margin: usize,
    key: &str,
    val: impl Into<LoroValue>,
) {
    let len = text.len_unicode();
    let start = below(seed, len - margin);
    let end = start + 1 + below(seed, len - start - 1);
    text.mark(start..end, key, val).unwrap();
}

fn assert_fresh_text_matches(a: &LoroDoc, richtext: bool) {
    let fresh = from_updates(a);
    let ta = a.get_text("t");
    let ft = fresh.get_text("t");
    if richtext {
        assert_eq!(ft.get_richtext_value(), ta.get_richtext_value());
    } else {
        assert_eq!(ft.to_string(), ta.to_string());
    }
}

fn assert_fresh_checkpoints(a: &LoroDoc, cps: &[Frontiers], richtext: bool, to_latest: bool) {
    let fresh = from_updates(a);
    let ta = a.get_text("t");
    let ft = fresh.get_text("t");
    for f in cps.iter().rev() {
        a.checkout(f).unwrap();
        fresh.checkout(f).unwrap();
        if richtext {
            assert_eq!(
                ta.get_richtext_value().to_json(),
                ft.get_richtext_value().to_json(),
                "checkout richtext mismatch"
            );
        } else {
            assert_eq!(ta.to_string(), ft.to_string());
        }
    }
    if to_latest {
        a.try_checkout_to_latest().unwrap();
        fresh.try_checkout_to_latest().unwrap();
        if richtext {
            assert_eq!(
                ta.get_richtext_value().to_json(),
                ft.get_richtext_value().to_json()
            );
        } else {
            assert_eq!(ta.to_string(), ft.to_string());
        }
    }
}

/// Two peers editing concurrently and syncing every round must converge on
/// every round (each import after the first uses the incremental path).
#[test]
fn ping_pong_converges_every_round() {
    let (a, b, ta, tb) = setup_text_peers("base text for the ping pong test");
    let mut seed = 42u64;
    for round in 0..60 {
        for _ in 0..5 {
            edit_both_texts(&mut seed, &ta, &tb, 1, "x", "y");
            if round % 3 == 0 && tb.len_unicode() > 10 {
                let pd = below(&mut seed, tb.len_unicode() - 2);
                tb.delete(pd, 1).unwrap();
            }
        }
        commit_and_sync(&a, &b);
        assert_eq!(ta.to_string(), tb.to_string(), "diverged at round {round}");
    }
}

/// The incrementally maintained state must match a replica that imports the
/// full history from scratch (whose calculator takes the rebuild path).
#[test]
fn concurrent_import_matches_fresh_replica() {
    let (a, b, ta, tb) = setup_text_peers("0123456789");
    let mut seed = 7u64;
    for _ in 0..40 {
        edit_both_texts(&mut seed, &ta, &tb, 4, "a", "b");
        commit_and_sync(&a, &b);
    }
    assert_fresh_text_matches(&a, false);
}

/// Checkout (retreat) through a concurrent history must agree between the
/// incremental tracker and a fresh replica's rebuilt tracker.
#[test]
fn rollback_after_concurrent_imports_matches_fresh_replica() {
    let (a, b, ta, tb) = setup_text_peers("rollback base");
    let mut seed = 9u64;
    let mut checkpoints = vec![];
    for round in 0..30 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        commit_and_sync(&a, &b);
        if round % 10 == 0 {
            checkpoints.push(a.state_frontiers());
        }
    }
    assert_fresh_checkpoints(&a, &checkpoints, false, true);
}

/// Concurrent styling plus edits: the styles vec kept alongside the tracker
/// must stay consistent on the incremental path.
#[test]
fn concurrent_styles_converge() {
    let (a, b, ta, tb) = setup_text_peers("hello styled world, hello again");
    let mut seed = 11u64;
    for round in 0..20 {
        mark_random(&mut seed, &ta, 2, "bold", true);
        let pa = below(&mut seed, ta.len_unicode() + 1);
        ta.insert(pa, "A").unwrap();

        mark_random(&mut seed, &tb, 2, "comment", format!("r{round}"));
        let pb = below(&mut seed, tb.len_unicode() + 1);
        tb.insert(pb, "B").unwrap();

        commit_and_sync(&a, &b);
        assert_eq!(
            ta.get_richtext_value(),
            tb.get_richtext_value(),
            "richtext diverged at round {round}"
        );
    }
    assert_fresh_text_matches(&a, true);
}

/// Text nested inside a map + a concurrent map edit in the SAME round, so
/// the affected-container set mixes tracker-based and history-cache-based
/// calculators in one conservative diff.
#[test]
fn nested_text_with_concurrent_map_edits() {
    let a = peer(1);
    let b = peer(2);

    let ma = a.get_map("m");
    ma.insert_container("t", LoroText::new()).unwrap();
    ma.insert("k", 0).unwrap();
    a.commit();
    send(&a, &b);

    let ta = map_child_text(&a.get_map("m"), "t");
    let tb = map_child_text(&b.get_map("m"), "t");
    ta.insert(0, "seed content here").unwrap();
    a.commit();
    send(&a, &b);

    let mut seed = 3u64;
    for round in 0..30 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        // concurrent map edits in the same round -> mixed changed containers
        a.get_map("m").insert("ka", round).unwrap();
        b.get_map("m").insert("kb", round).unwrap();
        commit_and_sync(&a, &b);
        assert_eq!(ta.to_string(), tb.to_string(), "diverged round {round}");
    }

    let fresh = from_updates(&a);
    let ft = map_child_text(&fresh.get_map("m"), "t");
    assert_eq!(ft.to_string(), ta.to_string());
    assert_eq!(deep_json(&fresh), deep_json(&a));
}

/// A checkout BEFORE any import exercises the persistent (checkout)
/// calculator first; the per-import calculators later run with critical
/// bases of their own. The two must agree at every checkpoint.
#[test]
fn checkout_before_first_import() {
    let a = peer(1);
    let ta = a.get_text("t");
    ta.insert(0, "hello world").unwrap();
    a.commit();
    let f0 = a.state_frontiers();
    ta.insert(0, "XYZ").unwrap();
    a.commit();
    // checkout on the persistent calculator, before any import
    a.checkout(&f0).unwrap();
    a.try_checkout_to_latest().unwrap();

    let b = peer(2);
    send(&a, &b);
    let tb = b.get_text("t");

    let mut seed = 5u64;
    let mut cps = vec![];
    for round in 0..25 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        commit_and_sync(&a, &b);
        assert_eq!(ta.to_string(), tb.to_string(), "diverged round {round}");
        if round % 6 == 0 {
            cps.push(a.state_frontiers());
        }
    }
    assert_fresh_checkpoints(&a, &cps, false, true);
}

/// Three peers with asymmetric partial sync: plenty of merge points, none
/// of them single-head, and the meet is regularly non-critical — the
/// multi-head search and its fallbacks all get exercised.
#[test]
fn three_peer_crisscross() {
    let docs: Vec<LoroDoc> = (1..=3).map(peer).collect();
    docs[0].get_text("t").insert(0, "criss cross base").unwrap();
    docs[0].commit();
    send(&docs[0], &docs[1]);
    send(&docs[0], &docs[2]);

    let mut seed = 17u64;
    for round in 0..40 {
        for (i, d) in docs.iter().enumerate() {
            let t = d.get_text("t");
            let p = below(&mut seed, t.len_unicode() + 1);
            t.insert(p, &format!("{i}")).unwrap();
            if t.len_unicode() > 20 {
                let p = below(&mut seed, t.len_unicode() - 2);
                t.delete(p, 1).unwrap();
            }
            d.commit();
        }
        // partial, asymmetric sync: 0<->1 this round, 1<->2 next round
        let (x, y) = if round % 2 == 0 { (0, 1) } else { (1, 2) };
        sync(&docs[x], &docs[y]);
    }
    // full sync
    for _ in 0..3 {
        for i in 0..3 {
            for j in 0..3 {
                if i != j {
                    send(&docs[i], &docs[j]);
                }
            }
        }
    }
    let s0 = docs[0].get_text("t").to_string();
    assert_eq!(s0, docs[1].get_text("t").to_string());
    assert_eq!(s0, docs[2].get_text("t").to_string());
    assert_fresh_text_matches(&docs[0], false);
}

/// Alternating checkouts between two OLD versions after a big history.
/// merged = old_i ∪ old_j never includes the previously cached (latest) vv,
/// so every checkout should fall into the rebuild arm.
#[test]
fn alternating_old_checkouts() {
    let (a, b, ta, tb) = setup_text_peers("alternating checkout base");
    let mut seed = 31u64;
    let mut cps = vec![];
    for round in 0..30 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        commit_and_sync(&a, &b);
        if round % 5 == 0 {
            cps.push(a.state_frontiers());
        }
    }
    let fresh = from_updates(&a);
    let ft = fresh.get_text("t");
    for _ in 0..3 {
        for f in &cps {
            a.checkout(f).unwrap();
            fresh.checkout(f).unwrap();
            assert_eq!(ta.to_string(), ft.to_string(), "checkout mismatch");
        }
        for f in cps.iter().rev() {
            a.checkout(f).unwrap();
            fresh.checkout(f).unwrap();
            assert_eq!(ta.to_string(), ft.to_string(), "rev checkout mismatch");
        }
    }
}

/// Concurrently created text containers under the same map key: exercises
/// bring_back / new_containers together with the incremental path.
#[test]
fn concurrent_container_creation() {
    let a = peer(1);
    let b = peer(2);
    a.get_map("m").insert("x", 1).unwrap();
    a.commit();
    send(&a, &b);

    let ca = a
        .get_map("m")
        .insert_container("t", LoroText::new())
        .unwrap();
    ca.insert(0, "from a").unwrap();
    let cb = b
        .get_map("m")
        .insert_container("t", LoroText::new())
        .unwrap();
    cb.insert(0, "from b").unwrap();
    commit_and_sync(&a, &b);
    assert_eq!(deep_json(&a), deep_json(&b), "deep value diverged");
    assert_eq!(deep_json(&from_updates(&a)), deep_json(&a));

    // now keep editing the winner concurrently for a while
    let mut seed = 41u64;
    for round in 0..20 {
        let ta = map_child_text(&a.get_map("m"), "t");
        let tb = map_child_text(&b.get_map("m"), "t");
        edit_both_texts(&mut seed, &ta, &tb, 1, "a", "b");
        commit_and_sync(&a, &b);
        assert_eq!(deep_json(&a), deep_json(&b), "diverged round {round}");
    }
}

/// Two separate text containers, only one edited per round: makes sure the
/// affected set from `changed_containers_between` doesn't drop anything.
#[test]
fn two_texts_partial_rounds() {
    let a = peer(1);
    let b = peer(2);
    for k in ["t1", "t2"] {
        a.get_text(k).insert(0, "base for ").unwrap();
        a.get_text(k).insert(9, k).unwrap();
    }
    a.commit();
    send(&a, &b);

    let mut seed = 53u64;
    for round in 0..40 {
        let k = if round % 2 == 0 { "t1" } else { "t2" };
        edit_both_texts(&mut seed, &a.get_text(k), &b.get_text(k), 1, "a", "b");
        commit_and_sync(&a, &b);
        for k in ["t1", "t2"] {
            assert_eq!(
                a.get_text(k).to_string(),
                b.get_text(k).to_string(),
                "{k} diverged round {round}"
            );
        }
    }
    let fresh = from_updates(&a);
    for k in ["t1", "t2"] {
        assert_eq!(fresh.get_text(k).to_string(), a.get_text(k).to_string());
    }
}

/// Marks + deletes + concurrent imports, then checkout back through history.
/// The styles vec is only extended on the incremental path.
#[test]
fn styles_with_checkout_history() {
    let (a, b, ta, tb) = setup_text_peers("the quick brown fox jumps over the lazy dog");
    let mut seed = 67u64;
    let mut cps = vec![a.state_frontiers()];
    for round in 0..25 {
        mark_random(&mut seed, &ta, 3, "bold", true);
        mark_random(&mut seed, &tb, 3, "italic", true);
        edit_both_texts(&mut seed, &ta, &tb, 1, "A", "B");
        if round % 4 == 0 && ta.len_unicode() > 12 {
            ta.delete(below(&mut seed, ta.len_unicode() - 3), 2)
                .unwrap();
        }
        commit_and_sync(&a, &b);
        assert_eq!(
            ta.get_richtext_value().to_json(),
            tb.get_richtext_value().to_json(),
            "round {round}"
        );
        if round % 5 == 0 {
            cps.push(a.state_frontiers());
        }
    }
    assert_fresh_checkpoints(&a, &cps, true, true);
}

/// Detached-mode imports interleaved with checkouts.
#[test]
fn detached_import_and_checkout() {
    let (a, b, ta, tb) = setup_text_peers("detached base text");
    let mut seed = 71u64;
    let mut cps = vec![];
    for round in 0..20 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        commit_and_sync(&a, &b);
        if round % 4 == 0 {
            cps.push(a.state_frontiers());
        }
        if round % 4 == 2 && !cps.is_empty() {
            // go detached, import while detached, then reattach
            a.checkout(cps.last().unwrap()).unwrap();
            let more = b.export(ExportMode::all_updates()).unwrap();
            a.import(&more).unwrap();
            a.try_checkout_to_latest().unwrap();
        }
    }
    assert_fresh_text_matches(&a, false);
}

/// `get_cursor_pos` on a deleted target diffs from the delete op's deps to
/// the current version on a fresh persist-mode calculator. With a
/// conservative critical base that tracker keeps pre-base content as one
/// opaque span; the lookup still resolves because the replayed delete stamps
/// the target's real id onto that span. Pin the resolved position against a
/// fresh replica.
#[test]
fn cursor_on_deleted_target_after_concurrent_imports() {
    let (a, b, ta, tb) = setup_text_peers("0123456789abcdefghij");
    let cursor = ta.get_cursor(10, loro::cursor::Side::Left).unwrap();

    let mut seed = 23u64;
    for _ in 0..25 {
        edit_both_texts(&mut seed, &ta, &tb, 3, "a", "b");
        commit_and_sync(&a, &b);
    }
    // Delete the char the cursor is anchored to, forcing the
    // find-last-delete-op path through the diff calculator.
    ta.delete(0, ta.len_unicode()).unwrap();
    a.commit();

    let resolved = a.get_cursor_pos(&cursor).unwrap();
    let fresh = from_updates(&a);
    let expected = fresh.get_cursor_pos(&cursor).unwrap();
    assert_eq!(resolved.current.pos, expected.current.pos);
}
