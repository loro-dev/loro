use loro::{drop_except_last_handles, InnerUndoManager, LoroDoc, LoroMap, ValueOrContainer};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc, Barrier,
};

/// A document with a pending edit, and the number of commits it announced.
fn doc_with_pending_edit() -> (LoroDoc, Arc<AtomicUsize>) {
    let doc = LoroDoc::new();
    let list = doc.get_list("list");
    list.push_container(LoroMap::new()).unwrap();
    doc.commit();
    let commits = Arc::new(AtomicUsize::new(0));
    let counter = commits.clone();
    doc.subscribe_local_update(Box::new(move |_| {
        counter.fetch_add(1, SeqCst);
        true
    }))
    .detach();
    list.push(1).unwrap();
    (doc, commits)
}

/// `value` is the last handle after `doc` is dropped.
#[track_caller]
fn check_last<T>(doc: LoroDoc, commits: &AtomicUsize, value: T) {
    assert!(drop_except_last_handles(doc).is_empty());
    assert_eq!(commits.load(SeqCst), 0);
    let last = drop_except_last_handles(value);
    assert!(!last.is_empty());
    assert_eq!(commits.load(SeqCst), 0, "the final commit has to wait");
    drop(last);
    assert_eq!(commits.load(SeqCst), 1);
}

#[test]
fn every_kind_of_last_handle_is_kept() {
    let (doc, commits) = doc_with_pending_edit();
    check_last(doc.clone(), &commits, doc);

    let (doc, commits) = doc_with_pending_edit();
    let list = doc.get_list("list");
    check_last(doc, &commits, list);

    // The children of one traversal share a handle.
    let (doc, commits) = doc_with_pending_edit();
    let mut child = None;
    doc.get_list("list").for_each(|value| {
        if let ValueOrContainer::Container(c) = value {
            child = Some(c);
        }
    });
    check_last(doc, &commits, child.unwrap());

    let (doc, commits) = doc_with_pending_edit();
    let undo = InnerUndoManager::new(doc.inner());
    check_last(doc, &commits, undo);
}

#[test]
fn the_last_handles_of_several_documents_are_kept() {
    let (a, commits_a) = doc_with_pending_edit();
    let (b, commits_b) = doc_with_pending_edit();
    let (c, commits_c) = doc_with_pending_edit();
    let last = drop_except_last_handles((a, b, c.clone()));
    let commits = || [&commits_a, &commits_b, &commits_c].map(|x| x.load(SeqCst));
    assert_eq!(commits(), [0, 0, 0]);
    drop(last);
    assert_eq!(commits(), [1, 1, 0]);
    // Other drops are not affected.
    drop(c);
    assert_eq!(commits(), [1, 1, 1]);
}

#[test]
fn a_panic_or_a_nested_call_does_not_lose_a_commit() {
    struct Panics;
    impl Drop for Panics {
        fn drop(&mut self) {
            panic!("in a destructor");
        }
    }
    struct Nested(Option<LoroDoc>, Arc<AtomicUsize>);
    impl Drop for Nested {
        fn drop(&mut self) {
            let last = drop_except_last_handles(self.0.take());
            assert!(!last.is_empty());
            // Dropped in the outer call, so that one keeps it.
            drop(last);
            assert_eq!(self.1.load(SeqCst), 0);
        }
    }

    let (doc, commits) = doc_with_pending_edit();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop_except_last_handles((doc, Panics))
    }));
    assert!(result.is_err());
    assert_eq!(commits.load(SeqCst), 1);

    let (doc, commits) = doc_with_pending_edit();
    let last = drop_except_last_handles(Nested(Some(doc), commits.clone()));
    assert!(!last.is_empty());
    drop(last);
    assert_eq!(commits.load(SeqCst), 1);

    let (doc, commits) = doc_with_pending_edit();
    drop(doc);
    assert_eq!(commits.load(SeqCst), 1);
}

#[test]
fn exactly_one_of_several_racing_threads_gets_the_last_handle() {
    const THREADS: usize = 4;
    for _ in 0..500 {
        let (doc, commits) = doc_with_pending_edit();
        let start = Arc::new(Barrier::new(THREADS));
        let threads: Vec<_> = (0..THREADS)
            .map(|_| {
                let (list, start) = (doc.get_list("list"), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    drop_except_last_handles(list)
                })
            })
            .collect();
        let mut last = vec![drop_except_last_handles(doc)];
        last.extend(threads.into_iter().map(|t| t.join().unwrap()));
        assert_eq!(last.iter().filter(|x| !x.is_empty()).count(), 1);
        assert_eq!(commits.load(SeqCst), 0);
        drop(last);
        assert_eq!(commits.load(SeqCst), 1);
    }
}
