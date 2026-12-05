use std::{cell::RefCell, collections::VecDeque, sync::Arc};

use crate::sync::{AtomicU64, Mutex};
use either::Either;
use loro_common::{
    ContainerID, Counter, CounterSpan, HasIdSpan, IdSpan, LoroError, LoroResult, LoroValue, PeerID,
    ID,
};
use parking_lot::lock_api::ReentrantMutex;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tracing::{debug_span, info_span, instrument};

use crate::{
    change::{get_sys_timestamp, Timestamp},
    cursor::{AbsolutePosition, Cursor},
    event::{container_id_estimated_bytes, Diff, EventTriggerKind, KeptChange},
    version::Frontiers,
    ContainerDiff, DiffEvent, DocDiff, LoroDoc, Subscription,
};

pub(crate) mod tree_revive;

#[cfg(test)]
mod atomicity_tests;
pub(crate) mod dead_steps;
#[cfg(test)]
mod dead_steps_tests;
pub(crate) mod movable_list;
pub(crate) mod ownership;
pub(crate) mod provenance;
pub(crate) mod remap;
#[cfg(test)]
mod split_span_tests;
pub(crate) mod text_styles;

/// A batch of diffs.
///
/// You can use `loroDoc.apply_diff(diff)` to apply the diff to the document.
#[derive(Debug, Clone, Default)]
pub struct DiffBatch {
    pub cid_to_events: FxHashMap<ContainerID, Diff>,
    pub order: Vec<ContainerID>,
    /// Set on batches from [`LoroDoc::diff`]: a mergeable child the batch re-activates carries
    /// its full state (no entry means empty), which `apply_diff` aligns with whatever hidden
    /// state the target doc keeps at that deterministic cid. Unset batches (local events,
    /// hand-built ones) are applied incrementally, as a doc that shares the source's hidden
    /// state needs. Local events must stay unset: a plain re-ensure has no child entry because
    /// the child is unchanged, which a full-state batch would read as "empty". Import and
    /// checkout events do carry full states for revived children, so they may be set. See
    /// context/mergeable-containers.md.
    pub full_state: bool,
    /// Set on batches computed on a doc for the state they are applied to:
    /// [`DiffBatch::from_changes`] (undo's checkouts, `revert_to`) and recorded undo inverses.
    /// Every entry is a change to the state the doc has, also for a tree node the batch moves
    /// back: the node keeps its metadata. Never set together with `full_state`. See
    /// [`DiffBatchMode`].
    pub(crate) changes_only: bool,
}

/// How `LoroDoc::apply_diff` reads a batch's entries for containers that keep an id which
/// already holds state in the doc. See context/undo-tree-revive.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffBatchMode {
    /// Events and hand-built batches: entries are increments, except that a tree `Create`
    /// comes with the full state of the node's metadata, which is aligned with what a node
    /// this doc already has kept.
    Events,
    /// [`DiffBatch::full_state`]: a mergeable child the batch re-activates carries its full
    /// state as well.
    FullState,
    /// [`DiffBatch::changes_only`]: nothing is aligned.
    Changes,
}

impl DiffBatch {
    /// A batch as events report it, or as [`crate::LoroDoc::diff`] does with `full_state`.
    pub fn from_parts(
        cid_to_events: FxHashMap<ContainerID, Diff>,
        order: Vec<ContainerID>,
        full_state: bool,
    ) -> Self {
        Self {
            cid_to_events,
            order,
            full_state,
            changes_only: false,
        }
    }

    pub(crate) fn mode(&self) -> DiffBatchMode {
        debug_assert!(!(self.full_state && self.changes_only));
        if self.changes_only {
            DiffBatchMode::Changes
        } else if self.full_state {
            DiffBatchMode::FullState
        } else {
            DiffBatchMode::Events
        }
    }

    /// Removes the entries of `containers`.
    pub(crate) fn remove_containers(&mut self, containers: &[ContainerID]) {
        if containers.is_empty() {
            return;
        }
        for cid in containers {
            self.cid_to_events.remove(cid);
        }
        self.order
            .retain(|cid| self.cid_to_events.contains_key(cid));
    }

    pub fn new(diff: Vec<DocDiff>) -> Self {
        let mut map: FxHashMap<ContainerID, Diff> = Default::default();
        let mut order: Vec<ContainerID> = Vec::with_capacity(diff.len());
        for d in diff.into_iter() {
            for item in d.diff.into_iter() {
                let old = map.insert(item.id.clone(), item.diff);
                assert!(old.is_none(), "Duplicate container ID in diff events");
                order.push(item.id.clone());
            }
        }

        Self {
            cid_to_events: map,
            order,
            full_state: false,
            changes_only: false,
        }
    }

    /// Like [`DiffBatch::new`], but a container that kept its state while its event reports a
    /// full-state revival contributes its actual change. Use it for a batch applied to the doc
    /// it was computed on (revert, undo). See [`crate::event::KeptChange`].
    pub(crate) fn from_changes(diff: Vec<DocDiff>) -> Self {
        let mut map: FxHashMap<ContainerID, Diff> = Default::default();
        let mut order: Vec<ContainerID> = Vec::with_capacity(diff.len());
        for d in diff.into_iter() {
            for item in d.diff.into_iter() {
                let change = match item.kept {
                    None => item.diff,
                    Some(KeptChange::Unchanged) => continue,
                    Some(KeptChange::Changed(change)) => change,
                };
                let old = map.insert(item.id.clone(), change);
                assert!(old.is_none(), "Duplicate container ID in diff events");
                order.push(item.id);
            }
        }

        Self {
            cid_to_events: map,
            order,
            full_state: false,
            changes_only: true,
        }
    }

    /// Composes `other` after `self`.
    ///
    /// [`DiffBatch::full_state`] composes as follows. An empty batch is the identity, so
    /// composing into one adopts `other`'s flag. Two full-state batches stay full-state: a
    /// mergeable child that `other` re-activates was hidden at the version where the batches
    /// meet, so `self` has no entry for it, and a child `self` re-activated followed by
    /// increments is still a full state. Two incremental batches stay incremental. A
    /// full-state batch and an incremental one cannot be composed: re-activated children would
    /// mix full states and increments on hidden state, which neither mode can apply.
    ///
    /// # Panics
    ///
    /// If both batches are non-empty and exactly one of them is full-state.
    pub fn compose(&mut self, other: &Self) {
        if other.cid_to_events.is_empty() {
            return;
        }
        if self.cid_to_events.is_empty() {
            self.full_state = other.full_state;
            self.changes_only = other.changes_only;
        }
        assert_eq!(
            self.full_state, other.full_state,
            "cannot compose a full-state DiffBatch with an incremental one"
        );

        for (id, diff) in other.iter() {
            if let Some(this_diff) = self.cid_to_events.get_mut(id) {
                this_diff.compose_ref(diff);
            } else {
                self.cid_to_events.insert(id.clone(), diff.clone());
                self.order.push(id.clone());
            }
        }
    }

    /// Inverses run in sequence, so a later inverse map write must win even
    /// when it restores a value with an older operation timestamp.
    pub(crate) fn compose_inverse(&mut self, other: Self) {
        if other.cid_to_events.is_empty() {
            return;
        }
        if self.cid_to_events.is_empty() {
            *self = other;
            return;
        }
        assert_eq!(
            self.full_state, other.full_state,
            "cannot compose a full-state DiffBatch with an incremental one"
        );

        for (id, diff) in other.into_iter() {
            self.compose_inverse_one(id, diff);
        }
    }

    /// [`Self::compose_inverse`] with a batch of one container's diff.
    pub(crate) fn compose_inverse_one(&mut self, id: ContainerID, diff: Diff) {
        if let Some(this_diff) = self.cid_to_events.get_mut(&id) {
            match (this_diff, diff) {
                (Diff::Map(a), Diff::Map(b)) => {
                    a.updated.extend(b.updated);
                }
                (a, b) => a.compose_ref(&b),
            }
        } else {
            self.cid_to_events.insert(id.clone(), diff);
            self.order.push(id);
        }
    }

    fn compose_inverse_ref(&mut self, other: &Self) {
        if other.cid_to_events.is_empty() {
            return;
        }
        if self.cid_to_events.is_empty() {
            self.full_state = other.full_state;
            self.changes_only = other.changes_only;
        }
        assert_eq!(
            self.full_state, other.full_state,
            "cannot compose a full-state DiffBatch with an incremental one"
        );
        for (id, diff) in other.iter() {
            if let Some(this_diff) = self.cid_to_events.get_mut(id) {
                match (this_diff, diff) {
                    (Diff::Map(current), Diff::Map(next)) => {
                        current.updated.extend(
                            next.updated
                                .iter()
                                .map(|(key, value)| (key.clone(), value.clone())),
                        );
                    }
                    (current, next) => current.compose_ref(next),
                }
            } else {
                self.cid_to_events.insert(id.clone(), diff.clone());
                self.order.push(id.clone());
            }
        }
    }

    pub fn transform(&mut self, other: &Self, left_priority: bool) {
        self.transform_with(other, |_| left_priority);
    }

    /// Step 3 of [`undo`]: rebase an inverse over `later`, the changes made
    /// after the span it undoes. Text, list and tree inverses take priority. A
    /// map key `later` wrote no longer holds the undone value, so the inverse
    /// leaves it alone: undo must not clobber another peer's write.
    /// See context/undo-log.md, "The transform still picks the value".
    fn transform_inverse(&mut self, later: &Self) {
        self.transform_with(later, |diff| !matches!(diff, Diff::Map(_)));
    }

    /// Rebase a stack's remote diff over the inverse of an undo/redo step just
    /// applied. Map keys stay: the step left a key the remote also wrote to
    /// the remote ([`Self::transform_inverse`]), so it is still the remote's
    /// write for the items below in the same row.
    fn transform_remote_over_step(&mut self, step: &Self) {
        self.transform_with(step, |diff| matches!(diff, Diff::Map(_)));
    }

    fn transform_with(&mut self, other: &Self, left_priority: impl Fn(&Diff) -> bool) {
        if other.cid_to_events.is_empty() || self.cid_to_events.is_empty() {
            return;
        }

        for (idx, diff) in self.cid_to_events.iter_mut() {
            if let Some(b_diff) = other.cid_to_events.get(idx) {
                diff.transform(b_diff, left_priority(diff));
            }
        }
    }

    pub fn clear(&mut self) {
        self.cid_to_events.clear();
        self.order.clear();
        self.full_state = false;
        self.changes_only = false;
    }

    pub(crate) fn has_mixed_text_edits(&self) -> bool {
        self.cid_to_events.values().any(|diff| {
            let Diff::Text(text) = diff else {
                return false;
            };
            let mut inserts = false;
            let mut deletes = false;
            for item in text.iter() {
                if let loro_delta::DeltaItem::Replace { value, delete, .. } = item {
                    inserts |= !value.as_str().is_empty();
                    deletes |= *delete > 0;
                }
            }
            inserts && deletes
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ContainerID, &Diff)> + '_ {
        self.order
            .iter()
            .map(|cid| (cid, self.cid_to_events.get(cid).unwrap()))
    }

    #[allow(clippy::should_implement_trait)]
    pub fn into_iter(self) -> impl Iterator<Item = (ContainerID, Diff)> {
        let mut cid_to_events = self.cid_to_events;
        self.order.into_iter().map(move |cid| {
            let d = cid_to_events.remove(&cid).unwrap();
            (cid, d)
        })
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        let order_bytes = self.order.capacity() * std::mem::size_of::<ContainerID>();
        let map_table_bytes = self.cid_to_events.capacity()
            * (std::mem::size_of::<ContainerID>() + std::mem::size_of::<Diff>() + 8);
        let entry_bytes: usize = self
            .cid_to_events
            .iter()
            .map(|(cid, diff)| {
                container_id_estimated_bytes(cid).saturating_add(diff.estimated_bytes())
            })
            .sum();
        order_bytes
            .saturating_add(map_table_bytes)
            .saturating_add(entry_bytes)
    }
}

fn transform_cursor(
    cursor_with_pos: &mut CursorWithPos,
    remote_diff: &DiffBatch,
    doc: &LoroDoc,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
    span: IdSpan,
) {
    // The container an undo recreated, if the item means that one.
    let cid = &remap::resolve_live(
        doc,
        container_remap,
        span,
        &cursor_with_pos.cursor.container,
    );
    let container_changed = *cid != cursor_with_pos.cursor.container;

    if cursor_with_pos.cursor.id.is_none() {
        // We don't need to transform a cursor that always points to the leftmost or rightmost position
        if container_changed {
            cursor_with_pos.cursor.container = cid.clone();
        }
        return;
    }

    if let Some(diff) = remote_diff.cid_to_events.get(cid) {
        let new_pos = diff.transform_cursor(cursor_with_pos.pos.pos, false);
        cursor_with_pos.pos.pos = new_pos;
    };

    let new_pos = cursor_with_pos.pos.pos;
    // Cursors come from the user's `on_push` and may name a missing container
    let Some(handler) = doc.get_handler(cid.clone()) else {
        return;
    };
    match handler {
        crate::handler::Handler::Text(h) => {
            let Some(new_cursor) = h.get_cursor_internal(new_pos, cursor_with_pos.pos.side, false)
            else {
                return;
            };

            cursor_with_pos.cursor = new_cursor;
        }
        crate::handler::Handler::List(h) => {
            let Some(new_cursor) = h.get_cursor(new_pos, cursor_with_pos.pos.side) else {
                return;
            };

            cursor_with_pos.cursor = new_cursor;
        }
        crate::handler::Handler::MovableList(h) => {
            let Some(new_cursor) = h.get_cursor(new_pos, cursor_with_pos.pos.side) else {
                return;
            };

            cursor_with_pos.cursor = new_cursor;
        }
        crate::handler::Handler::Map(_) => {}
        crate::handler::Handler::Tree(_) => {}
        crate::handler::Handler::Unknown(_) => {}
        #[cfg(feature = "counter")]
        crate::handler::Handler::Counter(_) => {}
    }
}

/// The state's version after `event`, a local commit or an import. An
/// attached document's state is at the event's `to`. A commit made in detached
/// editing reports the op log's version there, which also has what was
/// imported since the document was detached; the state is at its own version.
fn state_after_event(
    doc: &std::sync::Weak<crate::LoroDocInner>,
    event: &crate::event::DocDiff,
) -> Frontiers {
    match doc.upgrade().map(LoroDoc::from_inner) {
        Some(doc) if doc.is_detached() => doc.state_frontiers(),
        _ => event.to.clone(),
    }
}

/// Whether the state's way from `seen` to `now` holds changes the undo stacks
/// did not get as events and have to catch up with: `now` is ahead of `seen`,
/// and the way is not one that changed nothing visible.
fn missed_changes(
    doc: &std::sync::Weak<crate::LoroDocInner>,
    seen: &Frontiers,
    now: &Frontiers,
) -> bool {
    !moved_without_visible_change(doc, seen, now) && is_ahead(doc, now, seen)
}

/// Whether the state went from the version `from` to the version `to` in
/// moves that changed nothing visible (`DocState::moved_without_visible_change`):
/// an import whose changes all lose reports no event, and there is nothing in
/// it to catch up with. Both versions must be ones the state was at in that
/// run; lying between two of them is not enough.
fn moved_without_visible_change(
    doc: &std::sync::Weak<crate::LoroDocInner>,
    from: &Frontiers,
    to: &Frontiers,
) -> bool {
    doc.upgrade()
        .is_some_and(|doc| doc.state.lock().moved_without_visible_change(from, to))
}

/// Whether the version `later` holds everything `earlier` does.
fn is_ahead(
    doc: &std::sync::Weak<crate::LoroDocInner>,
    later: &Frontiers,
    earlier: &Frontiers,
) -> bool {
    let Some(doc) = doc.upgrade() else {
        return false;
    };
    let oplog = doc.oplog.lock();
    oplog
        .dag()
        .frontiers_to_vv(later)
        .is_some_and(|vv| earlier.iter().all(|id| vv.includes_id(id)))
}

/// UndoManager is responsible for managing undo/redo from the current peer's perspective.
///
/// Undo/local is local: it cannot be used to undone the changes made by other peers.
/// If you want to undo changes made by other peers, you may need to use the time travel feature.
///
/// PeerID cannot be changed during the lifetime of the UndoManager
pub struct UndoManager {
    peer: Arc<AtomicU64>,
    container_remap: Arc<Mutex<FxHashMap<ContainerID, ContainerID>>>,
    element_remap: Arc<Mutex<movable_list::ElementRemap>>,
    inner: Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>,
    _peer_id_change_sub: Subscription,
    _undo_sub: Subscription,
    doc: LoroDoc,
    /// Dropped last, after every reference to `inner`: the document's undo bytes
    /// shrink here.
    _stats_mark: StatsMarkOnDrop,
}

impl std::fmt::Debug for UndoManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UndoManager")
            .field("peer", &self.peer)
            .field("container_remap", &self.container_remap)
            .field("inner", &self.inner)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoOrRedo {
    Undo,
    Redo,
}

impl UndoOrRedo {
    fn opposite(&self) -> UndoOrRedo {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::Undo,
        }
    }
}

/// When a undo/redo item is pushed, the undo manager will call the on_push callback to get the meta data of the undo item.
/// The returned cursors will be recorded for a new pushed undo item.
pub type OnPush = Box<
    dyn for<'a> Fn(UndoOrRedo, CounterSpan, Option<DiffEvent<'a>>) -> UndoItemMeta + Send + Sync,
>;
/// Called when an undo/redo call performs an item. Not called for an item
/// that leaves the stack another way: evicted by the stack limits, or skipped
/// by an undo/redo call because it would change nothing (`dead_steps`).
pub type OnPop = Box<dyn Fn(UndoOrRedo, CounterSpan, UndoItemMeta) + Send + Sync>;

pub(crate) struct UndoManagerInner {
    /// End counter of the current peer's last processed op in the oplog.
    /// Kept valid across checkouts and peer changes so the next local edit or
    /// undo group always starts from the exact current counter.
    next_counter: Counter,
    undo_stack: Stack,
    redo_stack: Stack,
    processing_undo: bool,
    /// Inverses of the commits made while `processing_undo`: the undo/redo's
    /// own ops, whose inverse is the opposite stack's item. `None` once one
    /// was missing.
    processing_inverses: Option<Vec<Arc<LocalInverse>>>,
    paused: bool,
    /// The document state's version that the stacks are in sync with: every
    /// change of the state up to it reached them as an event (a local commit,
    /// an import). `None`: nothing is claimed yet; the next event or undo/redo
    /// sets it.
    ///
    /// The state can move without such an event: an import into a detached
    /// document shows up when the document is attached again, and a paused
    /// manager keeps its stacks through checkouts without composing them.
    /// So this is compared with where the state actually is, by
    /// [`Self::observe`] for each event and by `UndoManager::catch_up` before
    /// each undo/redo and on resume; a difference is a stretch the stacks
    /// missed ([`Stack::missed`]). No entry point has to report it.
    in_sync_with: Option<Frontiers>,
    last_undo_time: i64,
    merge_interval_in_ms: i64,
    max_stack_size: usize,
    max_undo_bytes: usize,
    exclude_origin_prefixes: Vec<Box<str>>,
    last_popped_selection: Option<Vec<CursorWithPos>>,
    on_push: Option<OnPush>,
    on_pop: Option<OnPop>,
    group: Option<UndoGroup>,
    /// Whether undo/redo skips the steps that would change nothing
    /// (`dead_steps`). Always on outside this crate's tests, which turn it
    /// off to compare against a manager that performs every step.
    skip_dead_steps: bool,
    /// How many dead steps were skipped so far.
    skipped_dead_steps: usize,
}

impl std::fmt::Debug for UndoManagerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UndoManagerInner")
            .field("latest_counter", &self.next_counter)
            .field("undo_stack", &self.undo_stack)
            .field("redo_stack", &self.redo_stack)
            .field("processing_undo", &self.processing_undo)
            .field("last_undo_time", &self.last_undo_time)
            .field("merge_interval", &self.merge_interval_in_ms)
            .field("max_stack_size", &self.max_stack_size)
            .field("exclude_origin_prefixes", &self.exclude_origin_prefixes)
            .field("group", &self.group)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
struct UndoGroup {
    start_counter: Counter,
    affected_cids: FxHashSet<ContainerID>,
}

impl UndoGroup {
    pub fn new(start_counter: Counter) -> Self {
        Self {
            start_counter,
            affected_cids: Default::default(),
        }
    }
}

pub(crate) const MAX_COMPACT_INSERT_CONTAINERS: usize = 16;

/// Merge a subsequent contiguous insertion `(next_pos, next_len)` into an
/// existing compact insertion `(pos, len)` when `next_pos` falls within
/// `pos..=pos + len` without `u32` overflow.
#[inline]
pub(crate) fn try_coalesce_compact_insert(
    pos: u32,
    len: &mut u32,
    next_pos: u32,
    next_len: u32,
) -> bool {
    let Some(max_pos) = pos.checked_add(*len) else {
        return false;
    };
    if next_pos < pos || next_pos > max_pos {
        return false;
    }
    let Some(new_len) = len.checked_add(next_len) else {
        return false;
    };
    *len = new_len;
    true
}

#[derive(Debug, Clone)]
pub(crate) struct CompactInsert {
    pub(crate) cid: ContainerID,
    pub(crate) pos: u32,
    pub(crate) len: u32,
}

/// The inverse of one local commit, recorded while its ops were applied
/// (`txn::LocalInverseRecorder`). Applying `diff` right after `span` gives the
/// state at the commit's deps. See context/undo-log.md.
#[derive(Debug, Clone, Default)]
pub(crate) enum CompactInserts {
    #[default]
    None,
    One(CompactInsert),
    // Boxed to keep `size_of::<CompactInserts>()` compact for single-container
    // commits and memory-budget accounting.
    #[allow(clippy::box_collection)]
    Many(Box<Vec<CompactInsert>>),
}

impl CompactInserts {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::None)
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[CompactInsert] {
        match self {
            Self::None => &[],
            Self::One(entry) => std::slice::from_ref(entry),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [CompactInsert] {
        match self {
            Self::None => &mut [],
            Self::One(entry) => std::slice::from_mut(entry),
            Self::Many(v) => v.as_mut_slice(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, cid: ContainerID, pos: u32, len: u32) {
        let entry = CompactInsert { cid, pos, len };
        match self {
            Self::None => *self = Self::One(entry),
            Self::One(..) => {
                let Self::One(first) = std::mem::take(self) else {
                    unreachable!()
                };
                *self = Self::Many(Box::new(vec![first, entry]));
            }
            Self::Many(v) => v.push(entry),
        }
    }

    /// Merge all entries from `next` into `self` atomically (no partial mutation
    /// on failure). Returns `false` if either side is empty, any container's
    /// insertions are non-contiguous / overflow `u32`, or distinct containers
    /// would exceed `MAX_COMPACT_INSERT_CONTAINERS`.
    fn try_coalesce_from(&mut self, next: &Self) -> bool {
        if self.is_empty() || next.is_empty() {
            return false;
        }
        // Fast path: single container -> same single container (common typing case).
        if let (Self::One(cur), Self::One(nxt)) = (&mut *self, next) {
            if cur.cid == nxt.cid {
                return try_coalesce_compact_insert(cur.pos, &mut cur.len, nxt.pos, nxt.len);
            }
        }
        let mut new_distinct = 0usize;
        for nxt in next.as_slice() {
            if let Some(cur) = self.as_slice().iter().find(|c| c.cid == nxt.cid) {
                let mut probe_len = cur.len;
                if !try_coalesce_compact_insert(cur.pos, &mut probe_len, nxt.pos, nxt.len) {
                    return false;
                }
            } else {
                new_distinct += 1;
            }
        }
        if self.as_slice().len() + new_distinct > MAX_COMPACT_INSERT_CONTAINERS {
            return false;
        }
        for nxt in next.as_slice() {
            if let Some(cur) = self.as_mut_slice().iter_mut().find(|c| c.cid == nxt.cid) {
                let ok = try_coalesce_compact_insert(cur.pos, &mut cur.len, nxt.pos, nxt.len);
                debug_assert!(ok);
            } else {
                self.push(nxt.cid.clone(), nxt.pos, nxt.len);
            }
        }
        true
    }

    fn estimated_heap_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::One(entry) => container_id_estimated_bytes(&entry.cid),
            Self::Many(v) => {
                std::mem::size_of::<Vec<CompactInsert>>()
                    + v.capacity() * std::mem::size_of::<CompactInsert>()
                    + v.iter()
                        .map(|e| container_id_estimated_bytes(&e.cid))
                        .sum::<usize>()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GeneralCommitInverse {
    pub(crate) diff: DiffBatch,
    /// The value each map key written by `span` has right after it. A checkout
    /// reports no change for a key whose value ends where it started (see
    /// [`prune_unchanged_map_entries`]).
    pub(crate) map_values_after: FxHashMap<(ContainerID, crate::InternalString), Option<LoroValue>>,
    /// The identity records of the span's movable-list ops (one per list).
    pub(crate) movable: Vec<movable_list::RecordedInverse>,
    /// Each counter increment of the span, in op order (see
    /// [`counter_inverses`]).
    pub(crate) counter_ops: Vec<(ContainerID, f64)>,
    /// The tree items that move a deleted node back or delete it again (see
    /// [`tree_revive`]).
    pub(crate) tree: tree_revive::Marks,
}

/// Mutual exclusion between pure compact Text/List insertions and general
/// commit inverses is enforced by type.
#[derive(Debug, Clone)]
pub(crate) enum CommitInverseKind {
    Compact(CompactInserts),
    General(Box<GeneralCommitInverse>),
}

#[derive(Debug, Clone)]
pub(crate) struct CommitInverse {
    pub(crate) span: IdSpan,
    pub(crate) kind: CommitInverseKind,
}

/// The counter part of the inverse of `commits` (oldest first) over `span`:
/// as the checkout's counter diff calculator computes it, starting at 0 and
/// subtracting each increment in op order (float addition is not associative,
/// so composing per-op inverses could give another value). Counters created in
/// `span` are left out, as in [`drop_containers_created_in`].
fn counter_inverses<'a>(
    commits: impl Iterator<Item = &'a CommitInverse>,
    span: IdSpan,
    diff: &mut DiffBatch,
) {
    #[cfg(feature = "counter")]
    {
        let mut sums: Vec<(&ContainerID, f64)> = Vec::new();
        for (cid, increment) in commits.flat_map(|c| match &c.kind {
            CommitInverseKind::Compact(_) => [].iter(),
            CommitInverseKind::General(g) => g.counter_ops.iter(),
        }) {
            if created_in(cid, span) {
                continue;
            }
            match sums.iter_mut().find(|(c, _)| *c == cid) {
                Some((_, sum)) => *sum -= increment,
                None => sums.push((cid, 0. - increment)),
            }
        }
        for (cid, sum) in sums {
            diff.order.push(cid.clone());
            diff.cid_to_events.insert(cid.clone(), Diff::Counter(sum));
        }
    }
    #[cfg(not(feature = "counter"))]
    let _ = (commits, span, diff);
}

impl CommitInverse {
    pub(crate) fn compact(span: IdSpan, inserts: CompactInserts) -> Self {
        Self {
            span,
            kind: CommitInverseKind::Compact(inserts),
        }
    }

    pub(crate) fn general(span: IdSpan, general: GeneralCommitInverse) -> Self {
        Self {
            span,
            kind: CommitInverseKind::General(Box::new(general)),
        }
    }

    #[inline]
    fn as_non_empty_compact(&self) -> Option<&CompactInserts> {
        match &self.kind {
            CommitInverseKind::Compact(c) if !c.is_empty() => Some(c),
            _ => None,
        }
    }

    fn try_coalesce_next(&mut self, next: &Self) -> bool {
        let (CommitInverseKind::Compact(cur), CommitInverseKind::Compact(nxt)) =
            (&mut self.kind, &next.kind)
        else {
            return false;
        };
        if !cur.try_coalesce_from(nxt) {
            return false;
        }
        self.span.counter.end = next.span.counter.end;
        true
    }

    fn compose_into(&self, target: &mut DiffBatch) {
        match &self.kind {
            CommitInverseKind::Compact(inserts) => {
                for entry in inserts.as_slice() {
                    match target.cid_to_events.get_mut(&entry.cid) {
                        Some(Diff::Text(text)) => {
                            assert!(
                                !target.full_state,
                                "cannot compose a full-state DiffBatch with an incremental one"
                            );
                            text.delete(entry.pos as usize, entry.len as usize);
                        }
                        Some(Diff::List(list)) => {
                            assert!(
                                !target.full_state,
                                "cannot compose a full-state DiffBatch with an incremental one"
                            );
                            list.delete(entry.pos as usize, entry.len as usize);
                        }
                        Some(_) => {
                            unreachable!("a compact insert inverse must compose with text or list")
                        }
                        None => {
                            let op_diff = compact_insert_to_diff(&entry.cid, entry.pos, entry.len);
                            target.compose_inverse_one(entry.cid.clone(), op_diff);
                        }
                    }
                }
            }
            CommitInverseKind::General(g) => {
                target.compose_inverse_ref(&g.diff);
            }
        }
    }

    fn materialize_diff(&self) -> DiffBatch {
        match &self.kind {
            CommitInverseKind::Compact(inserts) => {
                let mut diff = DiffBatch::default();
                for entry in inserts.as_slice() {
                    let op_diff = compact_insert_to_diff(&entry.cid, entry.pos, entry.len);
                    diff.compose_inverse_one(entry.cid.clone(), op_diff);
                }
                diff
            }
            CommitInverseKind::General(g) => g.diff.clone(),
        }
    }

    /// Applies the rules that make a composed inverse equal what a checkout
    /// from the end of `span` to its deps reports.
    pub(crate) fn finish(&mut self, normalize: bool) {
        let CommitInverseKind::General(g) = &mut self.kind else {
            return;
        };
        for record in &mut g.movable {
            record.mark_created_in(self.span);
        }
        prune_unchanged_map_entries(&mut g.diff, &g.map_values_after);
        drop_containers_created_in(&mut g.diff, self.span);
        if normalize {
            normalize_deltas(&mut g.diff);
        }
    }

    pub(crate) fn has_mixed_text_edits(&self) -> bool {
        match &self.kind {
            CommitInverseKind::Compact(_) => false,
            CommitInverseKind::General(g) => g.diff.has_mixed_text_edits(),
        }
    }

    fn estimated_bytes(&self) -> usize {
        let kind_bytes = match &self.kind {
            CommitInverseKind::Compact(inserts) => inserts.estimated_heap_bytes(),
            CommitInverseKind::General(g) => {
                let map_bytes: usize = g
                    .map_values_after
                    .iter()
                    .map(|((cid, key), v)| {
                        container_id_estimated_bytes(cid)
                            + key.len()
                            + std::mem::size_of::<Option<LoroValue>>()
                            + v.as_ref().map_or(0, |v| {
                                v.estimated_heap_bytes()
                                    .saturating_sub(std::mem::size_of::<LoroValue>())
                            })
                    })
                    .sum();
                std::mem::size_of::<GeneralCommitInverse>()
                    + g.diff.estimated_bytes()
                    + map_bytes
                    + g.counter_ops.len() * std::mem::size_of::<(ContainerID, f64)>()
                    + g.tree.estimated_bytes()
                    + g.movable.iter().map(|r| r.estimated_bytes()).sum::<usize>()
            }
        };
        std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>() + kind_bytes
    }
}

fn compact_insert_to_diff(cid: &ContainerID, pos: u32, len: u32) -> Diff {
    match cid.container_type() {
        loro_common::ContainerType::Text => Diff::Text(
            loro_delta::DeltaRopeBuilder::new()
                .retain(pos as usize, Default::default())
                .delete(len as usize)
                .build(),
        ),
        loro_common::ContainerType::List => Diff::List(
            loro_delta::DeltaRopeBuilder::new()
                .retain(pos as usize, Default::default())
                .delete(len as usize)
                .build(),
        ),
        _ => unreachable!("compact_inserts only stores Text or List insertions"),
    }
}

/// The inverses of a run of local commits, each continuing right after the
/// previous one with no other op in between. Merging an undo item only appends
/// (or coalesces adjacent compact inserts in place); [`Self::seal`] composes
/// them when the item is undone.
#[derive(Debug, Clone)]
pub(crate) struct LocalInverse {
    pub(crate) span: IdSpan,
    /// The deps of the first commit.
    pub(crate) deps: Frontiers,
    /// Oldest first.
    commits: SmallVec<[Arc<CommitInverse>; 1]>,
    /// Cached sum of `c.estimated_bytes()` over `commits` for O(1) size queries.
    commits_bytes: usize,
}

/// A [`LocalInverse`] composed into one inverse of its whole span: what undo
/// used to get by checking the document out at the span's last op and then at
/// its deps.
#[derive(Debug)]
pub(crate) struct SealedInverse {
    pub(crate) span: IdSpan,
    pub(crate) deps: Frontiers,
    pub(crate) diff: DiffBatch,
    pub(crate) movable: Vec<movable_list::RecordedInverse>,
    pub(crate) tree: tree_revive::Marks,
}

impl LocalInverse {
    pub(crate) fn new(commit: CommitInverse, deps: Frontiers) -> Self {
        let commits_bytes = commit.estimated_bytes();
        Self {
            span: commit.span,
            deps,
            commits: smallvec::smallvec![Arc::new(commit)],
            commits_bytes,
        }
    }

    /// `a` followed by `b`, if both are recorded and `b` continues right after
    /// `a` with no other op in between.
    pub(crate) fn chain(
        a: Option<Arc<LocalInverse>>,
        b: Option<&Arc<LocalInverse>>,
    ) -> Option<Arc<LocalInverse>> {
        let (mut a, b) = (a?, b?);
        let continues = b.span.peer == a.span.peer
            && b.span.counter.start == a.span.counter.end
            && b.deps == Frontiers::from_id(a.span.id_last());
        if !continues {
            return None;
        }
        let this = Arc::make_mut(&mut a);
        this.span.counter.end = b.span.counter.end;
        let mut iter = b.commits.iter();
        if let Some(first_b) = iter.next() {
            let mut merged_first = false;
            if let Some(last_a) = this.commits.last_mut() {
                if last_a.as_non_empty_compact().is_some()
                    && first_b.as_non_empty_compact().is_some()
                {
                    let before_bytes = last_a.estimated_bytes();
                    if Arc::make_mut(last_a).try_coalesce_next(first_b) {
                        let after_bytes = last_a.estimated_bytes();
                        this.commits_bytes = this
                            .commits_bytes
                            .saturating_sub(before_bytes)
                            .saturating_add(after_bytes);
                        merged_first = true;
                    }
                }
            }
            if !merged_first {
                this.commits_bytes = this.commits_bytes.saturating_add(first_b.estimated_bytes());
                this.commits.push(first_b.clone());
            }
            for rest in iter {
                this.commits_bytes = this.commits_bytes.saturating_add(rest.estimated_bytes());
                this.commits.push(rest.clone());
            }
        }
        Some(a)
    }

    /// The inverse of the whole span. `None` if it cannot be composed (a
    /// movable list edited by two commits; undo checks out instead).
    pub(crate) fn seal(&self) -> Option<SealedInverse> {
        if let [only] = self.commits.as_slice() {
            let mut diff = only.materialize_diff();
            drop_containers_created_in(&mut diff, self.span);
            counter_inverses(self.commits.iter().map(|c| &**c), self.span, &mut diff);
            let (movable, tree) = match &only.kind {
                CommitInverseKind::Compact(_) => (Vec::new(), Default::default()),
                CommitInverseKind::General(g) => (g.movable.clone(), g.tree.clone()),
            };
            return Some(SealedInverse {
                span: self.span,
                deps: self.deps.clone(),
                diff,
                movable,
                tree,
            });
        }
        if let Some(merged) = self.coalesced_compact_inserts() {
            let mut diff = DiffBatch::default();
            for entry in merged.as_slice() {
                let op_diff = compact_insert_to_diff(&entry.cid, entry.pos, entry.len);
                diff.compose_inverse_one(entry.cid.clone(), op_diff);
            }
            drop_containers_created_in(&mut diff, self.span);
            return Some(SealedInverse {
                span: self.span,
                deps: self.deps.clone(),
                diff,
                movable: Vec::new(),
                tree: Default::default(),
            });
        }
        let mut general = GeneralCommitInverse {
            diff: DiffBatch::default(),
            map_values_after: FxHashMap::default(),
            movable: Vec::new(),
            counter_ops: Vec::new(),
            tree: Default::default(),
        };
        // Each list's records cover one commit; a list edited by two cannot
        // combine them.
        for commit in &self.commits {
            if let CommitInverseKind::General(g) = &commit.kind {
                for r in &g.movable {
                    if general.movable.iter().any(|o| o.cid == r.cid) {
                        return None;
                    }
                    general.movable.push(r.clone());
                }
                general.map_values_after.extend(
                    g.map_values_after
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                general.tree.extend(&g.tree);
            }
        }
        // Newest first: undoing the run undoes its last commit first.
        for commit in self.commits.iter().rev() {
            commit.compose_into(&mut general.diff);
        }
        let mut sealed = CommitInverse::general(self.span, general);
        sealed.finish(true);
        if sealed.has_mixed_text_edits() {
            return None;
        }
        let CommitInverseKind::General(mut general) = sealed.kind else {
            unreachable!()
        };
        counter_inverses(
            self.commits.iter().map(|c| &**c),
            self.span,
            &mut general.diff,
        );
        Some(SealedInverse {
            span: self.span,
            deps: self.deps.clone(),
            diff: general.diff,
            movable: general.movable,
            tree: general.tree,
        })
    }

    fn coalesced_compact_inserts(&self) -> Option<CompactInserts> {
        let mut merged = self.commits.first()?.as_non_empty_compact()?.clone();
        for commit in &self.commits[1..] {
            let next = commit.as_non_empty_compact()?;
            if !merged.try_coalesce_from(next) {
                return None;
            }
        }
        Some(merged)
    }

    fn estimated_bytes(&self) -> usize {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.commits_bytes,
            self.commits
                .iter()
                .map(|c| c.estimated_bytes())
                .sum::<usize>()
        );
        std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
            + if self.commits.spilled() {
                self.commits.capacity() * std::mem::size_of::<Arc<CommitInverse>>()
            } else {
                0
            }
            + self.commits_bytes
    }
}

impl SealedInverse {
    /// The full event-level inverse: the recorded diffs, fitted to the
    /// document's state where they bring tree nodes back
    /// ([`tree_revive::Marks::resolve`]), and the movable lists' positional
    /// diffs, built now ([`movable_list::RecordedInverse::positional_diff`]).
    /// `None` when the step has to check out instead.
    pub(crate) fn full_diff(&self, doc: &LoroDoc) -> Option<DiffBatch> {
        self.fitted(doc, false, |record| record.positional_diff(doc))
    }

    /// For verification, with the document checked out at the step's last op:
    /// the inverse in the form a checkout from there to its deps reports, to
    /// compare with it. `full` is [`Self::full_diff`], whose movable-list
    /// entries are taken as they are. `None` when other peers' later changes
    /// make the two forms differ, so there is nothing to compare.
    pub(crate) fn checkout_form(&self, doc: &LoroDoc, full: &DiffBatch) -> Option<DiffBatch> {
        self.fitted(doc, true, |record| {
            full.cid_to_events.get(&record.cid).cloned()
        })
    }

    /// The recorded diffs, fitted to the document's state
    /// ([`tree_revive::Marks::resolve`], with its `expand`), followed by each
    /// movable list's positional diff as `positional` gives it.
    fn fitted(
        &self,
        doc: &LoroDoc,
        expand: bool,
        positional: impl Fn(&movable_list::RecordedInverse) -> Option<Diff>,
    ) -> Option<DiffBatch> {
        let mut diff = self.diff.clone();
        diff.changes_only = true;
        if !self.tree.is_empty() {
            let movable: Vec<ContainerID> = self.movable.iter().map(|r| r.cid.clone()).collect();
            if !self.tree.resolve(doc, &mut diff, &movable, expand) {
                return None;
            }
        }
        for record in &self.movable {
            if let Some(d) = positional(record) {
                diff.order.push(record.cid.clone());
                diff.cid_to_events.insert(record.cid.clone(), d);
            }
        }
        Some(diff)
    }
}

/// Drops map entries that restore the value a key already has after the span:
/// a checkout reports a key only when its value changes. Entries for keys that
/// did not exist before (unset) always stay, as in a checkout.
pub(crate) fn prune_unchanged_map_entries(
    diff: &mut DiffBatch,
    values_after: &FxHashMap<(ContainerID, crate::InternalString), Option<LoroValue>>,
) {
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Map(m) = d else {
            continue;
        };
        m.updated.retain(|key, restored| {
            if restored.idlp == crate::delta::ResolvedMapValue::new_unset().idlp {
                return true;
            }
            let Some(after) = values_after.get(&(cid.clone(), key.clone())) else {
                return true;
            };
            let restored = restored.value.as_ref().map(|v| v.to_value());
            restored != *after
        });
    }
}

/// Merges adjacent items of the same kind, as the deltas a checkout reports
/// are built. Composing per-op inverses leaves them split (`[delete 1, delete
/// 1]` instead of `[delete 2]`).
pub(crate) fn normalize_deltas(diff: &mut DiffBatch) {
    fn rebuild<V, A>(d: &loro_delta::DeltaRope<V, A>) -> loro_delta::DeltaRope<V, A>
    where
        V: loro_delta::delta_trait::DeltaValue + Clone,
        A: loro_delta::delta_trait::DeltaAttr + Clone,
    {
        let mut out = loro_delta::DeltaRope::new();
        for item in d.iter() {
            out.push(item.clone());
        }
        out
    }
    /// Also joins adjacent text inserts with the same attributes, which come
    /// from different chunks and do not merge by `push`.
    fn rebuild_text(d: &crate::event::TextDiff) -> crate::event::TextDiff {
        let mut items: Vec<crate::event::TextDiffItem> = Vec::new();
        for item in d.iter() {
            if let (
                Some(loro_delta::DeltaItem::Replace {
                    value: last_value,
                    attr: last_attr,
                    delete: last_delete,
                }),
                loro_delta::DeltaItem::Replace {
                    value,
                    attr,
                    delete: 0,
                },
            ) = (items.last_mut(), item)
            {
                if last_attr == attr && *last_delete == 0 {
                    last_value.extend(value.as_str());
                    continue;
                }
            }
            items.push(item.clone());
        }
        let mut out = loro_delta::DeltaRope::new();
        for item in items {
            out.push(item);
        }
        out
    }
    for d in diff.cid_to_events.values_mut() {
        match d {
            Diff::Text(t) => *t = rebuild_text(t),
            Diff::List(l) => *l = rebuild(l),
            _ => {}
        }
    }
}

/// Whether `span`'s ops created `cid`.
pub(crate) fn created_in(cid: &ContainerID, span: IdSpan) -> bool {
    matches!(cid, ContainerID::Normal { peer, counter, .. }
        if span.contains(ID::new(*peer, *counter)))
}

/// Containers created by `span`'s ops do not exist at its deps, so a checkout
/// there reports no diff for them; the inverse must not either.
pub(crate) fn drop_containers_created_in(diff: &mut DiffBatch, span: IdSpan) {
    let created = |cid: &ContainerID| created_in(cid, span);
    if diff.cid_to_events.keys().any(created) {
        diff.cid_to_events.retain(|cid, _| !created(cid));
        diff.order.retain(|cid| !created(cid));
    }
}

type SharedUndoInner = parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>;

/// The undo manager's lock, marking the document's memory statistics stale when
/// released (still under the lock). Undo stacks change outside the document's own
/// locks, e.g. in event callbacks; see `crate::loro::DocStatsDirty`.
struct MarkedUndoGuard<'a> {
    guard: parking_lot::ReentrantMutexGuard<'a, RefCell<UndoManagerInner>>,
    dirty: &'a crate::loro::DocStatsDirty,
}

impl<'a> MarkedUndoGuard<'a> {
    fn lock(inner: &'a SharedUndoInner, dirty: &'a crate::loro::DocStatsDirty) -> Self {
        Self {
            guard: inner.lock(),
            dirty,
        }
    }
}

impl std::ops::Deref for MarkedUndoGuard<'_> {
    type Target = RefCell<UndoManagerInner>;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl Drop for MarkedUndoGuard<'_> {
    fn drop(&mut self) {
        self.dirty.mark();
    }
}

struct StatsMarkOnDrop {
    dirty: Arc<crate::loro::DocStatsDirty>,
    doc: Arc<crate::LoroDocInner>,
}

impl Drop for StatsMarkOnDrop {
    fn drop(&mut self) {
        self.doc
            .active_undo_managers
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
        self.dirty.mark();
    }
}

struct ProcessingUndoGuard {
    inner: Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>,
}

impl Drop for ProcessingUndoGuard {
    fn drop(&mut self) {
        let lock = self.inner.lock();
        let mut inner = lock.borrow_mut();
        inner.processing_undo = false;
        inner.processing_inverses = None;
    }
}

/// Incremental refcount index of container IDs referenced by any `StackItem`'s
/// `affected_cids` or `meta.cursors`, kept separate from `Stack::stack` so
/// split borrows update the index in place without temporary Vecs.
#[derive(Debug, Default)]
struct RelevantCidIndex {
    counts: FxHashMap<ContainerID, usize>,
    heap_bytes: usize,
    unknown_affected_count: usize,
}

impl RelevantCidIndex {
    #[inline]
    fn estimated_bytes(&self) -> usize {
        self.counts.capacity()
            * (std::mem::size_of::<ContainerID>() + std::mem::size_of::<usize>() + 8)
            + self.heap_bytes
    }

    #[inline]
    fn inc(&mut self, cid: &ContainerID, cached_bytes: &mut Option<usize>) {
        if let Some(count) = self.counts.get_mut(cid) {
            *count += 1;
        } else {
            let before = cached_bytes.is_some().then(|| self.estimated_bytes());
            self.counts.insert(cid.clone(), 1);
            self.heap_bytes = self
                .heap_bytes
                .saturating_add(container_id_estimated_bytes(cid));
            if let (Some(cached), Some(before)) = (cached_bytes, before) {
                *cached = cached
                    .saturating_sub(before)
                    .saturating_add(self.estimated_bytes());
            }
        }
    }

    #[inline]
    fn dec(&mut self, cid: &ContainerID, cached_bytes: &mut Option<usize>) {
        if let Some(count) = self.counts.get_mut(cid) {
            *count -= 1;
            if *count == 0 {
                let before = cached_bytes.is_some().then(|| self.estimated_bytes());
                self.counts.remove(cid);
                self.heap_bytes = self
                    .heap_bytes
                    .saturating_sub(container_id_estimated_bytes(cid));
                if self.counts.is_empty()
                    || self.counts.capacity() > self.counts.len().saturating_mul(2).max(16)
                {
                    self.counts.shrink_to_fit();
                }
                if let (Some(cached), Some(before)) = (cached_bytes, before) {
                    *cached = cached
                        .saturating_sub(before)
                        .saturating_add(self.estimated_bytes());
                }
            }
        }
    }

    fn index_item(&mut self, item: &StackItem, cached_bytes: &mut Option<usize>) {
        if item.affected_cids.is_empty() {
            self.unknown_affected_count += 1;
        } else {
            for cid in &item.affected_cids {
                self.inc(cid, cached_bytes);
            }
        }
        for c in &item.meta.cursors {
            self.inc(&c.cursor.container, cached_bytes);
        }
    }

    fn unindex_item(&mut self, item: &StackItem, cached_bytes: &mut Option<usize>) {
        if item.affected_cids.is_empty() {
            self.unknown_affected_count -= 1;
        } else {
            for cid in &item.affected_cids {
                self.dec(cid, cached_bytes);
            }
        }
        for c in &item.meta.cursors {
            self.dec(&c.cursor.container, cached_bytes);
        }
    }

    fn clear(&mut self) {
        self.counts.clear();
        self.counts.shrink_to_fit();
        self.heap_bytes = 0;
        self.unknown_affected_count = 0;
    }

    #[inline]
    fn is_zero_capacity(&self) -> bool {
        self.counts.capacity() == 0
    }

    #[inline]
    fn has_unknown(&self) -> bool {
        self.unknown_affected_count > 0
    }

    #[inline]
    fn contains(&self, cid: &ContainerID) -> bool {
        self.counts.contains_key(cid)
    }
}

#[derive(Debug)]
struct Stack {
    stack: VecDeque<(VecDeque<StackItem>, Arc<Mutex<DiffBatch>>)>,
    size: usize,
    cached_bytes: Option<usize>,
    /// Rows whose recorded changes lack a stretch of the state's history,
    /// `(row, from, to)`: the state moved from `from` to `to` without an
    /// event the manager composed (`UndoManagerInner::in_sync_with`).
    /// `UndoManager::catch_up` reads the stretch from history and composes it
    /// onto the row before the stacks are used.
    missed: Vec<(Arc<Mutex<DiffBatch>>, Frontiers, Frontiers)>,
    relevant_cids: RelevantCidIndex,
}

#[derive(Debug, Clone)]
struct StackItem {
    span: CounterSpan,
    meta: UndoItemMeta,
    affected_cids: FxHashSet<ContainerID>,
    /// The inverse of the item's ops, when every op of it was recorded and
    /// they form one run with no other op in between. Undo then uses it
    /// instead of checking the document out.
    inverse: Option<Arc<LocalInverse>>,
}

impl StackItem {
    fn estimated_bytes(&self) -> usize {
        let value_bytes = self
            .meta
            .value
            .estimated_heap_bytes()
            .saturating_sub(std::mem::size_of::<LoroValue>());
        let cursors_bytes = self.meta.cursors.capacity() * std::mem::size_of::<CursorWithPos>()
            + self
                .meta
                .cursors
                .iter()
                .map(|c| container_id_estimated_bytes(&c.cursor.container))
                .sum::<usize>();
        let cids_bytes = self.affected_cids.capacity() * (std::mem::size_of::<ContainerID>() + 8)
            + self
                .affected_cids
                .iter()
                .map(container_id_estimated_bytes)
                .sum::<usize>();
        let inverse_bytes = self.inverse.as_ref().map_or(0, |inv| inv.estimated_bytes());
        std::mem::size_of::<Self>()
            .saturating_add(value_bytes)
            .saturating_add(cursors_bytes)
            .saturating_add(cids_bytes)
            .saturating_add(inverse_bytes)
    }
}

/// The metadata of an undo item.
///
/// The cursors inside the metadata will be transformed by remote operations as well.
/// So that when the item is popped, users can restore the cursors position correctly.
#[derive(Debug, Default, Clone)]
pub struct UndoItemMeta {
    pub value: LoroValue,
    pub cursors: Vec<CursorWithPos>,
}

#[derive(Debug, Clone)]
pub struct CursorWithPos {
    pub cursor: Cursor,
    pub pos: AbsolutePosition,
}

impl UndoItemMeta {
    pub fn new() -> Self {
        Self {
            value: LoroValue::Null,
            cursors: Default::default(),
        }
    }

    /// It's assumed that the cursor is just acquired before the ops that
    /// need to be undo/redo.
    ///
    /// We need to rely on the validity of the original pos value
    pub fn add_cursor(&mut self, cursor: &Cursor) {
        self.cursors.push(CursorWithPos {
            cursor: cursor.clone(),
            pos: AbsolutePosition {
                pos: cursor.origin_pos,
                side: cursor.side,
            },
        });
    }

    pub fn set_value(&mut self, value: LoroValue) {
        self.value = value;
    }
}

type StackRow = (VecDeque<StackItem>, Arc<Mutex<DiffBatch>>);

impl Stack {
    pub fn new() -> Self {
        let mut stack = VecDeque::new();
        stack.push_back((VecDeque::new(), Arc::new(Mutex::new(Default::default()))));
        Stack {
            stack,
            size: 0,
            cached_bytes: None,
            missed: Vec::new(),
            relevant_cids: RelevantCidIndex::default(),
        }
    }

    /// The step the next undo/redo looks at first.
    fn top_item(&self) -> Option<&StackItem> {
        self.stack.iter().rev().find_map(|(items, _)| items.back())
    }

    /// Drops the top steps that would change nothing, until one is kept (see
    /// `dead_steps`). `judge` gets a step and the changes recorded after it,
    /// and returns a dead step's inverse.
    ///
    /// Dropping a step does to this stack what performing it as a no-op did:
    /// the changes recorded after it are rebased over its inverse, for the
    /// steps below. Its metadata goes with it. No `on_pop` is fired: the
    /// user did not undo the step.
    fn drop_dead_top_steps(
        &mut self,
        judge: &mut dyn FnMut(&StackItem, &DiffBatch) -> Option<DiffBatch>,
    ) -> usize {
        debug_assert!(self.missed.is_empty());
        let mut dropped = 0;
        // A step with no recorded inverse is never judged: leave the rows as
        // they are.
        while self.top_item().is_some_and(|top| top.inverse.is_some()) {
            let Some((item, recorded)) = self.pop() else {
                break;
            };
            let verdict = judge(&item, &recorded.lock());
            match verdict {
                Some(inverse) => {
                    recorded.lock().transform_remote_over_step(&inverse);
                    dropped += 1;
                }
                None => {
                    self.restore_popped(item, &recorded);
                    break;
                }
            }
        }
        dropped
    }

    /// Peek the top-most StackItem's metadata without modifying the stack.
    ///
    /// Returns None if the stack is empty.
    fn peek_top_meta(&self) -> Option<UndoItemMeta> {
        if self.is_empty() {
            return None;
        }

        for (items, _) in self.stack.iter().rev() {
            if let Some(item) = items.back() {
                return Some(item.meta.clone());
            }
        }

        None
    }

    /// Peek the top-most StackItem's counter span without modifying the stack.
    ///
    /// Returns None if the stack is empty.
    fn peek_top_span(&self) -> Option<CounterSpan> {
        self.stack
            .iter()
            .rev()
            .find_map(|(items, _)| items.back().map(|item| item.span))
    }

    pub fn pop(&mut self) -> Option<(StackItem, Arc<Mutex<DiffBatch>>)> {
        self.cached_bytes = None;
        while self.stack.back().unwrap().0.is_empty() && self.stack.len() > 1 {
            let (_, diff) = self.stack.pop_back().unwrap();
            let diff = diff.lock();
            if !diff.cid_to_events.is_empty() {
                self.stack.back_mut().unwrap().1.lock().compose(&diff);
            }
        }

        if self.stack.len() == 1 && self.stack.back().unwrap().0.is_empty() {
            // If the stack is empty, we need to clear the remote diff
            self.stack.back_mut().unwrap().1.lock().clear();
            return None;
        }

        self.size -= 1;
        let (popped, remote_diff) = {
            let last = self.stack.back_mut().unwrap();
            (last.0.pop_back(), last.1.clone())
        };
        if let Some(item) = popped {
            self.relevant_cids
                .unindex_item(&item, &mut self.cached_bytes);
            Some((item, remote_diff))
        } else {
            None
        }
        // If this row in stack is empty, we don't pop it right away
        // Because we still need the remote diff to be available.
        // Cursor position transformation relies on the remote diff in the same row.
    }

    #[allow(unused)]
    pub fn push(&mut self, span: CounterSpan, meta: UndoItemMeta) {
        self.push_with_cids(span, meta, Default::default())
    }

    pub fn push_with_cids(
        &mut self,
        span: CounterSpan,
        meta: UndoItemMeta,
        affected_cids: FxHashSet<ContainerID>,
    ) {
        self.push_with_merge_cids(span, meta, affected_cids, None, false, None)
    }

    fn push_with_cids_and_inverse(
        &mut self,
        span: CounterSpan,
        meta: UndoItemMeta,
        affected_cids: FxHashSet<ContainerID>,
        inverse: Option<Arc<LocalInverse>>,
    ) {
        self.push_with_merge_cids(span, meta, affected_cids, inverse, false, None)
    }

    fn restore_popped(&mut self, item: StackItem, remote_diff: &Arc<Mutex<DiffBatch>>) {
        self.cached_bytes = None;
        self.relevant_cids.index_item(&item, &mut self.cached_bytes);
        let last = self.stack.back_mut().unwrap();
        assert!(
            Arc::ptr_eq(&last.1, remote_diff),
            "failed undo lost its remote-diff row"
        );
        last.0.push_back(item);
        self.size += 1;
    }

    #[allow(unused)]
    pub fn push_with_merge(
        &mut self,
        span: CounterSpan,
        meta: UndoItemMeta,
        can_merge: bool,
        group: Option<&UndoGroup>,
    ) {
        self.push_with_merge_cids(span, meta, Default::default(), None, can_merge, group);
    }

    fn should_start_new_row_for_remote_diff(&self, group: Option<&UndoGroup>) -> bool {
        let last = self.stack.back().unwrap();
        let last_remote_diff = last.1.lock();
        if last_remote_diff.cid_to_events.is_empty() {
            return false;
        }
        let is_disjoint_group = group.is_some_and(|g| {
            g.affected_cids.iter().all(|cid| {
                last_remote_diff
                    .cid_to_events
                    .get(cid)
                    .is_none_or(|diff| diff.is_empty())
            })
        });
        !is_disjoint_group
    }

    /// Merge `span` into the top `StackItem` when contiguous (`last_span.span.end == span.start`).
    /// Updates `relevant_cids` and `cached_bytes` in place without intermediate Vecs.
    fn try_merge_top_item<'a>(
        &mut self,
        span: CounterSpan,
        inverse: Option<&Arc<LocalInverse>>,
        incoming_cids: impl ExactSizeIterator<Item = &'a ContainerID>,
    ) -> bool {
        let Self {
            stack,
            cached_bytes,
            relevant_cids,
            ..
        } = self;
        let Some(last_span) = stack.back_mut().and_then(|last| last.0.back_mut()) else {
            return false;
        };
        if last_span.span.end != span.start {
            return false;
        }
        let before_bytes = cached_bytes.is_some().then(|| last_span.estimated_bytes());
        last_span.span.end = span.end;
        last_span.inverse = LocalInverse::chain(last_span.inverse.take(), inverse);
        // An empty set means the checkpoint's containers are unknown.
        // Merging a known span cannot make that older span known.
        if last_span.affected_cids.is_empty() {
            // Already counted in `unknown_affected_count`.
        } else if incoming_cids.len() == 0 {
            for cid in last_span.affected_cids.drain() {
                relevant_cids.dec(&cid, cached_bytes);
            }
            relevant_cids.unknown_affected_count += 1;
        } else {
            for cid in incoming_cids {
                if !last_span.affected_cids.contains(cid) {
                    last_span.affected_cids.insert(cid.clone());
                    relevant_cids.inc(cid, cached_bytes);
                }
            }
        }
        if let (Some(cached), Some(before)) = (cached_bytes, before_bytes) {
            let after = last_span.estimated_bytes();
            *cached = cached.saturating_sub(before).saturating_add(after);
        }
        true
    }

    /// Fast merge into the top `StackItem` directly from an event's container
    /// diffs without allocating an intermediate `FxHashSet<ContainerID>`.
    /// Returns `true` if merged into the top item.
    fn try_merge_top_from_events(
        &mut self,
        span: CounterSpan,
        events: &[&ContainerDiff],
        inverse: Option<&Arc<LocalInverse>>,
        group: Option<&UndoGroup>,
    ) -> bool {
        if self.should_start_new_row_for_remote_diff(group) {
            return false;
        }
        self.try_merge_top_item(span, inverse, events.iter().map(|item| &item.id))
    }

    pub fn push_with_merge_cids(
        &mut self,
        span: CounterSpan,
        meta: UndoItemMeta,
        affected_cids: FxHashSet<ContainerID>,
        inverse: Option<Arc<LocalInverse>>,
        can_merge: bool,
        group: Option<&UndoGroup>,
    ) {
        let should_create_new_entry = self.should_start_new_row_for_remote_diff(group);

        if should_create_new_entry {
            let old_rows_cap = self.stack.capacity();
            let item = StackItem {
                span,
                meta,
                affected_cids,
                inverse,
            };
            self.relevant_cids.index_item(&item, &mut self.cached_bytes);
            let item_bytes = self.cached_bytes.is_some().then(|| item.estimated_bytes());
            let mut v = VecDeque::new();
            v.push_back(item);
            let row_items_cap_bytes = v.capacity() * std::mem::size_of::<StackItem>();
            self.stack
                .push_back((v, Arc::new(Mutex::new(DiffBatch::default()))));
            if let (Some(cached), Some(item_bytes)) = (&mut self.cached_bytes, item_bytes) {
                let added_rows_bytes =
                    (self.stack.capacity() - old_rows_cap) * std::mem::size_of::<StackRow>();
                *cached = cached
                    .saturating_add(added_rows_bytes)
                    .saturating_add(row_items_cap_bytes)
                    .saturating_add(item_bytes);
            }
            self.size += 1;
            return;
        }

        // Try to merge with the previous entry if allowed
        if can_merge && self.try_merge_top_item(span, inverse.as_ref(), affected_cids.iter()) {
            return;
        }

        // Add as a new item to the existing entry
        self.size += 1;
        let item = StackItem {
            span,
            meta,
            affected_cids,
            inverse,
        };
        self.relevant_cids.index_item(&item, &mut self.cached_bytes);
        let item_bytes = self.cached_bytes.is_some().then(|| item.estimated_bytes());
        let last = self.stack.back_mut().unwrap();
        let old_items_cap = last.0.capacity();
        last.0.push_back(item);
        if let (Some(cached), Some(item_bytes)) = (&mut self.cached_bytes, item_bytes) {
            let added_cap_bytes =
                (last.0.capacity() - old_items_cap) * std::mem::size_of::<StackItem>();
            *cached = cached
                .saturating_add(added_cap_bytes)
                .saturating_add(item_bytes);
        }
    }

    pub fn compose_remote_event(&mut self, diff: &[&ContainerDiff]) {
        if self.is_empty() {
            return;
        }
        self.cached_bytes = None;

        let remote_diff = &mut self.stack.back_mut().unwrap().1;
        let mut remote_diff = remote_diff.lock();
        for e in diff {
            // Transform against what actually changed. A re-activated mergeable child's event
            // is its full state, but its content (and the undo items' positions in it) stayed.
            let Some(change) = e.change() else {
                continue;
            };
            if let Some(d) = remote_diff.cid_to_events.get_mut(&e.id) {
                d.compose_ref(change);
            } else {
                remote_diff
                    .cid_to_events
                    .insert(e.id.clone(), change.clone());
                remote_diff.order.push(e.id.clone());
            }
        }
    }

    /// The state moved from `from` to `to` without an event (see
    /// [`Self::missed`]). That belongs after everything the last row has
    /// recorded and before whatever comes next, so the row is closed: later
    /// changes and items go to a new row.
    fn seal_missed_changes(&mut self, from: &Frontiers, to: &Frontiers) {
        if self.size == 0 {
            return;
        }
        self.cached_bytes = None;
        let row = self.stack.back().unwrap().1.clone();
        self.missed.push((row, from.clone(), to.clone()));
        self.stack
            .push_back((VecDeque::new(), Arc::new(Mutex::new(Default::default()))));
    }

    /// A step recreated containers: each copy starts with the changes
    /// recorded for its original (`remap::copy_recorded_changes`).
    fn copy_recorded_changes(&mut self, copies: &[(ContainerID, ContainerID)]) {
        self.cached_bytes = None;
        for (_, recorded) in self.stack.iter() {
            remap::copy_recorded_changes(copies, &mut recorded.lock());
        }
    }

    pub fn transform_based_on_this_delta(&mut self, diff: &DiffBatch) {
        if self.stack.is_empty() {
            return;
        }
        self.cached_bytes = None;
        let remote_diff = &mut self.stack.back_mut().unwrap().1;
        remote_diff.lock().transform_remote_over_step(diff);
    }

    pub fn clear(&mut self) {
        if self.size == 0
            && self.stack.len() == 1
            && self.stack[0].0.is_empty()
            && self.stack[0].1.lock().cid_to_events.is_empty()
            && self.relevant_cids.is_zero_capacity()
        {
            return;
        }
        self.missed.clear();
        self.relevant_cids.clear();
        self.stack.truncate(1);
        if let Some((items, diff)) = self.stack.front_mut() {
            items.clear();
            diff.lock().clear();
        } else {
            self.stack
                .push_back((VecDeque::new(), Arc::new(Mutex::new(Default::default()))));
        }
        self.size = 0;
        if self.cached_bytes.is_some() {
            self.cached_bytes = Some(self.recompute_estimated_bytes());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    pub fn len(&self) -> usize {
        self.size
    }

    fn ensure_trailing_empty_row(&mut self) {
        if self.stack.is_empty() {
            let old_cap = self.stack.capacity();
            self.stack
                .push_back((VecDeque::new(), Arc::new(Mutex::new(Default::default()))));
            if let Some(cached) = &mut self.cached_bytes {
                *cached = cached.saturating_add(
                    (self.stack.capacity() - old_cap) * std::mem::size_of::<StackRow>(),
                );
            }
        }
    }

    fn pop_front(&mut self) {
        let track = self.cached_bytes.is_some();
        self.pop_front_inner(track);
    }

    /// Returns the change to this stack's byte estimate without walking retained items.
    fn pop_front_inner(&mut self, account_bytes: bool) -> usize {
        if self.is_empty() {
            return 0;
        }
        let account = account_bytes || self.cached_bytes.is_some();
        let mut freed = 0usize;
        while self
            .stack
            .front()
            .is_some_and(|(items, _)| items.is_empty())
        {
            let (items, diff) = self.stack.pop_front().unwrap();
            if account {
                freed = freed
                    .saturating_add(items.capacity() * std::mem::size_of::<StackItem>())
                    .saturating_add(diff.lock().estimated_bytes());
            }
        }
        self.size -= 1;
        let item = {
            let first = self.stack.front_mut().unwrap();
            let item = first.0.pop_front().expect("nonempty undo row");
            if account {
                freed = freed.saturating_add(item.estimated_bytes());
            }
            if first.0.is_empty() {
                let (items, diff) = self.stack.pop_front().unwrap();
                if account {
                    freed = freed
                        .saturating_add(items.capacity() * std::mem::size_of::<StackItem>())
                        .saturating_add(diff.lock().estimated_bytes());
                }
            }
            item
        };
        if let Some(cached) = &mut self.cached_bytes {
            *cached = cached.saturating_sub(freed);
        }
        let before_idx = account.then(|| self.relevant_cids.estimated_bytes());
        self.relevant_cids
            .unindex_item(&item, &mut self.cached_bytes);
        if let Some(before_idx) = before_idx {
            let after_idx = self.relevant_cids.estimated_bytes();
            freed = freed.saturating_add(before_idx.saturating_sub(after_idx));
        }
        // Empty rows contain no nested allocations; the outer deque keeps its capacity.
        self.ensure_trailing_empty_row();
        freed
    }

    fn set_top_meta(&mut self, meta: UndoItemMeta) {
        let Self {
            stack,
            cached_bytes,
            relevant_cids,
            ..
        } = self;
        let Some(last) = stack.back_mut().and_then(|top| top.0.back_mut()) else {
            return;
        };
        let before = cached_bytes.is_some().then(|| last.estimated_bytes());
        let old = std::mem::replace(&mut last.meta, meta);
        if let (Some(cached), Some(before)) = (cached_bytes.as_mut(), before) {
            let after = last.estimated_bytes();
            *cached = cached.saturating_sub(before).saturating_add(after);
        }
        for c in &old.cursors {
            relevant_cids.dec(&c.cursor.container, cached_bytes);
        }
        for c in &last.meta.cursors {
            relevant_cids.inc(&c.cursor.container, cached_bytes);
        }
    }

    fn recompute_estimated_bytes(&self) -> usize {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.relevant_cids.heap_bytes,
            self.relevant_cids
                .counts
                .keys()
                .map(container_id_estimated_bytes)
                .sum::<usize>()
        );
        let rows_vec_bytes = self.stack.capacity() * std::mem::size_of::<StackRow>();
        let content_bytes: usize = self
            .stack
            .iter()
            .map(|(items, remote_diff)| {
                let items_bytes = items.capacity() * std::mem::size_of::<StackItem>()
                    + items.iter().map(StackItem::estimated_bytes).sum::<usize>();
                items_bytes.saturating_add(remote_diff.lock().estimated_bytes())
            })
            .sum();
        rows_vec_bytes
            .saturating_add(content_bytes)
            .saturating_add(self.relevant_cids.estimated_bytes())
    }

    fn ensure_cached_bytes(&mut self) -> usize {
        if let Some(bytes) = self.cached_bytes {
            #[cfg(debug_assertions)]
            debug_assert_eq!(bytes, self.recompute_estimated_bytes());
            return bytes;
        }
        let bytes = self.recompute_estimated_bytes();
        self.cached_bytes = Some(bytes);
        bytes
    }

    fn estimated_bytes(&self) -> usize {
        if let Some(bytes) = self.cached_bytes {
            #[cfg(debug_assertions)]
            debug_assert_eq!(bytes, self.recompute_estimated_bytes());
            return bytes;
        }
        self.recompute_estimated_bytes()
    }

    #[inline]
    fn has_unknown_affected_cids(&self) -> bool {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.relevant_cids.has_unknown(),
            self.stack
                .iter()
                .any(|(items, _)| items.iter().any(|item| item.affected_cids.is_empty()))
        );
        self.relevant_cids.has_unknown()
    }

    #[inline]
    fn has_relevant_cid(&self, cid: &ContainerID) -> bool {
        self.relevant_cids.contains(cid)
    }
}

impl Default for Stack {
    fn default() -> Self {
        Stack::new()
    }
}

#[cfg(test)]
thread_local! {
    static UNDO_SIZE_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl UndoManagerInner {
    fn new(last_counter: Counter) -> Self {
        Self {
            next_counter: last_counter,
            undo_stack: Default::default(),
            redo_stack: Default::default(),
            processing_undo: false,
            processing_inverses: None,
            paused: false,
            in_sync_with: None,
            merge_interval_in_ms: 0,
            last_undo_time: 0,
            max_stack_size: usize::MAX,
            max_undo_bytes: usize::MAX,
            exclude_origin_prefixes: vec![],
            last_popped_selection: None,
            on_pop: None,
            on_push: None,
            group: None,
            skip_dead_steps: true,
            skipped_dead_steps: 0,
        }
    }

    /// Returns true if a given container diff is disjoint with the current group.
    /// They are disjoint if they have no overlap in changed container ids.
    fn is_disjoint_with_group(&self, diff: &[&ContainerDiff]) -> bool {
        let Some(group) = &self.group else {
            return false;
        };

        diff.iter().all(|d| !group.affected_cids.contains(&d.id))
    }

    fn record_checkpoint(this: &RefCell<Self>, latest_counter: Counter, event: Option<DiffEvent>) {
        Self::record_checkpoint_at(this, latest_counter, event, None);
    }

    fn record_checkpoint_at(
        this: &RefCell<Self>,
        latest_counter: Counter,
        event: Option<DiffEvent>,
        now: Option<Timestamp>,
    ) {
        let previous = this.borrow().next_counter;

        if latest_counter == previous {
            return;
        }

        let span = CounterSpan::new(previous, latest_counter);
        // Usable only if it covers exactly the ops of this checkpoint.
        let inverse = event
            .as_ref()
            .and_then(|e| e.event_meta.local_inverse.clone())
            .filter(|inv| inv.span.counter == span);

        if let (Some(group), Some(ev)) = (&mut this.borrow_mut().group, event.as_ref()) {
            for item in ev.events {
                if !group.affected_cids.contains(&item.id) {
                    group.affected_cids.insert(item.id.clone());
                }
            }
        }

        let has_on_push = this.borrow().on_push.is_some();
        if !has_on_push {
            let mut this = this.borrow_mut();
            let this: &mut Self = &mut this;
            let group_should_merge = this
                .group
                .as_ref()
                .is_some_and(|g| previous != g.start_counter);
            if !this.undo_stack.is_empty() && group_should_merge {
                if let Some(ev) = event.as_ref() {
                    if this.undo_stack.try_merge_top_from_events(
                        span,
                        ev.events,
                        inverse.as_ref(),
                        this.group.as_ref(),
                    ) {
                        this.next_counter = latest_counter;
                        this.redo_stack.clear();
                        this.trim_undo_stack();
                        return;
                    }
                }
            }
        }

        let affected_cids: FxHashSet<ContainerID> = event
            .iter()
            .flat_map(|e| e.events.iter().map(|item| item.id.clone()))
            .collect();

        let now = now.unwrap_or_else(|| get_sys_timestamp() as Timestamp);
        let meta = this
            .borrow()
            .on_push
            .as_ref()
            .map(|x| x(UndoOrRedo::Undo, span, event))
            .unwrap_or_default();

        let mut this = this.borrow_mut();
        let this: &mut Self = &mut this;
        // A backwards wall clock must not merge otherwise separate undo items.
        let elapsed = now - this.last_undo_time;
        let in_merge_interval = (0..this.merge_interval_in_ms).contains(&elapsed);

        // If group is active, but there is nothing in the group, don't merge.
        // If the group is active and it's not the first push in the group, merge.
        let group_should_merge = this
            .group
            .as_ref()
            .is_some_and(|g| previous != g.start_counter);

        // An open group decides on its own: its first push starts a new item
        // even inside the merge interval, as `group_start` promises.
        let should_merge = !this.undo_stack.is_empty()
            && if this.group.is_some() {
                group_should_merge
            } else {
                in_merge_interval
            };

        let previous_len = this.undo_stack.len();
        if should_merge {
            this.undo_stack.push_with_merge_cids(
                span,
                meta,
                affected_cids,
                inverse,
                true,
                this.group.as_ref(),
            );
        } else {
            this.undo_stack
                .push_with_cids_and_inverse(span, meta, affected_cids, inverse);
        }
        // A requested merge can still create an item (e.g. after an import).
        // Only an actual merge keeps the previous item's window.
        if this.undo_stack.len() > previous_len {
            this.last_undo_time = now;
        }

        this.next_counter = latest_counter;
        this.redo_stack.clear();
        this.trim_undo_stack();
    }

    pub(crate) fn used_bytes(&self) -> usize {
        #[cfg(test)]
        UNDO_SIZE_WALKS.with(|n| n.set(n.get() + 1));
        self.undo_stack
            .estimated_bytes()
            .saturating_add(self.redo_stack.estimated_bytes())
    }

    pub(crate) fn set_max_undo_bytes_from_doc(&mut self, max_bytes: usize) {
        self.max_undo_bytes = max_bytes;
        self.shrink_to_fit();
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        if self.max_undo_bytes == usize::MAX {
            return;
        }
        #[cfg(test)]
        if self.undo_stack.cached_bytes.is_none() || self.redo_stack.cached_bytes.is_none() {
            UNDO_SIZE_WALKS.with(|n| n.set(n.get() + 1));
        }
        let mut used_bytes = self
            .undo_stack
            .ensure_cached_bytes()
            .saturating_add(self.redo_stack.ensure_cached_bytes());
        while used_bytes > self.max_undo_bytes {
            let before = used_bytes;
            if !self.undo_stack.is_empty() {
                let _ = self.undo_stack.pop_front_inner(true);
            } else if !self.redo_stack.is_empty() {
                let _ = self.redo_stack.pop_front_inner(true);
            } else {
                break;
            }
            used_bytes = self
                .undo_stack
                .ensure_cached_bytes()
                .saturating_add(self.redo_stack.ensure_cached_bytes());
            if used_bytes >= before && self.undo_stack.is_empty() && self.redo_stack.is_empty() {
                break;
            }
        }
    }

    /// An event that moves the state `from -> to` is about to be recorded in
    /// the stacks. If the state was not at `from` when the stacks were last
    /// in sync, it moved in between without an event: note that stretch
    /// before the event is recorded, so it keeps its place in time.
    ///
    /// `missed(earlier, later)` says whether that stretch holds changes the
    /// stacks have to catch up with: it leads forward, and something visible
    /// changed in it (see `UndoManager::catch_up`).
    fn observe(
        &mut self,
        from: &Frontiers,
        to: Frontiers,
        missed: impl Fn(&Frontiers, &Frontiers) -> bool,
    ) {
        if let Some(seen) = self.in_sync_with.take().filter(|seen| seen != from) {
            if missed(&seen, from) {
                self.undo_stack.seal_missed_changes(&seen, from);
                self.redo_stack.seal_missed_changes(&seen, from);
            }
        }
        self.in_sync_with = Some(to);
    }

    fn compose_remote_event(
        &mut self,
        diff: &[&ContainerDiff],
        remap: &FxHashMap<ContainerID, ContainerID>,
    ) {
        if self.undo_stack.is_empty() && self.redo_stack.is_empty() {
            return;
        }

        if self.undo_stack.has_unknown_affected_cids()
            || self.redo_stack.has_unknown_affected_cids()
        {
            self.undo_stack.compose_remote_event(diff);
            self.redo_stack.compose_remote_event(diff);
            return;
        }

        let filtered: SmallVec<[&ContainerDiff; 8]> = diff
            .iter()
            .copied()
            .filter(|e| {
                matches!(e.diff, Diff::Tree(_))
                    || self.undo_stack.has_relevant_cid(&e.id)
                    || self.redo_stack.has_relevant_cid(&e.id)
                    || self
                        .last_popped_selection
                        .as_ref()
                        .is_some_and(|sel| sel.iter().any(|c| c.cursor.container == e.id))
                    || self
                        .group
                        .as_ref()
                        .is_some_and(|g| g.affected_cids.contains(&e.id))
                    || remap.contains_key(&e.id)
                    || remap.values().any(|new_cid| new_cid == &e.id)
            })
            .collect();
        if filtered.is_empty() {
            return;
        }

        self.undo_stack.compose_remote_event(&filtered);
        self.redo_stack.compose_remote_event(&filtered);
    }

    fn trim_undo_stack(&mut self) {
        while self.undo_stack.len() > self.max_stack_size {
            self.undo_stack.pop_front();
        }
        self.shrink_to_fit();
    }
}

fn get_counter_end(doc: &LoroDoc, peer: PeerID) -> Counter {
    doc.oplog().lock().vv().get(&peer).cloned().unwrap_or(0)
}

impl UndoManager {
    /// Brings the stacks in sync with the document state
    /// ([`UndoManagerInner::in_sync_with`]): if the state is ahead of where
    /// the last event left it, that stretch is noted, and every noted stretch
    /// is read from history and composed onto the row that was current when
    /// it happened ([`Stack::missed`]). Runs before every undo/redo and on
    /// resume.
    ///
    /// Each distinct stretch is read once, as the changes-only diff between
    /// its two versions (`LoroDoc::diff_events`: a checkout there and back).
    /// The diff is not filtered by peer: a stretch holds whatever moved the
    /// state without an event this manager composed, which is what was
    /// imported while the document was detached or checked out and reached
    /// the state when it was attached again.
    ///
    /// Only a stretch that leads forward is noted (the state holds everything
    /// it held at the last event). While a paused manager's document sits at
    /// an older or another version, nothing is noted and `in_sync_with` stays:
    /// a way back and forth does not cancel out in a positional diff, and the
    /// stacks are still about the version they were in sync with. The stretch
    /// is noted once the state is ahead of it again.
    ///
    /// A way that changed nothing visible (an import whose changes all lose
    /// emits no event) is not a stretch: `DocState::moved_without_visible_change` tells,
    /// and nothing is read for it.
    ///
    /// With a transaction open (`resume()` while the user is typing), the
    /// state is measured where the transaction began: its ops are recorded
    /// by its own commit event, not read as missed. Nothing is read then
    /// either, since a read (`LoroDoc::diff_events`) would commit the
    /// transaction mid-call; a stretch stays for the next undo/redo, which
    /// commits first. So after such a call `in_sync_with` may trail
    /// `state_frontiers()`.
    ///
    /// On an error nothing is lost: a stretch found here is not noted and
    /// `in_sync_with` stays, and the stretches events had noted stay noted.
    /// The next call tries again (`resume()` ignores the error; an undo/redo
    /// returns it).
    fn catch_up(&self) -> LoroResult<()> {
        // The state already holds an open transaction's ops, but they are not
        // a stretch that moved the state behind the manager's back: their
        // commit reaches it as a local event (recorded, or composed while
        // paused). Reading them here as well would compose them twice, so the
        // stretch ends where the transaction began.
        let open_txn_from = {
            let txn = self.doc.txn.lock();
            txn.as_ref()
                .filter(|txn| !txn.is_empty())
                .map(|txn| txn.frontiers().clone())
        };
        let txn_open = open_txn_from.is_some();
        let now = open_txn_from.unwrap_or_else(|| self.doc.state_frontiers());
        let read = |from: &Frontiers, to: &Frontiers| {
            Ok::<_, LoroError>(DiffBatch::from_changes(
                self.doc.diff_events(from, to, true)?,
            ))
        };
        let seen = self.lock_inner().borrow().in_sync_with.clone();
        // Nothing is noted before its stretch could be read, so an error
        // (a transaction is open, say) leaves the manager as it was.
        let doc = Arc::downgrade(&self.doc.inner);
        // The state moved, and nothing visible changed on the way (an import
        // whose changes all lose): in sync again without reading anything.
        let nothing_changed = seen
            .as_ref()
            .is_some_and(|seen| *seen != now && moved_without_visible_change(&doc, seen, &now));
        let ahead = match &seen {
            Some(seen) if *seen != now && !nothing_changed => is_ahead(&doc, &now, seen),
            _ => false,
        };
        let noted: Vec<_> = {
            let lock = self.lock_inner();
            let inner = lock.borrow();
            inner
                .undo_stack
                .missed
                .iter()
                .chain(inner.redo_stack.missed.iter())
                .cloned()
                .collect()
        };
        // Reading a stretch (`LoroDoc::diff_events`) commits an open
        // transaction, whose commit event this manager would then record
        // while its `in_sync_with` is set below to where the transaction
        // began, and the next catch-up would compose those ops again. With a
        // transaction open, nothing is read: the stretches stay for the next
        // undo/redo, which commits first (`record_new_checkpoint`).
        if txn_open && (ahead || !noted.is_empty()) {
            return Ok(());
        }
        let newly_missed = match &seen {
            Some(seen) if ahead => Some((seen.clone(), now.clone(), read(seen, &now)?)),
            _ => None,
        };
        // Both stacks note the same stretches: each is read once.
        let mut stretches: Vec<(Frontiers, Frontiers, DiffBatch)> = Vec::new();
        for (_, from, to) in noted.iter() {
            if !stretches.iter().any(|(f, t, _)| f == from && t == to) {
                stretches.push((from.clone(), to.clone(), read(from, to)?));
            }
        }
        for (row, from, to) in noted {
            let (_, _, changes) = stretches
                .iter()
                .find(|(f, t, _)| *f == from && *t == to)
                .unwrap();
            row.lock().compose(changes);
        }
        let lock = self.lock_inner();
        let mut inner = lock.borrow_mut();
        let inner = &mut *inner;
        for stack in [&mut inner.undo_stack, &mut inner.redo_stack] {
            stack.missed.clear();
            stack.cached_bytes = None;
            // The stretch up to where the state is now comes after the ones
            // noted before. It goes onto the last row; nothing has been
            // recorded after it yet.
            if let Some((_, _, changes)) = &newly_missed {
                if stack.size > 0 {
                    stack.stack.back().unwrap().1.lock().compose(changes);
                }
            }
        }
        // A state that is not ahead (a paused manager's document sits at an
        // older version) leaves the claim as it is.
        if seen.as_ref().is_none_or(|seen| *seen == now) || ahead || nothing_changed {
            inner.in_sync_with = Some(now);
        }
        Ok(())
    }

    /// Before an undo/redo picks its step: drop the steps on top of its
    /// stack that would change nothing, so that the call performs the first
    /// step that has an effect (`dead_steps`).
    ///
    /// A step is tried out without being applied
    /// (`dead_steps::dead_step_inverse`) and dropped only if it would write
    /// no op. A step that cannot be decided that way is never skipped: the
    /// call performs it as before, and returns `false` if it wrote nothing.
    /// That is what keeps a no-op from taking an unrelated earlier step with
    /// it (loro-dev/loro#1183).
    ///
    /// Runs after [`Self::catch_up`], on an attached document whose state
    /// the stacks are in sync with: a step is judged against the changes its
    /// row recorded and against the state, and the two must be about the
    /// same version. Otherwise nothing is skipped.
    ///
    /// `on_pop` is not called for a skipped step, and nothing else of the
    /// manager changes: the group, the merge window and the cursors of the
    /// last popped step stay as they are.
    fn skip_dead_steps(&self, get_stack: &impl Fn(&mut UndoManagerInner) -> &mut Stack) {
        let lock = self.lock_inner();
        let mut inner = lock.borrow_mut();
        let inner = &mut *inner;
        if !inner.skip_dead_steps
            || self.doc.is_detached()
            || !inner.undo_stack.missed.is_empty()
            || !inner.redo_stack.missed.is_empty()
            || inner
                .in_sync_with
                .as_ref()
                .is_none_or(|seen| *seen != self.doc.state_frontiers())
        {
            return;
        }
        let container_remap = self.container_remap.lock();
        let element_remap = self.element_remap.lock();
        let peer = self.peer();
        let mut judge = |item: &StackItem, later: &DiffBatch| {
            dead_steps::dead_step_inverse(
                &self.doc,
                IdSpan {
                    peer,
                    counter: item.span,
                },
                item.inverse.as_deref()?,
                later,
                &container_remap,
                &element_remap,
            )
        };
        let skipped = get_stack(inner).drop_dead_top_steps(&mut judge);
        inner.skipped_dead_steps += skipped;
    }

    /// Test switch: with `false` this manager performs every step, as before
    /// dead steps were skipped.
    #[cfg(test)]
    pub(crate) fn set_skip_dead_steps(&self, on: bool) {
        self.lock_inner().borrow_mut().skip_dead_steps = on;
    }

    /// How many steps undo/redo skipped because they would change nothing.
    #[cfg(test)]
    pub(crate) fn skipped_dead_steps(&self) -> usize {
        self.lock_inner().borrow().skipped_dead_steps
    }

    fn lock_inner(&self) -> MarkedUndoGuard<'_> {
        MarkedUndoGuard::lock(&self.inner, &self.doc.stats_dirty)
    }

    pub fn new(doc: &LoroDoc) -> Self {
        let peer = Arc::new(AtomicU64::new(doc.peer_id()));
        let peer_clone = peer.clone();
        let peer_clone2 = peer.clone();
        let doc_weak = Arc::downgrade(&doc.inner);
        let inner = Arc::new(ReentrantMutex::new(RefCell::new({
            let mut u = UndoManagerInner::new(get_counter_end(doc, doc.peer_id()));
            if let Some(max_bytes) = doc.memory_budget().max_undo_bytes {
                u.max_undo_bytes = max_bytes;
            }
            u
        })));
        let inner_clone = inner.clone();
        let inner_clone2 = inner.clone();
        let dirty = doc.stats_dirty.clone();
        let dirty2 = doc.stats_dirty.clone();
        let remap_containers = Arc::new(Mutex::new(FxHashMap::default()));
        let remap_containers_local = remap_containers.clone();
        let remap_containers_clone = remap_containers.clone();
        let element_remap = Arc::new(Mutex::new(movable_list::ElementRemap::default()));
        let element_remap_clone = element_remap.clone();
        let undo_sub = doc.subscribe_root(Arc::new(move |event| match event.event_meta.by {
            EventTriggerKind::Local => {
                let state_after = state_after_event(&doc_weak, event.event_meta);
                let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                lock.borrow_mut().observe(
                    &event.event_meta.state_from,
                    state_after,
                    |seen, from| missed_changes(&doc_weak, seen, from),
                );
                if lock.borrow().processing_undo {
                    // The undo/redo's own commit: its inverse is the opposite
                    // stack's next item (see `perform`).
                    let mut inner = lock.borrow_mut();
                    let inverse = event.event_meta.local_inverse.clone();
                    inner.processing_inverses = match (inner.processing_inverses.take(), inverse) {
                        (Some(mut v), Some(inv)) => {
                            v.push(inv);
                            Some(v)
                        }
                        _ => None,
                    };
                    return;
                }
                if let Some(id) = event
                    .event_meta
                    .to
                    .iter()
                    .find(|x| x.peer == peer_clone.load(std::sync::atomic::Ordering::Relaxed))
                {
                    let is_paused = lock.borrow().paused;
                    let should_exclude = lock
                        .borrow()
                        .exclude_origin_prefixes
                        .iter()
                        .any(|x| event.event_meta.origin.starts_with(&**x));
                    if is_paused || should_exclude {
                        // Paused and excluded-origin edits are not recorded as
                        // undo steps, but their effects must be composed into
                        // both stacks so transforms stay correct, and
                        // next_counter must advance so the next recorded item
                        // does not fold these edits into its span.
                        let mut inner = lock.borrow_mut();
                        let remap = remap_containers_local.lock();
                        inner.compose_remote_event(event.events, &remap);
                        inner.next_counter = id.counter + 1;
                    } else {
                        UndoManagerInner::record_checkpoint(&lock, id.counter + 1, Some(event));
                    }
                }
            }
            EventTriggerKind::Import => {
                // An import may bring back a container or element an earlier
                // step recreated. Nothing is done about that here: each step
                // follows a remap only while its original is dead
                // (`undo::remap`).
                let state_after = state_after_event(&doc_weak, event.event_meta);
                let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                let mut inner = lock.borrow_mut();
                inner.observe(&event.event_meta.state_from, state_after, |seen, from| {
                    missed_changes(&doc_weak, seen, from)
                });

                {
                    let remap = remap_containers_clone.lock();
                    let is_import_disjoint = inner.is_disjoint_with_group(event.events);

                    inner.compose_remote_event(event.events, &remap);

                    // If the import is not disjoint, we end the active group
                    // all subsequent changes will be new undo items
                    if !is_import_disjoint {
                        inner.group = None;
                    }
                }
            }
            EventTriggerKind::Checkout => {
                let next_counter = doc_weak.upgrade().map(|doc| {
                    let peer = peer_clone.load(std::sync::atomic::Ordering::Relaxed);
                    doc.oplog.lock().vv().get(&peer).cloned().unwrap_or(0)
                });
                let paused = {
                    let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                    if lock.borrow().paused {
                        // The stacks stay, and the checkout is not composed
                        // into them (a round trip would not cancel out).
                        // Where the state ends up is compared with
                        // `in_sync_with` later.
                        true
                    } else {
                        let mut inner = lock.borrow_mut();
                        inner.in_sync_with = None;
                        inner.undo_stack.clear();
                        inner.redo_stack.clear();
                        inner.group = None;
                        if let Some(next_counter) = next_counter {
                            inner.next_counter = next_counter;
                        }
                        false
                    }
                };
                if !paused {
                    // The stacks are gone, and with them every step that
                    // could name a recreated id.
                    remap_containers_clone.lock().clear();
                    element_remap_clone.lock().clear();
                }
            }
        }));

        let sub = doc.subscribe_peer_id_change(Box::new(move |id| {
            let lock = MarkedUndoGuard::lock(&inner_clone2, &dirty2);
            let mut inner = lock.borrow_mut();
            inner.in_sync_with = None;
            inner.undo_stack.clear();
            inner.redo_stack.clear();
            inner.next_counter = id.counter;
            if inner.group.is_some() {
                // The stacks were cleared, so an active group starts over from
                // the new peer's counter, like a group started now.
                inner.group = Some(UndoGroup::new(id.counter));
            }
            peer_clone2.store(id.peer, std::sync::atomic::Ordering::Relaxed);
            true
        }));

        {
            let mut managers = doc.undo_managers.lock();
            managers.retain(|w| w.strong_count() > 0);
            managers.push(Arc::downgrade(&inner));
            doc.active_undo_managers
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }

        UndoManager {
            peer,
            container_remap: remap_containers,
            element_remap,
            inner,
            _peer_id_change_sub: sub,
            _undo_sub: undo_sub,
            doc: doc.clone(),
            _stats_mark: StatsMarkOnDrop {
                dirty: doc.stats_dirty.clone(),
                doc: Arc::clone(&doc.inner),
            },
        }
    }

    pub fn set_max_undo_bytes(&self, max_bytes: usize) {
        let lock = self.lock_inner();
        if let Ok(mut inner) = lock.try_borrow_mut() {
            inner.max_undo_bytes = max_bytes;
            inner.shrink_to_fit();
        };
    }

    pub fn max_undo_bytes(&self) -> usize {
        let lock = self.lock_inner();
        let ans = lock
            .try_borrow()
            .map(|inner| inner.max_undo_bytes)
            .unwrap_or(usize::MAX);
        ans
    }

    pub fn used_bytes(&self) -> usize {
        let lock = self.lock_inner();
        let ans = lock
            .try_borrow()
            .map(|inner| inner.used_bytes())
            .unwrap_or(0);
        ans
    }

    pub fn shrink_to_fit(&self) {
        let lock = self.lock_inner();
        if let Ok(mut inner) = lock.try_borrow_mut() {
            inner.shrink_to_fit();
        };
    }

    pub fn group_start(&self) -> LoroResult<()> {
        if !self.doc.can_edit() {
            return Err(LoroError::EditWhenDetached);
        }

        let lock = self.lock_inner();
        let mut inner = lock.borrow_mut();

        if inner.group.is_some() {
            return Err(LoroError::UndoGroupAlreadyStarted);
        }

        inner.group = Some(UndoGroup::new(inner.next_counter));

        Ok(())
    }

    pub fn group_end(&self) {
        self.lock_inner().borrow_mut().group = None;
    }

    pub fn peer(&self) -> PeerID {
        self.peer.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_merge_interval(&self, interval: i64) {
        self.lock_inner().borrow_mut().merge_interval_in_ms = interval;
    }

    pub fn set_max_undo_steps(&self, size: usize) {
        let inner = self.lock_inner();
        let mut inner = inner.borrow_mut();
        inner.max_stack_size = size;
        inner.trim_undo_stack();
    }

    pub fn add_exclude_origin_prefix(&self, prefix: &str) {
        self.inner
            .lock()
            .borrow_mut()
            .exclude_origin_prefixes
            .push(prefix.into());
    }

    pub fn record_new_checkpoint(&self) -> LoroResult<()> {
        // Use implicit-style barrier to preserve next-commit options across
        // an empty commit before undo/redo processing.
        self.doc.with_barrier(|| {});
        let counter = get_counter_end(&self.doc, self.peer());
        UndoManagerInner::record_checkpoint(&self.lock_inner(), counter, None);
        Ok(())
    }

    /// Perform at most one undo item, even if its transformed inverse is a no-op.
    /// Returns whether local operations were generated; use `can_undo` to check
    /// whether history remains after a `false` result
    /// (context/undo-history-boundaries.md).
    ///
    /// **Invariant:** each `undo()`/`redo()` call skips steps that would
    /// change nothing (judged by the ownership rule; undecidable steps are
    /// never skipped) and performs the first step that has an effect;
    /// `can_undo()` reports whether any step remains, which may all be dead
    /// (`dead_steps`). So `false` means: only dead steps were left (they are
    /// gone now), the stack was empty, or the step performed is one that
    /// cannot be judged and wrote nothing. A skipped step gets no `on_pop`.
    ///
    /// The step only reverts this peer's writes that are still in effect, and
    /// leaves what another peer's op decides now (`undo::ownership`,
    /// context/undo-log.md, "Which ops an undo may revert"). `false` means no
    /// local op was generated: nothing of the item was still this peer's to
    /// revert, or everything it would restore is already there.
    #[instrument(skip_all)]
    pub fn undo(&self) -> LoroResult<bool> {
        self.perform(
            |x| &mut x.undo_stack,
            |x| &mut x.redo_stack,
            UndoOrRedo::Undo,
        )
    }

    /// Perform at most one redo item, including a no-op. A `false` result means
    /// no local operations were generated, not necessarily an empty redo stack.
    /// Held to the same rule as [`Self::undo`]: redo puts back this peer's
    /// writes its undo removed, unless another peer wrote the target since.
    /// The invariant of [`Self::undo`] holds here too: redo steps that would
    /// change nothing are skipped, and the first one with an effect is
    /// performed.
    #[instrument(skip_all)]
    pub fn redo(&self) -> LoroResult<bool> {
        self.perform(
            |x| &mut x.redo_stack,
            |x| &mut x.undo_stack,
            UndoOrRedo::Redo,
        )
    }

    fn perform(
        &self,
        get_stack: impl Fn(&mut UndoManagerInner) -> &mut Stack,
        get_opposite: impl Fn(&mut UndoManagerInner) -> &mut Stack,
        kind: UndoOrRedo,
    ) -> LoroResult<bool> {
        if self.lock_inner().borrow().paused {
            return Ok(false);
        }
        let doc = &self.doc.clone();
        let _exclusive = doc.txn.lock_exclusive();
        // When in the undo/redo loop, the new undo/redo stack item should restore the selection
        // to the state it was in before the item that was popped two steps ago from the stack.
        //
        //                          ┌────────────┐
        //                          │Selection 1 │
        //                          └─────┬──────┘
        //                                │   Some
        //                                ▼   ops
        //                          ┌────────────┐
        //                          │Selection 2 │
        //                          └─────┬──────┘
        //                                │   Some
        //                                ▼   ops
        //                          ┌────────────┐
        //                          │Selection 3 │◁ ─ ─ ─ ─ ─ ─ ─  Restore  ─ ─ ─
        //                          └─────┬──────┘                               │
        //                                │
        //                                │                                      │
        //                                │                              ┌ ─ ─ ─ ─ ─ ─ ─
        //           Enter the            │   Undo ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─▶   Push Redo   │
        //           undo/redo ─ ─ ─ ▶    ▼                              └ ─ ─ ─ ─ ─ ─ ─
        //             loop         ┌────────────┐                               │
        //                          │Selection 2 │◁─ ─ ─  Restore  ─
        //                          └─────┬──────┘                  │            │
        //                                │
        //                                │                         │            │
        //                                │                 ┌ ─ ─ ─ ─ ─ ─ ─
        //                                │   Undo ─ ─ ─ ─ ▶   Push Redo   │     │
        //                                ▼                 └ ─ ─ ─ ─ ─ ─ ─
        //                          ┌────────────┐                  │            │
        //                          │Selection 1 │
        //                          └─────┬──────┘                  │            │
        //                                │   Redo ◀ ─ ─ ─ ─ ─ ─ ─ ─
        //                                ▼                                      │
        //                          ┌────────────┐
        //         ┌   Restore   ─ ▷│Selection 2 │                               │
        //                          └─────┬──────┘
        //         │                      │                                      │
        // ┌ ─ ─ ─ ─ ─ ─ ─                │
        //    Push Undo   │◀─ ─ ─ ─ ─ ─ ─ │   Redo ◀ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ┘
        // └ ─ ─ ─ ─ ─ ─ ─                ▼
        //         │                ┌────────────┐
        //                          │Selection 3 │
        //         │                └─────┬──────┘
        //          ─ ─ ─ ─ ─ ─ ─ ─ ─ ─ ▶ │   Undo
        //                                ▼
        //                          ┌────────────┐
        //                          │Selection 2 │
        //                          └────────────┘
        //
        // Because users may change the selections during the undo/redo loop, it's
        // more stable to keep the selection stored in the last stack item
        // rather than using the current selection directly.
        self.record_new_checkpoint()?;
        self.catch_up()?;
        // The steps on top that would change nothing are dropped, so this
        // call performs the first one that has an effect.
        self.skip_dead_steps(&get_stack);
        let end_counter = get_counter_end(doc, self.peer());
        let top = {
            let lock = self.lock_inner();
            let mut inner = lock.borrow_mut();
            inner.processing_undo = true;
            inner.processing_inverses = Some(Vec::new());
            get_stack(&mut inner).pop()
        };
        let _guard = ProcessingUndoGuard {
            inner: self.inner.clone(),
        };

        let mut executed = false;
        // A no-op still consumes this item. Never cross its history boundary
        // to undo/redo an unrelated edit in the same call.
        if let Some((mut span, remote_diff)) = top {
            let mut next_push_selection = None;
            let mut next_affected_cids = std::mem::take(&mut span.affected_cids);
            {
                let inner = self.inner.clone();
                // We need to clone this because otherwise <transform_delta> will be applied to the same remote diff
                let remote_change_clone = remote_diff.lock().clone();
                let mut rejected_step = None;
                let item_inverse = span.inverse.clone();
                let commit = match doc.undo_internal_with(
                    IdSpan {
                        peer: self.peer(),
                        counter: span.span,
                    },
                    item_inverse.as_deref(),
                    &mut self.container_remap.lock(),
                    Some(&remote_change_clone),
                    &mut |diff| {
                        next_affected_cids.extend(diff.cid_to_events.keys().cloned());
                        info_span!("transform remote diff").in_scope(|| {
                            let inner = inner.lock();
                            // <transform_delta>
                            get_stack(&mut inner.borrow_mut()).transform_based_on_this_delta(diff);
                        });
                    },
                    &mut rejected_step,
                    &mut self.element_remap.lock(),
                ) {
                    Ok(c) => c,
                    // Keep the documented unknown-container policy: consume a
                    // prechecked unsupported step and rebase older history.
                    // Application errors, including other ArgErrs, are retried.
                    Err(e @ LoroError::ArgErr(_)) if rejected_step.is_some() => {
                        // Its changes stay in the doc: rebase the steps before
                        // it over them, like over remote changes
                        if let Some(mut changes) = rejected_step {
                            let mut remote = remote_diff.lock();
                            changes.compose(&remote);
                            *remote = changes;
                        }
                        return Err(e);
                    }
                    Err(e) => {
                        span.affected_cids = next_affected_cids;
                        get_stack(&mut self.lock_inner().borrow_mut())
                            .restore_popped(span, &remote_diff);
                        return Err(e);
                    }
                };
                {
                    let remap = self.container_remap.lock();
                    let extra: Vec<ContainerID> = next_affected_cids
                        .iter()
                        .filter_map(|cid| {
                            let mut cur = cid;
                            let mut mapped = None;
                            while let Some(next) = remap.get(cur) {
                                mapped = Some(next.clone());
                                cur = next;
                            }
                            mapped
                        })
                        .collect();
                    next_affected_cids.extend(extra);
                }
                drop(commit);
                let inner = self.lock_inner();
                // The containers the step recreated start with what the
                // stacks recorded for their originals.
                let copies = self.element_remap.lock().take_new_copies();
                if !copies.is_empty() {
                    let mut inner = inner.borrow_mut();
                    inner.undo_stack.copy_recorded_changes(&copies);
                    inner.redo_stack.copy_recorded_changes(&copies);
                }
                let mut is_some = false;

                if let Some(on_pop) = inner.borrow().on_pop.as_ref() {
                    is_some = true;
                    for cursor in span.meta.cursors.iter_mut() {
                        // <cursor_transform> We need to transform cursor here.
                        // Note that right now <transform_delta> is already done,
                        // remote_diff is also transformed by it now (that's what we need).
                        transform_cursor(
                            cursor,
                            &remote_diff.lock(),
                            doc,
                            &self.container_remap.lock(),
                            IdSpan {
                                peer: self.peer(),
                                counter: span.span,
                            },
                        );
                    }

                    on_pop(kind, span.span, span.meta.clone());
                }
                if is_some {
                    let take = inner.borrow_mut().last_popped_selection.take();
                    next_push_selection = take;
                    inner.borrow_mut().last_popped_selection = Some(span.meta.cursors);
                }
            }
            let new_counter = get_counter_end(doc, self.peer());
            if end_counter != new_counter {
                let inner = self.lock_inner();
                let mut meta = inner
                    .borrow()
                    .on_push
                    .as_ref()
                    .map(|x| {
                        x(
                            kind.opposite(),
                            CounterSpan::new(end_counter, new_counter),
                            None,
                        )
                    })
                    .unwrap_or_default();

                if matches!(kind, UndoOrRedo::Undo)
                    && get_opposite(&mut inner.borrow_mut()).is_empty()
                {
                    // If it's the first undo, we use the cursors from the users
                } else if let Some(inner) = next_push_selection.take() {
                    // Otherwise, we use the cursors from the undo/redo loop
                    meta.cursors = inner;
                }

                let mut inner = inner.borrow_mut();
                // The inverse of the commit(s) this undo/redo just made.
                let opposite_inverse = inner
                    .processing_inverses
                    .take()
                    .and_then(|v| {
                        let mut it = v.into_iter();
                        let first = it.next();
                        it.fold(first, |acc, next| LocalInverse::chain(acc, Some(&next)))
                    })
                    .filter(|inv| inv.span.counter == CounterSpan::new(end_counter, new_counter));
                get_opposite(&mut inner).push_with_cids_and_inverse(
                    CounterSpan::new(end_counter, new_counter),
                    meta,
                    next_affected_cids,
                    opposite_inverse,
                );
                inner.trim_undo_stack();
                inner.next_counter = new_counter;
                executed = true;
            }
        }

        Ok(executed)
    }

    /// Whether any step is on the undo stack. The steps may all be dead
    /// (remote changes left them with nothing to undo): nothing is removed
    /// from the stack before [`Self::undo`] is called, which then skips them
    /// and returns `false` (`dead_steps`).
    pub fn can_undo(&self) -> bool {
        !self.lock_inner().borrow().undo_stack.is_empty()
    }

    /// Whether any step is on the redo stack. Like [`Self::can_undo`].
    pub fn can_redo(&self) -> bool {
        !self.lock_inner().borrow().redo_stack.is_empty()
    }

    /// The number of steps on the undo stack, dead ones included.
    pub fn undo_count(&self) -> usize {
        self.lock_inner().borrow().undo_stack.len()
    }

    /// The number of steps on the redo stack, dead ones included.
    pub fn redo_count(&self) -> usize {
        self.lock_inner().borrow().redo_stack.len()
    }

    /// Get the metadata of the top undo stack item, if any.
    pub fn top_undo_meta(&self) -> Option<UndoItemMeta> {
        self.lock_inner().borrow().undo_stack.peek_top_meta()
    }

    /// Get the metadata of the top redo stack item, if any.
    pub fn top_redo_meta(&self) -> Option<UndoItemMeta> {
        self.lock_inner().borrow().redo_stack.peek_top_meta()
    }

    /// Get the counter span of the top undo stack item, if any.
    ///
    /// A span that equals the one passed to `on_push` identifies the pushed item, also when
    /// the push evicted the oldest item at the stack size limit. A push merged into the
    /// previous item extends that item's span instead.
    pub fn top_undo_span(&self) -> Option<CounterSpan> {
        self.lock_inner().borrow().undo_stack.peek_top_span()
    }

    /// Get the counter span of the top redo stack item, if any.
    pub fn top_redo_span(&self) -> Option<CounterSpan> {
        self.lock_inner().borrow().redo_stack.peek_top_span()
    }

    /// Get the value associated with the top undo stack item, if any.
    pub fn top_undo_value(&self) -> Option<LoroValue> {
        self.top_undo_meta().map(|m| m.value)
    }

    /// Get the value associated with the top redo stack item, if any.
    pub fn top_redo_value(&self) -> Option<LoroValue> {
        self.top_redo_meta().map(|m| m.value)
    }

    pub fn set_on_push(&self, on_push: Option<OnPush>) {
        self.lock_inner().borrow_mut().on_push = on_push;
    }

    pub fn set_on_pop(&self, on_pop: Option<OnPop>) {
        self.lock_inner().borrow_mut().on_pop = on_pop;
    }

    pub fn clear(&self) {
        self.lock_inner().borrow_mut().undo_stack.clear();
        self.lock_inner().borrow_mut().redo_stack.clear();
    }

    /// Clear only the redo stack, preserving the undo stack.
    pub fn clear_redo(&self) {
        self.lock_inner().borrow_mut().redo_stack.clear();
    }

    /// Clear only the undo stack, preserving the redo stack.
    pub fn clear_undo(&self) {
        self.lock_inner().borrow_mut().undo_stack.clear();
    }

    /// Pause the UndoManager so that local edits and checkout events are ignored.
    ///
    /// While paused, local edits are not recorded as undo steps and checkout
    /// events do not clear the stacks. Import events (remote changes) are still
    /// processed so that the stacks remain correctly transformed against
    /// concurrent edits.
    ///
    /// Use this before temporary checkouts (e.g. read-only history preview) that
    /// should not disturb the undo/redo history. Close any open group (via
    /// [`Self::group_end`]) before pausing.
    ///
    /// Call [`Self::resume`] after returning the document to its original state.
    pub fn pause(&self) {
        self.lock_inner().borrow_mut().paused = true;
    }

    /// Resume the UndoManager after a [`Self::pause`].
    pub fn resume(&self) {
        self.lock_inner().borrow_mut().paused = false;
        // Reading what was missed checks the document out and back
        // (`LoroDoc::diff_events`), so other threads' writers are kept out
        // as they are during an undo. Without this, two managers resumed on
        // two threads could leave the document detached: the second read
        // started between the first one's release of the transaction lock
        // and its re-attaching, and took the document for a detached one.
        let _exclusive = self.doc.txn.lock_exclusive();
        // What moved the state while paused and reached the stacks through no
        // event. If it cannot be read now, the next undo/redo tries again.
        let _ = self.catch_up();
    }

    /// Returns whether the UndoManager is currently paused.
    pub fn is_paused(&self) -> bool {
        self.lock_inner().borrow().paused
    }

    pub fn set_top_undo_meta(&self, meta: UndoItemMeta) {
        self.lock_inner().borrow_mut().undo_stack.set_top_meta(meta);
    }

    pub fn set_top_redo_meta(&self, meta: UndoItemMeta) {
        self.lock_inner().borrow_mut().redo_stack.set_top_meta(meta);
    }
}

/// Undo the given spans of operations.
///
/// # Parameters
///
/// - `spans`: A vector of tuples where each tuple contains an `IdSpan` and its associated `Frontiers`.
///   - `IdSpan`: Represents a span of operations identified by an ID.
///   - `Frontiers`: Represents the deps of the given id_span
/// - `last_frontiers_or_last_bi`: The latest frontiers, or the precomputed final forward diff
/// - `calc_diff`: A closure that takes two `Frontiers` and calculates the difference between them, returning a `DiffBatch`.
/// - `on_last_event_a`: Called once with the composed inverse before it is rebased over the changes made
///   after the last span, and with those changes. It may return other changes to rebase over instead.
///
/// # Returns
///
/// - `DiffBatch`: Applying this batch on the `latest_frontiers` will undo the ops in the given spans.
pub(crate) fn undo(
    spans: Vec<(IdSpan, Frontiers)>,
    last_frontiers_or_last_bi: Either<&Frontiers, &DiffBatch>,
    calc_diff: impl Fn(&Frontiers, &Frontiers) -> DiffBatch,
    on_last_event_a: &mut dyn FnMut(&DiffBatch, Option<&DiffBatch>) -> Option<DiffBatch>,
) -> DiffBatch {
    // The process of performing undo is:
    //
    // 0. Split the span into a series of continuous spans. There is no external dep within each continuous span.
    //
    // For each continuous span_i:
    //
    // 1. a. Calculate the event of checkout from id_span.last to id_span.deps, call it Ai. It undo the ops in the current span.
    //    b. Calculate A'i = Ai + Ci-1 if i > 0, otherwise A'i = Ai.
    //       Ci-1 is based at this span's deps, exactly where Ai ends, so compose directly.
    //       NOTE: A'i can undo the ops in the current span and the previous spans, if it's applied on the id_span.last version.
    // 2. Calculate the checkout from id_span.last to the next span's deps, call it Bi.
    //    These deps include this span's last op because a peer's ops are causally ordered.
    //    Bi crosses only the other peers' ops between spans. Taking Ci through the next
    //    span's own ops and back through their inverse is lossy: restored runs can be
    //    reordered (#1245), or intermediate text can survive the undo (#1228).
    //    For the last span only, Bi goes to the latest version (or uses the supplied diff).
    // 3. Transform event A'i based on Bi, call it Ci
    // 4. If span_i is the last span, apply Ci to the current state.

    // -------------------------------------------------------
    // 0. Split the span into a series of continuous spans
    // -------------------------------------------------------

    let mut last_ci: Option<DiffBatch> = None;
    for i in 0..spans.len() {
        debug_span!("Undo", ?i, "Undo span {:?}", &spans[i]).in_scope(|| {
            let (this_id_span, this_deps) = &spans[i];
            // ---------------------------------------
            // 1.a Calc event A_i
            // ---------------------------------------
            let mut event_a_i = debug_span!("1. Calc event A_i").in_scope(|| {
                // Checkout to the last id of the id_span
                calc_diff(&this_id_span.id_last().into(), this_deps)
            });

            // println!("event_a_i: {:?}", event_a_i);

            // ---------------------------------------
            // 2. Calc event B_i
            // ---------------------------------------
            let stack_diff_batch;
            let event_b_i = 'block: {
                let next = if i + 1 < spans.len() {
                    &spans[i + 1].1
                } else {
                    match last_frontiers_or_last_bi {
                        Either::Left(last_frontiers) => last_frontiers,
                        Either::Right(right) => break 'block Some(right),
                    }
                };
                let from = Frontiers::from_id(this_id_span.id_last());
                if &from == next {
                    break 'block None;
                }
                stack_diff_batch = calc_diff(&from, next);
                Some(&stack_diff_batch)
            };

            // println!("event_b_i: {:?}", event_b_i);

            // event_a_prime can undo the ops in the current span and the previous spans
            let mut event_a_prime = if let Some(last_ci) = last_ci.take() {
                // ------------------------------------------------------------------------------
                // 1.b Apply Ci-1 after Ai, call it A'i
                // ------------------------------------------------------------------------------
                event_a_i.compose_inverse(last_ci);
                event_a_i
            } else {
                event_a_i
            };
            // The caller sees the whole inverse before it is rebased, and may
            // replace what it is rebased over: for a container the step
            // follows to a copy, "later" is what happened to the copy
            // (`remap::ContainerView::later_as_the_step_meets_it`).
            let later_for_the_step;
            let mut event_b_i = event_b_i;
            if i == spans.len() - 1 {
                if let Some(later) = on_last_event_a(&event_a_prime, event_b_i) {
                    later_for_the_step = later;
                    event_b_i = Some(&later_for_the_step);
                }
            }
            // --------------------------------------------------
            // 3. Transform event A'_i based on B_i, call it C_i
            // --------------------------------------------------
            if let Some(event_b_i) = event_b_i {
                event_a_prime.transform_inverse(event_b_i);
            }

            // println!("event_a_prime: {:?}", event_a_prime);

            let c_i = event_a_prime;
            last_ci = Some(c_i);
        });
    }

    last_ci.unwrap()
}

#[cfg(test)]
mod merge_timer_tests {
    use super::*;
    use loro_common::ContainerType;

    fn manager() -> RefCell<UndoManagerInner> {
        let mut inner = UndoManagerInner::new(0);
        inner.merge_interval_in_ms = 500;
        RefCell::new(inner)
    }

    fn record(inner: &RefCell<UndoManagerInner>, counter: Counter, now: Timestamp) {
        UndoManagerInner::record_checkpoint_at(inner, counter, None, Some(now));
    }

    #[test]
    fn first_item_starts_its_own_merge_window() {
        let inner = manager();
        record(&inner, 1, 100);
        assert_eq!(inner.borrow().last_undo_time, 100);
        record(&inner, 2, 550);
        assert_eq!(inner.borrow().undo_stack.len(), 1);
    }

    #[test]
    fn merged_edits_keep_the_original_window() {
        let inner = manager();
        record(&inner, 1, 100_000);
        record(&inner, 2, 100_300);
        assert_eq!(inner.borrow().undo_stack.len(), 1);
        assert_eq!(inner.borrow().last_undo_time, 100_000);
        record(&inner, 3, 100_600);
        assert_eq!(inner.borrow().undo_stack.len(), 2);
        assert_eq!(inner.borrow().last_undo_time, 100_600);
    }

    #[test]
    fn remote_diff_starts_a_new_merge_window() {
        let inner = manager();
        record(&inner, 1, 100_000);
        // A remote import leaves a diff on the row containing the old item.
        let mut diff = crate::event::TextDiff::default();
        diff.insert_value(0, "remote".into(), Default::default());
        {
            let inner = inner.borrow();
            let mut remote_diff = inner.undo_stack.stack.back().unwrap().1.lock();
            let cid = ContainerID::new_root("text", ContainerType::Text);
            remote_diff
                .cid_to_events
                .insert(cid.clone(), Diff::Text(diff));
            remote_diff.order.push(cid);
        }
        record(&inner, 2, 100_300);
        assert_eq!(inner.borrow().undo_stack.len(), 2);
        assert_eq!(inner.borrow().last_undo_time, 100_300);
        record(&inner, 3, 100_600);
        let inner = inner.borrow();
        assert_eq!(inner.undo_stack.len(), 2);
        assert_eq!(
            inner.undo_stack.peek_top_span(),
            Some(CounterSpan::new(1, 3))
        );
    }

    #[test]
    fn noncontiguous_span_starts_a_new_merge_window() {
        let inner = manager();
        record(&inner, 1, 100_000);
        inner.borrow_mut().next_counter = 2;
        record(&inner, 3, 100_300);
        assert_eq!(inner.borrow().last_undo_time, 100_300);
        record(&inner, 4, 100_600);
        let inner = inner.borrow();
        assert_eq!(inner.undo_stack.len(), 2);
        assert_eq!(
            inner.undo_stack.peek_top_span(),
            Some(CounterSpan::new(2, 4))
        );
    }

    #[test]
    fn empty_tail_row_starts_a_new_merge_window() {
        let inner = manager();
        record(&inner, 1, 100_000);
        record(&inner, 2, 100_600);
        inner
            .borrow_mut()
            .undo_stack
            .stack
            .push_back(Default::default());
        record(&inner, 3, 100_900);
        assert_eq!(inner.borrow().last_undo_time, 100_900);
        record(&inner, 4, 101_200);
        let inner = inner.borrow();
        assert_eq!(inner.undo_stack.len(), 3);
        assert_eq!(
            inner.undo_stack.peek_top_span(),
            Some(CounterSpan::new(2, 4))
        );
    }
}

#[cfg(test)]
mod budget_work_tests {
    use super::*;
    #[test]
    fn finite_byte_trim_walks_history_once_and_accounts_removed_rows() {
        let mut manager = UndoManagerInner::new(0);
        for i in 0..1000 {
            manager.undo_stack.push_with_cids(
                CounterSpan::new(i, i + 1),
                UndoItemMeta::default(),
                Default::default(),
            );
            if i % 7 == 0 {
                manager.undo_stack.stack.push_back(Default::default());
            }
        }
        UNDO_SIZE_WALKS.with(|n| n.set(0));
        manager.set_max_undo_bytes_from_doc(0);
        UNDO_SIZE_WALKS.with(|n| assert_eq!(n.get(), 1));
        assert!(manager.undo_stack.is_empty());

        let mut stack = Stack::new();
        for i in 0..20 {
            stack.push_with_cids(
                CounterSpan::new(i, i + 1),
                UndoItemMeta {
                    value: LoroValue::from("payload".repeat(i as usize + 1)),
                    cursors: vec![],
                },
                Default::default(),
            );
            if i % 3 == 0 {
                let mut diff = crate::event::TextDiff::default();
                diff.insert_value(0, "remote".into(), Default::default());
                let cid = ContainerID::new_root("text", loro_common::ContainerType::Text);
                let batch = &stack.stack.back().unwrap().1;
                batch.lock().order.push(cid.clone());
                batch.lock().cid_to_events.insert(cid, Diff::Text(diff));
                stack.stack.push_back(Default::default());
            }
        }
        while !stack.is_empty() {
            let before = stack.estimated_bytes();
            let freed = stack.pop_front_inner(true);
            assert_eq!(before - freed, stack.estimated_bytes());
        }
    }

    #[test]
    fn merging_known_edits_does_not_narrow_an_unknown_checkpoint() {
        let mut stack = Stack::new();
        stack.push_with_cids(
            CounterSpan::new(0, 1),
            Default::default(),
            Default::default(),
        );
        let cid = ContainerID::new_root("text", loro_common::ContainerType::Text);
        stack.push_with_merge_cids(
            CounterSpan::new(1, 2),
            Default::default(),
            [cid].into_iter().collect(),
            None,
            true,
            None,
        );
        assert_eq!(stack.len(), 1);
        assert!(stack.has_unknown_affected_cids());
    }

    #[test]
    fn unlimited_undo_trimming_does_not_walk_history() {
        let mut manager = UndoManagerInner::new(0);
        for i in 0..1000 {
            manager.undo_stack.push_with_cids(
                CounterSpan::new(i, i + 1),
                UndoItemMeta::default(),
                Default::default(),
            );
        }
        UNDO_SIZE_WALKS.with(|n| n.set(0));
        manager.trim_undo_stack();
        assert_eq!(manager.undo_stack.len(), 1000);
        UNDO_SIZE_WALKS.with(|n| assert_eq!(n.get(), 0));
        manager.set_max_undo_bytes_from_doc(0);
        assert!(manager.undo_stack.is_empty());
    }

    #[test]
    fn finite_byte_trim_across_many_commits_walks_history_once() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_memory_budget(crate::memory::MemoryBudget::new().with_max_undo_bytes(1 << 20));
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        let text = doc.get_text("text");

        UNDO_SIZE_WALKS.with(|n| n.set(0));
        for _ in 0..1500 {
            text.insert(text.len_unicode(), "x", crate::cursor::PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
        }
        assert_eq!(undo.undo_count(), 1500);
        UNDO_SIZE_WALKS.with(|n| assert_eq!(n.get(), 1));
        {
            let lock = undo.inner.lock();
            let inner = lock.borrow();
            assert_eq!(
                inner.undo_stack.cached_bytes,
                Some(inner.undo_stack.recompute_estimated_bytes())
            );
            assert_eq!(
                inner.redo_stack.cached_bytes,
                Some(inner.redo_stack.recompute_estimated_bytes())
            );
        }

        // Tighter quota that evicts on every commit also keeps incremental cached_bytes exact
        // without triggering full stack re-walks.
        undo.set_max_undo_bytes(4096);
        UNDO_SIZE_WALKS.with(|n| n.set(0));
        for _ in 0..500 {
            text.insert(text.len_unicode(), "y", crate::cursor::PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
        }
        UNDO_SIZE_WALKS.with(|n| assert_eq!(n.get(), 0));
        {
            let lock = undo.inner.lock();
            let inner = lock.borrow();
            assert_eq!(
                inner.undo_stack.cached_bytes,
                Some(inner.undo_stack.recompute_estimated_bytes())
            );
            assert!(inner.undo_stack.estimated_bytes() <= 4096);
        }
    }

    #[test]
    fn dropping_all_undo_managers_stops_recording_commit_inverses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let doc = LoroDoc::new_auto_commit();
        let recorded_count = Arc::new(AtomicUsize::new(0));
        let observed = recorded_count.clone();
        let _sub = doc.subscribe_root(Arc::new(move |e| {
            if e.event_meta.local_inverse.is_some() {
                observed.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let text = doc.get_text("text");
        text.insert(0, "a", crate::cursor::PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert_eq!(recorded_count.load(Ordering::SeqCst), 0);

        let undo1 = UndoManager::new(&doc);
        let undo2 = UndoManager::new(&doc);
        assert_eq!(doc.active_undo_managers.load(Ordering::Acquire), 2);
        text.insert(1, "b", crate::cursor::PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert_eq!(recorded_count.load(Ordering::SeqCst), 1);

        drop(undo1);
        assert_eq!(doc.active_undo_managers.load(Ordering::Acquire), 1);
        text.insert(2, "c", crate::cursor::PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert_eq!(recorded_count.load(Ordering::SeqCst), 2);

        drop(undo2);
        assert_eq!(doc.active_undo_managers.load(Ordering::Acquire), 0);
        text.insert(3, "d", crate::cursor::PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert_eq!(recorded_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn relevant_cid_index_is_counted_in_undo_bytes_and_shrinks_on_trim_and_clear() {
        let doc = LoroDoc::new_auto_commit();
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);

        for i in 0..256 {
            let map = doc.get_map(format!("container_{i:04}"));
            map.insert("k", i).unwrap();
            doc.commit_then_renew();
        }
        assert_eq!(undo.undo_count(), 256);

        let peak_undo_bytes = doc.memory_stats().undo_bytes;
        let peak_index_bytes = {
            let lock = undo.inner.lock();
            let inner = lock.borrow();
            let idx_bytes = inner.undo_stack.relevant_cids.estimated_bytes();
            assert!(idx_bytes > 0 && peak_undo_bytes > idx_bytes);
            idx_bytes
        };

        // Trim tightly via byte budget: public memory_stats().undo_bytes must drop below budget
        // and the relevant-cid index must shrink rather than stay at peak capacity.
        let tight_budget = peak_index_bytes / 2;
        undo.set_max_undo_bytes(tight_budget);
        let after_trim = doc.memory_stats().undo_bytes;
        assert!(
            after_trim <= tight_budget && after_trim < peak_undo_bytes,
            "trimmed undo_bytes {after_trim} exceeded budget {tight_budget} (peak {peak_undo_bytes})"
        );
        {
            let lock = undo.inner.lock();
            let inner = lock.borrow();
            assert!(inner.undo_stack.relevant_cids.estimated_bytes() < peak_index_bytes);
        }

        // Clearing must release the index allocation completely.
        undo.clear();
        assert!(doc.memory_stats().undo_bytes <= after_trim);
        {
            let lock = undo.inner.lock();
            let inner = lock.borrow();
            assert_eq!(inner.undo_stack.relevant_cids.estimated_bytes(), 0);
            assert!(inner.undo_stack.relevant_cids.is_zero_capacity());
        }
    }
}

/// Whether undo also checks the document out for steps that have a recorded
/// inverse, and asserts both agree: always in this crate's tests, and in debug
/// builds with `LORO_VERIFY_UNDO_LOG` set.
pub(crate) fn verify_recorded_inverses() -> bool {
    #[cfg(test)]
    return !SKIP_VERIFY.with(|s| s.get());
    #[cfg(not(test))]
    {
        if !cfg!(debug_assertions) {
            return false;
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("LORO_VERIFY_UNDO_LOG").is_some())
    }
}

/// Panics unless the two batches mean the same changes: map entries in any
/// order, empty diffs ignored (a delta that only retains too: an element a
/// step inserted and deleted again composes to one), and each text/list delta
/// compared as its
/// sequence of retains, deletes and inserts with adjacent items of the same
/// kind merged. A checkout splits inserted text at chunk boundaries and may
/// keep a delete and the insert after it apart; both apply and transform the
/// same.
pub(crate) fn assert_same_undo_diff(from_checkout: &DiffBatch, recorded: &DiffBatch) {
    #[derive(Debug, PartialEq)]
    enum Op {
        Retain(usize, String),
        Delete(usize),
        Insert(String, String),
    }
    fn push(ops: &mut Vec<Op>, op: Op) {
        match (ops.last_mut(), op) {
            (Some(Op::Retain(n, a)), Op::Retain(m, b)) if *a == b => *n += m,
            (Some(Op::Delete(n)), Op::Delete(m)) => *n += m,
            (Some(Op::Insert(s, a)), Op::Insert(t, b)) if *a == b => s.push_str(&t),
            (_, op) => {
                if !matches!(op, Op::Retain(0, _) | Op::Delete(0))
                    && !matches!(&op, Op::Insert(s, _) if s.is_empty())
                {
                    ops.push(op)
                }
            }
        }
    }
    fn delta_ops<A: loro_delta::delta_trait::DeltaAttr>(
        items: impl Iterator<Item = (Option<usize>, usize, String, A)>,
    ) -> Vec<Op> {
        let mut ops = Vec::new();
        for (retain, delete, insert, attr) in items {
            // Empty attributes as "", so trailing plain retains can be dropped.
            let attr = if attr.attr_is_empty() {
                String::new()
            } else {
                format!("{attr:?}")
            };
            if let Some(n) = retain {
                push(&mut ops, Op::Retain(n, attr));
                continue;
            }
            push(&mut ops, Op::Insert(insert, attr));
            push(&mut ops, Op::Delete(delete));
        }
        while matches!(ops.last(), Some(Op::Retain(_, a)) if a.is_empty()) {
            ops.pop();
        }
        ops
    }
    fn canonical(batch: &DiffBatch) -> std::collections::BTreeMap<String, String> {
        batch
            .cid_to_events
            .iter()
            .filter(|(_, d)| !d.is_empty())
            .filter_map(|(cid, d)| {
                let s = match d {
                    Diff::Map(m) => {
                        let entries: std::collections::BTreeMap<_, _> = m
                            .updated
                            .iter()
                            .map(|(k, v)| (k.to_string(), format!("{v:?}")))
                            .collect();
                        format!("Map({entries:?})")
                    }
                    Diff::Text(t) => {
                        let ops = delta_ops(t.iter().map(|item| match item {
                            loro_delta::DeltaItem::Retain { len, attr } => {
                                (Some(*len), 0, String::new(), attr.clone())
                            }
                            loro_delta::DeltaItem::Replace {
                                value,
                                attr,
                                delete,
                            } => (None, *delete, value.as_str().to_string(), attr.clone()),
                        }));
                        // Only plain retains: nothing changes.
                        if ops.is_empty() {
                            return None;
                        }
                        format!("Text({ops:?})")
                    }
                    Diff::List(l) => {
                        let ops = delta_ops(l.iter().map(|item| match item {
                            loro_delta::DeltaItem::Retain { len, attr } => {
                                (Some(*len), 0, String::new(), *attr)
                            }
                            loro_delta::DeltaItem::Replace {
                                value,
                                attr,
                                delete,
                            } => (
                                None,
                                *delete,
                                value.iter().map(|v| format!("{v:?};")).collect::<String>(),
                                *attr,
                            ),
                        }));
                        if ops.is_empty() {
                            return None;
                        }
                        format!("List({ops:?})")
                    }
                    d => format!("{d:?}"),
                };
                Some((format!("{cid:?}"), s))
            })
            .collect()
    }
    let (a, b) = (canonical(from_checkout), canonical(recorded));
    assert_eq!(
        a, b,
        "the recorded inverse differs from the checkout's (left: checkout, right: recorded)"
    );
}

#[cfg(test)]
thread_local! {
    /// Turns the checkout comparison off, to observe undo without checkouts.
    pub(crate) static SKIP_VERIFY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Undo steps that used a recorded inverse instead of checking out.
    pub(crate) static RECORDED_INVERSES_USED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod recorded_inverse_tests {
    use super::*;
    use crate::{cursor::PosType, handler::TextHandler, loro::ExportMode, LoroDoc};
    use loro_common::TreeID;

    fn text_batch(diff: crate::event::TextDiff) -> DiffBatch {
        let mut batch = DiffBatch::default();
        batch.compose_inverse_one(
            ContainerID::new_root("text", loro_common::ContainerType::Text),
            Diff::Text(diff),
        );
        batch
    }

    fn styled_replacement(delete: usize) -> crate::event::TextDiff {
        let mut attributes = crate::event::TextMeta::default();
        attributes.0.insert("bold".into(), true.into());
        let mut diff = crate::event::TextDiff::new();
        diff.push_retain(2, Default::default());
        diff.push_replace("e".into(), attributes, delete);
        diff
    }

    #[test]
    fn inverse_checker_preserves_replace_execution_order() {
        let combined = styled_replacement(56);
        let mut split = styled_replacement(34);
        split.push(loro_delta::DeltaItem::new_delete(22));
        assert_same_undo_diff(&text_batch(combined.clone()), &text_batch(split.clone()));
        for position in 0..=60 {
            let remote = loro_delta::DeltaRopeBuilder::new()
                .retain(position, crate::event::TextMeta::default())
                .insert("remote".into(), Default::default())
                .build();
            for priority in [false, true] {
                assert_same_undo_diff(
                    &text_batch(combined.transform(&remote, priority)),
                    &text_batch(split.transform(&remote, priority)),
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "the recorded inverse differs")]
    fn inverse_checker_distinguishes_insertions_across_deleted_input() {
        let combined = styled_replacement(56);
        let mut different = crate::event::TextDiff::new();
        different.push_retain(2, Default::default());
        different.push(loro_delta::DeltaItem::new_delete(34));
        for item in styled_replacement(22).iter().skip(1) {
            different.push(item.clone());
        }
        assert_same_undo_diff(&text_batch(combined), &text_batch(different));
    }

    /// Tree creations and moves between live parents (with a remote peer's
    /// concurrent tree edits in between) undo and redo from recorded inverses:
    /// with the checkout comparison on, every step is compared; with it off,
    /// no diff is computed.
    #[test]
    fn tree_creations_and_moves_undo_from_recorded_inverses() {
        use crate::TreeParentId;
        for verify in [true, false] {
            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            let remote = LoroDoc::new_auto_commit();
            remote.set_peer_id(2).unwrap();
            let tree = doc.get_tree("tree");
            let mut nodes = Vec::new();
            for _ in 0..4 {
                nodes.push(tree.create(TreeParentId::Root).unwrap());
            }
            doc.commit_then_renew();
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            let original = doc.get_deep_value();
            let sync = || {
                remote
                    .import(&doc.export(ExportMode::updates(&remote.oplog_vv())).unwrap())
                    .unwrap();
                let rtree = remote.get_tree("tree");
                rtree.create(TreeParentId::Root).unwrap();
                remote.commit_then_renew();
                doc.import(&remote.export(ExportMode::updates(&doc.oplog_vv())).unwrap())
                    .unwrap();
            };
            let child = tree.create(TreeParentId::Node(nodes[0])).unwrap();
            doc.commit_then_renew();
            sync();
            tree.mov(nodes[1], TreeParentId::Node(nodes[2])).unwrap();
            doc.commit_then_renew();
            tree.mov(child, TreeParentId::Root).unwrap();
            doc.commit_then_renew();
            sync();
            tree.move_to(nodes[3], TreeParentId::Root, 0).unwrap();
            doc.commit_then_renew();
            let steps = undo.undo_count();
            assert_eq!(steps, 4);

            SKIP_VERIFY.with(|s| s.set(!verify));
            RECORDED_INVERSES_USED.with(|n| n.set(0));
            crate::diff_calc::DIFF_CALCS.with(|n| n.set(0));
            for _ in 0..steps {
                assert!(undo.undo().unwrap());
            }
            let undone = doc.get_deep_value();
            for _ in 0..steps {
                assert!(undo.redo().unwrap());
            }
            SKIP_VERIFY.with(|s| s.set(false));
            assert_eq!(
                RECORDED_INVERSES_USED.with(|n| n.get()),
                2 * steps,
                "verify {verify}"
            );
            if !verify {
                assert_eq!(crate::diff_calc::DIFF_CALCS.with(|n| n.get()), 0);
            }
            // Only the local nodes' places are undone; the remote nodes stay.
            let roots = |v: &loro_common::LoroValue| match v {
                loro_common::LoroValue::Map(m) => match m.get("tree") {
                    Some(loro_common::LoroValue::List(l)) => l.len(),
                    _ => 0,
                },
                _ => 0,
            };
            assert_eq!(
                roots(&undone),
                roots(&original) + 2,
                "two remote roots stay"
            );
        }
    }

    /// Tree deletions and the moves that bring the nodes back undo and redo
    /// from recorded inverses on a document opened from a snapshot (whose
    /// metadata maps are not loaded yet): a subtree with metadata, a node
    /// deleted again after an undo, an ungroup, an edit followed by the
    /// deletion of its subtree, and a merged item that creates, moves and
    /// deletes a node (loro-dev/loro#1361). Each undo and redo is one tree op
    /// plus what the step itself changed.
    #[test]
    fn tree_deletions_undo_from_recorded_inverses() {
        use crate::TreeParentId;
        type Step = fn(&LoroDoc, &UndoManager, &[TreeID]);
        let subtree: Step = |doc, _, n| {
            doc.get_tree("tree").delete(n[1]).unwrap();
            doc.commit_then_renew();
        };
        let leaf: Step = |doc, _, n| {
            doc.get_tree("tree").delete(n[9]).unwrap();
            doc.commit_then_renew();
        };
        let deleted_again: Step = |doc, undo, n| {
            doc.get_tree("tree").delete(n[1]).unwrap();
            doc.commit_then_renew();
            assert!(undo.undo().unwrap());
            doc.get_tree("tree").delete(n[1]).unwrap();
            doc.commit_then_renew();
        };
        let ungroup: Step = |doc, _, n| {
            let tree = doc.get_tree("tree");
            for child in tree.children(&TreeParentId::Node(n[1])).unwrap() {
                tree.mov(child, TreeParentId::Node(n[2])).unwrap();
            }
            tree.delete(n[1]).unwrap();
            doc.commit_then_renew();
        };
        let edit_then_delete: Step = |doc, _, n| {
            let tree = doc.get_tree("tree");
            let child = tree.children(&TreeParentId::Node(n[1])).unwrap()[0];
            let meta = tree.get_meta(child).unwrap();
            meta.insert("name", "z").unwrap();
            meta.insert("fresh", 1).unwrap();
            meta.delete("old").unwrap();
            tree.get_meta(n[1]).unwrap().insert("name", "y").unwrap();
            tree.delete(n[1]).unwrap();
            doc.commit_then_renew();
        };
        let created_and_deleted: Step = |doc, undo, n| {
            let tree = doc.get_tree("tree");
            undo.group_start().unwrap();
            let copy = tree.create(TreeParentId::Node(n[1])).unwrap();
            tree.get_meta(copy).unwrap().insert("name", "copy").unwrap();
            doc.commit_then_renew();
            tree.mov(copy, TreeParentId::Node(n[2])).unwrap();
            doc.commit_then_renew();
            tree.delete(copy).unwrap();
            tree.get_meta(n[3])
                .unwrap()
                .insert("name", "moved")
                .unwrap();
            doc.commit_then_renew();
            undo.group_end();
        };
        // The ops of the first undo, of each later undo, and of each redo.
        let steps: [(&str, Step, [usize; 3]); 6] = [
            ("subtree", subtree, [1, 1, 1]),
            ("leaf", leaf, [1, 1, 1]),
            ("deleted again", deleted_again, [1, 1, 1]),
            ("ungroup", ungroup, [4, 4, 4]),
            // The redo deletes the subtree without writing the edits again, so
            // the next undo finds them undone already.
            ("edit then delete", edit_then_delete, [5, 1, 1]),
            ("created and deleted", created_and_deleted, [4, 4, 4]),
        ];

        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        let tree = src.get_tree("tree");
        let mut nodes = vec![tree.create(TreeParentId::Root).unwrap()];
        for i in 1..40 {
            nodes.push(tree.create(TreeParentId::Node(nodes[(i - 1) / 3])).unwrap());
        }
        for (i, node) in nodes.iter().enumerate() {
            let meta = tree.get_meta(*node).unwrap();
            meta.insert("name", format!("n{i}")).unwrap();
            meta.insert("old", i as i64).unwrap();
            let text = meta
                .insert_container("text", TextHandler::new_detached())
                .unwrap();
            text.insert(0, "words", PosType::Unicode).unwrap();
        }
        src.commit_then_renew();
        let snapshot = src.export(ExportMode::Snapshot).unwrap();

        for (name, step, [first_undo, later_undo, redo_ops]) in steps {
            for verify in [true, false] {
                let doc = LoroDoc::new_auto_commit();
                doc.import(&snapshot).unwrap();
                doc.set_peer_id(9).unwrap();
                let undo = UndoManager::new(&doc);
                undo.set_merge_interval(0);
                let original = doc.get_deep_value();
                SKIP_VERIFY.with(|s| s.set(!verify));
                step(&doc, &undo, &nodes);
                let edited = doc.get_deep_value();
                RECORDED_INVERSES_USED.with(|n| n.set(0));
                crate::diff_calc::DIFF_CALCS.with(|n| n.set(0));
                for round in 0..2 {
                    let ops = doc.len_ops();
                    assert!(undo.undo().unwrap());
                    doc.commit_then_renew();
                    let undo_ops = if round == 0 { first_undo } else { later_undo };
                    assert_eq!(doc.len_ops() - ops, undo_ops, "{name} {verify} {round}");
                    assert_eq!(doc.get_deep_value(), original, "{name} {verify} {round}");
                    let ops = doc.len_ops();
                    assert!(undo.redo().unwrap());
                    doc.commit_then_renew();
                    assert_eq!(doc.len_ops() - ops, redo_ops, "{name} {verify} {round}");
                    assert_eq!(doc.get_deep_value(), edited, "{name} {verify} {round}");
                }
                SKIP_VERIFY.with(|s| s.set(false));
                assert_eq!(
                    RECORDED_INVERSES_USED.with(|n| n.get()),
                    4,
                    "{name}, verify {verify}"
                );
                if !verify {
                    assert_eq!(crate::diff_calc::DIFF_CALCS.with(|n| n.get()), 0, "{name}");
                }
            }
        }
    }

    /// Movable-list inserts, deletes, moves and sets (one op per step, with a
    /// remote peer's concurrent edits) undo and redo from recorded identity
    /// snapshots: compared with the checkout's when verifying, and with no diff
    /// computed otherwise.
    #[test]
    fn movable_list_steps_undo_from_recorded_inverses() {
        for verify in [true, false] {
            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            let remote = LoroDoc::new_auto_commit();
            remote.set_peer_id(2).unwrap();
            let list = doc.get_movable_list("list");
            for i in 0..20 {
                list.push(LoroValue::I64(i)).unwrap();
            }
            doc.commit_then_renew();
            let sync = || {
                remote
                    .import(&doc.export(ExportMode::updates(&remote.oplog_vv())).unwrap())
                    .unwrap();
                let r = remote.get_movable_list("list");
                r.insert(0, -1).unwrap();
                r.mov(r.len() - 1, 1).unwrap();
                remote.commit_then_renew();
                doc.import(&remote.export(ExportMode::updates(&doc.oplog_vv())).unwrap())
                    .unwrap();
            };
            sync();
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            list.insert(3, 100).unwrap();
            doc.commit_then_renew();
            list.delete(5, 3).unwrap();
            doc.commit_then_renew();
            sync();
            list.mov(2, 10).unwrap();
            doc.commit_then_renew();
            list.set(4, "set").unwrap();
            doc.commit_then_renew();
            sync();
            let steps = undo.undo_count();
            assert_eq!(steps, 4);
            let edited = doc.get_deep_value();

            SKIP_VERIFY.with(|s| s.set(!verify));
            RECORDED_INVERSES_USED.with(|n| n.set(0));
            crate::diff_calc::DIFF_CALCS.with(|n| n.set(0));
            for _ in 0..steps {
                assert!(undo.undo().unwrap());
            }
            for _ in 0..steps {
                assert!(undo.redo().unwrap());
            }
            SKIP_VERIFY.with(|s| s.set(false));
            assert_eq!(
                RECORDED_INVERSES_USED.with(|n| n.get()),
                2 * steps,
                "verify {verify}"
            );
            if !verify {
                assert_eq!(crate::diff_calc::DIFF_CALCS.with(|n| n.get()), 0);
            }
            assert_eq!(doc.get_deep_value(), edited);
            remote
                .import(&doc.export(ExportMode::updates(&remote.oplog_vv())).unwrap())
                .unwrap();
            assert_eq!(remote.get_deep_value(), doc.get_deep_value());
        }
    }

    /// Undo and redo of text, list, map and counter edits on a document opened
    /// from a snapshot compute no diff, so they build no history cache, parsed
    /// history or diff tracker (the first undo used to, and they stayed).
    #[test]
    fn undo_with_recorded_inverses_builds_no_history_state() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(1).unwrap();
        let text = src.get_text("t");
        for i in 0..200 {
            text.insert(text.len_unicode(), &format!("{i:09} "), PosType::Unicode)
                .unwrap();
            src.get_map("m").insert(&format!("k{i}"), i).unwrap();
            src.get_list("l").push(i).unwrap();
            src.commit_then_renew();
        }
        let snapshot = src.export(ExportMode::Snapshot).unwrap();
        let doc = LoroDoc::new_auto_commit();
        doc.import(&snapshot).unwrap();
        doc.set_peer_id(9).unwrap();
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        // A root acquired through a handle stays visible (empty) after undo
        // (context/root-container-visibility.md), so acquire it first.
        #[cfg(feature = "counter")]
        let counter = doc.get_counter("c");
        let original = doc.get_deep_value();
        let text = doc.get_text("t");
        text.insert(5, "hello", PosType::Unicode).unwrap();
        doc.commit_then_renew();
        text.delete(20, 30, PosType::Unicode).unwrap();
        doc.commit_then_renew();
        doc.get_map("m").insert("k3", "changed").unwrap();
        doc.get_map("m").insert("new", 1).unwrap();
        doc.commit_then_renew();
        doc.get_list("l").delete(10, 5).unwrap();
        doc.get_list("l").insert(0, "front").unwrap();
        doc.commit_then_renew();
        #[cfg(feature = "counter")]
        {
            counter.increment(2.5).unwrap();
            doc.commit_then_renew();
        }
        let edited = doc.get_deep_value();
        let steps = undo.undo_count();
        let before = doc.memory_stats();

        SKIP_VERIFY.with(|s| s.set(true));
        RECORDED_INVERSES_USED.with(|n| n.set(0));
        crate::diff_calc::DIFF_CALCS.with(|n| n.set(0));
        for _ in 0..steps {
            assert!(undo.undo().unwrap());
        }
        assert_eq!(doc.get_deep_value(), original);
        for _ in 0..steps {
            assert!(undo.redo().unwrap());
        }
        assert_eq!(doc.get_deep_value(), edited);
        let after = doc.memory_stats();
        SKIP_VERIFY.with(|s| s.set(false));

        assert_eq!(RECORDED_INVERSES_USED.with(|n| n.get()), 2 * steps);
        assert_eq!(crate::diff_calc::DIFF_CALCS.with(|n| n.get()), 0);
        assert_eq!(after.history_cache_bytes, before.history_cache_bytes);
        assert_eq!(after.diff_calc_bytes, before.diff_calc_bytes);
    }
}
