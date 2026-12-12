//! Undo and redo of text edits next to a collaborator: typing, and a style on
//! a large styled text (context/undo-text-styles.md, "Cost"). Run with
//! `cargo run -p loro --release --example undo_text_style_bench`.
use loro::{ExpandType, ExportMode, LoroDoc, StyleConfig, StyleConfigMap, UndoManager};
use std::time::Instant;

const CHARS: usize = 1_000_000;
const MARKS: usize = 10_000;
const STEPS: usize = 40;

fn sync(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

/// First step (it may load history), then the median of the rest.
fn first_and_median(times: &[f64]) -> (f64, f64) {
    let mut rest = times[1..].to_vec();
    rest.sort_by(f64::total_cmp);
    (times[0], rest[rest.len() / 2])
}

fn styled_doc(peer: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    let mut styles = StyleConfigMap::new();
    for key in ["bold", "color"] {
        styles.insert(key.into(), StyleConfig::new().expand(ExpandType::After));
    }
    doc.config_text_style(styles);
    doc
}

fn main() {
    let a = styled_doc(1);
    let text = a.get_text("text");
    text.insert(0, &"x".repeat(CHARS)).unwrap();
    for i in 0..MARKS {
        let start = i * (CHARS / MARKS);
        text.mark(start..start + 50, "bold", true).unwrap();
    }
    a.commit();
    let b = styled_doc(2);
    sync(&a, &b);
    let mut undo = UndoManager::new(&a);
    undo.set_merge_interval(0);

    // Typing: one character per commit, undone and redone.
    let mut typing = Vec::new();
    for i in 0..STEPS {
        text.insert(CHARS / 2 + i, "y").unwrap();
        a.commit();
        let start = Instant::now();
        assert!(undo.undo().unwrap());
        assert!(undo.redo().unwrap());
        typing.push(start.elapsed().as_secs_f64() * 1e3 / 2.0);
    }
    let (first, median) = first_and_median(&typing);
    println!("typing undo/redo: first {first:.4} ms, median {median:.4} ms per step");

    // A 1000-char mark with a concurrent remote insert inside it.
    let mut styles = Vec::new();
    for i in 0..STEPS {
        let start = 1_000 + i * 20_000;
        sync(&a, &b);
        text.mark(start..start + 1_000, "color", "red").unwrap();
        a.commit();
        b.get_text("text").insert(start + 500, "remote").unwrap();
        b.commit();
        sync(&b, &a);
        let t = Instant::now();
        assert!(undo.undo().unwrap());
        assert!(undo.redo().unwrap());
        styles.push(t.elapsed().as_secs_f64() * 1e3 / 2.0);
    }
    let (first, median) = first_and_median(&styles);
    println!(
        "{CHARS} chars / {MARKS} marks, style undo/redo: first {first:.3} ms, median {median:.3} ms per step"
    );
}
