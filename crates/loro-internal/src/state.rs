pub mod container_tree;

use crate::sync::{AtomicU64, Mutex};
#[cfg(test)]
use std::cell::Cell;
use std::sync::{Arc, Weak};
use std::{borrow::Cow, io::Write, sync::atomic::Ordering};

use container_store::ContainerStore;
pub(crate) use container_store::DemoteResult;
#[cfg(test)]
pub(crate) use container_store::{
    cold_state_demotions_for_test, reset_cold_state_demotions_for_test,
};
use dead_containers_cache::{DeadContainersCache, ParentChainOutcome};
use enum_as_inner::EnumAsInner;
use enum_dispatch::enum_dispatch;
use loro_common::{ContainerID, LoroError, LoroResult, TreeID, ID};
use loro_common::{FxHashMap, FxHashSet};
use loro_delta::DeltaItem;
use smallvec::SmallVec;
use tracing::{info_span, instrument, warn};

use crate::{
    configure::{Configure, DefaultRandom, SecureRandomGenerator},
    container::{idx::ContainerIdx, tree::tree_op::TreeOp},
    cursor::{Cursor, PosType},
    delta::TreeExternalDiff,
    diff_calc::{DiffCalculator, DiffMode},
    event::{Diff, EventTriggerKind, Index, InternalContainerDiff, InternalDiff, KeptChange},
    handler::ValueOrHandler,
    id::PeerID,
    kv_store::SharedBlockCache,
    lock::{LoroLockGroup, LoroMutex},
    op::{Op, RawOp, RawOpContent},
    version::{Frontiers, VersionVector},
    ContainerDiff, ContainerType, DocDiff, InternalString, LoroDocInner, LoroValue, OpLog,
};

/// Implements the five unit-length B-tree element traits (`HasLength`, `Sliceable`,
/// `Mergeable`, `TryInsert`, `CanRemove`) for a leaf element of fixed RLE length 1.
macro_rules! impl_unit_btree_elem {
    ($ty:ty) => {
        impl ::generic_btree::rle::HasLength for $ty {
            fn rle_len(&self) -> usize {
                1
            }
        }

        impl ::generic_btree::rle::Sliceable for $ty {
            fn _slice(&self, range: ::std::ops::Range<usize>) -> Self {
                assert_eq!(range, 0..1);
                self.clone()
            }

            fn split(&mut self, _pos: usize) -> Self {
                unreachable!()
            }
        }

        impl ::generic_btree::rle::Mergeable for $ty {
            fn can_merge(&self, _rhs: &Self) -> bool {
                false
            }

            fn merge_right(&mut self, _rhs: &Self) {
                unreachable!()
            }

            fn merge_left(&mut self, _left: &Self) {
                unreachable!()
            }
        }

        impl ::generic_btree::rle::TryInsert for $ty {
            fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self> {
                Err(elem)
            }
        }

        impl ::generic_btree::rle::CanRemove for $ty {
            fn can_remove(&self) -> bool {
                false
            }
        }
    };
}
pub(crate) use impl_unit_btree_elem;

/// Implements `Add`, `AddAssign`, `Sub`, and `Sum` component-wise for an additive B-tree cache.
macro_rules! impl_additive_cache_ops {
    ($ty:ty { $($field:ident),+ $(,)? }) => {
        impl ::std::ops::Add for $ty {
            type Output = Self;
            #[inline]
            fn add(self, rhs: Self) -> Self::Output {
                Self { $($field: self.$field + rhs.$field),+ }
            }
        }
        impl ::std::ops::AddAssign for $ty {
            #[inline]
            fn add_assign(&mut self, rhs: Self) {
                *self = *self + rhs;
            }
        }
        impl ::std::ops::Sub for $ty {
            type Output = Self;
            #[inline]
            fn sub(self, rhs: Self) -> Self::Output {
                Self { $($field: self.$field - rhs.$field),+ }
            }
        }
        impl ::std::iter::Sum for $ty {
            fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
                iter.fold(Self::default(), |acc, x| acc + x)
            }
        }
    };
}
pub(crate) use impl_additive_cache_ops;

/// Implements `generic_btree::BTreeTrait` for either an additive-diff cache (`USE_DIFF = true`)
/// or a recomputed non-diff cache (`no_diff`, `USE_DIFF = false`).
macro_rules! impl_additive_btree_trait {
    ($trait_ty:ty, elem = $elem:ty, cache = $cache:ty, elem_cache = |$e:ident| $elem_cache:expr) => {
        impl ::generic_btree::BTreeTrait for $trait_ty {
            type Elem = $elem;
            type Cache = $cache;
            type CacheDiff = $cache;
            const USE_DIFF: bool = true;

            #[cfg_attr(not(target_arch = "wasm32"), inline(always))]
            #[cfg_attr(target_arch = "wasm32", inline)]
            fn calc_cache_internal(
                cache: &mut Self::Cache,
                caches: &[::generic_btree::Child<Self>],
            ) -> Self::CacheDiff {
                let mut new_cache = <$cache as Default>::default();
                for child in caches {
                    new_cache += child.cache;
                }
                let diff = new_cache - *cache;
                *cache = new_cache;
                diff
            }

            #[inline(always)]
            fn apply_cache_diff(cache: &mut Self::Cache, diff: &Self::CacheDiff) {
                *cache += *diff;
            }

            #[inline(always)]
            fn merge_cache_diff(diff1: &mut Self::CacheDiff, diff2: &Self::CacheDiff) {
                *diff1 += *diff2;
            }

            #[inline(always)]
            fn get_elem_cache($e: &Self::Elem) -> Self::Cache {
                $elem_cache
            }

            #[inline(always)]
            fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff {
                *cache
            }

            #[inline(always)]
            fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff {
                *cache_lhs - *cache_rhs
            }
        }
    };
    (no_diff $trait_ty:ty, elem = $elem:ty, cache = $cache:ty, elem_cache = |$e:ident| $elem_cache:expr, calc = |$cache_arg:ident, $caches_arg:ident| $calc:expr) => {
        impl ::generic_btree::BTreeTrait for $trait_ty {
            type Elem = $elem;
            type Cache = $cache;
            type CacheDiff = ();
            const USE_DIFF: bool = false;

            fn calc_cache_internal(
                $cache_arg: &mut Self::Cache,
                $caches_arg: &[::generic_btree::Child<Self>],
            ) -> Self::CacheDiff {
                $calc
            }

            fn apply_cache_diff(_cache: &mut Self::Cache, _diff: &Self::CacheDiff) {
                unreachable!()
            }

            fn merge_cache_diff(_diff1: &mut Self::CacheDiff, _diff2: &Self::CacheDiff) {}

            fn get_elem_cache($e: &Self::Elem) -> Self::Cache {
                $elem_cache
            }

            fn new_cache_to_diff(_cache: &Self::Cache) -> Self::CacheDiff {}

            fn sub_cache(_cache_lhs: &Self::Cache, _cache_rhs: &Self::Cache) -> Self::CacheDiff {}
        }
    };
}
pub(crate) use impl_additive_btree_trait;

pub(crate) mod analyzer;
pub(crate) mod container_store;
#[cfg(feature = "counter")]
mod counter_state;
mod dead_containers_cache;
pub(crate) use dead_containers_cache::Presence;
mod deep_value;
pub(crate) mod direct_import;
mod list_state;
mod map_state;
mod mergeable;
mod movable_list_state;
mod richtext_state;
pub(crate) mod snapshot_codec;
mod tree_state;
pub(crate) mod undo_log;
mod unknown_state;
mod value_decode;

pub(crate) use self::movable_list_state::{
    Element as MovableListElement, IndexType, MovableListState,
};
pub(crate) use container_store::GcStore;
pub(crate) use list_state::ListState;
pub use map_state::fx_map_at_exact_capacity;
pub(crate) use map_state::MapState;
pub(crate) use richtext_state::{redact_dead_style_values, RichtextState};
pub(crate) use tree_state::FiIfNotConfigured;
pub(crate) use tree_state::{
    FractionalIndexGenResult, FractionalIndexSetting, NodePosition, TreeState,
};
pub use tree_state::{TreeNode, TreeNodeWithChildren, TreeParentId};

use self::{container_store::ContainerWrapper, unknown_state::UnknownState};

#[cfg(feature = "counter")]
use self::counter_state::CounterState;

use super::{arena::SharedArena, event::InternalDocDiff};

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_IMPORT_STATE_APPLY: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_import_state_apply_for_test() {
    FAIL_NEXT_IMPORT_STATE_APPLY.with(|fail| fail.set(true));
}

/// Whether this import must fail before any container write.
///
/// The origin match does not clear the thread-local, matching `apply_diff`.
/// The thread-local is consumed only when it is set. Call this only when the
/// direct path is about to mutate; a skip must leave the flag for `apply_diff`.
#[cfg(test)]
pub(crate) fn take_import_apply_failpoint(origin: &str) -> bool {
    if origin == "__loro_fail_import_state_apply" {
        return true;
    }
    FAIL_NEXT_IMPORT_STATE_APPLY.with(|fail| {
        let should_fail = fail.get();
        if should_fail {
            fail.set(false);
        }
        should_fail
    })
}

#[cfg(not(test))]
pub(crate) fn take_import_apply_failpoint(_origin: &str) -> bool {
    false
}

pub use value_decode::{
    ColdCollectionKind, ColdMapEntryOffsets, ColdPostcard, ColdPostcardCursor, PostcardValueHeader,
};

/// Ephemeral shallow container value for read-only serialization.
///
/// Decoded `MapState` containers return [`Self::SharedMap`], sharing their interned
/// [`InternalString`] keys without copying key strings while preserving the exact
/// `FxHashMap` bucket order of [`MapState::get_value`]. Cold `Map`/`List`/`MovableList`
/// containers return [`Self::ColdPostcard`] so callers can stream directly from the
/// raw snapshot bytes without materializing `BTreeMap`/`FxHashMap`/`Vec<LoroValue>`.
#[derive(Debug, Clone)]
pub enum ContainerShallowValue {
    Value(LoroValue),
    SharedMap(Box<FxHashMap<InternalString, LoroValue>>),
    ColdPostcard(ColdPostcard),
}

impl ContainerShallowValue {
    /// Estimate payload/heap bytes held by this shallow value, stopping early
    /// once the estimate reaches or exceeds `cap`.
    pub fn estimated_bytes_capped(&self, cap: usize) -> usize {
        match self {
            Self::ColdPostcard(cold) => cold.encoded_len(),
            Self::Value(v) => v.estimated_heap_bytes_capped(cap),
            Self::SharedMap(map) => {
                let mut total = std::mem::size_of::<FxHashMap<InternalString, LoroValue>>()
                    .saturating_add(
                        map.len().saturating_mul(
                            std::mem::size_of::<(InternalString, LoroValue)>() + 16,
                        ),
                    );
                if total >= cap {
                    return total;
                }
                for (k, v) in map.iter() {
                    total = total
                        .saturating_add(k.len())
                        .saturating_add(v.estimated_heap_bytes_capped(cap.saturating_sub(total)));
                    if total >= cap {
                        return total;
                    }
                }
                total
            }
        }
    }
}

#[derive(Debug)]
pub enum SnapshotValue<'block, 'reader> {
    Text(&'block str),
    // Unlike cold text, resident values live for the entire walk.
    Overlay(&'reader ContainerID, &'reader ContainerShallowValue),
    Container(ContainerShallowValue),
}

/// Cached reads track dirty wrappers, including reads of a single container.
/// Only an incremental read can omit values already rendered by the caller.
pub enum SnapshotRead<'a> {
    Document,
    Container,
    Cached,
    Incremental {
        previous: &'a crate::kv_store::ReadCursor,
        /// Runs under the state lock. Never call user code here. A positive
        /// answer promises the caller will not request this value again.
        already_rendered: &'a dyn Fn(&ContainerID, &Arc<()>) -> bool,
    },
}

impl std::fmt::Debug for SnapshotRead<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Document => "Document",
            Self::Container => "Container",
            Self::Cached => "Cached",
            Self::Incremental { .. } => "Incremental",
        })
    }
}

/// A dirty container captured in [`SnapshotReader::overlay`]. By construction,
/// an omitted value (`AlreadyRendered`) always carries its read stamp.
pub(crate) enum OverlayEntry {
    Value {
        value: ContainerShallowValue,
        stamp: Option<Arc<()>>,
    },
    AlreadyRendered(Arc<()>),
}

/// A read-only view of state at one point in time. Any callbacks run after
/// releasing both the state lock and the local clone's KV lock.
pub struct SnapshotReader {
    epoch: Option<crate::kv_store::ReadRevision>,
    kv: crate::utils::kv_wrapper::KvWrapper,
    overlay: FxHashMap<ContainerID, OverlayEntry>,
    arena: SharedArena,
    config: Configure,
    peer: PeerID,
}

impl std::fmt::Debug for SnapshotReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotReader")
            .field("resident", &self.overlay.len())
            .finish_non_exhaustive()
    }
}

impl SnapshotReader {
    pub fn epoch(&self) -> Option<&crate::kv_store::ReadRevision> {
        self.epoch.as_ref()
    }
    /// Each stamp remains identical only while the overlay is unmodified.
    pub fn stamped_overrides(&self) -> impl Iterator<Item = (&ContainerID, &Arc<()>)> {
        self.overlay.iter().filter_map(|(id, entry)| match entry {
            OverlayEntry::Value { stamp: Some(s), .. } | OverlayEntry::AlreadyRendered(s) => {
                Some((id, s))
            }
            OverlayEntry::Value { stamp: None, .. } => None,
        })
    }
    pub fn with_value<'reader, R>(
        &'reader self,
        id: &ContainerID,
        visit: impl FnOnce(SnapshotValue<'_, 'reader>) -> R,
    ) -> LoroResult<R> {
        if let Some((id, entry)) = self.overlay.get_key_value(id) {
            return match entry {
                OverlayEntry::Value { value, .. } => Ok(visit(SnapshotValue::Overlay(id, value))),
                OverlayEntry::AlreadyRendered(_) => Err(LoroError::internal(
                    "snapshot requested an already rendered override",
                )),
            };
        }
        let Some(bytes) = self.kv.get(&id.to_bytes()) else {
            return Ok(visit(SnapshotValue::Container(
                ContainerShallowValue::Value(id.container_type().default_value()),
            )));
        };
        container_store::ContainerWrapper::with_cold_value(
            bytes,
            id,
            &self.arena,
            ContainerCreationContext {
                configure: &self.config,
                peer: self.peer,
            },
            visit,
        )
    }
}

fn visible_container_value_is_empty(kind: ContainerType, value: &LoroValue) -> bool {
    match kind {
        ContainerType::Text => value.as_string().is_some_and(|value| value.is_empty()),
        ContainerType::Map | ContainerType::List | ContainerType::MovableList => {
            value.is_empty_collection()
        }
        ContainerType::Tree => value.as_list().is_some_and(|value| value.is_empty()),
        #[cfg(feature = "counter")]
        ContainerType::Counter => false,
        ContainerType::Unknown(_) => false,
    }
}

fn visible_container_shallow_is_empty(kind: ContainerType, value: &ContainerShallowValue) -> bool {
    match value {
        ContainerShallowValue::Value(v) => visible_container_value_is_empty(kind, v),
        ContainerShallowValue::SharedMap(map) => map.is_empty(),
        ContainerShallowValue::ColdPostcard(cold) => cold.is_empty(),
    }
}

#[test]
fn small_commits_release_transaction_mark_capacity_after_a_large_batch() {
    let doc = crate::LoroDoc::new();
    doc.start_auto_commit();
    for index in 0..4096 {
        doc.get_map(format!("map-{index}"))
            .insert("value", index as i64)
            .unwrap();
    }
    let _ = doc.commit_then_renew();
    assert!(doc.state.lock().changed_idx_in_txn.capacity() >= 4096);
    doc.get_map("map-0").insert("value", 42).unwrap();
    let _ = doc.commit_then_renew();
    assert!(doc.state.lock().changed_idx_in_txn.capacity() <= 64);
    assert_eq!(doc.get_map("map-4095").get("value"), Some(4095.into()));
}

pub(crate) fn deleted_root_container_value_is_cleared(
    kind: ContainerType,
    value: &LoroValue,
) -> bool {
    match kind {
        #[cfg(feature = "counter")]
        ContainerType::Counter => value.as_double().is_some_and(|value| *value == 0.0),
        _ => visible_container_value_is_empty(kind, value),
    }
}

fn deleted_root_container_shallow_is_cleared(
    kind: ContainerType,
    value: &ContainerShallowValue,
) -> bool {
    match value {
        ContainerShallowValue::Value(v) => deleted_root_container_value_is_cleared(kind, v),
        ContainerShallowValue::SharedMap(map) => map.is_empty(),
        ContainerShallowValue::ColdPostcard(cold) => cold.is_empty(),
    }
}

/// Extract every child container referenced by a shallow container value (warm or cold).
///
/// When `parent_id` is `Some`, also resolves compact mergeable child markers in `Map`
/// containers. For `Tree` containers, extracts every visible node's `"meta"` container
/// iteratively without cloning tree nodes.
pub(crate) fn for_each_shallow_child_container(
    shallow: &ContainerShallowValue,
    kind: ContainerType,
    parent_id: Option<&ContainerID>,
    mut f: impl FnMut(ContainerID),
) -> LoroResult<()> {
    match shallow {
        ContainerShallowValue::ColdPostcard(cold) => {
            cold.for_each_child_container(parent_id, kind == ContainerType::Tree, f)
        }
        ContainerShallowValue::SharedMap(map) => {
            for (key, value) in map.iter() {
                visit_shallow_map_child(key.as_str(), value, parent_id, &mut f);
            }
            Ok(())
        }
        ContainerShallowValue::Value(value) => {
            match value {
                LoroValue::Map(map) => {
                    for (key, value) in map.iter() {
                        visit_shallow_map_child(key.as_str(), value, parent_id, &mut f);
                    }
                }
                LoroValue::List(list) if kind == ContainerType::Tree => {
                    let mut stack: Vec<&LoroValue> = list.iter().collect();
                    while let Some(node) = stack.pop() {
                        let map = node.as_map().unwrap();
                        let id = map.get("meta").unwrap().as_container().unwrap();
                        f(id.clone());
                        if let Some(children) = map.get("children").and_then(|v| v.as_list()) {
                            stack.extend(children.iter());
                        }
                    }
                }
                LoroValue::List(list) => {
                    for item in list.iter() {
                        if let LoroValue::Container(cid) = item {
                            f(cid.clone());
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }
}

#[derive(Debug, Default)]
struct ChangedIdxSet {
    first: Option<ContainerIdx>,
    rest: FxHashSet<ContainerIdx>,
}

impl ChangedIdxSet {
    #[inline]
    fn insert(&mut self, idx: ContainerIdx) {
        match self.first {
            None => self.first = Some(idx),
            Some(first) if first == idx => {}
            Some(_) => {
                self.rest.insert(idx);
            }
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    #[inline]
    fn clear(&mut self) {
        self.first = None;
        if !self.rest.is_empty() {
            self.rest.clear();
        }
    }

    #[inline]
    fn clear_shrinking(&mut self) {
        self.first = None;
        let cap = self.rest.capacity();
        if cap == 0 {
            return;
        }
        if cap > self.rest.len().saturating_mul(4).max(64) {
            self.rest = FxHashSet::default();
        } else if !self.rest.is_empty() {
            self.rest.clear();
        }
    }

    fn to_pinned_set(&self, extra_pinned: &FxHashSet<ContainerIdx>) -> FxHashSet<ContainerIdx> {
        let mut pinned = self.rest.clone();
        if let Some(first) = self.first {
            pinned.insert(first);
        }
        pinned.extend(extra_pinned.iter().copied());
        pinned
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.rest.capacity()
    }
}

/// The most restrictive missing edge determines recovery for the whole path.
/// Keep this order: a copied ancestor gives all descendants fresh identities.
/// A missing tree edge hides edits from apply, even below a mergeable marker.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Recovery {
    Live,
    Mergeable,
    Tree,
    Movable,
    Recreated,
}

impl Recovery {
    fn child(parent: ContainerType, mergeable: bool) -> Self {
        match parent {
            ContainerType::Tree => Self::Tree,
            ContainerType::MovableList => Self::Movable,
            _ if mergeable => Self::Mergeable,
            _ => Self::Recreated,
        }
    }

    pub(crate) fn keeps_state(self) -> bool {
        matches!(self, Self::Live | Self::Mergeable | Self::Tree)
    }
}

enum EventTarget {
    Visible(Vec<(ContainerID, Index)>),
    Hidden,
    OriginalOnly,
}

/// A history read keeps the actual edits alongside full revival events.
/// Undo selects between them after returning to the current document.
#[derive(Default, Clone, Copy)]
pub(crate) enum Recording {
    #[default]
    Events,
    /// For [`LoroDoc::diff`](crate::LoroDoc::diff): what events report, but net.
    Diff,
    Revert,
    History,
}

impl Recording {
    fn changes_only(&self) -> bool {
        !matches!(self, Self::Events | Self::Diff)
    }

    /// The diff is applied as new ops, so it must not have what happened only between the
    /// two versions: each revert would write those steps again, and the next one would
    /// have to go through them too.
    pub(crate) fn is_net(&self) -> bool {
        matches!(self, Self::Diff | Self::Revert)
    }

    fn retains(&self, recovery: Recovery, by_import: bool) -> bool {
        match recovery {
            Recovery::Live | Recovery::Mergeable | Recovery::Tree => true,
            Recovery::Recreated => false,
            Recovery::Movable => by_import || matches!(self, Self::History),
        }
    }
}

pub struct DocState {
    pub(super) peer: Arc<AtomicU64>,

    pub(super) frontiers: Frontiers,
    // pub(super) states: FxHashMap<ContainerIdx, State>,
    pub(super) store: ContainerStore,
    pub(super) arena: SharedArena,
    pub(crate) config: Configure,
    // resolve event stuff
    doc: Weak<LoroDocInner>,
    // txn related stuff
    in_txn: bool,
    /// The versions of the last run of moves of `frontiers` that changed
    /// nothing visible, so no event reported them: the state was at each of
    /// them, one after the other, with the same content. An import whose
    /// changes all lose (a concurrent move or map write that does not win) is
    /// such a move. A consumer that follows the state by its events (the undo
    /// manager) reads this to tell such a move from changes it missed
    /// ([`Self::moved_without_visible_change`]). At most
    /// [`UNREPORTED_MOVES`] versions; the oldest go first.
    unreported_moves: std::collections::VecDeque<Frontiers>,
    changed_idx_in_txn: ChangedIdxSet,

    // diff related stuff
    event_recorder: EventRecorder,
    /// Lock-free view of whether the owning `LoroDoc`'s `Observer` still has any
    /// active subscribers. `None` only for standalone unit-test `DocState`s.
    observer_activity: Option<crate::subscription::ObserverActivity>,

    dead_containers_cache: DeadContainersCache,
    alive_containers_cache: Option<AliveContainersCache>,
    /// Stack of active local rollback scopes (`budget_base_scope` and nested
    /// `apply_diff` / `revert_to` scopes). See [`Self::begin_local_rollback`].
    local_rollback_stack: Vec<LocalRollbackJournal>,
    /// Records what `apply_diff` changes so a rejected import can be undone
    /// without reading history; see [`Self::begin_import_undo`].
    import_undo: Option<undo_log::ImportUndoLog>,
}

/// What undoing a local transaction's ops by checkout cannot restore exactly,
/// recorded as the ops are applied. See `context/apply-diff-atomicity.md`.
struct LocalRollbackJournal {
    /// The `apply_diff` scope that began it.
    scope: u64,
    /// `StrArena` byte checkpoint captured at scope entry so rolled-back text inserts release
    /// their appended bytes instead of permanently bloating `arena_bytes`.
    str_checkpoint: crate::arena::StrArenaCheckpoint,
    /// Preserve any low bits that were invisible in the public value.
    #[cfg(feature = "counter")]
    counters: FxHashMap<ContainerIdx, crate::counter_sum::CounterSum>,
}

struct AliveContainersCache {
    frontiers: Frontiers,
    roots: Vec<ContainerIdx>,
    indices: Arc<FxHashSet<ContainerIdx>>,
}

/// Which containers an alive-container walk follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliveWalk {
    /// Containers reachable through the current value (`get_deep_value` view).
    Visible,
    /// `Visible` plus the meta maps of deleted tree nodes and everything they reach.
    ///
    /// Shallow/state-only export filters the root state with this set. A tree node deleted
    /// before the root can still be revived by a retained op: a node that is only dead because
    /// an ancestor was deleted can be moved out locally, and a peer's `Move` op revives even a
    /// directly deleted node (the local handler refuses that, and undo/`revert_to` allocate a
    /// new `TreeID`, but the tree CRDT applies such an op). The revived node keeps its old meta map,
    /// so that map must stay in the root state for the latest state and every checkout in the
    /// retained range. Map/list children deleted before the root cannot be re-attached (a
    /// re-insert creates a new container id) and are still dropped.
    Retention,
}

const ALIVE_CONTAINERS_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

fn estimated_alive_containers_cache_bytes(
    roots_capacity: usize,
    indices: &FxHashSet<ContainerIdx>,
) -> usize {
    // Hash-table control bytes and alignment are implementation details. A pointer of overhead per
    // entry is deliberately conservative, so retaining the cache cannot silently become another
    // form of full-state materialization on documents with very many small containers.
    roots_capacity
        .saturating_mul(std::mem::size_of::<ContainerIdx>())
        .saturating_add(
            indices
                .capacity()
                .saturating_mul(std::mem::size_of::<ContainerIdx>() + std::mem::size_of::<usize>()),
        )
}

impl std::fmt::Debug for DocState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocState")
            .field("peer", &self.peer)
            .finish()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ContainerCreationContext<'a> {
    #[allow(dead_code)]
    pub configure: &'a Configure,
    pub peer: PeerID,
}

pub(crate) struct DiffApplyContext<'a> {
    pub mode: DiffMode,
    pub doc: &'a Weak<LoroDocInner>,
}

pub(crate) trait FastStateSnapshot {
    fn encode_snapshot_fast<W: Write>(&mut self, w: W);
    fn decode_value(bytes: &[u8]) -> LoroResult<(LoroValue, &[u8])>;
    fn decode_snapshot_fast(
        idx: ContainerIdx,
        v: (LoroValue, &[u8]),
        ctx: ContainerCreationContext,
    ) -> LoroResult<Self>
    where
        Self: Sized;
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ApplyLocalOpReturn {
    pub deleted_containers: Vec<ContainerID>,
}

#[enum_dispatch]
pub(crate) trait ContainerState {
    fn container_idx(&self) -> ContainerIdx;

    fn is_state_empty(&self) -> bool;

    #[must_use]
    fn apply_diff_and_convert(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> Diff;

    /// Apply a state diff. Returns `Err` when the diff is malformed in a
    /// way that would corrupt the container (e.g. a `Retain`/`Insert` that
    /// overruns the current state). The error is propagated up to
    /// `doc.import` so the caller can observe the failure without the
    /// doc-state panicking inside a lock.
    fn apply_diff(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> LoroResult<()>;

    /// Validate a state diff before it is applied. Implementations should keep
    /// this check proportional to the diff size and must not mutate container
    /// state.
    fn validate_diff(&self, _diff: &InternalDiff) -> LoroResult<()> {
        Ok(())
    }

    fn apply_local_op(&mut self, raw_op: &RawOp, op: &Op) -> LoroResult<ApplyLocalOpReturn>;

    /// What undoes `diff` on this state, read before `diff` is applied. Costs
    /// about as much as the part of the state `diff` changes. See
    /// `state/undo_log.rs`.
    fn undo_record(&mut self, diff: &InternalDiff) -> undo_log::StateUndo;

    /// Undo a record from [`Self::undo_record`]. The diffs applied after its
    /// diff have been undone already, so the state is as it was right after it.
    fn apply_undo(&mut self, undo: undo_log::StateUndo);

    /// Called after the diff of [`Self::undo_record`] was applied, for states
    /// that record while applying.
    fn finish_undo_record(&mut self, _undo: &mut undo_log::StateUndo) {}

    /// Convert a state to a diff, such that an empty state will be transformed into the same as this state when it's applied.
    fn to_diff(&mut self, doc: &Weak<LoroDocInner>) -> Diff;

    fn get_value(&mut self) -> LoroValue;

    /// Get the index of the child container
    #[allow(unused)]
    fn get_child_index(&self, _id: &ContainerID) -> Option<Index> {
        None
    }

    #[allow(unused)]
    fn contains_child(&self, _id: &ContainerID) -> bool {
        false
    }

    #[allow(unused)]
    fn get_child_containers(&self) -> Vec<ContainerID> {
        Vec::new()
    }

    fn fork(&self, config: &Configure) -> Self;
}

macro_rules! forward_box_methods {
    () => {};
    (fn $name:ident(&self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?; $($rest:tt)*) => {
        fn $name(&self $(, $arg: $ty)*) $(-> $ret)? {
            self.as_ref().$name($($arg),*)
        }
        forward_box_methods!($($rest)*);
    };
    (fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?; $($rest:tt)*) => {
        fn $name(&mut self $(, $arg: $ty)*) $(-> $ret)? {
            self.as_mut().$name($($arg),*)
        }
        forward_box_methods!($($rest)*);
    };
}

impl<T: FastStateSnapshot> FastStateSnapshot for Box<T> {
    fn encode_snapshot_fast<W: Write>(&mut self, w: W) {
        self.as_mut().encode_snapshot_fast(w)
    }

    fn decode_value(bytes: &[u8]) -> LoroResult<(LoroValue, &[u8])> {
        T::decode_value(bytes)
    }

    fn decode_snapshot_fast(
        idx: ContainerIdx,
        v: (LoroValue, &[u8]),
        ctx: ContainerCreationContext,
    ) -> LoroResult<Self>
    where
        Self: Sized,
    {
        T::decode_snapshot_fast(idx, v, ctx).map(Box::new)
    }
}

impl<T: ContainerState> ContainerState for Box<T> {
    forward_box_methods! {
        fn container_idx(&self) -> ContainerIdx;
        fn is_state_empty(&self) -> bool;
        fn apply_diff_and_convert(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> Diff;
        fn apply_diff(&mut self, diff: InternalDiff, ctx: DiffApplyContext) -> LoroResult<()>;
        fn validate_diff(&self, diff: &InternalDiff) -> LoroResult<()>;
        fn apply_local_op(&mut self, raw_op: &RawOp, op: &Op) -> LoroResult<ApplyLocalOpReturn>;
        fn undo_record(&mut self, diff: &InternalDiff) -> undo_log::StateUndo;
        fn apply_undo(&mut self, undo: undo_log::StateUndo);
        fn finish_undo_record(&mut self, undo: &mut undo_log::StateUndo);
        fn to_diff(&mut self, doc: &Weak<LoroDocInner>) -> Diff;
        fn get_value(&mut self) -> LoroValue;
        fn get_child_index(&self, id: &ContainerID) -> Option<Index>;
        fn contains_child(&self, id: &ContainerID) -> bool;
        fn get_child_containers(&self) -> Vec<ContainerID>;
    }

    fn fork(&self, config: &Configure) -> Self {
        Box::new(self.as_ref().fork(config))
    }
}

#[allow(clippy::enum_variant_names)]
#[enum_dispatch(ContainerState)]
#[derive(EnumAsInner, Debug)]
pub enum State {
    ListState(Box<ListState>),
    MovableListState(Box<MovableListState>),
    MapState(Box<MapState>),
    RichtextState(Box<RichtextState>),
    TreeState(Box<TreeState>),
    #[cfg(feature = "counter")]
    CounterState(Box<counter_state::CounterState>),
    UnknownState(UnknownState),
}

macro_rules! impl_state_from_boxed {
    ($( $(#[$meta:meta])* $variant:ident ),+ $(,)?) => {
        $(
            $(#[$meta])*
            impl From<$variant> for State {
                fn from(s: $variant) -> Self {
                    Self::$variant(Box::new(s))
                }
            }
        )+
    };
}

impl_state_from_boxed!(
    ListState,
    RichtextState,
    MovableListState,
    MapState,
    TreeState,
    #[cfg(feature = "counter")]
    CounterState,
);

macro_rules! dispatch_state {
    ($self:expr, |$s:ident| $body:expr) => {
        match $self {
            State::ListState($s) => $body,
            State::MovableListState($s) => $body,
            State::MapState($s) => $body,
            State::RichtextState($s) => $body,
            State::TreeState($s) => $body,
            #[cfg(feature = "counter")]
            State::CounterState($s) => $body,
            State::UnknownState($s) => $body,
        }
    };
}

impl State {
    pub fn encode_snapshot_fast<W: Write>(&mut self, mut w: W) {
        dispatch_state!(self, |s| s.encode_snapshot_fast(&mut w))
    }

    pub fn fork(&self, config: &Configure) -> Self {
        ContainerState::fork(self, config)
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        let inner = dispatch_state!(self, |s| s.estimated_heap_bytes());
        std::mem::size_of::<Self>().saturating_add(inner)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        match self {
            State::TreeState(s) => s.reclaim_auxiliary_caches(),
            State::RichtextState(s) => s.reclaim_auxiliary_caches(),
            State::MovableListState(s) => s.reclaim_auxiliary_caches(),
            _ => {}
        }
    }
}

impl DocState {
    #[inline]
    pub fn new_arc(
        doc: Weak<LoroDocInner>,
        arena: SharedArena,
        config: Configure,
        lock_group: &LoroLockGroup,
    ) -> Arc<LoroMutex<Self>> {
        Self::new_arc_with_cache(
            doc,
            arena,
            config,
            lock_group,
            SharedBlockCache::default_per_doc(),
            None,
        )
    }

    fn from_parts(
        doc: Weak<LoroDocInner>,
        arena: SharedArena,
        config: Configure,
        peer: Arc<AtomicU64>,
        store: ContainerStore,
        frontiers: Frontiers,
        observer_activity: Option<crate::subscription::ObserverActivity>,
    ) -> Self {
        Self {
            peer,
            frontiers,
            store,
            arena,
            config,
            doc,
            in_txn: false,
            unreported_moves: Default::default(),
            changed_idx_in_txn: ChangedIdxSet::default(),
            event_recorder: Default::default(),
            observer_activity,
            dead_containers_cache: Default::default(),
            alive_containers_cache: None,
            local_rollback_stack: Vec::new(),
            import_undo: None,
        }
    }

    #[inline]
    pub(crate) fn new_arc_with_cache(
        doc: Weak<LoroDocInner>,
        arena: SharedArena,
        config: Configure,
        lock_group: &LoroLockGroup,
        block_cache: SharedBlockCache,
        observer_activity: Option<crate::subscription::ObserverActivity>,
    ) -> Arc<LoroMutex<Self>> {
        let peer = Arc::new(AtomicU64::new(DefaultRandom.next_u64()));
        // TODO: maybe we should switch to certain version in oplog?
        let store = ContainerStore::new_with_cache(
            arena.clone(),
            config.clone(),
            peer.clone(),
            block_cache,
        );
        Arc::new(lock_group.new_lock(
            Self::from_parts(
                doc,
                arena,
                config,
                peer,
                store,
                Frontiers::default(),
                observer_activity,
            ),
            crate::lock::LockKind::DocState,
        ))
    }

    pub fn fork_with_new_peer_id(
        &mut self,
        doc: Weak<LoroDocInner>,
        arena: SharedArena,
        config: Configure,
    ) -> Arc<Mutex<Self>> {
        let peer = Arc::new(AtomicU64::new(DefaultRandom.next_u64()));
        let store = self.store.fork(arena.clone(), peer.clone(), config.clone());
        Arc::new(Mutex::new(Self::from_parts(
            doc,
            arena,
            config,
            peer,
            store,
            self.frontiers.clone(),
            None,
        )))
    }

    pub fn start_recording(&mut self) {
        self.start_recording_with(Recording::Events);
    }

    pub(crate) fn start_recording_with(&mut self, mode: Recording) {
        self.event_recorder.explicit = Some(mode);
        if self.event_recorder.diff_start_version.is_none() {
            self.event_recorder.diff_start_version = Some(self.frontiers.clone());
        }
    }

    pub(crate) fn start_subscriber_recording(&mut self) {
        self.event_recorder.subscriber_recording = true;
        if self.event_recorder.diff_start_version.is_none() {
            self.event_recorder.diff_start_version = Some(self.frontiers.clone());
        }
    }

    #[inline(always)]
    fn observer_has_subscribers(&self) -> bool {
        self.observer_activity
            .as_ref()
            .is_none_or(crate::subscription::ObserverActivity::has_subscribers)
    }

    /// Reclaim subscriber-only recorder buffers once the document's observer has no
    /// remaining active subscriptions.
    #[inline]
    pub(crate) fn sync_subscriber_recording(&mut self) {
        if self.event_recorder.subscriber_recording && !self.observer_has_subscribers() {
            self.event_recorder.subscriber_recording = false;
            if self.event_recorder.explicit.is_none() {
                self.event_recorder = Default::default();
            }
        }
    }

    #[inline(always)]
    pub(crate) fn recording_flags(&self) -> RecordingFlags {
        RecordingFlags {
            explicit: self.event_recorder.explicit,
            subscriber: self.event_recorder.subscriber_recording && self.observer_has_subscribers(),
        }
    }

    #[inline]
    pub(crate) fn restore_recording_flags(&mut self, flags: RecordingFlags) {
        if let Some(mode) = flags.explicit {
            self.start_recording_with(mode);
        }
        if flags.subscriber {
            self.start_subscriber_recording();
        }
    }

    #[inline(always)]
    pub fn stop_and_clear_recording(&mut self) {
        self.event_recorder = Default::default();
    }

    #[inline(always)]
    pub fn is_recording(&self) -> bool {
        self.event_recorder.explicit.is_some()
            || (self.event_recorder.subscriber_recording && self.observer_has_subscribers())
    }

    pub fn refresh_peer_id(&mut self) {
        self.peer.store(
            DefaultRandom.next_u64(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Take all the diffs that are recorded and convert them to events.
    pub fn take_events(&mut self) -> Vec<DocDiff> {
        if !self.is_recording() {
            return vec![];
        }

        self.convert_current_batch_diff_into_event();
        std::mem::take(&mut self.event_recorder.events)
    }

    /// [`Self::take_events`] for events that will be delivered. It gives them their turns
    /// here, under the state lock, so that the turns follow the order of the changes.
    pub(crate) fn take_events_to_deliver(&mut self) -> Vec<DocDiff> {
        let mut events = self.take_events();
        if let Some(activity) = &self.observer_activity {
            for event in &mut events {
                activity.assign_turns(event);
            }
        }
        events
    }

    /// Record the next diff.
    /// Caller should call [pre_txn] before calling this.
    ///
    /// # Panic
    ///
    /// Panic when the diff cannot be merged with the previous diff.
    /// Caller should call [pre_txn] before calling this to avoid panic.
    ///
    /// `state_before`: the state's version before `diff` was applied.
    fn record_diff(&mut self, diff: InternalDocDiff, state_before: Frontiers) {
        if !self.is_recording() || diff.diff.is_empty() {
            return;
        }
        if self.event_recorder.diffs.is_empty() {
            self.event_recorder.batch_state_start = Some(state_before);
        }

        let Some(last_diff) = self.event_recorder.diffs.last_mut() else {
            self.event_recorder.diffs.push(diff.into_owned());
            return;
        };

        if last_diff.can_merge(&diff) {
            self.event_recorder.diffs.push(diff.into_owned());
            return;
        }

        panic!("should call pre_txn before record_diff")
    }

    /// This should be called when DocState is going to apply a transaction / a diff.
    fn pre_txn(&mut self, next_origin: InternalString, next_trigger: EventTriggerKind) {
        if !self.is_recording() {
            return;
        }

        let Some(last_diff) = self.event_recorder.diffs.last() else {
            return;
        };

        if last_diff.origin == next_origin && last_diff.by == next_trigger {
            return;
        }

        // current diff batch cannot merge with the incoming diff,
        // need to convert all the current diffs into event
        self.convert_current_batch_diff_into_event()
    }

    fn convert_current_batch_diff_into_event(&mut self) {
        let recorder = &mut self.event_recorder;
        if recorder.diffs.is_empty() {
            return;
        }

        let diffs = std::mem::take(&mut recorder.diffs);
        let start = recorder.diff_start_version.take().unwrap();
        recorder.diff_start_version = Some((*diffs.last().unwrap().new_version).to_owned());
        let state_start = recorder
            .batch_state_start
            .take()
            .unwrap_or_else(|| start.clone());
        let event = self.diffs_to_event(diffs, start, state_start);
        self.event_recorder.events.push(event);
    }

    /// Change the peer id of this doc state.
    /// It changes the peer id for the future txn on this AppState
    #[inline]
    pub fn set_peer_id(&mut self, peer: PeerID) {
        self.peer.store(peer, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn peer_id(&self) -> PeerID {
        self.peer.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// It's expected that diff only contains [`InternalDiff`]
    ///
    /// Returns `Err` if any container state rejects its diff as malformed
    /// (see `ContainerState::validate_diff`). Validation runs before mutating
    /// any container state, so a returned error leaves the doc-state view at
    /// the previous version.
    #[instrument(skip_all)]
    pub(crate) fn apply_diff(
        &mut self,
        mut diff: InternalDocDiff<'static>,
        diff_mode: DiffMode,
    ) -> LoroResult<()> {
        if self.in_txn {
            return Err(LoroError::TransactionError(
                "apply_diff should not be called in a transaction"
                    .to_string()
                    .into_boxed_str(),
            ));
        }

        let is_recording = self.is_recording();
        let Cow::Owned(mut diffs) = std::mem::take(&mut diff.diff) else {
            unreachable!()
        };
        self.validate_diff_batch(&diffs)?;
        #[cfg(test)]
        if diff.origin.as_str() == "__loro_fail_import_state_apply" {
            return Err(LoroError::internal("state apply failpoint"));
        }
        #[cfg(test)]
        if diff.by == EventTriggerKind::Import {
            let should_fail = FAIL_NEXT_IMPORT_STATE_APPLY.with(|fail| {
                let should_fail = fail.get();
                if should_fail {
                    fail.set(false);
                }
                should_fail
            });
            if should_fail {
                return Err(LoroError::internal("state apply failpoint"));
            }
        }
        // `diff_mode` here is the DIRECTION mode (`origin_diff_mode` from
        // `calc_diff_internal`), not the mode the calculators computed with:
        // Checkout means the transition may go backwards, which can revive any
        // container. Any checkout also clears it, even a forward one
        // (`attach`, `checkout_to_latest`): while the state was behind the
        // oplog, a container created later looked cut at its map or list
        // parent. Every other forward transition keeps the state at the
        // oplog's latest version, where only a tree or movable-list move can
        // revive a container (see `dead_containers_cache.rs`).
        if diff_mode == DiffMode::Checkout || diff.by == EventTriggerKind::Checkout {
            self.dead_containers_cache.clear();
        } else if diffs.iter().any(|d| {
            matches!(
                d.idx.get_type(),
                ContainerType::Tree | ContainerType::MovableList
            )
        }) {
            self.dead_containers_cache.clear_revivable();
        }
        self.pre_txn(diff.origin.clone(), diff.by);
        self.store.advance_access_epoch();

        // # Revival
        //
        // A Container, if it is deleted from its parent Container, will still exist
        // in the internal state of Loro;  whereas on the user side, a tree structure
        // is maintained following Events, and at this point, the corresponding state
        // is considered deleted.
        //
        // Sometimes, this "pseudo-dead" Container may be revived (for example, through
        // backtracking or parallel editing),  and the user side should receive an Event
        // that restores the consistency between the revived Container and the  internal
        // state of Loro. This Event is required to restore the pseudo-dead  Container
        // State to its current state on Loro, and we refer to this process as "revival".
        //
        // Revival occurs during the application of the internal diff, and this operation
        // is necessary when it needs to be converted into an external Event.
        //
        // We can utilize the output of the Diff to determine which child nodes should be revived.
        //
        // For nodes that are to be revived, we can disregard the Events output by their
        // round of apply_diff_and_convert,  and instead, directly convert their state into
        // an Event once their application is complete.
        //
        // Suppose A is revived and B is A's child, and B also needs to be revived; therefore,
        // we should process each level alternately.

        let by_import = diff.by == EventTriggerKind::Import;
        self.register_meta_parents_of_created_tree_nodes(&diffs);
        // We need to ensure diff is processed in order
        loro_common::compact_sort::sort_by_cached_key(&mut diffs, |diff| {
            self.arena.get_depth(diff.idx)
        });
        let mut to_revive_in_next_layer: FxHashSet<ContainerIdx> = FxHashSet::default();
        let mut to_revive_in_this_layer: FxHashSet<ContainerIdx> = FxHashSet::default();
        // A revived child that kept its identity reports full content to
        // subscribers. KeptChange records the actual edit for undo.
        let mut kept: FxHashSet<ContainerIdx> = FxHashSet::default();
        let mut last_depth = 0;
        let len = diffs.len();
        for mut diff in std::mem::replace(&mut diffs, Vec::with_capacity(len)) {
            let Some(depth) = self.arena.get_depth(diff.idx) else {
                warn!("{:?} is not in arena. It could be a dangling container that was deleted before the shallow start version.", self.arena.idx_to_id(diff.idx));
                continue;
            };
            let this_depth = depth.get();
            while this_depth > last_depth {
                // Clear `to_revive` when we are going to process a new level
                // so that we can process the revival of the next level
                let to_create = std::mem::take(&mut to_revive_in_this_layer);
                to_revive_in_this_layer = std::mem::take(&mut to_revive_in_next_layer);
                for new in to_create {
                    if let Some(d) =
                        self.revive_without_diff(new, &mut to_revive_in_this_layer, &mut kept)
                    {
                        diffs.push(d);
                    }
                }

                last_depth += 1;
            }

            let idx = diff.idx;
            let internal_diff = std::mem::take(&mut diff.diff);
            match &internal_diff {
                crate::event::DiffVariant::None => {
                    if is_recording {
                        let state = self.store.get_or_create_mut(diff.idx);
                        let extern_diff = state.to_diff(&self.doc);
                        // Like `revive_without_diff`: a kept container's full state is
                        // not a change, and neither is what it holds.
                        let is_kept = kept.contains(&idx);
                        trigger_on_new_container(
                            &extern_diff,
                            |cid| {
                                to_revive_in_next_layer.insert(cid);
                                if is_kept {
                                    kept.insert(cid);
                                }
                            },
                            &self.arena,
                        );
                        if is_kept {
                            diff.kept = Some(KeptChange::Unchanged);
                        }
                        diff.diff = extern_diff.into();
                    }
                }
                crate::event::DiffVariant::Internal(inner_diff) => {
                    self.ensure_containers_created_by_internal_diff(inner_diff);
                    let cid = self.arena.idx_to_id(idx).unwrap();
                    let undo_record = self
                        .import_undo
                        .is_some()
                        .then(|| self.store.get_or_create_mut(idx).undo_record(inner_diff));
                    let applied = info_span!("apply diff on", container_id = ?cid).in_scope(
                        || -> LoroResult<()> {
                            if self.in_txn {
                                self.changed_idx_in_txn.insert(idx);
                            }
                            let state = self.store.get_or_create_mut(idx);
                            if is_recording {
                                let is_revived =
                                    diff.bring_back || to_revive_in_this_layer.contains(&idx);
                                let is_kept = is_revived && kept.contains(&idx);
                                let ctx = DiffApplyContext {
                                    mode: diff.diff_mode,
                                    doc: &self.doc,
                                };
                                let internal_diff = internal_diff.into_internal().unwrap();
                                // Containers the actual change inserts are new to a doc that
                                // kept this container, so they are revived with full state.
                                let mut inserted: FxHashSet<ContainerIdx> = FxHashSet::default();
                                // process bring_back before apply
                                let external_diff = if is_kept {
                                    let change = state.apply_diff_and_convert(internal_diff, ctx);
                                    trigger_on_new_container(
                                        &change,
                                        |cid| {
                                            inserted.insert(cid);
                                        },
                                        &self.arena,
                                    );
                                    diff.kept = Some(KeptChange::from_diff(change));
                                    state.to_diff(&self.doc)
                                } else if is_revived {
                                    state.apply_diff(internal_diff, ctx)?;
                                    state.to_diff(&self.doc)
                                } else {
                                    state.apply_diff_and_convert(internal_diff, ctx)
                                };
                                let arena = &self.arena;
                                let recording = self.recording();
                                let changes_only = recording.changes_only();
                                // Public events carry full contents. Undo also needs the
                                // actual edits for children that keep their identities.
                                trigger_on_new_container(
                                    &external_diff,
                                    |cid| {
                                        let mergeable = is_mergeable(arena, cid);
                                        if changes_only && !is_revived && mergeable {
                                            // It keeps its state; its own diff (if any) is
                                            // its change.
                                            return;
                                        }
                                        to_revive_in_next_layer.insert(cid);
                                        let recovery = Recovery::child(idx.get_type(), mergeable);
                                        let retains = || recording.retains(recovery, by_import);
                                        let keeps_state = if is_revived {
                                            is_kept && (!inserted.contains(&cid) || retains())
                                        } else {
                                            mergeable || ((by_import || changes_only) && retains())
                                        };
                                        if keeps_state {
                                            kept.insert(cid);
                                        }
                                    },
                                    arena,
                                );
                                diff.diff = external_diff.into();
                            } else {
                                state.apply_diff(
                                    internal_diff.into_internal().unwrap(),
                                    DiffApplyContext {
                                        mode: diff.diff_mode,
                                        doc: &self.doc,
                                    },
                                )?;
                            }
                            Ok(())
                        },
                    );
                    if let Some(mut undo) = undo_record {
                        let state = self.store.get_or_create_mut(idx);
                        state.finish_undo_record(&mut undo);
                        if let Some(log) = &mut self.import_undo {
                            log.entries.push((idx, undo));
                        }
                    }
                    applied?;
                }
                crate::event::DiffVariant::External(_) => unreachable!(),
            }

            to_revive_in_this_layer.remove(&idx);
            if !diff.diff.is_empty() || matches!(diff.kept, Some(KeptChange::Changed(_))) {
                diffs.push(diff);
            }
        }

        // Revive the last several layers
        while !to_revive_in_this_layer.is_empty() || !to_revive_in_next_layer.is_empty() {
            let to_create = std::mem::take(&mut to_revive_in_this_layer);
            for new in to_create {
                if let Some(d) =
                    self.revive_without_diff(new, &mut to_revive_in_next_layer, &mut kept)
                {
                    diffs.push(d);
                }
            }

            to_revive_in_this_layer = std::mem::take(&mut to_revive_in_next_layer);
        }

        diff.diff = diffs.into();
        let new_frontiers = diff.new_version.clone().into_owned();
        let before = std::mem::replace(&mut self.frontiers, new_frontiers);
        if diff.diff.is_empty() {
            self.note_unreported_move(&before, &diff.new_version);
        }

        if self.is_recording() {
            self.record_diff(diff, before)
        }
        Ok(())
    }

    /// The state's version goes from `from` to `to`, and nothing visible
    /// changes: no event will say so. Extends the current run of such moves,
    /// or starts one.
    fn note_unreported_move(&mut self, from: &Frontiers, to: &Frontiers) {
        if from == to {
            return;
        }
        if self.unreported_moves.back() != Some(from) {
            self.unreported_moves.clear();
            self.unreported_moves.push_back(from.clone());
        }
        self.unreported_moves.push_back(to.clone());
        if self.unreported_moves.len() > UNREPORTED_MOVES {
            self.unreported_moves.pop_front();
        }
    }

    /// Whether the state went from the version `from` to the version `to`
    /// without a visible change: both are versions of the last run of moves
    /// that changed nothing ([`Self::unreported_moves`]), `to` the later one.
    /// The state had the same content at every version of the run, so there
    /// is nothing between two of them. A version that merely lies between two
    /// of them does not count: the state may never have been there (it was
    /// checked out past it), and its content may differ.
    pub(crate) fn moved_without_visible_change(&self, from: &Frontiers, to: &Frontiers) -> bool {
        let at = |v: &Frontiers| self.unreported_moves.iter().position(|x| x == v);
        matches!((at(from), at(to)), (Some(a), Some(b)) if a < b)
    }

    /// Registers the tree as the parent of the meta map of every node a tree diff in this batch
    /// (re)creates, before the batch is sorted by depth.
    ///
    /// Normally the node's `Create` op or the snapshot state registered it already. A node
    /// deleted before a shallow root and revived by a retained op has neither when the root state
    /// lacks its meta (blobs from exporters before loro-dev/loro#1119). Without a parent the meta
    /// has no depth: `ensure_container` panicked with "Parent is not registered", and the meta's
    /// own diff in the same batch was skipped as a dangling container.
    fn register_meta_parents_of_created_tree_nodes(&mut self, diffs: &[InternalContainerDiff]) {
        for diff in diffs {
            let crate::event::DiffVariant::Internal(InternalDiff::Tree(delta)) = &diff.diff else {
                continue;
            };
            for item in delta.diff.iter() {
                if matches!(item.action, crate::delta::TreeInternalDiff::Create { .. }) {
                    let meta_idx = self
                        .arena
                        .register_container(&item.target.associated_meta_container());
                    if self.arena.get_registered_parent(meta_idx).is_none() {
                        self.arena.set_parent(meta_idx, Some(diff.idx));
                    }
                }
            }
        }
    }

    /// Create store entries for every container this diff brings alive.
    ///
    /// Full snapshot export no longer walks the alive-container graph to discover containers
    /// that exist only as references inside another container's value (e.g. an empty child
    /// created by a remote peer, whose own container has no ops and therefore no diff). Such
    /// entries must be created when the reference is applied so the next flush persists them.
    fn ensure_containers_created_by_internal_diff(&mut self, diff: &InternalDiff) {
        let mut to_ensure: SmallVec<[ContainerID; 2]> = SmallVec::new();
        match diff {
            InternalDiff::ListRaw(delta) => {
                for item in delta.iter() {
                    if let loro_delta::DeltaItem::Replace { value, .. } = item {
                        if let Some(insert) = &value.0 {
                            match &insert.values {
                                either::Either::Left(values) => {
                                    for value in values.as_slice() {
                                        if let LoroValue::Container(c) = value {
                                            to_ensure.push(c.clone());
                                        }
                                    }
                                }
                                either::Either::Right(LoroValue::Container(c)) => {
                                    to_ensure.push(c.clone())
                                }
                                either::Either::Right(_) => {}
                            }
                        }
                    }
                }
            }
            InternalDiff::Map(delta) => {
                // Mergeable markers are deliberately not materialized here: the parent map's
                // marker is the single source of truth for an ensured-but-empty mergeable
                // child, and it resolves lazily via `does_container_exist`/`get_reachable`.
                for value in delta.updated.values() {
                    let Some(Some(value)) = value.as_ref().map(|v| v.value.as_ref()) else {
                        continue;
                    };
                    if let LoroValue::Container(c) = value {
                        to_ensure.push(c.clone());
                    }
                }
            }
            InternalDiff::Tree(delta) => {
                for item in delta.diff.iter() {
                    match item.action {
                        crate::delta::TreeInternalDiff::Create { .. } => {
                            to_ensure.push(item.target.associated_meta_container());
                        }
                        // It can be the first op on its node, see
                        // `context/tree-parent-validation.md`.
                        crate::delta::TreeInternalDiff::Move { .. } => {
                            let meta = item.target.associated_meta_container();
                            if !self.store.contains_id(&meta)
                                && self
                                    .arena
                                    .id_to_idx(&meta)
                                    .is_some_and(|idx| self.arena.get_depth(idx).is_some())
                            {
                                to_ensure.push(meta);
                            }
                        }
                        _ => {}
                    }
                }
            }
            InternalDiff::MovableList(delta) => {
                for elem in delta.elements.values() {
                    if let LoroValue::Container(c) = &elem.value {
                        to_ensure.push(c.clone());
                    }
                }
            }
            InternalDiff::RichtextRaw(_) => {}
            #[cfg(feature = "counter")]
            InternalDiff::Counter(_) => {}
            InternalDiff::Unknown => {}
        }

        for id in to_ensure {
            self.ensure_container(&id);
        }
    }

    /// Whether a forward import diff has to be recomputed in Checkout mode because a
    /// movable-list op targets an element this state no longer holds.
    /// See [`MovableListState::references_absent_elem`].
    pub(crate) fn needs_checkout_diff(&mut self, diffs: &[InternalContainerDiff]) -> bool {
        diffs.iter().any(|diff| {
            let crate::event::DiffVariant::Internal(InternalDiff::MovableList(delta)) = &diff.diff
            else {
                return false;
            };
            match self.store.get_container(diff.idx) {
                Some(State::MovableListState(state)) => state.references_absent_elem(delta),
                Some(_) => unreachable!("movable list diff for a non movable list container"),
                None => delta
                    .elements
                    .values()
                    .any(|elem| elem.pos.is_none() || elem.value_id.is_none()),
            }
        })
    }

    fn validate_diff_batch(&mut self, diffs: &[InternalContainerDiff]) -> LoroResult<()> {
        for diff in diffs {
            let crate::event::DiffVariant::Internal(internal_diff) = &diff.diff else {
                continue;
            };
            if let Some(state) = self.store.get_container(diff.idx) {
                state.validate_diff(internal_diff)?;
            } else {
                let state = create_state_(diff.idx, &self.config, self.peer_id());
                state.validate_diff(internal_diff)?;
            }
        }

        Ok(())
    }

    pub fn apply_local_op(&mut self, raw_op: &RawOp, op: &Op) -> LoroResult<()> {
        // set parent first, `MapContainer` will only be created for TreeID that does not contain
        self.set_container_parent_by_raw_op(raw_op);
        self.ensure_containers_created_by_op(op);
        let state = self.store.get_or_create_mut(op.container);
        if self.in_txn {
            self.changed_idx_in_txn.insert(op.container);
        }
        #[cfg(feature = "counter")]
        if let (Some(journal), State::CounterState(counter)) =
            (self.local_rollback_stack.last_mut(), &*state)
        {
            journal
                .counters
                .entry(op.container)
                .or_insert_with(|| counter.value().clone());
        }
        // A local move can take a node out of a deleted subtree. Movable-list
        // elements cannot be revived locally: a deleted one has no index.
        if let RawOpContent::Tree(tree_op) = &raw_op.content {
            if matches!(**tree_op, TreeOp::Move { .. }) {
                self.dead_containers_cache.clear_revivable();
            }
        }
        state.apply_local_op(raw_op, op)?;
        Ok(())
    }

    /// Start recording what [`Self::finish_local_rollback`] needs to undo the
    /// local ops applied from now on: the containers that get new state and the
    /// counters' values.
    ///
    /// Scopes can nest (for example, `apply_diff` inside a `MemoryBudget`
    /// base scope on the open transaction).
    pub(crate) fn begin_local_rollback(&mut self, scope: u64) {
        self.store.begin_created_journal();
        let str_checkpoint = self.arena.str_checkpoint();
        self.local_rollback_stack.push(LocalRollbackJournal {
            scope,
            str_checkpoint,
            #[cfg(feature = "counter")]
            counters: Default::default(),
        });
    }

    /// Stop recording for `scope`, keeping the ops and merging into any enclosing scope.
    pub(crate) fn end_local_rollback(&mut self, scope: u64) {
        if let Some(popped) = self.local_rollback_stack.pop_if(|j| j.scope == scope) {
            #[cfg(feature = "counter")]
            if let Some(parent) = self.local_rollback_stack.last_mut() {
                for (idx, value) in popped.counters {
                    parent.counters.entry(idx).or_insert(value);
                }
            }
            #[cfg(not(feature = "counter"))]
            let _ = popped;
            if self.local_rollback_stack.is_empty() {
                self.store.take_created_journal();
            } else {
                self.store.commit_top_created_journal();
            }
        }
    }

    /// The state of `idx`, created or loaded if needed (a reference-returning
    /// [`Self::with_state_mut`]).
    pub(crate) fn container_state_mut(&mut self, idx: ContainerIdx) -> &mut State {
        self.store.get_or_create_mut(idx)
    }

    /// Start recording an import undo log: until [`Self::take_import_undo`],
    /// `apply_diff` asks each container for the record that undoes its diff
    /// before applying it. See `state/undo_log.rs`.
    pub(crate) fn begin_import_undo(&mut self) {
        debug_assert!(self.import_undo.is_none(), "import undo logs do not nest");
        self.import_undo = Some(Default::default());
    }

    /// Stop recording; `None` if nothing was recording.
    pub(crate) fn take_import_undo(&mut self) -> Option<undo_log::ImportUndoLog> {
        self.import_undo.take()
    }

    /// Undo everything `log` recorded, newest first, and set the state's version
    /// back to `frontiers` (its version when recording began). Reads no
    /// history, so it cannot fail. Containers the import created keep their
    /// (emptied) entries: the caller removes them with the created journal,
    /// after this. Events of the undone changes are discarded.
    pub(crate) fn undo_import(&mut self, log: undo_log::ImportUndoLog, frontiers: Frontiers) {
        debug_assert!(self.import_undo.is_none());
        for (idx, undo) in log.entries.into_iter().rev() {
            self.store.get_or_create_mut(idx).apply_undo(undo);
        }
        self.frontiers = frontiers;
        self.dead_containers_cache.clear();
        self.alive_containers_cache = None;
        let _ = self.take_events();
    }

    pub(crate) fn clear_local_rollback_stack(&mut self) {
        self.local_rollback_stack.clear();
        self.clear_changed_idx_in_txn();
        self.store.clear_created_journals();
    }

    pub(crate) fn clear_changed_idx_in_txn(&mut self) {
        self.changed_idx_in_txn.clear_shrinking();
    }

    /// Takes the event recorder out, so that a state change the caller discards
    /// is not recorded; put it back with [`Self::restore_event_recorder`].
    pub(crate) fn take_event_recorder(&mut self) -> EventRecorder {
        std::mem::take(&mut self.event_recorder)
    }

    pub(crate) fn restore_event_recorder(&mut self, recorder: EventRecorder) {
        self.event_recorder = recorder;
    }

    /// Finish rolling back the local ops applied since
    /// [`Self::begin_local_rollback`], after the caller undid them by checking
    /// the state out at the version before them. `peer` and `start_counter` are
    /// the id of the first op. Restores what the checkout cannot:
    ///
    /// - containers that got state since (new or never loaded before) lose it,
    ///   so the store is the same as before, including which roots show up;
    /// - counters get their exact old values;
    /// - containers the ops created lose their parent link, since the next ops
    ///   reuse their ids (`SharedArena::forget_parents_of_discarded_ops`);
    /// - the liveness caches, which may hold answers for the state in between.
    pub(crate) fn finish_local_rollback(
        &mut self,
        scope: u64,
        peer: PeerID,
        start_counter: crate::id::Counter,
    ) {
        let created = self.store.take_created_journal();
        let journal = self.local_rollback_stack.pop();
        assert!(
            journal.as_ref().is_some_and(|j| j.scope == scope),
            "the journal of a rolled back apply_diff was replaced"
        );
        if let Some(journal) = journal {
            #[cfg(feature = "counter")]
            for (idx, value) in journal.counters {
                if let Some(State::CounterState(counter)) = self.store.get_container_mut(idx) {
                    counter.set_value(value);
                }
            }
            self.arena.rollback_str(journal.str_checkpoint);
        }
        self.store.remove_created(&created);
        self.arena
            .forget_parents_of_discarded_ops(peer, start_counter);
        self.dead_containers_cache.clear();
        self.alive_containers_cache = None;
    }

    pub(crate) fn start_txn(&mut self, origin: InternalString, trigger: EventTriggerKind) {
        self.pre_txn(origin, trigger);
        self.store.advance_access_epoch();
        self.in_txn = true;
    }

    pub(crate) fn abort_txn(&mut self) {
        self.in_txn = false;
    }

    /// Apply a rollback checkout diff while temporarily suspending `in_txn` and
    /// detaching `event_recorder` under an RAII guard, so unwinding never leaves
    /// `in_txn == false` or loses subscribers.
    pub(crate) fn apply_rollback_checkout_diff(
        &mut self,
        diff: InternalDocDiff<'static>,
        diff_mode: DiffMode,
    ) -> LoroResult<()> {
        struct TxnSuspendGuard<'a> {
            state: &'a mut DocState,
            recorder: Option<EventRecorder>,
        }
        impl Drop for TxnSuspendGuard<'_> {
            fn drop(&mut self) {
                if let Some(recorder) = self.recorder.take() {
                    self.state.restore_event_recorder(recorder);
                }
                self.state.in_txn = true;
            }
        }
        debug_assert!(self.in_txn);
        self.in_txn = false;
        let recorder = Some(self.take_event_recorder());
        let guard = TxnSuspendGuard {
            state: self,
            recorder,
        };
        guard.state.apply_diff(diff, diff_mode)
    }

    pub fn iter_and_decode_all(&mut self) -> impl Iterator<Item = &mut State> {
        self.store.iter_and_decode_all()
    }

    pub(crate) fn iter_all_containers_mut(
        &mut self,
    ) -> impl Iterator<Item = (ContainerIdx, &mut ContainerWrapper)> {
        self.store.iter_all_containers_mut()
    }

    pub fn does_container_exist(&mut self, id: &ContainerID) -> bool {
        // A container may exist even if not yet registered in the arena.
        // Check arena first, then fall back to KV presence in the store.
        let is_mergeable = id.is_mergeable();
        if id.is_root() && !is_mergeable {
            return true;
        }

        let registered = if is_mergeable {
            None
        } else {
            self.arena.id_to_idx(id)
        };
        if let Some(idx) = registered {
            if self.arena.get_depth(idx).is_some() {
                return true;
            }
        }

        if self.store.contains_id(id) {
            return true;
        }

        // Decided by the first lookup: another thread (e.g. creating a handler) may register
        // the container in between, without its parent.
        if !is_mergeable && registered.is_none() {
            // A document loaded from a snapshot parses its changes lazily, so a container that
            // an op created may not be registered yet.
            if let Some(idx) = self.arena.find_created_container(id) {
                if self.arena.get_depth(idx).is_some() {
                    return true;
                }
            }
        }

        // An ensured-but-empty mergeable child has no ops or KV state of its own yet;
        // the parent map's binary child ref is the source of truth for its existence.
        is_mergeable && self.get_reachable(id)
    }

    /// `txn_start`: the state's version when the transaction began. The
    /// transaction's ops have moved `frontiers` since.
    pub(crate) fn commit_txn(
        &mut self,
        txn_start: &Frontiers,
        new_frontiers: Frontiers,
        diff: Option<InternalDocDiff>,
    ) {
        self.in_txn = false;
        self.clear_local_rollback_stack();
        if diff.as_ref().is_none_or(|d| d.diff.is_empty()) {
            self.note_unreported_move(txn_start, &new_frontiers);
        }
        self.frontiers = new_frontiers;
        if let Some(diff) = diff {
            if self.is_recording() {
                self.record_diff(diff, txn_start.clone());
            }
        }
    }

    /// Ensure the container is created and will be encoded in the next `encode` call
    #[inline]
    pub(crate) fn ensure_container(&mut self, id: &ContainerID) -> ContainerIdx {
        self.store.ensure_container(id)
    }

    /// Ensure all alive containers are created in DocState and will be encoded in the next
    /// `encode` call, and return the alive set.
    ///
    /// Only shallow snapshot export needs this now (its `retain_keys` filter requires the alive
    /// set). The set is a *retention* set: it also contains the meta maps (and what they reach)
    /// of deleted tree nodes, because a later op can revive such a node with its old meta. See
    /// [`AliveWalk::Retention`]. Full snapshot export relies on the write-time invariant maintained by
    /// `ensure_containers_created_by_op` / `ensure_containers_created_by_internal_diff` instead
    /// of walking the graph.
    ///
    /// Returns arena indices rather than IDs so callers do not have to hold a second set of
    /// cloned container IDs; callers that need IDs map them through the arena.
    pub(crate) fn ensure_all_alive_containers(
        &mut self,
    ) -> LoroResult<Arc<FxHashSet<ContainerIdx>>> {
        let roots = self.existing_retention_roots();
        if !self.in_txn {
            if let Some(cache) = &self.alive_containers_cache {
                if cache.frontiers == self.frontiers && cache.roots == roots {
                    return Ok(cache.indices.clone());
                }
            }
        }
        // Do not hold the previous version's set while constructing its replacement.
        self.alive_containers_cache = None;

        let indices = Arc::new(
            self.get_all_alive_container_indices_from_roots(&roots, AliveWalk::Retention)?,
        );
        for idx in indices.iter() {
            let id = self.arena.get_container_id(*idx).unwrap();
            if !self.store.contains_id(&id) {
                self.store.ensure_container(&id);
            }
        }

        if !self.in_txn {
            // The walk can discover and ensure an empty mergeable child, which registers another
            // retention root without advancing the document version. Store the post-walk roots so
            // the next unchanged export can use the cache immediately.
            let roots = self.existing_retention_roots();
            if estimated_alive_containers_cache_bytes(roots.capacity(), &indices)
                <= ALIVE_CONTAINERS_CACHE_MAX_BYTES
            {
                self.alive_containers_cache = Some(AliveContainersCache {
                    frontiers: self.frontiers.clone(),
                    roots,
                    indices: indices.clone(),
                });
            }
        }

        Ok(indices)
    }

    pub(crate) fn get_value_by_idx(&mut self, container_idx: ContainerIdx) -> LoroValue {
        self.store
            .get_value(container_idx)
            .unwrap_or_else(|| container_idx.get_type().default_value())
    }

    pub(crate) fn get_map_value_by_key(
        &mut self,
        container_idx: ContainerIdx,
        key: &str,
    ) -> Option<LoroValue> {
        self.store.map_get(container_idx, key)
    }

    #[cfg(feature = "jsonpath")]
    pub(crate) fn with_map_value_by_key<R>(
        &mut self,
        container_idx: ContainerIdx,
        key: &str,
        f: impl FnOnce(&LoroValue) -> R,
    ) -> Option<R> {
        self.store
            .with_map_read(container_idx, |m| m.get(key).map(f))
            .flatten()
    }

    pub(crate) fn for_each_map_entry(
        &mut self,
        container_idx: ContainerIdx,
        f: impl FnMut(&str, &LoroValue),
    ) {
        let _ = self.store.with_map_read(container_idx, |m| m.for_each(f));
    }

    pub fn for_each_list_value(&mut self, container_idx: ContainerIdx, f: impl FnMut(&LoroValue)) {
        let _ = self.store.with_list_read(container_idx, |l| l.for_each(f));
    }

    pub(crate) fn get_map_len(&mut self, container_idx: ContainerIdx) -> usize {
        self.store
            .with_map_read(container_idx, |m| m.len())
            .unwrap_or(0)
    }

    pub(crate) fn get_map_keys(&mut self, container_idx: ContainerIdx) -> Vec<InternalString> {
        self.store
            .with_map_read(container_idx, |m| m.keys())
            .unwrap_or_default()
    }

    pub(crate) fn get_list_value_at(
        &mut self,
        container_idx: ContainerIdx,
        index: usize,
    ) -> Option<LoroValue> {
        self.store
            .with_list_read(container_idx, |l| l.get(index).cloned())
            .flatten()
    }

    pub(crate) fn get_list_len(&mut self, container_idx: ContainerIdx) -> usize {
        self.store
            .with_list_read(container_idx, |l| l.len())
            .unwrap_or(0)
    }

    #[cfg(feature = "jsonpath")]
    pub(crate) fn get_text_unicode_len(&mut self, container_idx: ContainerIdx) -> usize {
        self.get_text_len(container_idx, PosType::Unicode)
    }

    pub fn has_decoded_container_state(&mut self, container_idx: ContainerIdx) -> bool {
        self.store.has_decoded_state(container_idx)
    }

    /// Length of a text container in the given `pos_type`, taking a single
    /// `DocState` lock and a single container-store lookup without materializing
    /// full richtext state for Unicode/Utf16/Event/Bytes reads.
    pub(crate) fn get_text_len(&mut self, container_idx: ContainerIdx, pos_type: PosType) -> usize {
        self.store
            .with_container_for_read(container_idx, |c, ctx| {
                c.text_len(container_idx, ctx, pos_type)
            })
            .flatten()
            .unwrap_or(0)
    }

    /// Set the state of the container with the given container idx.
    /// This is only used for decode.
    ///
    /// # Panic
    ///
    /// If the state is not empty.
    pub(super) fn init_with_states_and_version(
        &mut self,
        frontiers: Frontiers,
        oplog: &OpLog,
        unknown_containers: Vec<ContainerIdx>,
        need_to_register_parent: bool,
        origin: InternalString,
    ) -> LoroResult<()> {
        self.pre_txn(Default::default(), EventTriggerKind::Import);
        self.store.advance_access_epoch();
        if need_to_register_parent {
            for state in self.store.iter_and_decode_all() {
                let idx = state.container_idx();
                let s = state;
                for child_id in s.get_child_containers() {
                    let child_idx = self.arena.register_container(&child_id);
                    self.arena.set_parent(child_idx, Some(idx));
                }
            }
        }

        if !unknown_containers.is_empty() {
            let stack_vv;
            let vv = if oplog.frontiers() == &frontiers {
                oplog.vv()
            } else {
                stack_vv = oplog.dag().frontiers_to_vv(&frontiers);
                stack_vv.as_ref().unwrap()
            };

            let (unknown_diffs, _diff_mode) = DiffCalculator::new(false).calc_diff_internal(
                oplog,
                &Default::default(),
                &Default::default(),
                vv,
                &frontiers,
                Some(&|idx| !idx.is_unknown() && unknown_containers.contains(&idx)),
            );
            self.apply_diff(
                InternalDocDiff {
                    origin: origin.clone(),
                    by: EventTriggerKind::Import,
                    diff: unknown_diffs.into(),
                    new_version: Cow::Owned(frontiers.clone()),
                    local_inverse: None,
                    undone_by: crate::undo::reply::replying_to(),
                },
                DiffMode::Checkout,
            )?;
        }

        if self.is_recording() {
            let diff: Vec<_> = self
                .store
                .iter_all_containers_mut()
                .map(|(idx, state)| InternalContainerDiff {
                    idx,
                    bring_back: false,
                    diff: state
                        .get_state_mut(
                            idx,
                            ContainerCreationContext {
                                configure: &self.config,
                                peer: self.peer.load(Ordering::Relaxed),
                            },
                        )
                        .to_diff(&self.doc)
                        .into(),
                    diff_mode: DiffMode::Checkout,
                    kept: None,
                })
                .collect();

            let before = self.frontiers.clone();
            self.record_diff(
                InternalDocDiff {
                    origin,
                    by: EventTriggerKind::Import,
                    diff: diff.into(),
                    new_version: Cow::Borrowed(&frontiers),
                    local_inverse: None,
                    undone_by: crate::undo::reply::replying_to(),
                },
                before,
            );
        }

        self.frontiers = frontiers;
        Ok(())
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline(always))]
    #[cfg_attr(target_arch = "wasm32", inline)]
    pub(crate) fn with_state<F, R>(&mut self, idx: ContainerIdx, f: F) -> R
    where
        F: FnOnce(&State) -> R,
    {
        let state = self.store.get_or_create_imm(idx);
        f(state)
    }

    #[cfg_attr(not(target_arch = "wasm32"), inline(always))]
    #[cfg_attr(target_arch = "wasm32", inline)]
    pub(crate) fn with_state_mut<F, R>(&mut self, idx: ContainerIdx, f: F) -> R
    where
        F: FnOnce(&mut State) -> R,
    {
        let state = self.store.get_or_create_mut(idx);
        f(state)
    }

    /// Fractional-index settings of decoded trees that differ from the default.
    /// They live in the tree states, so code that replaces those states (snapshot
    /// import, fork) reapplies them with [`Self::set_tree_fractional_index_settings`].
    pub(crate) fn tree_fractional_index_settings(
        &self,
    ) -> Vec<(ContainerIdx, FractionalIndexSetting)> {
        self.store.tree_fractional_index_settings()
    }

    pub(crate) fn set_tree_fractional_index_settings(
        &mut self,
        settings: &[(ContainerIdx, FractionalIndexSetting)],
    ) {
        for &(idx, setting) in settings {
            if let State::TreeState(tree) = self.store.get_or_create_mut(idx) {
                tree.set_fractional_index_setting(setting);
            }
        }
    }

    pub(crate) fn recording(&self) -> &Recording {
        self.event_recorder
            .explicit
            .as_ref()
            .unwrap_or(&Recording::Events)
    }

    /// The container's current state as a full-state diff, the shape revival events use.
    pub(crate) fn container_full_diff(&mut self, idx: ContainerIdx) -> Diff {
        let doc = self.doc.clone();
        self.store.get_or_create_mut(idx).to_diff(&doc)
    }

    pub(crate) fn is_container_state_empty(&mut self, idx: ContainerIdx) -> bool {
        self.store.get_or_create_mut(idx).is_state_empty()
    }

    /// The full state of each container in `roots`, and of the containers they hold,
    /// parents first, skipping empty ones. For the local event of a tree node moved
    /// back from the deleted tree (`TreeHandler::revive_for_apply_diff`).
    pub(crate) fn full_states_below(
        &mut self,
        roots: impl IntoIterator<Item = ContainerID>,
    ) -> Vec<(ContainerIdx, Diff)> {
        let mut stack: Vec<ContainerIdx> = roots
            .into_iter()
            .map(|id| self.arena.register_container(&id))
            .collect();
        stack.reverse();
        let mut seen = FxHashSet::default();
        let mut ans = Vec::new();
        while let Some(idx) = stack.pop() {
            if !seen.insert(idx) {
                continue;
            }
            let state = self.store.get_or_create_mut(idx);
            if state.is_state_empty() {
                continue;
            }
            let diff = state.to_diff(&self.doc);
            let mut children = Vec::new();
            trigger_on_new_container(&diff, |c| children.push(c), &self.arena);
            stack.extend(children.into_iter().rev());
            ans.push((idx, diff));
        }
        ans
    }

    /// Revives a container that has no diff of its own in this batch: its event is its full
    /// state. Children it holds are queued into `to_revive`; if it kept its state, they did too.
    fn revive_without_diff(
        &mut self,
        idx: ContainerIdx,
        to_revive: &mut FxHashSet<ContainerIdx>,
        kept: &mut FxHashSet<ContainerIdx>,
    ) -> Option<InternalContainerDiff> {
        let state = self.store.get_or_create_mut(idx);
        if state.is_state_empty() {
            return None;
        }

        let is_kept = kept.contains(&idx);
        let external_diff = state.to_diff(&self.doc);
        trigger_on_new_container(
            &external_diff,
            |cid| {
                to_revive.insert(cid);
                if is_kept {
                    kept.insert(cid);
                }
            },
            &self.arena,
        );

        Some(InternalContainerDiff {
            idx,
            bring_back: true,
            diff: external_diff.into(),
            diff_mode: DiffMode::Checkout,
            kept: is_kept.then_some(KeptChange::Unchanged),
        })
    }

    pub(super) fn is_in_txn(&self) -> bool {
        self.in_txn
    }

    pub fn can_import_snapshot(&self) -> bool {
        !self.in_txn && self.arena.can_import_snapshot() && self.store.can_import_snapshot()
    }

    pub(crate) fn reset_to_empty_for_failed_snapshot_import(&mut self) {
        let was_recording = self.recording_flags();
        self.frontiers = Frontiers::default();
        self.store = self.store.new_empty_same_backend(
            self.arena.clone(),
            self.config.clone(),
            self.peer.clone(),
        );
        self.in_txn = false;
        self.local_rollback_stack.clear();
        self.changed_idx_in_txn.clear();
        self.event_recorder = Default::default();
        self.restore_recording_flags(was_recording);
        self.dead_containers_cache = Default::default();
        self.alive_containers_cache = None;
    }

    pub fn get_value(&mut self) -> LoroValue {
        let roots = self.preferred_root_containers();
        let ans: loro_common::LoroMapValue = roots
            .into_iter()
            .map(|idx| {
                let id = self.arena.idx_to_id(idx).unwrap();
                let ContainerID::Root {
                    name,
                    container_type: _,
                } = &id
                else {
                    unreachable!()
                };
                (name.to_string(), LoroValue::Container(id))
            })
            .collect();
        LoroValue::Map(ans)
    }

    pub(super) fn for_each_visible_root<T>(
        &mut self,
        init: impl FnOnce(usize) -> T,
        mut include_root: impl FnMut(&str, ContainerIdx) -> LoroResult<bool>,
        mut f: impl FnMut(
            &mut Self,
            &mut T,
            InternalString,
            ContainerIdx,
            ContainerID,
            Option<ContainerShallowValue>,
        ),
    ) -> LoroResult<T> {
        let roots = self.try_preferred_root_containers()?;
        let mut acc = init(roots.len());
        let binding = self.config.deleted_root_containers.clone();
        let deleted_root_container = binding.lock();
        let should_hide_empty = self
            .config
            .hide_empty_root_containers
            .load(Ordering::Relaxed);
        for root_idx in roots {
            let id = self
                .arena
                .idx_to_id(root_idx)
                .ok_or_else(|| LoroError::DecodeError("Missing container ID".into()))?;
            let ContainerID::Root { name, .. } = &id else {
                unreachable!()
            };
            if !include_root(name.as_str(), root_idx)? {
                continue;
            }
            let name = name.clone();
            let is_deleted = deleted_root_container.contains(&id);
            let shallow = if should_hide_empty || is_deleted {
                let kind = root_idx.get_type();
                let s = self
                    .store
                    .try_get_shallow_value_shared_ephemeral(root_idx)?
                    .unwrap_or_else(|| ContainerShallowValue::Value(kind.default_value()));
                if (should_hide_empty && visible_container_shallow_is_empty(kind, &s))
                    || (is_deleted && deleted_root_container_shallow_is_cleared(kind, &s))
                {
                    continue;
                }
                Some(s)
            } else {
                None
            };
            f(self, &mut acc, name, root_idx, id, shallow);
        }
        Ok(acc)
    }

    pub fn get_deep_value(&mut self) -> LoroValue {
        let ans: FxHashMap<String, LoroValue> = self
            .for_each_visible_root(
                |len| FxHashMap::with_capacity_and_hasher(len, Default::default()),
                |_, _| Ok(true),
                |this, ans, name, root_idx, _id, shallow| {
                    drop(shallow);
                    let v = this.get_container_deep_value(root_idx);
                    ans.insert(name.to_string(), v);
                },
            )
            .unwrap();
        LoroValue::Map(ans.into())
    }

    /// Returns visible root containers along with an optional preloaded shallow value
    /// (loaded only when visibility filtering required inspecting the root's contents).
    /// Callers that stream one root at a time can avoid holding every cold root payload
    /// decompressed simultaneously.
    #[allow(clippy::type_complexity)]
    pub fn visible_root_containers(
        &mut self,
    ) -> LoroResult<
        Vec<(
            InternalString,
            ContainerIdx,
            ContainerID,
            Option<ContainerShallowValue>,
        )>,
    > {
        self.for_each_visible_root(
            Vec::with_capacity,
            |_, _| Ok(true),
            |_, visible, name, root_idx, id, shallow| {
                visible.push((name, root_idx, id, shallow));
            },
        )
    }

    /// Get the shallow value of `idx` without retaining a decoded entry in `value_cache`,
    /// sharing interned keys for decoded `Map` containers without copying key strings onto the heap.
    pub fn try_get_container_shallow_value_shared_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<ContainerShallowValue> {
        Ok(self
            .store
            .try_get_shallow_value_shared_ephemeral(idx)?
            .unwrap_or_else(|| ContainerShallowValue::Value(idx.get_type().default_value())))
    }

    /// Like [`Self::try_get_container_shallow_value_shared_ephemeral`], but returns
    /// `Ok(None)` before decoding or cloning when an O(1) size check already exceeds
    /// `max_children` or `max_bytes`.
    pub fn try_get_container_shallow_value_bounded(
        &mut self,
        idx: ContainerIdx,
        max_children: usize,
        max_bytes: usize,
    ) -> LoroResult<Option<ContainerShallowValue>> {
        self.store
            .try_get_shallow_value_bounded(idx, max_children, max_bytes)
    }

    pub fn snapshot_reader(
        &mut self,
        read: SnapshotRead<'_>,
    ) -> LoroResult<Option<SnapshotReader>> {
        self.store.snapshot_for_large_read(read)
    }

    pub fn is_large_snapshot_read(&self) -> bool {
        self.store.is_large_snapshot_read()
    }

    pub fn register_container_id(&self, cid: &ContainerID) -> ContainerIdx {
        self.arena.register_container(cid)
    }

    pub fn idx_to_id(&self, idx: ContainerIdx) -> Option<ContainerID> {
        self.arena.idx_to_id(idx)
    }

    pub fn get_deep_value_with_id(&mut self) -> LoroValue {
        let roots = self.preferred_root_containers();
        let mut ans = FxHashMap::with_capacity_and_hasher(roots.len(), Default::default());
        for root_idx in roots {
            let id = self.arena.idx_to_id(root_idx).unwrap();
            match id.clone() {
                loro_common::ContainerID::Root { name, .. } => {
                    ans.insert(
                        name.to_string(),
                        self.get_container_deep_value_with_id(root_idx, Some(id)),
                    );
                }
                loro_common::ContainerID::Normal { .. } => {
                    unreachable!()
                }
            }
        }

        LoroValue::Map(ans.into())
    }

    pub(crate) fn preferred_root_containers(&mut self) -> Vec<ContainerIdx> {
        self.try_preferred_root_containers().unwrap()
    }

    /// Keep last-root-wins behavior, except an empty root should not hide a
    /// non-empty root with the same name.
    fn pick_preferred_root(
        &mut self,
        prev: (ContainerIdx, Option<bool>),
        candidate: ContainerIdx,
    ) -> LoroResult<(ContainerIdx, Option<bool>)> {
        let (prev_idx, prev_empty) = prev;
        let prev_is_empty = match prev_empty {
            Some(v) => v,
            None => self.try_root_container_is_empty(prev_idx)?,
        };
        let is_empty = self.try_root_container_is_empty(candidate)?;
        Ok(if prev_is_empty || !is_empty {
            (candidate, Some(is_empty))
        } else {
            (prev_idx, Some(prev_is_empty))
        })
    }

    fn try_preferred_root_containers(&mut self) -> LoroResult<Vec<ContainerIdx>> {
        let flag = self.store.load_root_containers();
        // Mergeable cids live in a private namespace and are logically children of a regular
        // Map — they must not appear here. `top_level_root_containers` already excludes them,
        // so this loop is O(top_level_roots) regardless of the number of mergeable cids.
        let roots = self.arena.top_level_root_containers(flag);
        let mut selected: FxHashMap<InternalString, (ContainerIdx, Option<bool>)> =
            FxHashMap::default();
        let mut names = Vec::new();

        for idx in roots {
            let Some(id) = self.arena.idx_to_id(idx) else {
                continue;
            };
            if !self.store.contains_id(&id) {
                continue;
            }
            let ContainerID::Root { name, .. } = id else {
                continue;
            };
            if let Some(&prev) = selected.get(&name) {
                let winner = self.pick_preferred_root(prev, idx)?;
                selected.insert(name, winner);
            } else {
                names.push(name.clone());
                selected.insert(name, (idx, None));
            }
        }

        Ok(names
            .into_iter()
            .filter_map(|name| selected.remove(&name).map(|(idx, _)| idx))
            .collect())
    }

    pub(crate) fn preferred_root_container_idx_by_key(
        &mut self,
        root_index: &InternalString,
    ) -> Option<ContainerIdx> {
        let flag = self.store.load_root_containers();
        // Same reasoning as `preferred_root_containers`: only top-level roots are eligible.
        let roots = self
            .arena
            .top_level_root_containers_by_name(root_index, flag);
        let mut selected: Option<(ContainerIdx, Option<bool>)> = None;

        for idx in roots {
            let Some(id) = self.arena.idx_to_id(idx) else {
                continue;
            };
            if !self.store.contains_id(&id) {
                continue;
            }
            selected = Some(match selected {
                None => (idx, None),
                Some(prev) => self.pick_preferred_root(prev, idx).unwrap(),
            });
        }

        selected.map(|(idx, _)| idx)
    }

    fn try_root_container_is_empty(&mut self, idx: ContainerIdx) -> LoroResult<bool> {
        // Avoid constructing a whole root map/list just to choose a visible root.
        if let Some(is_empty) = self.store.resident_map_is_empty(idx) {
            return Ok(is_empty);
        }
        Ok(
            match self.store.try_get_shallow_value_shared_ephemeral(idx)? {
                Some(shallow) => visible_container_shallow_is_empty(idx.get_type(), &shallow),
                None => {
                    let default = idx.get_type().default_value();
                    visible_container_value_is_empty(idx.get_type(), &default)
                }
            },
        )
    }

    #[cfg(test)]
    fn root_container_is_empty(&mut self, idx: ContainerIdx) -> bool {
        self.try_root_container_is_empty(idx).unwrap()
    }

    pub fn get_all_container_value_flat(&mut self) -> LoroValue {
        let mut map = FxHashMap::default();
        self.store.iter_and_decode_all().for_each(|c| {
            let value = c.get_value();
            let cid = self.arena.idx_to_id(c.container_idx()).unwrap().to_string();
            map.insert(cid, value);
        });

        LoroValue::Map(map.into())
    }

    /// See [`Self::deep_value_of`]; iterative, since container chains can be arbitrarily deep.
    pub(crate) fn get_container_deep_value_with_id(
        &mut self,
        container: ContainerIdx,
        id: Option<ContainerID>,
    ) -> LoroValue {
        self.deep_value_of(container, id, true)
    }

    /// See [`Self::deep_value_of`]; iterative, since container chains can be arbitrarily deep.
    pub fn get_container_deep_value(&mut self, container: ContainerIdx) -> LoroValue {
        self.deep_value_of(container, None, false)
    }

    /// Get the deep value of a list/movable-list container's elements in the range
    /// `[start, end)`.
    ///
    /// `start`/`end` are clamped to the list length; an empty or inverted range
    /// returns an empty list. Container items inside the range are replaced by
    /// their deep value: when `with_id` is true they become `{ cid, value }` nodes
    /// (via [`Self::get_container_deep_value_with_id`]), otherwise their plain deep
    /// value (via [`Self::get_container_deep_value`]).
    pub(crate) fn get_list_range_deep_value(
        &mut self,
        container: ContainerIdx,
        start: usize,
        end: usize,
        with_id: bool,
    ) -> LoroValue {
        let Some(value) = self.store.get_value_ephemeral(container) else {
            return container.get_type().default_value();
        };
        let LoroValue::List(list) = value else {
            return container.get_type().default_value();
        };

        let len = list.len();
        let start = start.min(len);
        let end = end.min(len);
        if start >= end {
            return LoroValue::List(Default::default());
        }

        let mut ans = Vec::with_capacity(end - start);
        for item in list.iter().skip(start).take(end - start) {
            if item.is_container() {
                let cid = item.as_container().unwrap();
                let container_idx = self.arena.register_container(cid);
                let value = if with_id {
                    self.get_container_deep_value_with_id(container_idx, Some(cid.clone()))
                } else {
                    self.get_container_deep_value(container_idx)
                };
                ans.push(value);
            } else {
                ans.push(item.clone());
            }
        }

        LoroValue::List(ans.into())
    }

    /// `idx` and every container nested in it, each once and parents before their
    /// children: the children in each container's current state (for a tree, the
    /// metadata maps of all its nodes, deleted ones too), and every stored mergeable
    /// container whose id encodes a parent in the result, also when the parent map
    /// no longer holds its marker (the key was overwritten or deleted).
    ///
    /// Not reached: the old child container of an overwritten or deleted normal map
    /// value, and the deleted elements' children of a list.
    pub(crate) fn container_and_descendants(&mut self, idx: ContainerIdx) -> Vec<ContainerIdx> {
        // Only maps own mergeables, so a walk that visits no map skips the O(roots) scan.
        let mut mergeables_by_parent: Option<FxHashMap<ContainerID, Vec<ContainerIdx>>> = None;
        let mut seen = FxHashSet::default();
        seen.insert(idx);
        let mut ans = vec![idx];
        let mut next = 0;
        while next < ans.len() {
            let current = ans[next];
            next += 1;
            let children = self
                .store
                .get_container(current)
                .map(|state| state.get_child_containers())
                .unwrap_or_default();
            for child in children {
                let child = self.arena.register_container(&child);
                if seen.insert(child) {
                    ans.push(child);
                }
            }
            if current.get_type() == ContainerType::Map {
                let id = self.arena.idx_to_id(current).unwrap();
                let by_parent =
                    mergeables_by_parent.get_or_insert_with(|| self.mergeables_by_parent());
                for child in by_parent.remove(&id).unwrap_or_default() {
                    if seen.insert(child) {
                        ans.push(child);
                    }
                }
            }
        }
        ans
    }

    fn mergeables_by_parent(&mut self) -> FxHashMap<ContainerID, Vec<ContainerIdx>> {
        let mut ans: FxHashMap<ContainerID, Vec<ContainerIdx>> = FxHashMap::default();
        for root in self.existing_retention_roots() {
            let root_id = self.arena.idx_to_id(root).unwrap();
            if let Some((parent_id, _, _)) = root_id.parse_mergeable() {
                ans.entry(parent_id).or_default().push(root);
            }
        }
        ans
    }

    pub(crate) fn get_all_alive_containers(&mut self) -> LoroResult<FxHashSet<ContainerID>> {
        Ok(self
            .get_all_alive_container_indices()?
            .into_iter()
            .map(|idx| self.arena.get_container_id(idx).unwrap())
            .collect())
    }

    fn get_all_alive_container_indices(&mut self) -> LoroResult<FxHashSet<ContainerIdx>> {
        let roots = self.existing_retention_roots();
        self.get_all_alive_container_indices_from_roots(&roots, AliveWalk::Visible)
    }

    /// Root containers that currently have a store entry. Uses a root-only
    /// key scan (`load_roots`), so lazily imported docs stay lazy.
    pub(crate) fn existing_retention_roots(&mut self) -> Vec<ContainerIdx> {
        let flag = self.store.load_root_containers();
        self.arena
            .root_containers(flag)
            .into_iter()
            .filter(|idx| {
                let id = self.arena.get_container_id(*idx).unwrap();
                self.store.contains_id(&id)
            })
            .collect()
    }

    /// Top-level (non-mergeable) root containers that currently have a store
    /// entry. Uses a root-only key scan (`load_root_containers`), so lazily
    /// imported docs stay lazy.
    pub(crate) fn existing_top_level_roots(&mut self) -> Vec<ContainerIdx> {
        let flag = self.store.load_root_containers();
        self.arena
            .top_level_root_containers(flag)
            .into_iter()
            .filter(|idx| {
                let id = self.arena.get_container_id(*idx).unwrap();
                self.store.contains_id(&id)
            })
            .collect()
    }

    fn get_all_alive_container_indices_from_roots(
        &mut self,
        roots: &[ContainerIdx],
        walk: AliveWalk,
    ) -> LoroResult<FxHashSet<ContainerIdx>> {
        let mut ans = FxHashSet::default();
        let mut to_visit = Vec::new();
        for &idx in roots {
            let id = self.arena.get_container_id(idx).unwrap();
            let expected_parent = id
                .parse_mergeable()
                .map(|(parent_id, _, _)| self.arena.register_container(&parent_id));
            to_visit.push((idx, expected_parent));
        }

        while let Some((idx, expected_parent)) = to_visit.pop() {
            if !ans.insert(idx) {
                // The same child may be referenced by multiple parents. Even though its value was
                // already traversed, every additional edge still has to agree with the encoded and
                // registered parent.
                self.validate_alive_parent(idx, expected_parent)?;
                continue;
            }
            self.get_alive_children_of(idx, expected_parent, walk, &mut to_visit)?;
        }

        Ok(ans)
    }

    /// Keys of stored normal containers, created at or before `root_vv`, that the retention
    /// walk ([`AliveWalk::Retention`] from every stored root) may not reach. A fast filter: an
    /// empty result means filtering by the walk would remove nothing; otherwise the full walk
    /// must decide, and only keys in both sets may be removed.
    ///
    /// Every stored container's parent is read from its encoded header, and only containers
    /// that are the header parent of another stored container are decoded to list their
    /// children; leaf containers (a big text, childless maps, tree metas) are never decoded.
    /// A container counts as reached only through its header parent, so a header that lies
    /// about the parent makes the container a candidate, and the full walk then rejects the
    /// inconsistency instead of dropping the container. A child referenced by a container
    /// other than its header parent is rejected here directly.
    ///
    /// Two kinds of entries are never candidates:
    /// - Containers created after `root_vv`. A root state written with an overlay keeps an
    ///   empty entry for them, which nothing at the root references yet.
    /// - Stored children of a reached container of an unknown (newer) type. Its value decodes
    ///   to `Null`, so neither this filter nor the full walk can list its children; they are
    ///   kept. An unknown type claimed only by a header parent that is not stored, or an
    ///   unreferenced unknown entry, gets no such protection.
    pub(crate) fn unreached_stored_containers(
        &mut self,
        root_vv: &VersionVector,
    ) -> LoroResult<Vec<bytes::Bytes>> {
        let entries = self.store.get_kv_clone().scan_all_entries();
        // Stored normal containers: id -> (key, header parent).
        let mut stored: FxHashMap<ContainerID, (bytes::Bytes, Option<ContainerID>)> =
            FxHashMap::default();
        let mut stored_roots = Vec::new();
        let mut has_stored_children: FxHashSet<ContainerID> = FxHashSet::default();
        // Header children of unknown-type parents, whose references cannot be decoded.
        let mut unknown_children: FxHashMap<ContainerID, Vec<ContainerID>> = FxHashMap::default();
        for (key, value) in entries {
            let id = ContainerID::try_from_bytes(&key)?;
            let (peer, counter) = match &id {
                ContainerID::Root { .. } => {
                    stored_roots.push(id);
                    continue;
                }
                ContainerID::Normal { peer, counter, .. } => (*peer, *counter),
            };
            if !root_vv.includes_id(ID::new(peer, counter)) {
                continue;
            }
            let parent = ContainerWrapper::try_decode_parent(&value)?;
            if let Some(parent) = &parent {
                if parent.is_unknown() {
                    unknown_children
                        .entry(parent.clone())
                        .or_default()
                        .push(id.clone());
                }
                has_stored_children.insert(parent.clone());
            }
            stored.insert(id, (key, parent));
        }

        // Roots are always retained; only those parenting a stored container need a visit.
        let mut to_visit: Vec<ContainerID> = stored_roots
            .into_iter()
            .filter(|id| has_stored_children.contains(id))
            .collect();
        let mut retained: FxHashSet<ContainerID> = FxHashSet::default();
        while let Some(parent_id) = to_visit.pop() {
            let children = if parent_id.is_unknown() {
                unknown_children.remove(&parent_id).unwrap_or_default()
            } else {
                self.retained_child_refs(&parent_id)?
            };
            for child_id in children {
                let Some((_, header_parent)) = stored.get(&child_id) else {
                    // A root (always retained), a container created after the root, or an
                    // unstored, hence empty, child.
                    continue;
                };
                if header_parent.as_ref() != Some(&parent_id) {
                    return Err(LoroError::DecodeError(
                        format!(
                            "container {child_id:?} is referenced by {parent_id:?}, but its snapshot state encodes parent {header_parent:?}"
                        )
                        .into_boxed_str(),
                    ));
                }
                if has_stored_children.contains(&child_id) && !retained.contains(&child_id) {
                    to_visit.push(child_id.clone());
                }
                retained.insert(child_id);
            }
        }

        Ok(stored
            .into_iter()
            .filter(|(id, _)| !retained.contains(id))
            .map(|(_, (key, _))| key)
            .collect())
    }

    /// Normal-container children the retention walk follows from `id`: every node meta of a
    /// tree (deleted nodes included, see [`AliveWalk::Retention`]) and the container values of
    /// a map or list. Mergeable children are root containers, which are always retained, so
    /// their markers are not resolved. Unlike `get_alive_children_of`, children are not
    /// registered in the arena.
    fn retained_child_refs(&mut self, id: &ContainerID) -> LoroResult<Vec<ContainerID>> {
        let idx = self.arena.register_container(id);
        if idx.get_type() == ContainerType::Tree {
            return Ok(self
                .store
                .try_get_parent_and_tree_meta_ids_ephemeral(idx)?
                .map(|(_, ids)| ids)
                .unwrap_or_default());
        }

        let Some(shallow) = self.store.try_get_shallow_value_shared_ephemeral(idx)? else {
            return Ok(Vec::new());
        };
        let mut children = Vec::new();
        for_each_shallow_child_container(&shallow, idx.get_type(), None, |cid| {
            children.push(cid);
        })?;
        Ok(children)
    }

    fn validate_alive_parent(
        &mut self,
        child_idx: ContainerIdx,
        expected_parent: Option<ContainerIdx>,
    ) -> LoroResult<()> {
        let encoded_parent = self.store.get_parent_ephemeral(child_idx)?;
        self.validate_alive_parent_with_encoded(child_idx, expected_parent, encoded_parent)
    }

    fn validate_alive_parent_with_encoded(
        &mut self,
        child_idx: ContainerIdx,
        expected_parent: Option<ContainerIdx>,
        encoded_parent: Option<Option<ContainerID>>,
    ) -> LoroResult<()> {
        let child_id = self.arena.get_container_id(child_idx).unwrap();
        let expected_parent_id = expected_parent.and_then(|idx| self.arena.get_container_id(idx));
        if let Some(encoded_parent) = encoded_parent {
            if encoded_parent != expected_parent_id {
                return Err(LoroError::DecodeError(
                    format!(
                        "container {child_id:?} expects parent {expected_parent_id:?}, but its snapshot state encodes parent {encoded_parent:?}"
                    )
                    .into_boxed_str(),
                ));
            }
        }

        match self.arena.get_registered_parent(child_idx) {
            Some(registered_parent) if registered_parent == expected_parent => {}
            Some(registered_parent) => {
                let registered_parent =
                    registered_parent.and_then(|idx| self.arena.get_container_id(idx));
                return Err(LoroError::DecodeError(
                    format!(
                        "container {child_id:?} expects parent {expected_parent_id:?}, but its registered parent is {registered_parent:?}"
                    )
                    .into_boxed_str(),
                ));
            }
            None => self.arena.set_parent(child_idx, expected_parent),
        }

        Ok(())
    }

    fn register_alive_child(
        &mut self,
        parent_idx: ContainerIdx,
        child_id: &ContainerID,
        ans: &mut Vec<(ContainerIdx, Option<ContainerIdx>)>,
    ) {
        let child_idx = self.arena.register_container(child_id);
        ans.push((child_idx, Some(parent_idx)));
    }

    fn get_alive_children_of(
        &mut self,
        idx: ContainerIdx,
        expected_parent: Option<ContainerIdx>,
        walk: AliveWalk,
        ans: &mut Vec<(ContainerIdx, Option<ContainerIdx>)>,
    ) -> LoroResult<()> {
        if walk == AliveWalk::Retention && idx.get_type() == ContainerType::Tree {
            let Some((encoded_parent, meta_ids)) =
                self.store.try_get_parent_and_tree_meta_ids_ephemeral(idx)?
            else {
                self.validate_alive_parent_with_encoded(idx, expected_parent, None)?;
                return Ok(());
            };
            self.validate_alive_parent_with_encoded(idx, expected_parent, Some(encoded_parent))?;
            for id in meta_ids.iter() {
                self.register_alive_child(idx, id, ans);
            }
            return Ok(());
        }

        let Some((encoded_parent, shallow)) =
            self.store.try_get_parent_and_shallow_value_ephemeral(idx)?
        else {
            self.validate_alive_parent_with_encoded(idx, expected_parent, None)?;
            return Ok(());
        };
        self.validate_alive_parent_with_encoded(idx, expected_parent, Some(encoded_parent))?;
        let parent_id = self.arena.idx_to_id(idx);
        let arena = &self.arena;
        for_each_shallow_child_container(&shallow, idx.get_type(), parent_id.as_ref(), |child_id| {
            let child_idx = arena.register_container(&child_id);
            ans.push((child_idx, Some(idx)));
        })
    }

    // Because we need to calculate path based on [DocState], so we cannot extract
    // the event recorder to a separate module.
    fn diffs_to_event(
        &mut self,
        diffs: Vec<InternalDocDiff<'_>>,
        from: Frontiers,
        state_from: Frontiers,
    ) -> DocDiff {
        if diffs.is_empty() {
            panic!("diffs is empty");
        }

        // One container: skip the dedup map. A missing path falls through so a
        // hidden container matches the slow path.
        if diffs.len() == 1 && diffs[0].diff.len() == 1 {
            let idx = diffs[0].diff[0].idx;
            if let Some(path) = self.get_path(idx) {
                let diff0 = diffs.into_iter().next().unwrap();
                let id = self.arena.get_container_id(idx).unwrap();
                let is_unknown = id.is_unknown();
                let container_diff = diff0.diff.into_owned().into_iter().next().unwrap();
                return DocDiff {
                    from,
                    state_from,
                    to: diff0.new_version.into_owned(),
                    origin: diff0.origin,
                    by: diff0.by,
                    diff: vec![ContainerDiff {
                        id,
                        idx,
                        diff: container_diff.diff.into_external().unwrap(),
                        is_unknown,
                        path,
                        original_only: false,
                        kept: container_diff.kept,
                    }],
                    hidden_changes: Vec::new(),
                    local_inverse: diff0.local_inverse,
                    undone_by: diff0.undone_by,
                    undo_turn: Default::default(),
                    public_turn: Default::default(),
                    next_id: None,
                };
            }
        }

        let triggered_by = diffs[0].by;
        debug_assert!(diffs.iter().all(|x| x.by == triggered_by));
        let track_hidden = self.recording().changes_only()
            || (triggered_by != EventTriggerKind::Checkout
                && self
                    .doc
                    .upgrade()
                    .is_some_and(|doc| doc.active_undo_managers.load(Ordering::Acquire) > 0));
        let mut containers = FxHashMap::default();
        let to = (*diffs.last().unwrap().new_version).to_owned();
        let origin = diffs[0].origin.clone();
        // Several local commits in one event: their inverses chain only if each
        // continues right after the previous one.
        let mut undone_by = crate::undo::reply::CommonCause::default();
        diffs.iter().for_each(|x| undone_by.add(x.undone_by));
        let mut local_inverse = diffs[0].local_inverse.clone();
        for next in diffs[1..].iter() {
            local_inverse =
                crate::undo::LocalInverse::chain(local_inverse, next.local_inverse.as_ref());
        }
        for diff in diffs {
            #[allow(clippy::unnecessary_to_owned)]
            for container_diff in diff.diff.into_owned() {
                let Some((last_container_diff, last_kept, _)) =
                    containers.get_mut(&container_diff.idx)
                else {
                    let idx = container_diff.idx;
                    if let Some(target) = self.event_target(idx, track_hidden) {
                        containers.insert(idx, (container_diff.diff, container_diff.kept, target));
                    }
                    continue;
                };
                // Compose in place. Cloning the accumulated diff here made a
                // batch of N same-container fragments O(N^2) (each compose
                // cloned the growing accumulator), which is hit whenever a
                // subscriber is attached and many edits land on one container
                // in a single event batch.
                let prev = std::mem::take(last_container_diff);
                if last_kept.is_some() || container_diff.kept.is_some() {
                    // Track the actual change next to the full-state revival.
                    let as_change = |kept: Option<KeptChange>, diff: &crate::event::DiffVariant| {
                        kept.unwrap_or_else(|| {
                            KeptChange::from_diff(diff.clone().into_external().unwrap())
                        })
                    };
                    let prev_change = as_change(last_kept.take(), &prev);
                    let next_change = as_change(container_diff.kept.clone(), &container_diff.diff);
                    *last_kept = Some(prev_change.then(next_change));
                }
                *last_container_diff = if container_diff.kept.is_some() {
                    // A full-state revival supersedes what the container showed before.
                    container_diff.diff
                } else {
                    prev.compose(container_diff.diff).unwrap()
                };
            }
        }
        let mut hidden_changes = Vec::new();
        let mut diff = Vec::with_capacity(containers.len());
        for (idx, (change, kept, target)) in containers {
            let id = self.arena.get_container_id(idx).unwrap();
            let (output, path, original_only) = match target {
                EventTarget::Visible(path) => (&mut diff, path, false),
                EventTarget::Hidden => (&mut hidden_changes, Vec::new(), false),
                EventTarget::OriginalOnly => (&mut hidden_changes, Vec::new(), true),
            };
            output.push(ContainerDiff {
                is_unknown: id.is_unknown(),
                id,
                idx,
                diff: change.into_external().unwrap(),
                path,
                original_only,
                kept,
            });
        }

        // Parents must be applied before children. Internal batches can
        // include hidden mergeable children with no public path.
        loro_common::compact_sort::sort_by_key(&mut diff, |x| {
            (
                if self.recording().changes_only() {
                    self.arena.get_depth(x.idx).map_or(0, |d| d.get() as usize)
                } else {
                    x.path.len()
                },
                match &x.id {
                    ContainerID::Root { .. } => 0,
                    ContainerID::Normal { counter, .. } => *counter + 1,
                },
            )
        });
        DocDiff {
            from,
            state_from,
            to,
            origin,
            by: triggered_by,
            diff,
            hidden_changes,
            local_inverse,
            undone_by: undone_by.get(),
            undo_turn: Default::default(),
            public_turn: Default::default(),
            next_id: None,
        }
    }

    pub(crate) fn get_reachable(&mut self, id: &ContainerID) -> bool {
        if id.is_root() && !id.is_mergeable() {
            return true;
        }

        // If not registered yet, check KV presence for ordinary containers, then register lazily.
        // Mergeable children can be active through a parent marker before they have their
        // own KV state, so their reachability must be resolved by the logical edge walk below.
        let idx = match self.arena.id_to_idx(id) {
            Some(idx) => idx,
            None => {
                if !id.is_mergeable() && !self.does_container_exist(id) {
                    return false;
                }
                self.arena.register_container(id)
            }
        };
        self.presence(idx) == Presence::Alive
    }

    fn event_target(&mut self, idx: ContainerIdx, track_hidden: bool) -> Option<EventTarget> {
        if let Some(path) = self.get_path(idx) {
            return Some(EventTarget::Visible(path));
        }
        if !track_hidden {
            return None;
        }
        match self.recovery(idx) {
            // Undo/revert address mergeable children by id even while hidden.
            Recovery::Live | Recovery::Mergeable if self.recording().changes_only() => {
                Some(EventTarget::Visible(Vec::new()))
            }
            Recovery::Live | Recovery::Mergeable | Recovery::Tree => Some(EventTarget::Hidden),
            Recovery::Movable => Some(EventTarget::OriginalOnly),
            Recovery::Recreated => None,
        }
    }

    /// Walk only once, without changing the dead-container cache in a dry run.
    pub(crate) fn recovery(&mut self, idx: ContainerIdx) -> Recovery {
        let mut result = Recovery::Live;
        let walk = self.walk_parent_chain(idx, None, |id, parent| {
            result = result.max(Recovery::child(parent, id.is_mergeable()));
            result == Recovery::Recreated
        });
        if walk.outcome == ParentChainOutcome::TopLevelRoot {
            result
        } else {
            Recovery::Recreated
        }
    }

    /// Only decide after resolving the step's target on the latest state.
    pub(crate) fn needs_movable_copy(&mut self, target: &ContainerID) -> bool {
        self.arena
            .id_to_idx(target)
            .is_some_and(|idx| self.recovery(idx) == Recovery::Movable)
    }

    // The container may be overwritten, so it may return None.
    pub(super) fn get_path(&mut self, idx: ContainerIdx) -> Option<Vec<(ContainerID, Index)>> {
        let first_id = self.arena.idx_to_id(idx)?;
        if !first_id.is_mergeable() {
            if let ContainerID::Root { ref name, .. } = first_id {
                let name = name.clone();
                return Some(vec![(first_id, Index::Key(name))]);
            }
        }

        let mut ans = Vec::new();
        let mut idx = idx;
        loop {
            let id = self.arena.idx_to_id(idx).unwrap();
            if let Some(parent_idx) = self.arena.get_parent(idx) {
                let Some(prop) = self.get_logical_child_index(parent_idx, &id) else {
                    tracing::warn!("Missing in parent's children");
                    return None;
                };
                ans.push((id, prop));
                idx = parent_idx;
            } else {
                // this container may be deleted
                if id.is_mergeable() {
                    tracing::info!(id = %id, "Missing parent - mergeable container is inactive");
                    return None;
                }
                let Ok(prop) = id.clone().into_root() else {
                    let id = format!("{}", id);
                    tracing::info!(?id, "Missing parent - container is deleted");
                    return None;
                };
                ans.push((id, Index::Key(prop.0)));
                break;
            }
        }

        ans.reverse();

        Some(ans)
    }

    pub(crate) fn check_before_decode_snapshot(&self) -> LoroResult<()> {
        if self.is_in_txn() {
            return Err(LoroError::ImportWhenInTxn);
        }

        if !self.can_import_snapshot() {
            return Err(LoroError::DecodeError(
                "State is not empty, cannot import snapshot directly"
                    .to_string()
                    .into_boxed_str(),
            ));
        }

        Ok(())
    }

    /// Check whether two [DocState]s are the same. Panic if not.
    ///
    /// Compared to check equality on `get_deep_value`, this function also checks the equality on richtext
    /// styles and states that are not reachable from the root.
    ///
    /// This is only used for test.
    pub(crate) fn check_is_the_same(&mut self, other: &mut Self) {
        fn get_entries_for_state(
            arena: &SharedArena,
            state: &mut State,
        ) -> Option<(ContainerID, (ContainerIdx, LoroValue))> {
            if state.is_state_empty() {
                return None;
            }

            let id = arena.idx_to_id(state.container_idx()).unwrap();
            let value = match state {
                State::RichtextState(s) => s.get_richtext_value(),
                _ => state.get_value(),
            };
            if match &value {
                LoroValue::List(l) => l.is_empty(),
                LoroValue::Map(m) => m.is_empty(),
                _ => false,
            } {
                return None;
            }
            #[cfg(feature = "counter")]
            if id.container_type() == ContainerType::Counter {
                if let LoroValue::Double(c) = value {
                    if c.abs() < f64::EPSILON {
                        return None;
                    }
                }
            }

            Some((id, (state.container_idx(), value)))
        }

        let self_id_to_states: FxHashMap<ContainerID, (ContainerIdx, LoroValue)> = self
            .store
            .iter_and_decode_all()
            .filter_map(|state: &mut State| {
                let arena = &self.arena;
                get_entries_for_state(arena, state)
            })
            .collect();
        let mut other_id_to_states: FxHashMap<ContainerID, (ContainerIdx, LoroValue)> = other
            .store
            .iter_and_decode_all()
            .filter_map(|state: &mut State| {
                let arena = &other.arena;
                get_entries_for_state(arena, state)
            })
            .collect();
        for (id, (idx, this_value)) in self_id_to_states {
            let (_, other_value) = match other_id_to_states.remove(&id) {
                Some(x) => x,
                None => {
                    panic!(
                        "id: {:?}, path: {:?} is missing, value={:?}",
                        id,
                        self.get_path(idx),
                        this_value
                    );
                }
            };

            assert_eq!(
                this_value,
                other_value,
                "[self!=other] id: {:?}, path: {:?}",
                id,
                self.get_path(idx)
            );
        }

        if !other_id_to_states.is_empty() {
            panic!("other has more states {:#?}", other_id_to_states);
        }
    }

    pub fn create_state(&self, idx: ContainerIdx) -> State {
        let config = &self.config;
        let peer = self.peer.load(std::sync::atomic::Ordering::Relaxed);
        create_state_(idx, config, peer)
    }

    pub fn create_unknown_state(&self, idx: ContainerIdx) -> State {
        State::UnknownState(UnknownState::new(idx))
    }

    pub fn get_relative_position(&mut self, pos: &Cursor, use_event_index: bool) -> Option<usize> {
        let idx = self.arena.register_container(&pos.container);
        let state = self.store.get_container_mut(idx)?;
        if let Some(id) = pos.id {
            match state {
                State::ListState(s) => s.get_index_of_id(id),
                State::RichtextState(s) => s.get_text_index_of_id(id, use_event_index),
                State::MovableListState(s) => s.get_index_of_id(id),
                State::MapState(_) | State::TreeState(_) | State::UnknownState(_) => unreachable!(),
                #[cfg(feature = "counter")]
                State::CounterState(_) => unreachable!(),
            }
        } else {
            if matches!(pos.side, crate::cursor::Side::Left) {
                return Some(0);
            }

            match state {
                State::ListState(s) => Some(s.len()),
                State::RichtextState(s) => Some(if use_event_index {
                    s.len_event()
                } else {
                    s.len_unicode()
                }),
                State::MovableListState(s) => Some(s.len()),
                State::MapState(_) | State::TreeState(_) | State::UnknownState(_) => unreachable!(),
                #[cfg(feature = "counter")]
                State::CounterState(_) => unreachable!(),
            }
        }
    }

    pub fn get_value_by_path(&mut self, path: &[Index]) -> Option<LoroValue> {
        let root_idx = self.preferred_root_container_idx_by_key(path.first()?.as_key()?)?;
        if path.len() == 1 {
            return Some(LoroValue::Container(self.arena.idx_to_id(root_idx)?));
        }

        let mut cur = path_cursor_for_idx(root_idx);
        let last = path.len() - 1;
        for (i, seg) in path.iter().enumerate().skip(1) {
            match self.step_path_segment(cur, seg, i == last)? {
                PathStep::Next(next) => cur = next,
                PathStep::Value(v) => return Some(v),
            }
        }
        None
    }

    fn step_path_segment(
        &mut self,
        cur: PathCursor,
        index: &Index,
        is_final: bool,
    ) -> Option<PathStep> {
        let idx = match cur {
            PathCursor::Container(idx) => idx,
            PathCursor::TreeNode { tree, node } => {
                return match index {
                    Index::Key(_) => {
                        let meta_idx = self
                            .arena
                            .register_container(&node?.associated_meta_container());
                        self.step_path_segment(PathCursor::Container(meta_idx), index, is_final)
                    }
                    Index::Seq(n) => {
                        let tree_state =
                            self.store.get_container_mut(tree)?.as_tree_state().unwrap();
                        let parent: TreeParentId =
                            node.map(Into::into).unwrap_or(TreeParentId::Root);
                        let child = tree_state.get_children(&parent)?.nth(*n)?;
                        Some(if is_final {
                            PathStep::Value(child.associated_meta_container().into())
                        } else {
                            PathStep::Next(PathCursor::TreeNode {
                                tree,
                                node: Some(child),
                            })
                        })
                    }
                    Index::Node(tree_id) => {
                        if is_final {
                            return Some(PathStep::Value(
                                tree_id.associated_meta_container().into(),
                            ));
                        }
                        let tree_state =
                            self.store.get_container_mut(tree)?.as_tree_state().unwrap();
                        tree_state.parent(tree_id).map(|_| {
                            PathStep::Next(PathCursor::TreeNode {
                                tree,
                                node: Some(*tree_id),
                            })
                        })
                    }
                };
            }
        };

        let parent_id = self.arena.idx_to_id(idx);
        let parent_state = self.store.get_container_mut(idx)?;
        let value = match parent_state {
            State::ListState(l) => l.get(*index.as_seq()?).cloned()?,
            State::MovableListState(l) => l.get(*index.as_seq()?, IndexType::ForUser).cloned()?,
            State::MapState(m) => {
                let key = index.as_key()?;
                let value = m.get(key)?.clone();
                match &parent_id {
                    Some(parent_id) => {
                        loro_common::translate_mergeable_marker_value(parent_id, key, value)
                    }
                    None => value,
                }
            }
            State::RichtextState(s) if is_final => {
                let text = s.to_string_mut();
                text.chars()
                    .nth(*index.as_seq()?)
                    .map(|c| c.to_string().into())?
            }
            State::RichtextState(_) | State::TreeState(_) | State::UnknownState(_) => return None,
            #[cfg(feature = "counter")]
            State::CounterState(_) => return None,
        };

        if is_final {
            Some(PathStep::Value(value))
        } else if let LoroValue::Container(c) = value {
            let next_idx = self.arena.register_container(&c);
            Some(PathStep::Next(path_cursor_for_idx(next_idx)))
        } else {
            None
        }
    }

    pub(crate) fn shallow_root_store(&self) -> Option<&Arc<GcStore>> {
        self.store.shallow_root_store()
    }

    pub(crate) fn kv_estimated_bytes(&self) -> usize {
        self.store.kv_estimated_bytes()
    }

    pub(crate) fn state_estimated_bytes(&self) -> usize {
        self.store.estimated_state_bytes()
    }

    pub(crate) fn value_cache_bytes(&self) -> usize {
        self.store.value_cache_bytes()
    }

    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.store.spilled_disk_bytes()
    }

    pub(crate) fn take_spill_error(&self) -> Option<String> {
        self.store.take_spill_error()
    }

    pub(crate) fn evict_value_cache_to_bytes(&mut self, max_bytes: usize) -> usize {
        self.store.evict_value_cache_to_bytes(max_bytes)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) -> usize {
        let mut freed = self.store.reclaim_auxiliary_caches();
        if let Some(cache) = self.alive_containers_cache.take() {
            freed = freed.saturating_add(estimated_alive_containers_cache_bytes(
                cache.roots.capacity(),
                &cache.indices,
            ));
        }
        self.dead_containers_cache.clear();
        freed
    }

    pub(crate) fn set_block_cache(&mut self, cache: SharedBlockCache) {
        self.store.set_block_cache(cache);
    }

    pub(crate) fn flush_kv(&mut self) {
        self.store.flush_kv();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn prepare_kv_backend(
        &self,
        kv: Arc<Mutex<dyn crate::kv_store::KvStore>>,
    ) -> Result<container_store::PreparedKvBackend, String> {
        self.store.prepare_kv_backend(kv)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_kv_backend(&mut self, prepared: container_store::PreparedKvBackend) {
        self.store.install_kv_backend(prepared);
    }

    #[inline]
    pub(crate) fn advance_access_epoch(&mut self) {
        self.store.advance_access_epoch();
    }

    #[inline]
    pub(crate) fn take_had_refaults(&mut self) -> bool {
        self.store.take_had_refaults()
    }

    pub(crate) fn demote_cold_states(
        &mut self,
        target_state_bytes: usize,
        extra_pinned: &FxHashSet<ContainerIdx>,
        hard_or_force: bool,
    ) -> DemoteResult {
        if !self.in_txn || self.changed_idx_in_txn.is_empty() {
            return self
                .store
                .demote_cold_states(target_state_bytes, extra_pinned, hard_or_force);
        }
        let pinned = self.changed_idx_in_txn.to_pinned_set(extra_pinned);
        self.store
            .demote_cold_states(target_state_bytes, &pinned, hard_or_force)
    }
}

enum PathCursor {
    Container(ContainerIdx),
    TreeNode {
        tree: ContainerIdx,
        node: Option<TreeID>,
    },
}

enum PathStep {
    Next(PathCursor),
    Value(LoroValue),
}

#[inline]
fn path_cursor_for_idx(idx: ContainerIdx) -> PathCursor {
    if idx.get_type() == ContainerType::Tree {
        PathCursor::TreeNode {
            tree: idx,
            node: None,
        }
    } else {
        PathCursor::Container(idx)
    }
}

fn create_state_(idx: ContainerIdx, _config: &Configure, peer: u64) -> State {
    match idx.get_type() {
        ContainerType::Map => State::MapState(Box::new(MapState::new(idx))),
        ContainerType::List => State::ListState(Box::new(ListState::new(idx))),
        ContainerType::Text => State::RichtextState(Box::new(RichtextState::new(idx))),
        ContainerType::Tree => State::TreeState(Box::new(TreeState::new(idx, peer))),
        ContainerType::MovableList => State::MovableListState(Box::new(MovableListState::new(idx))),
        #[cfg(feature = "counter")]
        ContainerType::Counter => {
            State::CounterState(Box::new(counter_state::CounterState::new(idx)))
        }
        ContainerType::Unknown(_) => State::UnknownState(UnknownState::new(idx)),
    }
}

fn is_mergeable(arena: &SharedArena, idx: ContainerIdx) -> bool {
    arena.idx_to_id(idx).is_some_and(|id| id.is_mergeable())
}

/// How many versions of a run of moves without a visible change are kept
/// ([`DocState::unreported_moves`]).
const UNREPORTED_MOVES: usize = 32;

pub(crate) fn trigger_on_new_container(
    state_diff: &Diff,
    mut listener: impl FnMut(ContainerIdx),
    arena: &SharedArena,
) {
    match state_diff {
        Diff::List(list) => {
            for delta in list.iter() {
                if let DeltaItem::Replace {
                    value,
                    attr,
                    delete: _,
                } = delta
                {
                    if attr.from_move {
                        continue;
                    }

                    for v in value.iter() {
                        if let ValueOrHandler::Handler(h) = v {
                            let idx = h.container_idx();
                            listener(idx);
                        }
                    }
                }
            }
        }
        Diff::Map(map) => {
            for v in map.updated.values() {
                if let Some(ValueOrHandler::Handler(h)) = &v.value {
                    let idx = h.container_idx();
                    listener(idx);
                }
            }
        }
        Diff::Tree(tree) => {
            for item in tree.iter() {
                if matches!(item.action, TreeExternalDiff::Create { .. }) {
                    let id = item.target.associated_meta_container();
                    // Ensure registration instead of assuming it's already in arena
                    listener(arena.register_container(&id));
                }
            }
        }
        _ => {}
    };
}

#[derive(Default, Clone, Copy)]
pub(crate) struct RecordingFlags {
    explicit: Option<Recording>,
    subscriber: bool,
}

#[derive(Default, Clone)]
pub(crate) struct EventRecorder {
    explicit: Option<Recording>,
    subscriber_recording: bool,
    // A batch of diffs will be converted to a event when
    // they cannot be merged with the next diff.
    diffs: Vec<InternalDocDiff<'static>>,
    events: Vec<DocDiff>,
    diff_start_version: Option<Frontiers>,
    /// The state's version before the first diff of the current batch
    /// ([`DocDiff::state_from`]).
    batch_state_start: Option<Frontiers>,
}

fn visit_shallow_map_child(
    key: &str,
    value: &LoroValue,
    parent_id: Option<&ContainerID>,
    f: &mut impl FnMut(ContainerID),
) {
    if let LoroValue::Container(cid) = value {
        f(cid.clone());
    } else if let Some(parent_id) = parent_id {
        if let Some(child_kind) = loro_common::parse_mergeable_marker(parent_id, key, value) {
            f(ContainerID::new_mergeable(parent_id, key, child_kind));
        }
    }
}

#[test]
fn test_size() {
    println!("Size of State = {}", std::mem::size_of::<State>());
    println!("Size of MapState = {}", std::mem::size_of::<MapState>());
    println!("Size of ListState = {}", std::mem::size_of::<ListState>());
    println!(
        "Size of TextState = {}",
        std::mem::size_of::<RichtextState>()
    );
    println!("Size of TreeState = {}", std::mem::size_of::<TreeState>());
}
