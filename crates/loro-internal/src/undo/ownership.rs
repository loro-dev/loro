//! The one place an undo/redo step is held to the collaboration rule.
//! See context/undo-log.md, "Which ops an undo may revert".
//!
//! **Undo/redo invariant:** the result is as if this peer's undone writes
//! never happened. Only this peer's writes that are still in effect are
//! reverted, the remaining writes (including other peers' concurrent ones)
//! re-decide each target, nothing another peer's op currently decides is
//! overwritten, deleted or revived, and a value an undo restored keeps its
//! original writer. One exception: a tree node's losing concurrent move is
//! not replayed; the node returns to its place at the step's deps.
//!
//! The rules are enforced for the kinds of target in the table below. Text
//! and list content has no winner: an undo removes the content this peer
//! inserted and re-inserts what it deleted, at positions rebased over later
//! changes.
//!
//! As four rules, for each target a step would write:
//!
//! 1. **Own and in effect.** The step writes the target only if the op in
//!    effect on it now (its *winner*) is this peer's: an op of the step, or
//!    any other op of this peer, unless that op was written by an undo/redo
//!    to restore another peer's value. Otherwise the step leaves the target
//!    alone ([`Ownership`], `Provenance::is_own_effective_op`).
//! 2. **Provenance on restore.** An op a step writes to put a value back is
//!    recorded as restoring the op that wrote that value, so rule 1 still
//!    sees another peer's restored value as theirs (`txn::RestoreRecorder`).
//! 3. **The remaining writes decide.** Undo removes this peer's winning
//!    write; if a write of another peer lost to it and outranks the value
//!    from before the step, that one is restored ([`LoserScan`]).
//! 4. **Redo.** Redo puts back this peer's write that its undo removed, also
//!    when that undo restored another peer's value: the restoring op belongs
//!    to the undo, which is the step being redone. If another peer wrote the
//!    target after the undo, their op is the winner and rule 1 leaves it.
//!
//! [`decide`] applies rules 1 and 3 once per step. Per kind of target:
//!
//! | Kind | Winner (the op in effect) | What the step restores | Losing writes read from |
//! | --- | --- | --- | --- |
//! | map key, tree node metadata key | `MapState::get_map_value(key).idlp()` ([`keep_owned_map_keys`]) | the value at the step's deps, or a losing write that outranks it | history: [`Target::match_loser`], one [`LoserScan`] |
//! | movable-list element value | the element's `value_id` (`movable_list::Model`) | the value before the step, or a losing `Set` that outranks it | history, the same scan |
//! | movable-list element position | the element's `pos` (`movable_list::Model`) | the position before the step, or a losing move that outranks it | history, the same scan |
//! | tree node position (`Delete`, `Create` and `Move` items) | `TreeState::get_last_move_idlp`; a deletion is a move too ([`keep_owned_tree_positions`]) | the node's place at the step's deps | none: a losing move is not replayed (its parent may be deleted or below the node by now) |
//! | text style key on a character | the covering style op that wins (`text_styles`) | the latest covering style op outside the step, or no style | the state: every character keeps its covering style ops |
//!
//! A container that is deleted when the step starts and that the step brings
//! back (a map, a tree) is restored whole and not checked per target: the
//! step reverts the deletion it wrote.

use loro_common::{
    CompactIdLp, ContainerID, IdLp, IdSpan, InternalString, Lamport, LoroValue, TreeID, ID,
};
use loro_common::{FxHashMap, FxHashSet};

use super::{
    movable_list,
    provenance::{ProvenanceCore, ProvenancePair, StepOps},
    remap::{resolve, ContainerView},
    text_styles, tree_revive, DiffBatch,
};
use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::richtext_state::{LaterInsertions, StyleStepMatch},
    },
    delta::{ResolvedMapValue, TreeExternalDiff},
    event::Diff,
    handler::ValueOrHandler,
    op::{InnerContent, Op},
    version::Frontiers,
    LoroDoc, OpLog,
};

/// Rule 1 for one step: which winners it may revert. Values and positions
/// have separate provenance, so there are two questions.
#[derive(Clone, Copy)]
pub(crate) struct Ownership<'a> {
    pub(crate) step: StepOps,
    /// The edits used to rebase the step, including untracked insertions.
    pub(super) later: Option<&'a DiffBatch>,
    values: &'a ProvenanceCore,
    positions: &'a ProvenanceCore,
    relinquished: &'a FxHashMap<IdLp, (Lamport, loro_common::Counter)>,
}

impl<'a> Ownership<'a> {
    pub(crate) fn new(step: StepOps, provenance: &'a ProvenancePair) -> Self {
        Self {
            step,
            later: None,
            values: &provenance.values,
            positions: &provenance.positions,
            relinquished: &provenance.relinquished,
        }
    }

    pub(crate) fn with_later(self, later: Option<&'a DiffBatch>) -> Self {
        Self { later, ..self }
    }

    /// Whether the step may revert `winner`, the op in effect on a value: a
    /// map key, a movable-list element's value, a text style key.
    pub(crate) fn owns_value(&self, winner: IdLp) -> bool {
        self.values.is_own_effective_op(&self.step, winner)
    }

    /// The step's mark, possibly restored by a subsequent undo or redo.
    pub(crate) fn effective_style_op(
        &self,
        winner: IdLp,
        inserted: &LaterInsertions,
    ) -> StyleStepMatch {
        if !self.step.is_before(winner) {
            // A redo can itself have written the restored mark.
            if !self.step.contains(winner) {
                return StyleStepMatch::Outside;
            }
            if self.values.has_live_restore(winner) {
                return StyleStepMatch::Restored {
                    original: winner,
                    inserted: inserted.clone(),
                };
            }
            return StyleStepMatch::Direct(inserted.clone());
        }
        let source = self.values.effective_op(&self.step, winner);
        if self.step.contains(source) {
            StyleStepMatch::Restored {
                original: source,
                inserted: inserted.clone(),
            }
        } else if let Some(&(first, _)) = self.relinquished.get(&source) {
            StyleStepMatch::Relinquished(first)
        } else {
            StyleStepMatch::Outside
        }
    }

    /// Whether the step may revert `winner`, the op that places a
    /// movable-list element or a tree node now. Kept apart from values: one
    /// insert is both an element's first value and its first position.
    pub(crate) fn owns_position(&self, winner: IdLp) -> bool {
        self.positions.is_own_effective_op(&self.step, winner)
    }
}

/// The step, for [`decide`].
pub(crate) struct Step<'a> {
    pub(crate) rule: Ownership<'a>,
    pub(crate) span: IdSpan,
    /// The version the step's (first) run of ops was made on.
    pub(crate) deps: &'a Frontiers,
    /// Whether the step may hold style ops (not when it is served by a
    /// recorded inverse, which never holds marks).
    pub(crate) has_style_ops: bool,
    /// The op that placed each tree node the step's inverse puts back, at
    /// the step's deps.
    pub(crate) tree_placed_by: &'a tree_revive::Placements,
}

/// Per tree node, as the step's diff names it: the op whose placement the
/// step's move or creation of the node restores. For
/// `Transaction::record_restores`.
pub(crate) type TreeRestores = FxHashMap<TreeID, IdLp>;

/// What [`decide`] leaves for applying the step, besides the diff and the
/// inverses it edited.
pub(crate) struct Decided {
    /// The text style writes the step makes besides its diff.
    pub(crate) styles: text_styles::StyleWrites,
    pub(crate) tree_restores: TreeRestores,
}

/// Hold what the step is about to apply to the rule (module docs).
///
/// Input: `diff`, the step's inverse after it was rebased over later changes,
/// and `lists`, its movable-list inverses; the document is at the version the
/// step is applied on, and nothing has been applied.
///
/// Effect, in this order:
/// - rule 1: every write whose target's winner the step does not own is
///   removed from `diff` (text style keys, map keys, a tree node's items);
/// - rule 3: for the map keys that stay and the elements of `lists`, one scan
///   of the ops that may have lost to the step; a loser that outranks the
///   value the step would restore replaces it in `diff` or in the list
///   inverse. A losing child container is appended to `diff` as a copy.
///
/// Movable-list elements are held to rule 1 by `movable_list::prepare`, which
/// runs next with the same [`Ownership`].
///
/// Returns what applying the step needs besides `diff` and `lists`: the text
/// style marks to write, and per tree node whose placement its move restores
/// (rule 2).
pub(crate) fn decide(
    doc: &LoroDoc,
    step: &Step,
    diff: &mut DiffBatch,
    lists: &mut [movable_list::Inverse],
    view: &mut ContainerView,
    elements: &movable_list::ElementRemap,
) -> Decided {
    let rule = &step.rule;
    let Owned {
        styles,
        mut keys,
        tree_restores,
    } = keep_owned(doc, step, diff, view);

    // Rule 3: one scan of the ops that may have lost to the step, for every
    // kind whose losers are in history.
    let mut scan = LoserScan::default();
    let key_slots: Vec<usize> = keys
        .iter()
        .map(|w| scan.want(Target::MapKey(w.idx, &w.key)))
        .collect();
    let list_slots =
        movable_list::want_losing_list_ops(doc, lists, &view.map, elements, &rule.step, &mut scan);
    let found = scan.run(&doc.oplog.lock(), &rule.step, step.deps);
    if !found.is_empty() {
        let mut copies = movable_list::take_losing_list_ops(lists, list_slots, &found);
        copies.extend(take_losing_map_writes(diff, &mut keys, key_slots, &found));
        // The losing containers come back as copies; an earlier step may
        // have copied them before.
        for child in &copies {
            view.cover(&mut doc.state.lock(), child);
        }
        append_copies(doc, diff, copies);
        view.cover_diff(doc, diff);
    }
    Decided {
        styles,
        tree_restores,
    }
}

/// What rule 1 leaves of a step's diff ([`keep_owned`]).
pub(crate) struct Owned {
    /// The text style writes the step makes besides its diff.
    pub(crate) styles: text_styles::StyleWrites,
    /// The map keys the step still writes.
    keys: Vec<MapWrite>,
    pub(crate) tree_restores: TreeRestores,
}

/// Rule 1 for every kind of target the diff names: each write whose target's
/// winner the step does not own is removed from `diff` (text style keys, map
/// keys, a tree node's items). Reads the state only, no history.
/// (Movable-list elements are checked by their identity plan,
/// `movable_list::prepare`, which follows each element through the step's
/// inverses.)
///
/// [`decide`] starts with this. It is also all that
/// `undo::dead_steps::dead_step_inverse` needs to tell whether a step would
/// still write anything: rule 3 changes which value a remaining write
/// restores, never whether there is one.
pub(crate) fn keep_owned(
    doc: &LoroDoc,
    step: &Step,
    diff: &mut DiffBatch,
    view: &mut ContainerView,
) -> Owned {
    let rule = &step.rule;
    let styles =
        text_styles::restyle_text_diffs(doc, diff, step.span, step.has_style_ops, rule, view);
    let keys = keep_owned_map_keys(doc, diff, rule, &view.map);
    let tree_restores = keep_owned_tree_positions(doc, diff, rule, &view.map, step.tree_placed_by);
    Owned {
        styles,
        keys,
        tree_restores,
    }
}

/// A target whose losing writes are read from history.
pub(crate) enum Target<'a> {
    /// A key of a map container (a tree node's metadata is one).
    MapKey(ContainerIdx, &'a InternalString),
    /// A movable-list element's value.
    ListValue(ContainerIdx, CompactIdLp),
    /// A movable-list element's position.
    ListPosition(ContainerIdx, CompactIdLp),
}

impl<'a> Target<'a> {
    /// The target `op` writes, if a losing write of its kind is read from
    /// history (see the table in the module docs).
    pub(crate) fn match_loser(op: &'a Op) -> Option<Self> {
        match &op.content {
            InnerContent::Map(set) => Some(Self::MapKey(op.container, &set.key)),
            InnerContent::List(InnerListOp::Set(set)) => {
                Some(Self::ListValue(op.container, set.elem_id.compact()))
            }
            InnerContent::List(InnerListOp::Move { elem_id, .. }) => {
                Some(Self::ListPosition(op.container, elem_id.compact()))
            }
            _ => None,
        }
    }
}

/// Calls `f` with every op of another peer that may have lost to an op of
/// `step`: with its op and lamport id.
///
/// Such an op is outside the step's deps, and has a lower lamport than the op
/// it lost to. Each peer's lamports grow with its counters, so per peer these
/// are a prefix of its ops after `deps`: the scan stops at the first op past
/// the step, and skips a peer whose first op after `deps` already is. Nothing
/// is read when no other peer wrote in that window.
pub(crate) fn for_each_possible_loser(
    oplog: &OpLog,
    step: &StepOps,
    deps: &Frontiers,
    mut f: impl FnMut(&Op, IdLp),
) {
    if oplog.vv().iter().all(|(&peer, _)| step.is_own_peer(peer)) {
        return;
    }
    let Some(deps_vv) = oplog.dag().frontiers_to_vv(deps) else {
        return;
    };
    for (&peer, &end) in oplog.vv().iter() {
        let start = deps_vv
            .get(&peer)
            .copied()
            .unwrap_or(0)
            .max(oplog.shallow_since_vv().get(&peer).copied().unwrap_or(0));
        if step.is_own_peer(peer)
            || start >= end
            || oplog
                .dag()
                .get_lamport(&ID::new(peer, start))
                .is_none_or(|lamport| step.ends_before(lamport))
        {
            continue;
        }
        'changes: for change in oplog.iter_changes(IdSpan::new(peer, start, end)) {
            for op in change.ops().iter() {
                if op.counter < start {
                    continue;
                }
                let lamport = change.lamport + (op.counter - change.id.counter) as Lamport;
                if step.ends_before(lamport) {
                    break 'changes;
                }
                f(op, IdLp::new(peer, lamport));
            }
        }
    }
}

/// Rule 3 (context/undo-log.md, "What undo shows"): for each wanted
/// [`Target`], the highest op of another peer that may have lost to an op of
/// the step. One [`for_each_possible_loser`] pass finds the winning loser per
/// slot and extracts its value directly from the scanned op.
#[derive(Default)]
pub(crate) struct LoserScan {
    // Two levels, so matching a scanned map op clones no key.
    map_keys: FxHashMap<ContainerIdx, FxHashMap<InternalString, usize>>,
    /// Element, and whether its position (not its value) is wanted.
    elements: FxHashMap<(ContainerIdx, CompactIdLp, bool), usize>,
    slots: usize,
}

/// A target's highest losing op and the value it wrote (`None`: a map delete
/// or a movable-list move).
pub(crate) type Loser = Option<(IdLp, Option<LoroValue>)>;

impl LoserScan {
    /// Ask for `target`'s loser; returns its slot in [`Self::run`]'s result.
    pub(crate) fn want(&mut self, target: Target) -> usize {
        let next = self.slots;
        let slot = match target {
            Target::MapKey(idx, key) => *self
                .map_keys
                .entry(idx)
                .or_default()
                .entry(key.clone())
                .or_insert(next),
            Target::ListValue(idx, elem) => {
                *self.elements.entry((idx, elem, false)).or_insert(next)
            }
            Target::ListPosition(idx, elem) => {
                *self.elements.entry((idx, elem, true)).or_insert(next)
            }
        };
        if slot == next {
            self.slots += 1;
        }
        slot
    }

    fn slot(&self, target: Target) -> Option<usize> {
        match target {
            Target::MapKey(idx, key) => self.map_keys.get(&idx)?.get(key).copied(),
            Target::ListValue(idx, elem) => self.elements.get(&(idx, elem, false)).copied(),
            Target::ListPosition(idx, elem) => self.elements.get(&(idx, elem, true)).copied(),
        }
    }

    fn value(op: &Op) -> Option<LoroValue> {
        match &op.content {
            InnerContent::Map(set) => set.value.clone(),
            InnerContent::List(InnerListOp::Set(set)) => Some(set.value.clone()),
            InnerContent::List(InnerListOp::Move { .. }) => None,
            _ => unreachable!("only map, list set, and list move ops fill a slot"),
        }
    }

    /// The highest losing op per slot, indexed by slot. Empty when nothing
    /// was wanted.
    pub(crate) fn run(&self, oplog: &OpLog, step: &StepOps, deps: &Frontiers) -> Vec<Loser> {
        if self.slots == 0 {
            return Vec::new();
        }
        let mut best: Vec<Loser> = vec![None; self.slots];
        for_each_possible_loser(oplog, step, deps, |op, idlp| {
            let Some(slot) = Target::match_loser(op).and_then(|t| self.slot(t)) else {
                return;
            };
            if best[slot].as_ref().is_none_or(|(b, _)| idlp > *b) {
                best[slot] = Some((idlp, Self::value(op)));
            }
        });
        best
    }
}

/// A map key the step writes (a map container, or a tree node's metadata
/// map), kept by [`keep_owned_map_keys`].
struct MapWrite {
    /// The container the step writes: the diff's, through the remap.
    idx: ContainerIdx,
    /// The diff's container. (Kept by id: the container is not registered
    /// in the arena for this, so that a dry run of the stage registers
    /// nothing, `undo::dead_steps`.)
    diff_cid: ContainerID,
    key: InternalString,
    /// The op whose value the step writes back; `None` when it unsets the key.
    restored: Option<IdLp>,
}

/// Rule 1 for map keys: drop each key whose winner the step does not own.
/// Reads one state entry per key, on the container the write lands on: an
/// earlier step may have recreated the diff's container as a copy, and
/// another peer may have written the copy since. Only maps recreated from their
/// full contents skip this check.
fn keep_owned_map_keys(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    rule: &Ownership,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
) -> Vec<MapWrite> {
    let mut writes = Vec::new();
    let mut state = doc.state.lock();
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Map(map) = d else {
            continue;
        };
        let Some(idx) = doc.arena.id_to_idx(resolve(container_remap, cid)) else {
            continue;
        };
        // A recreated map needs every key. A retained map still has
        // winners, even when a deleted tree node hides it.
        if !state.recovery(idx).keeps_state() {
            continue;
        }
        state.with_state(idx, |s| {
            let Some(current) = s.as_map_state() else {
                return;
            };
            map.updated.retain(|key, value| {
                let winner = current.get_map_value(key).map(|v| v.idlp());
                if winner.is_some_and(|w| !rule.owns_value(w)) {
                    return false;
                }
                let restored = (value.idlp.lamport != Lamport::MAX).then_some(value.idlp);
                writes.push(MapWrite {
                    idx,
                    diff_cid: cid.clone(),
                    key: key.clone(),
                    restored,
                });
                true
            });
        });
    }
    writes
}

/// Rule 3 for map keys: a losing write that outranks the value the diff
/// restores (the value at the step's deps) is written instead. Returns the
/// losing child containers, which come back as copies ([`append_copies`]).
fn take_losing_map_writes(
    diff: &mut DiffBatch,
    writes: &mut [MapWrite],
    slots: Vec<usize>,
    found: &[Loser],
) -> Vec<ContainerID> {
    let mut copies = Vec::new();
    for (w, slot) in writes.iter_mut().zip(slots) {
        let Some((id, value)) = &found[slot] else {
            continue;
        };
        // The deps value (or nothing) outranks the losing write.
        if w.restored.is_some_and(|r| r > *id) {
            continue;
        }
        if let Some(LoroValue::Container(child)) = value {
            if child.is_mergeable() {
                continue;
            }
            copies.push(child.clone());
        }
        let Some(Diff::Map(map)) = diff.cid_to_events.get_mut(&w.diff_cid) else {
            continue;
        };
        map.updated.insert(
            w.key.clone(),
            ResolvedMapValue {
                value: value.clone().map(ValueOrHandler::Value),
                idlp: *id,
            },
        );
        w.restored = Some(*id);
    }
    copies
}

/// A losing child container comes back as a copy: an op can only hold the
/// child it creates (the encodings carry a child's type, and its id is the
/// op's id), so the target gets a new child with the loser's current
/// contents, and the remap maps the loser to it, as undo does for a deleted
/// child it recreates. Appends the contents, parents first, after the entries
/// that hold them.
fn append_copies(doc: &LoroDoc, diff: &mut DiffBatch, copies: Vec<ContainerID>) {
    if copies.is_empty() {
        return;
    }
    for (idx, child_diff) in doc.state.lock().full_states_below(copies) {
        let cid = doc.arena.idx_to_id(idx).unwrap();
        if !diff.cid_to_events.contains_key(&cid) {
            diff.upsert(cid, child_diff);
        }
    }
}

/// Rule 1 for tree node positions: the step's items for a node (`Delete`,
/// `Create` or `Move`) are applied only while the node's winning move is one
/// the step owns. A deleted a subtree and undid that; B then moved the node
/// that came back. A's redo is "delete the node again", but the node is where
/// B put it now, so the redo leaves it, and everything below it, alone
/// (context/undo-tree-revive.md). This peer's own later moves do not protect
/// a node, and neither do a peer's edits of its metadata.
///
/// A tree that is recreated comes back whole, like a recreated map: the step
/// reverts the deletion it wrote and recreates every node, whoever placed it.
///
/// Returns, per node the step puts back, the op whose placement that
/// restores (rule 2). For a live tree `placed_by` has it for the step's deps,
/// and the last item of a node is the one that restores that placement. For
/// a tree that is recreated it is the placement the dead original still has
/// in the state.
fn keep_owned_tree_positions(
    doc: &LoroDoc,
    diff: &mut DiffBatch,
    rule: &Ownership,
    container_remap: &FxHashMap<ContainerID, ContainerID>,
    placed_by: &tree_revive::Placements,
) -> TreeRestores {
    let mut restores = TreeRestores::default();
    if !diff
        .cid_to_events
        .values()
        .any(|d| matches!(d, Diff::Tree(_)))
    {
        return restores;
    }
    let mut state = doc.app_state().lock();
    let mut emptied = Vec::new();
    for (cid, d) in diff.cid_to_events.iter_mut() {
        let Diff::Tree(items) = d else {
            continue;
        };
        let Some(idx) = doc.arena.id_to_idx(resolve(container_remap, cid)) else {
            continue;
        };
        let comes_back_whole = !state.recovery(idx).keeps_state();
        let Some(tree) = state.container_state_mut(idx).as_tree_state() else {
            continue;
        };
        // The node as it is in this tree now, through the remap.
        let node_now = |target: TreeID| {
            let meta = target.associated_meta_container();
            TreeID::from_meta_container(resolve(container_remap, &meta)).unwrap_or(target)
        };
        if !comes_back_whole {
            // A node's winner is read once: its first item sees the state as
            // it is now, and the step's later items for it follow that one.
            let mut owned: FxHashMap<TreeID, bool> = FxHashMap::default();
            items.diff.retain(|item| {
                *owned.entry(item.target).or_insert_with(|| {
                    tree.get_last_move_idlp(&node_now(item.target))
                        .is_none_or(|winner| rule.owns_position(winner))
                })
            });
        }
        let mut seen = FxHashSet::default();
        for item in items.iter().rev() {
            if !seen.insert(item.target) || matches!(item.action, TreeExternalDiff::Delete { .. }) {
                continue;
            }
            let by = if comes_back_whole {
                tree.get_last_move_idlp(&node_now(item.target))
            } else {
                placed_by.get(&(cid.clone(), item.target)).copied()
            };
            if let Some(by) = by {
                restores.insert(item.target, by);
            }
        }
        if items.is_empty() {
            emptied.push(cid.clone());
        }
    }
    diff.remove_containers(&emptied);
    restores
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{loro::ExportMode, state::IndexType, HandlerTrait};
    use loro_common::HasId;

    /// A map key, a movable-list value and a movable-list position, each with
    /// a concurrent write that lost to the step: one pass over the other
    /// peer's ops finds all three.
    #[test]
    fn one_scan_serves_every_kind() {
        let a = LoroDoc::new_auto_commit();
        a.set_peer_id(2).unwrap();
        let b = LoroDoc::new_auto_commit();
        b.set_peer_id(1).unwrap();
        let list = a.get_movable_list("l");
        list.push(0.into()).unwrap();
        list.push(1.into()).unwrap();
        a.commit_then_renew();
        b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
        let list_idx = a.arena.register_container(&list.id());
        let deps = a.oplog_frontiers();
        let start = a.oplog_vv().get(&2).copied().unwrap();
        let elem = a.state.lock().with_state(list_idx, |s| {
            s.as_movable_list_state()
                .unwrap()
                .get_elem_id_at(0, IndexType::ForUser)
                .unwrap()
        });

        // B's writes have the lamports of A's and a lower peer id: they lose.
        for doc in [&b, &a] {
            let theirs = doc.peer_id() == 1;
            let value = if theirs { "theirs" } else { "mine" };
            doc.get_map("m").insert("k", value).unwrap();
            let list = doc.get_movable_list("l");
            list.set(0, value).unwrap();
            list.mov(0, 1).unwrap();
            doc.commit_then_renew();
        }
        a.import(&b.export(ExportMode::Snapshot).unwrap()).unwrap();
        assert_eq!(a.get_map("m").get("k").unwrap(), "mine".into());

        let span = IdSpan::new(2, start, a.oplog_vv().get(&2).copied().unwrap());
        let oplog = a.oplog.lock();
        let step = StepOps::new(&oplog, span).unwrap();
        let mut visited = 0;
        for_each_possible_loser(&oplog, &step, &deps, |_, idlp| {
            assert_eq!(idlp.peer, 1);
            visited += 1;
        });
        assert_eq!(visited, 3);

        let map = a.arena.register_container(&a.get_map("m").id());
        let key = InternalString::from("k");
        let mut scan = LoserScan::default();
        let k = scan.want(Target::MapKey(map, &key));
        let v = scan.want(Target::ListValue(list_idx, elem));
        let p = scan.want(Target::ListPosition(list_idx, elem));
        assert_eq!(scan.want(Target::MapKey(map, &key)), k);
        let found = scan.run(&oplog, &step, &deps);
        let first = oplog.get_lamport_at(span.id_start()).unwrap();
        assert_eq!(
            found,
            vec![
                Some((IdLp::new(1, first), Some("theirs".into()))),
                Some((IdLp::new(1, first + 1), Some("theirs".into()))),
                Some((IdLp::new(1, first + 2), None)),
            ]
        );
        assert_eq!([k, v, p], [0, 1, 2]);
    }
}
