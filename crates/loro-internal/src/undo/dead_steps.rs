//! Undo/redo skips the steps that would change nothing. See
//! context/undo-history-boundaries.md, "Dead steps are skipped".
//!
//! **Invariant:** each `undo()`/`redo()` call skips steps that would change
//! nothing (judged by the ownership rule; undecidable steps are never
//! skipped) and performs the first step that has an effect; `can_undo()`
//! reports whether any step remains, which may all be dead.
//!
//! "Would change nothing" is the rule of [`super::ownership`]
//! (context/undo-log.md, "Which ops an undo may revert"): a step is *dead*
//! when, rebased over the changes recorded after it, nothing in it is still
//! this peer's op in effect that undo would change. All the text it inserted
//! was deleted by others, every map key it wrote is won by another peer, the
//! node or element it moved was deleted or moved again by another peer, its
//! container is gone for good. A step that never had an effect (a commit
//! whose edits cancel out: its recorded inverse is empty) is dead too.
//!
//! **When.** Only inside `undo()`/`redo()` (`UndoManager::perform`,
//! `UndoManager::skip_dead_steps`): starting from the top of the stack, the
//! step is tried out without applying it ([`dead_step_inverse`]). If it would
//! write no op it is dropped and the next one is tried; otherwise it is
//! performed, and the call ends. Nothing happens on import: the stacks and
//! `can_undo()`/`undo_count()` say what is on them, not what would have an
//! effect, and an import with an undo manager attached costs what it did
//! before.
//!
//! Dropping a step does what performing it as a no-op did to its stack: the
//! changes recorded after it are rebased over its inverse, for the steps
//! below. The user did not undo it, so **`on_pop` is not called** for it, its
//! metadata goes with it, nothing is pushed on the opposite stack, and the
//! cursors of the last popped step stay.
//!
//! **A step is only skipped when its undo would provably write nothing.**
//! [`dead_step_inverse`] computes what `LoroDoc::undo_internal_with` would
//! apply, with the same building blocks in the same order (the recorded
//! inverse, the remap view, the rebase of [`super::undo`], rule 1 of the
//! ownership stage, the movable-list identity plan), and says "dead" only if
//! every entry of the result writes no op. Never skipping on a guess is what
//! keeps a no-op from taking an unrelated earlier step with it
//! (loro-dev/loro#1183). A step that cannot be decided this way is performed
//! as before: consumed by the call, which returns `false` if it wrote
//! nothing. Undecided:
//!
//! - a step with no recorded inverse (context/undo-log.md, "Not recorded
//!   yet": text marks, a text with inserted and deleted text in one step,
//!   deleting a child container, mergeable containers, a step whose ops are
//!   interleaved with other peers' ops, ...);
//! - a step whose inverse is larger than [`MAX_JUDGED_INVERSE_BYTES`];
//! - a step whose remaining entries would write a value the target already
//!   has (the diff is not empty);
//! - a step inside a container that is hidden but can come back with its own
//!   id (below a deleted tree node or movable-list element, or a mergeable
//!   map whose marker was removed): only a container that a map or a list no
//!   longer holds is gone for good (`DocState::presence`,
//!   context/dead-container-cache.md);
//! - any step while the document is detached: a state that is behind also
//!   lacks the containers created after its version.
//!
//! **The dry run changes nothing.** No op, no event, no version, and no
//! cache of the document: a step that turns out to be kept must leave no
//! trace of having been tried.
//!
//! - The dead-container cache is neither read nor written. Every liveness
//!   query of the undo code is cache-free (`DocState::presence`,
//!   `DocState::is_deleted_uncached`): the judge shares `ownership`, `remap`,
//!   `text_styles`, `tree_revive` and `movable_list` with the real undo, so
//!   they all ask that way.
//! - Nothing is registered in the arena (`ownership::keep_owned_map_keys`
//!   keeps the diff's container by id). `DocState::get_reachable` and the
//!   arena's parent lookup register a container or a parent edge only when
//!   it is not known yet, and the containers of a recorded step were written
//!   through this document.
//! - No history is read: no checkout, no diff calculator, no history cache.
//!   The step's two lamports come from DAG nodes of ops made in this session.
//! - Container states are read, not changed. (Like any read, it would decode
//!   a container that the bounded value cache had evicted.)
//!
//! `the_judge_alone_changes_no_cache` (`dead_steps_tests.rs`) runs the judge
//! on its own and compares all of that before and after.
//!
//! **Cost.** One dry run per step looked at, about the cost of computing the
//! step's undo without applying it; no history is read. A call that finds N
//! dead steps on top drops them all (there is no bound: the default limit is
//! 100 undo steps).

use std::cell::RefCell;

use either::Either;
use loro_common::{ContainerID, HasIdSpan, IdSpan};
use loro_delta::DeltaItem;
use loro_common::FxHashMap;

use super::{
    movable_list::{self, ElementRemap},
    ownership::{self, Ownership},
    provenance::StepOps,
    remap::ContainerView,
    DiffBatch, LocalInverse, SealedInverse,
};
use crate::{
    event::Diff, loro::resolve_container_remap, state::Presence, version::Frontiers, LoroDoc,
};

/// A step whose recorded inverse is larger than this is not judged: judging
/// reads the whole inverse. Such a step is nearly always one that puts
/// content back (the undo of a large deletion), which cannot die anyway.
pub(crate) const MAX_JUDGED_INVERSE_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordedStepMode {
    /// Dry run for dead-step skipping: short-circuits on always-writing
    /// entries, keeps un-rebased map entries so rule 1 sees every key the step
    /// could write, skips cloning `last_event_a` until dead verdict, and
    /// never mutates caches or reads history.
    DryRun,
    /// Real undo/redo execution (non-verified fast path): captures
    /// `last_event_a` for `before_diff`, keeps rebased map entries, and builds
    /// movable-list scopes from records.
    Full,
}

pub(crate) struct PreparedRecordedStep<'a> {
    pub(crate) sealed: SealedInverse,
    pub(crate) diff: DiffBatch,
    pub(crate) view: ContainerView<'a>,
    pub(crate) followed: Vec<(ContainerID, ContainerID)>,
    pub(crate) lists: Vec<movable_list::Inverse>,
    pub(crate) last_event_a: Option<DiffBatch>,
    pub(crate) all_scopes: movable_list::Scopes,
}

/// Shared recorded-step preparation used by both [`dead_step_inverse`]
/// (`RecordedStepMode::DryRun`) and `LoroDoc::undo_internal_with`
/// (`RecordedStepMode::Full`): seals the single-run recorded inverse, rebases
/// it over `later` with container remap tracking, and builds the movable-list
/// inverses without touching history.
pub(crate) fn prepare_recorded_step<'a>(
    doc: &LoroDoc,
    id_span: IdSpan,
    spans: &[(IdSpan, Frontiers)],
    inverse: &LocalInverse,
    later: &DiffBatch,
    container_remap: &'a FxHashMap<ContainerID, ContainerID>,
    mode: RecordedStepMode,
) -> Option<PreparedRecordedStep<'a>> {
    // The recorded inverse replaces the checkouts only for exactly this
    // transition, and one run.
    let [(span, deps)] = spans else {
        return None;
    };
    let sealed = inverse
        .seal()
        .filter(|inv| inv.span == *span && inv.deps == *deps)?;
    if mode == RecordedStepMode::DryRun {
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
    }
    let full = sealed.full_diff(doc)?;

    let mut view = ContainerView::new(container_remap, id_span);
    let mut followed = Vec::new();
    let mut maps = Vec::new();
    let mut last_event_a = None;
    let recorded = RefCell::new(Some(full));
    let mut diff = super::undo(
        spans.to_vec(),
        Either::Right(later),
        |_, _| {
            recorded
                .borrow_mut()
                .take()
                .expect("a step of one run asks for one inverse")
        },
        &mut |inverse, later| {
            match mode {
                RecordedStepMode::DryRun => {
                    maps = inverse
                        .cid_to_events
                        .iter()
                        .filter(|(_, d)| matches!(d, Diff::Map(_)))
                        .map(|(cid, d)| (cid.clone(), d.clone()))
                        .collect();
                }
                RecordedStepMode::Full => {
                    last_event_a = Some(inverse.clone());
                }
            }
            if view.follows_nothing() {
                return None;
            }
            view.cover_diff(doc, inverse);
            followed = view.followed(inverse);
            ContainerView::later_as_the_step_meets_it(&followed, later?)
        },
    );
    if mode == RecordedStepMode::DryRun {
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
            diff.upsert(cid, d);
        }
    }
    view.cover_diff(doc, &diff);
    let lists: Vec<_> = sealed
        .movable
        .iter()
        .map(|r| r.to_inverse(&sealed.deps))
        .collect();
    movable_list::cover_remaps(doc, &mut view, &lists, &Default::default());
    let all_scopes = if mode == RecordedStepMode::Full {
        movable_list::scopes_from_records(&sealed.movable)
    } else {
        Default::default()
    };

    Some(PreparedRecordedStep {
        sealed,
        diff,
        view,
        followed,
        lists,
        last_event_a,
        all_scopes,
    })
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
/// no op: this runs [`prepare_recorded_step`] in `DryRun` mode and checks
/// rule 1 of [`super::ownership`] plus [`movable_list::prepare`] without
/// reading history or applying anything. It reads the state and two lamports
/// of the op log.
///
/// Where it differs, and why that cannot turn "writes something" into
/// "writes nothing":
/// - map keys skip the rebase and go to rule 1 as the inverse has them: rule 1
///   then sees every key the step could write;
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
    let mut prepared = prepare_recorded_step(
        doc,
        id_span,
        &spans,
        inverse,
        later,
        container_remap,
        RecordedStepMode::DryRun,
    )?;

    // Rule 1 (context/undo-log.md, "Which ops an undo may revert").
    let rule = Ownership::new(step, element_remap);
    let tree_placed_by = prepared.sealed.tree.placements();
    let owned = ownership::keep_owned(
        doc,
        &ownership::Step {
            rule,
            span: id_span,
            deps: &spans[0].1,
            has_style_ops: false,
            tree_placed_by: &tree_placed_by,
        },
        &mut prepared.diff,
        &mut prepared.view,
    );
    if !owned.styles.is_empty() {
        return None;
    }
    let plans = movable_list::prepare(
        doc,
        &mut prepared.diff,
        prepared.lists,
        Default::default(),
        &prepared.view.map,
        element_remap,
        &rule,
    );

    for (cid, d) in prepared.diff.iter() {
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
        // (`skip_unreachable` in `LoroDoc::apply_diff`). That only makes the step dead
        // when the container is gone for good: removed from a map or a list.
        // One that is merely hidden can come back with its own id, and the
        // step with it: a mergeable map whose marker another peer removes
        // and writes again, a tree node or movable-list element that a
        // concurrent move revives (context/dead-container-cache.md,
        // context/mergeable-containers.md). Undoing right now would write
        // nothing there either, but the step is kept.
        let (target, _) = resolve_container_remap(cid.clone(), &prepared.view.map);
        if presence(doc, &target) != Presence::Gone {
            return None;
        }
    }

    // What a performed step hands to `before_diff`: its inverse before the
    // rebase, keyed by the containers it wrote. It recreated nothing.
    let mut inverse = prepared.sealed.full_diff(doc)?;
    ContainerView::onto_copies(&prepared.followed, &mut inverse);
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
