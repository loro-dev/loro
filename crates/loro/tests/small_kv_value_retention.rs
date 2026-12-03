//! A small value read from a KV block and kept by a long-lived structure must not
//! keep the whole decoded ~4 KiB block alive after the block cache drops it.
//! See `context/memory-analysis.md`, "Small KV values are copied when retained".
use loro::{LoroDoc, LoroList, LoroMap, MemoryBudget, ID};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

struct LiveBytes;

static LIVE: AtomicIsize = AtomicIsize::new(0);
/// Serializes the tests in this file: they share the `LIVE` counter.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

unsafe impl GlobalAlloc for LiveBytes {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Relaxed);
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        LIVE.fetch_add(size as isize - layout.size() as isize, Relaxed);
        System.realloc(ptr, layout, size)
    }
}

// Own binary so unrelated tests cannot affect the counter.
#[global_allocator]
static ALLOCATOR: LiveBytes = LiveBytes;

const CONTAINERS: usize = 4500;
/// Read one entry in `STRIDE`, so that every read lands in a different KV block
/// (a 4 KiB block holds about 50 of the ~80-byte entries below).
const STRIDE: usize = 60;
const READS: usize = CONTAINERS / STRIDE;
/// A pinned block costs about 5 KiB per read (measured 5.2 KiB for containers, 4.9 KiB
/// for change blocks). A copied value plus the wrapper or parsed change around it
/// measured 1.4 KiB and 1.0 KiB.
const MAX_RETAINED_PER_READ: isize = 2560;

/// Open `snapshot` with a KV block cache that keeps nothing, so whatever stays
/// alive after a read is held by the document's own structures.
fn open_without_block_cache(snapshot: &[u8]) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_memory_budget(MemoryBudget::new().with_max_kv_block_cache_bytes(0));
    doc.import(snapshot).unwrap();
    doc
}

#[test]
fn sparse_small_container_reads_do_not_pin_kv_blocks() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let source = LoroDoc::new();
    for i in 0..CONTAINERS {
        let map = source.get_map(format!("m{i:05}"));
        map.insert("v", i as i64).unwrap();
        map.insert("pad", "x".repeat(48)).unwrap();
    }
    source.commit();
    let snapshot = source.export(loro::ExportMode::Snapshot).unwrap();
    drop(source);

    let doc = open_without_block_cache(&snapshot);
    let names: Vec<String> = (0..READS).map(|r| format!("m{:05}", r * STRIDE)).collect();
    let mut handlers = Vec::with_capacity(READS);
    // Warm up anything shared (arena, root lookups) with one read outside the measurement.
    let _ = doc.get_map("m00001").get_value();

    let before = LIVE.load(Relaxed);
    for (r, name) in names.iter().enumerate() {
        // Getting the handler loads the container's lazy wrapper into the store.
        let map = doc.get_map(name.as_str());
        let value = map.get_value();
        handlers.push(map);
        assert_eq!(
            value.into_map().unwrap().get("v").unwrap(),
            &((r * STRIDE) as i64).into()
        );
    }
    let retained = LIVE.load(Relaxed) - before;
    assert!(
        retained < READS as isize * MAX_RETAINED_PER_READ,
        "{READS} sparse reads of small containers retained {retained} bytes"
    );
}

/// Child containers are not loaded when their handler is created, so their first read
/// takes the store's cold KV path and keeps the wrapper as a cached value.
#[test]
fn sparse_small_child_container_reads_do_not_pin_kv_blocks() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let source = LoroDoc::new();
    let list = source.get_list("list");
    for i in 0..CONTAINERS {
        let map = list.insert_container(i, LoroMap::new()).unwrap();
        map.insert("v", i as i64).unwrap();
        map.insert("pad", "x".repeat(48)).unwrap();
    }
    source.commit();
    let snapshot = source.export(loro::ExportMode::Snapshot).unwrap();
    drop(source);

    let doc = open_without_block_cache(&snapshot);
    let list: LoroList = doc.get_list("list");
    // Read the root list once, outside the measurement, to get the child handlers.
    let children: Vec<LoroMap> = (0..READS)
        .map(|r| {
            list.get(r * STRIDE)
                .unwrap()
                .into_container()
                .unwrap()
                .into_map()
                .unwrap()
        })
        .collect();
    let _ = list
        .get(1)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
        .get_value();

    let before = LIVE.load(Relaxed);
    for (r, map) in children.iter().enumerate() {
        let value = map.get_value();
        assert_eq!(
            value.into_map().unwrap().get("v").unwrap(),
            &((r * STRIDE) as i64).into()
        );
    }
    let retained = LIVE.load(Relaxed) - before;
    assert!(
        retained < READS as isize * MAX_RETAINED_PER_READ,
        "{READS} sparse reads of small child containers retained {retained} bytes"
    );
}

#[test]
fn sparse_small_change_block_reads_do_not_pin_kv_blocks() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let source = LoroDoc::new();
    let map = source.get_map("m");
    for i in 0..CONTAINERS {
        source.set_peer_id(i as u64 + 1).unwrap();
        map.insert("v", i as i64).unwrap();
        source.commit();
    }
    let snapshot = source.export(loro::ExportMode::Snapshot).unwrap();
    drop(source);

    let doc = open_without_block_cache(&snapshot);
    // Warm up with one read outside the measurement.
    assert!(doc.get_change(ID::new(2, 0)).is_some());

    let before = LIVE.load(Relaxed);
    for r in 0..READS {
        let peer = (r * STRIDE) as u64 + 3;
        let change = doc.get_change(ID::new(peer, 0)).unwrap();
        assert_eq!(change.id.peer, peer);
    }
    let retained = LIVE.load(Relaxed) - before;
    assert!(
        retained < READS as isize * MAX_RETAINED_PER_READ,
        "{READS} sparse reads of small change blocks retained {retained} bytes"
    );
}
