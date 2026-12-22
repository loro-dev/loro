mod change_store;
mod known_history;
pub(crate) use known_history::ImportedValues;
pub(crate) mod loro_dag;
mod pending_changes;

use crate::sync::{AtomicUsize, Mutex};
use bytes::Bytes;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;
use tracing::trace_span;

pub(crate) use self::pending_changes::PendingChanges;
use self::pending_changes::PendingChangesRollback;
use super::arena::{SharedArena, SharedArenaRollback};
use crate::change::{get_sys_timestamp, Change, Lamport, Timestamp};
use crate::configure::Configure;
use crate::container::idx::ContainerIdx;
use crate::container::list::list_op;
use crate::container::tree::tree_op::TreeOp;
use crate::dag::{Dag, DagUtils, MeetAsBase};
use crate::diff_calc::DiffMode;
use crate::encoding::decode_oplog;
use crate::encoding::{ImportStatus, ParsedHeaderAndBody};
use crate::history_cache::ContainerHistoryCache;
use crate::id::{Counter, PeerID, ID};
use crate::kv_store::SharedBlockCache;
use crate::op::{FutureInnerContent, InnerContent, ListSlice, RawOpContent, RemoteOp, RichOp};
use crate::span::{HasCounterSpan, HasLamportSpan};
use crate::state::{DocState, State, TreeParentId};
use crate::version::{Frontiers, ImVersionVector, VersionVector};
use crate::LoroError;
use change_store::{BlockOpRef, ChangeStoreRollback};
use loro_common::{ContainerType, HasIdSpan, IdLp, IdSpan, TreeID};
use loro_common::{FxHashMap, FxHashSet};
use rle::{HasLength, RleVec, Sliceable};

pub use self::loro_dag::{AppDag, AppDagNode, FrontiersNotIncluded};
pub(crate) use change_store::{encode_change_block, encode_single_op_update};
pub use change_store::{BlockChangeRef, ChangeStore};

const MAP_WINDOW: u64 = 4 * 1024 * 1024;

pub(crate) const MIN_PAGED_IMPORT_PACK_WINDOW: usize = 512 * 1024;

enum LocalPackAction {
    None,
    PackParsed,
    PackAndSeal(Option<crate::kv_store::SnapshotWriter>),
}

/// Runtime policy controlling automatic history packing, cold streaming, and
/// paged snapshot offloading.
///
/// Local auto-packing defaults to enabled on `wasm32` (or whenever a paged
/// snapshot / `history_writer` is attached) so native callers keep predictable
/// edit grouping and memory-budget accounting without any compile-time feature
/// flags.
struct HistoryPackPolicy {
    auto_pack_local: bool,
    /// Cumulative bytes of large (>= 4 KiB) local map payloads so small spans
    /// also stream cold history after large values have been flushed.
    large_map_bytes: u64,
    history_writer: Option<crate::kv_store::SnapshotWriter>,
    /// Set only for snapshots that can also store newly encoded blocks.
    paged_import_bytes: Option<usize>,
}

#[allow(clippy::derivable_impls)]
impl Default for HistoryPackPolicy {
    fn default() -> Self {
        Self {
            auto_pack_local: cfg!(target_arch = "wasm32"),
            large_map_bytes: 0,
            history_writer: None,
            paged_import_bytes: None,
        }
    }
}

impl HistoryPackPolicy {
    fn set_history_writer(&mut self, writer: crate::kv_store::SnapshotWriter) {
        self.history_writer = Some(writer);
        self.auto_pack_local = true;
    }

    fn enable_paged_imports(&mut self) {
        self.paged_import_bytes = Some(0);
        self.auto_pack_local = true;
    }

    fn reset_for_empty_doc(&mut self) {
        self.large_map_bytes = 0;
        self.paged_import_bytes = None;
        self.auto_pack_local = cfg!(target_arch = "wasm32") || self.history_writer.is_some();
    }

    #[inline]
    fn should_stream_cold(&self) -> bool {
        self.paged_import_bytes.is_some() || self.large_map_bytes >= MAP_WINDOW
    }

    /// Record a local change and decide what compaction/sealing step (if any)
    /// to run after inserting it into the DAG.
    fn plan_local_pack(&mut self, change: &Change) -> LocalPackAction {
        const PARSED_WINDOW: i32 = 64 * 1024;
        const KV_WINDOW: i32 = 1024 * 1024;
        let start = change.id.counter;
        let end = change.ctr_end();
        let bytes = change.large_map_bytes() as u64;
        let before = self.large_map_bytes;
        self.large_map_bytes = before.saturating_add(bytes);
        if !self.auto_pack_local {
            return LocalPackAction::None;
        }
        let large_values = before / MAP_WINDOW != self.large_map_bytes / MAP_WINDOW;
        // A single transaction larger than the entire preceding map payload
        // still shares its values with the current state. Do not allocate an
        // extra encoding of it just because its size crossed the threshold.
        // Repeated overwrites must still pack old history.
        let defer = bytes > MAP_WINDOW && bytes > before;
        if defer {
            return LocalPackAction::None;
        }
        if large_values || start / KV_WINDOW != end / KV_WINDOW {
            let writer = self
                .history_writer
                .filter(|_| self.large_map_bytes >= MAP_WINDOW);
            LocalPackAction::PackAndSeal(writer)
        } else if start / PARSED_WINDOW != end / PARSED_WINDOW {
            LocalPackAction::PackParsed
        } else {
            LocalPackAction::None
        }
    }

    /// Accumulate accepted imported bytes on a paged document and return
    /// whether the packing window was crossed (resetting the accumulator).
    fn record_imported_bytes(&mut self, added: usize, can_pack: bool) -> bool {
        let Some(bytes) = self.paged_import_bytes.as_mut() else {
            return false;
        };
        *bytes = bytes.saturating_add(added);
        // Amortize a paged merge across a longer burst when there is room.
        // Use live allocations: WASM linear memory never shrinks after a spike.
        let live = crate::memory::tracked_allocated_heap_bytes();
        let window = if live > 0 && live < 16 * 1024 * 1024 {
            2 * 1024 * 1024
        } else {
            MIN_PAGED_IMPORT_PACK_WINDOW
        };
        if *bytes < window || !can_pack {
            return false;
        }
        self.paged_import_bytes = Some(0);
        true
    }
}

/// [OpLog] store all the ops i.e. the history.
/// It allows multiple [AppState] to attach to it.
/// So you can derive different versions of the state from the [OpLog].
/// It allows us to build a version control system.
///
/// The causal graph should always be a DAG and complete, so two versions always have a replay base (at worst the empty version).
/// If deps are missing, we can't import the change. It will be put into the `pending_changes`.
pub struct OpLog {
    pub(crate) dag: AppDag,
    pub(crate) arena: SharedArena,
    visible_op_count: Arc<AtomicUsize>,
    change_store: ChangeStore,
    history_cache: Mutex<ContainerHistoryCache>,
    pack_policy: HistoryPackPolicy,
    /// Pending changes that haven't been applied to the dag.
    /// A change can be imported only when all its deps are already imported.
    /// Key is the ID of the missing dep
    pub(crate) pending_changes: PendingChanges,
    /// Whether we are importing a batch of changes.
    /// If so the Dag's frontiers won't be updated until the batch is finished.
    pub(crate) batch_importing: bool,
    pub(crate) configure: Configure,
    /// The uncommitted change, it's a placeholder for the change
    /// that is being edited in pre-commit callback.
    pub(crate) uncommitted_change: Option<Change>,
    pub(crate) import_rollback: Option<ImportRollback>,
    pub(crate) max_pending_bytes: Option<usize>,
}

pub(crate) struct ImportRollback {
    arena: SharedArenaRollback,
    change_store: ChangeStoreRollback,
    pending: PendingChangesRollback,
    /// Movable-list `Move`/`Set` element references inserted in this scope and not
    /// validated yet (`OpLog::validate_movable_list_elem_refs_in_import_scope`).
    movable_list_refs: Vec<MovableListElemRef>,
    /// Text `StyleEnd` ops inserted in this scope whose `StyleStart` is not the
    /// previous op of the same change, not validated yet
    /// (`OpLog::validate_style_end_anchors_in_import_scope`).
    style_end_refs: Vec<StyleEndRef>,
    /// Every tree op of the remote changes inserted in this scope, in insertion
    /// (causal) order, not validated yet
    /// (`OpLog::validate_tree_parent_refs_in_import_scope`).
    tree_parent_refs: Vec<TreeParentRef>,
    /// The op log's version when this scope began.
    start_vv: Arc<VersionVector>,
}

struct TreeParentRef {
    container: ContainerIdx,
    op_id: ID,
    /// The node the op needs in its causal history: the parent a `Create`/`Move`
    /// names, or the target of a `Delete`. Only read when `check_exists` is set.
    parent: TreeID,
    /// The op's target.
    target: TreeID,
    /// The first counter of the op's change.
    change_start: Counter,
    /// Where the op places `target` (`Deleted` for a delete).
    new_parent: TreeParentId,
    is_delete: bool,
    /// A `TreeOp::Create` whose target equals `TreeID::from_id(op_id)`.
    is_fresh_create: bool,
    /// False when the op names no node, or an earlier op of the same change
    /// created or moved `parent`.
    check_exists: bool,
}

/// The op that has a tree node's id, and the tree it is in.
#[derive(Clone, Copy)]
struct ResolvedTreeParent {
    id: ID,
    container: ContainerIdx,
}

/// The live tree state at the version before an import, plus the imported tree ops
/// replayed on top of it, per tree, as long as they form one causal chain after that
/// version (`OpLog::validate_tree_edge`).
struct LiveTreeOverlay<'a> {
    state: &'a mut DocState,
    /// The version `state` is at.
    vv: &'a VersionVector,
    /// `None` once a tree's imported ops stop extending the live state in one chain.
    trees: FxHashMap<ContainerIdx, Option<TreeOverlay>>,
}

#[derive(Default)]
struct TreeOverlay {
    /// Parents set by the imported ops replayed so far.
    parents: FxHashMap<TreeID, TreeParentId>,
    /// The end counter of the last replayed op of each peer.
    replayed: FxHashMap<PeerID, Counter>,
    /// The last replayed op and the counter range of its DAG node. A later op in that
    /// node only depends on the ops before it in the node, so it is still in the chain
    /// without comparing versions.
    run: Option<OverlayRun>,
}

struct OverlayRun {
    peer: PeerID,
    last: Counter,
    node_end: Counter,
}

impl LiveTreeOverlay<'_> {
    fn is_open(&self, container: ContainerIdx) -> bool {
        !matches!(self.trees.get(&container), Some(None))
    }

    /// Whether `node` is absent from the live tree, i.e. no op at or before the
    /// version the import scope started at created or moved it. A tree the state does
    /// not hold counts as absent only when that version is empty.
    fn lacks_node(&mut self, container: ContainerIdx, node: &TreeID) -> bool {
        match self.state.store.get_container(container) {
            Some(State::TreeState(tree)) => tree.parent(node).is_none(),
            None => self.vv.is_empty(),
            Some(_) => false,
        }
    }

    /// Whether `edge` closes a cycle as of `r`, then replays `r`. `None`, and the tree
    /// falls back to the history cache from now on, when the live state plus the
    /// replayed ops is not exactly the version `before` the op.
    fn check_and_apply(
        &mut self,
        r: &TreeParentRef,
        edge: Option<TreeID>,
        before: &VersionVector,
        node: &AppDagNode,
    ) -> Option<bool> {
        let entry = self.trees.entry(r.container).or_insert_with(|| {
            matches!(
                self.state.store.get_container(r.container),
                Some(State::TreeState(_))
            )
            .then(TreeOverlay::default)
        });
        let in_chain = entry.as_ref().is_some_and(|tree| {
            before.includes_vv(self.vv)
                && tree
                    .replayed
                    .iter()
                    .all(|(peer, end)| before.get(peer).copied().unwrap_or(0) >= *end)
        });
        // Ops of this tree outside `before` that are not replayed here would be in
        // neither, but every imported tree op is replayed in causal order, and the
        // live state holds exactly the ops of `vv`.
        if !in_chain {
            *entry = None;
            return None;
        }
        let tree = entry.as_mut().expect("checked in_chain");
        tree.run = Some(OverlayRun {
            peer: r.op_id.peer,
            last: r.op_id.counter,
            node_end: node.cnt + node.len as Counter,
        });
        Some(walk_and_apply(self.state, tree, r, edge))
    }

    /// [`Self::check_and_apply`] for the first op of a tree whose DAG node starts
    /// right at the live version: its deps are the live frontiers and its author's
    /// earlier ops are all in the live version, so the op's version is the live
    /// version plus its own node's earlier ops, without building that version.
    /// `None` when that is not shown.
    fn extend_live(
        &mut self,
        r: &TreeParentRef,
        edge: Option<TreeID>,
        node: &AppDagNode,
    ) -> Option<bool> {
        if node.deps != self.state.frontiers
            || self.vv.get(&r.op_id.peer).copied().unwrap_or(0) != node.cnt
        {
            return None;
        }
        let entry = self.trees.entry(r.container).or_insert_with(|| {
            matches!(
                self.state.store.get_container(r.container),
                Some(State::TreeState(_))
            )
            .then(TreeOverlay::default)
        });
        let tree = entry.as_mut()?;
        if !tree.replayed.is_empty() {
            return None;
        }
        tree.run = Some(OverlayRun {
            peer: r.op_id.peer,
            last: r.op_id.counter,
            node_end: node.cnt + node.len as Counter,
        });
        Some(walk_and_apply(self.state, tree, r, edge))
    }

    /// [`Self::check_and_apply`] for an op that follows the tree's last replayed op
    /// in the same DAG node, without its version. `None` when it does not.
    fn continue_run(&mut self, r: &TreeParentRef, edge: Option<TreeID>) -> Option<bool> {
        let tree = self.trees.get_mut(&r.container)?.as_mut()?;
        let run = tree.run.as_mut()?;
        if run.peer != r.op_id.peer
            || r.op_id.counter <= run.last
            || r.op_id.counter >= run.node_end
        {
            return None;
        }
        run.last = r.op_id.counter;
        Some(walk_and_apply(self.state, tree, r, edge))
    }
}

fn tree_cycle_err(op_id: ID) -> LoroError {
    LoroError::DecodeError(
        format!("Tree op {op_id} would create a parent cycle in its causal history")
            .into_boxed_str(),
    )
}

/// Walks up from `parent` through the parents that earlier ops of the current change
/// set. `Some(true)` when it meets `target`, `Some(false)` when it ends at the root or
/// the deleted root, `None` when it reaches a node the change did not place.
fn walk_parents_set_in_change(
    in_change: &FxHashMap<(ContainerIdx, TreeID), TreeParentId>,
    container: ContainerIdx,
    parent: TreeID,
    target: TreeID,
) -> Option<bool> {
    let mut node = parent;
    for _ in 0..=in_change.len() {
        if node == target {
            return Some(true);
        }
        match in_change.get(&(container, node))? {
            TreeParentId::Node(next) => node = *next,
            _ => return Some(false),
        }
    }
    unreachable!("parents set by checked ops of one change form no cycle")
}

/// Whether `edge` closes a cycle in the live tree plus `tree`'s replayed ops; if not,
/// replays `r` into `tree`.
fn walk_and_apply(
    state: &mut DocState,
    tree: &mut TreeOverlay,
    r: &TreeParentRef,
    edge: Option<TreeID>,
) -> bool {
    let cyclic = edge.is_some_and(|parent| {
        let Some(State::TreeState(live)) = state.store.get_container(r.container) else {
            unreachable!("the tree state was present when its overlay opened")
        };
        live.is_ancestor_with_overlay(&r.target, parent, &tree.parents)
    });
    if !cyclic {
        tree.parents.insert(r.target, r.new_parent);
        tree.replayed.insert(r.op_id.peer, r.op_id.counter + 1);
    }
    cyclic
}

struct StyleEndRef {
    container: ContainerIdx,
    op_id: ID,
}

#[derive(Clone, Copy)]
struct ResolvedElem {
    target: ID,
    container: ContainerIdx,
    is_insert: bool,
}

struct MovableListElemRef {
    container: ContainerIdx,
    op_id: ID,
    op_lamport: Lamport,
    elem_id: IdLp,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpLogMemoryBreakdown {
    pub dag_bytes: usize,
    pub arena_bytes: usize,
    pub change_cache_bytes: usize,
    pub change_kv_bytes: usize,
    pub pending_bytes: usize,
    pub history_cache_bytes: usize,
    pub spilled_disk_bytes: usize,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ImportChangesPreflight {
    pub applies_to_dag: bool,
    pub has_deps_before_shallow_root: bool,
    /// Attached: state apply can reject. Detached: element validation can reject.
    pub needs_state_apply_rollback: bool,
}

impl std::fmt::Debug for OpLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpLog")
            .field("dag", &self.dag)
            .field("pending_changes", &self.pending_changes)
            .finish()
    }
}

#[cfg(test)]
thread_local! {
    /// Counts falls from the multi-head critical version search back to the
    /// single-head whole-DAG descent. Test observability only; thread-local
    /// so concurrently running tests cannot disturb each other's counts
    /// (diff calc runs on the importing thread).
    pub(crate) static CRITICAL_BASE_FALLBACK_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Result of [`OpLog::latest_critical_version_below_meet`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CriticalVersionSearch {
    /// The greatest critical version ≤ `meet(from, to)`.
    Found(VersionVector),
    /// Provably no non-empty critical version ≤ meet exists: the fixpoint
    /// bottomed out at ∅, and every critical cut ≤ meet survives every
    /// lowering step, so the single-head descent cannot find one either —
    /// callers should skip its whole-DAG walk.
    NoneBelowMeet,
    /// A change's deps reach below trimmed history; nothing is known. Fall
    /// back to the single-head descent.
    Unknown,
}

/// The replay base [`OpLog::try_iter_from_replay_base_causally`] chose.
#[derive(Debug)]
pub(crate) struct ReplayBase {
    pub vv: VersionVector,
    pub diff_mode: DiffMode,
    /// The base is a *critical version* of `ancestry(from) ∪ ancestry(to)`:
    /// no event above it is concurrent with any event inside it. Calculators
    /// that seed their CRDT state with one opaque "unknown" span for
    /// everything below the base need exactly this property, because such a
    /// span can never be retreated.
    pub is_critical: bool,
    /// `Some` when the import was proved register-only concurrent with
    /// `from` and replays from it (see `OpLog::register_only_concurrency`):
    /// every container with an op in the concurrent old history.
    pub concurrent_containers: Option<FxHashSet<ContainerIdx>>,
}

pub(crate) type ReplayChangeItem = (
    BlockChangeRef,
    (Counter, Counter),
    Rc<RefCell<VersionVector>>,
);

/// Whether an imported op on a container of type `ty` can be rejected by
/// `ContainerState::validate_diff` (e.g. a sequence position past the end), so
/// the import needs a rollback scope to undo the op log on that error.
pub(crate) fn state_apply_can_reject(ty: ContainerType) -> bool {
    matches!(
        ty,
        ContainerType::List
            | ContainerType::MovableList
            | ContainerType::Text
            | ContainerType::Tree
    )
}

/// The node a tree op needs to exist: the parent a `Create`/`Move` names (`None` for
/// the root and the deleted root), or the target of a `Delete`.
fn tree_op_named_node(op: &TreeOp) -> Option<TreeID> {
    match op {
        TreeOp::Create {
            parent: Some(parent),
            ..
        }
        | TreeOp::Move {
            parent: Some(parent),
            ..
        } if !parent.is_deleted_root() => Some(*parent),
        TreeOp::Delete { target } => Some(*target),
        _ => None,
    }
}

/// Detached imports do not apply state. Only Move/Set element validation, tree
/// parent validation and style end anchor validation can reject after adding
/// history; an enclosing batch still owns its full scope.
pub(super) fn import_op_can_reject(op: &crate::op::Op, detached: bool) -> bool {
    if detached {
        match op.container.get_type() {
            ContainerType::MovableList => matches!(
                op.content,
                InnerContent::List(
                    list_op::InnerListOp::Move { .. } | list_op::InnerListOp::Set { .. }
                )
            ),
            ContainerType::Text => matches!(
                op.content,
                InnerContent::List(list_op::InnerListOp::StyleEnd)
            ),
            ContainerType::Tree => {
                matches!(&op.content, InnerContent::Tree(t) if tree_op_named_node(t).is_some())
            }
            _ => false,
        }
    } else {
        state_apply_can_reject(op.container.get_type())
    }
}

impl OpLog {
    #[inline]
    pub(crate) fn new(visible_op_count: Arc<AtomicUsize>) -> Self {
        Self::new_with_cache(visible_op_count, SharedBlockCache::default_per_doc())
    }

    #[inline]
    pub(crate) fn new_with_cache(
        visible_op_count: Arc<AtomicUsize>,
        block_cache: crate::kv_store::SharedBlockCache,
    ) -> Self {
        let arena = SharedArena::new();
        let cfg = Configure::default();
        let change_store =
            ChangeStore::new_mem_with_cache(&arena, cfg.merge_interval_in_s.clone(), block_cache);
        arena.set_creator_resolver(change_store.creator_resolver());
        Self {
            visible_op_count,
            history_cache: Mutex::new(ContainerHistoryCache::new(change_store.clone(), None)),
            dag: AppDag::new(change_store.clone()),
            change_store,
            arena,
            pack_policy: HistoryPackPolicy::default(),
            pending_changes: Default::default(),
            batch_importing: false,
            configure: cfg,
            uncommitted_change: None,
            import_rollback: None,
            max_pending_bytes: None,
        }
    }

    #[inline]
    fn calc_visible_op_count(&self) -> usize {
        let total = self.dag.vv().values().sum::<i32>() as usize;
        let shallow = self
            .dag
            .shallow_since_vv()
            .iter()
            .map(|(_, ops)| *ops)
            .sum::<i32>() as usize;
        total - shallow
    }

    #[inline]
    pub(crate) fn visible_op_count_exact(&self) -> usize {
        self.calc_visible_op_count()
    }

    #[inline]
    pub(crate) fn refresh_visible_op_count(&self) -> usize {
        let count = self.calc_visible_op_count();
        self.visible_op_count
            .store(count, std::sync::atomic::Ordering::Release);
        count
    }

    /// Incrementally bump the cached visible op count for newly applied local or
    /// remote ops. For local ops, every op is visible; for remote ops, callers pass
    /// `new_vv_end - old_vv_end`, which is exact even on shallow docs because
    /// `dag.vv()[peer] >= shallow_since_vv[peer]`. Avoids a full recompute via
    /// [`Self::calc_visible_op_count`] on every change.
    #[inline]
    pub(crate) fn inc_visible_op_count(&self, delta: usize) {
        self.visible_op_count
            .fetch_add(delta, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn discard_pending_txn(
        &mut self,
        frontiers_at_start: Frontiers,
        peer: PeerID,
        txn_start_counter: Counter,
    ) {
        self.dag
            .discard_pending_txn(frontiers_at_start, peer, txn_start_counter);
        self.refresh_visible_op_count();
    }

    #[cfg(test)]
    pub(crate) fn cached_visible_op_count(&self) -> usize {
        self.visible_op_count
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub fn dag(&self) -> &AppDag {
        &self.dag
    }

    /// Let new documents archive large local map values in the same host
    /// storage as a paged snapshot. The writer must never call user code.
    pub fn set_history_writer(&mut self, writer: crate::kv_store::SnapshotWriter) {
        self.pack_policy.set_history_writer(writer);
    }

    pub(crate) fn enable_paged_imports(&mut self) {
        self.pack_policy.enable_paged_imports();
    }

    pub fn change_store(&self) -> &ChangeStore {
        &self.change_store
    }

    /// `Err` once a read of the history has hit a change block that cannot be parsed (see
    /// `ChangeStore::corrupt_block_error`). Only public entry points that return a `Result`
    /// check it: internal callers of the same code `unwrap` their results.
    pub(crate) fn check_history_parsable(&self) -> Result<(), LoroError> {
        self.change_store.corrupt_block_error()
    }

    /// Get the change with the given peer and lamport.
    ///
    /// If not found, return the change with the greatest lamport that is smaller than the given lamport.
    pub fn get_change_with_lamport_lte(
        &self,
        peer: PeerID,
        lamport: Lamport,
    ) -> Option<BlockChangeRef> {
        let ans = self
            .change_store
            .get_change_by_lamport_lte(IdLp::new(peer, lamport))?;
        debug_assert!(ans.lamport <= lamport);
        Some(ans)
    }

    pub fn try_get_change_with_lamport_lte(
        &self,
        peer: PeerID,
        lamport: Lamport,
    ) -> Result<Option<BlockChangeRef>, LoroError> {
        self.check_history_parsable()?;
        let change = self.get_change_with_lamport_lte(peer, lamport);
        self.check_history_parsable()?;
        Ok(change)
    }

    fn max_timestamp_of_frontiers(
        &self,
        frontiers: &Frontiers,
        require_present: bool,
    ) -> Timestamp {
        if frontiers.is_empty() {
            return Timestamp::default();
        }
        let is_head = !self.dag.has_pending_txn() && frontiers == self.dag.frontiers();
        if is_head {
            if let Some(cached) = self.dag.cached_head_max_timestamp() {
                return cached;
            }
        }
        let mut max_timestamp = Timestamp::default();
        for id in frontiers.iter() {
            let ts = self
                .change_store
                .get_lamport_and_timestamp_at(id)
                .map(|(_, ts)| ts)
                .or_else(|| require_present.then(|| self.get_change_at(id).unwrap().timestamp));
            if let Some(ts) = ts {
                max_timestamp = max_timestamp.max(ts);
            }
        }
        if is_head && require_present {
            self.dag.set_cached_head_max_timestamp(max_timestamp);
        }
        max_timestamp
    }

    pub fn get_timestamp_of_version(&self, f: &Frontiers) -> Timestamp {
        self.max_timestamp_of_frontiers(f, false)
    }

    /// No history, not even pending changes: a snapshot import may replace
    /// this op log wholesale.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.dag.is_empty() && self.pending_changes.is_empty()
    }

    /// This is the **only** place to update the `OpLog.changes`
    pub(crate) fn insert_new_change(&mut self, change: Change, from_local: bool) {
        self.insert_new_change_inner(change, from_local, false);
    }

    fn insert_new_change_inner(
        &mut self,
        change: Change,
        from_local: bool,
        encode_local_update: bool,
    ) -> Option<Vec<u8>> {
        let s = trace_span!(
            "insert_new_change",
            id = ?change.id,
            lamport = change.lamport,
            deps = ?change.deps
        );
        let _enter = s.enter();
        let rollback_old_vv = self
            .import_rollback
            .as_ref()
            .map(|x| x.change_store.old_vv())
            .filter(|vv| !vv.is_empty());
        let change_last_id = change.id_last();
        let change_end_lamport = change.lamport_end();
        let old_vv_end = if !from_local {
            self.dag.vv().get(&change.id.peer).copied().unwrap_or(0)
        } else {
            0
        };
        let pre_head_summary = self
            .dag
            .handle_new_change(&change, from_local, rollback_old_vv);
        let remote_op_delta = if !from_local {
            let new_vv_end = self.dag.vv().get(&change.id.peer).copied().unwrap_or(0);
            new_vv_end.saturating_sub(old_vv_end) as usize
        } else {
            0
        };
        self.history_cache
            .lock()
            .insert_by_new_change(&change, true, true);
        #[cfg(debug_assertions)]
        if from_local {
            crate::parent::assert_local_parent_links_registered(&self.arena, &change);
        }
        self.register_container_and_parent_link(&change);
        let (update, stored_ts) = if let Some(rollback) = self.import_rollback.as_mut() {
            let mut prev_op: Option<&crate::op::Op> = None;
            // Nodes an earlier op of this change creates or moves.
            let mut created_in_change: FxHashSet<(ContainerIdx, TreeID)> = FxHashSet::default();
            for op in change.ops.iter() {
                let prev = prev_op.replace(op);
                if !from_local && op.container.get_type() == ContainerType::Tree {
                    // Every tree op is recorded: an earlier op in this change can
                    // establish existence, but each parent edge is still checked against
                    // the author's tree, and the live-state check replays them all.
                    if let InnerContent::Tree(tree_op) = &op.content {
                        let op_id = ID::new(change.id.peer, op.counter);
                        let target = tree_op.target();
                        let named = tree_op_named_node(tree_op);
                        rollback.tree_parent_refs.push(TreeParentRef {
                            container: op.container,
                            op_id,
                            parent: named.unwrap_or(target),
                            target,
                            change_start: change.id.counter,
                            new_parent: tree_op.parent_id(),
                            is_delete: matches!(&**tree_op, TreeOp::Delete { .. }),
                            is_fresh_create: matches!(&**tree_op, TreeOp::Create { .. })
                                && target == TreeID::from_id(op_id),
                            check_exists: named
                                .is_some_and(|n| !created_in_change.contains(&(op.container, n))),
                        });
                        if matches!(&**tree_op, TreeOp::Create { .. } | TreeOp::Move { .. }) {
                            created_in_change.insert((op.container, target));
                        }
                    }
                    continue;
                }
                if op.container.get_type() == ContainerType::Text
                    && matches!(
                        op.content,
                        InnerContent::List(list_op::InnerListOp::StyleEnd)
                    )
                {
                    // Honest peers emit the `StyleStart` right before its `StyleEnd`,
                    // so this is the common case and needs no history lookup.
                    let paired = prev.is_some_and(|p| {
                        p.container == op.container
                            && p.counter + 1 == op.counter
                            && matches!(
                                p.content,
                                InnerContent::List(list_op::InnerListOp::StyleStart { .. })
                            )
                    });
                    if !paired {
                        rollback.style_end_refs.push(StyleEndRef {
                            container: op.container,
                            op_id: ID::new(change.id.peer, op.counter),
                        });
                    }
                    continue;
                }
                if op.container.get_type() != ContainerType::MovableList {
                    continue;
                }
                let elem_id = match &op.content {
                    InnerContent::List(list_op::InnerListOp::Move { elem_id, .. }) => {
                        Some(*elem_id)
                    }
                    InnerContent::List(list_op::InnerListOp::Set(set)) => Some(set.elem_id),
                    _ => None,
                };
                if let Some(elem_id) = elem_id {
                    rollback.movable_list_refs.push(MovableListElemRef {
                        container: op.container,
                        op_id: ID::new(change.id.peer, op.counter),
                        op_lamport: change.lamport + (op.counter - change.id.counter) as Lamport,
                        elem_id,
                    });
                }
            }
            let ts = self.change_store.insert_change_with_rollback(
                change,
                true,
                from_local,
                &mut rollback.change_store,
            );
            (None, ts)
        } else if encode_local_update {
            self.change_store.insert_change_with_local_update(change)
        } else {
            let ts = self.change_store.insert_change(change, true, from_local);
            (None, ts)
        };
        self.dag.finish_head_summary_after_change(
            pre_head_summary,
            change_last_id,
            change_end_lamport,
            stored_ts,
        );
        if remote_op_delta > 0 {
            self.inc_visible_op_count(remote_op_delta);
        }
        #[cfg(debug_assertions)]
        if !from_local && self.dag.vv().len() <= 64 {
            debug_assert_eq!(
                self.visible_op_count
                    .load(std::sync::atomic::Ordering::Acquire),
                self.calc_visible_op_count()
            );
        }
        update
    }

    pub(crate) fn begin_import_rollback(&mut self) {
        let arena = self.arena.checkpoint_for_rollback();
        self.begin_import_rollback_with_arena(arena);
    }

    pub(crate) fn begin_import_rollback_with_arena(&mut self, arena: SharedArenaRollback) {
        let old_vv = Arc::new(self.vv().clone());
        self.begin_import_rollback_with_version(arena, old_vv);
    }

    /// Share the attached import's existing version snapshot with both journals.
    pub(crate) fn begin_import_rollback_with_version(
        &mut self,
        arena: SharedArenaRollback,
        old_vv: Arc<VersionVector>,
    ) {
        assert!(
            self.import_rollback.is_none(),
            "nested OpLog import rollback scopes are not allowed"
        );
        self.dag.begin_import_rollback(old_vv.clone());
        self.change_store.begin_rollback();
        self.import_rollback = Some(ImportRollback {
            arena,
            start_vv: old_vv.clone(),
            change_store: ChangeStoreRollback::new(old_vv),
            pending: Default::default(),
            movable_list_refs: Vec::new(),
            style_end_refs: Vec::new(),
            tree_parent_refs: Vec::new(),
        });
    }

    /// Whether an import rollback scope is currently open.
    ///
    /// Scopes cannot nest: [`Self::begin_import_rollback_with_arena`] panics if a
    /// scope is already open, and the matching commit/rollback clears it. Callers
    /// that may run inside another scope (e.g. a blob imported by `LoroDoc::import_batch`)
    /// must check this first and leave the scope to its owner.
    pub(crate) fn has_import_rollback(&self) -> bool {
        self.import_rollback.is_some()
    }

    pub(crate) fn commit_import_rollback(&mut self) {
        self.dag.commit_import_rollback();
        self.change_store.commit_rollback();
        self.import_rollback = None;
    }

    /// Commit an import rollback scope this caller owns. No-op when `owns` is false — the
    /// scope then belongs to an outer owner such as `import_batch`.
    pub(crate) fn commit_owned_import_rollback(&mut self, owns: bool) {
        if owns {
            self.commit_import_rollback();
        }
    }

    /// Roll back an import rollback scope this caller owns (see [`Self::rollback_import`]).
    /// No-op when `owns` is false — the scope then belongs to an outer owner such as
    /// `import_batch`.
    pub(crate) fn rollback_owned_import(&mut self, owns: bool, state: &mut DocState) {
        if owns {
            self.rollback_import(state);
        }
    }

    pub(crate) fn preflight_import_changes(
        &self,
        changes: &[Change],
        detached: bool,
    ) -> Result<ImportChangesPreflight, LoroError> {
        let mut ans = ImportChangesPreflight::default();
        for change in changes {
            if change.ctr_end() <= self.vv().get(&change.id.peer).copied().unwrap_or(0) {
                continue;
            }

            if self.dag.try_import_deps_before_shallow_root(&change.deps)? {
                ans.has_deps_before_shallow_root = true;
                continue;
            }

            // Inspect the ops even when the deps are not in the DAG yet: they may be
            // earlier changes of this same import, which then unlock this one.
            if change
                .ops
                .iter()
                .any(|op| import_op_can_reject(op, detached))
            {
                ans.needs_state_apply_rollback = true;
            }

            if self
                .dag
                .try_get_change_lamport_from_deps(&change.deps)?
                .is_some()
            {
                ans.applies_to_dag = true;
            }
        }

        crate::parent::validate_parent_links_no_cycle(&self.arena, changes)?;

        // Any newly applied change can unlock pending changes whose ops are not
        // visible in `changes`, so include pending in the rollback decision.
        // Keep this narrow: map-only pending changes cannot return a
        // state-apply error, and forcing rollback there adds lock traffic to
        // small sync/import workloads.
        //
        // Scan pending last, and only when it can still change the answer:
        // `has_import_rollback_ops` walks every parked change and every op in
        // it, while a blob that only parks (deps not here yet) leaves
        // `applies_to_dag` false. Evaluating it eagerly made a batch of N
        // out-of-order blobs quadratic, since each blob re-scanned the pending set
        // the earlier blobs had grown.
        if ans.applies_to_dag
            && !ans.needs_state_apply_rollback
            && self.pending_changes.has_import_rollback_ops(detached)
        {
            ans.needs_state_apply_rollback = true;
        }

        #[cfg(test)]
        if ans.applies_to_dag && !detached {
            ans.needs_state_apply_rollback = true;
        }

        Ok(ans)
    }

    /// Undo the open import rollback scope, including the arena.
    ///
    /// `state` shows that the caller holds the state lock. A reader under that lock can
    /// register containers through the creator resolver, which runs without the op log lock,
    /// and resolve their parent links before it returns; the arena rollback must not drop
    /// those links in between. See `context/arena-parent-links.md`. The state's caches that
    /// depend on parent links are cleared as well
    /// (`context/failed-import-arena-indices.md`).
    pub(crate) fn rollback_import(&mut self, state: &mut DocState) {
        let Some(rollback) = self.import_rollback.take() else {
            return;
        };
        state.forget_parent_link_caches_after_failed_import();
        self.change_store
            .rollback_import(rollback.change_store, rollback.arena);
        self.finish_rollback_tail(rollback.pending);
    }

    /// [`Self::rollback_import`] without the arena rollback, for a scope that only inserted a
    /// discarded local transaction (`LoroDoc::rollback_apply_diff_scope`): its containers were
    /// registered by the transaction, and undoing it from the state may register old
    /// containers and create state for them. See `context/apply-diff-atomicity.md`.
    pub(crate) fn rollback_import_keeping_arena(&mut self, _state: &DocState) {
        let Some(rollback) = self.import_rollback.take() else {
            return;
        };
        self.change_store
            .rollback_import_keeping_arena(rollback.change_store);
        self.finish_rollback_tail(rollback.pending);
    }

    fn finish_rollback_tail(&mut self, pending: pending_changes::PendingChangesRollback) {
        self.dag.rollback_import();
        pending.rollback(&mut self.pending_changes);
        self.history_cache.lock().free_all();
        self.refresh_visible_op_count();
    }

    /// Rolls the arena back to a checkpoint taken before an import that failed before its
    /// import rollback scope began. See [`ChangeStore::rollback_arena`], and
    /// [`Self::rollback_import`] for `state`.
    pub(crate) fn rollback_arena(
        &self,
        arena_checkpoint: SharedArenaRollback,
        state: &mut DocState,
    ) {
        state.forget_parent_link_caches_after_failed_import();
        self.change_store.rollback_arena(arena_checkpoint);
    }

    /// See [`Self::rollback_import`] for `state`.
    pub(crate) fn reset_to_empty_for_failed_snapshot_import(
        &mut self,
        arena_checkpoint: SharedArenaRollback,
        state: &mut DocState,
    ) {
        state.forget_parent_link_caches_after_failed_import();
        let arena = self.arena.clone();
        let configure = self.configure.clone();
        // Also rolls back the arena; see `ChangeStore::retire`.
        let empty_kv = self.change_store.new_empty_kv_backend();
        self.change_store.retire(arena_checkpoint);
        let change_store =
            ChangeStore::new_with_kv(&arena, configure.merge_interval_in_s.clone(), empty_kv);
        arena.set_creator_resolver(change_store.creator_resolver());
        self.history_cache = Mutex::new(ContainerHistoryCache::new(change_store.clone(), None));
        self.dag = AppDag::new(change_store.clone());
        self.change_store = change_store;
        self.pending_changes = Default::default();
        self.batch_importing = false;
        self.configure = configure;
        self.uncommitted_change = None;
        self.import_rollback = None;
        self.pack_policy.reset_for_empty_doc();
        self.visible_op_count
            .store(0, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    pub(crate) fn with_history_cache<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut ContainerHistoryCache) -> R,
    {
        let mut history_cache = self.history_cache.lock();
        f(&mut history_cache)
    }

    pub fn has_history_cache(&self) -> bool {
        self.history_cache.lock().has_cache()
    }

    pub fn free_history_cache(&self) {
        let mut history_cache = self.history_cache.lock();
        history_cache.free();
    }

    pub(crate) fn set_block_cache(&self, cache: SharedBlockCache) {
        self.change_store.set_block_cache(cache);
    }

    pub(crate) fn flush_kv(&self) {
        self.change_store.flush_kv();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn prepare_kv_backend(
        &self,
        new_backend: Box<dyn crate::kv_store::KvStore>,
    ) -> Result<Box<dyn crate::kv_store::KvStore>, String> {
        self.change_store.prepare_kv_backend(new_backend)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_kv_backend(&self, new_backend: Box<dyn crate::kv_store::KvStore>) {
        self.change_store.install_kv_backend(new_backend);
    }

    /// Count accepted inputs on a paged document and flush/seal history once
    /// the burst window is crossed (only after the outer import scope commits).
    /// Returns `true` when packing ran, signalling `LoroDoc` that it may also
    /// demote cold state containers.
    pub(crate) fn pack_imported_bytes(&mut self, added: usize) -> bool {
        let can_pack = !self.has_import_rollback() && !self.dag.has_pending_txn();
        if !self.pack_policy.record_imported_bytes(added, can_pack) {
            return false;
        }
        self.change_store
            .flush_and_compact_cache(self.dag.vv(), self.dag.frontiers(), false);
        self.change_store.seal_buffer();
        true
    }

    pub(crate) fn compact_history(&self) {
        if self.import_rollback.is_none() && !self.dag.has_pending_txn() {
            self.change_store
                .flush_and_compact_cache(self.dag.vv(), self.dag.frontiers(), true);
        }
    }

    pub(crate) fn evict_flushed_history_cache(&self) {
        self.change_store.evict_flushed_cached_blocks();
    }

    pub(crate) fn set_max_pending_bytes(&mut self, max: Option<usize>) {
        self.max_pending_bytes = max;
    }

    pub(crate) fn has_max_pending_bytes(&self) -> bool {
        self.max_pending_bytes.is_some()
    }

    pub(crate) fn estimated_memory_breakdown(&self) -> OpLogMemoryBreakdown {
        let (change_kv_bytes, change_cache_bytes) = self.change_store.estimated_memory_bytes();
        let dag_bytes = self.dag.estimated_memory_bytes();
        let arena_bytes = self.arena.estimated_memory_bytes();
        let history_cache_bytes = self.history_cache.lock().estimated_memory_bytes();
        let spilled_disk_bytes = self.change_store.spilled_disk_bytes();
        OpLogMemoryBreakdown {
            dag_bytes,
            arena_bytes,
            change_cache_bytes,
            change_kv_bytes,
            pending_bytes: self.pending_changes.used_bytes(),
            history_cache_bytes,
            spilled_disk_bytes,
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn pending_changes_len(&self) -> usize {
        self.pending_changes.len()
    }

    /// Import a change.
    ///
    /// Pending changes that haven't been applied to the dag.
    /// A change can be imported only when all its deps are already imported.
    /// Key is the ID of the missing dep
    ///
    /// # Err
    ///
    /// - Return Err(LoroError::UsedOpID) when the change's id is occupied
    /// - Return Err(LoroError::DecodeError) when the change's deps are missing
    pub(crate) fn import_local_change(
        &mut self,
        change: Change,
        encode_update: bool,
    ) -> Result<Option<Vec<u8>>, LoroError> {
        // Checked when the transaction starts, and imports are rejected until it ends.
        debug_assert_eq!(
            self.pending_changes
                .last_parked_at_or_after(change.id.peer, change.id.counter),
            None,
            "local change {} under parked history",
            change.id,
        );
        // Amortize conversion of parsed edits to compact history. Use
        // crossed counter windows so a long insertion cannot skip a flush.
        // Seal cold blocks less often. Never trigger a growing merge of
        // earlier history on a single keystroke.
        let action = self.pack_policy.plan_local_pack(&change);
        let update = self.insert_new_change_inner(change, true, encode_update);
        if !self.has_import_rollback() && !self.dag.has_pending_txn() {
            match action {
                LocalPackAction::None => {}
                LocalPackAction::PackParsed => {
                    self.change_store.flush_and_compact_cache(
                        self.dag.vv(),
                        self.dag.frontiers(),
                        false,
                    );
                }
                LocalPackAction::PackAndSeal(writer) => {
                    self.change_store.flush_and_compact_cache(
                        self.dag.vv(),
                        self.dag.frontiers(),
                        false,
                    );
                    if let Some(writer) = writer {
                        self.change_store.seal_to_paged(writer);
                    } else {
                        self.change_store.seal_buffer();
                    }
                }
            }
        }
        Ok(update)
    }

    /// Trim the known part of change
    pub(crate) fn trim_the_known_part_of_change(&self, change: Change) -> Option<Change> {
        let Some(&end) = self.dag.vv().get(&change.id.peer) else {
            return Some(change);
        };

        if change.id.counter >= end {
            return Some(change);
        }

        if change.ctr_end() <= end {
            return None;
        }

        let offset = (end - change.id.counter) as usize;
        Some(change.slice(offset, change.atom_len()))
    }

    /// Ensure the new change is greater than the last peer's id and the counter is continuous.
    ///
    /// It can be false when users use detached editing mode and use a custom peer id, or
    /// in any mode when parked changes hold or wait for the ids of `peer` from `counter`
    /// on. Such a write would fork the history they were written on, and their import
    /// later corrupts the DAG. See `context/import-peer-id-reuse.md`.
    // This method might be slow and can be optimized if needed in the future.
    pub(crate) fn check_change_greater_than_last_peer_id(
        &self,
        peer: PeerID,
        counter: Counter,
        deps: &Frontiers,
    ) -> Result<(), LoroError> {
        if let Some(last_counter) = self.pending_changes.last_parked_at_or_after(peer, counter) {
            return Err(LoroError::ConcurrentOpsWithSamePeerID {
                peer,
                last_counter,
                current: counter,
            });
        }

        if counter == 0 {
            return Ok(());
        }

        if !self.configure.detached_editing() {
            return Ok(());
        }

        let mut max_last_counter = -1;
        for dep in deps.iter() {
            let dep_vv = self
                .dag
                .get_vv(dep)
                .ok_or(LoroError::FrontiersNotFound(dep))?;
            max_last_counter = max_last_counter.max(dep_vv.get(&peer).cloned().unwrap_or(0) - 1);
        }

        if counter != max_last_counter + 1 {
            return Err(LoroError::ConcurrentOpsWithSamePeerID {
                peer,
                last_counter: max_last_counter,
                current: counter,
            });
        }

        Ok(())
    }

    pub(crate) fn next_id(&self, peer: PeerID) -> ID {
        let cnt = self.dag.vv().get(&peer).copied().unwrap_or(0);
        ID::new(peer, cnt)
    }

    pub(crate) fn vv(&self) -> &VersionVector {
        self.dag.vv()
    }

    pub(crate) fn frontiers(&self) -> &Frontiers {
        self.dag.frontiers()
    }

    /// - Ordering::Less means self is less than target or parallel
    /// - Ordering::Equal means versions equal
    /// - Ordering::Greater means self's version is greater than target
    pub fn cmp_with_frontiers(&self, other: &Frontiers) -> Ordering {
        self.dag.cmp_with_frontiers(other)
    }

    /// Compare two [Frontiers] causally.
    ///
    /// If one of the [Frontiers] are not included, it will return [FrontiersNotIncluded].
    #[inline]
    pub fn cmp_frontiers(
        &self,
        a: &Frontiers,
        b: &Frontiers,
    ) -> Result<Option<Ordering>, FrontiersNotIncluded> {
        self.dag.cmp_frontiers(a, b)
    }

    pub(crate) fn get_lamport_at(&self, id: ID) -> Option<Lamport> {
        self.change_store
            .get_lamport_and_timestamp_at(id)
            .map(|(lp, _)| lp)
    }

    pub(crate) fn iter_ops(&self, id_span: IdSpan) -> impl Iterator<Item = RichOp<'static>> + '_ {
        let change_iter = self.change_store.iter_changes(id_span);
        change_iter.flat_map(move |c| RichOp::new_iter_by_cnt_range(c, id_span.counter))
    }

    pub(crate) fn iter_changes(
        &self,
        id_span: IdSpan,
    ) -> impl Iterator<Item = BlockChangeRef> + '_ {
        self.change_store.iter_changes(id_span)
    }

    pub(crate) fn get_max_lamport_at(&self, id: ID) -> Lamport {
        // Each checkout consults both endpoint changes. Reading cold blocks
        // uncached avoids pinning every visited version of a large map value
        // in `mem_parsed_kv`.
        self.change_store
            .get_change_uncached(id)
            .map(|c| {
                let change_counter = c.id.counter as u32;
                c.lamport + c.ops().last().map(|op| op.counter).unwrap_or(0) as u32 - change_counter
            })
            .unwrap_or(Lamport::MAX)
    }

    pub fn get_change_at(&self, id: ID) -> Option<BlockChangeRef> {
        self.change_store.get_change(id)
    }

    pub fn try_get_change_at(&self, id: ID) -> Result<Option<BlockChangeRef>, LoroError> {
        self.check_history_parsable()?;
        let change = self.get_change_at(id);
        self.check_history_parsable()?;
        Ok(change)
    }

    pub(crate) fn set_uncommitted_change(&mut self, change: Change) {
        self.uncommitted_change = Some(change);
    }

    pub(crate) fn get_uncommitted_change_in_span(
        &self,
        id_span: IdSpan,
    ) -> Option<Cow<'_, Change>> {
        self.uncommitted_change.as_ref().and_then(|c| {
            if c.id_span() == id_span {
                Some(Cow::Borrowed(c))
            } else if let Some((start, end)) = id_span.get_slice_range_on(&c.id_span()) {
                Some(Cow::Owned(c.slice(start, end)))
            } else {
                None
            }
        })
    }

    pub fn get_deps_of(&self, id: ID) -> Option<Frontiers> {
        self.get_change_at(id).map(|c| {
            if c.id.counter == id.counter {
                c.deps.clone()
            } else {
                Frontiers::from_id(id.inc(-1))
            }
        })
    }

    pub fn get_remote_change_at(&self, id: ID) -> Option<Change<RemoteOp<'static>>> {
        let change = self.get_change_at(id)?;
        Some(convert_change_to_remote(&self.arena, &change))
    }

    pub fn try_get_remote_change_at(
        &self,
        id: ID,
    ) -> Result<Option<Change<RemoteOp<'static>>>, LoroError> {
        let change = self.try_get_change_at(id)?;
        Ok(change.map(|change| convert_change_to_remote(&self.arena, &change)))
    }

    pub(crate) fn import_unknown_lamport_pending_changes(
        &mut self,
        remote_changes: Vec<Change>,
        would_affect: Option<&mut crate::version::VersionRange>,
    ) -> loro_common::LoroResult<(crate::version::VersionRange, bool)> {
        self.extend_pending_changes_with_unknown_lamport(remote_changes, would_affect)
    }

    #[inline]
    pub(crate) fn export_change_store_from(&self, vv: &VersionVector, f: &Frontiers) -> Bytes {
        self.change_store
            .export_from(vv, f, self.vv(), self.frontiers())
    }

    #[inline]
    pub(crate) fn export_change_store_in_range(
        &self,
        vv: &VersionVector,
        f: &Frontiers,
        to_vv: &VersionVector,
        to_frontiers: &Frontiers,
    ) -> Bytes {
        self.change_store.export_from(vv, f, to_vv, to_frontiers)
    }

    #[inline]
    pub(crate) fn export_blocks_from<W: std::io::Write>(&self, vv: &VersionVector, w: &mut W) {
        self.change_store
            .export_blocks_from(vv, self.shallow_since_vv(), self.vv(), w)
    }

    #[inline]
    pub(crate) fn export_blocks_in_range<W: std::io::Write>(&self, spans: &[IdSpan], w: &mut W) {
        self.change_store.export_blocks_in_range(spans, w)
    }

    pub(crate) fn fork_changes_up_to(
        &self,
        frontiers: &Frontiers,
    ) -> Result<Option<Bytes>, LoroError> {
        let Some(vv) = self.dag.try_frontiers_to_vv(frontiers)? else {
            return Ok(None);
        };
        Ok(Some(self.change_store.fork_changes_up_to(
            self.dag.shallow_since_vv(),
            frontiers,
            &vv,
        )?))
    }

    #[inline]
    pub(crate) fn decode(
        &mut self,
        data: ParsedHeaderAndBody,
        values: ImportedValues,
    ) -> Result<ImportStatus, LoroError> {
        decode_oplog(self, data, values)
    }

    /// Containers that have at least one op inside `spans`.
    ///
    /// Only `op.container` is needed, so this scans the borrowed changes
    /// directly instead of materializing a cloned RichOp per op.
    pub(crate) fn try_containers_in_spans(
        &self,
        spans: impl Iterator<Item = IdSpan>,
    ) -> Result<FxHashSet<ContainerIdx>, LoroError> {
        let mut containers = FxHashSet::default();
        // Consecutive ops overwhelmingly share a container; skip the hash
        // probe when it hasn't changed.
        let mut last_container = None;
        let force_cold = self.pack_policy.should_stream_cold();
        for span in spans {
            let stream_cold =
                force_cold || span.counter.end.saturating_sub(span.counter.start) >= 256;
            self.change_store.collect_span_containers(
                span,
                stream_cold,
                &mut containers,
                &mut last_container,
            )?;
        }

        Ok(containers)
    }

    /// For `to ⊇ from`: the old-parent frontiers of every entry change of the
    /// new region `to − from` that does not causally cover all of `from`.
    ///
    /// An entry change is a new change (or the new suffix of a change that
    /// straddles `from`) whose causal parents — explicit deps plus the
    /// implicit same-peer predecessor — are all old. Every new event is a
    /// descendant of some entry change, so `⋂ Events(parents)` over the
    /// uncovered entries is causally before the whole new region and only
    /// `Events(from)` outside it can be concurrent with a new op.
    ///
    /// This is the version-vector form of the DAG's
    /// `new_region_uncovered_entry_parents` (see
    /// `docs/critical-version-spec.md` L12): it only scans the new changes
    /// and answers coverage with cached version vectors, so it costs
    /// `O(|new changes|)` instead of a lamport-pruned ancestor walk. An empty
    /// vector means the `ImportGreaterUpdates` contract holds outright;
    /// `None` means trimmed history got in the way.
    pub(crate) fn uncovered_entry_parents(
        &self,
        from: &VersionVector,
        from_frontiers: &Frontiers,
        to: &VersionVector,
    ) -> Result<Option<Vec<Frontiers>>, LoroError> {
        let mut uncovered = Vec::new();
        for (peer, span) in from.diff(to).forward.iter() {
            let id_span = IdSpan::new(*peer, span.start, span.end);
            for (change_id, change_deps) in self.change_store.try_iter_change_headers(id_span)? {
                let start = change_id.counter.max(span.start);
                let parents = if start > change_id.counter {
                    // The change straddles `from`; the new suffix only has
                    // the implicit predecessor as parent.
                    Frontiers::from_id(ID::new(*peer, start - 1))
                } else {
                    let mut parents = change_deps;
                    if change_id.counter > 0 {
                        let prev = ID::new(*peer, change_id.counter - 1);
                        if !parents.contains(&prev) {
                            parents.push(prev);
                        }
                    }
                    parents
                };

                // The everyday shape: the change depends on exactly the
                // current frontiers. Covered without touching any version vector.
                if &parents == from_frontiers {
                    continue;
                }

                if !parents.iter().all(|id| from.includes_id(id)) {
                    // Not an entry change; it inherits coverage through its
                    // new parents.
                    continue;
                }

                let Some(parents_vv) = self.dag.try_frontiers_to_vv(&parents)? else {
                    return Ok(None);
                };
                if !parents_vv.includes_vv(from) {
                    uncovered.push(parents);
                }
            }
        }

        Ok(Some(uncovered))
    }

    /// For a multi-head shallow snapshot, verify that every retained change above
    /// the shallow root is causally after all heads of `shallow_since_frontiers`
    /// (spec L12 entry-change check). Single-head and non-shallow snapshots skip
    /// this scan.
    pub(crate) fn validate_multi_head_shallow_tail(&self) -> Result<(), LoroError> {
        let root_frontiers = self.dag.shallow_since_frontiers();
        if root_frontiers.len() <= 1 {
            return Ok(());
        }

        let mut root_vv = self.dag.shallow_since_vv().to_vv();
        for id in root_frontiers.iter() {
            root_vv.extend_to_include_last_id(id);
        }

        for (peer, span) in root_vv.diff(self.vv()).forward.iter() {
            let id_span = IdSpan::new(*peer, span.start, span.end);
            for (change_id, change_deps) in self.change_store.try_iter_change_headers(id_span)? {
                // No post-root change may directly reference trimmed history or
                // an id absent from this snapshot's version vector.
                for dep in change_deps.iter() {
                    if self.dag.shallow_since_vv().includes_id(dep) || !self.vv().includes_id(dep) {
                        return Err(LoroError::DecodeDataCorruptionError);
                    }
                }

                let start = change_id.counter.max(span.start);
                let parents = if start > change_id.counter {
                    // Straddling change: only has the single implicit predecessor.
                    Frontiers::from_id(ID::new(*peer, start - 1))
                } else {
                    let mut parents = change_deps;
                    if change_id.counter > 0 {
                        let prev = ID::new(*peer, change_id.counter - 1);
                        if !parents.contains(&prev) {
                            parents.push(prev);
                        }
                    }
                    parents
                };

                if &parents == root_frontiers {
                    continue;
                }

                // Non-entry changes (at least one parent above `root_vv`) inherit
                // coverage from their post-root parent(s).
                if !parents.iter().all(|id| root_vv.includes_id(id)) {
                    continue;
                }

                // Entry change: every parent lies inside `root_vv`. Since
                // `root_frontiers` is the maximal antichain of `root_vv`,
                // `Events(parents) ⊇ root_vv` iff `root_frontiers ⊆ parents`.
                if !root_frontiers.iter().all(|h| parents.contains(&h)) {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
            }
        }

        Ok(())
    }

    /// Decide whether an import whose new region `to − from` is concurrent
    /// with part of `from` can still be replayed from `from`.
    ///
    /// `entry_parents` comes from [`OpLog::uncovered_entry_parents`]: the old
    /// history that is causally before the *whole* new region is
    /// `⋂ Events(parents)`, so the old ops that may be concurrent with a new op
    /// are `Events(from) − ⋂ Events(parents)`.
    ///
    /// Sequence and tree containers need every concurrent op of the same
    /// container as context, so a container with ops on both sides forces the
    /// conservative replay. Map and counter are registers: a counter diff is
    /// a commutative sum, and a map diff can be resolved per key from the
    /// history cache without positional context, so concurrency on them is
    /// harmless. (The map must NOT be resolved by comparing lamports against
    /// the current state: persisted state drops metadata for deleted roots and
    /// dead containers, so the diff calculator is told to use the history
    /// cache for these containers, see `DiffCalculator::calc_diff_internal`.)
    ///
    /// Returns `Some(containers)` when concurrent overlap is register-only
    /// (`None` otherwise). Normally `containers` is the set touched by the
    /// concurrent old history; when `all_new_are_registers && concurrent_old.len() > 8`
    /// and history has no unparsed cold blocks or known corrupt blocks, it skips the
    /// `O(|concurrent_old|)` scan and returns `new_containers` (a conservative
    /// superset of `old_containers ∩ new_containers` so `MapDiffCalculator` resolves
    /// those keys from the history cache).
    fn register_only_concurrency(
        &self,
        from: &VersionVector,
        to: &VersionVector,
        entry_parents: &[Frontiers],
    ) -> Result<Option<FxHashSet<ContainerIdx>>, LoroError> {
        #[inline]
        fn is_register_container(idx: ContainerIdx) -> bool {
            match idx.get_type() {
                ContainerType::Map => true,
                #[cfg(feature = "counter")]
                ContainerType::Counter => true,
                _ => false,
            }
        }

        // ⋂ Events(parents) as a version vector: per-peer minimum.
        let mut causal_past = from.clone();
        for parents in entry_parents {
            let Some(parents_vv) = self.dag.try_frontiers_to_vv(parents)? else {
                return Ok(None);
            };
            causal_past.retain(|peer, end| {
                let bound = parents_vv.get(peer).copied().unwrap_or(0);
                *end = (*end).min(bound);
                *end > 0
            });
            if causal_past.is_empty() {
                break;
            }
        }

        // A shallow snapshot may retain changes that are concurrent with its
        // root (independent peer chains, for example), and `from` counts the
        // trimmed ops below the root. If `concurrent_old` would reach into
        // that trimmed history we cannot see which containers it touched, so
        // the decision has to stay with the DAG.
        if !self.dag.shallow_since_vv().is_empty() {
            let shallow_root_vv = self
                .dag
                .try_frontiers_to_vv(self.dag.shallow_since_frontiers())?
                .unwrap_or_else(|| self.dag.shallow_since_vv().to_vv());
            if !causal_past.includes_vv(&shallow_root_vv) {
                return Ok(None);
            }
        }

        let new_region = from.diff(to).forward;
        let new_containers = self.try_containers_in_spans(
            new_region
                .iter()
                .map(|(peer, span)| IdSpan::new(*peer, span.start, span.end)),
        )?;
        if new_containers.is_empty() {
            return Ok(Some(new_containers));
        }

        let all_new_are_registers = new_containers.iter().copied().all(is_register_container);

        let concurrent_old = causal_past.diff(from).forward;
        if concurrent_old.is_empty() {
            return Ok(Some(FxHashSet::default()));
        }

        // Threshold (> 8 peers): for small concurrent peer sets, scanning
        // `concurrent_old` avoids unnecessary `HistoryCache` reads when old and
        // new edits touch disjoint maps. Above 8 peers with verified history,
        // skip the O(|concurrent_old|) ChangeStore scan; when cold unparsed
        // blocks exist, fall through so corrupt cold history still fails closed.
        if all_new_are_registers
            && concurrent_old.len() > 8
            && !self.change_store.may_have_unparsed_bodies()
            && self.change_store.corrupt_block_error().is_ok()
        {
            return Ok(Some(new_containers));
        }

        let old_containers = self.try_containers_in_spans(
            concurrent_old
                .iter()
                .map(|(peer, span)| IdSpan::new(*peer, span.start, span.end)),
        )?;
        if old_containers.is_empty() {
            return Ok(Some(old_containers));
        }

        let harmless = all_new_are_registers
            || old_containers
                .iter()
                .filter(|idx| new_containers.contains(idx))
                .copied()
                .all(is_register_container);
        Ok(harmless.then_some(old_containers))
    }

    /// The latest critical version below `from ∩ to`: the greatest causally
    /// closed `V ⊆ from ∩ to` such that every op in `(from ∪ to) − V` is
    /// causally after every op in `V`. "Causally after" is measured in the
    /// ancestry the replay hands the diff calculators — a change's recorded
    /// deps plus the author's own earlier ops — which is exactly what a
    /// calculator trusting the base relies on. Unlike
    /// `dag::latest_single_head_critical_version` the result may be
    /// multi-head, which is what makes it usable on the criss-cross DAG that
    /// continuous two-peer sync produces — there every merge point has two
    /// heads, so the single-head descent walks to genesis and returns nothing.
    ///
    /// Method: start at the meet `min(from, to)` — the largest candidate — and
    /// lower it to a fixpoint. `V` is critical iff for every change of the
    /// region above it, the context of the change's first op above `V`
    /// covers `V` (the change's later ops only add to that context). Each
    /// violating change lowers `V` to the intersection with that context,
    /// which preserves every critical cut below `V`, so the fixpoint is the
    /// greatest critical version ≤ the meet (spec L13). Lowering cannot
    /// change a verdict already reached — a context that covered `V` covers
    /// the smaller one, and the violator covers the lowered `V` by
    /// construction — it only exposes the spans between the old and the new
    /// `V`, which go on a worklist; a change is examined once per lowering
    /// that moves its peer's cut into it. The scan is thus bounded by the
    /// replay it enables, which walks the same region and computes the same
    /// contexts, so it needs no budget of its own.
    #[cfg(test)]
    pub(crate) fn latest_critical_version_below_meet(
        &self,
        from: &VersionVector,
        to: &VersionVector,
        merged: &VersionVector,
    ) -> CriticalVersionSearch {
        self.try_latest_critical_version_below_meet(from, to, merged)
            .unwrap()
    }

    pub(crate) fn try_latest_critical_version_below_meet(
        &self,
        from: &VersionVector,
        to: &VersionVector,
        merged: &VersionVector,
    ) -> Result<CriticalVersionSearch, LoroError> {
        use CriticalVersionSearch::*;

        // An intersection of two causally closed sets is causally closed, so
        // `min(from, to)` is a version, and it is the meet of the two.
        let mut v = from.intersection(to);
        if v.is_empty() {
            return Ok(NoneBelowMeet);
        }

        let mut header_reader = self.change_store.header_reader();
        let mut pending: Vec<IdSpan> = v.diff_iter(merged).1.collect();
        while let Some(span) = pending.pop() {
            for (change_id, change_deps) in header_reader.try_iter_change_headers(span)? {
                // The context of the change's first op above `v`, as
                // `iter_from_replay_base_causally` computes it for the
                // replay: the recorded deps plus the same-peer prefix.
                let Some(mut ctx) = self.dag.try_frontiers_to_vv(&change_deps)? else {
                    // The deps reach below trimmed history; nothing can be
                    // proved from here.
                    return Ok(Unknown);
                };
                let cut = v.get(&change_id.peer).copied().unwrap_or(0);
                let first_above = change_id.counter.max(cut);
                ctx.extend_to_include_end_id(ID::new(change_id.peer, first_above));

                if !ctx.includes_vv(&v) {
                    let above = v.clone();
                    v.intersect_with(&ctx);
                    if v.is_empty() {
                        return Ok(NoneBelowMeet);
                    }
                    pending.extend(v.diff_iter(&above).1);
                }
            }
        }

        Ok(Found(v))
    }

    /// Iterates causally over all changes between the replay base (the meet
    /// from `find_meet_and_mode` when it is valid for the diff mode, else a
    /// critical version below it in the Eg-walker sense, see
    /// `docs/critical-version-spec.md`) and the merged version of `from`/`to`.
    ///
    /// Tht iterator will include a version vector when the change is applied
    ///
    /// returns: (replay_base, iterator)
    ///
    /// Note: the change returned by the iterator may include redundant ops at the beginning, you should trim it by yourself.
    /// You can trim it by the provided counter value. It should start with the counter.
    ///
    /// If frontiers are provided, it will be faster (because we don't need to calculate it from version vector
    ///
    /// The third item is `Some(containers)` when part of the new region is
    /// concurrent with `from` but the oplog proved the concurrency
    /// register-only (see [`OpLog::register_only_concurrency`]); the replay
    /// then starts at `from` in `ImportGreaterUpdates` mode. The set lists
    /// every container with an op in the concurrent old history: the diff
    /// calculator resolves those from history and treats them as "source not
    /// in op context", and may trust `from` as the base for everything else.
    // Production replays go through the fallible or filtered entry points.
    #[cfg(test)]
    pub(crate) fn iter_from_replay_base_causally(
        &self,
        from: &VersionVector,
        from_frontiers: &Frontiers,
        to: &VersionVector,
        to_frontiers: &Frontiers,
    ) -> (ReplayBase, impl Iterator<Item = ReplayChangeItem> + '_) {
        self.iter_from_replay_base_causally_filtered(from, from_frontiers, to, to_frontiers, None)
    }

    /// Filter unrelated changes before materializing their version vectors.
    pub(crate) fn iter_from_replay_base_causally_filtered(
        &self,
        from: &VersionVector,
        from_frontiers: &Frontiers,
        to: &VersionVector,
        to_frontiers: &Frontiers,
        container_filter: Option<ContainerIdx>,
    ) -> (ReplayBase, impl Iterator<Item = ReplayChangeItem> + '_) {
        let (base, iter) = self
            .try_iter_from_replay_base_causally_filtered(
                from,
                from_frontiers,
                to,
                to_frontiers,
                container_filter,
            )
            .unwrap();
        (base, iter.map(Result::unwrap))
    }

    pub(crate) fn try_iter_from_replay_base_causally(
        &self,
        from: &VersionVector,
        from_frontiers: &Frontiers,
        to: &VersionVector,
        to_frontiers: &Frontiers,
    ) -> Result<
        (
            ReplayBase,
            impl Iterator<Item = Result<ReplayChangeItem, LoroError>> + '_,
        ),
        LoroError,
    > {
        self.try_iter_from_replay_base_causally_filtered(
            from,
            from_frontiers,
            to,
            to_frontiers,
            None,
        )
    }

    /// `from` must be exactly the vv of `from_frontiers`: it can end up in the DAG as a node's
    /// vv, see `context/memory-analysis.md`.
    pub(crate) fn try_iter_from_replay_base_causally_filtered(
        &self,
        from: &VersionVector,
        from_frontiers: &Frontiers,
        to: &VersionVector,
        to_frontiers: &Frontiers,
        container_filter: Option<ContainerIdx>,
    ) -> Result<
        (
            ReplayBase,
            impl Iterator<Item = Result<ReplayChangeItem, LoroError>> + '_,
        ),
        LoroError,
    > {
        // `from` is written into `AppDagNode::vv` when the replay base is `from_frontiers`.
        // Resolve without `try_frontiers_to_vv`: that loads every ancestor into the DAG, and
        // the cold-import tests assert those nodes stay unloaded. A truncated or unloaded
        // block cannot be checked here; the read below returns that error.
        #[cfg(debug_assertions)]
        if let Some(resolved) = self.dag.debug_vv_of_frontiers(from_frontiers) {
            debug_assert!(
                from == &resolved,
                "`from` must be the version vector of `from_frontiers`: from={from:?} frontiers={from_frontiers:?} resolved={resolved:?}"
            );
        }
        let mut merged_vv = from.clone();
        merged_vv.merge(to);
        loro_common::debug!("to_frontiers={:?} vv={:?}", &to_frontiers, to);
        let mut concurrent_containers = None;
        let mut register_only_base = None;
        if to > from {
            // `to ⊇ from`, but some new ops may be concurrent with part of
            // `from`. The DAG walk must then assume the worst and retreat
            // to a critical version; with container knowledge we can often
            // prove the concurrency harmless and replay from `from`
            // without touching the DAG at all.
            if let Some(entry_parents) = self.uncovered_entry_parents(from, from_frontiers, to)? {
                if !entry_parents.is_empty() {
                    if let Some(containers) =
                        self.register_only_concurrency(from, to, &entry_parents)?
                    {
                        concurrent_containers = Some(containers);
                        register_only_base = Some(from_frontiers.clone());
                    }
                }
            }
        }

        let (meet, mut diff_mode) = if let Some(base) = register_only_base {
            (MeetAsBase::Valid(base), DiffMode::ImportGreaterUpdates)
        } else {
            self.dag
                .try_find_meet_and_mode(from_frontiers, to_frontiers)?
        };
        if diff_mode == DiffMode::Checkout && to > from {
            diff_mode = DiffMode::Import;
        }

        let shallow_since_vv = self.dag.shallow_since_vv().to_vv();
        let mut replay_base_is_critical = false;
        let mut replay_base_frontiers = match meet {
            MeetAsBase::Valid(meet) => meet,
            MeetAsBase::NeedsCriticalRetreat => {
                // Some event above the meet is concurrent with it. Retreat to
                // a critical version — the latest *multi-head* one when we
                // can find it, because the single-head descent is both a
                // whole-DAG walk and, on the criss-cross DAG that continuous
                // two-peer sync produces, doomed to return the empty version.
                let descend = || {
                    #[cfg(test)]
                    CRITICAL_BASE_FALLBACK_COUNT.with(|c| c.set(c.get() + 1));
                    self.dag
                        .try_latest_single_head_critical_version(from_frontiers, to_frontiers)
                };
                match self.try_latest_critical_version_below_meet(from, to, &merged_vv)? {
                    CriticalVersionSearch::Found(v) => {
                        // Only replay from the version whose criticality was
                        // proved. A shallow doc cannot replay from below its
                        // seed version, and a cut assembled from recorded
                        // deps plus the author's own prefix is causally
                        // closed only when those deps cover that prefix
                        // (spec axiom A6, which imported data is not checked
                        // against) — a version that fails to round-trip
                        // through frontiers is not one. Both are left to the
                        // descent, as before.
                        let f = self.dag.try_vv_to_frontiers(&v)?;
                        let seed = self
                            .dag
                            .try_frontiers_to_vv(self.dag.shallow_since_frontiers())?
                            .unwrap();
                        if v.includes_vv(&seed)
                            && self.dag.try_frontiers_to_vv(&f)?.as_ref() == Some(&v)
                        {
                            replay_base_is_critical = true;
                            f
                        } else {
                            descend()?
                        }
                    }
                    CriticalVersionSearch::NoneBelowMeet => {
                        // ∅ is trivially critical (spec D8b), and the
                        // single-head descent provably cannot find a better
                        // cut (spec L13(ii); under A6, where its ancestry
                        // coincides with the replay's) — skip its whole-DAG
                        // walk.
                        Frontiers::default()
                    }
                    CriticalVersionSearch::Unknown => descend()?,
                }
            }
        };

        // The caller already knows the vv of `from`. Resolving it again walks to the root on a
        // document that was just opened. Empty frontiers cost nothing to resolve, and keep a
        // zero counter in `from` from making the empty base look non-empty below.
        let mut replay_base_vv =
            if !from_frontiers.is_empty() && &replay_base_frontiers == from_frontiers {
                from.clone()
            } else {
                self.dag
                    .try_frontiers_to_vv(&replay_base_frontiers)?
                    .unwrap()
            };
        replay_base_is_critical |= replay_base_vv.is_empty();
        if !replay_base_is_critical && from > to && &replay_base_vv == to {
            // A retreat's target is critical when every retreated change
            // covers it: the entry check with the roles swapped (spec L14).
            replay_base_is_critical = self
                .uncovered_entry_parents(to, to_frontiers, from)?
                .is_some_and(|uncovered| uncovered.is_empty());
        }
        if !self.dag.shallow_since_vv().is_empty() {
            let shallow_root_vv = self
                .dag
                .try_frontiers_to_vv(self.dag.shallow_since_frontiers())?
                .unwrap_or_else(|| shallow_since_vv.clone());
            if !replay_base_vv.includes_vv(&shallow_root_vv) {
                // The replay base cannot point before the shallow root because
                // earlier ops are trimmed or baked into the root state.
                replay_base_frontiers = self.dag.shallow_since_frontiers().clone();
                replay_base_vv = shallow_root_vv;
                replay_base_is_critical = false;
            }
        }

        // Set after the shallow adjustment above: only then does `replay_base_vv` still
        // describe `from_frontiers`.
        let known_base =
            (&replay_base_frontiers == from_frontiers).then(|| replay_base_frontiers.clone());

        let target_cid = container_filter.and_then(|idx| self.arena.get_container_id(idx));

        // go from the replay base to merged_vv
        let diff = replay_base_vv.diff(&merged_vv).forward;
        let mut iter = crate::dag::DagCausalIter::try_new(&self.dag, replay_base_frontiers, diff)?;
        let mut node = iter.next();
        let mut cur_cnt = 0;
        let vv = Rc::new(RefCell::new(VersionVector::default()));
        let mut last_dag_node_start: Option<ID> = None;
        // A backwards checkout walks the changes being undone. Keeping every
        // discarded value in the parsed change cache defeats history packing.
        let mut cold = self.change_store.replay_reader();
        let stream_cold = diff_mode == DiffMode::Checkout || self.pack_policy.should_stream_cold();
        let mut read_change = move |id| {
            if stream_cold {
                cold(id)
            } else {
                self.change_store.get_change(id)
            }
        };
        Ok((
            ReplayBase {
                vv: replay_base_vv.clone(),
                diff_mode,
                is_critical: replay_base_is_critical,
                concurrent_containers,
            },
            std::iter::from_fn(move || {
                let result = (|| -> Result<_, LoroError> {
                    loop {
                        if let Some(inner) = &node {
                            let dag_node = inner.data.clone();
                            let peer = inner.data.peer;
                            let cnt = inner
                                .data
                                .cnt
                                .max(cur_cnt)
                                .max(replay_base_vv.get(&peer).copied().unwrap_or(0));
                            let dag_node_end = (inner.data.cnt + inner.data.len as Counter)
                                .min(merged_vv.get(&peer).copied().unwrap_or(0));
                            if let Some(target_cid) = &target_cid {
                                if let Some(block_end) =
                                    self.change_store.unparsed_block_skip_end_if_missing_cid(
                                        ID::new(peer, cnt),
                                        target_cid,
                                    )
                                {
                                    if block_end < dag_node_end {
                                        cur_cnt = block_end;
                                    } else {
                                        node = iter.next();
                                        cur_cnt = 0;
                                    }
                                    continue;
                                }
                            }
                            let change = match read_change(ID::new(peer, cnt)) {
                                Some(change) => change,
                                None => {
                                    self.check_history_parsable()?;
                                    panic!("DAG node must have a change");
                                }
                            };

                            if change.ctr_end() < dag_node_end {
                                cur_cnt = change.ctr_end();
                            } else {
                                node = iter.next();
                                cur_cnt = 0;
                            }

                            if container_filter
                                .is_some_and(|idx| !change.ops.iter().any(|op| op.container == idx))
                            {
                                continue;
                            }
                            let mut inner_vv = vv.borrow_mut();
                            let dag_start = ID::new(dag_node.peer, dag_node.cnt);
                            if last_dag_node_start != Some(dag_start) {
                                inner_vv.clear();
                                if known_base.as_ref() == Some(&dag_node.deps) {
                                    self.dag.seed_vv_of_deps(&dag_node, &replay_base_vv)?;
                                }
                                self.dag.try_ensure_vv_for(&dag_node)?;
                                inner_vv.extend_to_include_vv(dag_node.vv.get().unwrap().iter());
                                last_dag_node_start = Some(dag_start);
                            }
                            inner_vv.extend_to_include_end_id(change.id);

                            return Ok(Some((change, (cnt, dag_node_end), vv.clone())));
                        } else {
                            return Ok(None);
                        }
                    }
                })();
                match result {
                    Ok(item) => item.map(Ok),
                    Err(err) => {
                        node = None;
                        Some(Err(err))
                    }
                }
            }),
        ))
    }

    /// Iterate causally over all changes in `to_vv \ from_vv` (requires `to_vv >= from_vv`),
    /// yielding `(change, (start_counter, end_counter), vv)` where `vv` is the causal context
    /// at the start of `change`. Used by `DiffCalculator` to advance a cached concurrent-import
    /// tracker incrementally without re-walking history from a critical base.
    pub(crate) fn try_iter_changes_causally_in_span(
        &self,
        from_vv: &VersionVector,
        to_vv: &VersionVector,
    ) -> Result<impl Iterator<Item = Result<ReplayChangeItem, LoroError>> + '_, LoroError> {
        let diff = from_vv.diff(to_vv).forward;
        let mut iter = crate::dag::DagCausalIter::try_new(&self.dag, Frontiers::default(), diff)?;
        let mut node = iter.next();
        let mut cur_cnt = 0;
        let vv = Rc::new(RefCell::new(VersionVector::default()));
        let mut last_dag_node_start: Option<ID> = None;
        let mut cold = self.change_store.replay_reader();
        let stream_cold = self.pack_policy.should_stream_cold();
        let mut read_change = move |id| {
            if stream_cold {
                cold(id)
            } else {
                self.change_store.get_change(id)
            }
        };
        let from_vv = from_vv.clone();
        let to_vv = to_vv.clone();
        Ok(std::iter::from_fn(move || {
            let result = (|| -> Result<_, LoroError> {
                if let Some(inner) = &node {
                    let dag_node = inner.data.clone();
                    let peer = inner.data.peer;
                    let cnt = inner
                        .data
                        .cnt
                        .max(cur_cnt)
                        .max(from_vv.get(&peer).copied().unwrap_or(0));
                    let dag_node_end = (inner.data.cnt + inner.data.len as Counter)
                        .min(to_vv.get(&peer).copied().unwrap_or(0));
                    let change = match read_change(ID::new(peer, cnt)) {
                        Some(change) => change,
                        None => {
                            self.check_history_parsable()?;
                            panic!("DAG node must have a change");
                        }
                    };
                    if change.ctr_end() < dag_node_end {
                        cur_cnt = change.ctr_end();
                    } else {
                        node = iter.next();
                        cur_cnt = 0;
                    }
                    let mut inner_vv = vv.borrow_mut();
                    let dag_start = ID::new(dag_node.peer, dag_node.cnt);
                    if last_dag_node_start != Some(dag_start) {
                        inner_vv.clear();
                        self.dag.try_ensure_vv_for(&dag_node)?;
                        inner_vv.extend_to_include_vv(dag_node.vv.get().unwrap().iter());
                        last_dag_node_start = Some(dag_start);
                    }
                    inner_vv.extend_to_include_end_id(change.id);
                    return Ok(Some((change, (cnt, dag_node_end), vv.clone())));
                }
                Ok(None)
            })();
            match result {
                Ok(item) => item.map(Ok),
                Err(err) => {
                    node = None;
                    Some(Err(err))
                }
            }
        }))
    }

    pub fn len_changes(&self) -> usize {
        self.change_store.change_num()
    }

    pub fn diagnose_size(&self) -> SizeInfo {
        let mut total_changes = 0;
        let mut total_ops = 0;
        let mut total_atom_ops = 0;
        let total_dag_node = self.dag.total_parsed_dag_node();
        self.change_store.visit_all_changes(&mut |change| {
            total_changes += 1;
            total_ops += change.ops.len();
            total_atom_ops += change.atom_len();
        });

        println!("total changes: {}", total_changes);
        println!("total ops: {}", total_ops);
        println!("total atom ops: {}", total_atom_ops);
        println!("total dag node: {}", total_dag_node);
        SizeInfo {
            total_changes,
            total_ops,
            total_atom_ops,
            total_dag_node,
        }
    }

    pub(crate) fn iter_changes_peer_by_peer<'a>(
        &'a self,
        from: &VersionVector,
        to: &VersionVector,
    ) -> impl Iterator<Item = BlockChangeRef> + 'a {
        let spans: Vec<_> = from.diff_iter(to).1.collect();
        spans
            .into_iter()
            .flat_map(move |span| self.change_store.iter_changes(span))
    }

    pub fn get_timestamp_for_next_txn(&self) -> Timestamp {
        if self.configure.record_timestamp() {
            get_timestamp_now_txn()
        } else {
            0
        }
    }

    #[inline(never)]
    pub(crate) fn idlp_to_id(&self, id: loro_common::IdLp) -> Option<ID> {
        let change = self.change_store.get_change_by_lamport_lte(id)?;

        if change.lamport > id.lamport || change.lamport_end() <= id.lamport {
            return None;
        }

        Some(ID::new(
            change.id.peer,
            (id.lamport - change.lamport) as Counter + change.id.counter,
        ))
    }

    /// Whether `target` is strictly before `op_id` in `op_id`'s causal history.
    /// Earlier ops of `op_id`'s own DAG node are by the same peer, so the node's
    /// start version covers every other peer's part of its causal history.
    fn is_op_in_causal_history(&self, op_id: ID, target: ID) -> Result<bool, LoroError> {
        if target.peer == op_id.peer && target.counter < op_id.counter {
            return Ok(true);
        }
        let Some(node) = self.dag.try_get(op_id)? else {
            return Ok(false);
        };
        Ok(self.dag.try_ensure_vv_for(&node)?.includes_id(target))
    }

    /// After a history lookup returns `None`, fail if a corrupt block caused
    /// the miss; otherwise check the shallow root state (when history is trimmed).
    fn check_shallow_root_fallback(
        &self,
        in_shallow_root: impl FnOnce(&mut ContainerHistoryCache) -> bool,
    ) -> Result<bool, LoroError> {
        self.check_history_parsable()?;
        Ok(self.is_shallow() && self.with_history_cache(in_shallow_root))
    }

    pub(crate) fn has_tree_parent_refs_in_import_scope(&self) -> bool {
        self.import_rollback
            .as_ref()
            .is_some_and(|r| !r.tree_parent_refs.is_empty())
    }

    /// Run every op reference check of the open import rollback scope:
    /// [`Self::validate_style_end_anchors_in_import_scope`],
    /// [`Self::validate_movable_list_elem_refs_in_import_scope`] and
    /// [`Self::validate_tree_parent_refs_in_import_scope`].
    pub(crate) fn validate_op_refs_in_import_scope(&mut self) -> Result<(), LoroError> {
        self.validate_op_refs_in_import_scope_with_state(None)
    }

    /// Like [`Self::validate_op_refs_in_import_scope`], but optionally provides the
    /// live `DocState` and its exact `VersionVector` so sequential tree cycle checks
    /// can run in `O(depth)` without cold-replaying history cache. The state must be
    /// exactly at the version the import rollback scope began at.
    pub(crate) fn validate_op_refs_in_import_scope_with_state(
        &mut self,
        live_state: Option<(&mut DocState, &VersionVector)>,
    ) -> Result<(), LoroError> {
        self.validate_style_end_anchors_in_import_scope()?;
        self.validate_movable_list_elem_refs_in_import_scope()?;
        self.validate_tree_parent_refs_in_import_scope(live_state)
    }

    /// Reject the tree `Create`/`Move` ops inserted since the open import rollback scope
    /// began whose parent node was not created within the op's causal history, and the
    /// `Delete` ops whose target was not. Also reject placements under the target
    /// or one of its descendants at the time of the operation.
    ///
    /// Honest peers only create under, or move into, nodes they can see, and a node's id
    /// is the id of the op that created it. The state applies imported ops on the fast
    /// path without checking the parent, and the tree diff code assumes every parent
    /// exists, so an op naming an unknown parent used to panic while the doc held its
    /// locks. The rule looks only at the op's own causal history, never at the importing
    /// doc's current state, so every peer decides the same way on every import path.
    /// See `context/tree-parent-validation.md`.
    pub(crate) fn validate_tree_parent_refs_in_import_scope(
        &mut self,
        live_state: Option<(&mut DocState, &VersionVector)>,
    ) -> Result<(), LoroError> {
        let Some(rollback) = self.import_rollback.as_mut() else {
            return Ok(());
        };
        let refs = std::mem::take(&mut rollback.tree_parent_refs);
        // The live state stands for the history before this scope only when it is
        // exactly at the scope's start version.
        let start_vv = rollback.start_vv.clone();
        let live_state = live_state.filter(|(_, vv)| **vv == *start_vv);
        let mut overlay = live_state.map(|(state, vv)| LiveTreeOverlay {
            state,
            vv,
            trees: FxHashMap::default(),
        });
        // What a parent id resolves to does not depend on the op that names it.
        let mut parents: FxHashMap<TreeID, Option<ResolvedTreeParent>> = FxHashMap::default();
        // Nodes an op recorded earlier in this scope creates, moves or deletes.
        let mut touched: FxHashSet<(ContainerIdx, TreeID)> = FxHashSet::default();
        // Parents set by the earlier ops of the change being validated, and that change.
        let mut in_change: FxHashMap<(ContainerIdx, TreeID), TreeParentId> = FxHashMap::default();
        let mut current_change = None;
        for r in refs {
            if current_change != Some((r.op_id.peer, r.change_start)) {
                current_change = Some((r.op_id.peer, r.change_start));
                in_change.clear();
            }
            if r.check_exists {
                let parent = *parents
                    .entry(r.parent)
                    .or_insert_with(|| self.resolve_tree_parent(r.parent));
                if !self.is_visible_tree_parent(&r, parent)?
                    && !self.is_visible_tree_parent_by_target(&r)?
                {
                    let role = if r.is_delete {
                        "deletes node"
                    } else {
                        "names parent"
                    };
                    return Err(LoroError::DecodeError(
                        format!(
                            "Tree op {} {role} {}, which is not in the tree's causal history",
                            r.op_id, r.parent
                        )
                        .into_boxed_str(),
                    ));
                }
            }
            // A `Create` whose target is its own op id is usually a new node, but
            // history from before loro-dev/loro#468 can hold a node with that id made
            // by another op, children included. Only skip its cycle check when the
            // node is provably absent before the op: not in the live tree at the
            // scope's start version, and not touched by an earlier imported op.
            let known_new = r.is_fresh_create
                && matches!(r.new_parent, TreeParentId::Node(_))
                && !touched.contains(&(r.container, r.target))
                && overlay
                    .as_mut()
                    .is_some_and(|o| o.lacks_node(r.container, &r.target));
            touched.insert((r.container, r.target));
            // A change's ops come after everything in its deps in replay order, and
            // its earlier ops were each checked effective, so a parent an earlier op
            // of this change set is that node's parent as of this op. A walk through
            // such parents that ends at the root or the deleted root proves there is
            // no cycle, whatever the target's id; one that meets the target proves
            // one. Anything else is left to `validate_tree_edge`.
            let mut no_cycle = known_new;
            if let (TreeParentId::Node(parent), false) = (r.new_parent, known_new) {
                match walk_parents_set_in_change(&in_change, r.container, parent, r.target) {
                    Some(true) => return Err(tree_cycle_err(r.op_id)),
                    Some(false) => no_cycle = true,
                    None => {}
                }
            }
            self.validate_tree_edge(&r, no_cycle, overlay.as_mut())?;
            in_change.insert((r.container, r.target), r.new_parent);
        }

        Ok(())
    }

    /// Reject `r` if it places its target under itself or one of its descendants in
    /// the tree as of the op (its causal deps plus its author's earlier ops), and
    /// replay it into `overlay` while that tree's overlay still describes that version.
    fn validate_tree_edge(
        &self,
        r: &TreeParentRef,
        no_cycle: bool,
        overlay: Option<&mut LiveTreeOverlay<'_>>,
    ) -> Result<(), LoroError> {
        // `no_cycle`: the caller proved the edge safe (a node that did not exist before
        // the op has no descendants to close a cycle with, or a walk through parents
        // set earlier in the change). The op is still replayed into the overlay.
        let edge = match r.new_parent {
            // A delete's `new_parent` is `Deleted`, so only `Create`/`Move` get here.
            TreeParentId::Node(parent) if !(no_cycle && parent != r.target) => Some(parent),
            _ => None,
        };
        let cycle_err = || tree_cycle_err(r.op_id);
        if edge == Some(r.target) {
            return Err(cycle_err());
        }
        let mut overlay = overlay.filter(|o| o.is_open(r.container));
        if edge.is_none() && overlay.is_none() {
            return Ok(());
        }
        // Most ops of a change follow the previous one in the same DAG node; they need
        // neither the DAG lookup nor a version comparison. The shallow-root check is
        // not needed either: the chain starts at the live version, which covers it.
        if let Some(cyclic) = overlay.as_mut().and_then(|o| o.continue_run(r, edge)) {
            return if cyclic { Err(cycle_err()) } else { Ok(()) };
        }
        let node = self
            .dag
            .try_get(r.op_id)?
            .ok_or(LoroError::FrontiersNotFound(r.op_id))?;
        if let Some(cyclic) = overlay.as_mut().and_then(|o| o.extend_live(r, edge, &node)) {
            return if cyclic { Err(cycle_err()) } else { Ok(()) };
        }
        // The DAG node's dependencies plus the author's prefix include earlier ops
        // of this change and exclude concurrent moves already on this replica.
        let mut before = self.dag.try_ensure_vv_for(&node)?.to_vv();
        before.set_end(r.op_id);
        if edge.is_some()
            && !self
                .dag
                .shallow_since_vv()
                .iter()
                .all(|(peer, end)| before.get(peer).copied().unwrap_or(0) >= *end)
        {
            return Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion);
        }
        // Fast path: while the imported ops of this tree extend the live state in one
        // causal chain, the live `TreeState` plus the earlier imported ops is exactly
        // the author's tree, so the check walks it in `O(depth)` without building the
        // tree history index.
        if let Some(overlay) = overlay {
            if let Some(cyclic) = overlay.check_and_apply(r, edge, &before, &node) {
                return if cyclic { Err(cycle_err()) } else { Ok(()) };
            }
        }
        let Some(parent) = edge else {
            return Ok(());
        };
        if self.is_tree_edge_cyclic_in_history(r, parent, &node, &before)? {
            return Err(cycle_err());
        }
        Ok(())
    }

    fn is_tree_edge_cyclic_in_history(
        &self,
        r: &TreeParentRef,
        parent: TreeID,
        node: &AppDagNode,
        before: &VersionVector,
    ) -> Result<bool, LoroError> {
        let (container, op_id, child) = (r.container, r.op_id, r.target);
        self.with_history_cache(|h| -> Result<_, LoroError> {
            let importing = h.ensure_importing_caches_exist();
            self.check_history_parsable()?;
            let tree = importing
                .get(&container)
                .ok_or_else(|| LoroError::DecodeError("Missing tree operation history".into()))?;
            let cache = tree.checkout(self, before, || {
                node.lamport + (op_id.counter - node.cnt) as Lamport
            });
            Ok(cache.is_ancestor_of(&child, &TreeParentId::Node(parent)))
        })
    }

    /// The op that has the id of tree node `parent`, if it is an op on that node.
    fn resolve_tree_parent(&self, parent: TreeID) -> Option<ResolvedTreeParent> {
        let id = parent.id();
        let op = self.get_op_that_includes(id)?;
        let InnerContent::Tree(tree_op) = &op.content else {
            return None;
        };
        (tree_op.target() == parent).then_some(ResolvedTreeParent {
            id,
            container: op.container,
        })
    }

    fn is_visible_tree_parent(
        &self,
        r: &TreeParentRef,
        parent: Option<ResolvedTreeParent>,
    ) -> Result<bool, LoroError> {
        let Some(parent) = parent else {
            // History before a shallow root is trimmed; the root state still knows every
            // node that existed then, deleted ones included.
            return self.check_shallow_root_fallback(|h| {
                h.shallow_root_has_tree_node(r.container, r.parent)
            });
        };
        if parent.container != r.container {
            return Ok(false);
        }
        self.is_op_in_causal_history(r.op_id, parent.id)
    }

    /// Whether a `Create`/`Move` on node `r.parent` in the same tree is in the causal
    /// history of `r.op_id`. Covers nodes whose `Create` with their id is not in this
    /// doc's history: builds before loro-dev/loro#468 let `apply_diff` and undo
    /// re-create a node they had never seen under the diff's id, by an op with another
    /// id. Only reached when the lookup by id fails, so ordinary parent references
    /// avoid scanning all tree ops for a matching target.
    fn is_visible_tree_parent_by_target(&self, r: &TreeParentRef) -> Result<bool, LoroError> {
        let candidates: Vec<ID> = self.with_history_cache(|h| {
            h.ensure_importing_caches_exist()
                .get(&r.container)
                .map(|group| {
                    group
                        .ops()
                        .iter()
                        .filter(|(_, info)| {
                            info.value.target() == r.parent
                                && matches!(
                                    &*info.value,
                                    TreeOp::Create { .. } | TreeOp::Move { .. }
                                )
                        })
                        .map(|(idlp, info)| ID::new(idlp.peer, info.counter))
                        .collect()
                })
                .unwrap_or_default()
        });
        if candidates.is_empty() {
            return Ok(false);
        }
        if candidates
            .iter()
            .any(|id| id.peer == r.op_id.peer && id.counter < r.op_id.counter)
        {
            return Ok(true);
        }
        let Some(node) = self.dag.try_get(r.op_id)? else {
            return Ok(false);
        };
        let vv = self.dag.try_ensure_vv_for(&node)?;
        Ok(candidates.into_iter().any(|id| vv.includes_id(id)))
    }

    /// Reject the text `StyleEnd` ops inserted since the open import rollback scope
    /// began whose previous op (`id - 1`) is not a `StyleStart` in the same text.
    ///
    /// Honest peers always emit a mark as a `StyleStart` immediately followed by its
    /// `StyleEnd`, and the richtext diff calculator relies on it
    /// (`RichtextDiffCalculator::style_for_end_anchor`): a malformed update that broke
    /// it used to panic there while the doc held its locks (loro-dev/loro#1254).
    /// `insert_new_change` only records the ends that are not paired inside their own
    /// change, so this rarely reads the history.
    pub(crate) fn validate_style_end_anchors_in_import_scope(&mut self) -> Result<(), LoroError> {
        let Some(rollback) = self.import_rollback.as_mut() else {
            return Ok(());
        };
        let refs = std::mem::take(&mut rollback.style_end_refs);
        for r in refs {
            if !self.style_end_has_start(&r)? {
                return Err(LoroError::DecodeError(
                    format!(
                        "Text style end anchor {} is not preceded by a style start anchor \
                         in the same text",
                        r.op_id
                    )
                    .into_boxed_str(),
                ));
            }
        }

        Ok(())
    }

    fn style_end_has_start(&self, r: &StyleEndRef) -> Result<bool, LoroError> {
        if r.op_id.counter == 0 {
            return Ok(false);
        }
        let start_id = r.op_id.inc(-1);
        let Some(start_op) = self.get_op_that_includes(start_id) else {
            // History before a shallow root is trimmed; the diff calculator then
            // finds the style in the shallow root state.
            return self.check_shallow_root_fallback(|h| {
                h.find_text_style_end_in_shallow_root(r.container, start_id)
                    .is_some()
            });
        };
        Ok(start_op.container == r.container
            && matches!(
                start_op.content,
                InnerContent::List(list_op::InnerListOp::StyleStart { .. })
            ))
    }

    /// Reject the movable-list `Move`/`Set` ops inserted since the open import rollback
    /// scope began whose `elem_id` is not an element inserted into the same list within
    /// the op's causal history.
    ///
    /// Honest peers can only target elements they can see, and the movable-list diff
    /// calculator relies on it (`last_pos`/`last_value` lookups). The refs are recorded
    /// by `insert_new_change` while the scope is open, which covers directly imported
    /// changes, unlocked pending changes and every blob of an `import_batch`. See
    /// `context/movable-list-op-validation.md`.
    pub(crate) fn validate_movable_list_elem_refs_in_import_scope(
        &mut self,
    ) -> Result<(), LoroError> {
        let Some(rollback) = self.import_rollback.as_mut() else {
            return Ok(());
        };
        let refs = std::mem::take(&mut rollback.movable_list_refs);
        // Moves and sets keep hitting the same elements, and what an element id
        // resolves to does not depend on the op, so resolve each one once.
        let mut elems: FxHashMap<IdLp, Option<ResolvedElem>> = FxHashMap::default();
        for r in refs {
            let elem = *elems
                .entry(r.elem_id)
                .or_insert_with(|| self.resolve_movable_list_elem(r.elem_id));
            if !self.is_visible_movable_list_elem(&r, elem)? {
                return Err(LoroError::DecodeError(
                    format!(
                        "Movable list op {} targets element {}, which is not in the list's \
                         causal history",
                        r.op_id, r.elem_id
                    )
                    .into_boxed_str(),
                ));
            }
        }

        Ok(())
    }

    /// Where `elem_id`'s insert op lives, or `None` if its lamport is not in the stored
    /// history. The lookup searches both parsed and KV-only blocks of the peer, so
    /// `None` means the element never existed or was trimmed before a shallow root.
    fn resolve_movable_list_elem(&self, elem_id: IdLp) -> Option<ResolvedElem> {
        let change = self.change_store.get_change_by_lamport_lte(elem_id)?;
        if change.lamport_end() <= elem_id.lamport {
            return None;
        }
        let target = ID::new(
            change.id.peer,
            (elem_id.lamport - change.lamport) as Counter + change.id.counter,
        );
        let op = change.get_op_with_counter(target.counter)?;
        Some(ResolvedElem {
            target,
            container: op.container,
            is_insert: matches!(
                op.content,
                InnerContent::List(list_op::InnerListOp::Insert { .. })
            ),
        })
    }

    fn is_visible_movable_list_elem(
        &self,
        r: &MovableListElemRef,
        elem: Option<ResolvedElem>,
    ) -> Result<bool, LoroError> {
        let Some(elem) = elem else {
            // History before a shallow root is trimmed. An op after the root can
            // only see pre-root elements that are still alive at the root.
            let in_shallow = self.check_shallow_root_fallback(|h| {
                h.shallow_root_has_movable_list_elem(r.container, r.elem_id)
            })?;
            return Ok(r.elem_id.lamport < r.op_lamport && in_shallow);
        };
        if r.elem_id.lamport >= r.op_lamport || !elem.is_insert || elem.container != r.container {
            return Ok(false);
        }
        self.is_op_in_causal_history(r.op_id, elem.target)
    }

    /// NOTE: This may return a op that includes the given id, not necessarily start with the given id
    pub(crate) fn get_op_that_includes(&self, id: ID) -> Option<BlockOpRef> {
        let change = self.get_change_at(id)?;
        change.get_op_with_counter(id.counter)
    }

    pub(crate) fn split_span_based_on_deps(&self, id_span: IdSpan) -> Vec<(IdSpan, Frontiers)> {
        let peer = id_span.peer;
        let mut counter = id_span.counter.min();
        let span_end = id_span.counter.norm_end();
        let mut ans = Vec::new();

        while counter < span_end {
            let id = ID::new(peer, counter);
            let node = self.dag.get(id).unwrap();

            let f = if node.cnt == counter {
                node.deps.clone()
            } else if counter > 0 {
                id.inc(-1).into()
            } else {
                unreachable!()
            };

            let cur_end = node.cnt + node.len as Counter;
            let len = cur_end.min(span_end) - counter;
            ans.push((id.to_span(len as usize), f));
            counter += len;
        }

        ans
    }

    #[inline]
    pub fn compact_change_store(&mut self) {
        if !self.has_import_rollback() && !self.dag.has_pending_txn() {
            self.change_store
                .flush_and_compact_cache(self.dag.vv(), self.dag.frontiers(), true);
        }
    }

    #[inline]
    pub fn change_store_kv_size(&self) -> usize {
        self.change_store.kv_size()
    }

    pub fn encode_change_store(&self) -> bytes::Bytes {
        self.change_store
            .encode_all(self.dag.vv(), self.dag.frontiers())
    }

    pub(crate) fn encode_change_store_segments(&self) -> Vec<crate::kv_store::SnapshotSlice> {
        self.change_store.encode_segments(
            self.dag.vv(),
            self.dag.frontiers(),
            !self.has_import_rollback() && !self.dag.has_pending_txn(),
        )
    }

    pub fn check_dag_correctness(&self) {
        self.dag.check_dag_correctness();
    }

    pub fn shallow_since_vv(&self) -> &ImVersionVector {
        self.dag.shallow_since_vv()
    }

    pub fn shallow_since_frontiers(&self) -> &Frontiers {
        self.dag.shallow_since_frontiers()
    }

    pub fn is_shallow(&self) -> bool {
        !self.dag.shallow_since_vv().is_empty()
    }

    pub fn get_greatest_timestamp(&self, frontiers: &Frontiers) -> Timestamp {
        self.max_timestamp_of_frontiers(frontiers, true)
    }
}

#[derive(Debug)]
pub struct SizeInfo {
    pub total_changes: usize,
    pub total_ops: usize,
    pub total_atom_ops: usize,
    pub total_dag_node: usize,
}

pub(crate) fn convert_change_to_remote(
    arena: &SharedArena,
    change: &Change,
) -> Change<RemoteOp<'static>> {
    let mut ops = RleVec::new();
    for op in change.ops.iter() {
        ops.push(local_op_to_remote(arena, op));
    }

    Change {
        ops,
        id: change.id,
        deps: change.deps.clone(),
        lamport: change.lamport,
        timestamp: change.timestamp,
        commit_msg: change.commit_msg.clone(),
    }
}

pub(crate) fn local_op_to_remote(arena: &SharedArena, op: &crate::op::Op) -> RemoteOp<'static> {
    let container = arena.get_container_id(op.container).unwrap();
    let content = match &op.content {
        crate::op::InnerContent::List(list) => match list {
            list_op::InnerListOp::Insert { slice, pos } => match container.container_type() {
                loro_common::ContainerType::List | loro_common::ContainerType::MovableList => {
                    RawOpContent::List(list_op::ListOp::Insert {
                        slice: ListSlice::RawData(Cow::Owned(slice.as_slice().to_vec())),
                        pos: *pos as usize,
                    })
                }
                _ => unreachable!(),
            },
            list_op::InnerListOp::InsertText {
                slice,
                unicode_len: len,
                pos,
            } => match container.container_type() {
                loro_common::ContainerType::Text => RawOpContent::List(list_op::ListOp::Insert {
                    slice: ListSlice::RawStr {
                        unicode_len: *len as usize,
                        str: Cow::Owned(std::str::from_utf8(slice).unwrap().to_owned()),
                    },
                    pos: *pos as usize,
                }),
                _ => unreachable!(),
            },
            list_op::InnerListOp::Delete(del) => {
                RawOpContent::List(list_op::ListOp::Delete((*del).into()))
            }
            list_op::InnerListOp::StyleStart(style) => {
                RawOpContent::List(list_op::ListOp::StyleStart {
                    start: style.start,
                    end: style.end,
                    key: style.key.clone(),
                    value: style.value.clone(),
                    info: style.info,
                })
            }
            list_op::InnerListOp::StyleEnd => RawOpContent::List(list_op::ListOp::StyleEnd),
            list_op::InnerListOp::Move {
                from,
                elem_id: from_id,
                to,
            } => RawOpContent::List(list_op::ListOp::Move {
                from: *from,
                elem_id: *from_id,
                to: *to,
            }),
            list_op::InnerListOp::Set(set) => RawOpContent::List(list_op::ListOp::Set {
                elem_id: set.elem_id,
                value: set.value.clone(),
            }),
        },
        crate::op::InnerContent::Map(map) => RawOpContent::Map(crate::container::map::MapSet {
            key: map.key.clone(),
            value: map.value.clone(),
        }),
        crate::op::InnerContent::Tree(tree) => RawOpContent::Tree(tree.clone()),
        crate::op::InnerContent::Future(f) => match f {
            #[cfg(feature = "counter")]
            crate::op::FutureInnerContent::Counter(c) => RawOpContent::Counter(*c),
            FutureInnerContent::Unknown { prop, value } => crate::op::RawOpContent::Unknown {
                prop: *prop,
                value: (**value).clone(),
            },
        },
    };
    RemoteOp {
        container,
        content,
        counter: op.counter,
    }
}

pub(crate) fn get_timestamp_now_txn() -> Timestamp {
    (get_sys_timestamp() as Timestamp + 500) / 1000
}

#[cfg(test)]
mod tree_edge_tests {
    use super::*;
    use crate::{handler::HandlerTrait, LoroDoc};

    #[test]
    fn validate_parent_at_each_operation_in_one_change() {
        let doc = LoroDoc::new_auto_commit();
        let tree = doc.get_tree("tree");
        let top = tree.create(TreeParentId::Root).unwrap();
        let middle = tree.create(top.into()).unwrap();
        let bottom = tree.create(middle.into()).unwrap();
        let marker = tree.create(TreeParentId::Root).unwrap();
        tree.mov(middle, TreeParentId::Root).unwrap();
        let after = tree.create(TreeParentId::Root).unwrap();
        doc.commit_then_renew();

        // Probe the import journal against two prefixes of this valid history.
        let check_parent = |op_id| {
            let mut oplog = doc.oplog().lock();
            let mut state = doc.app_state().lock();
            oplog.begin_import_rollback();
            oplog
                .import_rollback
                .as_mut()
                .unwrap()
                .tree_parent_refs
                .push(TreeParentRef {
                    container: tree.idx(),
                    op_id,
                    parent: bottom,
                    target: top,
                    change_start: op_id.counter,
                    new_parent: TreeParentId::Node(bottom),
                    is_delete: false,
                    is_fresh_create: false,
                    check_exists: false,
                });
            let result = oplog.validate_op_refs_in_import_scope();
            oplog.rollback_import(&mut state);
            result
        };
        assert!(matches!(
            check_parent(marker.id()),
            Err(LoroError::DecodeError(message)) if message.contains("parent cycle")
        ));
        check_parent(after.id()).unwrap();
    }

    /// A doc with only map history imports its first tree: the live state holds no
    /// tree, so the checks walk the parents the change itself set, without building
    /// the tree history index; a cycle among them is still rejected.
    #[test]
    fn first_tree_in_a_non_empty_doc_is_checked_within_its_change() {
        let source = LoroDoc::new_auto_commit();
        source.set_peer_id(1).unwrap();
        for i in 0..500 {
            source.get_map("m").insert("k", i).unwrap();
        }
        source.commit_then_renew();
        let snapshot = source.export(crate::loro::ExportMode::Snapshot).unwrap();
        let from = source.oplog_vv();
        let tree = source.get_tree("tree");
        let root = tree.create(TreeParentId::Root).unwrap();
        let child = tree.create(root.into()).unwrap();
        let other = tree.create(TreeParentId::Root).unwrap();
        tree.mov(other, child.into()).unwrap();
        tree.create(other.into()).unwrap();
        source.commit_then_renew();
        let update = source
            .export(crate::loro::ExportMode::updates(&from))
            .unwrap();
        let no_index = |doc: &LoroDoc| {
            assert!(!doc
                .oplog()
                .lock()
                .with_history_cache(|h| h.has_importing_caches()));
        };

        let replica = LoroDoc::new_auto_commit();
        replica.import(&snapshot).unwrap();
        let _sub = replica.subscribe_root(std::sync::Arc::new(|_| {}));
        replica.import(&update).unwrap();
        no_index(&replica);
        assert_eq!(replica.get_deep_value(), source.get_deep_value());

        // Forged: `a` at the root, `b` under `a`, then `a` under `b`.
        let start = from.get(&1).copied().unwrap();
        let op = |i: i32, content: serde_json::Value| {
            serde_json::json!({"container": "cid:root-tree:Tree", "counter": start + i,
                "content": content})
        };
        let (a, b) = (format!("{start}@0"), format!("{}@0", start + 1));
        let json = serde_json::json!({
            "schema_version": 1, "start_version": {}, "peers": ["1"],
            "changes": [{"id": format!("{start}@0"), "timestamp": 0,
                "deps": [format!("{}@0", start - 1)], "lamport": start, "msg": null,
                "ops": [
                    op(0, serde_json::json!({"type": "create", "target": a, "parent": null,
                        "fractional_index": "80"})),
                    op(1, serde_json::json!({"type": "create", "target": b, "parent": a,
                        "fractional_index": "80"})),
                    op(2, serde_json::json!({"type": "move", "target": a, "parent": b,
                        "fractional_index": "80"})),
                ]}],
        })
        .to_string();
        let replica = LoroDoc::new_auto_commit();
        replica.import(&snapshot).unwrap();
        let before = replica.get_deep_value();
        let err = replica.import_json_updates(json).unwrap_err();
        assert!(matches!(err, LoroError::DecodeError(m) if m.contains("parent cycle")));
        no_index(&replica);
        assert_eq!(replica.get_deep_value(), before);
    }

    fn tree_doc_with_unrelated_history(peer: u64) -> LoroDoc {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(peer).unwrap();
        let map = doc.get_map("m");
        for i in 0..2_000 {
            map.insert("k", i).unwrap();
            if i % 100 == 0 {
                doc.commit_then_renew();
            }
        }
        let tree = doc.get_tree("tree");
        let a = tree.create(TreeParentId::Root).unwrap();
        tree.create(a.into()).unwrap();
        tree.create(TreeParentId::Root).unwrap();
        doc.commit_then_renew();
        doc
    }

    fn import_without_index(
        replica: &LoroDoc,
        source: &LoroDoc,
        edit: impl FnOnce(&crate::TreeHandler),
    ) -> Result<(), LoroError> {
        let from = source.oplog_vv();
        edit(&source.get_tree("tree"));
        source.commit_then_renew();
        let update = source
            .export(crate::loro::ExportMode::updates(&from))
            .unwrap();
        let result = replica.import(&update).map(|_| ());
        assert!(
            !replica
                .oplog()
                .lock()
                .with_history_cache(|h| h.has_importing_caches()),
            "a sequential tree import must not build the tree history index"
        );
        result
    }

    /// A change that creates a root folder, moves existing nodes into it and around
    /// it, deletes one and moves a node to the root is checked against the live
    /// state plus its earlier ops, without building the tree history index. A cycle
    /// among those ops is still rejected on that path.
    #[test]
    fn sequential_tree_import_checks_cycles_on_live_state() {
        let source = tree_doc_with_unrelated_history(1);
        let replica = LoroDoc::new_auto_commit();
        replica
            .import(&source.export(crate::loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        let _sub = replica.subscribe_root(std::sync::Arc::new(|_| {}));
        replica.get_tree("tree").get_value();
        let roots = source.get_tree("tree").roots();
        let (a, c) = (roots[0], roots[1]);
        let b = source.get_tree("tree").children(&a.into()).unwrap()[0];

        import_without_index(&replica, &source, |tree| {
            let folder = tree.create(TreeParentId::Root).unwrap();
            tree.mov(a, folder.into()).unwrap();
            tree.mov(c, b.into()).unwrap();
            tree.mov(b, TreeParentId::Root).unwrap();
            // Valid only because `b` left `a`'s subtree in this change.
            tree.mov(a, c.into()).unwrap();
            tree.delete(folder).unwrap();
        })
        .unwrap();
        assert_eq!(
            replica.get_deep_value(),
            source.get_deep_value(),
            "the replica follows the source"
        );
    }

    /// One forged change by peer 1 on top of `top (0) -> middle (1) -> bottom (2)`:
    /// `bottom` to the root, `top` under `bottom` (valid now), then `bottom` under
    /// `middle`, a cycle only through the second op (`middle` -> `top` -> `bottom`).
    /// The live-state path rejects it without building the tree history index, and
    /// accepts the change without its last op.
    #[test]
    fn cycle_through_an_earlier_op_of_the_change_is_rejected_on_live_state() {
        let source = LoroDoc::new_auto_commit();
        source.set_peer_id(1).unwrap();
        let tree = source.get_tree("tree");
        let top = tree.create(TreeParentId::Root).unwrap();
        let middle = tree.create(top.into()).unwrap();
        tree.create(middle.into()).unwrap();
        source.commit_then_renew();
        let snapshot = source.export(crate::loro::ExportMode::Snapshot).unwrap();
        let change = |moves: &[(u32, Option<u32>)]| {
            let ops: Vec<_> = moves
                .iter()
                .enumerate()
                .map(|(i, (target, parent))| {
                    serde_json::json!({
                        "container": "cid:root-tree:Tree",
                        "counter": 3 + i,
                        "content": {"type": "move", "target": format!("{target}@0"),
                            "parent": parent.map(|p| format!("{p}@0")),
                            "fractional_index": "80"},
                    })
                })
                .collect();
            serde_json::json!({
                "schema_version": 1, "start_version": {}, "peers": ["1"],
                "changes": [{"id": "3@0", "timestamp": 0, "deps": ["2@0"], "lamport": 3,
                    "msg": null, "ops": ops}],
            })
            .to_string()
        };
        let replica = || {
            let doc = LoroDoc::new_auto_commit();
            doc.import(&snapshot).unwrap();
            doc
        };
        let no_index = |doc: &LoroDoc| {
            assert!(!doc
                .oplog()
                .lock()
                .with_history_cache(|h| h.has_importing_caches()));
        };

        let doc = replica();
        let _sub = doc.subscribe_root(std::sync::Arc::new(|_| {}));
        let before = doc.get_deep_value();
        let err = doc
            .import_json_updates(change(&[(2, None), (0, Some(2)), (2, Some(1))]))
            .unwrap_err();
        assert!(matches!(err, LoroError::DecodeError(m) if m.contains("parent cycle")));
        no_index(&doc);
        assert_eq!(doc.get_deep_value(), before);

        let doc = replica();
        let _sub = doc.subscribe_root(std::sync::Arc::new(|_| {}));
        doc.import_json_updates(change(&[(2, None), (0, Some(2))]))
            .unwrap();
        no_index(&doc);
        let tree = doc.get_tree("tree");
        assert_eq!(
            tree.get_node_parent(&top),
            Some(TreeParentId::Node(TreeID::new(1, 2)))
        );
    }
}

#[cfg(test)]
mod visible_op_count_tests {
    use crate::{cursor::PosType, loro::ExportMode, LoroDoc};

    /// The cached `visible_op_count` (bumped incrementally for local ops, and
    /// the only value read in release builds where `can_lock_in_this_thread`
    /// returns false) must always equal a from-scratch recompute.
    #[test]
    fn cached_visible_op_count_matches_exact() {
        let doc = LoroDoc::new();
        let text = doc.get_text("text");
        let mut txn = doc.txn().unwrap();
        for i in 0..50 {
            text.insert_with_txn(&mut txn, i, "a", PosType::Unicode)
                .unwrap();
        }
        txn.commit().unwrap();
        {
            let oplog = doc.oplog().lock();
            assert_eq!(
                oplog.cached_visible_op_count(),
                oplog.visible_op_count_exact(),
                "after local edits"
            );
        }

        // Import keeps the cached count exact via full refresh; subsequent local
        // edits then increment from that exact base.
        let doc2 = LoroDoc::new();
        doc2.import(&doc.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let text2 = doc2.get_text("text");
        let mut txn2 = doc2.txn().unwrap();
        text2
            .insert_with_txn(&mut txn2, 0, "bbb", PosType::Unicode)
            .unwrap();
        txn2.commit().unwrap();
        {
            let oplog = doc2.oplog().lock();
            assert_eq!(
                oplog.cached_visible_op_count(),
                oplog.visible_op_count_exact(),
                "after import + local edits"
            );
        }
    }
}
