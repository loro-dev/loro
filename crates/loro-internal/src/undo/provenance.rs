//! Which ops an undo or redo step may revert.
//!
//! A step may revert an op only when this peer wrote it as part of the step
//! and it is still in effect: the winning op of its target (a map key, a
//! movable-list element's value, a text style key on a character, a tree
//! node's metadata key). If another peer's op wins, the step leaves the target
//! alone. An op that an undo/redo wrote to restore an earlier value keeps that
//! value's provenance, so later steps still see another peer's restored value
//! as that peer's. See context/undo-log.md, "Which ops an undo may revert".
//!
//! This module holds the rule's two facts, a step's ops ([`StepOps`]) and
//! what was restored from what ([`Provenance`]). `undo::ownership` applies
//! the rule to a step.

use std::sync::{Arc, Weak};

use loro_common::{
    CompactIdLp, Counter, FxHashMap, FxHashSet, HasIdSpan, IdLp, IdSpan, InternalString, Lamport,
    PeerID, TreeID, ID,
};
use smallvec::SmallVec;

use crate::{
    container::{
        idx::ContainerIdx,
        richtext::{richtext_state::StyleOpCoverage, StyleKey},
    },
    state::DocState,
    txn::{RestoreKey, RestoreTarget},
    OpLog,
};

/// The ops of one undo/redo step: a counter span of the peer that recorded it.
///
/// A peer's lamports strictly increase with its counters (each op depends on
/// the peer's previous one), so the span's ops are exactly that peer's ops in
/// the lamport range of its first and last op. Membership needs no history
/// lookup, only the two lamports.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StepOps {
    peer: PeerID,
    first: Lamport,
    last: Lamport,
}

impl StepOps {
    /// `None` if the op log does not have the span.
    pub(crate) fn new(oplog: &OpLog, span: IdSpan) -> Option<Self> {
        if span.counter.start >= span.counter.end {
            return None;
        }
        Some(Self {
            peer: span.peer,
            first: oplog.get_lamport_at(ID::new(span.peer, span.counter.start))?,
            last: oplog.get_lamport_at(span.id_last())?,
        })
    }

    pub(crate) fn contains(&self, op: IdLp) -> bool {
        op.peer == self.peer && self.first <= op.lamport && op.lamport <= self.last
    }

    /// Whether `op`, a later op of this peer, came after all of the step's.
    pub(crate) fn is_before(&self, op: IdLp) -> bool {
        op.peer == self.peer && self.last < op.lamport
    }

    pub(crate) fn is_own_peer(&self, peer: PeerID) -> bool {
        peer == self.peer
    }

    /// Whether an op with `lamport` is too late to have lost to an op of the step.
    pub(crate) fn ends_before(&self, lamport: Lamport) -> bool {
        self.last < lamport
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SingleTargetKey {
    MapKey(ContainerIdx, InternalString),
    MovableElem(ContainerIdx, CompactIdLp),
    TreeNode(ContainerIdx, TreeID),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TextStyleTargetKey {
    container: ContainerIdx,
    style_key: InternalString,
}

/// Interns merged `pinned_by` span slices via weak references so repeated
/// covered text-style entries sharing the same older overlapping step set
/// reuse one allocation without retaining dead slices.
#[derive(Clone, Debug, Default)]
struct PinnedPool {
    entries: SmallVec<[Weak<[(Counter, Counter)]>; 4]>,
}

impl PartialEq for PinnedPool {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for PinnedPool {}

impl PinnedPool {
    fn intern(&mut self, pins: &[(Counter, Counter)]) -> Arc<[(Counter, Counter)]> {
        let mut found: Option<Arc<[(Counter, Counter)]>> = None;
        self.entries.retain(|w| {
            let Some(arc) = w.upgrade() else {
                return false;
            };
            if found.is_none() && &*arc == pins {
                found = Some(arc);
            }
            true
        });
        if let Some(arc) = found {
            return arc;
        }
        let arc: Arc<[(Counter, Counter)]> = Arc::from(pins);
        self.entries.push(Arc::downgrade(&arc));
        arc
    }

    fn prune_dead(&mut self) {
        self.entries.retain(|w| w.strong_count() > 0);
        if self.entries.is_empty() && self.entries.spilled() {
            self.entries = SmallVec::new();
        }
    }

    fn estimated_extra_bytes(&self) -> usize {
        if self.entries.spilled() {
            self.entries.capacity() * std::mem::size_of::<Weak<[(Counter, Counter)]>>()
        } else {
            0
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RestoreLink {
    /// The op whose value/position `written` restored. May be path-compressed
    /// past expired intermediate hops that no live or future step can contain.
    source: IdLp,
    /// Counter span `[written_start, written_end)` of `written` (always of this
    /// UndoManager's current peer).
    written_start: Counter,
    written_end: Counter,
    /// Once a later op or remote overwrite supersedes `written`, `written` can
    /// be dropped once no live step overlaps `[written_start, valid_until)` and
    /// none of `pinned_by` remains on the stacks.
    valid_until: Option<Counter>,
    /// Merged, sorted, disjoint counter spans of older live steps whose CRDT
    /// anchor span overlapped `written` when this expandable text style became
    /// covered (shared via `Arc` across entries with identical pin sets).
    /// `None` for all non-expandable / disjoint / non-text entries.
    pinned_by: Option<Arc<[(Counter, Counter)]>>,
}

/// An older live step on `undo_stack`/`redo_stack` that may style a text
/// container touched by the step that just applied.
#[derive(Clone, Debug)]
pub(crate) struct OlderStyleStep {
    pub(crate) span: (Counter, Counter),
    pub(crate) lamports: Option<(Lamport, Lamport)>,
    /// Specific `(container, style_key)` if known, or `None` for `Unknown`.
    pub(crate) target: Option<(ContainerIdx, InternalString)>,
}

/// Whether the half-open interval `[start, end)` overlaps any interval in
/// `live_spans` (which must be sorted, disjoint, non-empty half-open spans).
#[inline]
fn overlaps_any(live_spans: &[(Counter, Counter)], start: Counter, end: Counter) -> bool {
    let idx = live_spans.partition_point(|&(_, s_end)| s_end <= start);
    idx < live_spans.len() && live_spans[idx].0 < end
}

/// Which counter spans were removed from `undo_stack`/`redo_stack` since the
/// last provenance prune pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RemovedSpans {
    /// No stack item was removed.
    #[default]
    None,
    /// Every removed item lies within the half-open counter range `[start, end)`.
    Range(Counter, Counter),
    /// Arbitrary or whole-stack removal (e.g. `clear_undo`/`clear_redo`/dead-step skip).
    Any,
}

impl RemovedSpans {
    #[inline]
    pub(super) fn record_span(&mut self, start: Counter, end: Counter) {
        if start >= end {
            return;
        }
        *self = match *self {
            Self::None => Self::Range(start, end),
            Self::Range(s, e) => Self::Range(s.min(start), e.max(end)),
            Self::Any => Self::Any,
        };
    }

    #[inline]
    pub(super) fn record_any(&mut self) {
        *self = Self::Any;
    }

    #[inline]
    pub(super) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[inline]
    fn overlaps(&self, start: Counter, end: Counter) -> bool {
        match *self {
            Self::None => false,
            Self::Range(rs, re) => rs < end && start < re,
            Self::Any => true,
        }
    }
}

#[inline]
fn extend_watch_opt(watch: &mut Option<(Counter, Counter)>, start: Counter, end: Counter) {
    if start >= end {
        return;
    }
    *watch = Some(match *watch {
        Some((min_s, max_e)) => (min_s.min(start), max_e.max(end)),
        None => (start, end),
    });
}

/// For each op an undo/redo wrote to restore a value, the op that wrote that
/// value. Shared by all container kinds; op ids are unique across them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Provenance {
    restored_from: FxHashMap<IdLp, RestoreLink>,
    /// Latest non-superseded restore op per single-winner target.
    latest_single: FxHashMap<SingleTargetKey, IdLp>,
    /// Non-superseded restore ops per `(text_container, style_key)`.
    active_text_styles: FxHashMap<TextStyleTargetKey, SmallVec<[IdLp; 2]>>,
    /// Weak interning pool for shared `pinned_by` slices.
    pinned_pool: PinnedPool,
    /// Number of entries in `restored_from` with `valid_until.is_some()`.
    superseded_count: usize,
    /// True when at least one entry may still point to another key in
    /// `restored_from`.
    has_chains: bool,
    /// True when a new chain or superseded entry was added since the last
    /// `prune` pass, so `prune` should run even if no stack item was removed.
    prune_dirty: bool,
    /// Bounding half-open range `[min_start, max_end)` of all spans that keep
    /// any superseded entry or chain hop alive. Stack removals disjoint from
    /// this range cannot release any entry or shorten any chain.
    watch_range: Option<(Counter, Counter)>,
}

impl Provenance {
    pub(super) fn estimated_bytes(&self) -> usize {
        let links = self.restored_from.capacity() * std::mem::size_of::<(IdLp, RestoreLink)>();
        let mut seen_pinned: FxHashSet<usize> = FxHashSet::default();
        let mut pinned = 0usize;
        for link in self.restored_from.values() {
            if let Some(arc) = &link.pinned_by {
                let ptr = Arc::as_ptr(arc).cast::<()>() as usize;
                if seen_pinned.insert(ptr) {
                    pinned += arc.len() * std::mem::size_of::<(Counter, Counter)>()
                        + 2 * std::mem::size_of::<usize>();
                }
            }
        }
        let singles =
            self.latest_single.capacity() * std::mem::size_of::<(SingleTargetKey, IdLp)>();
        let text_table = self.active_text_styles.capacity()
            * std::mem::size_of::<(TextStyleTargetKey, SmallVec<[IdLp; 2]>)>();
        let text_spilled: usize = self
            .active_text_styles
            .values()
            .map(|ops| {
                if ops.spilled() {
                    ops.capacity() * std::mem::size_of::<IdLp>()
                } else {
                    0
                }
            })
            .sum();
        links
            + pinned
            + self.pinned_pool.estimated_extra_bytes()
            + singles
            + text_table
            + text_spilled
    }

    #[cfg(test)]
    pub(super) fn pinned_span_stats(&self) -> (usize, usize, usize) {
        let mut total_spans = 0usize;
        let mut unique_spans = 0usize;
        let mut distinct_arcs: FxHashSet<usize> = FxHashSet::default();
        for link in self.restored_from.values() {
            if let Some(arc) = &link.pinned_by {
                total_spans += arc.len();
                if distinct_arcs.insert(Arc::as_ptr(arc).cast::<()>() as usize) {
                    unique_spans += arc.len();
                }
            }
        }
        (total_spans, unique_spans, distinct_arcs.len())
    }

    #[inline]
    pub(super) fn needs_prune(&self, removed: RemovedSpans) -> bool {
        if self.superseded_count == 0 && !self.has_chains {
            return false;
        }
        if self.prune_dirty {
            return true;
        }
        self.watch_range
            .is_some_and(|(s, e)| removed.overlaps(s, e))
    }

    #[inline]
    pub(super) fn has_single_targets(&self) -> bool {
        !self.latest_single.is_empty()
    }

    fn mark_superseded(
        &mut self,
        op: IdLp,
        valid_until: Counter,
        pinned_by: Option<Arc<[(Counter, Counter)]>>,
    ) {
        let Some(link) = self.restored_from.get_mut(&op) else {
            return;
        };
        let written_start = link.written_start;
        let valid_until = valid_until.max(link.written_end);
        let mut updated = false;
        if let Some(existing) = link.valid_until {
            if valid_until < existing {
                link.valid_until = Some(valid_until);
                self.prune_dirty = true;
                updated = true;
            }
            if pinned_by.is_none() && link.pinned_by.is_some() {
                link.pinned_by = None;
                self.prune_dirty = true;
                updated = true;
            }
        } else {
            link.valid_until = Some(valid_until);
            link.pinned_by = pinned_by;
            self.superseded_count += 1;
            self.prune_dirty = true;
            updated = true;
        }
        if updated {
            extend_watch_opt(&mut self.watch_range, written_start, valid_until);
            if let Some(pins) = self
                .restored_from
                .get(&op)
                .and_then(|l| l.pinned_by.as_deref())
            {
                for &(s, e) in pins {
                    extend_watch_opt(&mut self.watch_range, s, e);
                }
            }
        }
    }

    /// Mark any tracked restore op for `(container, key)` superseded when a
    /// remote import changes that map key's winning op to `winner_idlp`.
    pub(super) fn supersede_map_key_by_remote(
        &mut self,
        container: ContainerIdx,
        key: &InternalString,
        winner_idlp: IdLp,
        next_counter: Counter,
    ) {
        if self.latest_single.is_empty() {
            return;
        }
        let target = SingleTargetKey::MapKey(container, key.clone());
        if self
            .latest_single
            .get(&target)
            .is_some_and(|&prev_id| prev_id != winner_idlp)
        {
            if let Some(prev_id) = self.latest_single.remove(&target) {
                self.mark_superseded(prev_id, next_counter, None);
            }
        }
    }

    /// Re-check active text style restore ops on the `(text_container, style_key)`
    /// pairs touched by the undo/redo step that just applied. Any prior restore
    /// op that now wins on zero text characters is marked superseded, pinned
    /// only by older live steps whose CRDT style anchor span overlaps it (or
    /// conservatively when a step's style span is unknown / remapped).
    pub(crate) fn recheck_text_style_coverage(
        &mut self,
        state: &mut DocState,
        peer: PeerID,
        touched: &[(ContainerIdx, InternalString, Counter)],
        older_steps: &[OlderStyleStep],
        match_any_container: bool,
    ) {
        for (container, style_key, written_end) in touched {
            let target = TextStyleTargetKey {
                container: *container,
                style_key: style_key.clone(),
            };
            let Some(ops) = self.active_text_styles.get_mut(&target) else {
                continue;
            };
            if ops.is_empty() {
                self.active_text_styles.remove(&target);
                continue;
            }
            let key = StyleKey::Key(style_key.clone());
            let mut superseded: SmallVec<[(IdLp, Option<Arc<[(Counter, Counter)]>>); 4]> =
                SmallVec::new();
            let restored_from = &self.restored_from;
            let pinned_pool = &mut self.pinned_pool;
            let _ = state.with_state_mut(*container, |container_state| {
                let Some(richtext) = container_state.as_richtext_state_mut() else {
                    return;
                };
                let inner = richtext.inner_mut();
                ops.retain(|op_id| {
                    let op_id = *op_id;
                    match inner.style_op_coverage(&key, op_id) {
                        StyleOpCoverage::Winning => true,
                        StyleOpCoverage::Absent => {
                            superseded.push((op_id, None));
                            false
                        }
                        StyleOpCoverage::Covered { span, expandable } => {
                            let pinned = if !expandable || older_steps.is_empty() {
                                None
                            } else {
                                let written_start = restored_from
                                    .get(&op_id)
                                    .map_or(Counter::MAX, |l| l.written_start);
                                let mut pins: SmallVec<[(Counter, Counter); 4]> = SmallVec::new();
                                for step in older_steps {
                                    if step.span.1 > written_start {
                                        continue;
                                    }
                                    let overlaps = match &step.target {
                                        None => true,
                                        Some((step_c, step_k)) => {
                                            if step_k != style_key {
                                                false
                                            } else if *step_c != *container {
                                                match_any_container
                                            } else {
                                                match step.lamports {
                                                    Some((first_lp, last_lp)) => inner
                                                        .has_active_style_overlapping(
                                                            &key,
                                                            peer,
                                                            first_lp,
                                                            last_lp,
                                                            span.clone(),
                                                        ),
                                                    None => true,
                                                }
                                            }
                                        }
                                    };
                                    if overlaps {
                                        pins.push(step.span);
                                    }
                                }
                                if pins.is_empty() {
                                    None
                                } else {
                                    // Merge overlapping/adjacent half-open spans without crossing
                                    // uncovered gaps: any-overlap against the union is identical.
                                    pins.sort_unstable_by_key(|&(s, _)| s);
                                    let mut merged_len = 0usize;
                                    for i in 0..pins.len() {
                                        let (start, end) = pins[i];
                                        if merged_len > 0 && start <= pins[merged_len - 1].1 {
                                            pins[merged_len - 1].1 =
                                                pins[merged_len - 1].1.max(end);
                                        } else {
                                            pins[merged_len] = (start, end);
                                            merged_len += 1;
                                        }
                                    }
                                    pins.truncate(merged_len);
                                    Some(pinned_pool.intern(&pins))
                                }
                            };
                            superseded.push((op_id, pinned));
                            false
                        }
                    }
                });
            });
            if ops.is_empty() {
                self.active_text_styles.remove(&target);
            }
            for (op_id, pinned) in superseded {
                self.mark_superseded(op_id, *written_end, pinned);
            }
        }
    }

    /// Compress restore chains past intermediate hops that no live or future
    /// step can contain, and drop superseded entries whose lifetime no live
    /// step overlaps (and whose overlapping older style steps have left the
    /// stacks).
    ///
    /// Returns `true` if any entry was removed.
    pub(super) fn prune(&mut self, live_spans: &[(Counter, Counter)]) -> bool {
        self.prune_dirty = false;
        if self.restored_from.is_empty() || (self.superseded_count == 0 && !self.has_chains) {
            self.watch_range = None;
            return false;
        }
        debug_assert!(live_spans
            .windows(2)
            .all(|w| w[0].0 < w[0].1 && w[0].1 <= w[1].0 && w[1].0 < w[1].1));

        let mut next_watch: Option<(Counter, Counter)> = None;
        let mut updates: SmallVec<[(IdLp, IdLp); 8]> = SmallVec::new();
        let mut any_chain_left = false;
        for (&written, link) in &self.restored_from {
            let mut cur = link.source;
            while let Some(next) = self.restored_from.get(&cur) {
                if overlaps_any(live_spans, next.written_start, next.written_end) {
                    any_chain_left = true;
                    extend_watch_opt(&mut next_watch, next.written_start, next.written_end);
                    break;
                }
                cur = next.source;
            }
            if cur != link.source {
                updates.push((written, cur));
            }
        }
        for (written, new_source) in updates {
            if let Some(link) = self.restored_from.get_mut(&written) {
                link.source = new_source;
            }
        }

        let mut removed = false;
        if self.superseded_count > 0 {
            let superseded_count = &mut self.superseded_count;
            self.restored_from.retain(|_, link| {
                let Some(valid_until) = link.valid_until else {
                    return true;
                };
                let mut kept = false;
                if overlaps_any(live_spans, link.written_start, valid_until) {
                    extend_watch_opt(&mut next_watch, link.written_start, valid_until);
                    kept = true;
                }
                if let Some(pins) = link.pinned_by.as_deref() {
                    for &(s, e) in pins {
                        if overlaps_any(live_spans, s, e) {
                            extend_watch_opt(&mut next_watch, s, e);
                            kept = true;
                        }
                    }
                }
                if kept {
                    return true;
                }
                *superseded_count -= 1;
                removed = true;
                false
            });
        }
        self.has_chains = any_chain_left;
        self.watch_range = next_watch;

        if self.restored_from.is_empty() {
            self.restored_from = FxHashMap::default();
            self.latest_single = FxHashMap::default();
            self.active_text_styles = FxHashMap::default();
            self.pinned_pool = PinnedPool::default();
            self.superseded_count = 0;
            self.has_chains = false;
            self.watch_range = None;
        } else if removed {
            self.pinned_pool.prune_dead();
            if self.restored_from.capacity() > 8
                && self.restored_from.len() * 2 < self.restored_from.capacity()
            {
                self.restored_from.shrink_to_fit();
            }
            if self.latest_single.capacity() > 8
                && self.latest_single.len() * 2 < self.latest_single.capacity()
            {
                self.latest_single.shrink_to_fit();
            }
            if self.active_text_styles.capacity() > 8
                && self.active_text_styles.len() * 2 < self.active_text_styles.capacity()
            {
                self.active_text_styles.shrink_to_fit();
            }
        }
        debug_assert!(
            (self.superseded_count == 0 && !self.has_chains) || self.watch_range.is_some()
        );
        removed
    }

    /// `written`, an op an undo/redo step just applied, restored the value
    /// `restored` had written. Only for a new op (the target's winner
    /// changed), which is what the transaction logs ([`Self::record_log`]).
    pub(crate) fn record_restore(
        &mut self,
        written: IdLp,
        written_start: Counter,
        written_end: Counter,
        container: Option<ContainerIdx>,
        restored: RestoreTarget,
    ) {
        let written_end = written_end.max(written_start + 1);
        let single_key = container.and_then(|c| match &restored.key {
            RestoreKey::MapKey(k) => Some(SingleTargetKey::MapKey(c, k.clone())),
            RestoreKey::MovableElem(e) => Some(SingleTargetKey::MovableElem(c, *e)),
            RestoreKey::TreeNode(n) => Some(SingleTargetKey::TreeNode(c, *n)),
            RestoreKey::TextStyle(_) | RestoreKey::Copied => None,
        });

        let Some(restored_op) = restored.op else {
            // Reverted to unset / no-style: supersedes any previous restore on
            // the same single-winner target without inserting a new entry.
            if let Some(key) = single_key {
                if let Some(prev_id) = self.latest_single.remove(&key) {
                    self.mark_superseded(prev_id, written_end, None);
                }
            }
            return;
        };

        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        assert!(
            restored_op.lamport < written.lamport,
            "undo provenance: {written:?} cannot restore the later {restored_op:?}"
        );

        let tracked_span = self
            .restored_from
            .get(&restored_op)
            .map(|l| (l.written_start, l.written_end));
        if tracked_span.is_none() && restored_op.peer == written.peer {
            // A restore of a plain local op always ends at this peer, so we
            // don't store it, while still superseding any prior remote restore
            // on the same single-winner target.
            if let Some(key) = single_key {
                if let Some(prev_id) = self.latest_single.remove(&key) {
                    self.mark_superseded(prev_id, written_end, None);
                }
            }
            return;
        }

        if let Some((s, e)) = tracked_span {
            self.has_chains = true;
            self.prune_dirty = true;
            extend_watch_opt(&mut self.watch_range, s, e);
        }
        if let Some(key) = single_key {
            if let Some(prev_id) = self.latest_single.insert(key, written) {
                if prev_id != written {
                    self.mark_superseded(prev_id, written_end, None);
                }
            }
        } else if let (Some(c), RestoreKey::TextStyle(style_key)) = (container, restored.key) {
            let entry = self
                .active_text_styles
                .entry(TextStyleTargetKey {
                    container: c,
                    style_key,
                })
                .or_default();
            if !entry.contains(&written) {
                entry.push(written);
            }
        }

        if let Some(replaced) = self.restored_from.insert(
            written,
            RestoreLink {
                source: restored_op,
                written_start,
                written_end,
                valid_until: None,
                pinned_by: None,
            },
        ) {
            if replaced.valid_until.is_some() {
                self.superseded_count -= 1;
            }
        }
    }

    /// Record what a finished step's transaction logged
    /// (`Transaction::take_restore_log`): values in `values`, movable-list and
    /// tree positions in `positions`.
    ///
    /// Returns the distinct `(text_container, style_key, max_written_end)`
    /// tuples written in this step so the caller can recheck which older text
    /// style ops are now completely covered.
    pub(crate) fn record_log(
        values: &mut Self,
        positions: &mut Self,
        log: Vec<crate::txn::RecordedRestore>,
    ) -> SmallVec<[(ContainerIdx, InternalString, Counter); 2]> {
        let mut touched_text_styles: SmallVec<[(ContainerIdx, InternalString, Counter); 2]> =
            SmallVec::new();
        for entry in log {
            if let Some(restored) = entry.restores.value {
                if let (Some(c), RestoreKey::TextStyle(style_key)) =
                    (entry.container, &restored.key)
                {
                    let end = entry.written_end.max(entry.written_start + 1);
                    if let Some(existing) = touched_text_styles
                        .iter_mut()
                        .find(|(ec, ek, _)| *ec == c && ek == style_key)
                    {
                        existing.2 = existing.2.max(end);
                    } else {
                        touched_text_styles.push((c, style_key.clone(), end));
                    }
                }
                values.record_restore(
                    entry.written,
                    entry.written_start,
                    entry.written_end,
                    entry.container,
                    restored,
                );
            }
            if let Some(restored) = entry.restores.position {
                positions.record_restore(
                    entry.written,
                    entry.written_start,
                    entry.written_end,
                    entry.container,
                    restored,
                );
            }
        }
        touched_text_styles
    }

    /// Rule 1 (context/undo-log.md, "Which ops an undo may revert"): whether
    /// `step` may revert `winner`, the op in effect now on a target it would
    /// write.
    ///
    /// Walks `winner`'s restore chain: `winner`, the op it was written to
    /// restore, the op that one restored, and so on (the chain descends in
    /// lamport, so it ends).
    ///
    /// - `true` as soon as an op of the chain is one of `step`'s ops;
    /// - otherwise `true` if the chain ends at an op of `step`'s peer (an op
    ///   that restores nothing): this peer's other ops count as in effect;
    /// - `false` if it ends at another peer's op, also when this peer's undo
    ///   or redo wrote that value back.
    ///
    /// Why this peer's other ops count: an undo whose inverse changes nothing
    /// visible (a delete of a deleted key, a set to the same value) writes no
    /// op, so its item's op keeps winning after the item was undone, and the
    /// next undo must still revert the target.
    ///
    /// Cost: one hash probe per restore in the chain (usually zero or one).
    pub(crate) fn is_own_effective_op(&self, step: &StepOps, winner: IdLp) -> bool {
        let mut op = winner;
        loop {
            if step.contains(op) {
                return true;
            }
            match self.restored_from.get(&op) {
                Some(&ref link) => op = link.source,
                None => return op.peer == step.peer,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::Restores;

    fn map_target(op: IdLp, key: &str) -> RestoreTarget {
        RestoreTarget {
            op: Some(op),
            key: RestoreKey::MapKey(key.into()),
        }
    }

    fn copied_target(op: IdLp) -> RestoreTarget {
        RestoreTarget {
            op: Some(op),
            key: RestoreKey::Copied,
        }
    }

    #[test]
    fn pruning_compresses_expired_hops_and_drops_superseded_intermediates() {
        let mut p = Provenance::default();
        let remote = IdLp::new(2, 1);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        let c1 = Some(ContainerIdx::from_index_and_type(
            1,
            loro_common::ContainerType::Map,
        ));

        // Plain local restore is not stored at all.
        p.record_restore(local(5), 4, 5, c0, map_target(local(4), "x"));
        assert!(p.restored_from.is_empty());

        // Remote chain on (c0, "x"): local(2) [1..2) -> remote, local(4) [3..4) -> local(2).
        p.record_restore(local(2), 1, 2, c0, map_target(remote, "x"));
        p.record_restore(local(4), 3, 4, c0, map_target(local(2), "x"));
        // Separate untouched remote entry on (c1, "y").
        p.record_restore(local(6), 5, 6, c1, map_target(remote, "y"));

        // While [1..2) is still live, local(4) must NOT bypass local(2) so
        // step.contains(local(2)) still matches.
        p.prune(&[(1, 2), (3, 4)]);
        assert!(p.is_own_effective_op(&step(1, 2, 2), local(4)));
        assert!(!p.is_own_effective_op(&step(1, 0, 0), local(4)));
        assert!(p.restored_from.contains_key(&local(2)));

        // Once [1..2) leaves live spans, local(4) compresses directly to remote,
        // while local(2) stays until [1..4) is no longer overlapped by [3..4).
        p.prune(&[(3, 4)]);
        assert_eq!(p.restored_from[&local(4)].source, remote);
        assert!(p.restored_from.contains_key(&local(2)));
        // Disjoint stack removals outside [1..4) need not prune; overlapping ones do.
        assert!(!p.needs_prune(RemovedSpans::None));
        assert!(!p.needs_prune(RemovedSpans::Range(0, 1)));
        assert!(!p.needs_prune(RemovedSpans::Range(4, 10)));
        assert!(p.needs_prune(RemovedSpans::Range(3, 4)));
        assert!(p.needs_prune(RemovedSpans::Any));

        // Once live spans move past [1..4) (even with an older live step [0..1)),
        // superseded local(2) is dropped, while local(4) and untouched local(6) remain.
        assert!(p.prune(&[(0, 1), (4, 5)]));
        assert!(!p.restored_from.contains_key(&local(2)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(4)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(6)));
        assert!(p.is_own_effective_op(&step(1, 6, 6), local(6)));
        assert!(!p.needs_prune(RemovedSpans::None));
        assert!(!p.needs_prune(RemovedSpans::Any));
    }

    #[test]
    fn new_remote_restore_on_same_map_key_supersedes_previous_restore() {
        let mut p = Provenance::default();
        let remote1 = IdLp::new(2, 1);
        let remote2 = IdLp::new(2, 5);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));

        p.record_restore(local(2), 1, 2, c0, map_target(remote1, "x"));
        p.record_restore(local(3), 2, 3, c0, map_target(remote1, "y"));
        // Later round restores a brand-new remote op on "x" (not local(2)).
        p.record_restore(local(6), 5, 6, c0, map_target(remote2, "x"));

        // Once live spans pass [1..6), local(2) is dropped, while "y" stays intact.
        assert!(p.prune(&[(6, 7)]));
        assert!(!p.restored_from.contains_key(&local(2)));
        assert!(p.restored_from.contains_key(&local(3)));
        assert!(p.restored_from.contains_key(&local(6)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(3)));
        assert!(!p.is_own_effective_op(&step(1, 7, 8), local(6)));
    }

    #[test]
    fn non_superseding_or_cross_container_restore_keeps_previous_entry() {
        let mut p = Provenance::default();
        let remote = IdLp::new(2, 1);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        let c1 = Some(ContainerIdx::from_index_and_type(
            1,
            loro_common::ContainerType::Map,
        ));

        // Copied (recreated element / node):
        p.record_restore(local(2), 1, 2, c0, copied_target(remote));
        p.record_restore(local(4), 3, 4, c0, copied_target(local(2)));
        // Cross-container copy (M1 -> M2):
        p.record_restore(local(6), 5, 6, c0, map_target(remote, "k"));
        p.record_restore(local(8), 7, 8, c1, map_target(local(6), "k"));

        p.prune(&[(10, 11)]);
        // Chains compress to remote, but neither local(2) nor local(6) is dropped.
        assert_eq!(p.restored_from[&local(4)].source, remote);
        assert_eq!(p.restored_from[&local(8)].source, remote);
        assert!(p.restored_from.contains_key(&local(2)));
        assert!(p.restored_from.contains_key(&local(6)));
        assert!(!p.is_own_effective_op(&step(1, 10, 11), local(2)));
        assert!(!p.is_own_effective_op(&step(1, 10, 11), local(6)));
    }

    fn step(peer: PeerID, first: Lamport, last: Lamport) -> StepOps {
        StepOps { peer, first, last }
    }

    /// An op an undo/redo step writes while a restore is announced is logged
    /// with it by the transaction; nothing else is.
    #[test]
    fn an_op_written_while_restoring_is_recorded() {
        let doc = crate::LoroDoc::new_auto_commit();
        doc.set_peer_id(1).unwrap();
        // Restores are only announced while an undo manager is attached.
        let _undo = crate::UndoManager::new(&doc);
        let map = doc.get_map("m");
        map.insert("k", 1).unwrap();
        let theirs = Restores::map_value(Some(IdLp::new(2, 0)), "k".into());
        // Not a recording transaction yet: announcing does nothing.
        doc.with_undo_restores(theirs.clone(), || map.insert("k", 2))
            .unwrap();
        doc.txn
            .lock()
            .as_mut()
            .unwrap()
            .record_restores(Default::default());
        doc.with_undo_restores(theirs.clone(), || map.insert("k", 3))
            .unwrap();
        // A write that emits no op leaves nothing for the next op to take.
        doc.with_undo_restores(theirs.clone(), || Ok(())).unwrap();
        map.insert("j", 4).unwrap();
        let log = doc.txn.lock().as_mut().unwrap().take_restore_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].written, IdLp::new(1, 2));
        assert_eq!(log[0].restores, theirs);

        let mut provenance = (Provenance::default(), Provenance::default());
        Provenance::record_log(&mut provenance.0, &mut provenance.1, log);
        assert!(!provenance
            .0
            .is_own_effective_op(&step(1, 0, 0), IdLp::new(1, 2)));
        assert_eq!(provenance.1, Provenance::default());
    }

    #[test]
    fn a_restored_op_counts_as_the_op_it_restored() {
        let mut p = Provenance::default();
        let theirs = IdLp::new(2, 5);
        let mine = IdLp::new(1, 3);
        let undo_write = IdLp::new(1, 9);
        let redo_write = IdLp::new(1, 12);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        p.record_restore(undo_write, 8, 9, c0, map_target(theirs, "x"));
        p.record_restore(redo_write, 11, 12, c0, map_target(undo_write, "x"));

        // The step that wrote `mine` no longer owns the target: the undo wrote
        // their value back.
        assert!(!p.is_own_effective_op(&step(1, 3, 3), undo_write));
        // An op of this peer outside the step still counts as its own.
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 7)));
        // The undo step that wrote `undo_write` does (redo reverts it).
        assert!(p.is_own_effective_op(&step(1, 9, 9), undo_write));
        assert!(p.is_own_effective_op(&step(1, 9, 9), redo_write));
        // A restore of my own op is still mine.
        p.record_restore(IdLp::new(1, 20), 19, 20, c0, map_target(mine, "x"));
        assert!(p.is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 20)));
        // Another peer's winner is never the step's.
        assert!(!p.is_own_effective_op(&step(1, 0, 100), theirs));
    }
}
