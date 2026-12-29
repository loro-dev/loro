use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Barrier,
};
use std::time::{Duration, Instant};

mod common;
use common::{from_updates, peer, undo_mgr};

#[test]
fn a_writer_waiting_during_undo_cannot_invalidate_its_plan() {
    let rounds = std::env::var("LORO_UNDO_CONCURRENT_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(128u32);
    let overlapped = AtomicUsize::new(0);
    // How long the undo of the last round took. The writer starts at another point of it in
    // each round: the temporary checkout is hidden, so it cannot wait for that.
    let mut undo_time = Duration::ZERO;
    for round in 0..rounds {
        let doc = peer(1);
        let list = doc.get_movable_list("list");
        for i in 0..256 {
            list.push(i).unwrap();
        }
        doc.commit();
        let mut undo = undo_mgr(&doc);
        // Two moves of one list in one step: undo reads this step's identities by
        // checking out (its inverse is not recorded; context/undo-log.md), which
        // is the window this test covers.
        list.mov(0, 255).unwrap();
        list.mov(0, 200).unwrap();
        doc.commit();
        let writer_delay = undo_time * round / rounds;
        let start = Barrier::new(2);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                let started = Instant::now();
                while started.elapsed() < writer_delay {
                    std::hint::spin_loop();
                }
                // Join the waiting writer queue while undo holds txn.
                if !done.load(Ordering::Acquire) {
                    overlapped.fetch_add(1, Ordering::Relaxed);
                }
                list.delete(0, 256).unwrap();
            });
            start.wait();
            let started = Instant::now();
            undo.undo().unwrap();
            undo_time = started.elapsed();
            done.store(true, Ordering::Release);
        });
        // Both the document and the same manager remain usable afterwards.
        undo.undo().unwrap();
        list.push(999).unwrap();
        doc.commit();
        let replica = from_updates(&doc);
        assert_eq!(doc.get_deep_value(), replica.get_deep_value());
    }
    assert!(overlapped.load(Ordering::Relaxed) > rounds as usize / 8);
}
