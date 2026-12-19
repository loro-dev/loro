use crate::change::{Change, Lamport, Timestamp};
use crate::dag::{AncestorCoverWalker, CoverTargets, Dag, DagNode};
use crate::id::{Counter, ID};
use crate::span::{HasId, HasLamport};
use crate::sync::{AtomicBool, AtomicI64, AtomicU64, Mutex};
use crate::version::{shrink_frontiers, Frontiers, ImVersionVector, VersionVector};
use loro_common::{
    FxHashMap, FxHashSet, HasCounter, HasCounterSpan, HasIdSpan, HasLamportSpan, LoroError,
    LoroResult, OrderedMap, OrderedSet, PeerID,
};
use once_cell::sync::OnceCell;
use rle::{HasIndex, HasLength, Mergable, Sliceable};
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::fmt::Display;
#[cfg(test)]
use std::ops::ControlFlow;
use std::ops::Deref;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;
use tracing::instrument;

use super::change_store::BatchDecodeInfo;
#[cfg(debug_assertions)]
use super::change_store::DebugHeaderNodes;
use super::ChangeStore;

const HEAD_LAMPORT_UNCACHED: u64 = u64::MAX;
const HEAD_TIMESTAMP_UNCACHED: i64 = i64::MIN;

/// [AppDag] maintains the causal graph of the app.
/// It's faster to answer questions like what the meet of two versions is
#[derive(Debug)]
pub struct AppDag {
    change_store: ChangeStore,
    /// It only contains nodes that are already parsed.
    ///
    /// - All the unparsed op ids must be included in `unparsed_vv`.
    /// - All the parsed and unparsed op ids must be included in `vv`.
    map: Mutex<OrderedMap<ID, AppDagNode>>,
    /// The latest known frontiers
    frontiers: Frontiers,
    /// The latest known version vector
    vv: VersionVector,
    /// The earliest known frontiers
    shallow_since_frontiers: Frontiers,
    /// The deps of the shallow frontier when it is single-head; `None` for non-shallow
    /// or multi-head shallow roots (where each head may have distinct deps).
    shallow_root_frontiers_deps: Option<Frontiers>,
    /// The vv of shallow_frontiers_deps
    shallow_since_vv: ImVersionVector,
    /// Ops included in the version vector but not parsed yet
    ///
    /// # Invariants
    ///
    /// - `vv` >= `unparsed_vv`
    unparsed_vv: Mutex<VersionVector>,
    /// It's a set of points which are deps of some parsed ops.
    /// But the ops in this set are not parsed yet. When they are parsed,
    /// we need to make sure it breaks at the given point.
    unhandled_dep_points: Mutex<OrderedSet<ID>>,
    pending_txn_node: Option<AppDagNode>,
    /// Cached `frontiers_to_next_lamport(&self.frontiers)` when no pending txn is open,
    /// or `HEAD_LAMPORT_UNCACHED` when invalidated.
    head_next_lamport: AtomicU64,
    /// Cached `get_greatest_timestamp(&self.frontiers)` (clamped `>= 0`) when no pending
    /// txn is open, or `HEAD_TIMESTAMP_UNCACHED` when invalidated.
    head_max_timestamp: AtomicI64,
    pre_txn_head_summary: Option<(u64, i64, usize)>,
    import_rollback_has_journal: AtomicBool,
    import_rollback: Mutex<Option<AppDagRollback>>,
}

#[derive(Debug)]
pub(crate) struct AppDagRollback {
    frontiers: Frontiers,
    vv: Arc<VersionVector>,
    unparsed_vv: VersionVector,
    shallow_since_frontiers: Frontiers,
    shallow_root_frontiers_deps: Option<Frontiers>,
    shallow_since_vv: ImVersionVector,
    pending_txn_node: Option<AppDagNode>,
    head_next_lamport: u64,
    head_max_timestamp: i64,
    pre_txn_head_summary: Option<(u64, i64, usize)>,
    map_entries_before_mutation: FxHashMap<ID, Option<AppDagNode>>,
    unhandled_dep_point_log: Vec<UnhandledDepPointLog>,
}

#[derive(Debug)]
enum UnhandledDepPointLog {
    Added(ID),
    Removed(ID),
}

#[derive(Debug, Clone)]
pub struct AppDagNode {
    inner: Arc<AppDagNodeInner>,
}

impl Deref for AppDagNode {
    type Target = AppDagNodeInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl AppDagNode {
    pub fn new(inner: AppDagNodeInner) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppDagNodeInner {
    pub(crate) peer: PeerID,
    pub(crate) cnt: Counter,
    pub(crate) lamport: Lamport,
    pub(crate) deps: Frontiers,
    pub(crate) vv: OnceCell<ImVersionVector>,
    /// A flag indicating whether any other nodes from a different peer depend on this node.
    /// The calculation of frontiers is based on the property that a node does not depend
    /// on the middle of other nodes.
    pub(crate) has_succ: bool,
    pub(crate) len: usize,
}

impl From<AppDagNodeInner> for AppDagNode {
    fn from(inner: AppDagNodeInner) -> Self {
        AppDagNode {
            inner: Arc::new(inner),
        }
    }
}

impl AppDag {
    pub(super) fn new(change_store: ChangeStore) -> Self {
        Self {
            change_store,
            map: Mutex::new(OrderedMap::new()),
            frontiers: Frontiers::default(),
            vv: VersionVector::default(),
            unparsed_vv: Mutex::new(VersionVector::default()),
            unhandled_dep_points: Mutex::new(OrderedSet::new()),
            shallow_since_frontiers: Default::default(),
            shallow_root_frontiers_deps: None,
            shallow_since_vv: Default::default(),
            pending_txn_node: None,
            head_next_lamport: AtomicU64::new(0),
            head_max_timestamp: AtomicI64::new(Timestamp::default()),
            pre_txn_head_summary: None,
            import_rollback_has_journal: AtomicBool::new(false),
            import_rollback: Mutex::new(None),
        }
    }

    pub fn frontiers(&self) -> &Frontiers {
        &self.frontiers
    }

    pub fn vv(&self) -> &VersionVector {
        &self.vv
    }

    pub fn shallow_since_vv(&self) -> &ImVersionVector {
        &self.shallow_since_vv
    }

    pub fn shallow_since_frontiers(&self) -> &Frontiers {
        &self.shallow_since_frontiers
    }

    pub(crate) fn estimated_memory_bytes(&self) -> usize {
        let map_len = self.map.lock().len();
        let node_bytes = map_len.saturating_mul(
            std::mem::size_of::<ID>() + std::mem::size_of::<AppDagNodeInner>() + 48,
        );
        let vv_bytes = self
            .vv
            .len()
            .saturating_add(self.unparsed_vv.lock().len())
            .saturating_mul(16)
            .saturating_add(self.shallow_since_vv.estimated_heap_bytes());
        let dep_point_bytes = self.unhandled_dep_points.lock().len().saturating_mul(32);
        let frontier_bytes = self
            .frontiers
            .len()
            .saturating_add(self.shallow_since_frontiers.len())
            .saturating_add(
                self.shallow_root_frontiers_deps
                    .as_ref()
                    .map_or(0, |f| f.len()),
            )
            .saturating_mul(std::mem::size_of::<ID>());
        node_bytes
            .saturating_add(vv_bytes)
            .saturating_add(dep_point_bytes)
            .saturating_add(frontier_bytes)
    }

    pub(crate) fn begin_import_rollback(&mut self, old_vv: Arc<VersionVector>) {
        let old_vv_is_empty = self.vv.is_empty();
        let mut rollback = self.import_rollback.lock();
        debug_assert!(rollback.is_none());
        *rollback = Some(AppDagRollback {
            frontiers: self.frontiers.clone(),
            vv: old_vv,
            unparsed_vv: self.unparsed_vv.lock().clone(),
            shallow_since_frontiers: self.shallow_since_frontiers.clone(),
            shallow_root_frontiers_deps: self.shallow_root_frontiers_deps.clone(),
            shallow_since_vv: self.shallow_since_vv.clone(),
            pending_txn_node: self.pending_txn_node.clone(),
            head_next_lamport: self.head_next_lamport.load(AtomicOrdering::Relaxed),
            head_max_timestamp: self.head_max_timestamp.load(AtomicOrdering::Relaxed),
            pre_txn_head_summary: self.pre_txn_head_summary,
            map_entries_before_mutation: FxHashMap::default(),
            unhandled_dep_point_log: Vec::new(),
        });
        self.import_rollback_has_journal
            .store(!old_vv_is_empty, AtomicOrdering::Relaxed);
    }

    pub(crate) fn has_pending_txn(&self) -> bool {
        self.pending_txn_node.is_some()
    }

    pub(crate) fn commit_import_rollback(&mut self) {
        self.import_rollback_has_journal
            .store(false, AtomicOrdering::Relaxed);
        *self.import_rollback.lock() = None;
    }

    pub(crate) fn rollback_import(&mut self) {
        self.import_rollback_has_journal
            .store(false, AtomicOrdering::Relaxed);
        let Some(checkpoint) = self.import_rollback.lock().take() else {
            return;
        };

        let imported_spans = self.vv.sub_iter(&checkpoint.vv).collect::<Vec<_>>();
        let mut map = self.map.lock();
        for span in imported_spans {
            let start = ID::new(span.peer, span.counter.start);
            let end = ID::new(span.peer, span.counter.end);
            let keys = map.range(start..end).map(|(id, _)| *id).collect::<Vec<_>>();
            for key in keys {
                map.remove(&key);
            }
        }

        for (id, node) in checkpoint.map_entries_before_mutation {
            if let Some(node) = node {
                map.insert(id, node);
            } else {
                map.remove(&id);
            }
        }
        drop(map);

        self.frontiers = checkpoint.frontiers;
        self.vv = (*checkpoint.vv).clone();
        self.shallow_since_frontiers = checkpoint.shallow_since_frontiers;
        self.shallow_root_frontiers_deps = checkpoint.shallow_root_frontiers_deps;
        self.shallow_since_vv = checkpoint.shallow_since_vv;
        *self.unparsed_vv.lock() = checkpoint.unparsed_vv;

        let mut unhandled_dep_points = self.unhandled_dep_points.lock();
        if checkpoint.vv.is_empty() {
            unhandled_dep_points.clear();
        }
        for item in checkpoint.unhandled_dep_point_log.into_iter().rev() {
            match item {
                UnhandledDepPointLog::Added(id) => {
                    unhandled_dep_points.remove(&id);
                }
                UnhandledDepPointLog::Removed(id) => {
                    unhandled_dep_points.insert(id);
                }
            }
        }
        drop(unhandled_dep_points);

        self.pending_txn_node = checkpoint.pending_txn_node;
        self.head_next_lamport
            .store(checkpoint.head_next_lamport, AtomicOrdering::Relaxed);
        self.head_max_timestamp
            .store(checkpoint.head_max_timestamp, AtomicOrdering::Relaxed);
        self.pre_txn_head_summary = checkpoint.pre_txn_head_summary;
    }

    fn record_map_entry_before_mutation(&self, map: &OrderedMap<ID, AppDagNode>, id: ID) {
        if !self
            .import_rollback_has_journal
            .load(AtomicOrdering::Relaxed)
        {
            return;
        }

        self.record_map_entry_before_replacement(id, map.get(&id).cloned());
    }

    fn record_map_entry_before_replacement(&self, id: ID, old: Option<AppDagNode>) {
        if !self
            .import_rollback_has_journal
            .load(AtomicOrdering::Relaxed)
        {
            return;
        }

        let mut rollback = self.import_rollback.lock();
        let Some(rollback) = rollback.as_mut() else {
            return;
        };

        let old_end = rollback.vv.get(&id.peer).copied().unwrap_or(0);
        if id.counter >= old_end {
            return;
        }

        rollback
            .map_entries_before_mutation
            .entry(id)
            .or_insert(old);
    }

    fn record_unhandled_dep_point(&self, entry: UnhandledDepPointLog) {
        if !self
            .import_rollback_has_journal
            .load(AtomicOrdering::Relaxed)
        {
            return;
        }

        if let Some(rollback) = self.import_rollback.lock().as_mut() {
            rollback.unhandled_dep_point_log.push(entry);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.vv.is_empty()
    }

    #[tracing::instrument(skip_all, name = "handle_new_change")]
    pub(super) fn handle_new_change(
        &mut self,
        change: &Change,
        from_local: bool,
        rollback_old_vv: Option<&VersionVector>,
    ) -> (u64, i64, usize) {
        let pre_summary = if from_local {
            self.pre_txn_head_summary.take().unwrap_or((
                HEAD_LAMPORT_UNCACHED,
                HEAD_TIMESTAMP_UNCACHED,
                0,
            ))
        } else {
            (
                self.head_next_lamport.load(AtomicOrdering::Relaxed),
                self.head_max_timestamp.load(AtomicOrdering::Relaxed),
                self.frontiers.len(),
            )
        };
        self.invalidate_head_summary();

        let len = change.content_len();
        self.update_version_on_new_change(change, from_local);
        #[cfg(debug_assertions)]
        {
            let unhandled_dep_points = self.unhandled_dep_points.lock();
            let c = unhandled_dep_points
                .range(change.id_start()..change.id_end())
                .count();
            assert!(c == 0);
        }

        let mut inserted = false;
        if change.deps_on_self() {
            let record_old_node_before_merge = rollback_old_vv
                .and_then(|vv| vv.get(&change.id.peer).copied())
                .filter(|old_end| *old_end == change.id.counter);
            // We may not need to push new element to dag because it only depends on itself
            inserted = self.with_last_mut_of_peer(
                change.id.peer,
                change.id.counter - 1,
                record_old_node_before_merge,
                |last| {
                    let Some((_, last)) = last else {
                        return false;
                    };
                    if last.has_succ {
                        // Don't merge the node if there are other nodes depending on it
                        return false;
                    }

                    assert_eq!(last.peer, change.id.peer, "peer id is not the same");
                    assert_eq!(
                        last.cnt + last.len as Counter,
                        change.id.counter,
                        "counter is not continuous"
                    );
                    assert_eq!(
                        last.lamport + last.len as Lamport,
                        change.lamport,
                        "lamport is not continuous"
                    );
                    let last = Arc::make_mut(&mut last.inner);
                    last.len = (change.id.counter - last.cnt) as usize + len;
                    last.has_succ = false;
                    true
                },
            );
        }

        if !inserted {
            let node: AppDagNode = AppDagNodeInner {
                vv: OnceCell::new(),
                peer: change.id.peer,
                cnt: change.id.counter,
                lamport: change.lamport,
                deps: change.deps.clone(),
                has_succ: false,
                len,
            }
            .into();

            let mut map = self.map.lock();
            map.insert(node.id_start(), node);
            self.handle_deps_break_points(change.deps.iter(), change.id.peer, Some(&mut map));
        }

        pre_summary
    }

    fn next_head_metric<T: Copy + Ord>(
        new_frontiers_len: usize,
        old_frontiers_len: usize,
        old: T,
        new: T,
        uncached: T,
        zero: T,
    ) -> T {
        if new_frontiers_len == 0 {
            zero
        } else if new_frontiers_len == 1 {
            new
        } else if old == uncached {
            uncached
        } else if new >= old {
            new
        } else if new_frontiers_len == old_frontiers_len + 1 {
            old
        } else {
            uncached
        }
    }

    pub(super) fn finish_head_summary_after_change(
        &self,
        pre_summary: (u64, i64, usize),
        change_last_id: ID,
        change_end_lamport: Lamport,
        stored_timestamp: Timestamp,
    ) {
        let (old_next_lp, old_max_ts, old_frontiers_len) = pre_summary;
        let new_frontiers_len = self.frontiers.len();
        if new_frontiers_len == 1 {
            debug_assert_eq!(self.frontiers.as_single(), Some(change_last_id));
        }
        let new_next_lp = Self::next_head_metric(
            new_frontiers_len,
            old_frontiers_len,
            old_next_lp,
            change_end_lamport as u64,
            HEAD_LAMPORT_UNCACHED,
            0,
        );
        let new_max_ts = Self::next_head_metric(
            new_frontiers_len,
            old_frontiers_len,
            old_max_ts,
            stored_timestamp.max(Timestamp::default()),
            HEAD_TIMESTAMP_UNCACHED,
            Timestamp::default(),
        );
        self.head_next_lamport
            .store(new_next_lp, AtomicOrdering::Relaxed);
        self.head_max_timestamp
            .store(new_max_ts, AtomicOrdering::Relaxed);
    }

    pub(crate) fn cached_head_max_timestamp(&self) -> Option<Timestamp> {
        let ts = self.head_max_timestamp.load(AtomicOrdering::Relaxed);
        (ts != HEAD_TIMESTAMP_UNCACHED).then_some(ts)
    }

    pub(crate) fn set_cached_head_max_timestamp(&self, ts: Timestamp) {
        self.head_max_timestamp
            .store(ts.max(Timestamp::default()), AtomicOrdering::Relaxed);
    }

    fn try_with_node_mut<R>(
        &self,
        map: &mut OrderedMap<ID, AppDagNode>,
        id: ID,
        f: impl FnOnce(Option<(ID, &mut AppDagNode)>) -> R,
    ) -> R {
        let x = map.range_mut(..=id).next_back();
        if let Some((node_id, node)) = x {
            if node.contains_id(id) {
                f(Some((*node_id, node)))
            } else {
                f(None)
            }
        } else {
            f(None)
        }
    }

    pub(crate) fn find_deps_of_id(&self, id: ID) -> Frontiers {
        let Some(node) = self.get(id) else {
            return Frontiers::default();
        };

        let offset = id.counter - node.cnt;
        if offset == 0 {
            node.deps.clone()
        } else {
            ID::new(id.peer, node.cnt + offset - 1).into()
        }
    }

    pub(crate) fn with_last_mut_of_peer<R>(
        &mut self,
        peer: PeerID,
        prev_counter: Counter,
        record_if_before: Option<Counter>,
        f: impl FnOnce(Option<(ID, &mut AppDagNode)>) -> R,
    ) -> R {
        let _ = self.ensure_lazy_load_node(ID::new(peer, prev_counter));
        let mut binding = self.map.lock();
        let last = binding
            .range_mut(ID::new(peer, 0)..=ID::new(peer, Counter::MAX))
            .next_back()
            .map(|(id, v)| {
                if record_if_before.is_some_and(|old_end| id.counter < old_end) {
                    self.record_map_entry_before_replacement(*id, Some(v.clone()));
                }
                (*id, v)
            });
        f(last)
    }

    fn update_version_on_new_change(&mut self, change: &Change, from_local: bool) {
        if from_local {
            assert!(self.pending_txn_node.take().is_some());
            assert_eq!(
                self.vv.get(&change.id.peer).copied().unwrap_or(0),
                change.ctr_end()
            );
        } else {
            let id_last = change.id_last();
            self.frontiers
                .update_frontiers_on_new_change(id_last, &change.deps);
            assert!(self.pending_txn_node.is_none());
            assert_eq!(
                self.vv.get(&change.id.peer).copied().unwrap_or(0),
                change.id.counter
            );
            self.vv.extend_to_include_last_id(id_last);
        }
    }

    fn lazy_load_nodes_internal(
        &self,
        nodes: Vec<AppDagNode>,
        peer: u64,
        map_input: Option<&mut OrderedMap<ID, AppDagNode>>,
    ) {
        assert!(!nodes.is_empty());
        let mut map_guard = None;
        let map = map_input.unwrap_or_else(|| {
            map_guard = Some(self.map.lock());
            map_guard.as_mut().unwrap()
        });
        let new_dag_start_counter_for_the_peer = nodes[0].cnt;
        let nodes_cnt_end = nodes.last().unwrap().ctr_end();
        let mut unparsed_vv = self.unparsed_vv.lock();
        let end_counter = unparsed_vv[&peer];
        assert!(end_counter <= nodes_cnt_end);
        let mut deps_on_others = Vec::new();
        let mut break_point_set = self.unhandled_dep_points.lock();
        for mut node in nodes {
            if node.cnt >= end_counter {
                // skip already parsed nodes
                break;
            }

            if node.cnt + node.len as Counter > end_counter {
                node = node.slice(0, (end_counter - node.cnt) as usize);
                // This is unlikely to happen
            }

            for dep in node.deps.iter() {
                if dep.peer != peer {
                    deps_on_others.push(dep);
                }
            }

            // PERF: we can try to merge the node with the previous node
            let break_point_ends: Vec<_> = break_point_set
                .range(node.id_start()..node.id_end())
                .map(|id| (id.counter - node.cnt) as usize + 1)
                .collect();
            if break_point_ends.is_empty() {
                self.record_map_entry_before_mutation(map, node.id_start());
                map.insert(node.id_start(), node);
            } else {
                let mut slice_start = 0;
                for slice_end in break_point_ends.iter().copied() {
                    let mut slice_node = node.slice(slice_start, slice_end);
                    let inner = Arc::make_mut(&mut slice_node.inner);
                    inner.has_succ = true;
                    self.record_map_entry_before_mutation(map, slice_node.id_start());
                    map.insert(slice_node.id_start(), slice_node);
                    slice_start = slice_end;
                }

                let last_break_point = break_point_ends.last().copied().unwrap();
                if last_break_point != node.len {
                    let slice_node = node.slice(last_break_point, node.len);
                    self.record_map_entry_before_mutation(map, slice_node.id_start());
                    map.insert(slice_node.id_start(), slice_node);
                }

                for break_point in break_point_ends.into_iter() {
                    let id = node.id_start().inc(break_point as Counter - 1);
                    if break_point_set.remove(&id) {
                        self.record_unhandled_dep_point(UnhandledDepPointLog::Removed(id));
                    }
                }
            }
        }

        if new_dag_start_counter_for_the_peer == 0 {
            unparsed_vv.remove(&peer);
        } else {
            unparsed_vv.insert(peer, new_dag_start_counter_for_the_peer);
        }
        drop(unparsed_vv);
        drop(break_point_set);
        self.handle_deps_break_points(deps_on_others.iter().copied(), peer, Some(map));
    }

    fn handle_deps_break_points(
        &self,
        ids: impl IntoIterator<Item = ID>,
        skip_peer: PeerID,
        map: Option<&mut OrderedMap<ID, AppDagNode>>,
    ) {
        let mut map_guard = None;
        let map = map.unwrap_or_else(|| {
            map_guard = Some(self.map.lock());
            map_guard.as_mut().unwrap()
        });
        for id in ids {
            if id.peer == skip_peer {
                continue;
            }

            let mut handled = false;
            let ans = self.try_with_node_mut(map, id, |target| {
                // We don't need to break the dag node if it's not loaded yet
                let (target_id, target) = target?;
                if target.ctr_last() == id.counter {
                    self.record_map_entry_before_replacement(target_id, Some(target.clone()));
                    let target = Arc::make_mut(&mut target.inner);
                    handled = true;
                    target.has_succ = true;
                    None
                } else {
                    // We need to split the target node into two part
                    // so that we can ensure the new change depends on the
                    // last id of a dag node.

                    let new_node =
                        target.slice(id.counter as usize - target.cnt as usize + 1, target.len);
                    self.record_map_entry_before_replacement(target_id, Some(target.clone()));
                    let target = Arc::make_mut(&mut target.inner);
                    target.len -= new_node.len;
                    Some(new_node)
                }
            });

            if let Some(new_node) = ans {
                self.record_map_entry_before_mutation(map, new_node.id_start());
                map.insert(new_node.id_start(), new_node);
            } else if !handled {
                let mut unhandled_dep_points = self.unhandled_dep_points.lock();
                if unhandled_dep_points.insert(id) {
                    self.record_unhandled_dep_point(UnhandledDepPointLog::Added(id));
                }
            }
        }
    }

    fn ensure_lazy_load_node(&self, id: ID) -> LoroResult<()> {
        // A negative counter is below every node, however much of the peer is loaded.
        if id.counter < 0 || self.shallow_since_vv.includes_id(id) {
            return Ok(());
        }

        loop {
            // We need to load all the dag nodes that has the same peer and greater counter than the given `id`
            // Because we only record the end counter of the unparsed version on `unparsed_vv`
            let unparsed_end = {
                let unparsed_vv = self.unparsed_vv.lock();
                unparsed_vv.get(&id.peer).copied().unwrap_or(0)
            };
            if unparsed_end <= id.counter {
                return Ok(());
            }

            let last_unparsed_id = ID::new(id.peer, unparsed_end - 1);
            let Some(nodes) = self
                .change_store
                .get_dag_nodes_that_contains(last_unparsed_id)
            else {
                // An unreadable external block is recorded by ChangeStore; return its
                // decode error. A parsable store missing an id promised by unparsed_vv
                // is still an impossible internal inconsistency and must fail fast.
                self.change_store.corrupt_block_error()?;
                panic!("unparsed vv don't match with change store. Id:{id} is not in change store")
            };

            self.lazy_load_nodes_internal(nodes, id.peer, None);
        }
    }

    pub fn total_parsed_dag_node(&self) -> usize {
        self.map.lock().len()
    }

    pub(crate) fn set_version_by_fast_snapshot_import(
        &mut self,
        v: BatchDecodeInfo,
    ) -> LoroResult<()> {
        assert!(self.vv.is_empty());
        *self.unparsed_vv.lock() = v.vv.clone();
        self.vv = v.vv;
        self.frontiers = v.frontiers;
        self.head_next_lamport
            .store(v.next_lamport as u64, AtomicOrdering::Relaxed);
        self.head_max_timestamp.store(
            v.max_timestamp.max(Timestamp::default()),
            AtomicOrdering::Relaxed,
        );
        self.pre_txn_head_summary = None;
        if let Some((vv, f)) = v.start_version {
            if f.is_empty() {
                if vv.values().any(|&c| c > 0) {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                self.shallow_root_frontiers_deps = None;
                self.shallow_since_frontiers = f;
                self.shallow_since_vv = ImVersionVector::from_vv(&vv);
                return Ok(());
            }

            let is_multi_head = f.len() > 1;
            let mut single_root_deps = None;
            let mut any_root_has_deps = false;
            for id in f.iter() {
                if id.counter < 0 {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                let start_cnt = vv.get(&id.peer).copied().unwrap_or(0);
                if start_cnt != id.counter {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                let Some(node) = self.try_get(id)? else {
                    return Err(LoroError::DecodeDataCorruptionError);
                };
                if node.cnt != id.counter {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                // For a multi-head root, if a root head shares a DAG node with
                // `id.inc(1)`, that subsequent op only depends on `id` and is
                // concurrent with the other heads — violating criticality.
                if is_multi_head && node.len > 1 {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                if !node.deps.is_empty() {
                    any_root_has_deps = true;
                    for dep in node.deps.iter() {
                        if dep.counter < 0 || !vv.includes_id(dep) {
                            return Err(LoroError::DecodeDataCorruptionError);
                        }
                    }
                }
                if !is_multi_head {
                    single_root_deps = Some(node.deps.clone());
                }
            }
            if !any_root_has_deps && vv.values().any(|&c| c > 0) {
                return Err(LoroError::DecodeDataCorruptionError);
            }
            self.shallow_root_frontiers_deps = single_root_deps;
            self.shallow_since_frontiers = f;
            self.shallow_since_vv = ImVersionVector::from_vv(&vv);
        }
        Ok(())
    }

    /// This method is slow and should only be used for debugging and testing.
    ///
    /// It will check the following properties:
    ///
    /// 1. Counter is continuous
    /// 2. A node always depends of the last ids of other nodes
    /// 3. Lamport is correctly calculated
    /// 4. VV for each node is correctly calculated
    /// 5. Frontiers are correctly calculated
    #[instrument(skip(self))]
    pub fn check_dag_correctness(&self) {
        {
            // parse all nodes
            let unparsed_vv = self.unparsed_vv.lock().clone();
            for (peer, cnt) in unparsed_vv.iter() {
                if *cnt == 0 {
                    continue;
                }

                let mut end_cnt = *cnt;
                let init_counter = self.shallow_since_vv.get(peer).copied().unwrap_or(0);
                while end_cnt > init_counter {
                    let cnt = end_cnt - 1;
                    self.ensure_lazy_load_node(ID::new(*peer, cnt)).unwrap();
                    end_cnt = self.unparsed_vv.lock().get(peer).copied().unwrap_or(0);
                }
            }

            self.unparsed_vv.lock().clear();
        }
        {
            // check property 1: Counter is continuous
            let map = self.map.lock();
            let mut last_end_id = ID::new(0, 0);
            for (&id, node) in map.iter() {
                let init_counter = self.shallow_since_vv.get(&id.peer).copied().unwrap_or(0);
                if id.peer == last_end_id.peer {
                    assert!(id.counter == last_end_id.counter);
                } else {
                    assert_eq!(id.counter, init_counter);
                }

                last_end_id = id.inc(node.len as Counter);
            }
        }
        {
            // check property 2: A node always depends of the last ids of other nodes
            let map = self.map.lock();
            check_always_dep_on_last_id(&map);
        }
        {
            // check property 3: Lamport is correctly calculated
            let map = self.map.lock();
            'outer: for node in map.values() {
                let mut this_lamport = 0;
                for dep in node.deps.iter() {
                    if self.shallow_since_vv.includes_id(dep) {
                        continue 'outer;
                    }

                    let (_, dep_node) = map.range(..=dep).next_back().unwrap();
                    this_lamport = this_lamport.max(dep_node.lamport_end());
                }

                assert_eq!(this_lamport, node.lamport);
            }
        }
        {
            // check property 4: VV for each node is correctly calculated
            let map = self.map.lock().clone();
            'outer: for node in map.values() {
                let actual_vv = self.ensure_vv_for(node);
                let mut expected_vv = ImVersionVector::default();
                for dep in node.deps.iter() {
                    if self.shallow_since_vv.includes_id(dep) {
                        continue 'outer;
                    }

                    let (_, dep_node) = map.range(..=dep).next_back().unwrap();
                    self.ensure_vv_for(dep_node);
                    expected_vv.extend_to_include_vv(dep_node.vv.get().unwrap().iter());
                    expected_vv.extend_to_include_last_id(dep);
                }

                assert_eq!(actual_vv, expected_vv);
            }
        }
        {
            // check property 5: Frontiers are correctly calculated
            let mut maybe_frontiers = FxHashSet::default();
            let map = self.map.lock();
            for node in map.values() {
                maybe_frontiers.insert(node.id_last());
            }

            for node in map.values() {
                for dep in node.deps.iter() {
                    maybe_frontiers.remove(&dep);
                }
            }

            let frontiers = self.frontiers.iter().collect::<FxHashSet<_>>();
            assert_eq!(maybe_frontiers, frontiers);
        }
    }

    pub(crate) fn can_export_shallow_snapshot_on(&self, deps: &Frontiers) -> bool {
        for id in deps.iter() {
            if !self.vv.includes_id(id) {
                return false;
            }
        }

        if self.is_before_shallow_root(deps) {
            return false;
        }

        true
    }

    pub(crate) fn is_before_shallow_root(&self, deps: &Frontiers) -> bool {
        // trace!("Is on shallow history? deps={:?}", deps);
        // trace!("self.shallow_since_vv {:?}", &self.shallow_since_vv);
        // trace!("self.shallow_frontiers {:?}", &self.shallow_since_frontiers);

        if self.shallow_since_vv.is_empty() {
            return false;
        }

        if deps.is_empty() {
            return true;
        }

        if deps.iter().any(|x| self.shallow_since_vv.includes_id(x)) {
            return true;
        }

        if deps
            .iter()
            .any(|x| self.shallow_since_frontiers.contains(&x))
        {
            return deps != &self.shallow_since_frontiers;
        }

        false
    }

    /// Panics when a dependency block cannot be parsed. Production callers use
    /// [`Self::try_import_deps_before_shallow_root`].
    #[cfg(test)]
    pub(crate) fn import_deps_before_shallow_root(&self, deps: &Frontiers) -> bool {
        self.try_import_deps_before_shallow_root(deps).unwrap()
    }

    pub(crate) fn try_import_deps_before_shallow_root(&self, deps: &Frontiers) -> LoroResult<bool> {
        if self.shallow_since_vv.is_empty() {
            return Ok(false);
        }

        if deps.is_empty() {
            return Ok(true);
        }

        // Check ids before resolving the frontier: the root's own deps resolve
        // to the shallow VV even though their DAG nodes have been trimmed.
        if Self::deps_reach_trimmed_history(&self.shallow_since_vv, deps) {
            return Ok(true);
        }

        // A non-empty strict subset of the shallow root heads cannot cover the
        // remaining heads (and for multi-head trimmed roots its partial VV is
        // unavailable from `try_frontiers_to_vv`). Mixed frontiers that also
        // include a post-root op (e.g. `{R, T}` or `{A, T}`) or an unknown
        // future dep fall through to causal coverage below.
        if deps.len() < self.shallow_since_frontiers.len()
            && deps
                .iter()
                .all(|id| self.shallow_since_frontiers.contains(&id))
        {
            return Ok(true);
        }

        let mut required_vv = VersionVector::from_im_vv(&self.shallow_since_vv);
        for id in self.shallow_since_frontiers.iter() {
            required_vv.extend_to_include_last_id(id);
        }
        Ok(self
            .try_frontiers_to_vv(deps)?
            .is_some_and(|vv| !vv.includes_vv(&required_vv)))
    }

    pub(crate) fn deps_reach_trimmed_history(
        shallow_vv: &ImVersionVector,
        deps: &Frontiers,
    ) -> bool {
        deps.iter().any(|id| shallow_vv.includes_id(id))
    }

    /// Travel the ancestors of the given id, and call the callback for each node
    ///
    /// It will travel the ancestors in the reverse order (from the greatest lamport to the smallest).
    /// The callback returns `Continue(false)` to skip a node's own ancestors; they are still
    /// visited if another path reaches them.
    #[cfg(test)]
    pub(crate) fn try_travel_ancestors(
        &self,
        id: ID,
        f: &mut dyn FnMut(&AppDagNode) -> ControlFlow<(), bool>,
    ) -> LoroResult<()> {
        use std::collections::BinaryHeap;
        struct PendingNode(AppDagNode);
        impl PartialEq for PendingNode {
            fn eq(&self, other: &Self) -> bool {
                self.0.lamport_last() == other.0.lamport_last() && self.0.peer == other.0.peer
            }
        }
        impl Eq for PendingNode {}
        impl PartialOrd for PendingNode {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for PendingNode {
            fn cmp(&self, other: &Self) -> Ordering {
                self.0
                    .lamport_last()
                    .cmp(&other.0.lamport_last())
                    .then_with(|| self.0.peer.cmp(&other.0.peer))
            }
        }

        let mut visited = FxHashSet::default();
        let mut pending: BinaryHeap<PendingNode> = BinaryHeap::new();
        pending.push(PendingNode(
            self.try_get(id)?.ok_or(LoroError::FrontiersNotFound(id))?,
        ));
        while let Some(PendingNode(node)) = pending.pop() {
            match f(&node) {
                ControlFlow::Break(()) => break,
                ControlFlow::Continue(false) => continue,
                ControlFlow::Continue(true) => {}
            }

            for dep in node.deps.iter() {
                let Some(dep_node) = self.try_get(dep)? else {
                    continue;
                };
                if visited.contains(&dep_node.id_start()) {
                    continue;
                }

                visited.insert(dep_node.id_start());
                pending.push(PendingNode(dep_node));
            }
        }
        Ok(())
    }

    pub(crate) fn update_version_on_new_local_op(
        &mut self,
        deps: &Frontiers,
        start_id: ID,
        start_lamport: Lamport,
        len: usize,
    ) {
        if self.pending_txn_node.is_none() {
            self.pre_txn_head_summary = Some((
                self.head_next_lamport.load(AtomicOrdering::Relaxed),
                self.head_max_timestamp.load(AtomicOrdering::Relaxed),
                self.frontiers.len(),
            ));
            self.invalidate_head_summary();
        }
        let last_id = start_id.inc(len as Counter - 1);
        // PERF: we can cache this last_id - this is a hot path
        self.vv.set_last(last_id);
        self.frontiers.update_frontiers_on_new_change(last_id, deps);
        match &mut self.pending_txn_node {
            Some(node) => {
                assert!(
                    node.peer == start_id.peer
                        && node.cnt + node.len as Counter == start_id.counter
                        && deps.len() == 1
                        && deps.as_single().unwrap().peer == start_id.peer
                );
                let inner = Arc::make_mut(&mut node.inner);
                inner.len += len;
            }
            None => {
                let node = AppDagNode {
                    inner: Arc::new(AppDagNodeInner {
                        peer: start_id.peer,
                        cnt: start_id.counter,
                        lamport: start_lamport,
                        deps: deps.clone(),
                        vv: OnceCell::new(),
                        has_succ: false,
                        len,
                    }),
                };
                self.pending_txn_node = Some(node);
            }
        }
    }

    /// Undo [`Self::update_version_on_new_local_op`] for every op of a
    /// transaction that is discarded instead of committed: `frontiers` and
    /// `start_counter` are the DAG's frontiers and `peer`'s end before its
    /// first op.
    pub(crate) fn discard_pending_txn(
        &mut self,
        frontiers: Frontiers,
        peer: PeerID,
        start_counter: Counter,
    ) {
        self.pending_txn_node = None;
        self.frontiers = frontiers;
        // An end of 0 removes the peer.
        self.vv.set_last(ID::new(peer, start_counter - 1));
        if let Some((lp, ts, _)) = self.pre_txn_head_summary.take() {
            self.head_next_lamport.store(lp, AtomicOrdering::Relaxed);
            self.head_max_timestamp.store(ts, AtomicOrdering::Relaxed);
        } else {
            self.invalidate_head_summary();
        }
    }

    #[inline]
    fn invalidate_head_summary(&self) {
        self.head_next_lamport
            .store(HEAD_LAMPORT_UNCACHED, AtomicOrdering::Relaxed);
        self.head_max_timestamp
            .store(HEAD_TIMESTAMP_UNCACHED, AtomicOrdering::Relaxed);
    }

    pub(crate) fn latest_vv_contains_peer(&self, peer: PeerID) -> bool {
        self.vv.contains_key(&peer) && *self.vv.get(&peer).unwrap() > 0
    }
}

fn check_always_dep_on_last_id(map: &OrderedMap<ID, AppDagNode>) {
    for node in map.values() {
        for dep in node.deps.iter() {
            let Some((&dep_id, dep_node)) = map.range(..=dep).next_back() else {
                // It's shallow
                continue;
            };
            assert_eq!(dep_node.id_start(), dep_id);
            if dep_node.contains_id(dep) {
                assert_eq!(dep_node.id_last(), dep);
            }
        }
    }
}

impl HasIndex for AppDagNode {
    type Int = Counter;
    fn get_start_index(&self) -> Self::Int {
        self.cnt
    }

    fn get_end_index(&self) -> Self::Int {
        self.cnt + self.len as Counter
    }
}

impl Sliceable for AppDagNode {
    fn slice(&self, from: usize, to: usize) -> Self {
        AppDagNodeInner {
            peer: self.peer,
            cnt: self.cnt + from as Counter,
            lamport: self.lamport + from as Lamport,
            deps: if from > 0 {
                Frontiers::from_id(self.id_start().inc(from as Counter - 1))
            } else {
                self.deps.clone()
            },
            vv: if let Some(vv) = self.vv.get() {
                let mut new = vv.clone();
                new.insert(self.peer, self.cnt + from as Counter);
                OnceCell::with_value(new)
            } else {
                OnceCell::new()
            },
            has_succ: if to == self.len { self.has_succ } else { true },
            len: to - from,
        }
        .into()
    }
}

impl HasId for AppDagNode {
    fn id_start(&self) -> ID {
        ID {
            peer: self.peer,
            counter: self.cnt,
        }
    }
}

impl HasCounter for AppDagNode {
    fn ctr_start(&self) -> Counter {
        self.cnt
    }
}

impl HasLength for AppDagNode {
    fn atom_len(&self) -> usize {
        self.len
    }

    fn content_len(&self) -> usize {
        self.len
    }
}

impl Mergable for AppDagNode {
    fn is_mergable(&self, other: &Self, _conf: &()) -> bool
    where
        Self: Sized,
    {
        !self.has_succ
            && self.peer == other.peer
            && self.cnt + self.len as Counter == other.cnt
            && other.deps.len() == 1
            && self.lamport + self.len as Lamport == other.lamport
            && other.deps.as_single().unwrap().peer == self.peer
    }

    fn merge(&mut self, other: &Self, _conf: &())
    where
        Self: Sized,
    {
        assert_eq!(
            other.deps.as_single().unwrap().counter,
            self.cnt + self.len as Counter - 1
        );
        let this = Arc::make_mut(&mut self.inner);
        this.len += other.len;
        this.has_succ = other.has_succ;
    }
}

impl HasLamport for AppDagNode {
    fn lamport(&self) -> Lamport {
        self.lamport
    }
}

impl DagNode for AppDagNode {
    fn deps(&self) -> &Frontiers {
        &self.deps
    }
}

impl Dag for AppDag {
    type Node = AppDagNode;

    fn frontier(&self) -> &Frontiers {
        &self.frontiers
    }

    fn get(&self, id: ID) -> Option<Self::Node> {
        self.try_get(id).unwrap()
    }

    fn try_get(&self, id: ID) -> LoroResult<Option<Self::Node>> {
        self.ensure_lazy_load_node(id)?;
        let binding = self.map.lock();
        if let Some(x) = binding.range(..=id).next_back() {
            if x.1.contains_id(id) {
                // PERF: do we need to optimize clone like this?
                // by adding another layer of Arc?
                return Ok(Some(x.1.clone()));
            }
        }

        if let Some(node) = &self.pending_txn_node {
            if node.peer == id.peer && node.cnt <= id.counter {
                assert!(node.cnt + node.len as Counter > id.counter);
                return Ok(Some(node.clone()));
            }
        }

        Ok(None)
    }

    fn vv(&self) -> &VersionVector {
        &self.vv
    }

    fn contains(&self, id: ID) -> bool {
        self.vv.includes_id(id)
    }

    fn is_pruned(&self, id: ID) -> bool {
        self.shallow_since_vv.includes_id(id)
    }

    fn is_before_shallow_root(&self, frontiers: &Frontiers) -> bool {
        AppDag::is_before_shallow_root(self, frontiers)
    }

    fn try_does_id_cover(&self, dep: ID, target: ID) -> LoroResult<Option<bool>> {
        AppDag::try_does_id_cover(self, dep, target)
    }
}

/// A vv already stored on parsed nodes, or why that read cannot answer.
#[cfg(debug_assertions)]
enum ResidentVv {
    Ready(VersionVector),
    /// The id is not parsed, or its vv has not been filled in yet.
    NotCached,
    /// The node map could not be locked.
    Unavailable,
}

impl AppDag {
    // PERF: this may be painfully slow
    /// get the version vector for a certain op.
    /// It's the version when the op is applied
    pub fn get_vv(&self, id: ID) -> Option<ImVersionVector> {
        self.get(id).map(|x| {
            let mut vv = self.ensure_vv_for(&x);
            vv.insert(id.peer, id.counter + 1);
            vv
        })
    }

    /// Give `node` a version vector the caller already knows, the vv of `node.deps`, so that
    /// resolving it does not walk to the root on a lazily loaded DAG.
    ///
    /// A dep with a cached vv is left to [`Self::try_ensure_vv_for`]: one step from there shares
    /// structure with that vv, while `from_vv` builds a whole new map.
    pub(crate) fn seed_vv_of_deps(
        &self,
        node: &AppDagNode,
        deps_vv: &VersionVector,
    ) -> LoroResult<()> {
        if node.vv.get().is_some() {
            return Ok(());
        }
        for dep in node.deps.iter() {
            if self.try_get(dep)?.is_some_and(|d| d.vv.get().is_some()) {
                return Ok(());
            }
        }
        let _ = node.vv.set(ImVersionVector::from_vv(deps_vv));
        Ok(())
    }

    pub(crate) fn ensure_vv_for(&self, target_node: &AppDagNode) -> ImVersionVector {
        self.try_ensure_vv_for(target_node).unwrap()
    }

    fn compute_vv_dfs(
        &self,
        mut stack: SmallVec<[AppDagNode; 4]>,
        max_steps: Option<usize>,
        mut load: impl FnMut(ID) -> LoroResult<Option<AppDagNode>>,
        mut memo: Option<&mut FxHashMap<ID, ImVersionVector>>,
    ) -> LoroResult<bool> {
        // Only nodes waiting for their children are ancestors. Queued siblings
        // may depend on each other, or share a dependency (#929).
        let mut active = FxHashSet::default();
        let mut steps = 0usize;
        while let Some(top_node) = stack.pop() {
            active.remove(&top_node.id_start());
            if let Some(limit) = max_steps {
                steps += 1;
                if steps > limit {
                    return Ok(false);
                }
            }
            if top_node.vv.get().is_some()
                || memo
                    .as_deref()
                    .is_some_and(|m| m.contains_key(&top_node.id_start()))
            {
                continue;
            }

            let mut ans_vv = ImVersionVector::default();
            if self.shallow_root_frontiers_deps.as_ref() == Some(&top_node.deps) {
                for (&p, &c) in self.shallow_since_vv.iter() {
                    ans_vv.insert(p, c);
                }
            } else {
                let mut all_deps_processed = true;
                let mut dep_vvs: SmallVec<[(ID, ImVersionVector); 4]> = SmallVec::new();
                let mut needs_shallow = false;
                for id in top_node.deps.iter() {
                    if self.shallow_since_vv.includes_id(id) {
                        needs_shallow = true;
                        continue;
                    }
                    let Some(node) = load(id)? else {
                        if memo.is_some() {
                            return Ok(false);
                        }
                        return Err(LoroError::DecodeDataCorruptionError);
                    };
                    let cached = node
                        .vv
                        .get()
                        .or_else(|| memo.as_deref().and_then(|m| m.get(&node.id_start())))
                        .cloned();
                    let Some(dep_vv) = cached else {
                        if all_deps_processed {
                            active.insert(top_node.id_start());
                            stack.push(top_node.clone());
                        }
                        if active.contains(&node.id_start()) {
                            return Err(LoroError::DecodeDataCorruptionError);
                        }
                        all_deps_processed = false;
                        stack.push(node);
                        continue;
                    };
                    if all_deps_processed {
                        dep_vvs.push((id, dep_vv));
                    }
                }

                if !all_deps_processed {
                    continue;
                }

                if needs_shallow {
                    ans_vv = self.shallow_since_vv.clone();
                }

                // Pick the largest dep_vv as the base to preserve HAMT structural sharing
                // and avoid O(P) insertions into a small map on multi-peer merges.
                if let Some((best_idx, _)) =
                    dep_vvs.iter().enumerate().max_by_key(|(_, (_, v))| v.len())
                {
                    let best_vv = &dep_vvs[best_idx].1;
                    if best_vv.len() > ans_vv.len() {
                        let prev = std::mem::replace(&mut ans_vv, best_vv.clone());
                        if !prev.is_empty() {
                            ans_vv.extend_to_include_vv(prev.iter());
                        }
                    } else if ans_vv.is_empty() {
                        ans_vv = best_vv.clone();
                    } else {
                        ans_vv.extend_to_include_vv(best_vv.iter());
                    }
                    for (i, (dep_id, dep_vv)) in dep_vvs.iter().enumerate() {
                        if i != best_idx {
                            ans_vv.extend_to_include_vv(dep_vv.iter());
                        }
                        // Include up to `dep_id` itself: in live AppDag `dep_id` is always
                        // `node.id_last()`, and in header walks it may point inside a change.
                        ans_vv.extend_to_include_last_id(*dep_id);
                    }
                }
            }

            if let Some(m) = memo.as_deref_mut() {
                m.insert(top_node.id_start(), ans_vv);
            } else {
                let _ = top_node.vv.set(ans_vv);
            }
        }
        Ok(true)
    }

    pub(crate) fn try_ensure_vv_for(
        &self,
        target_node: &AppDagNode,
    ) -> LoroResult<ImVersionVector> {
        if let Some(vv) = target_node.vv.get() {
            return Ok(vv.clone());
        }
        self.compute_vv_dfs(
            smallvec::smallvec![target_node.clone()],
            None,
            |id| self.try_get(id),
            None,
        )?;
        Ok(target_node.vv.get().unwrap().clone())
    }

    /// Compare the causal order of two versions.
    /// If None, two versions are concurrent to each other
    pub fn cmp_version(&self, a: ID, b: ID) -> Option<Ordering> {
        if a.peer == b.peer {
            return Some(a.counter.cmp(&b.counter));
        }

        let a = self.get_vv(a).unwrap();
        let b = self.get_vv(b).unwrap();
        a.partial_cmp(&b)
    }

    pub fn get_lamport(&self, id: &ID) -> Option<Lamport> {
        self.try_get_lamport(id).unwrap()
    }

    pub fn try_get_lamport(&self, id: &ID) -> LoroResult<Option<Lamport>> {
        Ok(self.try_get(*id)?.and_then(|node| {
            assert!(id.counter >= node.cnt);
            if node.cnt + node.len as Counter > id.counter {
                Some(node.lamport + (id.counter - node.cnt) as Lamport)
            } else {
                None
            }
        }))
    }

    pub fn get_change_lamport_from_deps(&self, deps: &Frontiers) -> Option<Lamport> {
        self.try_get_change_lamport_from_deps(deps).unwrap()
    }

    pub fn try_get_change_lamport_from_deps(
        &self,
        deps: &Frontiers,
    ) -> LoroResult<Option<Lamport>> {
        let mut lamport = 0;
        for id in deps.iter() {
            let Some(x) = self.try_get_lamport(&id)? else {
                return Ok(None);
            };
            lamport = lamport.max(x + 1);
        }

        Ok(Some(lamport))
    }

    /// Convert a frontiers to a version vector
    ///
    /// If the frontiers version is not found in the dag, return None
    pub fn frontiers_to_vv(&self, frontiers: &Frontiers) -> Option<VersionVector> {
        self.try_frontiers_to_vv(frontiers).unwrap()
    }

    pub fn try_frontiers_to_vv(&self, frontiers: &Frontiers) -> LoroResult<Option<VersionVector>> {
        if frontiers.is_empty() {
            return Ok(Some(VersionVector::default()));
        }
        if self.shallow_root_frontiers_deps.as_ref() == Some(frontiers) {
            let vv = VersionVector::from_im_vv(&self.shallow_since_vv);
            return Ok(Some(vv));
        }

        let mut vv: VersionVector = Default::default();
        for id in frontiers.iter() {
            let Some(x) = self.try_get(id)? else {
                return Ok(None);
            };
            let target_vv = self.try_ensure_vv_for(&x)?;
            vv.extend_to_include_vv(target_vv.iter());
            vv.extend_to_include_last_id(id);
        }

        // For a multi-head shallow root, `compute_vv_dfs` seeds each root head's
        // trimmed dependencies with the full `shallow_since_vv`, which is exact
        // only once all heads of `shallow_since_frontiers` are covered. A proper
        // subset of the root cannot reconstruct its exact causal past when
        // history was trimmed, so report it unavailable rather than fabricating
        // a VV.
        if self.shallow_since_frontiers.len() > 1
            && !self
                .shallow_since_frontiers
                .iter()
                .all(|h| vv.includes_id(h))
            && self.shallow_since_vv.iter().any(|(_, &c)| c > 0)
        {
            return Ok(None);
        }

        Ok(Some(vv))
    }

    pub(crate) fn is_trimmed_and_unresolved(&self, dep: ID) -> bool {
        self.shallow_since_vv.includes_id(dep)
            && self.shallow_root_frontiers_deps.as_ref() != Some(&Frontiers::from_id(dep))
    }

    pub(crate) fn expand_cover_node(
        &self,
        node: &AppDagNode,
        targets: &mut CoverTargets,
        push: &mut dyn FnMut(ID, Counter, Lamport, AppDagNode),
    ) -> LoroResult<()> {
        if let Some(vv) = node.vv.get() {
            targets.cover_where(|id| vv.includes_id(id));
            return Ok(());
        }
        if !self.shallow_since_vv.is_empty()
            && self.shallow_root_frontiers_deps.as_ref() == Some(&node.deps)
        {
            targets.cover_where(|id| self.shallow_since_vv.includes_id(id));
            return Ok(());
        }
        for dep in node.deps.iter() {
            targets.cover_span(dep.peer, 0, dep.counter);
            if targets.is_empty() {
                return Ok(());
            }
            if self.shallow_since_vv.includes_id(dep) {
                targets.cover_where(|id| self.shallow_since_vv.includes_id(id));
                if targets.is_empty() {
                    return Ok(());
                }
                continue;
            }
            let Some(dep_node) = self.try_get(dep)? else {
                continue;
            };
            if dep_node.lamport <= targets.min_lamport {
                continue;
            }
            push(dep_node.id_start(), dep.counter, dep_node.lamport, dep_node);
        }
        Ok(())
    }

    /// Whether `dep` (known to be in `self.vv`) causally covers `target` (also in `self.vv`).
    /// Returns `Ok(None)` when `dep` is trimmed below the shallow root and cannot be resolved.
    pub(crate) fn try_does_id_cover(&self, dep: ID, target: ID) -> LoroResult<Option<bool>> {
        if dep.peer == target.peer {
            return Ok(Some(dep.counter >= target.counter));
        }
        if self.shallow_root_frontiers_deps.as_ref() == Some(&Frontiers::from_id(dep)) {
            return Ok(Some(self.shallow_since_vv.includes_id(target)));
        }
        let Some(dep_node) = self.try_get(dep)? else {
            return Ok(None);
        };
        if let Some(vv) = dep_node.vv.get() {
            return Ok(Some(vv.includes_id(target)));
        }
        if self.unparsed_vv.lock().is_empty() {
            let vv = self.try_ensure_vv_for(&dep_node)?;
            return Ok(Some(vv.includes_id(target)));
        }
        // Cold snapshot DAG: avoid parsing history down to counter 0.
        if self.shallow_since_vv.includes_id(target) {
            return Ok(Some(true));
        }
        let Some(target_lamport) = self.try_get_lamport(&target)? else {
            return Ok(None);
        };
        if dep_node.lamport <= target_lamport {
            return Ok(Some(false));
        }
        let mut targets = CoverTargets::new();
        targets.insert(target, target_lamport);
        let mut walker = AncestorCoverWalker::new(targets);
        walker.push(dep_node.id_start(), dep.counter, dep_node.lamport, dep_node);
        walker.walk_down_to(target_lamport, |node, targets, push| {
            self.expand_cover_node(node, targets, push)
        })?;
        Ok(Some(walker.targets.is_empty()))
    }

    /// The vv of `frontiers`, without inserting DAG nodes or caching blocks.
    ///
    /// [`Self::try_frontiers_to_vv`] loads every ancestor into the parsed map. Debug checks
    /// that run on a cold import must not do that: the lazy-history tests count those nodes.
    /// Block headers already carry deps, so the same walk reads them without writing the
    /// store. A vv already cached on a resident node is reused.
    ///
    /// `None` means the check cannot be done. A header was truncated or corrupt, the id is
    /// not loaded, or a lock could not be taken. That is not an invariant failure; the
    /// caller's real read returns the error.
    #[cfg(debug_assertions)]
    pub(crate) fn debug_vv_of_frontiers(&self, frontiers: &Frontiers) -> Option<VersionVector> {
        if self.shallow_root_frontiers_deps.as_ref() == Some(frontiers) {
            return Some(VersionVector::from_im_vv(&self.shallow_since_vv));
        }
        if frontiers.is_empty() {
            return Some(VersionVector::default());
        }
        if frontiers == &self.frontiers {
            return Some(self.vv.clone());
        }
        match self.debug_vv_from_resident_nodes(frontiers) {
            ResidentVv::Ready(vv) => return Some(vv),
            ResidentVv::Unavailable => return None,
            ResidentVv::NotCached => {}
        }
        self.debug_vv_from_block_headers(frontiers)
    }

    /// Compose a vv from nodes already in the map. Does not load anything.
    #[cfg(debug_assertions)]
    fn debug_vv_from_resident_nodes(&self, frontiers: &Frontiers) -> ResidentVv {
        let Some(map) = self.map.try_lock() else {
            return ResidentVv::Unavailable;
        };
        let mut vv = VersionVector::default();
        for id in frontiers.iter() {
            let node = if let Some((_, node)) = map.range(..=id).next_back() {
                if node.contains_id(id) {
                    node.clone()
                } else {
                    return ResidentVv::NotCached;
                }
            } else if self
                .pending_txn_node
                .as_ref()
                .is_some_and(|node| node.contains_id(id))
            {
                self.pending_txn_node.clone().unwrap()
            } else {
                return ResidentVv::NotCached;
            };
            let Some(node_vv) = node.vv.get() else {
                return ResidentVv::NotCached;
            };
            vv.extend_to_include_vv(node_vv.iter());
            vv.extend_to_include_last_id(id);
        }
        ResidentVv::Ready(vv)
    }

    /// Walk deps recorded in change-block headers. Does not cache blocks or DAG nodes.
    ///
    /// `None` when a header cannot be read or an id is not in the store. The caller skips
    /// the check instead of panicking.
    #[cfg(debug_assertions)]
    fn debug_vv_from_block_headers(&self, frontiers: &Frontiers) -> Option<VersionVector> {
        let mut nodes: OrderedMap<ID, AppDagNode> = OrderedMap::new();
        let mut load = |id: ID| -> LoroResult<Option<AppDagNode>> {
            if let Some((_, node)) = nodes.range(..=id).next_back() {
                if node.contains_id(id) {
                    return Ok(Some(node.clone()));
                }
            }
            if let Some(pending) = &self.pending_txn_node {
                if pending.contains_id(id) {
                    nodes.insert(pending.id_start(), pending.clone());
                    return Ok(Some(pending.clone()));
                }
            }
            let DebugHeaderNodes::Found(found) = self.change_store.debug_read_dag_nodes(id) else {
                return Ok(None);
            };
            let mut hit = None;
            for node in found {
                if node.contains_id(id) {
                    hit = Some(node.clone());
                }
                nodes.insert(node.id_start(), node);
            }
            Ok(hit)
        };
        let mut initial: SmallVec<[AppDagNode; 4]> = SmallVec::new();
        for id in frontiers.iter() {
            initial.push(load(id).ok()??);
        }
        let mut memo: FxHashMap<ID, ImVersionVector> = FxHashMap::default();
        if !self
            .compute_vv_dfs(initial, Some(1_000_000), &mut load, Some(&mut memo))
            .ok()?
        {
            return None;
        }
        let mut vv = VersionVector::default();
        for id in frontiers.iter() {
            let node = load(id).ok()??;
            let node_vv = node.vv.get().or_else(|| memo.get(&node.id_start()))?;
            vv.extend_to_include_vv(node_vv.iter());
            vv.extend_to_include_last_id(id);
        }
        Some(vv)
    }

    pub fn im_vv_to_frontiers(&self, vv: &ImVersionVector) -> Frontiers {
        if vv.is_empty() {
            return Default::default();
        }
        let last_ids = self.last_ids_of_entries(vv.iter());
        if last_ids.is_empty() {
            return self.shallow_since_frontiers.clone();
        }
        shrink_frontiers(&last_ids, self).unwrap()
    }

    /// [`Self::try_vv_to_frontiers`] for a caller that cannot report an absent id:
    /// ids outside this history cannot be minimized, so the last id of every peer
    /// is returned as it is. Using such frontiers reports `FrontiersNotFound`.
    pub fn vv_to_frontiers(&self, vv: &VersionVector) -> Frontiers {
        match self.try_vv_to_frontiers(vv) {
            Ok(frontiers) => frontiers,
            Err(LoroError::FrontiersNotFound(_)) => self.last_ids_of_entries(vv.iter()),
            Err(err) => panic!("{err}"),
        }
    }

    pub fn try_vv_to_frontiers(&self, vv: &VersionVector) -> LoroResult<Frontiers> {
        // The current version already has a maintained frontier.
        if vv == &self.vv {
            return Ok(self.frontiers.clone());
        }
        if vv.is_empty() {
            return Ok(Default::default());
        }

        let last_ids = self.last_ids_of_entries(vv.iter());
        if last_ids.is_empty() {
            return Ok(self.shallow_since_frontiers.clone());
        }

        crate::version::try_shrink_frontiers(&last_ids, self)
    }

    fn last_ids_of_entries<'a>(
        &self,
        entries: impl Iterator<Item = (&'a PeerID, &'a Counter)>,
    ) -> Frontiers {
        entries
            .filter_map(|(&client_id, &cnt)| {
                if cnt <= 0 {
                    return None;
                }
                let id = ID::new(client_id, cnt - 1);
                (!self.shallow_since_vv.includes_id(id)).then_some(id)
            })
            .collect()
    }

    fn next_lamport_of_id(&self, id: ID) -> Lamport {
        {
            let map = self.map.lock();
            if let Some((_, x)) = map.range(..=id).next_back() {
                if x.contains_id(id) {
                    return (id.counter - x.cnt) as Lamport + x.lamport + 1;
                }
            }
        }
        if let Some(node) = &self.pending_txn_node {
            if node.peer == id.peer
                && node.cnt <= id.counter
                && id.counter < node.cnt + node.len as Counter
            {
                return (id.counter - node.cnt) as Lamport + node.lamport + 1;
            }
        }
        if let Some((lp, _)) = self.change_store.get_lamport_and_timestamp_at(id) {
            return lp + 1;
        }
        let Some(x) = self.get(id) else {
            unreachable!()
        };
        assert!(id.counter >= x.cnt);
        (id.counter - x.cnt) as Lamport + x.lamport + 1
    }

    pub(crate) fn frontiers_to_next_lamport(&self, frontiers: &Frontiers) -> Lamport {
        if frontiers.is_empty() {
            return 0;
        }

        let is_head = !self.has_pending_txn() && frontiers == &self.frontiers;
        if is_head {
            let cached = self.head_next_lamport.load(AtomicOrdering::Relaxed);
            if cached != HEAD_LAMPORT_UNCACHED {
                return cached as Lamport;
            }
        }

        let mut lamport = 0;
        for id in frontiers.iter() {
            lamport = lamport.max(self.next_lamport_of_id(id));
        }
        if is_head {
            self.head_next_lamport
                .store(lamport as u64, AtomicOrdering::Relaxed);
        }

        lamport
    }

    pub fn get_frontiers(&self) -> &Frontiers {
        &self.frontiers
    }

    /// - Ordering::Less means self is less than target or parallel
    /// - Ordering::Equal means versions equal
    /// - Ordering::Greater means self's version is greater than target
    pub fn cmp_with_frontiers(&self, other: &Frontiers) -> Ordering {
        if &self.frontiers == other {
            Ordering::Equal
        } else if other.iter().all(|id| self.vv.includes_id(id)) {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    }

    // PERF
    /// Compare two [Frontiers] causally.
    ///
    /// If one of the [Frontiers] are not included, it will return [FrontiersNotIncluded].
    pub fn cmp_frontiers(
        &self,
        a: &Frontiers,
        b: &Frontiers,
    ) -> Result<Option<Ordering>, FrontiersNotIncluded> {
        let a = self
            .try_frontiers_to_vv(a)
            .map_err(FrontiersNotIncluded::unreadable)?
            .ok_or(FrontiersNotIncluded)?;
        let b = self
            .try_frontiers_to_vv(b)
            .map_err(FrontiersNotIncluded::unreadable)?
            .ok_or(FrontiersNotIncluded)?;
        Ok(a.partial_cmp(&b))
    }
}

/// Frontiers were not found, or comparing them had to read history that cannot
/// be parsed.
///
/// Construct an absent-frontiers error with the [`FrontiersNotIncluded`]
/// constant. That construction still compiles, but an exhaustive `match` of
/// `Err(FrontiersNotIncluded)` does not (`E0004`): the struct has a private
/// field, so a `history_error: Some(_)` pattern cannot be written from another
/// crate (`E0451`). Downstream code must use `Err(_)`. An unreadable-history
/// error is not equal to the [`FrontiersNotIncluded`] constant.
#[derive(Debug, PartialEq, Eq)]
pub struct FrontiersNotIncluded {
    history_error: Option<Box<str>>,
}

/// Absent frontiers. Not equal to an error produced from unreadable history.
///
/// See [`FrontiersNotIncluded`] for why an exhaustive match of this value does
/// not compile.
#[allow(non_upper_case_globals)]
pub const FrontiersNotIncluded: FrontiersNotIncluded = FrontiersNotIncluded {
    history_error: None,
};

impl FrontiersNotIncluded {
    pub(crate) fn unreadable(error: LoroError) -> Self {
        Self {
            history_error: Some(error.to_string().into_boxed_str()),
        }
    }
}

impl Display for FrontiersNotIncluded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.history_error
                .as_deref()
                .unwrap_or("The given Frontiers are not included by the doc"),
        )
    }
}

#[cfg(test)]
mod ensure_vv_for_tests {
    use super::*;
    use crate::arena::SharedArena;
    use std::sync::atomic::AtomicI64;

    fn make_dag_node(peer: PeerID, cnt: Counter, len: usize, deps: Frontiers) -> AppDagNode {
        AppDagNodeInner {
            vv: OnceCell::new(),
            peer,
            cnt,
            lamport: cnt as Lamport,
            deps,
            has_succ: false,
            len,
        }
        .into()
    }

    fn make_shallow_dag_for_import_deps() -> AppDag {
        let change_store = ChangeStore::new_mem(&SharedArena::new(), Arc::new(AtomicI64::new(0)));
        let mut dag = AppDag::new(change_store);
        let root_deps = Frontiers::from_id(ID::new(1, 1));
        let boundary = make_dag_node(1, 2, 1, root_deps.clone());

        {
            let mut map = dag.map.lock();
            map.insert(boundary.id_start(), boundary);
        }

        dag.shallow_since_vv.insert(1, 2);
        dag.shallow_since_frontiers = Frontiers::from_id(ID::new(1, 2));
        dag.shallow_root_frontiers_deps = Some(root_deps);
        dag
    }

    #[test]
    #[should_panic(expected = "unparsed vv don't match with change store")]
    fn a_missing_node_without_a_parse_failure_remains_an_internal_invariant() {
        let store = ChangeStore::new_mem(&SharedArena::new(), Arc::new(AtomicI64::new(0)));
        let dag = AppDag::new(store);
        dag.unparsed_vv.lock().insert(1, 1);
        let _ = dag.try_get(ID::new(1, 0));
    }

    #[test]
    fn ensure_vv_rejects_cycles_without_caching_a_partial_result() {
        for peer in [1, 2] {
            let store = ChangeStore::new_mem(&SharedArena::new(), Arc::new(AtomicI64::new(0)));
            let dag = AppDag::new(store);
            let a = make_dag_node(1, 0, 1, Frontiers::from_id(ID::new(peer, 0)));
            let b = make_dag_node(2, 0, 1, Frontiers::from_id(a.id_start()));
            dag.map.lock().insert(a.id_start(), a.clone());
            dag.map.lock().insert(b.id_start(), b.clone());
            assert!(matches!(
                dag.try_ensure_vv_for(&a),
                Err(LoroError::DecodeDataCorruptionError)
            ));
            assert!(a.vv.get().is_none() && b.vv.get().is_none());
        }
    }

    /// Regression for loro-dev/loro#929: when computing the vv for a node
    /// whose DAG fan-in contains a shared ancestor reached through multiple
    /// paths, the iterative DFS used to push the shared ancestor onto the
    /// stack twice. The second visit would then call `OnceCell::set(..)
    /// .unwrap()` on an already-initialized cell and panic with
    /// "called `Result::unwrap()` on an `Err` value: ImVersionVector(..)".
    ///
    /// Topology:
    ///    x (peer 1, counter 0)
    ///    |
    ///    y (peer 2, counter 0, deps = [x])
    ///    |
    ///    z (peer 3, counter 0, deps = [x, y])
    ///
    /// When we call `ensure_vv_for(z)`, z pushes x and y. Processing y then
    /// re-pushes x (still uninitialized), so the stack ends up with two
    /// copies of x; the second pop must be a no-op after the fix.
    #[test]
    fn diamond_dep_ensure_vv_for_does_not_double_set() {
        let change_store = ChangeStore::new_mem(&SharedArena::new(), Arc::new(AtomicI64::new(0)));
        let dag = AppDag::new(change_store);

        let x = make_dag_node(1, 0, 1, Frontiers::default());
        let y = make_dag_node(2, 0, 1, Frontiers::from_id(ID::new(1, 0)));
        let mut z_deps = Frontiers::default();
        z_deps.push(ID::new(1, 0));
        z_deps.push(ID::new(2, 0));
        let z = make_dag_node(3, 0, 1, z_deps);

        {
            let mut map = dag.map.lock();
            map.insert(x.id_start(), x);
            map.insert(y.id_start(), y);
            map.insert(z.id_start(), z.clone());
        }

        // Historically this panicked at the inner `vv.set(...).unwrap()`.
        // `ensure_vv_for` returns the vv *at* the node: it covers every
        // peer in the causal past, but not the node's own peer counter.
        let vv = dag.ensure_vv_for(&z);
        assert_eq!(vv.get(&1).copied(), Some(1));
        assert_eq!(vv.get(&2).copied(), Some(1));
        assert!(vv.get(&3).is_none());
    }

    #[test]
    fn import_deps_before_shallow_root_rejects_trimmed_history_dep() {
        let dag = make_shallow_dag_for_import_deps();
        let deps = Frontiers::from_id(ID::new(1, 0));

        assert!(dag.frontiers_to_vv(&deps).is_none());
        assert!(dag.import_deps_before_shallow_root(&deps));
    }

    /// Deps exactly equal to the root's own deps describe a change concurrent
    /// with the root frontier op. The boundary shortcut in `frontiers_to_vv`
    /// resolves them to the shallow vv, but the dep ids are trimmed from the
    /// dag, so the change could never get a lamport — reject it.
    #[test]
    fn import_deps_before_shallow_root_rejects_deps_equal_to_root_deps() {
        let dag = make_shallow_dag_for_import_deps();
        let deps = Frontiers::from_id(ID::new(1, 1));

        // The boundary shortcut resolves these deps to the shallow vv...
        assert!(dag.frontiers_to_vv(&deps).is_some());
        // ...but the import check must still reject them.
        assert!(dag.import_deps_before_shallow_root(&deps));
    }

    #[test]
    fn import_deps_before_shallow_root_rejects_boundary_with_trimmed_peer() {
        let mut dag = make_shallow_dag_for_import_deps();
        // Use a distinct peer because a frontier stores at most one id per peer.
        dag.shallow_since_vv.insert(2, 1);
        let mut deps = Frontiers::from(ID::new(1, 2));
        deps.push(ID::new(2, 0));
        assert!(dag.import_deps_before_shallow_root(&deps));
    }

    #[test]
    fn import_deps_before_shallow_root_allows_boundary_with_missing_peer() {
        let dag = make_shallow_dag_for_import_deps();
        let mut deps = Frontiers::default();
        deps.push(ID::new(1, 2));
        deps.push(ID::new(2, 0));

        assert!(dag.frontiers_to_vv(&deps).is_none());
        assert!(!dag.import_deps_before_shallow_root(&deps));
    }

    #[test]
    fn import_deps_before_shallow_root_allows_missing_non_trimmed_dep() {
        let dag = make_shallow_dag_for_import_deps();
        let deps = Frontiers::from_id(ID::new(2, 0));

        assert!(dag.frontiers_to_vv(&deps).is_none());
        assert!(!dag.import_deps_before_shallow_root(&deps));
    }
}
