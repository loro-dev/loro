//! Cost of letting concurrent losing map writes decide an undone value
//! (`undo::provenance::let_remaining_writes_decide`, context/undo-log.md).
//!
//! `cargo run --release -p loro --example undo_concurrent_map_bench`
//!
//! For each n, one undo of A's `m.k = red` after importing B's n other ops:
//! - concurrent: B's ops are concurrent with A's step and have lamports up to
//!   it, so all of them are scanned (the worst case); one is a losing write to
//!   `k`, which the undo shows.
//! - before: B's ops are in the step's deps, so nothing is scanned.
//! - after: B's ops come after the step (higher lamports); the scan stops at
//!   the first change.
use std::time::Instant;

use loro::{ExportMode, LoroDoc, ToJson, UndoManager};

fn doc(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    doc
}

fn b_ops(b: &LoroDoc, n: usize, blue: bool) {
    let map = b.get_map("m");
    for i in 0..n {
        map.insert(&format!("o{}", i % 64), i as i64).unwrap();
    }
    if blue {
        map.insert("k", "blue").unwrap();
    }
    b.commit();
}

fn run(n: usize, case: &str) -> (f64, String) {
    let a = doc(3);
    let b = doc(2);
    // Raise A's lamport to n with one op, so B's n ops fit below A's step.
    a.get_text("t").insert(0, &"x".repeat(n.max(1))).unwrap();
    a.commit();
    if case == "before" {
        b_ops(&b, n, false);
        a.import(&b.export(ExportMode::all_updates()).unwrap())
            .unwrap();
    }
    let mut undo = UndoManager::new(&a);
    undo.set_merge_interval(0);
    a.get_map("m").insert("k", "red").unwrap();
    a.commit();
    match case {
        "concurrent" => b_ops(&b, n, true),
        "after" => {
            b.import(&a.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            b_ops(&b, n, false);
        }
        _ => {}
    }
    a.import(&b.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let start = Instant::now();
    undo.undo().unwrap();
    let ms = start.elapsed().as_secs_f64() * 1e3;
    let k = a.get_map("m").get_deep_value().to_json_value()["k"].to_string();
    (ms, k)
}

fn main() {
    for case in ["concurrent", "before", "after"] {
        for n in [0, 1_000, 10_000, 100_000] {
            // Warm up once, then take the best of three.
            let _ = run(n, case);
            let mut best = f64::MAX;
            let mut k = String::new();
            for _ in 0..3 {
                let (ms, v) = run(n, case);
                best = best.min(ms);
                k = v;
            }
            println!("{case:>10} n={n:>7}: undo {best:.3} ms, k = {k}");
        }
    }
}
