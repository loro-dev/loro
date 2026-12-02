//! Undo/redo steps that lost all effect to remote changes are removed from
//! the stacks when those changes arrive. See context/undo-history-boundaries.md,
//! "Dead steps are dropped".
//!
//! **Invariant:** each `undo()`/`redo()` call performs one step that still
//! has an effect; steps that lost all effect to remote changes are removed
//! from the stacks when those changes arrive. So `can_undo()`/`can_redo()`
//! say whether a call would change the document.
//!
//! "No effect" is the rule of [`super::ownership`] (context/undo-log.md,
//! "Which ops an undo may revert"): a step is *dead* when, rebased over the
//! changes recorded after it, nothing in it is still this peer's op in effect
//! that undo would change. All the text it inserted was deleted by others,
//! every map key it wrote is won by another peer, the node or element it
//! moved was deleted or moved again by another peer, its container is gone
//! for good.
//!
//! **Hidden is not gone.** A container that a map or a list no longer holds
//! never comes back (`Presence::Gone`), and a step inside it is dead. A
//! container that is only hidden can come back with its own id: below a
//! deleted tree node or movable-list element (a concurrent move revives it),
//! or below a mergeable map whose marker was removed (another peer ensures it
//! again). A step inside one is kept, although undoing it right now would
//! write nothing (`DocState::presence`, context/dead-container-cache.md).
//! For the same reason nothing is judged on a detached document: a state
//! that is behind also lacks the containers created after its version.
//!
//! **Which step is judged.** The top step of each stack, as CodeMirror's
//! history does: only for it are "the changes recorded after it" at hand (its
//! row's diff, `Stack`), and only for it is the document state the one its
//! undo would start from. A step below the top is judged when it becomes the
//! top. That happens at three places:
//!
//! - a remote change is composed into the stacks (an import event, or a local
//!   commit the manager does not record: paused, or an excluded origin);
//! - `UndoManager::catch_up` composed a stretch the stacks got no event for;
//! - an undo/redo popped the step above it, and the row's diff was passed
//!   down to it.
//!
//! When the top step is dead it is dropped and the next one is judged, until
//! one is kept or the budget runs out: one remote change judges at most
//! [`MAX_JUDGED_STEPS_PER_EVENT`] steps and reads at most
//! [`MAX_JUDGED_BYTES_PER_EVENT`] of recorded inverses, for all undo managers
//! of the document together ([`Budget`], [`EventBudget`]). A step is only
//! judged when its inverse still fits in the bytes that are left. What a
//! change leaves is judged on the following remote changes that reach the
//! manager as an event (an import that changes nothing visible emits none),
//! and an undo/redo or `resume()` finishes it before a step is picked. So
//! `can_undo()` can lag behind (it is `true` while only dead steps that were
//! not judged yet are left), but a call does not consume a dead step that
//! could be judged.
//!
//! Dropping does what a no-op undo of the step did to the
//! stacks, except that the user did not pop anything: the row's diff is
//! rebased over the step's inverse for the steps below, the step's metadata
//! goes with it, and **`on_pop` is not called**, nothing is pushed on the
//! opposite stack, and the cursors of the last popped step stay (the same as
//! for a step evicted by the stack limit).
//!
//! **A step is only dropped when its undo would provably write nothing.**
//! [`dead_step_inverse`] computes what `LoroDoc::undo_internal_with` would
//! apply, with the same building blocks in the same order (the recorded
//! inverse, the remap view, the rebase of [`super::undo`], rule 1 of the
//! ownership stage, the movable-list identity plan), and says "dead" only if
//! every entry of the result writes no op. Whatever cannot be decided without
//! reading history keeps the step, as before this existed: `undo()` then
//! consumes it and returns `false`. Kept undecided:
//!
//! - a step with no recorded inverse (context/undo-log.md, "Not recorded
//!   yet": text marks, a text with inserted and deleted text in one step,
//!   deleting a child container, mergeable containers, a step whose ops are
//!   interleaved with other peers' ops, ...);
//! - a step whose inverse is larger than [`MAX_JUDGED_INVERSE_BYTES`];
//! - a step whose remaining entries would write a value the target already
//!   has (the diff is not empty, so it is kept).
//!
//! A step that never had an effect (its recorded inverse is empty: a commit
//! whose edits cancel out) is judged dead like any other, at the same three
//! places; it is not judged when it is recorded.
//!
//! **Judging is a dry run.** It changes nothing in the document: no op, no
//! event, no version, and no entry of the dead-container cache. Everything
//! on its way asks for liveness without that cache (`DocState::presence`,
//! `DocState::is_deleted_uncached`); there is no switch to turn off and on
//! again, so judges on several threads cannot get in each other's way.
//!
//! **Cost.** Nothing runs without an `UndoManager`. With one, an import whose
//! events do not touch the top step's containers costs one hash probe per
//! event container (and, when it writes a map key or removes list elements or
//! tree nodes, one cached liveness check per container of the step). For the
//! others, [`TopWatch`] keeps what is cheap to know about the top step (the
//! ranges it inserted, rebased over each event; the map keys and tree nodes
//! it wrote and still owns; the ops that place and set the movable-list
//! elements it touched) and asks for the exact judge only when nothing of it
//! is known to be alive any more, so a step is normally judged once, when it
//! dies. Where the watch cannot follow (a step with more than
//! [`MAX_WATCHED_CONTAINERS`] containers, more than [`MAX_OPAQUE_JUDGES`]
//! unsettled events) it asks for no judge on import, and the step is judged
//! before the next undo/redo picks it. The watch only ever leaves a dead step on the stack; it
//! never decides that one is dead.

use std::cell::RefCell;

use either::Either;
use loro_common::{ContainerID, HasIdSpan, IdSpan, InternalString, TreeID};
use loro_delta::DeltaItem;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    movable_list::{self, ElementRemap},
    ownership::{self, Ownership},
    provenance::StepOps,
    remap::ContainerView,
    DiffBatch, LocalInverse, StackItem,
};
use crate::{
    event::{ContainerDiff, Diff},
    loro::resolve_container_remap,
    state::Presence,
    version::Frontiers,
    LoroDoc,
};

/// A step whose recorded inverse is larger than this is not judged: judging
/// reads the whole inverse. Such a step is nearly always one that puts
/// content back (the undo of a large deletion), which cannot die anyway.
pub(crate) const MAX_JUDGED_INVERSE_BYTES: usize = 64 * 1024;

/// A step that names more containers than this is not watched on import
/// ([`TopWatch`]): the watch looks at each of them. It is still judged after
/// an undo/redo and after a catch-up.
const MAX_WATCHED_CONTAINERS: usize = 32;

/// How many times events the watch cannot settle may ask for the exact judge,
/// per top step: events on the copy of a recreated container, and changes to
/// a movable-list element the step touched that leave the step alive.
const MAX_OPAQUE_JUDGES: u32 = 64;

/// How much judging one remote change may cause, for all undo managers of
/// the document together: an import that kills many steps at once drops this
/// many, and the following remote changes go on (an undo/redo or `resume()`
/// finishes its own manager's). Without it one import judged the whole
/// stack: 8.7 ms for 10,000 dead steps.
pub(crate) const MAX_JUDGED_STEPS_PER_EVENT: usize = 16;

/// The same bound in bytes of recorded inverses read by the judge. A step is
/// only judged when its inverse still fits; one that does not waits for the
/// next remote change. (Any step that is judged at all fits a fresh budget:
/// [`MAX_JUDGED_INVERSE_BYTES`] is the same number.)
pub(crate) const MAX_JUDGED_BYTES_PER_EVENT: usize = MAX_JUDGED_INVERSE_BYTES;

/// How many steps a round of judging may still judge, and how many bytes of
/// recorded inverses it may still read.
#[derive(Debug)]
pub(crate) struct Budget {
    steps: usize,
    bytes: usize,
}

impl Budget {
    /// For a remote change: bounded, so that an import stays cheap.
    fn per_event() -> Self {
        Self {
            steps: MAX_JUDGED_STEPS_PER_EVENT,
            bytes: MAX_JUDGED_BYTES_PER_EVENT,
        }
    }

    fn empty() -> Self {
        Self { steps: 0, bytes: 0 }
    }

    /// For an undo/redo call or `resume()`: the user asked for the stacks to
    /// be used, so the judging that is due is finished.
    pub(crate) fn unlimited() -> Self {
        Self {
            steps: usize::MAX,
            bytes: usize::MAX,
        }
    }

    /// Takes the cost of judging `item`, before it is judged; `false` when
    /// it does not fit in what is left (the step then waits).
    ///
    /// A step whose inverse is over [`MAX_JUDGED_INVERSE_BYTES`] costs a
    /// step and no bytes: the judge keeps it without reading it.
    pub(super) fn take(&mut self, item: &StackItem) -> bool {
        let bytes = item.inverse.as_ref().map_or(0, |inv| inv.estimated_bytes());
        let bytes = if bytes > MAX_JUDGED_INVERSE_BYTES {
            0
        } else {
            bytes
        };
        if self.steps == 0 || bytes > self.bytes {
            return false;
        }
        self.steps -= 1;
        self.bytes -= bytes;
        true
    }
}

/// The judging budget of the remote change a document is delivering, shared
/// by its undo managers (`LoroDocInner::dead_step_budget`): each manager's
/// callback takes what is left and gives the rest back.
#[derive(Debug, Default)]
pub(crate) struct EventBudget {
    /// The change the budget is for: the state's version before and after.
    event: Option<(Frontiers, Frontiers)>,
    left: Option<Budget>,
}

impl EventBudget {
    /// What is left for the change `from -> to`; a new change starts with a
    /// full budget.
    pub(crate) fn take(&mut self, from: &Frontiers, to: &Frontiers) -> Budget {
        if !self.is_for(from, to) {
            self.event = Some((from.clone(), to.clone()));
            self.left = Some(Budget::per_event());
        }
        self.left
            .replace(Budget::empty())
            .unwrap_or_else(Budget::empty)
    }

    /// What a manager did not use of the budget of `from -> to`.
    pub(crate) fn give_back(&mut self, from: &Frontiers, to: &Frontiers, left: Budget) {
        if self.is_for(from, to) {
            self.left = Some(left);
        }
    }

    fn is_for(&self, from: &Frontiers, to: &Frontiers) -> bool {
        self.event
            .as_ref()
            .is_some_and(|(f, t)| f == from && t == to)
    }
}

/// Whether `cid` is in the document, hidden (it can come back with its own
/// id), or gone for good. A container this document has not registered is
/// taken as hidden: nothing is known about it.
fn presence(doc: &LoroDoc, cid: &ContainerID) -> Presence {
    match doc.arena.id_to_idx(cid) {
        Some(idx) => doc.state.lock().presence(idx),
        None if cid.is_root() && !cid.is_mergeable() => Presence::Alive,
        None => Presence::Hidden,
    }
}

/// Whether undoing (or redoing) the step `id_span` now would write nothing,
/// given `later`, the changes its stack row recorded after it. Returns the
/// step's inverse, for rebasing the row over it as a performed step does
/// (`before_diff` of `LoroDoc::undo_internal_with`); `None` keeps the step.
///
/// `None` is always safe. `Some` must only be returned when
/// `undo_internal_with` for the same step, on the same state, would generate
/// no op: the code below is that function's computation for a step served by
/// its recorded inverse, without the parts that read history and without
/// applying anything. It reads the state and two lamports of the op log.
///
/// Where it differs, and why that cannot turn "writes something" into
/// "writes nothing":
/// - map keys skip the rebase and go to rule 1 as the inverse has them (see
///   below): rule 1 then sees every key the step could write;
/// - rule 3 of the ownership stage (losing concurrent writes): it changes
///   which value a remaining write restores, and only for writes rule 1
///   kept;
/// - `movable_list::complete_anchors`: the anchors of a placement say where
///   it goes; whether an element is deleted, placed or set is decided from
///   the elements the step touched, which the records name.
pub(crate) fn dead_step_inverse(
    doc: &LoroDoc,
    id_span: IdSpan,
    inverse: &LocalInverse,
    later: &DiffBatch,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
    element_remap: &ElementRemap,
) -> Option<DiffBatch> {
    #[cfg(test)]
    super::dead_steps_tests::JUDGED.with(|n| n.set(n.get() + 1));
    // Only on an attached document: its state is at the latest version, so
    // a container that a map or a list no longer holds is gone for good.
    // A state that is behind (a checkout, detached editing) also lacks the
    // containers that were created after its version.
    if inverse.estimated_bytes() > MAX_JUDGED_INVERSE_BYTES || doc.is_detached() {
        return None;
    }
    let (step, spans) = {
        let oplog = doc.oplog.lock();
        if !oplog.vv().includes_id(id_span.id_last()) {
            return None;
        }
        (
            StepOps::new(&oplog, id_span)?,
            oplog.split_span_based_on_deps(id_span),
        )
    };
    // The recorded inverse replaces the checkouts only for exactly this
    // transition, and one run.
    let [(span, deps)] = spans.as_slice() else {
        return None;
    };
    let sealed = inverse
        .seal()
        .filter(|inv| inv.span == *span && inv.deps == *deps)?;
    // Content the step puts back is written wherever its position ends up
    // (and a counter always changes): nothing to compute while the container
    // is there, or can come back.
    for (cid, d) in sealed.diff.cid_to_events.iter() {
        let always_writes = match d {
            Diff::Map(_) | Diff::Tree(_) => false,
            d => matches!(Entry::of(d), Entry::Writes),
        };
        if always_writes && presence(doc, cid) != Presence::Gone {
            return None;
        }
    }
    let full = sealed.full_diff(doc)?;

    let mut view = ContainerView::new(container_remap, id_span);
    let mut followed = Vec::new();
    let mut maps = Vec::new();
    let recorded = RefCell::new(Some(full));
    let mut diff = super::undo(
        spans.clone(),
        Either::Right(later),
        |_, _| {
            recorded
                .borrow_mut()
                .take()
                .expect("a step of one run asks for one inverse")
        },
        &mut |inverse, later| {
            maps = inverse
                .cid_to_events
                .iter()
                .filter(|(_, d)| matches!(d, Diff::Map(_)))
                .map(|(cid, d)| (cid.clone(), d.clone()))
                .collect();
            if view.follows_nothing() {
                return None;
            }
            view.cover_diff(doc, inverse);
            followed = view.followed(inverse);
            ContainerView::later_as_the_step_meets_it(&followed, later?)
        },
    );
    // Map keys are judged by rule 1 alone, on the inverse as it was before
    // the rebase. The rebase drops every key the later changes wrote, and
    // "wrote" includes the event of a container that came back (a remote move
    // revived its list element or tree node): that event is the container's
    // whole content, with this peer's own values in it. Undoing right then
    // writes nothing, but once the container is deleted again the step means
    // its copy and has an effect. So a key only counts as dead when another
    // peer's op decides it now. Rule 1 on more keys than the step would
    // write cannot keep fewer of them.
    for (cid, d) in maps {
        if diff.cid_to_events.insert(cid.clone(), d).is_none() {
            diff.order.push(cid);
        }
    }
    view.cover_diff(doc, &diff);
    let lists: Vec<_> = sealed
        .movable
        .iter()
        .map(|r| r.to_inverse(&sealed.deps))
        .collect();
    movable_list::cover_remaps(doc, &mut view, &lists, &Default::default());

    // Rule 1 (context/undo-log.md, "Which ops an undo may revert").
    let rule = Ownership::new(step, element_remap);
    let tree_placed_by = sealed.tree.placements();
    let owned = ownership::keep_owned(
        doc,
        &ownership::Step {
            rule,
            span: id_span,
            deps,
            has_style_ops: false,
            tree_placed_by: &tree_placed_by,
        },
        &mut diff,
        &mut view,
    );
    if !owned.styles.is_empty() {
        return None;
    }
    let plans = movable_list::prepare(
        doc,
        &mut diff,
        lists,
        Default::default(),
        &view.map,
        element_remap,
        &rule,
    );

    for (cid, d) in diff.iter() {
        if let Some(plan) = plans.get(cid) {
            if plan.writes_nothing() {
                continue;
            }
            return None;
        }
        if matches!(Entry::of(d), Entry::Nothing) {
            continue;
        }
        // An entry that would write is left out when its container cannot be
        // written, as `apply_diff` does for an undo batch
        // (`LoroDoc::undo_skips_unreachable`). That only makes the step dead
        // when the container is gone for good: removed from a map or a list.
        // One that is merely hidden can come back with its own id, and the
        // step with it: a mergeable map whose marker another peer removes
        // and writes again, a tree node or movable-list element that a
        // concurrent move revives (context/dead-container-cache.md,
        // context/mergeable-containers.md). Undoing right now would write
        // nothing there either, but the step is kept.
        let (target, _) = resolve_container_remap(cid.clone(), &view.map);
        if presence(doc, &target) != Presence::Gone {
            return None;
        }
    }

    // What a performed step hands to `before_diff`: its inverse before the
    // rebase, keyed by the containers it wrote. It recreated nothing.
    let mut inverse = sealed.full_diff(doc)?;
    ContainerView::onto_copies(&followed, &mut inverse);
    Some(inverse)
}

/// What applying one entry of an undo diff does.
enum Entry {
    /// Writes no op.
    Nothing,
    /// A text or list entry that only deletes ranges: the undo of inserted
    /// content. It dies when others delete all of it.
    Ranges,
    /// Anything else. For a text or list entry: it inserts content or writes
    /// styles, which nothing takes away from it.
    Writes,
}

impl Entry {
    fn of(diff: &Diff) -> Self {
        fn delta<V: loro_delta::delta_trait::DeltaValue, A: loro_delta::delta_trait::DeltaAttr>(
            d: &loro_delta::DeltaRope<V, A>,
            styled: impl Fn(&A) -> bool,
        ) -> Entry {
            let mut ans = Entry::Nothing;
            for item in d.iter() {
                match item {
                    DeltaItem::Retain { attr, .. } => {
                        if styled(attr) {
                            return Entry::Writes;
                        }
                    }
                    DeltaItem::Replace { value, delete, .. } => {
                        if value.rle_len() > 0 {
                            return Entry::Writes;
                        }
                        if *delete > 0 {
                            ans = Entry::Ranges;
                        }
                    }
                }
            }
            ans
        }
        match diff {
            Diff::Text(t) => delta(t, |attr| !attr.0.is_empty()),
            Diff::List(l) => delta(l, |_| false),
            Diff::Map(m) if m.updated.is_empty() => Entry::Nothing,
            Diff::Tree(t) if t.diff.is_empty() => Entry::Nothing,
            _ => Entry::Writes,
        }
    }
}

/// What is cheap to know about a stack's top step, kept up to date with the
/// remote events composed into the stack, so that an event asks for
/// [`dead_step_inverse`] only when the step may have died of it.
///
/// The watch is a filter in front of the judge and never decides that a step
/// is dead. It errs on the side of "alive": then a dead step stays on the
/// stack, as before dead steps were dropped.
#[derive(Debug)]
pub(super) struct TopWatch {
    /// The step this is about (a merge extends the top step's span).
    span: loro_common::CounterSpan,
    /// `false`: events never ask for a judge of this step (no recorded
    /// inverse, too many containers).
    watched: bool,
    /// Copies of the step's containers that earlier steps recreated: events
    /// arrive on these ids.
    copies: FxHashSet<ContainerID>,
    /// How many of the step's containers were gone for good at the last
    /// look.
    dead_containers: usize,
    parts: Option<Parts>,
    opaque_judges_left: u32,
    /// The watch could not settle an event and asked for no judge (the step
    /// is not watched, or [`MAX_OPAQUE_JUDGES`] ran out): the step is judged
    /// before the next undo/redo picks it.
    gave_up: bool,
}

/// The step's inverse, by what can still be alive of it.
#[derive(Debug)]
struct Parts {
    /// The step's ops, for rule 1.
    step: StepOps,
    /// The step puts content back (or changes a counter): it always writes
    /// while its container is there.
    always_writes: bool,
    /// Per text/list: the ranges the step inserted that nobody deleted yet,
    /// as the delete-only inverse rebased over the events so far. Rebasing a
    /// delete over a composed change and over its parts one by one deletes
    /// the same elements, so this stays what the judge computes.
    ranges: FxHashMap<ContainerID, Diff>,
    /// Per map: the keys the step wrote whose winner it still owns (rule 1,
    /// read from the state when an event names the key).
    keys: FxHashMap<ContainerID, FxHashSet<InternalString>>,
    /// Per tree: the nodes the step placed whose winning move it still owns.
    nodes: FxHashMap<ContainerID, FxHashSet<TreeID>>,
    /// Per movable list (its events do not name elements): the elements the
    /// step touched, and the ops that placed each and decided its value at
    /// the last look (`movable_list::element_marks`). Only a change of those
    /// can take the step's effect on an element away.
    lists: FxHashMap<ContainerID, ListMarks>,
}

type ListMarks = (
    Vec<loro_common::CompactIdLp>,
    Vec<Option<(loro_common::IdLp, loro_common::IdLp)>>,
);

/// Rule 1 for one map key, as `ownership::keep_owned_map_keys` reads it.
fn owns_key(doc: &LoroDoc, rule: &Ownership, cid: &ContainerID, key: &InternalString) -> bool {
    let Some(idx) = doc.arena.id_to_idx(cid) else {
        return true;
    };
    doc.state
        .lock()
        .with_state(idx, |s| {
            s.as_map_state()
                .and_then(|map| map.get_map_value(key).map(|v| v.idlp()))
        })
        .is_none_or(|winner| rule.owns_value(winner))
}

/// Rule 1 for one tree node, as `ownership::keep_owned_tree_positions` reads
/// it.
fn owns_node(doc: &LoroDoc, rule: &Ownership, cid: &ContainerID, node: TreeID) -> bool {
    let Some(idx) = doc.arena.id_to_idx(cid) else {
        return true;
    };
    let mut state = doc.state.lock();
    state
        .container_state_mut(idx)
        .as_tree_state()
        .and_then(|tree| tree.get_last_move_idlp(&node))
        .is_none_or(|winner| rule.owns_position(winner))
}

impl Parts {
    /// The step's parts as they are now: `later` are the row diffs recorded
    /// after it, oldest first.
    fn new(
        doc: &LoroDoc,
        id_span: IdSpan,
        inverse: &LocalInverse,
        later: &[&DiffBatch],
        elements: &ElementRemap,
    ) -> Option<Self> {
        let step = {
            let oplog = doc.oplog.lock();
            if !oplog.vv().includes_id(id_span.id_last()) {
                return None;
            }
            StepOps::new(&oplog, id_span)?
        };
        let rule = Ownership::new(step, elements);
        let sealed = inverse.seal()?;
        let mut parts = Parts {
            step,
            always_writes: false,
            ranges: Default::default(),
            keys: Default::default(),
            nodes: Default::default(),
            lists: sealed
                .movable
                .iter()
                .map(|r| {
                    let ids = r.target_ids();
                    let marks = movable_list::element_marks(doc, &r.cid, &ids);
                    (r.cid.clone(), (ids, marks))
                })
                .collect(),
        };
        for (cid, d) in sealed.diff.cid_to_events.iter() {
            match d {
                Diff::Map(m) => {
                    let keys: FxHashSet<_> = m
                        .updated
                        .keys()
                        .filter(|key| owns_key(doc, &rule, cid, key))
                        .cloned()
                        .collect();
                    parts.keys.insert(cid.clone(), keys);
                }
                Diff::Tree(t) => {
                    let nodes: FxHashSet<_> = t
                        .diff
                        .iter()
                        .map(|item| item.target)
                        .filter(|node| owns_node(doc, &rule, cid, *node))
                        .collect();
                    parts.nodes.insert(cid.clone(), nodes);
                }
                d => match Entry::of(d) {
                    Entry::Nothing => {}
                    Entry::Ranges => {
                        let mut ranges = d.clone();
                        for change in later.iter().filter_map(|b| b.cid_to_events.get(cid)) {
                            ranges.transform(change, true);
                        }
                        if !matches!(Entry::of(&ranges), Entry::Nothing) {
                            parts.ranges.insert(cid.clone(), ranges);
                        }
                    }
                    Entry::Writes => parts.always_writes = true,
                },
            }
        }
        Some(parts)
    }

    /// A change of another peer to `cid`: what it takes away from the step.
    /// Returns whether it took something.
    fn strike(
        &mut self,
        doc: &LoroDoc,
        elements: &ElementRemap,
        cid: &ContainerID,
        change: &Diff,
    ) -> bool {
        let rule = Ownership::new(self.step, elements);
        match change {
            Diff::Map(m) => self.keys.get_mut(cid).is_some_and(|keys| {
                let before = keys.len();
                for key in m.updated.keys() {
                    if keys.contains(key) && !owns_key(doc, &rule, cid, key) {
                        keys.remove(key);
                    }
                }
                keys.len() != before
            }),
            Diff::Tree(t) => self.nodes.get_mut(cid).is_some_and(|nodes| {
                let before = nodes.len();
                for item in t.diff.iter() {
                    if nodes.contains(&item.target) && !owns_node(doc, &rule, cid, item.target) {
                        nodes.remove(&item.target);
                    }
                }
                nodes.len() != before
            }),
            change => {
                let Some(ranges) = self.ranges.get_mut(cid) else {
                    return false;
                };
                debug_assert!(!self.lists.contains_key(cid));
                ranges.transform(change, true);
                if matches!(Entry::of(ranges), Entry::Nothing) {
                    self.ranges.remove(cid);
                    return true;
                }
                false
            }
        }
    }

    /// A change to the movable list `cid`: whether it placed, set or removed
    /// an element the step touched.
    fn touched_elements(&mut self, doc: &LoroDoc, cid: &ContainerID) -> bool {
        let Some((ids, marks)) = self.lists.get_mut(cid) else {
            return false;
        };
        let now = movable_list::element_marks(doc, cid, ids);
        let changed = now != *marks;
        *marks = now;
        changed
    }

    /// Nothing of the step is known to be alive.
    fn may_be_dead(&self) -> bool {
        !self.always_writes
            && self.ranges.is_empty()
            && self.nodes.values().all(|nodes| nodes.is_empty())
            && self.keys.values().all(|keys| keys.is_empty())
    }
}

/// Whether a change to a container the watch cannot look into may take
/// something away from a step: it removes or replaces something.
fn may_kill(change: &Diff) -> bool {
    match change {
        Diff::List(l) => l
            .iter()
            .any(|item| matches!(item, DeltaItem::Replace { delete, .. } if *delete > 0)),
        Diff::Text(t) => t
            .iter()
            .any(|item| matches!(item, DeltaItem::Replace { delete, .. } if *delete > 0)),
        Diff::Map(m) => !m.updated.is_empty(),
        Diff::Tree(t) => !t.diff.is_empty(),
        _ => false,
    }
}

/// Whether a change may remove a child container for good: a map key
/// written, list elements removed. (A deleted tree node or movable-list
/// element only hides what it holds.)
fn may_remove_containers(change: &Diff) -> bool {
    match change {
        Diff::List(l) => l
            .iter()
            .any(|item| matches!(item, DeltaItem::Replace { delete, .. } if *delete > 0)),
        Diff::Map(m) => !m.updated.is_empty(),
        _ => false,
    }
}

impl TopWatch {
    pub(super) fn is_for(&self, item: &StackItem) -> bool {
        self.span == item.span
    }

    pub(super) fn new(item: &StackItem, remap: &FxHashMap<ContainerID, ContainerID>) -> Self {
        let watched = !item.affected_cids.is_empty()
            && item.affected_cids.len() <= MAX_WATCHED_CONTAINERS
            && item
                .inverse
                .as_ref()
                .is_some_and(|inv| inv.estimated_bytes() <= MAX_JUDGED_INVERSE_BYTES);
        let mut copies = FxHashSet::default();
        if watched && !remap.is_empty() {
            for cid in item.affected_cids.iter() {
                let mut cur = cid;
                while let Some(next) = remap.get(cur) {
                    copies.insert(next.clone());
                    cur = next;
                }
            }
        }
        Self {
            span: item.span,
            watched,
            copies,
            // The first look counts every container that is gone by then.
            dead_containers: 0,
            parts: None,
            opaque_judges_left: MAX_OPAQUE_JUDGES,
            // An event arrived for a step the watch does not follow.
            gave_up: !watched && item.inverse.is_some(),
        }
    }

    /// See [`Self::gave_up`].
    pub(super) fn gave_up(&self) -> bool {
        self.gave_up
    }

    /// `events` were composed into the stack whose top step is `item`;
    /// `later` are the row diffs recorded after the step, with `events` in
    /// them. Returns whether the step has to be judged.
    pub(super) fn note(
        &mut self,
        doc: &LoroDoc,
        peer: loro_common::PeerID,
        item: &StackItem,
        events: &[&ContainerDiff],
        later: impl FnOnce() -> Vec<std::sync::Arc<crate::sync::Mutex<DiffBatch>>>,
        elements: &ElementRemap,
    ) -> bool {
        if !self.watched {
            return false;
        }
        let mut due = false;
        if events.iter().any(|e| item.affected_cids.contains(&e.id)) {
            match &mut self.parts {
                Some(parts) => {
                    let mut struck = false;
                    for e in events.iter() {
                        if !item.affected_cids.contains(&e.id) {
                            continue;
                        }
                        let Some(change) = e.change() else {
                            continue;
                        };
                        struck |= parts.strike(doc, elements, &e.id, change);
                        // What another peer did to an element of the step
                        // may have killed it or not: only the judge can say.
                        if parts.touched_elements(doc, &e.id) {
                            struck |=
                                take_opaque_judge(&mut self.opaque_judges_left, &mut self.gave_up);
                        }
                    }
                    due |= struck && parts.may_be_dead();
                }
                None => {
                    // The first event on the step's containers: read the
                    // inverse once. `later` already holds the event.
                    let rows = later();
                    let guards: Vec<_> = rows.iter().map(|row| row.lock()).collect();
                    let batches: Vec<&DiffBatch> = guards.iter().map(|g| &**g).collect();
                    let id_span = IdSpan {
                        peer,
                        counter: item.span,
                    };
                    let Some(parts) = item
                        .inverse
                        .as_ref()
                        .and_then(|inv| Parts::new(doc, id_span, inv, &batches, elements))
                    else {
                        self.watched = false;
                        return false;
                    };
                    due |= parts.may_be_dead()
                        && (parts.lists.is_empty()
                            || take_opaque_judge(&mut self.opaque_judges_left, &mut self.gave_up));
                    self.parts = Some(parts);
                }
            }
        }
        // The copy of a container the step follows: the watch is keyed by the
        // original and cannot rebase over this.
        if !self.copies.is_empty()
            && events
                .iter()
                .any(|e| self.copies.contains(&e.id) && e.change().is_some_and(may_kill))
        {
            due |= take_opaque_judge(&mut self.opaque_judges_left, &mut self.gave_up);
        }
        // A container of the step may have been removed with its holder:
        // that shows in an event of the holder, not of the container. Only a
        // container that is gone for good can make the step dead.
        if events
            .iter()
            .any(|e| e.change().is_some_and(may_remove_containers))
        {
            let gone = item
                .affected_cids
                .iter()
                .filter(|cid| presence(doc, cid) == Presence::Gone)
                .count();
            due |= gone > self.dead_containers;
            self.dead_containers = gone;
        }
        due
    }
}

fn take_opaque_judge(left: &mut u32, gave_up: &mut bool) -> bool {
    if *left == 0 {
        *gave_up = true;
        return false;
    }
    *left -= 1;
    true
}
