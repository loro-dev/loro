//! Undoing the replacement of a text whose lines all carry a mark with the
//! same key looked at every mark of that key for each line it brought back.
//!
//! Measured (Apple M5 Pro, --release), before -> after:
//!
//! | lines | undo             | redo              | undo again         |
//! |-------|------------------|-------------------|--------------------|
//! | 1,000 | 101 ms -> 21 ms  | 400 ms -> 25 ms   | 964 ms -> 26 ms    |
//! | 2,000 | 366 ms -> 40 ms  | 1.6 s -> 51 ms    | 4.0 s -> 53 ms     |
//! | 4,000 | 1.6 s -> 84 ms   | 7.1 s -> 104 ms   | 23.1 s -> 110 ms   |
//!
//! Run with:
//! cargo test -p loro --release perf_undo_of_replaced_marked_text -- --ignored --nocapture

use loro::{ExpandType, LoroDoc, LoroValue, StyleConfig, StyleConfigMap, UndoManager};
use std::time::{Duration, Instant};

fn replace(doc: &LoroDoc, lines: usize, word: &str) -> LoroValue {
    let text = doc.get_text("text");
    let old = text.len_unicode();
    for n in (0..lines).rev() {
        let line = format!("{word} {n}\n");
        let end = line.chars().count();
        text.insert(0, &line).unwrap();
        text.mark(end - 1..end, "id", format!("{word}{n}")).unwrap();
    }
    let new = text.len_unicode() - old;
    text.delete(new, old).unwrap();
    doc.commit();
    text.get_richtext_value()
}

fn run(lines: usize) -> Vec<Duration> {
    let doc = LoroDoc::new();
    let mut styles = StyleConfigMap::new();
    let expand = ExpandType::None;
    styles.insert("id".into(), StyleConfig { expand });
    doc.config_text_style(styles);
    let mut undo = UndoManager::new(&doc);
    undo.set_merge_interval(0);
    let old = replace(&doc, lines, "old");
    let new = replace(&doc, lines, "new");

    let mut spent = Vec::new();
    for back in [true, false, true, false] {
        let start = Instant::now();
        assert!(if back { undo.undo() } else { undo.redo() }.unwrap());
        spent.push(start.elapsed());
        let expected = if back { &old } else { &new };
        assert_eq!(&doc.get_text("text").get_richtext_value(), expected);
    }
    spent
}

#[test]
fn undo_of_replaced_marked_text_restores_marks() {
    run(50);
}

#[test]
#[ignore]
fn perf_undo_of_replaced_marked_text() {
    for lines in [1_000, 2_000, 4_000] {
        println!("lines={lines} {:?}", run(lines));
    }
}
