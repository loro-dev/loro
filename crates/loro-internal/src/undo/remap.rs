//! Containers that earlier undo/redo steps recreated under a new id
//! (`original -> copy`), as a later step sees them.
//!
//! A step follows an entry only while the original is dead, and only if the
//! copy was made after the step's own ops ([`follows`]). A remote edit can
//! bring an original back (a concurrent move revives a movable-list element
//! and its child, a tree node returns with everything below it); the original
//! and the copy then both live, and a step that names the original means the
//! original. A step recorded after the copy was made saw the original alive
//! again, so it means the original even when that has been deleted since.
//! Nothing watches for revivals: the entries stay as they are and each step
//! decides, against the state it starts from, which ones it follows
//! ([`ContainerView`]; for elements, `movable_list::ElementRemap::resolve`).
//! See context/movable-list-apply-diff.md, "Remaps are followed lazily".

use loro_common::{ContainerID, HasIdSpan, IdSpan};
use rustc_hash::FxHashMap;

use super::DiffBatch;
use crate::{
    delta::TreeExternalDiff, event::Diff, handler::ValueOrHandler, state::DocState, LoroDoc,
    LoroValue, TreeParentId,
};

/// Whether `cid` is deleted, by the cached check when the container is
/// registered.
pub(crate) fn is_dead(state: &mut DocState, cid: &ContainerID) -> bool {
    match state.arena.id_to_idx(cid) {
        Some(idx) => state.is_deleted(idx),
        None => !state.get_reachable(cid),
    }
}

/// Whether the step of `span` follows `original -> copy`: the copy was made
/// after the step's ops (a local container's id is its creating op's), and
/// the original is dead. A mergeable copy has a derived id and no age.
fn follows(state: &mut DocState, span: IdSpan, original: &ContainerID, copy: &ContainerID) -> bool {
    let newer = match copy {
        ContainerID::Normal { peer, counter, .. } => {
            *peer == span.peer && *counter > span.id_last().counter
        }
        ContainerID::Root { .. } => true,
    };
    newer && is_dead(state, original)
}

/// `id` as the step of `span` means it, through `remap`. For a single lookup
/// outside a step (a cursor's container).
pub(crate) fn resolve_live<'a>(
    doc: &LoroDoc,
    remap: &'a FxHashMap<ContainerID, ContainerID>,
    span: IdSpan,
    mut id: &'a ContainerID,
) -> &'a ContainerID {
    while let Some(next) = remap.get(id) {
        if !follows(&mut doc.state.lock(), span, id, next) {
            break;
        }
        id = next;
    }
    id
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

    /// Follow `id`'s stored chain as far as the step does.
    pub(crate) fn cover(&mut self, state: &mut DocState, id: &ContainerID) {
        let mut cur = id;
        while let Some(next) = self.stored.get(cur) {
            if self.map.contains_key(cur) || !follows(state, self.span, cur, next) {
                break;
            }
            self.map.insert(cur.clone(), next.clone());
            cur = next;
        }
    }

    /// [`Self::cover`] for every container `diff` names: its entries, the
    /// child containers in their values, and the tree nodes it places.
    pub(crate) fn cover_diff(&mut self, doc: &LoroDoc, diff: &DiffBatch) {
        if self.stored.is_empty() {
            return;
        }
        let mut state = doc.state.lock();
        let state = &mut *state;
        let value = |this: &mut Self, state: &mut DocState, v: &ValueOrHandler| match v {
            ValueOrHandler::Value(LoroValue::Container(c)) => this.cover(state, c),
            ValueOrHandler::Handler(h) => this.cover(state, &h.id()),
            ValueOrHandler::Value(_) => {}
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

    /// The entries to keep after the step succeeded.
    pub(crate) fn into_entries(self) -> FxHashMap<ContainerID, ContainerID> {
        self.map
    }
}
