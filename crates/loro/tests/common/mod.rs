#![allow(dead_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    borrow::Cow,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use loro::{
    event::{Diff, DiffBatch, DiffEvent, ListDiffItem, MapDelta},
    ContainerID, ExportMode, Frontiers, LoroDoc, LoroList, LoroMap, LoroText, LoroValue,
    Subscription, TextDelta, ToJson, UndoManager, ValueOrContainer, VersionVector,
};
use rustc_hash::FxHashMap;
use serde_json::Value;

pub fn peer(id: u64) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(id).unwrap();
    doc
}

pub fn send(from: &LoroDoc, to: &LoroDoc) {
    to.import(&from.export(ExportMode::updates(&to.oplog_vv())).unwrap())
        .unwrap();
}

pub fn send_with(from: &LoroDoc, to: &LoroDoc, origin: &str) {
    to.import_with(
        &from.export(ExportMode::updates(&to.oplog_vv())).unwrap(),
        origin,
    )
    .unwrap();
}

pub fn sync(a: &LoroDoc, b: &LoroDoc) {
    send(a, b);
    send(b, a);
}

pub fn from_snapshot(src: &LoroDoc) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(&src.export(ExportMode::Snapshot).unwrap())
        .unwrap();
    doc
}

pub fn from_updates(src: &LoroDoc) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(&src.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    doc
}

pub fn from_shallow(src: &LoroDoc, frontiers: &Frontiers) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.import(&src.export(ExportMode::shallow_snapshot(frontiers)).unwrap())
        .unwrap();
    doc
}

pub fn deep_json(doc: &LoroDoc) -> Value {
    doc.get_deep_value().to_json_value()
}

pub fn strip_empty_roots(mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.retain(|_, root| match root {
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            _ => true,
        });
    }
    value
}

pub fn value_without_empty_roots(doc: &LoroDoc) -> Value {
    strip_empty_roots(deep_json(doc))
}

pub fn undo_mgr(doc: &LoroDoc) -> UndoManager {
    let mut undo = UndoManager::new(doc);
    undo.set_merge_interval(0);
    undo
}

pub struct TwoPeerUndo {
    pub a: LoroDoc,
    pub b: LoroDoc,
    pub ua: UndoManager,
    pub ub: UndoManager,
}

impl TwoPeerUndo {
    pub fn new(peer_a: u64, peer_b: u64) -> Self {
        let a = peer(peer_a);
        let b = peer(peer_b);
        let ua = undo_mgr(&a);
        let ub = undo_mgr(&b);
        Self { a, b, ua, ub }
    }

    pub fn sync(&self) {
        sync(&self.a, &self.b);
    }

    pub fn converge(&self) {
        self.sync();
        assert_eq!(deep_json(&self.a), deep_json(&self.b));
    }

    pub fn undo_a(&mut self) -> bool {
        self.ua.undo().unwrap()
    }

    pub fn redo_a(&mut self) -> bool {
        self.ua.redo().unwrap()
    }

    pub fn undo_b(&mut self) -> bool {
        self.ub.undo().unwrap()
    }

    pub fn redo_b(&mut self) -> bool {
        self.ub.redo().unwrap()
    }

    pub fn assert_json(&self, expected: Value) {
        assert_eq!(deep_json(&self.a), expected);
        assert_eq!(deep_json(&self.b), expected);
    }
}

pub fn ml_map(doc: &LoroDoc, list: &str, idx: usize) -> LoroMap {
    doc.get_movable_list(list)
        .get(idx)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
}

pub fn ml_list(doc: &LoroDoc, list: &str, idx: usize) -> LoroList {
    doc.get_movable_list(list)
        .get(idx)
        .unwrap()
        .into_container()
        .unwrap()
        .into_list()
        .unwrap()
}

pub fn map_child_map(map: &LoroMap, key: &str) -> LoroMap {
    map.get(key)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap()
}

pub fn map_child_list(map: &LoroMap, key: &str) -> LoroList {
    map.get(key)
        .unwrap()
        .into_container()
        .unwrap()
        .into_list()
        .unwrap()
}

pub fn map_child_text(map: &LoroMap, key: &str) -> LoroText {
    map.get(key)
        .unwrap()
        .into_container()
        .unwrap()
        .into_text()
        .unwrap()
}

pub fn owned_diff(diff: Diff<'_>) -> Diff<'static> {
    match diff {
        Diff::List(l) => Diff::List(l),
        Diff::Text(t) => Diff::Text(t),
        Diff::Map(m) => Diff::Map(MapDelta {
            updated: m
                .updated
                .into_iter()
                .map(|(k, v)| (Cow::Owned(k.into_owned()), v))
                .collect(),
        }),
        Diff::Tree(t) => Diff::Tree(Cow::Owned(t.into_owned())),
        #[cfg(feature = "counter")]
        Diff::Counter(c) => Diff::Counter(c),
        _ => Diff::Unknown,
    }
}

pub fn diff_batch(items: impl IntoIterator<Item = (ContainerID, Diff<'static>)>) -> DiffBatch {
    let mut batch = DiffBatch::default();
    for (id, diff) in items {
        batch.push(id, diff).unwrap();
    }
    batch
}

pub fn attrs(
    pairs: impl IntoIterator<Item = (&'static str, LoroValue)>,
) -> FxHashMap<String, LoroValue> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn td_ins(insert: &str, style: Option<FxHashMap<String, LoroValue>>) -> TextDelta {
    TextDelta::Insert {
        insert: insert.to_string(),
        attributes: style,
    }
}

pub fn td_ret(retain: usize, style: Option<FxHashMap<String, LoroValue>>) -> TextDelta {
    TextDelta::Retain {
        retain,
        attributes: style,
    }
}

pub fn td_del(delete: usize) -> TextDelta {
    TextDelta::Delete { delete }
}

pub fn ld_ins(values: Vec<ValueOrContainer>, is_move: bool) -> ListDiffItem {
    ListDiffItem::Insert {
        insert: values,
        is_move,
    }
}

pub fn ld_del(delete: usize) -> ListDiffItem {
    ListDiffItem::Delete { delete }
}

pub fn ld_ret(retain: usize) -> ListDiffItem {
    ListDiffItem::Retain { retain }
}

pub fn map_set(key: &str, value: Option<ValueOrContainer>) -> Diff<'static> {
    Diff::Map(MapDelta {
        updated: FxHashMap::from_iter([(Cow::Owned(key.to_string()), value)]),
    })
}

pub struct EventCounter {
    pub count: Arc<AtomicUsize>,
    _sub: Subscription,
}

impl EventCounter {
    pub fn subscribe(doc: &LoroDoc) -> Self {
        let count = Arc::new(AtomicUsize::new(0));
        let sink = count.clone();
        let sub = doc.subscribe_root(Arc::new(move |_| {
            sink.fetch_add(1, Ordering::SeqCst);
        }));
        Self { count, _sub: sub }
    }

    pub fn get(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    pub fn take(&self) -> usize {
        self.count.swap(0, Ordering::SeqCst)
    }
}

pub struct EventRecorder {
    pub batches: Arc<Mutex<Vec<DiffBatch>>>,
    _sub: Subscription,
}

impl EventRecorder {
    pub fn subscribe(doc: &LoroDoc) -> Self {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = batches.clone();
        let sub = doc.subscribe_root(Arc::new(move |e: DiffEvent| {
            let mut batch = DiffBatch::default();
            for d in e.events {
                batch
                    .push(d.target.clone(), owned_diff(d.diff))
                    .unwrap_or_else(|_| panic!("duplicate container in event"));
            }
            sink.lock().unwrap().push(batch);
        }));
        Self { batches, _sub: sub }
    }

    pub fn drain_to(&self, mirror: &LoroDoc) {
        for batch in self.batches.lock().unwrap().drain(..) {
            mirror.apply_diff(batch).unwrap();
        }
        mirror.commit();
    }
}

pub struct DocStateSnapshot {
    pub value: LoroValue,
    pub vv: VersionVector,
    pub state_vv: VersionVector,
}

impl DocStateSnapshot {
    pub fn of(doc: &LoroDoc) -> Self {
        Self {
            value: doc.get_deep_value(),
            vv: doc.oplog_vv(),
            state_vv: doc.state_vv(),
        }
    }

    pub fn assert_unchanged(&self, doc: &LoroDoc) {
        assert_eq!(doc.get_deep_value(), self.value);
        assert_eq!(doc.oplog_vv(), self.vv);
        assert_eq!(doc.state_vv(), self.state_vv);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Lcg(pub u64);

impl Lcg {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        ((self.next_u64() >> 33) as usize) % n
    }
}

pub fn median_ms(runs: usize, mut f: impl FnMut()) -> f64 {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        f();
        samples.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[runs / 2]
}

pub struct LargestAllocation {
    largest: AtomicUsize,
}

impl LargestAllocation {
    pub const fn new() -> Self {
        Self {
            largest: AtomicUsize::new(0),
        }
    }

    pub fn reset(&self) {
        self.largest.store(0, Ordering::Relaxed);
    }

    pub fn largest(&self) -> usize {
        self.largest.load(Ordering::Relaxed)
    }
}

unsafe impl GlobalAlloc for LargestAllocation {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.largest.fetch_max(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        self.largest.fetch_max(size, Ordering::Relaxed);
        System.realloc(ptr, layout, size)
    }
}
