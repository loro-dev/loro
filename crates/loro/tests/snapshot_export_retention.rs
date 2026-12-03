use loro::{ExportMode, LoroDoc, LoroList, LoroMap, LoroText, TreeParentId};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn snapshot_exports_after_edits_do_not_retain_replaced_tables() {
    // A chat-like document: 125 turns, 5,000 streamed 60-byte text appends.
    let source = LoroDoc::new();
    let turns = source.get_movable_list("turns");
    let mut text: Option<LoroText> = None;
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..5_000usize {
        if i % 40 == 0 {
            let turn = turns.insert_container(turns.len(), LoroMap::new()).unwrap();
            text = Some(turn.insert_container("content", LoroText::new()).unwrap());
        }
        let mut chunk = String::new();
        for _ in 0..4 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            chunk.push_str(&format!("{seed:016x}"));
        }
        let text = text.as_ref().unwrap();
        text.insert(text.len_unicode(), &chunk[..60]).unwrap();
        source.commit();
    }
    let snapshot = source.export(ExportMode::Snapshot).unwrap();

    // Load from the snapshot, then repeat edit + commit + snapshot export.
    let doc = LoroDoc::new();
    doc.import(&snapshot).unwrap();
    let edits = doc.get_text("edits");
    let turns_in_doc = doc.get_movable_list("turns");
    let mut idx = 0usize;
    let mut round = || {
        // Materialize a distinct cold turn's child text in `DocState` on every round
        // so `read_block_cached` is genuinely exercised in `--release` as well as debug.
        let turn_map = turns_in_doc
            .get(idx % turns_in_doc.len())
            .unwrap()
            .into_container()
            .unwrap()
            .into_map()
            .unwrap();
        idx += 1;
        let turn_text = turn_map
            .get("content")
            .unwrap()
            .into_container()
            .unwrap()
            .into_text()
            .unwrap();
        assert!(!turn_text.to_string().is_empty());
        assert!(
            doc.memory_stats().block_cache_bytes > 0,
            "cold turn read should populate kv_block_cache before export"
        );
        edits.insert(0, "a").unwrap();
        doc.commit();
        let out = doc.export(ExportMode::Snapshot).unwrap();
        assert_eq!(
            doc.memory_stats().block_cache_bytes,
            0,
            "replaced SSTables left stale blocks in kv_block_cache"
        );
        out
    };
    round();
    let baseline = LIVE.load(Ordering::Relaxed);
    for _ in 0..60 {
        round();
    }
    let grown = LIVE.load(Ordering::Relaxed) - baseline;
    assert!(
        grown < 1 << 20,
        "a {} KiB document grew {:.2} MiB over 60 edit-and-export rounds",
        snapshot.len() / 1024,
        grown as f64 / 1_048_576.0
    );
    // Replaced SSTables must evict their cached blocks on drop rather than leaving
    // zombie entries in `kv_block_cache`.
    assert_eq!(
        doc.memory_stats().block_cache_bytes,
        0,
        "replaced SSTables left stale blocks in kv_block_cache"
    );

    // Also verify a fresh in-place ProseMirror-like tree document (#1367).
    let tree_doc = LoroDoc::new();
    let tree = tree_doc.get_tree("doc");
    for i in 0..500usize {
        let node = tree.create(TreeParentId::Root).unwrap();
        let meta = tree.get_meta(node).unwrap();
        meta.insert("type", "paragraph").unwrap();
        let inline = meta.insert_container("inline", LoroList::new()).unwrap();
        let para = inline.insert_container(0, LoroText::new()).unwrap();
        para.insert(
            0,
            &format!("paragraph-{i:04}-{}", "lorem ipsum ".repeat(20)),
        )
        .unwrap();
    }
    tree_doc.commit();
    let first_root = tree.roots()[0];
    let first_inline = tree
        .get_meta(first_root)
        .unwrap()
        .get("inline")
        .unwrap()
        .into_container()
        .unwrap()
        .into_list()
        .unwrap();
    let first_text = first_inline
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap();
    first_text.insert(0, "x").unwrap();
    tree_doc.commit();
    let tree_snap = tree_doc.export(ExportMode::Snapshot).unwrap();
    let tree_baseline = LIVE.load(Ordering::Relaxed);
    for _ in 0..60 {
        first_text.insert(0, "x").unwrap();
        tree_doc.commit();
        let _ = tree_doc.export(ExportMode::Snapshot).unwrap();
    }
    let tree_grown = LIVE.load(Ordering::Relaxed) - tree_baseline;
    assert!(
        tree_grown < 512 << 10,
        "fresh {} KiB tree document grew {:.2} MiB over 60 edit-and-export rounds",
        tree_snap.len() / 1024,
        tree_grown as f64 / 1_048_576.0
    );
    assert_eq!(tree_doc.memory_stats().block_cache_bytes, 0);
}
