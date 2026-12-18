//! Identity and gap anchors for MovableList undo. Public list deltas deliberately
//! carry values, so they cannot distinguish a moved scalar from a new copy.

use std::ops::Bound;

use fractional_index::FractionalIndex;
use loro_common::{
    CompactIdLp, ContainerID, FxHashMap, FxHashSet, IdLp, IdSpan, LoroError, LoroResult, LoroValue,
    OrderedMap, ID,
};
use loro_delta::DeltaRopeBuilder;
use rle::HasLength;

use crate::{
    container::list::list_op::InnerListOp,
    event::{Diff, ListDeltaMeta, ListDiff},
    handler::{Handler, MovableListHandler, ValueOrHandler},
    op::InnerContent,
    state::{DocState, IndexType, MovableListState},
    txn::{Restores, Transaction},
    version::Frontiers,
    HandlerTrait, LoroDoc,
};

use super::{
    ownership::{Loser, LoserScan, Ownership, Target},
    provenance::{Provenance, StepOps},
    remap::resolve as resolve_remap,
    DiffBatch,
};

/// What the undo manager's earlier steps changed in movable lists:
/// - `ids`: owning list container -> (removed element id -> the element an
///   undo/redo recreated for it), followed only while the original is gone
///   ([`Self::resolve`]),
/// - `provenance`: which values undo/redo restored, for every container kind
///   ([`super::provenance`]), written from the step's transaction log once
///   the step has succeeded,
/// - `position_provenance`: which move/position ops undo/redo restored for
///   movable-list elements (separate from `provenance` because an `Insert` op
///   shares one `IdLp` for both its initial value and position).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ElementRemap {
    ids: FxHashMap<ContainerID, FxHashMap<CompactIdLp, CompactIdLp>>,
    pub(crate) provenance: Provenance,
    pub(crate) position_provenance: Provenance,
    /// The entries the running step added, with what they replaced: taken
    /// back if the step fails ([`Self::end_step`]).
    journal: Vec<(ContainerID, CompactIdLp, Option<CompactIdLp>)>,
    /// The containers the last successful step recreated (`original, copy`),
    /// until the undo manager has handed the copies their originals' remote
    /// changes (`Stack::copy_recorded_changes`).
    new_copies: Vec<(ContainerID, ContainerID)>,
    /// Text `(container, style_key, max_written_end)` tuples touched by the
    /// step that just applied, consumed right after commit to recheck coverage
    /// against older overlapping style steps.
    pending_text_style_rechecks: Vec<(
        crate::container::idx::ContainerIdx,
        loro_common::InternalString,
        loro_common::Counter,
    )>,
}

impl ElementRemap {
    pub(crate) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        self.ids.capacity()
            * std::mem::size_of::<(ContainerID, FxHashMap<CompactIdLp, CompactIdLp>)>()
            + self.ids.values().map(|t| t.capacity()).sum::<usize>()
                * std::mem::size_of::<(CompactIdLp, CompactIdLp)>()
            + self.provenance.estimated_bytes()
            + self.position_provenance.estimated_bytes()
            + self.journal.capacity()
                * std::mem::size_of::<(ContainerID, CompactIdLp, Option<CompactIdLp>)>()
            + self.new_copies.capacity() * std::mem::size_of::<(ContainerID, ContainerID)>()
            + self.pending_text_style_rechecks.capacity()
                * std::mem::size_of::<(
                    crate::container::idx::ContainerIdx,
                    loro_common::InternalString,
                    loro_common::Counter,
                )>()
    }

    pub(super) fn expire_ids_through(&mut self, lamport: loro_common::Lamport) {
        self.ids.retain(|_, entries| {
            entries.retain(|_, copy| copy.to_id().lamport > lamport);
            entries.shrink_to_fit();
            !entries.is_empty()
        });
        self.ids.shrink_to_fit();
        self.journal = Vec::new();
        self.new_copies = Vec::new();
        self.pending_text_style_rechecks = Vec::new();
    }

    pub(super) fn needs_provenance_prune(&self, removed: super::provenance::RemovedSpans) -> bool {
        self.provenance.needs_prune(removed) || self.position_provenance.needs_prune(removed)
    }

    pub(super) fn prune_provenance(
        &mut self,
        live_spans: &[(loro_common::Counter, loro_common::Counter)],
        removed: super::provenance::RemovedSpans,
    ) -> bool {
        let values = self.provenance.needs_prune(removed) && self.provenance.prune(live_spans);
        let positions = self.position_provenance.needs_prune(removed)
            && self.position_provenance.prune(live_spans);
        values || positions
    }

    pub(crate) fn set_pending_text_style_rechecks(
        &mut self,
        touched: impl IntoIterator<
            Item = (
                crate::container::idx::ContainerIdx,
                loro_common::InternalString,
                loro_common::Counter,
            ),
        >,
    ) {
        self.pending_text_style_rechecks.clear();
        self.pending_text_style_rechecks.extend(touched);
    }

    pub(crate) fn take_pending_text_style_rechecks(
        &mut self,
    ) -> Vec<(
        crate::container::idx::ContainerIdx,
        loro_common::InternalString,
        loro_common::Counter,
    )> {
        std::mem::take(&mut self.pending_text_style_rechecks)
    }

    pub(crate) fn clear(&mut self) {
        self.ids = FxHashMap::default();
        self.provenance = Provenance::default();
        self.position_provenance = Provenance::default();
        self.journal = Vec::new();
        self.new_copies = Vec::new();
        self.pending_text_style_rechecks = Vec::new();
    }

    pub(crate) fn note_copy(&mut self, original: ContainerID, copy: ContainerID) {
        self.new_copies.push((original, copy));
    }

    pub(crate) fn take_new_copies(&mut self) -> Vec<(ContainerID, ContainerID)> {
        std::mem::take(&mut self.new_copies)
    }

    /// Ends a step: keeps the element ids it added, or with `ok == false`
    /// takes them back. (Provenance is only written after a step succeeded.)
    pub(crate) fn end_step(&mut self, ok: bool) {
        if ok {
            self.journal.clear();
            return;
        }
        for (list_cid, old_id, replaced) in std::mem::take(&mut self.journal).into_iter().rev() {
            let Some(table) = self.ids.get_mut(&list_cid) else {
                continue;
            };
            match replaced {
                Some(id) => {
                    table.insert(old_id, id);
                }
                None => {
                    table.remove(&old_id);
                    if table.is_empty() {
                        self.ids.remove(&list_cid);
                    }
                }
            }
        }
    }

    /// `id`, an element of `list_cid`, as it is now: through the elements
    /// earlier steps recreated for it, and into the copies of its list
    /// (`containers`, a step's [`super::remap::ContainerView`]).
    ///
    /// An entry is followed only while its original is gone, and only by a
    /// step older than the copy (`step`, the step that names `id`). A
    /// concurrent remote move or set can bring a removed element back; the
    /// original and its copy then both live, and the id means the original
    /// (loro-dev/loro#1234). A step recorded after the copy was made saw the
    /// original alive again, so it means the original even when that is
    /// deleted now (it is what the step deleted). A deleted list still holds
    /// its elements in the state, so there only the step's age counts.
    pub(crate) fn resolve<'a>(
        &self,
        state: &mut DocState,
        step: &StepOps,
        mut list_cid: &'a ContainerID,
        containers: &'a FxHashMap<ContainerID, ContainerID>,
        mut id: CompactIdLp,
    ) -> CompactIdLp {
        if self.ids.is_empty() {
            return id;
        }
        loop {
            if let Some(table) = self.ids.get(list_cid).filter(|t| t.contains_key(&id)) {
                let list = state
                    .arena
                    .id_to_idx(list_cid)
                    .filter(|idx| !state.is_deleted_uncached(*idx));
                while let Some(&next) = table.get(&id) {
                    if !step.is_before(next.to_id()) {
                        return id;
                    }
                    let alive = list.is_some_and(|idx| {
                        state.with_state(idx, |s| {
                            live_index_of_elem(s.as_movable_list_state().unwrap(), id).is_some()
                        })
                    });
                    if alive {
                        return id;
                    }
                    id = next;
                }
            }
            match containers.get(list_cid) {
                Some(next_cid) => list_cid = next_cid,
                None => return id,
            }
        }
    }

    /// [`Self::resolve`] for a caller that does not hold the state lock.
    pub(crate) fn resolve_in(
        &self,
        doc: &LoroDoc,
        step: &StepOps,
        list_cid: &ContainerID,
        containers: &FxHashMap<ContainerID, ContainerID>,
        id: CompactIdLp,
    ) -> CompactIdLp {
        if self.ids.is_empty() {
            return id;
        }
        self.resolve(&mut doc.state.lock(), step, list_cid, containers, id)
    }

    pub(crate) fn insert(
        &mut self,
        list_cid: ContainerID,
        old_id: CompactIdLp,
        new_id: CompactIdLp,
    ) {
        let replaced = self
            .ids
            .entry(list_cid.clone())
            .or_default()
            .insert(old_id, new_id);
        self.journal.push((list_cid, old_id, replaced));
    }
}

fn live_index_of_elem(list: &MovableListState, id: CompactIdLp) -> Option<usize> {
    list.get_index_of_elem(id)
        .filter(|&index| list.get_elem_id_at(index, IndexType::ForUser) == Some(id))
}

#[derive(Clone, Debug)]
struct Element {
    index: usize,
    id: CompactIdLp,
    position: IdLp,
    value_id: IdLp,
    value: LoroValue,
}

#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    alive: bool,
    elements: Vec<Element>,
}

#[derive(Clone, Debug)]
struct SnapshotPair {
    before_alive: bool,
    after_alive: bool,
    before: Vec<Element>,
    after: Vec<Element>,
    targets: FxHashSet<CompactIdLp>,
    full: bool,
}

impl SnapshotPair {
    fn is_target(&self, id: CompactIdLp) -> bool {
        self.full || self.targets.contains(&id)
    }
}

pub(crate) fn list_move_delta(from: usize, to: usize, value: ValueOrHandler) -> ListDiff {
    let v = loro_delta::array_vec::ArrayVec::from([value]);
    let moved = ListDeltaMeta { from_move: true };
    if to < from {
        DeltaRopeBuilder::new()
            .retain(to, Default::default())
            .insert(v, moved)
            .retain(from - to, Default::default())
            .delete(1)
            .build()
    } else {
        DeltaRopeBuilder::new()
            .retain(from, Default::default())
            .delete(1)
            .retain(to - from, Default::default())
            .insert(v, moved)
            .build()
    }
}

pub(crate) fn list_set_delta(index: usize, value: ValueOrHandler) -> ListDiff {
    DeltaRopeBuilder::new()
        .retain(index, Default::default())
        .delete(1)
        .insert(
            loro_delta::array_vec::ArrayVec::from([value]),
            Default::default(),
        )
        .build()
}

#[derive(Default)]
pub(crate) struct Scope {
    ids: FxHashSet<CompactIdLp>,
    // Only needed for deletes referring to positions trimmed by a shallow root.
    full: bool,
}

pub(crate) type Scopes = FxHashMap<ContainerID, Scope>;

/// Insert/move/set name elements directly. A deletion names list positions;
/// resolve each position's insertion or move to its element, without walking
/// the live list. Trimmed positions retain the old full-state fallback.
pub(crate) fn scopes(
    doc: &LoroDoc,
    spans: &[(IdSpan, Frontiers)],
) -> LoroResult<(Vec<Scopes>, Scopes)> {
    let oplog = doc.oplog.lock();
    let mut all: Scopes = Default::default();
    let scopes = spans
        .iter()
        .map(|(span, _)| {
            let mut scopes: Scopes = Default::default();
            for op in oplog.iter_ops(*span) {
                if op.container().get_type() != loro_common::ContainerType::MovableList {
                    continue;
                }
                let cid = doc.arena.get_container_id(op.container()).ok_or_else(|| {
                    LoroError::NotFoundError("MovableList undo history container is missing".into())
                })?;
                let scope = scopes.entry(cid).or_default();
                match &op.op().content {
                    InnerContent::List(InnerListOp::Move { elem_id, .. }) => {
                        scope.ids.insert(elem_id.compact());
                    }
                    InnerContent::List(InnerListOp::Set(set)) => {
                        scope.ids.insert(set.elem_id.compact());
                    }
                    InnerContent::List(InnerListOp::Insert { .. }) => {
                        for i in 0..op.atom_len() {
                            scope
                                .ids
                                .insert(IdLp::new(op.peer, op.idlp().lamport + i as u32).compact());
                        }
                    }
                    InnerContent::List(InnerListOp::Delete(deletion)) => {
                        for i in 0..deletion.atom_len() {
                            let id = ID::new(
                                deletion.id_start.peer,
                                deletion.id_start.counter + i as i32,
                            );
                            let Some(position) = oplog.get_op_that_includes(id) else {
                                scope.full = true;
                                continue;
                            };
                            let element = match &position.content {
                                InnerContent::List(InnerListOp::Move { elem_id, .. }) => *elem_id,
                                _ => {
                                    let Some(lamport) = oplog.get_lamport_at(id) else {
                                        scope.full = true;
                                        continue;
                                    };
                                    IdLp::new(id.peer, lamport)
                                }
                            };
                            scope.ids.insert(element.compact());
                        }
                    }
                    _ => {}
                }
            }
            for (cid, scope) in &scopes {
                let union = all.entry(cid.clone()).or_default();
                union.ids.extend(scope.ids.iter().copied());
                union.full |= scope.full;
            }
            Ok(scopes)
        })
        .collect::<LoroResult<Vec<_>>>()?;
    Ok((scopes, all))
}

#[derive(Clone, Debug)]
struct AnchorSearch {
    next: isize,
    direction: isize,
    width: usize,
    exhausted: bool,
    done: bool,
    candidates: Vec<Element>,
}

impl Element {
    fn from_state(index: usize, id: CompactIdLp, e: &crate::state::MovableListElement) -> Self {
        Self {
            index,
            id,
            position: e.pos,
            value_id: e.value_id,
            value: e.value.clone(),
        }
    }
}

fn element_at(list: &MovableListState, index: usize) -> Option<Element> {
    let (id, e) = list.get_elem_at_given_pos(index, IndexType::ForUser)?;
    #[cfg(test)]
    note_captured(1);
    Some(Element::from_state(index, id, e))
}

fn element_by_id(list: &MovableListState, id: CompactIdLp) -> Option<Element> {
    element_at(list, live_index_of_elem(list, id)?)
}

/// Walks visible elements from `start` toward `direction` (`-1` or `1`),
/// pushing up to `limit` elements whose id is not skipped by `skip` into `out`.
/// Returns the next unvisited user index (outside `[0, list.len())` once exhausted).
fn walk_live_neighbors(
    list: &MovableListState,
    start: isize,
    direction: isize,
    limit: usize,
    mut skip: impl FnMut(CompactIdLp) -> bool,
    out: &mut Vec<Element>,
) -> isize {
    let len = list.len() as isize;
    let mut next = start;
    if limit > 0 && start >= 0 && start < len {
        let mut found = 0;
        list.walk_user(start as usize, direction, |index, id, e| {
            next = index as isize + direction;
            #[cfg(test)]
            note_captured(1);
            if !skip(id) {
                out.push(Element::from_state(index, id, e));
                found += 1;
            }
            found < limit
        });
    }
    next
}

impl AnchorSearch {
    fn start(
        list: &MovableListState,
        start: isize,
        direction: isize,
        width: usize,
        skip: impl FnMut(CompactIdLp) -> bool,
    ) -> Self {
        let mut search = Self {
            next: start,
            direction,
            width,
            exhausted: false,
            done: false,
            candidates: Vec::new(),
        };
        search.extend(list, skip);
        search
    }

    fn extend(&mut self, list: &MovableListState, skip: impl FnMut(CompactIdLp) -> bool) {
        self.next = walk_live_neighbors(
            list,
            self.next,
            self.direction,
            self.width,
            skip,
            &mut self.candidates,
        );
        self.exhausted = self.next < 0 || self.next >= list.len() as isize;
        self.width *= 2;
    }
}

impl Snapshot {
    fn with_list<R: Default>(
        doc: &LoroDoc,
        cid: &ContainerID,
        f: impl FnOnce(&MovableListState) -> (Vec<Element>, R),
    ) -> (Self, R) {
        let mut state = doc.state.lock();
        let alive = state.get_reachable(cid);
        let (elements, extra) = doc
            .arena
            .id_to_idx(cid)
            .map_or_else(Default::default, |idx| {
                state.with_state(idx, |s| f(s.as_movable_list_state().unwrap()))
            });
        (Self { alive, elements }, extra)
    }

    pub(crate) fn capture(doc: &LoroDoc, cid: &ContainerID) -> Self {
        let (snap, ()) = Self::with_list(doc, cid, |list| {
            let elements: Vec<_> = list
                .iter_with_last_move_id_and_elem_id()
                .enumerate()
                .map(|(index, (pos, id, value))| Element {
                    index,
                    id,
                    position: pos.idlp(),
                    value_id: list.elements()[&id].value_id,
                    value: value.clone(),
                })
                .collect();
            #[cfg(test)]
            note_captured(elements.len());
            (elements, ())
        });
        snap
    }

    fn capture_ids_with<R: Default>(
        doc: &LoroDoc,
        cid: &ContainerID,
        ids: &FxHashSet<CompactIdLp>,
        extra: impl FnOnce(&MovableListState, &[Element]) -> R,
    ) -> (Self, R) {
        Self::with_list(doc, cid, |list| {
            let mut elements: Vec<_> = ids
                .iter()
                .filter_map(|id| element_by_id(list, *id))
                .collect();
            let extra_val = extra(list, &elements);
            loro_common::compact_sort::sort_by_key(&mut elements, |e| e.index);
            (elements, extra_val)
        })
    }

    fn capture_ids(doc: &LoroDoc, cid: &ContainerID, ids: &FxHashSet<CompactIdLp>) -> Self {
        Self::capture_ids_with(doc, cid, ids, |_, _| ()).0
    }

    pub(crate) fn capture_after(
        doc: &LoroDoc,
        cid: &ContainerID,
        scope: &Scope,
        all: &Scope,
    ) -> Self {
        if scope.full || all.full {
            Self::capture(doc, cid)
        } else {
            Self::capture_ids(doc, cid, &scope.ids)
        }
    }
}

/// A local movable-list op, in user indexes, as recorded for undo
/// ([`RecordedInverse`]).
#[derive(Debug, Clone, Copy)]
pub(crate) enum ListEdit {
    Insert { pos: usize, len: usize },
    Delete { start: usize, len: usize },
    Move { from: usize, to: usize },
    Set { index: usize },
}

/// A range deletion longer than this is not recorded (undo checks out): every
/// deleted element gets its own anchor searches.
const MAX_RECORDED_DELETE: usize = 64;
/// Anchor candidates recorded on each side; [`complete_anchors`] searches
/// history only when none of them survives.
const RECORDED_CANDIDATES: usize = 2;

/// What undo of one local movable-list op reads from the versions around it,
/// recorded while the op is applied instead of checked out later
/// (context/undo-log.md): the element snapshots before and after, and the first
/// anchor candidates of each search.
#[derive(Debug, Clone)]
pub(crate) struct RecordedInverse {
    pub(crate) cid: ContainerID,
    /// The op (for merged inserts or deletes, the first one's kind).
    edit: ListEdit,
    pair: SnapshotPair,
    /// The anchor searches left and right of the targets (one contiguous
    /// range, so shared by all of them); `None` without targets before.
    sides: Option<[AnchorSearch; 2]>,
}

impl RecordedInverse {
    /// Reads the state before `edit`; `None` if it is not recorded.
    pub(crate) fn begin(
        list: &MovableListState,
        cid: ContainerID,
        alive: bool,
        edit: ListEdit,
    ) -> Option<Self> {
        let mut before = Vec::new();
        let (start, len) = match edit {
            ListEdit::Insert { .. } => (0, 0),
            ListEdit::Delete { start, len } => {
                if len > MAX_RECORDED_DELETE {
                    return None;
                }
                (start, len)
            }
            ListEdit::Move { from: index, .. } | ListEdit::Set { index } => (index, 1),
        };
        if len > 0 {
            walk_live_neighbors(list, start as isize, 1, len, |_| false, &mut before);
            if before.len() != len {
                return None;
            }
        }
        let targets: FxHashSet<_> = before.iter().map(|e| e.id).collect();
        let sides = (!before.is_empty()).then(|| {
            // The targets are contiguous (one element, or one deleted range),
            // so every target's nearest non-target neighbours are the range's.
            let first = before.first().unwrap().index as isize;
            let last = before.last().unwrap().index as isize;
            [(first - 1, -1), (last + 1, 1)].map(|(start, direction)| {
                AnchorSearch::start(list, start, direction, RECORDED_CANDIDATES, |id| {
                    targets.contains(&id)
                })
            })
        });
        Some(Self {
            cid,
            edit,
            pair: SnapshotPair {
                before_alive: alive,
                after_alive: alive,
                before,
                after: Vec::new(),
                targets,
                full: false,
            },
            sides,
        })
    }

    /// Reads the state after the edit. The inserted elements are read later,
    /// where they end up ([`Self::refresh_after`]); here only their ids.
    pub(crate) fn finish(&mut self, list: &MovableListState) -> Option<()> {
        match self.edit {
            ListEdit::Insert { pos, len } => {
                let mut n = 0;
                list.walk_user(pos, 1, |_, id, _| {
                    self.pair.targets.insert(id);
                    n += 1;
                    n < len
                });
                (n == len).then_some(())?;
            }
            ListEdit::Delete { .. } => {}
            ListEdit::Set { index } | ListEdit::Move { to: index, .. } => {
                let e = element_at(list, index)?;
                (e.id == self.pair.before[0].id).then_some(())?;
                self.pair.after.push(e);
            }
        }
        Some(())
    }

    /// The positional list diff a checkout reports for undoing this record (the
    /// event-level part of the inverse), built from the snapshots on use: it is
    /// rarely needed, and building it for every op cost more than recording.
    /// `None` for a list the span created (a checkout reports no diff for it).
    pub(crate) fn positional_diff(&self, doc: &LoroDoc) -> Option<Diff> {
        if !self.pair.before_alive {
            return None;
        }
        let value = |v: &LoroValue| ValueOrHandler::from_value(v.clone(), &doc.inner);
        let delta = match self.edit {
            ListEdit::Insert { .. } => {
                // Delete the inserted elements that remain, by their final index.
                let mut b = DeltaRopeBuilder::new();
                let mut cursor = 0;
                for e in &self.pair.after {
                    b = b.retain(e.index - cursor, Default::default()).delete(1);
                    cursor = e.index + 1;
                }
                b.build()
            }
            ListEdit::Delete { .. } => DeltaRopeBuilder::new()
                .retain(self.pair.before[0].index, Default::default())
                .insert_many(
                    self.pair.before.iter().map(|e| value(&e.value)),
                    Default::default(),
                )
                .build(),
            ListEdit::Move { .. } => list_move_delta(
                self.pair.after[0].index,
                self.pair.before[0].index,
                value(&self.pair.after[0].value),
            ),
            ListEdit::Set { .. } => {
                let (old, new) = (&self.pair.before[0], &self.pair.after[0]);
                if old.value == new.value {
                    return None;
                }
                list_set_delta(new.index, value(&old.value))
            }
        };
        Some(Diff::List(delta))
    }

    /// A list created by the span's own ops did not exist at its deps.
    pub(crate) fn mark_created_in(&mut self, span: IdSpan) {
        if super::created_in(&self.cid, span) {
            self.pair.before_alive = false;
        }
    }

    /// Only inserts: nothing existed before, so there is nothing to anchor.
    pub(crate) fn is_insert_only(&self) -> bool {
        self.pair.before.is_empty()
    }

    /// Only deletes (of one contiguous range each).
    pub(crate) fn is_delete_only(&self) -> bool {
        !self.pair.before.is_empty()
            && self.pair.after.is_empty()
            && self.pair.targets.len() == self.pair.before.len()
    }

    /// Joins the pieces of one deletion that the list split into several ops
    /// (dead list items between them), so the record describes the whole range
    /// as it was before the first piece. `false` (undo checks out) unless the
    /// pieces form one contiguous range.
    ///
    /// Pieces deleted right to left were recorded with their original indices.
    /// Pieces deleted left to right start at the same index, after the earlier
    /// pieces left: their indices, and those of their right anchor candidates,
    /// shift back by the length already deleted.
    pub(crate) fn merge_deletes(&mut self, other: &RecordedInverse) -> bool {
        let start = self.pair.before.first().unwrap().index;
        let (left, right, before) = if other.pair.before.last().unwrap().index + 1 == start {
            // `other` is to the left: it keeps its left search; the old range
            // keeps its right one.
            let mut before = other.pair.before.clone();
            before.extend(self.pair.before.iter().cloned());
            (
                other.sides.as_ref().unwrap()[0].clone(),
                self.sides.as_ref().unwrap()[1].clone(),
                before,
            )
        } else if other.pair.before.first().unwrap().index == start {
            let shift = self.pair.before.len();
            let mut before = self.pair.before.clone();
            before.extend(other.pair.before.iter().cloned().map(|mut e| {
                e.index += shift;
                e
            }));
            let mut right = other.sides.as_ref().unwrap()[1].clone();
            right.next += shift as isize;
            for e in &mut right.candidates {
                e.index += shift;
            }
            (self.sides.as_ref().unwrap()[0].clone(), right, before)
        } else {
            return false;
        };
        self.pair.before = before;
        self.pair.targets.extend(other.pair.targets.iter().copied());
        self.sides = Some([left, right]);
        self.pair.after_alive = other.pair.after_alive;
        true
    }

    /// Adds `other`'s inserted elements, for several insert-only ops on one list.
    pub(crate) fn merge_inserts(&mut self, other: &RecordedInverse) {
        debug_assert!(self.is_insert_only() && other.is_insert_only());
        self.pair.targets.extend(other.pair.targets.iter().copied());
        self.pair.after_alive = other.pair.after_alive;
    }

    /// Reads the inserted elements that remain, where they are now: a later
    /// insert may have shifted an earlier one.
    pub(crate) fn refresh_after(&mut self, list: &MovableListState) {
        self.pair.after = self
            .pair
            .targets
            .iter()
            .filter_map(|id| element_by_id(list, *id))
            .collect();
        loro_common::compact_sort::sort_by_key(&mut self.pair.after, |e| e.index);
    }

    /// Everything the record keeps, the elements' values included.
    pub(crate) fn estimated_bytes(&self) -> usize {
        let elements = self.pair.before.iter().chain(&self.pair.after).chain(
            self.sides
                .iter()
                .flatten()
                .flat_map(|s| s.candidates.iter()),
        );
        let element_bytes: usize = elements
            .map(|e| std::mem::size_of::<Element>() + e.value.estimated_extra_heap_bytes())
            .sum();
        std::mem::size_of::<Self>()
            + crate::event::container_id_estimated_bytes(&self.cid)
            + element_bytes
            + self.pair.targets.capacity() * (std::mem::size_of::<CompactIdLp>() + 1)
    }

    /// The [`Inverse`] a checkout at `deps` and at the span's last op would
    /// have produced.
    pub(crate) fn to_inverse(&self, deps: &Frontiers) -> Inverse {
        Inverse {
            span_index: 0,
            cid: self.cid.clone(),
            pair: self.pair.clone(),
            // One pair per target, as a checkout's capture gives.
            searches: self
                .sides
                .iter()
                .flat_map(|sides| {
                    self.pair
                        .before
                        .iter()
                        .flat_map(move |_| sides.iter().cloned())
                })
                .collect(),
            before_frontiers: deps.clone(),
            losing_moves: FxHashMap::default(),
        }
    }
}

/// The [`Scopes`] of a span whose movable-list ops are all recorded: the
/// records name the same elements that [`scopes`] finds by reading the ops
/// (and, for deletes, the history of each deleted element), so a recorded
/// undo reads no history.
pub(crate) fn scopes_from_records(records: &[RecordedInverse]) -> Scopes {
    records
        .iter()
        .map(|r| {
            (
                r.cid.clone(),
                Scope {
                    ids: r.pair.targets.clone(),
                    full: false,
                },
            )
        })
        .collect()
}

/// Whether `records` cover exactly the lists and elements the span's ops name
/// (`scopes`); checked in the undo log's verification mode.
#[cfg(any(test, debug_assertions))]
pub(crate) fn records_match_scopes(records: &[RecordedInverse], scopes: &Scopes) -> bool {
    records.len() == scopes.len()
        && records.iter().all(|r| {
            scopes
                .get(&r.cid)
                .is_some_and(|scope| !scope.full && scope.ids == r.pair.targets)
        })
}

/// Panics unless the two inverses (after [`complete_anchors`]) hold the same
/// data. Used by the undo log's verification mode.
///
/// On a shallow document value ids are not compared: a checkout rebuilds them
/// from the retained history, and a set trimmed before the shallow root leaves
/// it with another op's id, while the recorded snapshot reads the live state.
/// The recorded one is the state's; with the checkout's, undo issued a set that
/// changed nothing but the value id.
#[cfg(any(test, debug_assertions))]
pub(crate) fn assert_same_inverses(from_checkout: &[Inverse], recorded: &[Inverse], shallow: bool) {
    let canonical = |inverses: &[Inverse]| -> Vec<String> {
        let mut out: Vec<String> = inverses
            .iter()
            .map(|i| {
                let elems = |elements: &[Element]| {
                    let mut v: Vec<_> = elements
                        .iter()
                        .map(|e| {
                            let value_id = (!shallow).then_some(e.value_id);
                            format!(
                                "{}:{:?}:{:?}:{:?}:{:?}",
                                e.index, e.id, e.position, value_id, e.value
                            )
                        })
                        .collect();
                    loro_common::compact_sort::sort(&mut v);
                    v
                };
                let mut targets: Vec<_> = i.pair.targets.iter().map(|t| format!("{t:?}")).collect();
                loro_common::compact_sort::sort(&mut targets);
                format!(
                    "{:?} alive {}/{} targets {:?} before {:?} after {:?}",
                    i.cid,
                    i.pair.before_alive,
                    i.pair.after_alive,
                    targets,
                    elems(&i.pair.before),
                    elems(&i.pair.after)
                )
            })
            .collect();
        loro_common::compact_sort::sort(&mut out);
        out
    };
    assert_eq!(
        canonical(from_checkout),
        canonical(recorded),
        "the recorded movable-list inverse differs from the checkout's (left: checkout, right: recorded)"
    );
}

pub(crate) struct Inverse {
    pub span_index: usize,
    pub cid: ContainerID,
    pair: SnapshotPair,
    searches: Vec<AnchorSearch>,
    pub before_frontiers: Frontiers,
    /// Highest losing concurrent move (`IdLp`) from another peer for each
    /// element moved by this inverse, filled by [`take_losing_list_ops`].
    pub losing_moves: FxHashMap<CompactIdLp, IdLp>,
}

impl Inverse {
    pub(crate) fn from_checkout(
        doc: &LoroDoc,
        span_index: usize,
        cid: ContainerID,
        after: Snapshot,
        scope: &Scope,
        all: &Scope,
        before_frontiers: Frontiers,
    ) -> Self {
        let full = scope.full || all.full;
        let (before, searches) = if full {
            (Snapshot::capture(doc, &cid), Vec::new())
        } else {
            Snapshot::capture_ids_with(doc, &cid, &all.ids, |list, elements| {
                let mut searches = Vec::new();
                for e in elements.iter().filter(|e| scope.ids.contains(&e.id)) {
                    for direction in [-1, 1] {
                        searches.push(AnchorSearch::start(
                            list,
                            e.index as isize + direction,
                            direction,
                            1,
                            |id| all.ids.contains(&id),
                        ));
                    }
                }
                searches
            })
        };
        Self {
            span_index,
            cid,
            pair: SnapshotPair {
                before_alive: before.alive,
                after_alive: after.alive,
                before: before.elements,
                after: after.elements,
                targets: if full {
                    FxHashSet::default()
                } else {
                    scope.ids.clone()
                },
                full,
            },
            searches,
            before_frontiers,
            losing_moves: FxHashMap::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct StepResolver<'a> {
    doc: &'a LoroDoc,
    step: &'a StepOps,
    containers: &'a FxHashMap<ContainerID, ContainerID>,
    remapped: &'a ElementRemap,
}

impl<'a> StepResolver<'a> {
    fn resolve(&self, list_cid: &ContainerID, id: CompactIdLp) -> CompactIdLp {
        self.remapped
            .resolve_in(self.doc, self.step, list_cid, self.containers, id)
    }

    fn resolve_locked(
        &self,
        state: &mut DocState,
        list_cid: &ContainerID,
        id: CompactIdLp,
    ) -> CompactIdLp {
        self.remapped
            .resolve(state, self.step, list_cid, self.containers, id)
    }

    fn remap_container<'b>(&self, cid: &'b ContainerID) -> &'b ContainerID
    where
        'a: 'b,
    {
        resolve_remap(self.containers, cid)
    }

    fn remap_value(&self, value: &LoroValue) -> LoroValue {
        remap_value(value, self.containers)
    }
}

/// Usually each immediate neighbour survives, so no additional checkout is
/// needed. If remote deletes removed it, expand just that search geometrically
/// in the original view until the nearest surviving neighbour is found. Never
/// copy a live-id table or the unrelated values of a large list.
pub(crate) fn complete_anchors(
    doc: &LoroDoc,
    inverses: &mut [Inverse],
    latest: &Frontiers,
    scopes: &Scopes,
    remapped: &ElementRemap,
    containers: &FxHashMap<ContainerID, ContainerID>,
    step: &StepOps,
) -> LoroResult<()> {
    let resolver = StepResolver {
        doc,
        step,
        containers,
        remapped,
    };
    // The checkouts below mark the document detached; it is back where it
    // was at the end (attached, or detached with detached editing).
    let was_detached = doc.is_detached();
    for inverse in inverses {
        if inverse.searches.is_empty() {
            continue;
        }
        loop {
            {
                let mut state = doc.state.lock();
                if let Some(idx) = doc.arena.id_to_idx(resolver.remap_container(&inverse.cid)) {
                    // Where each candidate is now, read before the list is borrowed.
                    let mut now = FxHashMap::default();
                    if !remapped.is_empty() {
                        for search in inverse.searches.iter().filter(|s| !s.done) {
                            for e in &search.candidates {
                                let id = resolver.resolve_locked(&mut state, &inverse.cid, e.id);
                                if id != e.id {
                                    now.insert(e.id, id);
                                }
                            }
                        }
                    }
                    state.with_state(idx, |s| {
                        let list = s.as_movable_list_state().unwrap();
                        for search in inverse.searches.iter_mut().filter(|s| !s.done) {
                            if let Some(e) = search.candidates.iter().find(|e| {
                                live_index_of_elem(list, now.get(&e.id).copied().unwrap_or(e.id))
                                    .is_some()
                            }) {
                                inverse.pair.before.push(e.clone());
                                search.done = true;
                            } else if search.exhausted {
                                search.done = true;
                            }
                        }
                    });
                }
            }
            if inverse.searches.iter().all(|s| s.done) {
                break;
            }
            doc._checkout_without_emitting(&inverse.before_frontiers, false, false)?;
            {
                let mut state = doc.state.lock();
                if let Some(idx) = doc.arena.id_to_idx(&inverse.cid) {
                    state.with_state(idx, |s| {
                        let list = s.as_movable_list_state().unwrap();
                        let scope = &scopes[&inverse.cid];
                        for search in inverse.searches.iter_mut().filter(|s| !s.done) {
                            search.extend(list, |id| scope.ids.contains(&id));
                        }
                    });
                }
            }
            doc._checkout_without_emitting(latest, false, false)?;
        }
        loro_common::compact_sort::sort_by_key(&mut inverse.pair.before, |e| e.index);
        inverse.pair.before.dedup_by_key(|e| e.id);
        inverse.searches.clear();
    }
    doc.set_detached(was_detached);
    Ok(())
}

/// The containers `inverses` and `revivals` name (lists, and the child
/// containers their elements hold), for the step's remap view.
pub(crate) fn cover_remaps(
    doc: &LoroDoc,
    view: &mut super::remap::ContainerView,
    inverses: &[Inverse],
    revivals: &Revivals,
) {
    if view.follows_nothing() {
        return;
    }
    let mut state = doc.state.lock();
    let lists = inverses
        .iter()
        .flat_map(|i| {
            [
                (&i.cid, i.pair.before.as_slice()),
                (&i.cid, i.pair.after.as_slice()),
            ]
        })
        .chain(
            revivals
                .iter()
                .map(|(cid, (_, source))| (cid, source.elements.as_slice())),
        );
    for (cid, elements) in lists {
        view.cover(&mut state, cid);
        for e in elements {
            if let LoroValue::Container(child) = &e.value {
                view.cover(&mut state, child);
            }
        }
    }
}

enum Edit {
    Delete(CompactIdLp),
    Place {
        id: CompactIdLp,
        // Some only for a removal undo; moves must never recreate a deleted element.
        insert: Option<LoroValue>,
        left: Option<CompactIdLp>,
        right: Option<CompactIdLp>,
        /// The value id an inserted copy restores.
        value_id: IdLp,
        /// The move/position op id this placement restores.
        position: IdLp,
    },
    /// Element, value, and the value id it restores.
    Set(CompactIdLp, LoroValue, IdLp),
}

struct FallbackMove {
    position: IdLp,
    left: Option<CompactIdLp>,
    right: Option<CompactIdLp>,
}

/// Resolve live left/right anchors for each losing concurrent move found by
/// [`super::ownership::decide`].
///
/// `MovableListState` retains every move's list item in its B-tree
/// (`get_list_item_index`), so we read the losing move's slot directly from
/// live state and take its nearest alive neighbours — zero history checkouts.
fn resolve_losing_moves(
    resolver: StepResolver<'_>,
    current_cid: &ContainerID,
    inverses: &[Inverse],
    current: &mut Snapshot,
    rule: &Ownership,
) -> FxHashMap<(usize, CompactIdLp), FallbackMove> {
    let mut result = FxHashMap::default();
    if inverses.iter().all(|inv| inv.losing_moves.is_empty()) {
        return result;
    }
    let Some(container_idx) = resolver.doc.arena.id_to_idx(current_cid) else {
        return result;
    };
    let current_by_id: FxHashMap<CompactIdLp, IdLp> = current
        .elements
        .iter()
        .map(|e| (e.id, e.position))
        .collect();

    let mut state = resolver.doc.state.lock();
    // Where each element is now, read before the list is borrowed.
    let losing: Vec<(usize, CompactIdLp, IdLp, CompactIdLp)> = inverses
        .iter()
        .enumerate()
        .flat_map(|(n, inverse)| {
            inverse
                .losing_moves
                .iter()
                .map(move |(&id, &op)| (n, &inverse.cid, id, op))
        })
        .map(|(n, cid, id, op)| (n, id, op, resolver.resolve_locked(&mut state, cid, id)))
        .collect();
    state.with_state(container_idx, |s| {
        let list = s.as_movable_list_state().unwrap();
        let mut added_any = false;
        for (inverse_idx, orig_id, move_idlp, resolved_id) in losing {
            let Some(&cur_pos) = current_by_id.get(&resolved_id) else {
                continue;
            };
            if move_idlp >= cur_pos || !rule.owns_position(cur_pos) {
                continue;
            }
            let Some(slot) = list.get_list_item_index(move_idlp, IndexType::ForUser) else {
                continue;
            };
            let mut push_neighbor = |start: isize, direction: isize| {
                let before_len = current.elements.len();
                walk_live_neighbors(
                    list,
                    start,
                    direction,
                    1,
                    |id| id == resolved_id,
                    &mut current.elements,
                );
                (current.elements.len() > before_len).then(|| {
                    added_any = true;
                    current.elements.last().unwrap().id
                })
            };
            let left = push_neighbor(slot as isize - 1, -1);
            let right = push_neighbor(slot as isize, 1);
            result.insert(
                (inverse_idx, orig_id),
                FallbackMove {
                    position: move_idlp,
                    left,
                    right,
                },
            );
        }
        if added_any {
            loro_common::compact_sort::sort_by_key(&mut current.elements, |e| e.index);
            current.elements.dedup_by_key(|e| e.id);
        }
    });

    result
}

pub(crate) struct Plan {
    kind: PlanKind,
    /// The step the plan undoes: decides which remaps it follows.
    step: StepOps,
}

#[derive(Default)]
struct NativeOutput {
    edits: Vec<Edit>,
    preflight: NativePreflight,
}

enum PlanKind {
    Native(NativeOutput),
    Recreated {
        old_cid: ContainerID,
        target: Vec<Element>,
    },
}

/// The batch preflight needs actual child lifetimes, not a full value delta
/// of the sparse model. Native moves never create a child; only restore/set
/// can do so. This metadata is private to identity undo.
#[derive(Default)]
pub(crate) struct NativePreflight {
    pub creates: FxHashSet<ContainerID>,
    pub removes: FxHashSet<ContainerID>,
}

pub(crate) type Revivals = FxHashMap<ContainerID, (usize, Snapshot)>;

/// Keep the identity source of a full-state child revival. The positional
/// delta keeps the values but cannot supply these ids after cloning its parent.
pub(crate) fn capture_revivals(
    doc: &LoroDoc,
    events: &[crate::DocDiff],
    span_index: usize,
    revivals: &mut Revivals,
) {
    for item in events.iter().flat_map(|event| &event.diff) {
        let (cid, diff) = (&item.id, &item.diff);
        if cid.container_type() != loro_common::ContainerType::MovableList {
            continue;
        }
        let Diff::List(delta) = diff else {
            unreachable!()
        };
        if delta
            .iter()
            .all(|item| matches!(item, loro_delta::DeltaItem::Replace { delete: 0, .. }))
        {
            let inserted: usize = delta
                .iter()
                .map(|item| match item {
                    loro_delta::DeltaItem::Replace { value, .. } => value.len(),
                    _ => unreachable!(),
                })
                .sum();
            // An insert-only delta can also restore just the first element
            // of a large live list. Check its length before taking a full
            // child-revival snapshot, not after cloning unrelated values.
            let matches_full_state = {
                let mut state = doc.state.lock();
                doc.arena.id_to_idx(cid).is_some_and(|idx| {
                    state.with_state(idx, |s| {
                        s.as_movable_list_state().unwrap().len() == inserted
                    })
                })
            };
            if matches_full_state {
                revivals.insert(cid.clone(), (span_index, Snapshot::capture(doc, cid)));
            }
        }
    }
}

fn remap_value(value: &LoroValue, containers: &FxHashMap<ContainerID, ContainerID>) -> LoroValue {
    match value {
        LoroValue::Container(cid) => LoroValue::Container(resolve_remap(containers, cid).clone()),
        value => value.clone(),
    }
}

pub(crate) struct WantedListOps {
    sets: Vec<(usize, usize, usize)>,
    moves: Vec<(usize, usize, usize, Option<usize>)>,
}

/// Rule addition 1 for movable-list values and move positions
/// (context/undo-log.md, "What undo shows"), with
/// [`super::ownership::decide`]: undo removes this peer's
/// winning `Set`/`Move` and the remaining writes decide. Registers wanted
/// elements in `scan` for one combined history scan.
pub(crate) fn want_losing_list_ops(
    doc: &LoroDoc,
    inverses: &[Inverse],
    containers: &FxHashMap<ContainerID, ContainerID>,
    remapped: &ElementRemap,
    step: &StepOps,
    scan: &mut LoserScan,
) -> WantedListOps {
    let resolver = StepResolver {
        doc,
        step,
        containers,
        remapped,
    };
    let mut sets = Vec::new();
    let mut moves = Vec::new();
    for (n, inv) in inverses.iter().enumerate() {
        let orig_idx = doc.arena.id_to_idx(&inv.cid);
        let current_cid = resolver.remap_container(&inv.cid);
        let current_idx = doc.arena.id_to_idx(current_cid);
        if orig_idx.is_none() && current_idx.is_none() {
            continue;
        }
        let after: FxHashMap<CompactIdLp, (IdLp, IdLp)> = inv
            .pair
            .after
            .iter()
            .map(|e| (e.id, (e.value_id, e.position)))
            .collect();
        for (i, e) in inv.pair.before.iter().enumerate() {
            if !inv.pair.is_target(e.id) {
                continue;
            }
            let after_entry = after.get(&e.id);
            if let Some(idx) = orig_idx {
                if after_entry.map(|(v, _)| *v) != Some(e.value_id) {
                    sets.push((n, i, scan.want(Target::ListValue(idx, e.id))));
                }
            }
            if let (Some(idx), Some(&(_, after_pos))) = (current_idx, after_entry) {
                if after_pos != e.position {
                    let resolved_id = resolver.resolve(&inv.cid, e.id);
                    let slot = scan.want(Target::ListPosition(idx, resolved_id));
                    let alt_slot =
                        (resolved_id != e.id).then(|| scan.want(Target::ListPosition(idx, e.id)));
                    moves.push((n, i, slot, alt_slot));
                }
            }
        }
    }
    WantedListOps { sets, moves }
}

/// Apply losing concurrent `Set`s and `Move`s found by [`LoserScan::run`].
/// A losing concurrent `Set` that outranks the value a span started from
/// replaces it. A losing concurrent `Move` that outranks the position a span
/// started from is stored in `inv.losing_moves` so [`resolve_losing_moves`]
/// anchors the element there instead of `before`.
///
/// Returns the losing values that are child containers: the plan's `Set` (or
/// recreating `Place`) makes a new child for each, and the caller appends
/// their contents (`ownership::append_copies`).
pub(crate) fn take_losing_list_ops(
    inverses: &mut [Inverse],
    wanted: WantedListOps,
    found: &[Loser],
) -> Vec<ContainerID> {
    let mut copies = Vec::new();
    for (n, i, slot) in wanted.sets {
        let Some((id, Some(value))) = &found[slot] else {
            continue;
        };
        let e = &mut inverses[n].pair.before[i];
        if e.value_id > *id {
            continue;
        }
        if let LoroValue::Container(child) = value {
            copies.push(child.clone());
        }
        e.value = value.clone();
        e.value_id = *id;
    }
    for (n, i, slot, alt_slot) in wanted.moves {
        let best = [Some(slot), alt_slot]
            .into_iter()
            .flatten()
            .filter_map(|s| found[s].as_ref().map(|(id, _)| *id))
            .max();
        let Some(move_idlp) = best else {
            continue;
        };
        let inv = &mut inverses[n];
        let e = &inv.pair.before[i];
        if move_idlp > e.position {
            inv.losing_moves.insert(e.id, move_idlp);
        }
    }
    copies
}

// The ordered model contains only affected elements and their anchors. Relative
// keys avoid shifting the rest of the list while planning each identity edit.
struct Model {
    order: OrderedMap<FractionalIndex, Element>,
    keys: FxHashMap<CompactIdLp, FractionalIndex>,
}

impl Model {
    fn new(elements: &[Element]) -> Self {
        #[cfg(test)]
        CAPTURE_STATS.with(|stats| {
            let (n, model) = stats.get();
            stats.set((n, model.max(elements.len())));
        });
        let keys = FractionalIndex::generate_n_evenly(None, None, elements.len()).unwrap();
        let order: OrderedMap<_, _> = keys.into_iter().zip(elements.iter().cloned()).collect();
        let keys = order.iter().map(|(key, e)| (e.id, key.clone())).collect();
        Self { order, keys }
    }

    fn remove(&mut self, id: CompactIdLp) -> Option<Element> {
        let key = self.keys.remove(&id)?;
        Some(self.order.remove(&key).expect("undo model element missing"))
    }

    fn place(&mut self, element: Element, left: Option<CompactIdLp>, right: Option<CompactIdLp>) {
        let (lower, upper) = if let Some(key) = left.and_then(|id| self.keys.get(&id)) {
            let next = self
                .order
                .range((Bound::Excluded(key), Bound::Unbounded))
                .next();
            (Some(key), next.map(|(key, _)| key))
        } else if let Some(key) = right.and_then(|id| self.keys.get(&id)) {
            let prev = self.order.range(..key).next_back();
            (prev.map(|(key, _)| key), Some(key))
        } else {
            (None, self.order.first_key_value().map(|(key, _)| key))
        };
        let key = FractionalIndex::new(lower, upper).unwrap();
        assert!(self.keys.insert(element.id, key.clone()).is_none());
        assert!(self.order.insert(key, element).is_none());
    }

    fn undo(
        &mut self,
        resolver: StepResolver<'_>,
        inverse_idx: usize,
        inverse: &Inverse,
        output: &mut NativeOutput,
        rule: &Ownership,
        fallback_moves: &FxHashMap<(usize, CompactIdLp), FallbackMove>,
    ) {
        let pair = &inverse.pair;
        let before: FxHashMap<_, _> = pair.before.iter().map(|e| (e.id, e)).collect();
        let after: FxHashMap<_, _> = pair.after.iter().map(|e| (e.id, e)).collect();
        for e in &pair.after {
            if pair.is_target(e.id) && !before.contains_key(&e.id) {
                let id = resolver.resolve(&inverse.cid, e.id);
                if let Some(removed) = self.remove(id) {
                    if let LoroValue::Container(cid) = removed.value {
                        output.preflight.removes.insert(cid);
                    }
                    output.edits.push(Edit::Delete(id));
                }
            }
        }

        let should_place = |keys: &FxHashMap<CompactIdLp, FractionalIndex>,
                            order: &OrderedMap<FractionalIndex, Element>,
                            e: &Element,
                            id: CompactIdLp| match after.get(&e.id) {
            None => !keys.contains_key(&id),
            Some(other) => {
                e.position != other.position
                    && keys
                        .get(&id)
                        .is_some_and(|key| rule.owns_position(order[key].position))
            }
        };

        let repositioned: FxHashSet<_> = pair
            .before
            .iter()
            .filter(|e| pair.is_target(e.id))
            .filter_map(|e| {
                let id = resolver.resolve(&inverse.cid, e.id);
                should_place(&self.keys, &self.order, e, id).then_some(id)
            })
            .collect();
        // A future move is not a stable right anchor. Already placed elements
        // can anchor the next edit on the left, including restored runs.
        let mut right = vec![None; pair.before.len()];
        let mut next = None;
        for (i, e) in pair.before.iter().enumerate().rev() {
            right[i] = next;
            let id = resolver.resolve(&inverse.cid, e.id);
            if !repositioned.contains(&id) && self.keys.contains_key(&id) {
                next = Some(id);
            }
        }
        let mut left = None;
        for (i, e) in pair.before.iter().enumerate() {
            let id = resolver.resolve(&inverse.cid, e.id);
            if !pair.is_target(e.id) {
                if self.keys.contains_key(&id) {
                    left = Some(id);
                }
                continue;
            }
            // Classify this original identity independently: several old ids
            // may now resolve to one replacement. Another entry's placement
            // must not turn a missing move into a restoration.
            if should_place(&self.keys, &self.order, e, id) {
                let insert = (!after.contains_key(&e.id)).then(|| resolver.remap_value(&e.value));
                let (place_left, place_right, restored_position) = insert
                    .is_none()
                    .then(|| fallback_moves.get(&(inverse_idx, e.id)))
                    .flatten()
                    .map_or((left, right[i], e.position), |fb| {
                        (fb.left, fb.right, fb.position)
                    });
                let mut element = match (self.remove(id), insert.as_ref()) {
                    (Some(element), _) => element,
                    (None, Some(value)) => Element {
                        id,
                        value: value.clone(),
                        ..e.clone()
                    },
                    // An original id and its undo-created replacement can
                    // coexist after a concurrent move revives the original.
                    // Their aliases may coincide; an absent move/set target
                    // still must not be recreated.
                    (None, None) => continue,
                };
                element.position = restored_position;
                if let Some(LoroValue::Container(cid)) = &insert {
                    output.preflight.creates.insert(cid.clone());
                }
                self.place(element, place_left, place_right);
                output.edits.push(Edit::Place {
                    id,
                    insert,
                    left: place_left,
                    right: place_right,
                    value_id: e.value_id,
                    position: restored_position,
                });
            }
            if let Some(other) = after.get(&e.id) {
                if e.value_id != other.value_id {
                    if let Some(key) = self.keys.get(&id) {
                        let element = self.order.get_mut(key).unwrap();
                        // Only a value this step wrote and that is still in
                        // effect is undone; another peer's later set stays.
                        if rule.owns_value(element.value_id) {
                            let value = resolver.remap_value(&e.value);
                            if value != element.value {
                                if let LoroValue::Container(cid) = &element.value {
                                    output.preflight.removes.insert(cid.clone());
                                }
                                if let LoroValue::Container(cid) = &value {
                                    output.preflight.creates.insert(cid.clone());
                                }
                            }
                            element.value = value;
                            element.value_id = e.value_id;
                            output
                                .edits
                                .push(Edit::Set(id, element.value.clone(), e.value_id));
                        }
                    }
                }
            }
            if self.keys.contains_key(&id) {
                left = Some(id);
            }
        }
    }
}

/// Replace only lists that keep the same container lifetime. Parent-driven
/// recreation still uses the existing full-child diff and container remapping.
///
/// How a movable list follows the undo invariant (context/undo-log.md, "Which
/// ops an undo may revert"): each element the step touched is followed by id
/// through the step's inverses (`Model::undo`), and for each one
/// - its value is set back only if `rule` owns its `value_id`, and its
///   position only if `rule` owns its `pos`; an element whose value or
///   position another peer's op decides now is left as it is;
/// - an element another peer deleted is not recreated by undoing a move or a
///   set of it; only the undo of this peer's own removal recreates one;
/// - what is set back is the value/position from before the step, or another
///   peer's concurrent `Set`/move that lost to the step
///   ([`take_losing_list_ops`]);
/// - each op the plan writes is recorded as restoring the op it puts back
///   ([`Plan::apply_native`], `Transaction::with_restores`).
pub(crate) fn prepare(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    inverses: Vec<Inverse>,
    revivals: Revivals,
    containers: &FxHashMap<ContainerID, ContainerID>,
    remapped: &ElementRemap,
    rule: &Ownership,
) -> FxHashMap<ContainerID, Plan> {
    let step = &rule.step;
    let resolver = StepResolver {
        doc,
        step,
        containers,
        remapped,
    };
    let mut grouped: FxHashMap<ContainerID, Vec<Inverse>> = FxHashMap::default();
    for inverse in inverses.into_iter().rev() {
        grouped
            .entry(inverse.cid.clone())
            .or_default()
            .push(inverse);
    }
    let mut plans = FxHashMap::default();
    let empty_fallbacks = FxHashMap::default();
    for (cid, (span_index, source)) in revivals {
        let old_cid = resolver.remap_container(&cid).clone();
        let mut elements = source.elements;
        for e in &mut elements {
            e.id = resolver.resolve(&cid, e.id);
            e.value = resolver.remap_value(&e.value);
        }
        let mut model = Model::new(&elements);
        if let Some(inverses) = grouped.get(&cid) {
            for (inverse_idx, inverse) in inverses
                .iter()
                .enumerate()
                .filter(|(_, i)| i.span_index < span_index)
            {
                model.undo(
                    resolver,
                    inverse_idx,
                    inverse,
                    &mut NativeOutput::default(),
                    rule,
                    &empty_fallbacks,
                );
            }
        }
        plans.insert(
            cid,
            Plan {
                kind: PlanKind::Recreated {
                    old_cid,
                    target: model.order.into_values().collect(),
                },
                step: *step,
            },
        );
    }
    for (cid, inverses) in grouped {
        let current_id = resolver.remap_container(&cid).clone();
        let mut current = if inverses.iter().any(|i| i.pair.full) {
            Snapshot::capture(doc, &current_id)
        } else {
            let ids: FxHashSet<_> = inverses
                .iter()
                .flat_map(|i| i.pair.before.iter().chain(&i.pair.after))
                .map(|e| resolver.resolve(&cid, e.id))
                .collect();
            Snapshot::capture_ids(doc, &current_id, &ids)
        };
        if !current.alive
            || inverses
                .iter()
                .any(|i| !i.pair.before_alive || !i.pair.after_alive)
        {
            continue;
        }
        // A parent clone normally installs aliases from its full-state source.
        // If that source could not be aligned, retain the previous positional
        // path rather than treating every recreated element as remotely deleted.
        if current_id != cid {
            let current_ids: FxHashSet<_> = current.elements.iter().map(|e| e.id).collect();
            if inverses
                .iter()
                .flat_map(|i| &i.pair.after)
                .any(|e| resolver.resolve(&cid, e.id) == e.id && !current_ids.contains(&e.id))
            {
                continue;
            }
        }
        let fallback_moves =
            resolve_losing_moves(resolver, &current_id, &inverses, &mut current, rule);
        let mut model = Model::new(&current.elements);
        let mut output = NativeOutput::default();
        for (inverse_idx, inverse) in inverses.iter().enumerate() {
            model.undo(
                resolver,
                inverse_idx,
                inverse,
                &mut output,
                rule,
                &fallback_moves,
            );
        }
        // This private entry advertises possible child creations to the batch
        // preflight. Positions/removals come from NativePreflight, and actual
        // application uses only the identity edits under the transaction lock.
        let delta = DeltaRopeBuilder::new().insert_many(
            output
                .preflight
                .creates
                .iter()
                .cloned()
                .map(|cid| ValueOrHandler::Value(LoroValue::Container(cid))),
            ListDeltaMeta::default(),
        );
        diff.upsert(cid.clone(), Diff::List(delta.build()));
        plans.insert(
            cid,
            Plan {
                kind: PlanKind::Native(output),
                step: *step,
            },
        );
    }
    plans
}

impl Plan {
    pub(crate) fn is_native(&self) -> bool {
        matches!(self.kind, PlanKind::Native(_))
    }

    /// Applying the plan writes no op: an identity plan with no edit. (The
    /// anchors of an edit say where it goes, not whether there is one, so
    /// this holds for a plan prepared before `complete_anchors`.)
    pub(crate) fn writes_nothing(&self) -> bool {
        match &self.kind {
            PlanKind::Native(out) => out.edits.is_empty() && out.preflight.creates.is_empty(),
            PlanKind::Recreated { .. } => false,
        }
    }

    pub(crate) fn preflight(&self) -> Option<&NativePreflight> {
        match &self.kind {
            PlanKind::Native(out) => Some(&out.preflight),
            _ => None,
        }
    }

    pub(crate) fn apply_with_txn(
        self,
        list: &MovableListHandler,
        txn: &mut Transaction,
        containers: &mut FxHashMap<ContainerID, ContainerID>,
        remapped: &mut ElementRemap,
    ) -> LoroResult<()> {
        let PlanKind::Native(out) = self.kind else {
            return Err(LoroError::TransactionError(
                "expected native MovableList undo plan".into(),
            ));
        };
        Self::apply_native(out.edits, list, txn, containers, remapped, self.step)
    }

    pub(crate) fn apply(
        self,
        list: &MovableListHandler,
        diff: Diff,
        containers: &mut FxHashMap<ContainerID, ContainerID>,
        remapped: &mut ElementRemap,
    ) -> LoroResult<()> {
        let step = self.step;
        match self.kind {
            PlanKind::Recreated { old_cid, target } => {
                Handler::MovableList(list.clone()).apply_diff(
                    diff,
                    containers,
                    &mut Default::default(),
                    None,
                )?;
                let current = list.with_state(|s| {
                    let state = s.as_movable_list_state().unwrap();
                    Ok(state
                        .iter_with_last_move_id_and_elem_id()
                        .map(|(_, id, value)| {
                            let elem = &state.elements()[&id];
                            (id, value.clone(), elem.value_id, elem.pos)
                        })
                        .collect::<Vec<_>>())
                })?;
                if current.len() == target.len()
                    && current
                        .iter()
                        .zip(&target)
                        .all(|((_, value, _, _), e)| *value == remap_value(&e.value, containers))
                {
                    let doc = attached_doc(list)?;
                    let list_idx = doc.arena.id_to_idx(&list.id());
                    let mut restored = Vec::new();
                    for ((new_id, _, written_val, written_pos), e) in
                        current.into_iter().zip(target)
                    {
                        let old_id = remapped.resolve_in(&doc, &step, &old_cid, containers, e.id);
                        if old_id != new_id {
                            remapped.insert(old_cid.clone(), old_id, new_id);
                            // A recreated element's value and position are this
                            // step's writes. They were written through the diff,
                            // so their ids are read back here.
                            restored.push((
                                written_val,
                                list_idx,
                                Restores::copied_value(Some(e.value_id)),
                            ));
                            restored.push((
                                written_pos,
                                list_idx,
                                Restores::copied_position(Some(e.position)),
                            ));
                        }
                    }
                    doc.push_undo_restores(restored);
                }
                Ok(())
            }
            PlanKind::Native(_) => Err(LoroError::TransactionError(
                "MovableList identity undo requires the transaction guard".into(),
            )),
        }
    }

    fn apply_native(
        edits: Vec<Edit>,
        list: &MovableListHandler,
        txn: &mut Transaction,
        containers: &mut FxHashMap<ContainerID, ContainerID>,
        remapped: &mut ElementRemap,
        step: StepOps,
    ) -> LoroResult<()> {
        let list_cid = list.id();
        let doc = attached_doc(list)?;
        let index = |id: CompactIdLp,
                     remapped: &ElementRemap,
                     containers: &FxHashMap<ContainerID, ContainerID>| {
            let id = remapped.resolve_in(&doc, &step, &list_cid, containers, id);
            list.with_state(|s| Ok(live_index_of_elem(s.as_movable_list_state().unwrap(), id)))
        };
        let missing =
            || LoroError::NotFoundError("MovableList undo element or anchor disappeared".into());
        for edit in edits {
            match edit {
                Edit::Delete(id) => list.delete_with_txn(
                    txn,
                    index(id, remapped, containers)?.ok_or_else(missing)?,
                    1,
                )?,
                Edit::Place {
                    id,
                    insert,
                    left,
                    right,
                    value_id,
                    position,
                } => {
                    let gap = if let Some(left) = left {
                        index(left, remapped, containers)?.ok_or_else(missing)? + 1
                    } else if let Some(right) = right {
                        index(right, remapped, containers)?.ok_or_else(missing)?
                    } else {
                        0
                    };
                    if let Some(value) = insert {
                        if index(id, remapped, containers)?.is_some() {
                            return Err(LoroError::TransactionError(
                                "MovableList undo element already restored".into(),
                            ));
                        }
                        // The insert is the new element's value and position.
                        let restores = Restores::copied(value_id, position);
                        let value = remap_value(&value, containers);
                        txn.with_restores(restores, |txn| match value {
                            LoroValue::Container(cid) => {
                                let child = list.insert_container_with_txn(
                                    txn,
                                    gap,
                                    Handler::new_unattached(cid.container_type())?,
                                )?;
                                containers.insert(cid, child.id());
                                Ok(())
                            }
                            value => list.insert_with_txn(txn, gap, value),
                        })?;
                        let new_id = list.with_state(|s| {
                            s.as_movable_list_state()
                                .unwrap()
                                .get_elem_id_at(gap, IndexType::ForUser)
                                .ok_or_else(missing)
                        })?;
                        let old_id = remapped.resolve_in(&doc, &step, &list_cid, containers, id);
                        remapped.insert(list_cid.clone(), old_id, new_id);
                    } else {
                        let resolved_id =
                            remapped.resolve_in(&doc, &step, &list_cid, containers, id);
                        let from = list
                            .with_state(|s| {
                                Ok(live_index_of_elem(
                                    s.as_movable_list_state().unwrap(),
                                    resolved_id,
                                ))
                            })?
                            .ok_or_else(missing)?;
                        txn.with_restores(
                            Restores::movable_position(Some(position), resolved_id),
                            |txn| list.move_with_txn(txn, from, gap - usize::from(from < gap)),
                        )?;
                    }
                }
                Edit::Set(id, value, restored) => {
                    let resolved_id = remapped.resolve_in(&doc, &step, &list_cid, containers, id);
                    let index = list
                        .with_state(|s| {
                            Ok(live_index_of_elem(
                                s.as_movable_list_state().unwrap(),
                                resolved_id,
                            ))
                        })?
                        .ok_or_else(missing)?;
                    let value = remap_value(&value, containers);
                    txn.with_restores(
                        Restores::movable_value(Some(restored), resolved_id),
                        |txn| match value {
                            LoroValue::Container(cid) => {
                                if list.get(index) != Some(LoroValue::Container(cid.clone())) {
                                    let child = list.set_container_with_txn(
                                        txn,
                                        index,
                                        Handler::new_unattached(cid.container_type())?,
                                    )?;
                                    containers.insert(cid, child.id());
                                }
                                Ok(())
                            }
                            value => list.set_with_txn(txn, index, value),
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn attached_doc(list: &MovableListHandler) -> LoroResult<LoroDoc> {
    list.doc().ok_or_else(|| {
        LoroError::TransactionError("MovableList undo needs an attached list".into())
    })
}

#[cfg(test)]
thread_local! {
    static CAPTURE_STATS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn note_captured(delta: usize) {
    CAPTURE_STATS.with(|stats| {
        let (n, model) = stats.get();
        stats.set((n + delta, model));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_edits_keep_snapshot_and_model_sizes_bounded() {
        for (n, remove) in [
            (1_000, false),
            (10_000, false),
            (1_000, true),
            (10_000, true),
        ] {
            let doc = LoroDoc::new_auto_commit();
            let list = doc.get_movable_list("list");
            for i in 0..n {
                list.push(i.into()).unwrap();
            }
            doc.commit_then_renew();
            let undo = crate::UndoManager::new(&doc);
            if remove {
                list.delete(0, 1).unwrap();
            } else {
                list.mov(0, n as usize - 1).unwrap();
            }
            doc.commit_then_renew();
            CAPTURE_STATS.with(|stats| stats.set((0, 0)));
            assert!(undo.undo().unwrap());
            let (captured, model) = CAPTURE_STATS.with(|stats| stats.get());
            assert!(
                captured <= 12,
                "captured {captured} elements for list length {n}"
            );
            assert!(model <= 3, "model has {model} elements for list length {n}");
        }
    }
}
