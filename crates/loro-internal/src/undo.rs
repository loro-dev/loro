use std::{cell::RefCell, collections::VecDeque, sync::Arc};

use crate::subscription::{HookCall, ManagerNotice};
use crate::sync::{AtomicU64, Mutex};
use crate::utils::subscription::DeferredPanic;
use loro_common::{
    ContainerID, Counter, CounterSpan, HasIdSpan, IdSpan, InternalString, LoroError, LoroResult,
    LoroValue, PeerID, ID,
};
use loro_common::{FxHashMap, FxHashSet};
use parking_lot::lock_api::ReentrantMutex;
use smallvec::SmallVec;
use tracing::{info_span, instrument};

use crate::{
    change::{get_sys_timestamp, Timestamp},
    container::idx::ContainerIdx,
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
pub(crate) mod delivery;
pub(crate) mod movable_list;
pub(crate) mod ownership;
pub(crate) mod provenance;
pub(crate) mod remap;
pub(crate) mod reply;
#[cfg(test)]
mod split_span_tests;
pub(crate) mod text_styles;

/// Both modes resolve the same targets on the current document.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepMode {
    /// Only prove that a step has no effect. Check every original map key
    /// for ownership and leave caches and history untouched.
    DryRun,
    /// Apply the rebased inverse and keep its original form for the stack.
    Full,
}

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
    /// Only on stack rows with edits to hidden movable-list children.
    /// The original sees all edits. A copy starts with the edits up to
    /// removal, which may be none. Keep that prefix until the row folds.
    before_hidden: Option<Box<FxHashMap<ContainerID, Option<Diff>>>>,
    /// On stack rows with skipped local marks, and the rows above them,
    /// retained text keys track local ownership. Other batches keep their
    /// usual attributes.
    tracks_local_marks: bool,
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

enum ChangeSource<'a> {
    /// A paused or excluded local commit.
    Skipped,
    /// Held at the event's target version while looking up its writers.
    Import(&'a mut crate::state::DocState),
    /// No writers needed, or already captured during catch-up.
    Ready,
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
            before_hidden: None,
            tracks_local_marks: false,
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

    fn from_doc_diffs(
        diff: Vec<DocDiff>,
        changes_only: bool,
        mut extract: impl FnMut(ContainerDiff) -> Option<(ContainerID, Diff)>,
    ) -> Self {
        let mut map: FxHashMap<ContainerID, Diff> = Default::default();
        let mut order: Vec<ContainerID> = Vec::with_capacity(diff.len());
        for item in diff.into_iter().flat_map(|d| d.diff) {
            let Some((id, change)) = extract(item) else {
                continue;
            };
            let old = map.insert(id.clone(), change);
            assert!(old.is_none(), "Duplicate container ID in diff events");
            order.push(id);
        }
        Self {
            cid_to_events: map,
            order,
            changes_only,
            ..Self::default()
        }
    }

    pub fn new(diff: Vec<DocDiff>) -> Self {
        Self::from_doc_diffs(diff, false, |item| Some((item.id, item.diff)))
    }

    /// Like [`DiffBatch::new`], but a container that kept its state while its event reports a
    /// full-state revival contributes its actual change. Use it for a batch applied to the doc
    /// it was computed on (revert, undo). See [`crate::event::KeptChange`].
    pub(crate) fn from_changes(diff: Vec<DocDiff>) -> Self {
        Self::from_doc_diffs(diff, true, |item| {
            let change = match item.kept {
                None => item.diff,
                Some(KeptChange::Unchanged) => return None,
                Some(KeptChange::Changed(change)) => change,
            };
            Some((item.id, change))
        })
    }

    /// Both live events and catch-up after detachment include hidden edits.
    /// A revival with no text edit still ends the hidden interval.
    fn record_changes<'a>(
        &mut self,
        changes: impl Iterator<Item = &'a ContainerDiff>,
        mut source: ChangeSource<'_>,
    ) {
        for item in changes {
            self.record_visibility(&item.id, item.original_only);
            let Some(change) = item.change() else {
                continue;
            };
            if !self.tracks_local_marks
                && matches!(source, ChangeSource::Skipped)
                && text_styles::has_mark(change)
            {
                self.track_local_marks();
            }
            let marked = if self.tracks_local_marks {
                text_styles::stack_marks(change, &mut source, item.idx)
            } else {
                None
            };
            let change = marked.as_ref().unwrap_or(change);
            if let Some(diff) = self.cid_to_events.get_mut(&item.id) {
                diff.compose_ref(change);
            } else {
                self.upsert(item.id.clone(), change.clone());
            }
        }
    }

    /// A local mark event names exactly the keys written. Imports can
    /// repeat every style on the run. Once this row sees a skipped mark,
    /// use the existing text retains to track local ownership per key.
    /// All earlier retain attributes on this row came from imports.
    fn track_local_marks(&mut self) {
        if self.tracks_local_marks {
            return;
        }
        self.tracks_local_marks = true;
        let prefixes = self
            .before_hidden
            .iter_mut()
            .flat_map(|map| map.values_mut().flatten());
        for diff in self.cid_to_events.values_mut().chain(prefixes) {
            if let Some(marked) = text_styles::prior_marks(diff) {
                *diff = marked;
            }
        }
    }

    fn next_stack_row(&self) -> Self {
        Self {
            tracks_local_marks: self.tracks_local_marks,
            ..Self::default()
        }
    }

    fn compose_stack_changes(&mut self, other: &mut Self) {
        if self.tracks_local_marks || other.tracks_local_marks {
            self.track_local_marks();
            other.track_local_marks();
        }
        self.compose(other);
    }

    /// Look up the actual target lazily: only rows containing hidden edits
    /// need a reachability check. An empty prefix means no edits reached the copy.
    fn changes_for_target(
        &self,
        id: &ContainerID,
        copying: impl FnOnce() -> bool,
    ) -> Option<&Diff> {
        match self.before_hidden.as_ref().and_then(|map| map.get(id)) {
            Some(prefix) if copying() => prefix.as_ref(),
            _ => self.cid_to_events.get(id),
        }
    }

    fn record_visibility(&mut self, id: &ContainerID, original_only: bool) {
        if original_only {
            self.before_hidden
                .get_or_insert_with(Default::default)
                .entry(id.clone())
                .or_insert_with(|| self.cid_to_events.get(id).cloned());
        } else if let Some(prefixes) = &mut self.before_hidden {
            prefixes.remove(id);
        }
    }

    fn prepare_compose(&mut self, other: &Self) -> bool {
        if other.cid_to_events.is_empty() {
            return false;
        }
        if self.cid_to_events.is_empty() {
            self.full_state = other.full_state;
            self.changes_only = other.changes_only;
        }
        assert_eq!(
            self.full_state, other.full_state,
            "cannot compose a full-state DiffBatch with an incremental one"
        );
        true
    }

    pub(crate) fn upsert(&mut self, id: ContainerID, diff: Diff) {
        if self.cid_to_events.insert(id.clone(), diff).is_none() {
            self.order.push(id);
        }
    }

    fn compose_ref_with(&mut self, other: &Self, merge: impl Fn(&mut Diff, &Diff)) {
        if !self.prepare_compose(other) {
            return;
        }
        for (id, diff) in other.iter() {
            if let Some(this_diff) = self.cid_to_events.get_mut(id) {
                merge(this_diff, diff);
            } else {
                self.upsert(id.clone(), diff.clone());
            }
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
        if self.before_hidden.is_some() || other.before_hidden.is_some() {
            for id in &other.order {
                match other.before_hidden.as_ref().and_then(|p| p.get(id)) {
                    None => self.record_visibility(id, false),
                    Some(None) => self.record_visibility(id, true),
                    Some(Some(prefix)) => {
                        let mut combined = self.cid_to_events.get(id).cloned();
                        if let Some(diff) = &mut combined {
                            diff.compose_ref(prefix);
                        } else {
                            combined = Some(prefix.clone());
                        }
                        self.before_hidden
                            .get_or_insert_with(Default::default)
                            .insert(id.clone(), combined);
                    }
                }
            }
        }
        self.compose_ref_with(other, Diff::compose_ref);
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
            self.upsert(id, diff);
        }
    }

    fn compose_inverse_ref(&mut self, other: &Self) {
        self.compose_ref_with(other, |current, next| match (current, next) {
            (Diff::Map(current), Diff::Map(next)) => {
                current.updated.extend(
                    next.updated
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
            }
            (current, next) => current.compose_ref(next),
        });
    }

    pub fn transform(&mut self, other: &Self, left_priority: bool) {
        self.transform_with(|id, _| other.cid_to_events.get(id), |_| left_priority);
    }

    /// Rebase an inverse over changes to the containers it will write.
    /// A later map write wins. Text, list and tree inverses take priority.
    /// See context/undo-log.md, "The transform still picks the value".
    pub(crate) fn transform_inverse<'a>(
        &mut self,
        changes: impl FnMut(&ContainerID, &Diff) -> Option<&'a Diff>,
    ) {
        self.transform_with(changes, |diff| !matches!(diff, Diff::Map(_)));
    }

    /// Rebase a stack's remote diff over the inverse of an undo/redo step just
    /// applied. Map keys stay: the step left a key the remote also wrote to
    /// the remote ([`Self::transform_inverse`]), so it is still the remote's
    /// write for the items below in the same row.
    fn transform_remote_over_step(&mut self, step: &Self) {
        self.transform_with(
            |id, _| step.cid_to_events.get(id),
            |diff| matches!(diff, Diff::Map(_)),
        );
    }

    fn transform_with<'a>(
        &mut self,
        mut lookup: impl FnMut(&ContainerID, &Diff) -> Option<&'a Diff>,
        left_priority: impl Fn(&Diff) -> bool,
    ) {
        for (id, diff) in &mut self.cid_to_events {
            if let Some(other) = lookup(id, diff) {
                diff.transform(other, left_priority(diff));
            }
        }
    }

    pub fn clear(&mut self) {
        self.cid_to_events.clear();
        self.order.clear();
        self.full_state = false;
        self.changes_only = false;
        self.before_hidden = None;
        self.tracks_local_marks = false;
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
        let prefixes = self.before_hidden.as_ref().map_or(0, |map| {
            map.capacity() * (std::mem::size_of::<(ContainerID, Option<Diff>)>() + 8)
                + map
                    .iter()
                    .map(|(cid, d)| {
                        container_id_estimated_bytes(cid)
                            + d.as_ref().map_or(0, Diff::estimated_bytes)
                    })
                    .sum::<usize>()
        });
        order_bytes
            .saturating_add(prefixes)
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
    let new_cursor = match handler {
        crate::handler::Handler::Text(h) => {
            h.get_cursor_internal(new_pos, cursor_with_pos.pos.side, false)
        }
        crate::handler::Handler::List(h) => h.get_cursor(new_pos, cursor_with_pos.pos.side),
        crate::handler::Handler::MovableList(h) => h.get_cursor(new_pos, cursor_with_pos.pos.side),
        _ => return,
    };
    if let Some(new_cursor) = new_cursor {
        cursor_with_pos.cursor = new_cursor;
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

#[derive(Clone, Debug, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct UndoTables {
    pub(crate) container_remap: FxHashMap<ContainerID, ContainerID>,
    pub(crate) element_remap: movable_list::ElementRemap,
    pub(crate) provenance: provenance::ProvenancePair,
    /// Start counter of the last undo/redo that could have re-inserted text.
    /// Only older steps need to look up style writers on copies.
    pub(crate) last_text_copy: Counter,
    /// Earliest `(end_counter, last_lamport)` cutoffs for generations that
    /// created container or element copies, ordered oldest-first.
    copy_cutoffs: VecDeque<(Counter, loro_common::Lamport)>,
}

impl UndoTables {
    pub(crate) fn from_container_remap(
        container_remap: FxHashMap<ContainerID, ContainerID>,
    ) -> Self {
        Self {
            container_remap,
            ..Default::default()
        }
    }

    pub(crate) fn clear(&mut self) {
        self.container_remap = FxHashMap::default();
        self.element_remap.clear();
        self.provenance = provenance::ProvenancePair::default();
        self.last_text_copy = 0;
        self.copy_cutoffs = VecDeque::new();
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.container_remap.capacity() * std::mem::size_of::<(ContainerID, ContainerID)>()
            + self.element_remap.estimated_bytes()
            + self.provenance.estimated_bytes()
            + self.copy_cutoffs.capacity() * std::mem::size_of::<(Counter, loro_common::Lamport)>()
    }

    #[inline]
    pub(crate) fn copy_cutoff(&self) -> Option<(Counter, loro_common::Lamport)> {
        self.copy_cutoffs.front().copied()
    }

    pub(crate) fn note_copy_generation(
        &mut self,
        end_counter: Counter,
        last_lamport: loro_common::Lamport,
    ) {
        self.copy_cutoffs.push_back((end_counter, last_lamport));
    }

    /// Expires container and element copies created through the latest cutoff
    /// whose `end <= min_live_start`, and trims leading `copy_cutoffs` entries
    /// that can no longer expire any surviving bounded copy.
    pub(crate) fn expire_copies_before(&mut self, min_live_start: Counter) -> bool {
        let mut expired = None;
        while self
            .copy_cutoffs
            .front()
            .is_some_and(|&(end, _)| end <= min_live_start)
        {
            expired = self.copy_cutoffs.pop_front();
        }
        let Some((end, lamport)) = expired else {
            return false;
        };
        let mut min_surviving_counter: Option<Counter> = None;
        // Derived ids have no counter. Keep them until the stacks empty.
        self.container_remap.retain(|_, copy| match copy {
            ContainerID::Normal { counter, .. } => {
                if *counter < end {
                    false
                } else {
                    min_surviving_counter =
                        Some(min_surviving_counter.map_or(*counter + 1, |m| m.min(*counter + 1)));
                    true
                }
            }
            ContainerID::Root { .. } => true,
        });
        self.container_remap.shrink_to_fit();
        let min_surviving_lamport = self.element_remap.expire_ids_through(lamport);
        if min_surviving_counter.is_none() && min_surviving_lamport.is_none() {
            self.copy_cutoffs = VecDeque::new();
        } else {
            while self.copy_cutoffs.front().is_some_and(|&(c_end, c_lp)| {
                min_surviving_counter.is_none_or(|mc| c_end < mc)
                    && min_surviving_lamport.is_none_or(|mlp| c_lp < mlp)
            }) {
                self.copy_cutoffs.pop_front();
            }
            if self.copy_cutoffs.is_empty() && self.copy_cutoffs.capacity() > 0 {
                self.copy_cutoffs = VecDeque::new();
            }
        }
        true
    }
}

/// How many uncommitted replies in a row an undo/redo commits, if committing one makes a
/// subscriber write the next.
const MAX_REPLY_COMMITS: usize = 4;

/// UndoManager is responsible for managing undo/redo from the current peer's perspective.
///
/// Undo/local is local: it cannot be used to undone the changes made by other peers.
/// If you want to undo changes made by other peers, you may need to use the time travel feature.
///
/// PeerID cannot be changed during the lifetime of the UndoManager
pub struct UndoManager {
    id: reply::UndoneBy,
    peer: Arc<AtomicU64>,
    tables: Arc<Mutex<UndoTables>>,
    inner: Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>,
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
///
/// The item is already on the stack when it is called, with empty metadata.
pub type OnPush = Box<
    dyn for<'a> Fn(UndoOrRedo, CounterSpan, Option<DiffEvent<'a>>) -> UndoItemMeta + Send + Sync,
>;
/// Called when an undo/redo call performs an item. Not called for an item
/// that leaves the stack another way: evicted by the stack limits, or skipped
/// by an undo/redo call because it would change nothing (`dead_steps`).
pub type OnPop = Box<dyn Fn(UndoOrRedo, CounterSpan, UndoItemMeta) + Send + Sync>;

/// The item for the opposite direction that an undo/redo pushed. What its subscribers write
/// joins it.
#[derive(Debug, Clone, Copy)]
struct UndoneStep {
    kind: UndoOrRedo,
    start: Counter,
    peer_changes: usize,
}

pub(crate) struct UndoManagerInner {
    /// End counter of the current peer's last processed op in the oplog.
    /// Kept valid across checkouts and peer changes so the next local edit or
    /// undo group always starts from the exact current counter.
    next_counter: Counter,
    /// How often the peer changed. The counters of an item identify it only for one peer.
    peer_changes: usize,
    undo_stack: Stack,
    redo_stack: Stack,
    // Also reachable by document-driven budget eviction, which only has Inner.
    tables: Arc<Mutex<UndoTables>>,
    remap_bytes: usize,
    /// Counter spans removed from `undo_stack` or `redo_stack` since the last
    /// provenance prune pass.
    provenance_removed: provenance::RemovedSpans,
    processing_undo: bool,
    /// Inverses of the commits made while `processing_undo`: the undo/redo's
    /// own ops, whose inverse is the opposite stack's item. `None` once one
    /// was missing.
    processing_inverses: Option<Vec<Arc<LocalInverse>>>,
    /// The item that the last undo/redo pushed.
    undone_step: Option<UndoneStep>,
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
    on_push: Option<Arc<OnPush>>,
    on_pop: Option<Arc<OnPop>>,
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

const MAX_COMPACT_INSERT_CONTAINERS: usize = 16;

/// Merge a subsequent contiguous insertion `(next_pos, next_len)` into an
/// existing compact insertion `(pos, len)` when `next_pos` falls within
/// `pos..=pos + len` without `u32` overflow.
#[inline]
fn try_coalesce_compact_insert(pos: u32, len: &mut u32, next_pos: u32, next_len: u32) -> bool {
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
pub(crate) struct CompactInsert<Id = ContainerID> {
    pub(crate) cid: Id,
    pub(crate) pos: u32,
    pub(crate) len: u32,
}

/// The inverse of one local commit, recorded while its ops were applied
/// (`txn::LocalInverseRecorder`). Applying `diff` right after `span` gives the
/// state at the commit's deps. See context/undo-log.md.
#[derive(Debug, Clone, Default)]
pub(crate) enum CompactInserts<Id = ContainerID> {
    #[default]
    None,
    One(CompactInsert<Id>),
    // Boxed to keep `size_of::<CompactInserts>()` compact for single-container
    // commits and memory-budget accounting.
    #[allow(clippy::box_collection)]
    Many(Box<Vec<CompactInsert<Id>>>),
}

impl<Id> CompactInserts<Id> {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::None)
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[CompactInsert<Id>] {
        match self {
            Self::None => &[],
            Self::One(entry) => std::slice::from_ref(entry),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [CompactInsert<Id>] {
        match self {
            Self::None => &mut [],
            Self::One(entry) => std::slice::from_mut(entry),
            Self::Many(v) => v.as_mut_slice(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, cid: Id, pos: u32, len: u32) {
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

    /// Coalesce a single insertion into `self` in place without mutating on
    /// failure (non-contiguous range, `u32` overflow, or container limit).
    pub(crate) fn try_push_coalescing(&mut self, cid: Id, pos: u32, len: u32) -> bool
    where
        Id: PartialEq,
    {
        if let Some(cur) = self.as_mut_slice().iter_mut().find(|c| c.cid == cid) {
            return try_coalesce_compact_insert(cur.pos, &mut cur.len, pos, len);
        }
        if self.as_slice().len() >= MAX_COMPACT_INSERT_CONTAINERS {
            return false;
        }
        self.push(cid, pos, len);
        true
    }

    pub(crate) fn estimated_heap_bytes_with(&self, id_heap: impl Fn(&Id) -> usize) -> usize {
        match self {
            Self::None => 0,
            Self::One(entry) => id_heap(&entry.cid),
            Self::Many(v) => {
                std::mem::size_of::<Vec<CompactInsert<Id>>>()
                    + v.capacity() * std::mem::size_of::<CompactInsert<Id>>()
                    + v.iter().map(|e| id_heap(&e.cid)).sum::<usize>()
            }
        }
    }
}

impl CompactInserts {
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
            let ok = self.try_push_coalescing(nxt.cid.clone(), nxt.pos, nxt.len);
            debug_assert!(ok);
        }
        true
    }

    fn compose_into(&self, target: &mut DiffBatch) {
        for entry in self.as_slice() {
            match target.cid_to_events.get_mut(&entry.cid) {
                Some(diff @ (Diff::Text(_) | Diff::List(_))) => {
                    assert!(
                        !target.full_state,
                        "cannot compose a full-state DiffBatch with an incremental one"
                    );
                    match diff {
                        Diff::Text(text) => {
                            text.delete(entry.pos as usize, entry.len as usize);
                        }
                        Diff::List(list) => {
                            list.delete(entry.pos as usize, entry.len as usize);
                        }
                        _ => unreachable!(),
                    }
                }
                Some(_) => {
                    unreachable!("a compact insert inverse must compose with text or list")
                }
                None => {
                    let op_diff = compact_insert_to_diff(
                        entry.cid.container_type(),
                        entry.pos as usize,
                        entry.len as usize,
                    );
                    target.upsert(entry.cid.clone(), op_diff);
                }
            }
        }
    }

    fn to_diff_batch(&self) -> DiffBatch {
        let mut diff = DiffBatch::default();
        self.compose_into(&mut diff);
        diff
    }

    fn estimated_heap_bytes(&self) -> usize {
        self.estimated_heap_bytes_with(container_id_estimated_bytes)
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
/// subtract the increments exactly, as checkout does. Counters created in
/// `span` are left out, as in [`drop_containers_created_in`].
fn counter_inverses<'a>(
    commits: impl Iterator<Item = &'a CommitInverse>,
    span: IdSpan,
    diff: &mut DiffBatch,
) {
    #[cfg(feature = "counter")]
    {
        let mut sums: Vec<(&ContainerID, crate::counter_sum::CounterSum)> = Vec::new();
        for (cid, increment) in commits.flat_map(|c| match &c.kind {
            CommitInverseKind::Compact(_) => [].iter(),
            CommitInverseKind::General(g) => g.counter_ops.iter(),
        }) {
            if created_in(cid, span) {
                continue;
            }
            match sums.iter_mut().find(|(c, _)| *c == cid) {
                Some((_, sum)) => sum.add(*increment, true),
                None => {
                    let mut sum = crate::counter_sum::CounterSum::default();
                    sum.add(*increment, true);
                    sums.push((cid, sum));
                }
            }
        }
        for (cid, sum) in sums {
            diff.upsert(cid.clone(), Diff::Counter(sum));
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
            CommitInverseKind::Compact(inserts) => inserts.compose_into(target),
            CommitInverseKind::General(g) => target.compose_inverse_ref(&g.diff),
        }
    }

    fn materialize_diff(&self) -> DiffBatch {
        match &self.kind {
            CommitInverseKind::Compact(inserts) => inserts.to_diff_batch(),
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
                            + v.as_ref().map_or(0, LoroValue::estimated_extra_heap_bytes)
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

pub(crate) fn compact_insert_to_diff(
    kind: loro_common::ContainerType,
    pos: usize,
    len: usize,
) -> Diff {
    match kind {
        loro_common::ContainerType::Text => Diff::Text(
            loro_delta::DeltaRopeBuilder::new()
                .retain(pos, Default::default())
                .delete(len)
                .build(),
        ),
        loro_common::ContainerType::List | loro_common::ContainerType::MovableList => Diff::List(
            loro_delta::DeltaRopeBuilder::new()
                .retain(pos, Default::default())
                .delete(len)
                .build(),
        ),
        _ => unreachable!("compact_insert_to_diff only handles Text, List, or MovableList"),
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

    fn can_chain(&self, b: &Self) -> bool {
        b.span.peer == self.span.peer
            && b.span.counter.start == self.span.counter.end
            && b.deps == Frontiers::from_id(self.span.id_last())
    }

    fn fallback_text_styles(&self) -> StepTextStyles {
        let has_general_text = self.commits.iter().any(|c| match &c.kind {
            CommitInverseKind::Compact(_) => false,
            CommitInverseKind::General(g) => g
                .diff
                .cid_to_events
                .values()
                .any(|d| matches!(d, Diff::Text(_))),
        });
        if has_general_text {
            StepTextStyles::Unknown
        } else {
            StepTextStyles::None
        }
    }

    /// `a` followed by `b`, if both are recorded and `b` continues right after
    /// `a` with no other op in between.
    pub(crate) fn chain(
        a: Option<Arc<LocalInverse>>,
        b: Option<&Arc<LocalInverse>>,
    ) -> Option<Arc<LocalInverse>> {
        let (mut a, b) = (a?, b?);
        if !a.can_chain(b) {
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
    #[cfg(any(test, debug_assertions))]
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
                diff.upsert(record.cid.clone(), d);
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

/// What waits for the end of the undo gate.
#[derive(Default)]
pub(crate) struct HeldDeliveries {
    pub(crate) post_commits: Vec<crate::txn::HeldCommit>,
    /// `on_push` for a step that no event recorded.
    checkpoint: Option<HookCall>,
}

/// The undo gate, see [`LoroDoc::lock_exclusive`]. Releasing it calls the subscribers of the
/// commits made under it.
pub(crate) struct Exclusive<'a> {
    doc: &'a LoroDoc,
    gate: Option<crate::lock::TxnExclusiveGuard<'a>>,
}

impl LoroDoc {
    /// Keep other threads' writers out, with every event of theirs recorded and, with
    /// `commit_pending`, the open transaction committed. An event is delivered after its
    /// commit released the transaction lock, so taking the gate alone could undo a step
    /// while a later edit is still missing from the stacks.
    ///
    /// User code must not run under the gate: it could wait for a thread that wants to
    /// write. So the pending edits are committed before, and the subscribers of commits
    /// made under it are called when it is released.
    ///
    /// Fails in a pre-commit or first-commit callback of the commit that is in progress.
    pub(crate) fn lock_exclusive(&self, commit_pending: bool) -> LoroResult<Exclusive<'_>> {
        let txn = &self.txn;
        if txn.is_held_by_current_thread() || txn.is_exclusive_to_current_thread() {
            return Err(LoroError::DuplicatedTransactionError);
        }
        // Other threads that edit without committing could keep this going, so after some
        // attempts their edits are committed under the gate.
        for attempt in 0.. {
            // Most undos find nothing to commit. The next check is under the gate.
            if commit_pending && self.has_pending_edits() {
                // An implicit commit preserves next-commit options across an empty commit.
                if attempt == 0 {
                    // With the replies of subscribers, or they would come after the undo.
                    self.with_barrier(|| {});
                } else {
                    // Only a subscriber that answers every event, or another thread, leaves more.
                    self.commit_pending_once();
                }
            }
            self.observer.settle_undo();
            let gate = txn.lock_exclusive();
            // A writer that passed the gate before it closed finishes first.
            let is_pending = self.has_pending_edits();
            if self.observer.is_undo_settled() && !(commit_pending && is_pending && attempt < 8) {
                *self.held_deliveries.lock() = Some(HeldDeliveries::default());
                return Ok(Exclusive {
                    doc: self,
                    gate: Some(gate),
                });
            }
        }
        unreachable!()
    }
}

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        let held = self.doc.held_deliveries.lock().take().unwrap_or_default();
        self.gate.take();
        let mut panic = DeferredPanic::default();
        if let Some(hook) = held.checkpoint {
            let running = self.doc.observer.run_hooks();
            panic.run(|| hook(None));
            panic.run(|| drop(running));
        }
        for (post_commit, id_span, hooks) in held.post_commits {
            panic.run(|| {
                self.doc
                    .emit_notified_post_commit(post_commit, id_span, hooks)
            });
        }
        if !std::thread::panicking() {
            panic.resume();
        }
    }
}

type SharedInner = Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>;

/// Returns the call of `on_push`, for when no lock is held.
fn record_checkpoint(
    inner: &SharedInner,
    dirty: &Arc<crate::loro::DocStatsDirty>,
    latest_counter: Counter,
    event: Option<&DiffEvent>,
) -> Option<HookCall> {
    let lock = MarkedUndoGuard::lock(inner, dirty);
    let span = UndoManagerInner::record_checkpoint_at(&lock, latest_counter, event, None)?;
    let on_push = lock.borrow().on_push.clone()?;
    let item = (lock.borrow().peer_changes, span);
    let (inner, dirty) = (inner.clone(), dirty.clone());
    Some(Box::new(move |event| {
        push_meta(&inner, &dirty, UndoOrRedo::Undo, item, &on_push, event)
    }))
}

/// Call `on_push` for the item of the span and store what it returns, unless the peer has
/// changed since `peer_changes`: then the item is gone.
fn push_meta(
    inner: &SharedInner,
    dirty: &Arc<crate::loro::DocStatsDirty>,
    kind: UndoOrRedo,
    (peer_changes, span): (usize, CounterSpan),
    on_push: &OnPush,
    event: Option<DiffEvent>,
) {
    let meta = on_push(kind, span, event);
    let lock = MarkedUndoGuard::lock(inner, dirty);
    let mut inner = lock.borrow_mut();
    if inner.peer_changes != peer_changes {
        return;
    }
    inner.stack_mut(kind).set_meta(meta, Some(span));
    inner.trim_undo_stack();
}

struct ProcessingUndoGuard {
    inner: Option<Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>>,
}

impl ProcessingUndoGuard {
    fn new(inner: Arc<parking_lot::ReentrantMutex<RefCell<UndoManagerInner>>>) -> Self {
        Self { inner: Some(inner) }
    }

    fn disarm(mut self) {
        self.inner = None;
    }

    fn finish(mut self, inner: &mut UndoManagerInner) {
        self.inner = None;
        inner.processing_undo = false;
        inner.processing_inverses = None;
        inner.reconcile_tables();
    }
}

impl Drop for ProcessingUndoGuard {
    fn drop(&mut self) {
        if let Some(inner_arc) = self.inner.take() {
            let lock = inner_arc.lock();
            let mut inner = lock.borrow_mut();
            inner.processing_undo = false;
            inner.processing_inverses = None;
            let remap_bytes = inner.tables.lock().estimated_bytes();
            inner.remap_bytes = remap_bytes;
            inner.reconcile_tables();
        }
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

#[inline]
fn update_cached_bytes(
    cached_bytes: &mut Option<usize>,
    before: Option<usize>,
    after: impl FnOnce() -> usize,
) {
    if let (Some(cached), Some(before)) = (cached_bytes, before) {
        *cached = cached.saturating_sub(before).saturating_add(after());
    }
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
            update_cached_bytes(cached_bytes, before, || self.estimated_bytes());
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
                update_cached_bytes(cached_bytes, before, || self.estimated_bytes());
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
    stack: VecDeque<StackRow>,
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

/// Which `(text_container, style_key)` pairs a `StackItem` may style when
/// undone/redone. `None` for all non-style edits (Map, List, MovableList, Tree,
/// Counter, plain Text inserts/deletes) so normal edits allocate nothing.
#[derive(Debug, Clone, Default)]
enum StepTextStyles {
    #[default]
    None,
    Keys(Vec<(ContainerIdx, InternalString)>),
    Unknown,
}

impl StepTextStyles {
    fn estimated_extra_heap_bytes(&self) -> usize {
        match self {
            Self::None | Self::Unknown => 0,
            Self::Keys(keys) => {
                keys.capacity() * std::mem::size_of::<(ContainerIdx, InternalString)>()
            }
        }
    }

    fn merge(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::Unknown, _) | (_, Self::None) => {}
            (_, Self::Unknown) => *self = Self::Unknown,
            (Self::None, Self::Keys(keys)) => *self = Self::Keys(keys.clone()),
            (Self::Keys(existing), Self::Keys(incoming)) => {
                for pair in incoming {
                    if !existing.contains(pair) {
                        existing.push(pair.clone());
                    }
                }
            }
        }
    }
}

fn text_styles_from_diff(changes: Option<&DocDiff>) -> StepTextStyles {
    let Some(changes) = changes else {
        return StepTextStyles::Unknown;
    };
    let mut keys: Vec<(ContainerIdx, InternalString)> = Vec::new();
    for item in changes.changes_for_undo() {
        let Diff::Text(text) = &item.diff else {
            continue;
        };
        let mut saw_styled_retain = false;
        let mut saw_delete = false;
        for delta_item in text.iter() {
            match delta_item {
                loro_delta::DeltaItem::Retain { attr, .. } => {
                    if !attr.0.is_empty() {
                        saw_styled_retain = true;
                        for key in attr.0.keys() {
                            let k = InternalString::from(key.as_str());
                            if !keys.iter().any(|(c, ek)| *c == item.idx && ek == &k) {
                                keys.push((item.idx, k));
                            }
                        }
                    }
                }
                loro_delta::DeltaItem::Replace { delete, .. } => {
                    if *delete > 0 {
                        saw_delete = true;
                    }
                }
            }
        }
        // Only called when `LocalInverse` is unavailable (e.g. a mark and
        // delete in the same transaction could hide the styled retain).
        if !saw_styled_retain && saw_delete {
            return StepTextStyles::Unknown;
        }
    }
    if keys.is_empty() {
        StepTextStyles::None
    } else {
        StepTextStyles::Keys(keys)
    }
}

#[derive(Debug, Clone)]
enum StepInverse {
    Recorded(Arc<LocalInverse>),
    Checkout(StepTextStyles),
}

impl StepInverse {
    #[inline]
    fn as_deref(&self) -> Option<&LocalInverse> {
        match self {
            Self::Recorded(inv) => Some(inv),
            Self::Checkout(_) => None,
        }
    }

    fn estimated_extra_bytes(&self) -> usize {
        match self {
            Self::Recorded(inv) => inv.estimated_bytes(),
            Self::Checkout(styles) => styles.estimated_extra_heap_bytes(),
        }
    }

    fn merge(&mut self, next: &Self) {
        let placeholder = Self::Checkout(StepTextStyles::None);
        match (std::mem::replace(self, placeholder), next) {
            (Self::Recorded(a), Self::Recorded(b)) => {
                *self = if a.can_chain(b) {
                    Self::Recorded(LocalInverse::chain(Some(a), Some(b)).unwrap())
                } else {
                    let mut styles = a.fallback_text_styles();
                    styles.merge(&b.fallback_text_styles());
                    Self::Checkout(styles)
                };
            }
            (Self::Recorded(a), Self::Checkout(styles)) => {
                let mut merged = a.fallback_text_styles();
                merged.merge(styles);
                *self = Self::Checkout(merged);
            }
            (Self::Checkout(mut existing), Self::Recorded(b)) => {
                existing.merge(&b.fallback_text_styles());
                *self = Self::Checkout(existing);
            }
            (Self::Checkout(mut existing), Self::Checkout(styles)) => {
                existing.merge(styles);
                *self = Self::Checkout(existing);
            }
        }
    }

    fn into_opposite_checkout(self) -> Self {
        match self {
            Self::Recorded(inv) => Self::Checkout(inv.fallback_text_styles()),
            Self::Checkout(styles) => Self::Checkout(styles),
        }
    }
}

#[derive(Debug, Clone)]
struct StackItem {
    span: CounterSpan,
    meta: UndoItemMeta,
    affected_cids: FxHashSet<ContainerID>,
    /// Either the recorded single-run inverse (`Recorded`) or the checkout
    /// text-style hint (`Checkout`) when this item requires a checkout.
    inverse: StepInverse,
}

impl StackItem {
    fn estimated_bytes(&self) -> usize {
        let value_bytes = self.meta.value.estimated_extra_heap_bytes();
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
        let inverse_bytes = self.inverse.estimated_extra_bytes();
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
        while self
            .top_item()
            .is_some_and(|top| top.inverse.as_deref().is_some())
        {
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
        self.top_item().map(|item| item.meta.clone())
    }

    /// Peek the top-most StackItem's counter span without modifying the stack.
    ///
    /// Returns None if the stack is empty.
    /// The span of the item that starts at `start`.
    fn span_from(&self, start: Counter) -> Option<CounterSpan> {
        let mut items = self.stack.iter().rev().flat_map(|row| row.0.iter().rev());
        items.find(|item| item.span.start == start).map(|i| i.span)
    }

    fn peek_top_span(&self) -> Option<CounterSpan> {
        self.top_item().map(|item| item.span)
    }

    fn peek_top_value(&self) -> Option<LoroValue> {
        self.top_item().map(|item| item.meta.value.clone())
    }

    pub fn pop(&mut self) -> Option<(StackItem, Arc<Mutex<DiffBatch>>)> {
        self.cached_bytes = None;
        while self.stack.back().unwrap().0.is_empty() && self.stack.len() > 1 {
            let (_, diff) = self.stack.pop_back().unwrap();
            let mut diff = diff.lock();
            if !diff.cid_to_events.is_empty() {
                self.stack
                    .back_mut()
                    .unwrap()
                    .1
                    .lock()
                    .compose_stack_changes(&mut diff);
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
        inverse: &StepInverse,
        incoming_cids: impl Iterator<Item = &'a ContainerID>,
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
        let mut incoming_cids = incoming_cids.peekable();
        let before_bytes = cached_bytes.is_some().then(|| last_span.estimated_bytes());
        last_span.span.end = span.end;
        last_span.inverse.merge(inverse);
        // An empty set means the checkpoint's containers are unknown.
        // Merging a known span cannot make that older span known.
        if last_span.affected_cids.is_empty() {
            // Already counted in `unknown_affected_count`.
        } else if incoming_cids.peek().is_none() {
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
        update_cached_bytes(cached_bytes, before_bytes, || last_span.estimated_bytes());
        true
    }

    /// Fast merge into the top `StackItem` directly from an event's container
    /// diffs without allocating an intermediate `FxHashSet<ContainerID>`.
    /// Returns `true` if merged into the top item.
    fn try_merge_top_from_events(
        &mut self,
        span: CounterSpan,
        events: &DocDiff,
        inverse: &StepInverse,
        group: Option<&UndoGroup>,
    ) -> bool {
        if self.should_start_new_row_for_remote_diff(group) {
            return false;
        }
        self.try_merge_top_item(
            span,
            inverse,
            events.changes_for_undo().map(|item| &item.id),
        )
    }

    pub fn push_with_merge_cids(
        &mut self,
        span: CounterSpan,
        meta: UndoItemMeta,
        affected_cids: FxHashSet<ContainerID>,
        inverse: StepInverse,
        can_merge: bool,
        group: Option<&UndoGroup>,
    ) {
        let should_create_new_entry = self.should_start_new_row_for_remote_diff(group);

        // Try to merge with the previous entry if allowed
        if !should_create_new_entry
            && can_merge
            && self.try_merge_top_item(span, &inverse, affected_cids.iter())
        {
            return;
        }

        let item = StackItem {
            span,
            meta,
            affected_cids,
            inverse,
        };
        self.relevant_cids.index_item(&item, &mut self.cached_bytes);
        let item_bytes = self.cached_bytes.is_some().then(|| item.estimated_bytes());
        self.size += 1;
        let added_cap_bytes = if should_create_new_entry {
            let old_rows_cap = self.stack.capacity();
            let mut v = VecDeque::new();
            v.push_back(item);
            let row_items_cap_bytes = v.capacity() * std::mem::size_of::<StackItem>();
            let next = self.stack.back().unwrap().1.lock().next_stack_row();
            self.stack.push_back((v, Arc::new(Mutex::new(next))));
            ((self.stack.capacity() - old_rows_cap) * std::mem::size_of::<StackRow>())
                .saturating_add(row_items_cap_bytes)
        } else {
            let last = self.stack.back_mut().unwrap();
            let old_items_cap = last.0.capacity();
            last.0.push_back(item);
            (last.0.capacity() - old_items_cap) * std::mem::size_of::<StackItem>()
        };
        if let (Some(cached), Some(item_bytes)) = (&mut self.cached_bytes, item_bytes) {
            *cached = cached
                .saturating_add(added_cap_bytes)
                .saturating_add(item_bytes);
        }
    }

    fn compose_remote_event<'a>(
        &mut self,
        diff: impl Iterator<Item = &'a ContainerDiff> + Clone,
        import: Option<(&std::sync::Weak<crate::LoroDocInner>, &DocDiff)>,
    ) {
        if self.is_empty() {
            return;
        }
        self.cached_bytes = None;
        let mut row = self.stack.back().unwrap().1.lock();
        let Some((doc, event)) = import else {
            return row.record_changes(diff, ChangeSource::Skipped);
        };
        if !row.tracks_local_marks
            || !diff
                .clone()
                .any(|item| item.change().is_some_and(text_styles::has_mark))
        {
            return row.record_changes(diff, ChangeSource::Ready);
        }
        let Some(doc) = doc.upgrade() else { return };
        let mut state = doc.state.lock();
        if state.frontiers != event.to || state.is_in_txn() {
            // An import queued inside a subscriber may arrive after more edits.
            // Catch up the entire event at its target version, before recording
            // anything here. Otherwise its positional edits would apply twice.
            drop(state);
            drop(row);
            return self.seal_missed_changes(&event.state_from, &event.to);
        }
        row.record_changes(diff, ChangeSource::Import(&mut state));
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
        let next = row.lock().next_stack_row();
        self.missed.push((row, from.clone(), to.clone()));
        self.stack
            .push_back((VecDeque::new(), Arc::new(Mutex::new(next))));
    }

    /// The performing row ends at the deletion: its copy omits hidden edits.
    /// Every older row on that stack precedes the deletion, so even edits
    /// from a previous hidden interval are already in the copied content.
    fn copy_recorded_changes(
        &mut self,
        copies: &[(ContainerID, ContainerID)],
        performing: Option<&Arc<Mutex<DiffBatch>>>,
    ) {
        self.cached_bytes = None;
        for (_, recorded) in self.stack.iter() {
            let before_deletion = performing.is_some_and(|row| !Arc::ptr_eq(row, recorded));
            let mut batch = recorded.lock();
            for (source, copy) in copies {
                if batch.cid_to_events.contains_key(copy) {
                    continue;
                }
                let changes = batch.changes_for_target(source, || !before_deletion);
                if let Some(changes) = changes.cloned() {
                    batch.upsert(copy.clone(), changes);
                }
            }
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
            && self.stack.capacity() <= 4
            && self.stack[0].0.is_empty()
            && self.stack[0].0.capacity() == 0
            && self.stack[0].1.lock().cid_to_events.is_empty()
            && self.missed.capacity() == 0
            && self.relevant_cids.is_zero_capacity()
        {
            return;
        }
        self.missed = Vec::new();
        self.relevant_cids.clear();
        self.stack = VecDeque::from([(VecDeque::new(), Arc::new(Mutex::new(Default::default())))]);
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

    fn front_start(&self) -> Option<Counter> {
        self.stack
            .iter()
            .find_map(|(items, _)| items.front())
            .map(|item| item.span.start)
    }

    /// Returns the change to this stack's byte estimate without walking retained items.
    fn pop_front_row(
        stack: &mut VecDeque<StackRow>,
        missed: &mut Vec<(Arc<Mutex<DiffBatch>>, Frontiers, Frontiers)>,
        account: bool,
        freed: &mut usize,
    ) {
        let (items, diff) = stack.pop_front().unwrap();
        if !missed.is_empty() {
            missed.retain(|(row, _, _)| !Arc::ptr_eq(row, &diff));
            if missed.is_empty() && missed.capacity() > 16 {
                *missed = Vec::new();
            }
        }
        if account {
            *freed = freed
                .saturating_add(items.capacity() * std::mem::size_of::<StackItem>())
                .saturating_add(diff.lock().estimated_bytes());
        }
    }

    fn pop_front_inner(&mut self, account_bytes: bool) -> (usize, Option<CounterSpan>) {
        if self.is_empty() {
            return (0, None);
        }
        let account = account_bytes || self.cached_bytes.is_some();
        let mut freed = 0usize;
        while self
            .stack
            .front()
            .is_some_and(|(items, _)| items.is_empty())
        {
            Self::pop_front_row(&mut self.stack, &mut self.missed, account, &mut freed);
        }
        self.size -= 1;
        let item = {
            let first = self.stack.front_mut().unwrap();
            let item = first.0.pop_front().expect("nonempty undo row");
            if account {
                freed = freed.saturating_add(item.estimated_bytes());
            }
            if first.0.is_empty() {
                Self::pop_front_row(&mut self.stack, &mut self.missed, account, &mut freed);
            }
            item
        };
        let span = item.span;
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
        (freed, Some(span))
    }

    fn set_top_meta(&mut self, meta: UndoItemMeta) {
        self.set_meta(meta, None);
    }

    /// Set the metadata of the item that `span` started, or of the top item. A later commit
    /// may have extended the item. Nothing happens if it is gone.
    fn set_meta(&mut self, meta: UndoItemMeta, span: Option<CounterSpan>) {
        let Self {
            stack,
            cached_bytes,
            relevant_cids,
            ..
        } = self;
        let mut items = stack
            .iter_mut()
            .rev()
            .flat_map(|row| row.0.iter_mut().rev());
        let item = match span {
            Some(span) => items.find(|item| item.span.start == span.start),
            None => items.next(),
        };
        let Some(last) = item else {
            return;
        };
        let before = cached_bytes.is_some().then(|| last.estimated_bytes());
        let old = std::mem::replace(&mut last.meta, meta);
        update_cached_bytes(cached_bytes, before, || last.estimated_bytes());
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
    static PROVENANCE_LIVE_SPAN_SCANS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
}

impl UndoManagerInner {
    fn new(last_counter: Counter, tables: Arc<Mutex<UndoTables>>) -> Self {
        Self {
            peer_changes: 0,
            next_counter: last_counter,
            undo_stack: Default::default(),
            redo_stack: Default::default(),
            tables,
            remap_bytes: 0,
            provenance_removed: provenance::RemovedSpans::None,
            processing_undo: false,
            processing_inverses: None,
            undone_step: None,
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

    #[inline]
    fn record_removed_span(&mut self, span: CounterSpan) {
        if let Some(span) = provenance::NonEmptySpan::new(span.start, span.end) {
            self.provenance_removed.record_span(span);
        }
    }

    fn clear_stack(&mut self, kind: UndoOrRedo, release_now: bool) {
        if !self.stack(kind).is_empty() {
            self.provenance_removed.record_any();
        }
        self.stack_mut(kind).clear();
        if release_now {
            self.reconcile_tables();
        }
    }

    fn clear_all_stacks(&mut self) {
        if !self.undo_stack.is_empty() || !self.redo_stack.is_empty() {
            self.provenance_removed.record_any();
        }
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.reconcile_tables();
    }

    fn pop_front_tracked(&mut self, kind: UndoOrRedo, account_bytes: bool) -> bool {
        let (_, popped_span) = self.stack_mut(kind).pop_front_inner(account_bytes);
        if let Some(span) = popped_span {
            self.record_removed_span(span);
            true
        } else {
            false
        }
    }

    /// Returns true if a given container diff is disjoint with the current group.
    /// They are disjoint if they have no overlap in changed container ids.
    fn is_disjoint_with_group(&self, diff: &DocDiff) -> bool {
        let Some(group) = &self.group else {
            return false;
        };

        diff.changes_for_undo()
            .all(|d| !group.affected_cids.contains(&d.id))
    }

    #[inline]
    fn stack(&self, kind: UndoOrRedo) -> &Stack {
        match kind {
            UndoOrRedo::Undo => &self.undo_stack,
            UndoOrRedo::Redo => &self.redo_stack,
        }
    }

    #[inline]
    fn stack_mut(&mut self, kind: UndoOrRedo) -> &mut Stack {
        match kind {
            UndoOrRedo::Undo => &mut self.undo_stack,
            UndoOrRedo::Redo => &mut self.redo_stack,
        }
    }

    fn group_should_merge(&self, previous: Counter) -> bool {
        self.group
            .as_ref()
            .is_some_and(|g| previous != g.start_counter)
    }

    fn finish_checkpoint(&mut self, latest_counter: Counter) {
        self.next_counter = latest_counter;
        self.clear_stack(UndoOrRedo::Redo, false);
        self.trim_undo_stack();
    }

    /// Returns the span for `on_push`. The item is on the stack by then, with empty
    /// metadata, so that the hook can use the manager.
    fn record_checkpoint_at(
        this: &RefCell<Self>,
        latest_counter: Counter,
        event: Option<&DiffEvent>,
        now: Option<Timestamp>,
    ) -> Option<CounterSpan> {
        let previous = this.borrow().next_counter;

        // Lower: a commit from before this manager existed or before its peer changed,
        // whose event arrives now. The manager already starts after it.
        if latest_counter <= previous {
            return None;
        }

        let span = CounterSpan::new(previous, latest_counter);
        // Usable only if it covers exactly the ops of this checkpoint.
        let changes = event.as_ref().map(|e| e.event_meta);
        let inverse = match event
            .as_ref()
            .and_then(|e| e.event_meta.local_inverse.clone())
            .filter(|inv| inv.span.counter == span)
        {
            Some(inv) => StepInverse::Recorded(inv),
            None => StepInverse::Checkout(text_styles_from_diff(changes)),
        };

        if let (Some(group), Some(changes)) = (&mut this.borrow_mut().group, changes) {
            for item in changes.changes_for_undo() {
                if !group.affected_cids.contains(&item.id) {
                    group.affected_cids.insert(item.id.clone());
                }
            }
        }

        let has_on_push = this.borrow().on_push.is_some();
        if !has_on_push {
            let mut this = this.borrow_mut();
            let this: &mut Self = &mut this;
            if !this.undo_stack.is_empty() && this.group_should_merge(previous) {
                if let Some(changes) = changes {
                    if this.undo_stack.try_merge_top_from_events(
                        span,
                        changes,
                        &inverse,
                        this.group.as_ref(),
                    ) {
                        this.finish_checkpoint(latest_counter);
                        return None;
                    }
                }
            }
        }

        let affected_cids: FxHashSet<ContainerID> = changes
            .into_iter()
            .flat_map(DocDiff::changes_for_undo)
            .map(|item| item.id.clone())
            .collect();

        let now = now.unwrap_or_else(|| get_sys_timestamp() as Timestamp);
        let mut this = this.borrow_mut();
        let this: &mut Self = &mut this;
        // A backwards wall clock must not merge otherwise separate undo items.
        let elapsed = now - this.last_undo_time;
        let in_merge_interval = (0..this.merge_interval_in_ms).contains(&elapsed);

        // An open group decides on its own: its first push starts a new item
        // even inside the merge interval, as `group_start` promises.
        let should_merge = !this.undo_stack.is_empty()
            && if this.group.is_some() {
                this.group_should_merge(previous)
            } else {
                in_merge_interval
            };

        let previous_len = this.undo_stack.len();
        let merge_group = should_merge.then_some(this.group.as_ref()).flatten();
        this.undo_stack.push_with_merge_cids(
            span,
            UndoItemMeta::default(),
            affected_cids,
            inverse,
            should_merge,
            merge_group,
        );
        // A requested merge can still create an item (e.g. after an import).
        // Only an actual merge keeps the previous item's window.
        if this.undo_stack.len() > previous_len {
            this.last_undo_time = now;
        }

        this.finish_checkpoint(latest_counter);
        has_on_push.then_some(span)
    }

    /// Add a commit that replies to an undo/redo (see [`reply`]) to the step it pushed, or to
    /// that of a later call. If that is not possible, take it like a commit with an excluded
    /// origin: a reply is never a step of its own and never clears the redo stack.
    fn record_reply(&mut self, event: &DiffEvent, latest_counter: Counter) {
        let changes = event.event_meta;
        let span = CounterSpan::new(self.next_counter, latest_counter);
        let step = self.undone_step.filter(|step| {
            step.peer_changes == self.peer_changes
                && span.start < span.end
                && self.stack(step.kind).peek_top_span().map(|top| top.start) == Some(step.start)
        });
        let is_merged = step.is_some_and(|step| {
            let inverse = match &changes.local_inverse {
                Some(inverse) if inverse.span.counter == span => {
                    StepInverse::Recorded(inverse.clone())
                }
                _ => StepInverse::Checkout(text_styles_from_diff(Some(changes))),
            };
            // Other changes may have come in between. The reply still joins the step if they
            // touch no container of either. Otherwise they would be between two spans of one
            // step and after it, and the step would be rebased over them twice.
            let mut group = UndoGroup::new(span.start);
            if let Some(item) = self.stack(step.kind).top_item() {
                group
                    .affected_cids
                    .extend(item.affected_cids.iter().cloned());
            }
            group
                .affected_cids
                .extend(changes.changes_for_undo().map(|x| x.id.clone()));
            self.stack_mut(step.kind).try_merge_top_from_events(
                span,
                changes,
                &inverse,
                Some(&group),
            )
        });
        if let Some(step) = step.filter(|_| is_merged) {
            self.next_counter = latest_counter;
            // Undoing the step takes the reply back, but the steps on the other stack are
            // next while it is there, so their positions move. Only positions: a value of the
            // reply must not win over that of a step, which would then have no effect.
            let moved = changes
                .changes_for_undo()
                .filter(|item| matches!(item.diff, Diff::Text(_) | Diff::List(_)));
            self.stack_mut(step.kind.opposite())
                .compose_remote_event(moved, None);
            self.shrink_to_fit();
        } else {
            self.record_excluded(changes, latest_counter);
        }
    }

    /// Paused and excluded-origin edits are not recorded as undo steps, but their effects must
    /// be composed into both stacks so transforms stay correct, and `next_counter` must advance
    /// so the next recorded item does not fold these edits into its span.
    fn record_excluded(&mut self, changes: &DocDiff, latest_counter: Counter) {
        self.compose_remote_event(changes, None);
        self.shrink_to_fit();
        // Lower: see `record_checkpoint_at`.
        self.next_counter = self.next_counter.max(latest_counter);
    }

    fn collect_live_spans(&self) -> SmallVec<[provenance::NonEmptySpan; 16]> {
        #[cfg(test)]
        PROVENANCE_LIVE_SPAN_SCANS.with(|c| {
            let (calls, items) = c.get();
            c.set((
                calls + 1,
                items + self.undo_stack.len() + self.redo_stack.len(),
            ));
        });
        let mut spans: SmallVec<[provenance::NonEmptySpan; 16]> = SmallVec::new();
        for stack in [&self.undo_stack, &self.redo_stack] {
            for (items, _) in &stack.stack {
                for item in items {
                    if let Some(span) =
                        provenance::NonEmptySpan::new(item.span.start, item.span.end)
                    {
                        spans.push(span);
                    }
                }
            }
        }
        provenance::merge_spans(&mut spans);
        spans
    }

    fn collect_candidate_older_style_steps(
        &self,
        touched: &[(ContainerIdx, InternalString, Counter)],
        match_any_container: bool,
    ) -> SmallVec<[provenance::OlderStyleStep; 4]> {
        let mut out: SmallVec<[provenance::OlderStyleStep; 4]> = SmallVec::new();
        for stack in [&self.undo_stack, &self.redo_stack] {
            for (items, _) in &stack.stack {
                for item in items {
                    let Some(span) = provenance::NonEmptySpan::new(item.span.start, item.span.end)
                    else {
                        continue;
                    };
                    let StepInverse::Checkout(styles) = &item.inverse else {
                        continue;
                    };
                    match styles {
                        StepTextStyles::None => {}
                        StepTextStyles::Unknown => {
                            out.push(provenance::OlderStyleStep::Unknown { span });
                        }
                        StepTextStyles::Keys(keys) => {
                            for (c, k) in keys {
                                if touched
                                    .iter()
                                    .any(|(tc, tk, _)| tk == k && (match_any_container || tc == c))
                                {
                                    out.push(provenance::OlderStyleStep::Known {
                                        span,
                                        container: *c,
                                        style_key: k.clone(),
                                        lamports: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn reconcile_tables(&mut self) {
        // The popped step is still live until it has succeeded or rolled back.
        // During that interval the transaction can hold the tables lock.
        if self.processing_undo {
            return;
        }
        if self.undo_stack.is_empty() {
            self.undo_stack.clear();
        }
        if self.redo_stack.is_empty() {
            self.redo_stack.clear();
        }
        if self.undo_stack.is_empty() && self.redo_stack.is_empty() {
            self.last_popped_selection = None;
            self.provenance_removed = provenance::RemovedSpans::None;
            if self.remap_bytes != 0 {
                self.tables.lock().clear();
                self.remap_bytes = 0;
            }
            return;
        }
        let removed = std::mem::take(&mut self.provenance_removed);
        let min_live_start = [&self.undo_stack, &self.redo_stack]
            .into_iter()
            .filter_map(|s| s.front_start())
            .min();
        let (needs_expire, needs_prune) = {
            let tables = self.tables.lock();
            let needs_expire = tables
                .copy_cutoff()
                .is_some_and(|(end, _)| min_live_start.is_none_or(|start| start >= end));
            let needs_prune = self.remap_bytes != 0 && tables.provenance.needs_prune(removed);
            (needs_expire, needs_prune)
        };
        if !needs_expire && !needs_prune {
            return;
        }
        let live_spans = needs_prune.then(|| self.collect_live_spans());
        let mut tables = self.tables.lock();
        let mut changed = false;
        if needs_expire {
            if let Some(min_start) = min_live_start {
                changed |= tables.expire_copies_before(min_start);
            }
        }
        if let Some(live_spans) = live_spans.as_deref() {
            changed |= tables.provenance.prune(live_spans, removed);
        }
        if changed {
            self.remap_bytes = tables.estimated_bytes();
        }
    }

    pub(crate) fn used_bytes(&self) -> usize {
        #[cfg(test)]
        UNDO_SIZE_WALKS.with(|n| n.set(n.get() + 1));
        self.undo_stack
            .estimated_bytes()
            .saturating_add(self.redo_stack.estimated_bytes())
            .saturating_add(self.remap_bytes)
    }

    pub(crate) fn set_max_undo_bytes_from_doc(&mut self, max_bytes: usize) {
        self.max_undo_bytes = max_bytes;
        self.shrink_to_fit();
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.reconcile_tables();
        if self.max_undo_bytes == usize::MAX {
            return;
        }
        #[cfg(test)]
        if self.undo_stack.cached_bytes.is_none() || self.redo_stack.cached_bytes.is_none() {
            UNDO_SIZE_WALKS.with(|n| n.set(n.get() + 1));
        }
        let mut stack_bytes = self
            .undo_stack
            .ensure_cached_bytes()
            .saturating_add(self.redo_stack.ensure_cached_bytes());
        let mut used_bytes = stack_bytes.saturating_add(self.remap_bytes);
        while used_bytes > self.max_undo_bytes {
            let before = used_bytes;
            let popped = if !self.undo_stack.is_empty() {
                self.pop_front_tracked(UndoOrRedo::Undo, true)
            } else if !self.redo_stack.is_empty() {
                self.pop_front_tracked(UndoOrRedo::Redo, true)
            } else {
                false
            };
            if !popped {
                break;
            }
            stack_bytes = self
                .undo_stack
                .ensure_cached_bytes()
                .saturating_add(self.redo_stack.ensure_cached_bytes());
            // Only sweep expired remaps mid-loop once stack_bytes alone fits in
            // the budget (so freeing remaps can stop eviction) or both stacks
            // are empty. Otherwise we must pop another item regardless, avoiding
            // repeated full-stack live-span scans on every pop.
            if stack_bytes <= self.max_undo_bytes
                || (self.undo_stack.is_empty() && self.redo_stack.is_empty())
            {
                self.reconcile_tables();
            }
            used_bytes = stack_bytes.saturating_add(self.remap_bytes);
            if used_bytes >= before && self.undo_stack.is_empty() && self.redo_stack.is_empty() {
                break;
            }
        }
        if !self.provenance_removed.is_none() {
            self.reconcile_tables();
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

    fn supersede_provenance_from_remote_diff(&mut self, diff: &DocDiff) {
        if self.paused || self.remap_bytes == 0 {
            return;
        }
        let mut tables = self.tables.lock();
        if !tables.provenance.values.has_single_targets() {
            return;
        }
        let next_counter = self.next_counter;
        for e in diff.changes_for_undo() {
            if let Diff::Map(map) = &e.diff {
                for (key, value) in &map.updated {
                    tables.provenance.values.supersede_map_key_by_remote(
                        e.idx,
                        key,
                        value.idlp,
                        next_counter,
                    );
                }
            }
        }
    }

    fn compose_remote_event(
        &mut self,
        diff: &DocDiff,
        imported: Option<&std::sync::Weak<crate::LoroDocInner>>,
    ) {
        let source = imported.map(|doc| (doc, diff));
        if self.undo_stack.is_empty() && self.redo_stack.is_empty() {
            return;
        }

        if self.undo_stack.has_unknown_affected_cids()
            || self.redo_stack.has_unknown_affected_cids()
        {
            self.undo_stack
                .compose_remote_event(diff.changes_for_undo(), source);
            self.redo_stack
                .compose_remote_event(diff.changes_for_undo(), source);
            return;
        }

        let tables = (self.remap_bytes != 0).then(|| self.tables.lock());
        let filtered: SmallVec<[&ContainerDiff; 8]> = diff
            .changes_for_undo()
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
                    || tables.as_ref().is_some_and(|t| {
                        t.container_remap.contains_key(&e.id)
                            || t.container_remap.values().any(|new_cid| new_cid == &e.id)
                    })
            })
            .collect();
        drop(tables);
        if filtered.is_empty() {
            return;
        }

        self.undo_stack
            .compose_remote_event(filtered.iter().copied(), source);
        self.redo_stack
            .compose_remote_event(filtered.iter().copied(), source);
    }

    fn trim_undo_stack(&mut self) {
        while self.undo_stack.len() > self.max_stack_size {
            if !self.pop_front_tracked(UndoOrRedo::Undo, false) {
                break;
            }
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
            let tracked = {
                let lock = self.lock_inner();
                let inner = lock.borrow();
                [&inner.undo_stack, &inner.redo_stack].iter().any(|stack| {
                    stack
                        .stack
                        .back()
                        .is_some_and(|row| row.1.lock().tracks_local_marks)
                })
            };
            self.doc
                .diff_events_at_target(from, to, crate::state::Recording::History, |events| {
                    // A later local edit can already have moved or deleted this
                    // text. Capture its writers while still at the old positions.
                    if tracked {
                        text_styles::capture_imported_marks(&self.doc, events);
                    }
                })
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
        let mut stretches: Vec<(Frontiers, Frontiers, Vec<DocDiff>)> = Vec::new();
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
            row.lock().record_changes(
                changes.iter().flat_map(DocDiff::changes_for_undo),
                ChangeSource::Ready,
            );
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
                    stack.stack.back().unwrap().1.lock().record_changes(
                        changes.iter().flat_map(DocDiff::changes_for_undo),
                        ChangeSource::Ready,
                    );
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
    fn skip_dead_steps(&self, kind: UndoOrRedo) {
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
        let tables = self.tables.lock();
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
                &tables,
            )
        };
        let skipped = inner.stack_mut(kind).drop_dead_top_steps(&mut judge);
        if skipped > 0 {
            inner.provenance_removed.record_any();
        }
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

    /// Wait until the stacks have every change that other threads applied.
    fn settle(&self) {
        self.doc.observer.settle_undo();
    }

    fn id(&self) -> reply::UndoneBy {
        self.id
    }

    fn lock_inner(&self) -> MarkedUndoGuard<'_> {
        MarkedUndoGuard::lock(&self.inner, &self.doc.stats_dirty)
    }

    pub fn new(doc: &LoroDoc) -> Self {
        let peer = Arc::new(AtomicU64::new(doc.peer_id()));
        let peer_clone = peer.clone();
        let doc_weak = Arc::downgrade(&doc.inner);
        let tables = Arc::new(Mutex::new(UndoTables::default()));
        let inner = Arc::new(ReentrantMutex::new(RefCell::new({
            let mut u = UndoManagerInner::new(get_counter_end(doc, doc.peer_id()), tables.clone());
            if let Some(max_bytes) = doc.memory_budget().max_undo_bytes {
                u.max_undo_bytes = max_bytes;
            }
            u
        })));
        let inner_clone = inner.clone();
        let dirty = doc.stats_dirty.clone();
        let id = reply::UndoneBy::new();
        let undo_sub = doc.subscribe_undo(Box::new(move |notice| {
            let event = match notice {
                ManagerNotice::Event(event) => event,
                ManagerNotice::Peer(id) => {
                    let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                    let mut inner = lock.borrow_mut();
                    inner.in_sync_with = None;
                    inner.next_counter = id.counter;
                    inner.peer_changes += 1;
                    if inner.group.is_some() {
                        // The stacks were cleared, so an active group starts over from
                        // the new peer's counter, like a group started now.
                        inner.group = Some(UndoGroup::new(id.counter));
                    }
                    inner.clear_all_stacks();
                    peer_clone.store(id.peer, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
            };
            match event.event_meta.by {
                EventTriggerKind::Local => {
                    // DocState::commit_txn sets the state to this commit's last
                    // op. The log can have extra heads during detached editing,
                    // and the live state may have changed before delivery.
                    let local_head =
                        event.event_meta.to.iter().find(|x| {
                            x.peer == peer_clone.load(std::sync::atomic::Ordering::Relaxed)
                        });
                    let state_after = local_head
                        .map(Frontiers::from_id)
                        .unwrap_or_else(|| event.event_meta.to.clone());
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
                        inner.processing_inverses =
                            match (inner.processing_inverses.take(), inverse) {
                                (Some(mut v), Some(inv)) => {
                                    v.push(inv);
                                    Some(v)
                                }
                                _ => None,
                            };
                        return None;
                    }
                    if let Some(head) = local_head {
                        let is_paused = lock.borrow().paused;
                        let should_exclude = lock
                            .borrow()
                            .exclude_origin_prefixes
                            .iter()
                            .any(|x| event.event_meta.origin.starts_with(&**x));
                        let latest_counter = head.counter + 1;
                        let is_reply = event.event_meta.undone_by == Some(id);
                        if is_paused || should_exclude {
                            lock.borrow_mut()
                                .record_excluded(event.event_meta, latest_counter);
                        } else if is_reply {
                            lock.borrow_mut().record_reply(&event, latest_counter);
                        } else {
                            return record_checkpoint(
                                &inner_clone,
                                &dirty,
                                latest_counter,
                                Some(&event),
                            );
                        }
                    }
                }
                EventTriggerKind::Import => {
                    // An import may bring back a container or element an earlier
                    // step recreated. Nothing is done about that here: each step
                    // follows a remap only while its original is dead
                    // (`undo::remap`).
                    {
                        let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                        let mut inner = lock.borrow_mut();
                        // An import records the version applied to the state even
                        // if a subscriber has since detached the document.
                        let event = event.event_meta;
                        // A container subscriber can commit before this root callback.
                        // Observing that newer commit already put the intervening
                        // import on the stacks as a missed stretch.
                        let already_observed = inner.in_sync_with.as_ref().is_some_and(|seen| {
                            seen != &event.state_from && is_ahead(&doc_weak, seen, &event.to)
                        });
                        let is_import_disjoint = inner.is_disjoint_with_group(event);
                        if !already_observed {
                            inner.observe(&event.state_from, event.to.clone(), |seen, from| {
                                missed_changes(&doc_weak, seen, from)
                            });
                            inner.compose_remote_event(event, Some(&doc_weak));
                        }
                        inner.supersede_provenance_from_remote_diff(event);

                        // If the import is not disjoint, we end the active group
                        // all subsequent changes will be new undo items
                        if !is_import_disjoint {
                            inner.group = None;
                        }
                        inner.shrink_to_fit();
                    }
                }
                EventTriggerKind::Checkout => {
                    // Read when the checkout ended: by now there may be later edits.
                    let next_id = event.event_meta.next_id;
                    {
                        let lock = MarkedUndoGuard::lock(&inner_clone, &dirty);
                        if lock.borrow().paused {
                            // The stacks stay, and the checkout is not composed
                            // into them (a round trip would not cancel out).
                            // Where the state ends up is compared with
                            // `in_sync_with` later.
                            return None;
                        } else {
                            let mut inner = lock.borrow_mut();
                            inner.in_sync_with = None;
                            inner.group = None;
                            if let Some(next_id) = next_id {
                                inner.next_counter = next_id.counter;
                            }
                            inner.clear_all_stacks();
                        }
                    }
                }
            }
            None
        }));

        {
            let mut managers = doc.undo_managers.lock();
            managers.retain(|w| w.strong_count() > 0);
            managers.push(Arc::downgrade(&inner));
            doc.active_undo_managers
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }

        UndoManager {
            id,
            peer,
            tables,
            inner,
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

        self.settle();
        let lock = self.lock_inner();
        let mut inner = lock.borrow_mut();

        if inner.group.is_some() {
            return Err(LoroError::UndoGroupAlreadyStarted);
        }

        inner.group = Some(UndoGroup::new(inner.next_counter));

        Ok(())
    }

    pub fn group_end(&self) {
        self.settle();
        self.lock_inner().borrow_mut().group = None;
    }

    pub fn peer(&self) -> PeerID {
        self.peer.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_merge_interval(&self, interval: i64) {
        self.settle();
        self.lock_inner().borrow_mut().merge_interval_in_ms = interval;
    }

    pub fn set_max_undo_steps(&self, size: usize) {
        let inner = self.lock_inner();
        let mut inner = inner.borrow_mut();
        inner.max_stack_size = size;
        inner.trim_undo_stack();
    }

    pub fn add_exclude_origin_prefix(&self, prefix: &str) {
        self.settle();
        self.inner
            .lock()
            .borrow_mut()
            .exclude_origin_prefixes
            .push(prefix.into());
    }

    pub fn record_new_checkpoint(&self) -> LoroResult<()> {
        let _exclusive = self.doc.lock_exclusive(true)?;
        self.record_checkpoint_under_gate();
        Ok(())
    }

    fn record_checkpoint_under_gate(&self) {
        self.doc.with_barrier(|| {});
        let counter = get_counter_end(&self.doc, self.peer());
        let hook = record_checkpoint(&self.inner, &self.doc.stats_dirty, counter, None);
        if let Some(held) = self.doc.held_deliveries.lock().as_mut() {
            held.checkpoint = hook;
        }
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
        self.perform(UndoOrRedo::Undo)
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
        self.perform(UndoOrRedo::Redo)
    }

    fn perform(&self, kind: UndoOrRedo) -> LoroResult<bool> {
        if self.lock_inner().borrow().paused {
            return Ok(false);
        }
        let doc = &self.doc.clone();
        let exclusive = self.doc.lock_exclusive(true)?;
        // Marks the commit of this step, and with that the replies of its subscribers.
        let reply = reply::reply_scope(Some(self.id()));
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
        self.record_checkpoint_under_gate();
        self.catch_up()?;
        // The steps on top that would change nothing are dropped, so this
        // call performs the first one that has an effect.
        self.skip_dead_steps(kind);
        let end_counter = get_counter_end(doc, self.peer());
        let top = {
            let lock = self.lock_inner();
            let mut inner = lock.borrow_mut();
            inner.processing_undo = true;
            inner.processing_inverses = Some(Vec::new());
            inner.stack_mut(kind).pop()
        };
        let guard = ProcessingUndoGuard::new(self.inner.clone());

        // A callback that panics must not leave the stacks behind the document.
        let mut panic = DeferredPanic::default();
        let mut executed = false;
        let mut hooks = None;
        // A no-op still consumes this item. Never cross its history boundary
        // to undo/redo an unrelated edit in the same call.
        if let Some((mut span, remote_diff)) = top {
            let mut next_push_selection = None;
            let mut next_affected_cids = std::mem::take(&mut span.affected_cids);
            let outcome = {
                // We need to clone this because otherwise <transform_delta> will be applied to the same remote diff
                let remote_change_clone = remote_diff.lock().clone();
                let mut rejected_step = None;
                let res = {
                    let mut tables = self.tables.lock();
                    let res = doc.undo_internal_with(
                        IdSpan {
                            peer: self.peer(),
                            counter: span.span,
                        },
                        span.inverse.as_deref(),
                        &mut tables,
                        Some(&remote_change_clone),
                        &mut rejected_step,
                    );
                    if let Ok(ref outcome) = res {
                        if let Some(ref diff) = outcome.before_diff {
                            next_affected_cids.extend(diff.cid_to_events.keys().cloned());
                            if diff.cid_to_events.values().any(|change| match change {
                                Diff::Text(t) => t.iter().any(|op| {
                                    matches!(op, loro_delta::DeltaItem::Replace { value, .. } if !value.is_empty())
                                }),
                                _ => false,
                            }) {
                                tables.last_text_copy = end_counter;
                            }
                        }
                        let extra: Vec<ContainerID> = next_affected_cids
                            .iter()
                            .filter_map(|cid| {
                                let resolved = remap::resolve(&tables.container_remap, cid);
                                (resolved != cid).then(|| resolved.clone())
                            })
                            .collect();
                        next_affected_cids.extend(extra);
                    }
                    res
                };
                // `tables` lock is dropped BEFORE acquiring `inner` (or committing).
                match res {
                    Ok(outcome) => outcome,
                    // Keep the documented unknown-container policy: consume a
                    // prechecked unsupported step and rebase older history.
                    // Application errors, including other ArgErrs, are retried.
                    Err(e @ LoroError::ArgErr(_)) if rejected_step.is_some() => {
                        // Its changes stay in the doc: rebase the steps before
                        // it over them, like over remote changes
                        if let Some(mut changes) = rejected_step {
                            let mut remote = remote_diff.lock();
                            changes.compose_stack_changes(&mut remote);
                            *remote = changes;
                        }
                        self.lock_inner()
                            .borrow_mut()
                            .record_removed_span(span.span);
                        return Err(e);
                    }
                    Err(e) => {
                        span.affected_cids = next_affected_cids;
                        self.lock_inner()
                            .borrow_mut()
                            .stack_mut(kind)
                            .restore_popped(span, &remote_diff);
                        return Err(e);
                    }
                }
            };
            if let Some(ref diff) = outcome.before_diff {
                info_span!("transform remote diff").in_scope(|| {
                    self.lock_inner()
                        .borrow_mut()
                        .stack_mut(kind)
                        .transform_based_on_this_delta(diff);
                });
            }
            panic.run(|| drop(outcome.commit));
            self.finish_text_style_coverage_rechecks(doc, &outcome.touched_text_styles);
            // A commit made by on_pop is a separate edit. Capture the end
            // of this inverse before either hook can advance the counter.
            let new_counter = get_counter_end(doc, self.peer());
            let on_pop;
            let mut popped = None;
            {
                let inner = self.lock_inner();
                {
                    let mut inner = inner.borrow_mut();
                    // The undo/redo ops are already committed to `doc`: advance
                    // `next_counter` and sync `remap_bytes` before calling user
                    // callbacks (`on_pop`/`on_push`), so a callback panic cannot
                    // cause a later checkpoint to swallow these committed ops or
                    // leave stale `remap_bytes == 0` blocking cleanup.
                    inner.next_counter = new_counter;
                    let remap_bytes = inner.tables.lock().estimated_bytes();
                    inner.remap_bytes = remap_bytes;
                    inner.record_removed_span(span.span);
                    // The containers the step recreated start with what the
                    // stacks recorded for their originals.
                    if !outcome.new_copies.is_empty() {
                        inner
                            .stack_mut(kind)
                            .copy_recorded_changes(&outcome.new_copies, Some(&remote_diff));
                        inner
                            .stack_mut(kind.opposite())
                            .copy_recorded_changes(&outcome.new_copies, None);
                    }
                }
                let mut is_some = false;

                on_pop = inner.borrow().on_pop.clone();
                if on_pop.is_some() {
                    is_some = true;
                    for cursor in span.meta.cursors.iter_mut() {
                        // <cursor_transform> We need to transform cursor here.
                        // Note that right now <transform_delta> is already done,
                        // remote_diff is also transformed by it now (that's what we need).
                        transform_cursor(
                            cursor,
                            &remote_diff.lock(),
                            doc,
                            &self.tables.lock().container_remap,
                            IdSpan {
                                peer: self.peer(),
                                counter: span.span,
                            },
                        );
                    }
                    popped = Some((span.span, span.meta.clone()));
                }
                if is_some {
                    let take = inner.borrow_mut().last_popped_selection.take();
                    next_push_selection = take;
                    inner.borrow_mut().last_popped_selection = Some(span.meta.cursors);
                }
            }
            if end_counter != new_counter {
                let inner = self.lock_inner();
                let opposite = kind.opposite();
                // `on_push` sets the rest once the gate is released.
                let mut meta = UndoItemMeta::default();
                let mut loop_cursors = None;
                if matches!(kind, UndoOrRedo::Undo) && inner.borrow().stack(opposite).is_empty() {
                    // If it's the first undo, we use the cursors from the users
                } else if let Some(cursors) = next_push_selection.take() {
                    // Otherwise, we use the cursors from the undo/redo loop
                    meta.cursors = cursors.clone();
                    loop_cursors = Some(cursors);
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
                let step_inverse = match opposite_inverse {
                    Some(inv) => StepInverse::Recorded(inv),
                    None => span.inverse.into_opposite_checkout(),
                };
                inner.stack_mut(opposite).push_with_merge_cids(
                    CounterSpan::new(end_counter, new_counter),
                    meta,
                    next_affected_cids,
                    step_inverse,
                    false,
                    None,
                );
                let has_bounded_copies = outcome.created_element_copies
                    || outcome
                        .new_copies
                        .iter()
                        .any(|(_, c)| matches!(c, ContainerID::Normal { .. }));
                let remap_bytes = {
                    let mut tables = inner.tables.lock();
                    if has_bounded_copies {
                        if let Some(lamport) = doc
                            .oplog()
                            .lock()
                            .get_lamport_at(ID::new(self.peer(), new_counter - 1))
                        {
                            tables.note_copy_generation(new_counter, lamport);
                        }
                    }
                    tables.estimated_bytes()
                };
                inner.remap_bytes = remap_bytes;
                guard.disarm();
                inner.processing_undo = false;
                inner.processing_inverses = None;
                inner.trim_undo_stack();
                inner.next_counter = new_counter;
                executed = true;
                let pushed = (
                    end_counter,
                    new_counter,
                    inner.on_push.clone(),
                    loop_cursors,
                    inner.peer_changes,
                );
                inner.undone_step = Some(UndoneStep {
                    kind: kind.opposite(),
                    start: end_counter,
                    peer_changes: inner.peer_changes,
                });
                hooks = Some((on_pop.zip(popped), Some(pushed)));
            } else {
                let inner = self.lock_inner();
                let mut inner = inner.borrow_mut();
                let remap_bytes = inner.tables.lock().estimated_bytes();
                inner.remap_bytes = remap_bytes;
                guard.finish(&mut inner);
                hooks = Some((on_pop.zip(popped), None));
            }
        } else {
            let inner = self.lock_inner();
            let mut inner = inner.borrow_mut();
            guard.finish(&mut inner);
        }

        // The subscribers of the step first, so that `on_pop` can restore a selection.
        drop(reply);
        panic.run(|| drop(exclusive));
        for _ in 0..MAX_REPLY_COMMITS {
            if !self.doc.has_pending_reply(self.id()) {
                break;
            }
            // Otherwise it would become a part of the next edit, and of its undo. Not
            // `with_barrier`: that commits until nothing is pending, which never happens if a
            // subscriber answers every event with an edit.
            panic.run(|| self.doc.commit_pending_once());
        }
        if let Some((popped, pushed)) = hooks {
            // What the hooks commit is an edit, even if this undo runs in a subscriber of
            // another undo.
            let _no_reply = reply::reply_scope(None);
            // It is delivered after both of them.
            let running = doc.observer.run_hooks();
            if let Some((on_pop, (span, meta))) = popped {
                panic.run(|| on_pop(kind, span, meta));
            }
            if let Some((start, end, Some(on_push), loop_cursors, peer_changes)) = pushed {
                // The subscribers may have extended the step, or undone it.
                let opposite = kind.opposite();
                let span = self
                    .lock_inner()
                    .borrow()
                    .stack(opposite)
                    .span_from(start)
                    .unwrap_or(CounterSpan::new(start, end));
                panic.run(|| {
                    let on_push: OnPush = Box::new(move |kind, span, event| {
                        let mut meta = on_push(kind, span, event);
                        if let Some(cursors) = &loop_cursors {
                            meta.cursors = cursors.clone();
                        }
                        meta
                    });
                    let dirty = &doc.stats_dirty;
                    let item = (peer_changes, span);
                    push_meta(&self.inner, dirty, opposite, item, &on_push, None);
                });
            }
            panic.run(|| drop(running));
        }
        panic.resume();
        Ok(executed)
    }

    fn finish_text_style_coverage_rechecks(
        &self,
        doc: &LoroDoc,
        touched: &[(ContainerIdx, InternalString, Counter)],
    ) {
        if touched.is_empty() {
            return;
        }
        let has_container_remap = !self.tables.lock().container_remap.is_empty();
        let mut candidates = {
            let lock = self.lock_inner();
            let inner = lock.borrow();
            inner.collect_candidate_older_style_steps(touched, has_container_remap)
        };
        let peer = self.peer();
        if !candidates.is_empty() {
            let oplog = doc.oplog().lock();
            for step in &mut candidates {
                if let provenance::OlderStyleStep::Known { span, lamports, .. } = step {
                    let first = oplog.get_lamport_at(ID::new(peer, span.start()));
                    let last = oplog.get_lamport_at(ID::new(peer, span.end() - 1));
                    *lamports = first.zip(last);
                }
            }
        }
        let mut tables = self.tables.lock();
        let mut state = doc.state.lock();
        tables.provenance.recheck_text_style_coverage(
            &mut state,
            peer,
            touched,
            &candidates,
            has_container_remap,
        );
    }

    fn with_stack<R>(&self, kind: UndoOrRedo, f: impl FnOnce(&Stack) -> R) -> R {
        self.settle();
        f(self.lock_inner().borrow().stack(kind))
    }

    fn with_stack_mut<R>(&self, kind: UndoOrRedo, f: impl FnOnce(&mut Stack) -> R) -> R {
        self.settle();
        f(self.lock_inner().borrow_mut().stack_mut(kind))
    }

    /// Whether any step is on the undo stack. The steps may all be dead
    /// (remote changes left them with nothing to undo): nothing is removed
    /// from the stack before [`Self::undo`] is called, which then skips them
    /// and returns `false` (`dead_steps`).
    pub fn can_undo(&self) -> bool {
        !self.with_stack(UndoOrRedo::Undo, Stack::is_empty)
    }

    /// Whether any step is on the redo stack. Like [`Self::can_undo`].
    pub fn can_redo(&self) -> bool {
        !self.with_stack(UndoOrRedo::Redo, Stack::is_empty)
    }

    /// The number of steps on the undo stack, dead ones included.
    pub fn undo_count(&self) -> usize {
        self.with_stack(UndoOrRedo::Undo, Stack::len)
    }

    /// The number of steps on the redo stack, dead ones included.
    pub fn redo_count(&self) -> usize {
        self.with_stack(UndoOrRedo::Redo, Stack::len)
    }

    /// Get the metadata of the top undo stack item, if any.
    pub fn top_undo_meta(&self) -> Option<UndoItemMeta> {
        self.with_stack(UndoOrRedo::Undo, Stack::peek_top_meta)
    }

    /// Get the metadata of the top redo stack item, if any.
    pub fn top_redo_meta(&self) -> Option<UndoItemMeta> {
        self.with_stack(UndoOrRedo::Redo, Stack::peek_top_meta)
    }

    /// Get the counter span of the top undo stack item, if any.
    ///
    /// A span that equals the one passed to `on_push` identifies the pushed item, also when
    /// the push evicted the oldest item at the stack size limit. A push merged into the
    /// previous item extends that item's span instead.
    pub fn top_undo_span(&self) -> Option<CounterSpan> {
        self.with_stack(UndoOrRedo::Undo, Stack::peek_top_span)
    }

    /// Get the counter span of the top redo stack item, if any.
    pub fn top_redo_span(&self) -> Option<CounterSpan> {
        self.with_stack(UndoOrRedo::Redo, Stack::peek_top_span)
    }

    /// Get the value associated with the top undo stack item, if any.
    pub fn top_undo_value(&self) -> Option<LoroValue> {
        self.with_stack(UndoOrRedo::Undo, Stack::peek_top_value)
    }

    /// Get the value associated with the top redo stack item, if any.
    pub fn top_redo_value(&self) -> Option<LoroValue> {
        self.with_stack(UndoOrRedo::Redo, Stack::peek_top_value)
    }

    pub fn set_on_push(&self, on_push: Option<OnPush>) {
        // The old one is dropped after the borrow: its destructor is user code.
        let old = std::mem::replace(
            &mut self.lock_inner().borrow_mut().on_push,
            on_push.map(Arc::new),
        );
        drop(old);
    }

    pub fn set_on_pop(&self, on_pop: Option<OnPop>) {
        // See `set_on_push`.
        let old = std::mem::replace(
            &mut self.lock_inner().borrow_mut().on_pop,
            on_pop.map(Arc::new),
        );
        drop(old);
    }

    pub fn clear(&self) {
        self.settle();
        self.lock_inner().borrow_mut().clear_all_stacks();
    }

    /// Clear only the redo stack, preserving the undo stack.
    pub fn clear_redo(&self) {
        self.settle();
        self.lock_inner()
            .borrow_mut()
            .clear_stack(UndoOrRedo::Redo, true);
    }

    /// Clear only the undo stack, preserving the redo stack.
    pub fn clear_undo(&self) {
        self.settle();
        self.lock_inner()
            .borrow_mut()
            .clear_stack(UndoOrRedo::Undo, true);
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
        self.settle();
        self.lock_inner().borrow_mut().paused = true;
    }

    /// Resume the UndoManager after a [`Self::pause`].
    pub fn resume(&self) {
        self.settle();
        self.lock_inner().borrow_mut().paused = false;
        // Reading what was missed checks the document out and back
        // (`LoroDoc::diff_events`), so other threads' writers are kept out
        // as they are during an undo. Without this, two managers resumed on
        // two threads could leave the document detached: the second read
        // started between the first one's release of the transaction lock
        // and its re-attaching, and took the document for a detached one.
        let Ok(_exclusive) = self.doc.lock_exclusive(false) else {
            // In a pre-commit callback. The next undo/redo reads it.
            return;
        };
        // What moved the state while paused and reached the stacks through no
        // event. If it cannot be read now, the next undo/redo tries again.
        let _ = self.catch_up();
    }

    /// Returns whether the UndoManager is currently paused.
    pub fn is_paused(&self) -> bool {
        self.lock_inner().borrow().paused
    }

    pub fn set_top_undo_meta(&self, meta: UndoItemMeta) {
        self.with_stack_mut(UndoOrRedo::Undo, |s| s.set_top_meta(meta));
    }

    pub fn set_top_redo_meta(&self, meta: UndoItemMeta) {
        self.with_stack_mut(UndoOrRedo::Redo, |s| s.set_top_meta(meta));
    }
}

#[cfg(test)]
mod merge_timer_tests {
    use super::*;
    use loro_common::ContainerType;

    fn manager() -> RefCell<UndoManagerInner> {
        let mut inner = UndoManagerInner::new(0, Default::default());
        inner.merge_interval_in_ms = 500;
        RefCell::new(inner)
    }

    fn record(inner: &RefCell<UndoManagerInner>, counter: Counter, now: Timestamp) {
        UndoManagerInner::record_checkpoint_at(inner, counter, None, Some(now));
    }

    fn assert_top(inner: &RefCell<UndoManagerInner>, len: usize, span: CounterSpan) {
        let inner = inner.borrow();
        assert_eq!(inner.undo_stack.len(), len);
        assert_eq!(inner.undo_stack.peek_top_span(), Some(span));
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
            remote_diff.upsert(cid, Diff::Text(diff));
        }
        record(&inner, 2, 100_300);
        assert_eq!(inner.borrow().undo_stack.len(), 2);
        assert_eq!(inner.borrow().last_undo_time, 100_300);
        record(&inner, 3, 100_600);
        assert_top(&inner, 2, CounterSpan::new(1, 3));
    }

    #[test]
    fn noncontiguous_span_starts_a_new_merge_window() {
        let inner = manager();
        record(&inner, 1, 100_000);
        inner.borrow_mut().next_counter = 2;
        record(&inner, 3, 100_300);
        assert_eq!(inner.borrow().last_undo_time, 100_300);
        record(&inner, 4, 100_600);
        assert_top(&inner, 2, CounterSpan::new(2, 4));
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
        assert_top(&inner, 3, CounterSpan::new(2, 4));
    }
}

#[cfg(test)]
mod budget_work_tests {
    use super::*;

    fn push_default_items(stack: &mut Stack, count: i32, empty_row_every: Option<i32>) {
        for i in 0..count {
            stack.push_with_merge_cids(
                CounterSpan::new(i, i + 1),
                UndoItemMeta::default(),
                Default::default(),
                StepInverse::Checkout(StepTextStyles::None),
                false,
                None,
            );
            if empty_row_every.is_some_and(|n| i % n == 0) {
                stack.stack.push_back(Default::default());
            }
        }
    }

    fn assert_cached_bytes_exact(undo: &UndoManager, check_redo: bool, max_bytes: Option<usize>) {
        let lock = undo.inner.lock();
        let inner = lock.borrow();
        assert_eq!(
            inner.undo_stack.cached_bytes,
            Some(inner.undo_stack.recompute_estimated_bytes())
        );
        if check_redo {
            assert_eq!(
                inner.redo_stack.cached_bytes,
                Some(inner.redo_stack.recompute_estimated_bytes())
            );
        }
        if let Some(limit) = max_bytes {
            assert!(inner.undo_stack.estimated_bytes() <= limit);
        }
    }

    fn relevant_cid_index_stats(undo: &UndoManager) -> (usize, bool) {
        let lock = undo.inner.lock();
        let inner = lock.borrow();
        (
            inner.undo_stack.relevant_cids.estimated_bytes(),
            inner.undo_stack.relevant_cids.is_zero_capacity(),
        )
    }

    #[test]
    fn finite_byte_trim_walks_history_once_and_accounts_removed_rows() {
        let mut manager = UndoManagerInner::new(0, Default::default());
        push_default_items(&mut manager.undo_stack, 1000, Some(7));
        UNDO_SIZE_WALKS.with(|n| n.set(0));
        manager.set_max_undo_bytes_from_doc(0);
        UNDO_SIZE_WALKS.with(|n| assert_eq!(n.get(), 1));
        assert!(manager.undo_stack.is_empty());

        let mut stack = Stack::new();
        for i in 0..20 {
            stack.push_with_merge_cids(
                CounterSpan::new(i, i + 1),
                UndoItemMeta {
                    value: LoroValue::from("payload".repeat(i as usize + 1)),
                    cursors: vec![],
                },
                Default::default(),
                StepInverse::Checkout(StepTextStyles::None),
                false,
                None,
            );
            if i % 3 == 0 {
                let mut diff = crate::event::TextDiff::default();
                diff.insert_value(0, "remote".into(), Default::default());
                let cid = ContainerID::new_root("text", loro_common::ContainerType::Text);
                let batch = &stack.stack.back().unwrap().1;
                batch.lock().upsert(cid, Diff::Text(diff));
                stack.stack.push_back(Default::default());
            }
        }
        while !stack.is_empty() {
            let before = stack.estimated_bytes();
            let (freed, _) = stack.pop_front_inner(true);
            assert_eq!(before - freed, stack.estimated_bytes());
        }
    }

    #[test]
    fn merging_known_edits_does_not_narrow_an_unknown_checkpoint() {
        let mut stack = Stack::new();
        stack.push_with_merge_cids(
            CounterSpan::new(0, 1),
            Default::default(),
            Default::default(),
            StepInverse::Checkout(StepTextStyles::Unknown),
            false,
            None,
        );
        let cid = ContainerID::new_root("text", loro_common::ContainerType::Text);
        stack.push_with_merge_cids(
            CounterSpan::new(1, 2),
            Default::default(),
            [cid].into_iter().collect(),
            StepInverse::Checkout(StepTextStyles::None),
            true,
            None,
        );
        assert_eq!(stack.len(), 1);
        assert!(stack.has_unknown_affected_cids());
    }

    #[test]
    fn unlimited_undo_trimming_does_not_walk_history() {
        let mut manager = UndoManagerInner::new(0, Default::default());
        push_default_items(&mut manager.undo_stack, 1000, None);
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
        assert_cached_bytes_exact(&undo, true, None);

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
        assert_cached_bytes_exact(&undo, false, Some(4096));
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
        let (peak_index_bytes, _) = relevant_cid_index_stats(&undo);
        assert!(peak_index_bytes > 0 && peak_undo_bytes > peak_index_bytes);

        // Trim tightly via byte budget: public memory_stats().undo_bytes must drop below budget
        // and the relevant-cid index must shrink rather than stay at peak capacity.
        let tight_budget = peak_index_bytes / 2;
        undo.set_max_undo_bytes(tight_budget);
        let after_trim = doc.memory_stats().undo_bytes;
        assert!(
            after_trim <= tight_budget && after_trim < peak_undo_bytes,
            "trimmed undo_bytes {after_trim} exceeded budget {tight_budget} (peak {peak_undo_bytes})"
        );
        assert!(relevant_cid_index_stats(&undo).0 < peak_index_bytes);

        // Clearing must release the index allocation completely.
        undo.clear();
        assert!(doc.memory_stats().undo_bytes <= after_trim);
        assert_eq!(relevant_cid_index_stats(&undo), (0, true));
    }
}

/// Whether undo also checks the document out for steps that have a recorded
/// inverse, and asserts both agree: always in this crate's tests, and in debug
/// builds with `LORO_VERIFY_UNDO_LOG` set.
#[cfg(any(test, debug_assertions))]
#[inline(always)]
pub(crate) fn verify_recorded_inverses() -> bool {
    #[cfg(test)]
    return !SKIP_VERIFY.with(|s| s.get());
    #[cfg(not(test))]
    {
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
#[cfg(any(test, debug_assertions))]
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
    use crate::tests::{exchange, peer};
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

    fn doc_from_snapshot(snapshot: &[u8], peer_id: PeerID) -> (LoroDoc, UndoManager) {
        let doc = LoroDoc::new_auto_commit();
        doc.import(snapshot).unwrap();
        doc.set_peer_id(peer_id).unwrap();
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        (doc, undo)
    }

    fn sync_remote_edit(doc: &LoroDoc, remote: &LoroDoc, edit: impl FnOnce(&LoroDoc)) {
        exchange(doc, remote);
        edit(remote);
        remote.commit_then_renew();
        exchange(doc, remote);
    }

    fn reset_inverse_counters() {
        RECORDED_INVERSES_USED.with(|n| n.set(0));
        crate::diff_calc::DIFF_CALCS.with(|n| n.set(0));
    }

    fn with_verify_mode<R>(
        verify: bool,
        expected_used: usize,
        case: &str,
        f: impl FnOnce() -> R,
    ) -> R {
        SKIP_VERIFY.with(|s| s.set(!verify));
        reset_inverse_counters();
        let res = f();
        SKIP_VERIFY.with(|s| s.set(false));
        assert_eq!(
            RECORDED_INVERSES_USED.with(|n| n.get()),
            expected_used,
            "{case}"
        );
        if !verify {
            assert_eq!(crate::diff_calc::DIFF_CALCS.with(|n| n.get()), 0, "{case}");
        }
        res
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
            let doc = peer(1);
            let remote = peer(2);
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
                sync_remote_edit(&doc, &remote, |r| {
                    r.get_tree("tree").create(TreeParentId::Root).unwrap();
                });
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

            let undone = with_verify_mode(verify, 2 * steps, &format!("verify {verify}"), || {
                for _ in 0..steps {
                    assert!(undo.undo().unwrap());
                }
                let undone = doc.get_deep_value();
                for _ in 0..steps {
                    assert!(undo.redo().unwrap());
                }
                undone
            });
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

        let src = peer(1);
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
                let (doc, undo) = doc_from_snapshot(&snapshot, 9);
                let original = doc.get_deep_value();
                with_verify_mode(verify, 4, &format!("{name}, verify {verify}"), || {
                    step(&doc, &undo, &nodes);
                    let edited = doc.get_deep_value();
                    reset_inverse_counters();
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
                });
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
            let doc = peer(1);
            let remote = peer(2);
            let list = doc.get_movable_list("list");
            for i in 0..20 {
                list.push(LoroValue::I64(i)).unwrap();
            }
            doc.commit_then_renew();
            let sync = || {
                sync_remote_edit(&doc, &remote, |remote| {
                    let r = remote.get_movable_list("list");
                    r.insert(0, -1).unwrap();
                    r.mov(r.len() - 1, 1).unwrap();
                });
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

            with_verify_mode(verify, 2 * steps, &format!("verify {verify}"), || {
                for _ in 0..steps {
                    assert!(undo.undo().unwrap());
                }
                for _ in 0..steps {
                    assert!(undo.redo().unwrap());
                }
            });
            assert_eq!(doc.get_deep_value(), edited);
            exchange(&doc, &remote);
            assert_eq!(remote.get_deep_value(), doc.get_deep_value());
        }
    }

    /// Undo and redo of text, list, map and counter edits on a document opened
    /// from a snapshot compute no diff, so they build no history cache, parsed
    /// history or diff tracker (the first undo used to, and they stayed).
    #[test]
    fn undo_with_recorded_inverses_builds_no_history_state() {
        let src = peer(1);
        let text = src.get_text("t");
        for i in 0..200 {
            text.insert(text.len_unicode(), &format!("{i:09} "), PosType::Unicode)
                .unwrap();
            src.get_map("m").insert(&format!("k{i}"), i).unwrap();
            src.get_list("l").push(i).unwrap();
            src.commit_then_renew();
        }
        let snapshot = src.export(ExportMode::Snapshot).unwrap();
        let (doc, undo) = doc_from_snapshot(&snapshot, 9);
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

        let after = with_verify_mode(false, 2 * steps, "no history state", || {
            for _ in 0..steps {
                assert!(undo.undo().unwrap());
            }
            assert_eq!(doc.get_deep_value(), original);
            for _ in 0..steps {
                assert!(undo.redo().unwrap());
            }
            assert_eq!(doc.get_deep_value(), edited);
            doc.memory_stats()
        });

        assert_eq!(after.history_cache_bytes, before.history_cache_bytes);
        assert_eq!(after.diff_calc_bytes, before.diff_calc_bytes);
    }

    fn sync_to(a: &LoroDoc, b: &LoroDoc) {
        b.import(&a.export(ExportMode::updates(&b.oplog_vv())).unwrap())
            .unwrap();
    }

    fn assert_provenance_plateaus(
        undo: &UndoManager,
        rounds: usize,
        warmup: usize,
        max_bytes: usize,
        measure: impl Fn(&provenance::ProvenancePair) -> usize,
        mut step: impl FnMut(usize),
    ) {
        let mut baseline = None;
        for i in 1..=rounds {
            step(i);
            let bytes = measure(&undo.tables.lock().provenance);
            if i >= warmup {
                match baseline {
                    None => baseline = Some(bytes),
                    Some(b) => {
                        assert_eq!(bytes, b, "provenance grew at round {i}: {b} -> {bytes}")
                    }
                }
            }
        }
        let final_bytes = baseline.expect("rounds >= warmup");
        assert!(
            final_bytes > 0 && final_bytes <= max_bytes,
            "expected bounded non-zero provenance in (0..={max_bytes}], got {final_bytes} B"
        );
    }

    #[test]
    fn evicted_steps_release_remaps_and_budget_counts_the_live_ones() {
        for limit in [1, 4] {
            let doc = LoroDoc::new_auto_commit();
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(limit);
            let map = doc.get_map("m");
            for i in 0..30 {
                let child = map
                    .insert_container("c", crate::MapHandler::new_detached())
                    .unwrap();
                child.insert("x", i).unwrap();
                doc.commit_then_renew();
                map.delete("c").unwrap();
                doc.commit_then_renew();
                assert!(undo.undo().unwrap());
                let tables = undo.tables.lock();
                assert!(tables.container_remap.len() <= if limit == 1 { 1 } else { 8 });
                assert!(tables.element_remap.estimated_bytes() < 2048);
            }
            let bytes = undo.used_bytes();
            {
                let lock = undo.lock_inner();
                let inner = lock.borrow();
                assert!(
                    bytes > inner.undo_stack.estimated_bytes() + inner.redo_stack.estimated_bytes()
                );
            }
            assert!(undo.redo().unwrap());
            assert!(undo.undo().unwrap());
            undo.set_max_undo_bytes(0);
            assert_eq!((undo.undo_count(), undo.redo_count()), (0, 0));
            let tables = undo.tables.lock();
            assert_eq!(tables.container_remap.capacity(), 0);
            assert_eq!(tables.element_remap.estimated_bytes(), 0);
            assert!(undo.lock_inner().borrow().last_popped_selection.is_none());
        }
    }

    #[test]
    fn multi_generation_copy_cutoffs_expire_as_stacks_advance() {
        use crate::handler::HandlerTrait;
        let doc = LoroDoc::new_auto_commit();
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(4);
        let map = doc.get_map("m");

        // Generation 1 copy.
        let c1 = map
            .insert_container("c1", crate::MapHandler::new_detached())
            .unwrap();
        c1.insert("v", 1).unwrap();
        doc.commit_then_renew();
        map.delete("c1").unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        let c1_id = c1.id();

        // Generation 2 copy while generation 1 is still live on the stacks.
        let c2 = map
            .insert_container("c2", crate::MapHandler::new_detached())
            .unwrap();
        c2.insert("v", 2).unwrap();
        doc.commit_then_renew();
        map.delete("c2").unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        let c2_id = c2.id();
        // Reset redo so only undo_stack keeps generation-1 and generation-2 spans.
        undo.clear_redo();
        {
            let tables = undo.tables.lock();
            assert!(tables.container_remap.contains_key(&c1_id));
            assert!(tables.container_remap.contains_key(&c2_id));
            assert_eq!(tables.copy_cutoffs.len(), 2);
        }

        // Evict generation 1 while keeping generation 2 on undo_stack.
        for i in 0..3 {
            map.insert("pad1", i).unwrap();
            doc.commit_then_renew();
        }
        {
            let tables = undo.tables.lock();
            assert!(
                !tables.container_remap.contains_key(&c1_id),
                "generation 1 copy should have expired"
            );
            assert!(
                tables.container_remap.contains_key(&c2_id),
                "generation 2 copy should still be retained"
            );
            assert_eq!(
                tables.copy_cutoffs.len(),
                1,
                "remaining generation 2 must keep its cutoff"
            );
        }

        // Evict generation 2 while keeping undo_stack non-empty.
        for i in 0..4 {
            map.insert("pad2", i).unwrap();
            doc.commit_then_renew();
        }
        assert!(undo.undo_count() > 0);
        let tables = undo.tables.lock();
        assert!(
            tables.container_remap.is_empty(),
            "generation 2 copy leaked after stacks passed its cutoff"
        );
        assert!(tables.copy_cutoff().is_none());
    }

    #[test]
    fn undo_clear_and_peer_change_clear_remaps_and_shrink_stack_capacity() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);

        let map = doc.get_map("m");
        let child = map
            .insert_container("child", crate::MapHandler::new_detached())
            .unwrap();
        child.insert("k", 1).unwrap();
        doc.commit_then_renew();
        map.delete("child").unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        assert!(
            !undo.tables.lock().container_remap.is_empty(),
            "undoing deleted container should populate container_remap"
        );

        undo.clear();
        assert!(undo.tables.lock().container_remap.is_empty());
        assert!(undo.tables.lock().element_remap.is_empty());

        // Also test peer_id change clearing remaps.
        let child2 = map
            .insert_container("child2", crate::MapHandler::new_detached())
            .unwrap();
        child2.insert("k", 2).unwrap();
        doc.commit_then_renew();
        map.delete("child2").unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        assert!(!undo.tables.lock().container_remap.is_empty());

        doc.set_peer_id(2).unwrap();
        assert!(undo.tables.lock().container_remap.is_empty());
        assert!(undo.tables.lock().element_remap.is_empty());
    }

    #[test]
    fn remote_imports_enforce_max_undo_bytes() {
        let doc_a = LoroDoc::new_auto_commit();
        doc_a.set_peer_id(1).unwrap();
        let doc_b = LoroDoc::new_auto_commit();
        doc_b.set_peer_id(2).unwrap();

        let undo = UndoManager::new(&doc_a);
        undo.set_merge_interval(0);
        undo.set_max_undo_bytes(2048);

        let text_a = doc_a.get_text("t");
        text_a.insert(0, "local", PosType::Unicode).unwrap();
        doc_a.commit_then_renew();
        assert_eq!(undo.undo_count(), 1);

        // Import many large remote edits into the same text without any local commit.
        let text_b = doc_b.get_text("t");
        let payload = "x".repeat(512);
        for i in 0..20 {
            let from = doc_b.oplog_vv();
            text_b.insert(i * 512, &payload, PosType::Unicode).unwrap();
            doc_b.commit_then_renew();
            let upd = doc_b.export(ExportMode::updates(&from)).unwrap();
            doc_a.import(&upd).unwrap();
        }
        assert!(
            undo.used_bytes() <= 2048,
            "remote imports bypassed max_undo_bytes: used={}",
            undo.used_bytes()
        );
    }

    #[test]
    fn collaborative_map_provenance_stays_bounded_and_preserves_cross_key_writers() {
        for remote_updates in [false, true] {
            for budget in [None, Some(4096usize)] {
                let src = LoroDoc::new_auto_commit();
                src.set_peer_id(2).unwrap();
                src.get_map("m").insert("x", 0).unwrap();
                src.commit_then_renew();

                let doc = LoroDoc::new_auto_commit();
                doc.set_peer_id(1).unwrap();
                sync_to(&src, &doc);

                let map = doc.get_map("m");
                let undo = UndoManager::new(&doc);
                undo.set_merge_interval(0);
                undo.set_max_undo_steps(1);
                if let Some(limit) = budget {
                    undo.set_max_undo_bytes(limit);
                }

                let rounds = 48usize;
                assert_provenance_plateaus(
                    &undo,
                    rounds,
                    8,
                    512,
                    |p| p.values.estimated_bytes(),
                    |i| {
                        let expected = if remote_updates {
                            sync_to(&doc, &src);
                            src.get_map("m").insert("x", -(i as i64)).unwrap();
                            src.commit_then_renew();
                            sync_to(&src, &doc);
                            -(i as i64)
                        } else {
                            0
                        };
                        map.insert("x", i as i64).unwrap();
                        doc.commit_then_renew();
                        assert!(undo.undo().unwrap(), "undo failed at round {i}");
                        assert_eq!(map.get("x").unwrap(), LoroValue::I64(expected));
                        assert!(undo.can_redo(), "lost redo at round {i}");
                    },
                );
                if let Some(limit) = budget {
                    assert!(undo.used_bytes() <= limit);
                } else {
                    assert!(undo.used_bytes() < 4096);
                }
                let expected_undone = if remote_updates { -(rounds as i64) } else { 0 };
                assert!(undo.redo().unwrap());
                assert_eq!(map.get("x").unwrap(), LoroValue::I64(rounds as i64));
                assert!(undo.undo().unwrap());
                assert_eq!(map.get("x").unwrap(), LoroValue::I64(expected_undone));
            }

            // Cross-key preservation: untouched remote-restored key "y" keeps
            // peer 2's provenance while "x" churns with S_old live on undo_stack.
            let src = LoroDoc::new_auto_commit();
            src.set_peer_id(2).unwrap();
            src.get_map("m").insert("x", 0).unwrap();
            src.get_map("m").insert("y", 10).unwrap();
            src.commit_then_renew();

            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            sync_to(&src, &doc);

            let map = doc.get_map("m");
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(10);

            map.insert("y", 11).unwrap();
            doc.commit_then_renew();

            sync_to(&doc, &src);
            src.get_map("m").insert("y", 20).unwrap();
            src.commit_then_renew();
            sync_to(&src, &doc);
            assert_eq!(map.get("y").unwrap(), LoroValue::I64(20));

            map.insert("y", 21).unwrap();
            doc.commit_then_renew();
            assert!(undo.undo().unwrap());
            assert_eq!(map.get("y").unwrap(), LoroValue::I64(20));

            for i in 1..=48i64 {
                let expected = if remote_updates {
                    sync_to(&doc, &src);
                    src.get_map("m").insert("x", -i).unwrap();
                    src.commit_then_renew();
                    sync_to(&src, &doc);
                    -i
                } else {
                    0
                };
                map.insert("x", i).unwrap();
                doc.commit_then_renew();
                assert!(undo.undo().unwrap());
                assert_eq!(map.get("x").unwrap(), LoroValue::I64(expected));
            }
            assert!(undo.tables.lock().provenance.values.estimated_bytes() <= 1024);

            for _ in 0..16 {
                assert!(undo.redo().unwrap());
                assert!(undo.undo().unwrap());
            }
            assert!(undo.tables.lock().provenance.values.estimated_bytes() <= 1024);

            let _ = undo.undo().unwrap();
            assert_eq!(
                map.get("y").unwrap(),
                LoroValue::I64(20),
                "cross-key remote provenance lost (remote_updates={remote_updates})"
            );
        }
    }

    #[test]
    fn collaborative_position_provenance_stays_bounded_for_movable_list_and_tree() {
        use crate::handler::HandlerTrait;
        // MovableList: remote inserts [10, 20, 30]; local repeatedly moves and sets + undoes.
        {
            let src = LoroDoc::new_auto_commit();
            src.set_peer_id(2).unwrap();
            let src_list = src.get_movable_list("ml");
            src_list.insert(0, 10).unwrap();
            src_list.insert(1, 20).unwrap();
            src_list.insert(2, 30).unwrap();
            src.commit_then_renew();

            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            sync_to(&src, &doc);

            let list = doc.get_movable_list("ml");
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(1);
            undo.set_max_undo_bytes(4096);

            assert_provenance_plateaus(
                &undo,
                40,
                8,
                512,
                |p| p.positions.estimated_bytes(),
                |i| {
                    list.mov(0, 2).unwrap();
                    doc.commit_then_renew();
                    assert!(undo.undo().unwrap());
                    assert_eq!(
                        list.get_value(),
                        LoroValue::List(vec![10.into(), 20.into(), 30.into()].into())
                    );
                    assert!(undo.can_redo(), "movable list move lost redo at round {i}");
                },
            );

            assert_provenance_plateaus(
                &undo,
                40,
                8,
                512,
                |p| p.values.estimated_bytes(),
                |i| {
                    list.set(0, i as i64).unwrap();
                    doc.commit_then_renew();
                    assert!(undo.undo().unwrap());
                    assert_eq!(list.get(0).unwrap(), LoroValue::I64(10));
                    assert!(undo.can_redo(), "movable list set lost redo at round {i}");
                },
            );
        }

        // Tree: remote creates nodes a and b; local repeatedly moves a under b + undoes.
        {
            let src = LoroDoc::new_auto_commit();
            src.set_peer_id(2).unwrap();
            let src_tree = src.get_tree("tr");
            let a = src_tree.create(crate::TreeParentId::Root).unwrap();
            let b = src_tree.create(crate::TreeParentId::Root).unwrap();
            src.commit_then_renew();

            let doc = LoroDoc::new_auto_commit();
            doc.set_peer_id(1).unwrap();
            sync_to(&src, &doc);

            let tree = doc.get_tree("tr");
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(1);
            undo.set_max_undo_bytes(4096);

            assert_provenance_plateaus(
                &undo,
                40,
                8,
                512,
                |p| p.positions.estimated_bytes(),
                |i| {
                    tree.mov(a, crate::TreeParentId::Node(b)).unwrap();
                    doc.commit_then_renew();
                    assert!(undo.undo().unwrap());
                    assert_eq!(tree.get_node_parent(&a).unwrap(), crate::TreeParentId::Root);
                    assert!(undo.can_redo(), "tree move lost redo at round {i}");
                },
            );
        }
    }

    #[test]
    fn collaborative_text_style_pruning_stays_bounded_across_persistent_steps() {
        fn span_bold(doc: &LoroDoc, idx: usize) -> Option<bool> {
            let spans = doc.get_text("t").get_richtext_value();
            let list = spans.as_list()?;
            let attrs = list.get(idx)?.as_map()?.get("attributes")?.as_map()?;
            attrs.get("bold").and_then(|v| v.as_bool().copied())
        }
        #[derive(Clone, Copy)]
        enum Case {
            SingleChar,
            UnrelatedMap,
            SameTextInsert,
            SameTextOtherStyle,
            DisjointSameStyle,
        }

        for case in [
            Case::SingleChar,
            Case::UnrelatedMap,
            Case::SameTextInsert,
            Case::SameTextOtherStyle,
            Case::DisjointSameStyle,
        ] {
            for budget in [None, Some(8192usize)] {
                let src = LoroDoc::new_auto_commit();
                src.set_peer_id(2).unwrap();
                let initial = if matches!(case, Case::DisjointSameStyle) {
                    "a---------z"
                } else {
                    "a"
                };
                src.get_text("t").insert_unicode(0, initial).unwrap();
                src.get_text("t")
                    .mark(0, 1, "bold", true.into(), PosType::Unicode)
                    .unwrap();
                src.commit_then_renew();

                let doc = LoroDoc::new_auto_commit();
                doc.set_peer_id(1).unwrap();
                sync_to(&src, &doc);

                let undo = UndoManager::new(&doc);
                undo.set_merge_interval(0);
                undo.set_max_undo_steps(if matches!(case, Case::SingleChar) {
                    1
                } else {
                    2
                });
                if let Some(limit) = budget {
                    undo.set_max_undo_bytes(limit);
                }

                match case {
                    Case::SingleChar => {}
                    Case::UnrelatedMap => {
                        doc.get_map("unrelated").insert("keep", 1).unwrap();
                        doc.commit_then_renew();
                    }
                    Case::SameTextInsert => {
                        doc.get_text("t").insert_unicode(1, "b").unwrap();
                        doc.commit_then_renew();
                    }
                    Case::SameTextOtherStyle => {
                        doc.get_text("t")
                            .mark(0, 1, "italic", true.into(), PosType::Unicode)
                            .unwrap();
                        doc.commit_then_renew();
                    }
                    Case::DisjointSameStyle => {
                        doc.get_text("t")
                            .mark(10, 11, "bold", true.into(), PosType::Unicode)
                            .unwrap();
                        doc.commit_then_renew();
                    }
                }

                let expected_counts = if matches!(case, Case::SingleChar) {
                    (0, 1)
                } else {
                    (1, 1)
                };
                assert_provenance_plateaus(
                    &undo,
                    40,
                    8,
                    512,
                    |p| p.values.estimated_bytes() + p.text_styles.estimated_bytes(),
                    |i| {
                        doc.get_text("t")
                            .mark(0, 1, "bold", false.into(), PosType::Unicode)
                            .unwrap();
                        doc.commit_then_renew();
                        assert!(undo.undo().unwrap(), "undo failed at round {i}");
                        assert_eq!((undo.undo_count(), undo.redo_count()), expected_counts);
                    },
                );
                if let Some(limit) = budget {
                    assert!(undo.used_bytes() <= limit);
                } else {
                    assert!(undo.used_bytes() < 4096);
                }

                match case {
                    Case::SingleChar => {
                        assert_eq!(span_bold(&doc, 0), Some(true));
                        assert!(undo.redo().unwrap());
                        assert_eq!(span_bold(&doc, 0), Some(false));
                        assert!(undo.undo().unwrap());
                        assert_eq!(span_bold(&doc, 0), Some(true));
                    }
                    Case::UnrelatedMap => {
                        assert!(undo.undo().unwrap());
                        assert!(doc.get_map("unrelated").get("keep").is_none());
                        assert!(undo.redo().unwrap());
                        assert_eq!(
                            doc.get_map("unrelated").get("keep").unwrap(),
                            LoroValue::I64(1)
                        );
                    }
                    Case::SameTextInsert => {
                        assert!(undo.undo().unwrap());
                        assert_eq!(doc.get_text("t").to_string(), "a");
                        assert!(undo.redo().unwrap());
                        assert_eq!(doc.get_text("t").to_string(), "ab");
                    }
                    Case::SameTextOtherStyle => {
                        assert!(undo.undo().unwrap());
                        let spans = doc.get_text("t").get_richtext_value();
                        let attrs = spans.as_list().unwrap()[0]
                            .as_map()
                            .unwrap()
                            .get("attributes")
                            .unwrap()
                            .as_map()
                            .unwrap();
                        assert!(attrs.get("italic").is_none());
                        assert_eq!(attrs.get("bold"), Some(&LoroValue::Bool(true)));
                        assert!(undo.redo().unwrap());
                    }
                    Case::DisjointSameStyle => {
                        assert_eq!(span_bold(&doc, 0), Some(true));
                        assert_eq!(span_bold(&doc, 2), Some(true));
                        assert!(undo.undo().unwrap());
                        assert_eq!(span_bold(&doc, 0), Some(true));
                        assert_eq!(span_bold(&doc, 2), None);
                    }
                }
            }
        }
    }

    #[test]
    fn collaborative_text_style_partial_coverage_preserves_uncovered_provenance() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(2).unwrap();
        src.get_text("t").insert_unicode(0, "ab").unwrap();
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        sync_to(&src, &doc);

        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(10);

        // Step S_old on undo_stack: local marks "ab" bold=false.
        doc.get_text("t")
            .mark(0, 2, "bold", false.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();

        // Remote overwrites "ab" bold=true (higher lamport than S_old).
        sync_to(&doc, &src);
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);

        // Local marks "ab" bold=false and undoes -> v1 restores remote bold=true on "ab".
        doc.get_text("t")
            .mark(0, 2, "bold", false.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());

        // Partially overwrite ONLY "a" (0..1) and undo 10 times; "b" (1..2)
        // still has v1 as its winning op.
        for _ in 0..10 {
            doc.get_text("t")
                .mark(0, 1, "bold", false.into(), PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
            assert!(undo.undo().unwrap());
        }

        // Undoing S_old must leave BOTH "a" and "b" with bold=true.
        let _ = undo.undo().unwrap();
        let spans = doc.get_text("t").get_richtext_value();
        for item in spans.as_list().unwrap().iter() {
            let attrs = item
                .as_map()
                .unwrap()
                .get("attributes")
                .unwrap()
                .as_map()
                .unwrap();
            assert_eq!(
                attrs.get("bold"),
                Some(&LoroValue::Bool(true)),
                "partial coverage dropped remote provenance on uncovered range: {spans:?}"
            );
        }
    }

    #[test]
    fn collaborative_text_style_concurrent_boundary_insert_keeps_remote_writer_for_older_style_step(
    ) {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(2).unwrap();
        src.get_text("t").insert_unicode(0, "ac").unwrap();
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        sync_to(&src, &doc);

        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(10);

        // Older step S0 styles "ac" with bold=false and stays on undo_stack.
        doc.get_text("t")
            .mark(0, 2, "bold", false.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();

        // Peer 2 syncs and overwrites "ac" bold=true (higher lamport than S0).
        sync_to(&doc, &src);
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);

        // Peer 1 marks "a" (0..1) bold=false and undoes -> v1 restores remote bold=true on "a".
        doc.get_text("t")
            .mark(0, 1, "bold", false.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        sync_to(&doc, &src);

        // Concurrently: peer 1 overwrites "a" again and undoes (v2 fully covers "a",
        // then an unrelated commit clears v2's redo step), while peer 2 inserts "x"
        // after "a" (landing between End(v2) and End(v1), inheriting v1).
        doc.get_text("t")
            .mark(0, 1, "bold", false.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        doc.get_map("other").insert("k", 1).unwrap();
        doc.commit_then_renew();

        src.get_text("t").insert_unicode(1, "x").unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);
        assert_eq!(doc.get_text("t").to_string(), "axc");

        // Undo the unrelated commit, then undo S0: because S0 styled ("t", "bold"),
        // v1 was retained until S0 leaves, so "x" keeps peer 2's bold=true.
        assert!(undo.undo().unwrap());
        let _ = undo.undo().unwrap();
        let spans = doc.get_text("t").get_richtext_value();
        for item in spans.as_list().unwrap().iter() {
            let map = item.as_map().unwrap();
            let attrs = map.get("attributes").unwrap().as_map().unwrap();
            assert_eq!(
                attrs.get("bold"),
                Some(&LoroValue::Bool(true)),
                "concurrent insert into v1's anchor boundary lost remote provenance: {spans:?}"
            );
        }
    }

    #[test]
    fn collaborative_pinned_text_style_spans_stay_linear_for_contiguous_and_dispersed_steps() {
        let n = 8usize;
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(2).unwrap();
        src.get_text("t").insert_unicode(0, "ac").unwrap();
        src.commit_then_renew();

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        sync_to(&src, &doc);

        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(2 * n + 2);

        for k in 0..n {
            doc.get_text("t")
                .mark(0, 2, "bold", (k % 2 == 0).into(), PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
            doc.get_map("gap").insert("k", k as i64).unwrap();
            doc.commit_then_renew();
        }
        sync_to(&doc, &src);
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);

        for _ in 0..n {
            doc.get_text("t")
                .mark(0, 1, "bold", false.into(), PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
            assert!(undo.undo().unwrap());
        }

        let (_total, unique_spans, distinct_arcs) =
            undo.tables.lock().provenance.values.pinned_span_stats();
        assert_eq!(unique_spans, n, "dispersed spans must not bridge gaps");
        assert_eq!(distinct_arcs, 1, "dispersed pin sets should share 1 Arc");

        undo.clear_undo();
        assert_eq!(
            undo.tables.lock().provenance.values.pinned_span_stats().0,
            n
        );
        doc.get_map("gap").insert("clear_redo", 1).unwrap();
        doc.commit_then_renew();
        assert_eq!(
            undo.tables.lock().provenance.values.pinned_span_stats(),
            (0, 0, 0)
        );
        assert!(undo.tables.lock().provenance.estimated_bytes() <= 512);
    }

    #[test]
    fn live_span_scans_are_skipped_until_overlapping_eviction_or_dirty_provenance() {
        let src = LoroDoc::new_auto_commit();
        src.set_peer_id(2).unwrap();
        src.get_text("t").insert_unicode(0, "ac").unwrap();
        src.commit_then_renew();

        let doc = LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        sync_to(&src, &doc);

        let undo = UndoManager::new(&doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(50);

        // Disjoint prefix steps sitting in front of the bold style steps.
        let prefix = doc.get_map("prefix");
        for i in 0..30i64 {
            prefix.insert("k", i).unwrap();
            doc.commit_then_renew();
        }
        for k in 0..2 {
            doc.get_text("t")
                .mark(0, 2, "bold", (k % 2 == 0).into(), PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
        }
        sync_to(&doc, &src);
        src.get_text("t")
            .mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);

        for _ in 0..2 {
            doc.get_text("t")
                .mark(0, 1, "bold", false.into(), PosType::Unicode)
                .unwrap();
            doc.commit_then_renew();
            assert!(undo.undo().unwrap());
        }

        // Fill undo_stack up to max_undo_steps=50 (and clear redo).
        let normal = doc.get_map("normal");
        for i in 0..18i64 {
            normal.insert("fill", i).unwrap();
            doc.commit_then_renew();
        }
        assert_eq!((undo.undo_count(), undo.redo_count()), (50, 0));
        assert!(undo.tables.lock().provenance.values.pinned_span_stats().0 > 0);

        // Evicting all 30 disjoint prefix steps at steady-state max_undo_steps
        // performs ZERO live-span scans.
        PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.set((0, 0)));
        for i in 0..30i64 {
            normal.insert("steady", i).unwrap();
            doc.commit_then_renew();
        }
        assert_eq!(PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.get()), (0, 0));
        assert!(undo.tables.lock().provenance.values.pinned_span_stats().0 > 0);

        // Evicting the 2 overlapping bold steps triggers pruning and frees pins.
        PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.set((0, 0)));
        for i in 0..2i64 {
            normal.insert("evict_pin", i).unwrap();
            doc.commit_then_renew();
        }
        let (evict_calls, _) = PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.get());
        assert!(evict_calls > 0 && evict_calls <= 2);
        assert_eq!(
            undo.tables.lock().provenance.values.pinned_span_stats(),
            (0, 0, 0)
        );

        // Normal commits under unlimited steps perform ZERO live-span scans.
        undo.set_max_undo_steps(usize::MAX);
        src.get_map("normal").insert("sep", 1).unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);
        PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.set((0, 0)));
        for i in 0..40i64 {
            normal.insert("y", i).unwrap();
            doc.commit_then_renew();
        }
        assert_eq!(PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.get()), (0, 0));

        // Budget eviction scans boundedly; budget 0 empties without scanning.
        PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.set((0, 0)));
        undo.set_max_undo_bytes(2048);
        let (trim_calls, _) = PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.get());
        assert!(undo.used_bytes() <= 2048);
        assert!(trim_calls <= 8);

        PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.set((0, 0)));
        undo.set_max_undo_bytes(0);
        assert_eq!((undo.undo_count(), undo.redo_count()), (0, 0));
        assert_eq!(undo.tables.lock().provenance.estimated_bytes(), 0);
        assert_eq!(PROVENANCE_LIVE_SPAN_SCANS.with(|c| c.get()).0, 0);

        // Remote Map overwrite still marks prune_dirty and sweeps once redo clears.
        undo.set_max_undo_bytes(usize::MAX);
        src.get_map("rm").insert("k", 1).unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);
        doc.get_map("rm").insert("k", 2).unwrap();
        doc.commit_then_renew();
        assert!(undo.undo().unwrap());
        assert!(undo.tables.lock().provenance.estimated_bytes() > 0);
        sync_to(&doc, &src);
        src.get_map("rm").insert("k", 3).unwrap();
        src.commit_then_renew();
        sync_to(&src, &doc);
        doc.get_map("rm").insert("other", 1).unwrap();
        doc.commit_then_renew();
        assert_eq!(undo.tables.lock().provenance.estimated_bytes(), 0);
    }

    #[test]
    fn clearing_or_shrinking_drained_stacks_releases_empty_row_capacity() {
        fn run_drained_budget_check(n: usize, mode: &str) {
            let doc = LoroDoc::new_auto_commit();
            let undo = UndoManager::new(&doc);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(n);
            let map = doc.get_map("m");
            for i in 0..n as i64 {
                map.insert("x", i).unwrap();
                doc.commit_then_renew();
            }
            for _ in 0..n {
                assert!(undo.undo().unwrap());
            }
            match mode {
                "forward" => {
                    for _ in 0..n {
                        assert!(undo.redo().unwrap());
                    }
                    undo.clear_undo();
                    undo.clear_redo();
                }
                "reverse" => {
                    undo.clear_redo();
                    undo.clear_undo();
                }
                "shrink" => {
                    undo.set_max_undo_bytes(4096);
                    assert!(undo.used_bytes() <= 4096);
                }
                _ => unreachable!(),
            }
            if mode != "shrink" {
                assert_eq!((undo.undo_count(), undo.redo_count()), (0, 0));
                assert!(
                    undo.used_bytes() < 512,
                    "{mode}: drained stacks retained capacity: {} B",
                    undo.used_bytes()
                );
                undo.set_max_undo_bytes(4096);
            }
            map.insert("fresh", 1).unwrap();
            doc.commit_then_renew();
            assert!(undo.can_undo(), "{mode}: fresh edit not undoable");
            assert!(undo.undo().unwrap());
        }

        for mode in ["forward", "reverse", "shrink"] {
            run_drained_budget_check(64, mode);
        }
    }

    #[test]
    fn movable_list_repeated_remote_delete_undo_keeps_provenance_bounded_and_preserves_author() {
        // Case 1: Single remote element deleted and repeatedly undone/redone with max_undo_steps=1.
        {
            let p1 = LoroDoc::new_auto_commit();
            p1.set_peer_id(1).unwrap();
            p1.get_movable_list("ml").insert(0, "remote").unwrap();
            p1.commit_then_renew();

            let p2 = LoroDoc::new_auto_commit();
            p2.set_peer_id(2).unwrap();
            sync_to(&p1, &p2);

            let undo = UndoManager::new(&p2);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(1);

            let ml = p2.get_movable_list("ml");
            ml.delete(0, 1).unwrap();
            p2.commit_then_renew();

            assert_provenance_plateaus(
                &undo,
                64,
                8,
                2048,
                |p| p.estimated_bytes(),
                |_| {
                    assert!(undo.undo().unwrap());
                    assert_eq!(ml.len(), 1);
                    assert!(undo.redo().unwrap());
                    assert_eq!(ml.len(), 0);
                },
            );
            assert!(
                undo.used_bytes() < 4096,
                "expected bounded total undo bytes, got {}",
                undo.used_bytes()
            );

            // Final undo restores the element while keeping peer 1 as its original author:
            // peer 2's earlier local step (if any) must not claim ownership of peer 1's value.
            assert!(undo.undo().unwrap());
            assert_eq!(ml.get(0), Some(LoroValue::String("remote".into())));
            let tables = undo.tables.lock();
            assert!(
                tables.provenance.values.estimated_bytes() > 0,
                "live recreated remote element must retain its remote provenance"
            );
        }

        // Case 2: Deleting 100 remote elements under a 64 KiB undo budget keeps redo across rounds.
        {
            let p1 = LoroDoc::new_auto_commit();
            p1.set_peer_id(1).unwrap();
            let ml1 = p1.get_movable_list("ml");
            for i in 0..100i64 {
                ml1.insert(i as usize, i).unwrap();
            }
            p1.commit_then_renew();

            let p2 = LoroDoc::new_auto_commit();
            p2.set_peer_id(2).unwrap();
            sync_to(&p1, &p2);

            let undo = UndoManager::new(&p2);
            undo.set_merge_interval(0);
            undo.set_max_undo_steps(1);
            undo.set_max_undo_bytes(64 * 1024);

            let ml2 = p2.get_movable_list("ml");
            ml2.delete(0, 100).unwrap();
            p2.commit_then_renew();

            for round in 0..12 {
                assert!(undo.undo().unwrap(), "round {round}: undo failed");
                assert_eq!(ml2.len(), 100);
                assert!(
                    undo.can_redo(),
                    "round {round}: lost redo under 64 KiB budget (used={})",
                    undo.used_bytes()
                );
                assert!(undo.redo().unwrap(), "round {round}: redo failed");
                assert_eq!(ml2.len(), 0);
                assert!(undo.used_bytes() <= 64 * 1024);
            }
        }
    }

    #[test]
    fn on_pop_panic_advances_next_counter_and_releases_tables_on_clear() {
        let p1 = LoroDoc::new_auto_commit();
        p1.set_peer_id(1).unwrap();
        let ml1 = p1.get_movable_list("ml");
        for i in 0..20i64 {
            ml1.insert(i as usize, i).unwrap();
        }
        p1.commit_then_renew();

        let p2 = LoroDoc::new_auto_commit();
        p2.set_peer_id(2).unwrap();
        sync_to(&p1, &p2);

        let undo = UndoManager::new(&p2);
        undo.set_merge_interval(0);
        let ml2 = p2.get_movable_list("ml");
        ml2.delete(0, 20).unwrap();
        p2.commit_then_renew();

        undo.set_on_pop(Some(Box::new(|_, _, _| panic!("boom in on_pop"))));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = undo.undo();
        }));
        assert!(res.is_err());
        assert_eq!(
            ml2.len(),
            20,
            "committed undo should have restored elements"
        );

        undo.set_on_pop(None);
        undo.clear();
        assert_eq!(
            undo.tables.lock().estimated_bytes(),
            0,
            "clear after on_pop panic must release provenance/remap tables"
        );

        let map = p2.get_map("unrelated");
        map.insert("k", 1).unwrap();
        p2.commit_then_renew();
        assert!(undo.undo().unwrap());
        assert_eq!(map.get("k"), None);
        assert_eq!(
            ml2.len(),
            20,
            "undoing subsequent unrelated edit must not swallow the prior committed undo"
        );
    }
}
