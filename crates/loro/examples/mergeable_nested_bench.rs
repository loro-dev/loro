//! Nested mergeable maps: the time to build a document where every container
//! below the root is a mergeable map (`ensure_mergeable_map`), to edit it, and
//! to export and import it. Each level of nesting makes the child container
//! names longer, and every local op checks the names of all its mergeable
//! ancestors. Run with
//! `cargo run -p loro --release --example mergeable_nested_bench [items] [rounds]`.
use loro::{ExportMode, LoroDoc, LoroMap};
use std::time::Instant;

const GROUPS: usize = 4;
const PROPS: usize = 8;

/// `items` mergeable maps under `root/items`, each with `GROUPS` mergeable
/// groups of `PROPS` mergeable property maps holding two values: four
/// mergeable levels below the root map (items, item, group, prop). One commit
/// per item.
fn build(items: usize) -> (LoroDoc, Vec<LoroMap>) {
    let doc = LoroDoc::new();
    doc.set_peer_id(1).unwrap();
    let list = doc.get_map("root").ensure_mergeable_map("items").unwrap();
    let mut leaves = Vec::with_capacity(items * GROUPS * PROPS);
    for i in 0..items {
        let item = list.ensure_mergeable_map(&format!("item-{i}")).unwrap();
        item.insert("name", format!("Item {i}")).unwrap();
        for g in 0..GROUPS {
            let group = item.ensure_mergeable_map(&format!("group-{g}")).unwrap();
            for p in 0..PROPS {
                let prop = group.ensure_mergeable_map(&format!("prop-{p}")).unwrap();
                prop.insert("value", (i * p) as f64).unwrap();
                prop.insert("enabled", true).unwrap();
                leaves.push(prop);
            }
        }
        doc.commit();
    }
    (doc, leaves)
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let mut args = std::env::args().skip(1);
    let items: usize = args.next().map_or(1000, |s| s.parse().unwrap());
    let rounds: usize = args.next().map_or(5, |s| s.parse().unwrap());

    let mut best = [f64::INFINITY; 5];
    let mut sizes = (0, 0);
    for _ in 0..rounds {
        let start = Instant::now();
        let (doc, leaves) = build(items);
        best[0] = best[0].min(ms(start));

        // One op on every leaf, one commit per 64 ops.
        let start = Instant::now();
        for (n, leaf) in leaves.iter().enumerate() {
            leaf.insert("value", n as f64).unwrap();
            if n % 64 == 63 {
                doc.commit();
            }
        }
        doc.commit();
        best[1] = best[1].min(ms(start));

        let start = Instant::now();
        let snapshot = doc.export(ExportMode::Snapshot).unwrap();
        best[2] = best[2].min(ms(start));
        let updates = doc.export(ExportMode::all_updates()).unwrap();
        sizes = (snapshot.len(), updates.len());

        let start = Instant::now();
        let from_snapshot = LoroDoc::new();
        from_snapshot.import(&snapshot).unwrap();
        // Reading the value decodes every container.
        let value = from_snapshot.get_deep_value();
        best[3] = best[3].min(ms(start));

        let start = Instant::now();
        let from_updates = LoroDoc::new();
        from_updates.import(&updates).unwrap();
        best[4] = best[4].min(ms(start));
        assert_eq!(from_updates.get_deep_value(), value);
    }

    println!(
        "{items} items, {} mergeable maps; snapshot {} B, updates {} B; best of {rounds}:",
        items * (1 + GROUPS + GROUPS * PROPS) + 1,
        sizes.0,
        sizes.1
    );
    for (name, t) in [
        "build (local ops)",
        "edit every leaf",
        "export snapshot",
        "import snapshot + get_deep_value",
        "import updates",
    ]
    .iter()
    .zip(best)
    {
        println!("  {name:34} {t:9.2} ms");
    }
}
