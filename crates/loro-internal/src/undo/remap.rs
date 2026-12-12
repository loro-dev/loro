//! Containers that earlier undo/redo steps recreated under a new id
//! (`original -> copy`), as a later step sees them. See
//! context/movable-list-apply-diff.md, "Remaps are followed lazily".
//!
//! A step follows `original -> copy` only if all of these hold
//! (`ContainerView::follows`):
//!
//! - the original is dead now;
//! - the copy was made after the step's own ops;
//! - the copy sits where the original's holder leads: in the same container,
//!   or at a hop in the holder's copy chain that the step follows.
//!
//! Why: a remote edit can bring an original back (a concurrent move revives a
//! movable-list element and its child, a tree node returns with everything
//! below it). The original and the copy then both live, and a step that names
//! the original means the original. A step recorded after the copy was made
//! saw the original alive again, so it means the original even when that has
//! been deleted since. Nothing watches for revivals: the entries stay as they
//! are, and each step decides against the state it starts from
//! ([`ContainerView`]; for list elements, `movable_list::ElementRemap::resolve`).
//!
//! A step that follows a copy is rebased over the changes its undo stack
//! recorded for the container it writes: the edits included in the copy,
//! then the copy's ([`copy_recorded_changes`],
//! [`ContainerView::later_as_the_step_meets_it`]). What reached the document
//! state without an event (an import while the document was detached) is
//! read from history and added to the stacks before the next step
//! (`UndoManager::catch_up`), so it is included too.

use loro_common::FxHashMap;
use loro_common::{ContainerID, HasIdSpan, IdSpan};

use super::DiffBatch;
use crate::{
    delta::TreeExternalDiff, event::Diff, handler::ValueOrHandler, state::DocState, LoroDoc,
    TreeParentId,
};

/// Whether `cid` is deleted. Asked without the dead-container cache: a step
/// is also tried out without being applied (`undo::dead_steps`), and that must
/// not change what the document holds.
pub(super) fn is_dead(state: &mut DocState, cid: &ContainerID) -> bool {
    match state.arena.id_to_idx(cid) {
        Some(idx) => state.is_deleted_uncached(idx),
        None => !state.get_reachable(cid),
    }
}

/// `id` as the step of `span` means it, through `remap`. For a single lookup
/// outside a step (a cursor's container).
pub(crate) fn resolve_live(
    doc: &LoroDoc,
    remap: &FxHashMap<ContainerID, ContainerID>,
    span: IdSpan,
    id: &ContainerID,
) -> ContainerID {
    if !remap.contains_key(id) {
        return id.clone();
    }
    let mut view = ContainerView::new(remap, span);
    view.cover(&mut doc.state.lock(), id);
    resolve(&view.map, id).clone()
}

/// `id` through `remap`, a step's [`ContainerView::map`]: the container an
/// earlier undo recreated in its place, if the step follows it there.
pub(crate) fn resolve<'a>(
    remap: &'a FxHashMap<ContainerID, ContainerID>,
    mut id: &'a ContainerID,
) -> &'a ContainerID {
    while let Some(next) = remap.get(id) {
        id = next;
    }
    id
}

/// A step made `copies` (`original -> copy`): in `recorded`, the changes an
/// undo stack row recorded, the copy inherits the original's changes up
/// to removal. Later edits to a hidden movable-list original are excluded;
/// what is recorded for the copy later composes onto it. The original keeps
/// its entry, for a step that means the original once it is alive again.
pub(crate) fn copy_recorded_changes(
    copies: &[(ContainerID, ContainerID)],
    recorded: &mut DiffBatch,
) {
    for (original, copy) in copies {
        if recorded.cid_to_events.contains_key(copy) {
            continue;
        }
        if let Some(diff) = recorded.changes_for_copy(original) {
            recorded.upsert(copy.clone(), diff.clone());
        }
    }
}

/// One step's container remap: the stored entries it follows, then the ones
/// it adds itself.
///
/// The step's code and `apply_diff` read `map` as a plain remap. Liveness is
/// decided once per id, before the step writes anything, so a container the
/// step itself deletes or brings back does not change where its entries go
/// halfway. An entry the step adds is always followed: the batch that
/// recreated a container must reach the copy. The stored remap is only
/// written when the step succeeds ([`Self::into_entries`]).
pub(crate) struct ContainerView<'a> {
    stored: &'a FxHashMap<ContainerID, ContainerID>,
    /// The step's ops.
    span: IdSpan,
    pub(crate) map: FxHashMap<ContainerID, ContainerID>,
}

impl<'a> ContainerView<'a> {
    pub(crate) fn new(stored: &'a FxHashMap<ContainerID, ContainerID>, span: IdSpan) -> Self {
        Self {
            stored,
            span,
            map: FxHashMap::default(),
        }
    }

    /// No earlier step recreated anything: every lookup is the id itself.
    pub(crate) fn follows_nothing(&self) -> bool {
        self.stored.is_empty()
    }

    pub(crate) fn needs_resolution(&self, later: Option<&DiffBatch>) -> bool {
        !self.follows_nothing() || later.is_some_and(|d| d.before_hidden.is_some())
    }

    /// Follow `id`'s stored chain as far as the step does.
    pub(crate) fn cover(&mut self, state: &mut DocState, id: &ContainerID) {
        if !self.stored.contains_key(id) || self.map.contains_key(id) {
            return;
        }
        // Holders first, outermost first ([`Self::follows`] reads where they
        // lead). A loop, not recursion: containers can nest deeply.
        let mut pending = vec![id.clone()];
        while let Some(holder) = self.undecided_holder(state, pending.last().unwrap()) {
            pending.push(holder);
        }
        while let Some(id) = pending.pop() {
            let mut cur = &id;
            while let Some(next) = self.stored.get(cur) {
                if self.map.contains_key(cur) || !self.follows(state, cur, next) {
                    break;
                }
                self.map.insert(cur.clone(), next.clone());
                cur = next;
            }
        }
    }

    /// The container that holds `id`, if it has a stored entry this view has
    /// not followed (yet).
    fn undecided_holder(&self, state: &DocState, id: &ContainerID) -> Option<ContainerID> {
        let arena = &state.arena;
        let holder = arena.idx_to_id(arena.get_parent(arena.id_to_idx(id)?)?)?;
        (self.stored.contains_key(&holder) && !self.map.contains_key(&holder)).then_some(holder)
    }

    /// Whether the step follows `original -> copy`:
    ///
    /// - the copy was made after the step's ops (a local container's id is
    ///   its creating op's; a mergeable copy has a derived id and no age);
    /// - the original is dead;
    /// - the copy sits where the original's holder leads: in the same
    ///   container, or at a hop in the holder's copy chain that this view
    ///   follows. When a container is copied, so is everything below it. If
    ///   the container itself came back, the copies below belong to its copy: a tree node
    ///   that a peer deletes in the revived tree is dead, but its copy is a
    ///   node of the other tree
    ///   (`undo_of_an_old_tree_move_after_the_original_tree_was_revived`).
    fn follows(&self, state: &mut DocState, original: &ContainerID, copy: &ContainerID) -> bool {
        let newer = match copy {
            ContainerID::Normal { peer, counter, .. } => {
                *peer == self.span.peer && *counter > self.span.id_last().counter
            }
            ContainerID::Root { .. } => true,
        };
        newer && is_dead(state, original) && self.holder_leads_to(state, original, copy)
    }

    fn holder_leads_to(
        &self,
        state: &DocState,
        original: &ContainerID,
        copy: &ContainerID,
    ) -> bool {
        let arena = &state.arena;
        let holder = |id| arena.get_parent(arena.id_to_idx(id)?);
        // An unknown holder (not loaded, or a root) decides nothing.
        let (Some(of_original), Some(of_copy)) = (holder(original), holder(copy)) else {
            return true;
        };
        if of_original == of_copy {
            return true;
        }
        let (Some(original_holder), Some(copy_holder)) =
            (arena.idx_to_id(of_original), arena.idx_to_id(of_copy))
        else {
            return false;
        };
        let mut holder = &original_holder;
        // Match each child copy to a holder the view followed, not
        // just to the final holder. With A -> B -> C for both the child
        // and holder, the child's A -> B is valid even though B is dead.
        while let Some(next) = self.map.get(holder) {
            if next == &copy_holder {
                return true;
            }
            holder = next;
        }
        false
    }

    /// [`Self::cover`] for every container `diff` names: its entries, the
    /// child containers in their values, and the tree nodes it places.
    pub(crate) fn cover_diff(&mut self, doc: &LoroDoc, diff: &DiffBatch) {
        if self.stored.is_empty() {
            return;
        }
        let mut state = doc.state.lock();
        let state = &mut *state;
        let value = |this: &mut Self, state: &mut DocState, v: &ValueOrHandler| {
            if let Some(cid) = v.container_id() {
                this.cover(state, &cid);
            }
        };
        for (cid, d) in diff.cid_to_events.iter() {
            self.cover(state, cid);
            match d {
                Diff::Map(map) => {
                    for v in map.updated.values().filter_map(|v| v.value.as_ref()) {
                        value(self, state, v);
                    }
                }
                Diff::List(delta) => {
                    for item in delta.iter() {
                        if let loro_delta::DeltaItem::Replace { value: values, .. } = item {
                            for v in values.iter() {
                                value(self, state, v);
                            }
                        }
                    }
                }
                Diff::Tree(tree) => {
                    for item in tree.iter() {
                        self.cover(state, &item.target.associated_meta_container());
                        if let TreeExternalDiff::Create { parent, .. }
                        | TreeExternalDiff::Move { parent, .. } = &item.action
                        {
                            if let TreeParentId::Node(p) = parent {
                                self.cover(state, &p.associated_meta_container());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The containers of `inverse` that the step follows to a copy, with the
    /// copy.
    pub(crate) fn followed(&self, inverse: &DiffBatch) -> Vec<(ContainerID, ContainerID)> {
        if self.map.is_empty() {
            return Vec::new();
        }
        inverse
            .cid_to_events
            .keys()
            .filter_map(|cid| {
                let copy = resolve(&self.map, cid);
                (copy != cid).then(|| (cid.clone(), copy.clone()))
            })
            .collect()
    }

    /// `later`, the changes the stack recorded after the step, as the step's
    /// inverse meets them. The inverse names originals, and both diffs are keyed by
    /// container. For a container the step follows to a copy (`followed`),
    /// what counts is `later`'s entry for the copy: it holds what happened to
    /// the original up to removal ([`copy_recorded_changes`]) and to the
    /// copy since. Changes to a revived original belong to that original
    /// alone. An inverse that builds a new child must use that same
    /// prefix too, or a write to the hidden original can drop a key
    /// from the full map being copied.
    pub(crate) fn later_as_the_step_meets_it(
        &self,
        doc: &LoroDoc,
        inverse: &DiffBatch,
        later: &DiffBatch,
    ) -> Option<DiffBatch> {
        let mut result = None;
        // Only inspect targets of this step. A remote move may already have
        // revived an original since the stack row containing its edits closed.
        for id in &inverse.order {
            let target = resolve(&self.map, id);
            let copying = later
                .before_hidden
                .as_ref()
                .is_some_and(|map| map.contains_key(target))
                && doc.arena.id_to_idx(target).is_some_and(|idx| {
                    doc.state.lock().recovery(idx) == crate::state::Recovery::Movable
                });
            let changes = if copying {
                later.changes_for_copy(target)
            } else if target != id {
                later.cid_to_events.get(target)
            } else {
                continue;
            };
            let batch = result.get_or_insert_with(|| later.clone());
            match changes {
                Some(diff) => batch.upsert(id.clone(), diff.clone()),
                None => {
                    batch.cid_to_events.remove(id);
                }
            }
        }
        if let Some(batch) = &mut result {
            batch
                .order
                .retain(|id| batch.cid_to_events.contains_key(id));
        }
        result
    }

    /// `inverse` keyed by the containers the step wrote: for rebasing the
    /// changes recorded on those containers over the step.
    pub(crate) fn onto_copies(followed: &[(ContainerID, ContainerID)], inverse: &mut DiffBatch) {
        for (original, copy) in followed {
            if inverse.cid_to_events.contains_key(copy) {
                continue;
            }
            if let Some(diff) = inverse.cid_to_events.remove(original) {
                inverse.cid_to_events.insert(copy.clone(), diff);
                for id in inverse.order.iter_mut().filter(|id| *id == original) {
                    *id = copy.clone();
                }
            }
        }
    }

    /// The entries to keep after the step succeeded.
    pub(crate) fn into_entries(self) -> FxHashMap<ContainerID, ContainerID> {
        self.map
    }
}
