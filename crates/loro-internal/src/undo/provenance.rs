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
//! what was restored from what ([`ProvenancePair`]). `undo::ownership`
//! applies the rule to a step.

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
    txn::{PositionRestoreTarget, RecordedRestore, ValueRestoreTarget},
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

/// Non-empty half-open counter span `[start, end)` (`start < end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NonEmptySpan {
    start: Counter,
    end: Counter,
}

impl NonEmptySpan {
    #[inline]
    pub(super) fn new(start: Counter, end: Counter) -> Option<Self> {
        (start < end).then_some(Self { start, end })
    }

    #[inline]
    pub(super) fn from_clamped(start: Counter, end: Counter) -> Self {
        Self {
            start,
            end: end.max(start + 1),
        }
    }

    #[inline]
    pub(super) fn start(self) -> Counter {
        self.start
    }

    #[inline]
    pub(super) fn end(self) -> Counter {
        self.end
    }

    #[inline]
    pub(super) fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    #[inline]
    pub(super) fn merge_hull(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// Sorts and merges overlapping/adjacent half-open spans in place without
/// bridging uncovered gaps.
pub(super) fn merge_spans<A: smallvec::Array<Item = NonEmptySpan>>(spans: &mut SmallVec<A>) {
    spans.sort_unstable_by_key(|s| s.start);
    let mut merged_len = 0usize;
    for i in 0..spans.len() {
        let span = spans[i];
        if merged_len > 0 && span.start <= spans[merged_len - 1].end {
            spans[merged_len - 1].end = spans[merged_len - 1].end.max(span.end);
        } else {
            spans[merged_len] = span;
            merged_len += 1;
        }
    }
    spans.truncate(merged_len);
}

#[inline]
fn extend_hull(hull: &mut Option<NonEmptySpan>, span: NonEmptySpan) {
    *hull = Some(match *hull {
        Some(existing) => existing.merge_hull(span),
        None => span,
    });
}

/// Whether `target` overlaps any interval in `live_spans` (which must be
/// sorted, disjoint, non-empty half-open spans).
#[inline]
fn overlaps_any(live_spans: &[NonEmptySpan], target: NonEmptySpan) -> bool {
    let idx = live_spans.partition_point(|s| s.end <= target.start);
    idx < live_spans.len() && live_spans[idx].start < target.end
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
    entries: SmallVec<[Weak<[NonEmptySpan]>; 4]>,
}

impl PinnedPool {
    fn intern(&mut self, pins: &[NonEmptySpan]) -> Arc<[NonEmptySpan]> {
        let mut found: Option<Arc<[NonEmptySpan]>> = None;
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
        let arc: Arc<[NonEmptySpan]> = Arc::from(pins);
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
            self.entries.capacity() * std::mem::size_of::<Weak<[NonEmptySpan]>>()
        } else {
            0
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkState {
    Active,
    /// Once a later op or remote overwrite supersedes `written`, `written` can
    /// be dropped once no live step overlaps `[written.start, valid_until)` and
    /// none of `pinned_by` remains on the stacks. `pinned_by` holds merged,
    /// sorted, disjoint spans (shared via `Arc`) for expandable text styles.
    Superseded {
        valid_until: Counter,
        pinned_by: Option<Arc<[NonEmptySpan]>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RestoreLink {
    /// The op whose value/position `written` restored. May be path-compressed
    /// past expired intermediate hops that no live or future step can contain.
    source: IdLp,
    /// Counter span of `written` (always of this UndoManager's current peer).
    written: NonEmptySpan,
    state: LinkState,
}

/// An older live step on `undo_stack`/`redo_stack` that may style a text
/// container touched by the step that just applied.
#[derive(Clone, Debug)]
pub(super) enum OlderStyleStep {
    Unknown {
        span: NonEmptySpan,
    },
    Known {
        span: NonEmptySpan,
        container: ContainerIdx,
        style_key: InternalString,
        lamports: Option<(Lamport, Lamport)>,
    },
}

impl OlderStyleStep {
    #[inline]
    fn span(&self) -> NonEmptySpan {
        match self {
            Self::Unknown { span } | Self::Known { span, .. } => *span,
        }
    }
}

/// Which counter spans were removed from `undo_stack`/`redo_stack` since the
/// last provenance prune pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RemovedSpans {
    /// No stack item was removed.
    #[default]
    None,
    /// Every removed item lies within `span`.
    Range(NonEmptySpan),
    /// Arbitrary or whole-stack removal (e.g. `clear_undo`/`clear_redo`/dead-step skip).
    Any,
}

impl RemovedSpans {
    #[inline]
    pub(super) fn record_span(&mut self, span: NonEmptySpan) {
        *self = match *self {
            Self::None => Self::Range(span),
            Self::Range(existing) => Self::Range(existing.merge_hull(span)),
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
    fn overlaps(&self, target: NonEmptySpan) -> bool {
        match *self {
            Self::None => false,
            Self::Range(range) => range.overlaps(target),
            Self::Any => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PruneState {
    #[default]
    Idle,
    Active {
        superseded_count: usize,
        has_chains: bool,
        /// `None` = dirty (needs prune even without stack removals);
        /// `Some(w)` = clean watch hull of all spans keeping entries/chains alive.
        watch: Option<NonEmptySpan>,
    },
}

impl PruneState {
    #[inline]
    fn needs_prune(self, removed: RemovedSpans) -> bool {
        match self {
            Self::Idle => false,
            Self::Active { watch: None, .. } => true,
            Self::Active { watch: Some(w), .. } => removed.overlaps(w),
        }
    }
}

fn shrink_map_if_sparse<K: Eq + std::hash::Hash, V>(map: &mut FxHashMap<K, V>) {
    if map.capacity() > 8 && map.len() * 2 < map.capacity() {
        map.shrink_to_fit();
    }
}

/// Consecutive equal gaps in the ids of fully covered style restores.
/// `first` keeps the ordinary link and owns the pins for this run. Both
/// endpoints are inclusive. Intervening ids off the exact stride are holes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinnedStyleRun {
    first: IdLp,
    last: Lamport,
    stride: Lamport,
}

/// Three adjacent writers plus a separate pin set for one of them fit
/// in four lists. This bounds a miss to four binary searches. Displaced
/// candidates keep their ordinary links and all existing runs stay valid.
const MAX_PINNED_LISTS: usize = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PinnedStyleList {
    runs: Vec<PinnedStyleRun>,
    /// Newer than every run in this list. The link stays in restored_from.
    pending: Option<IdLp>,
}

impl PinnedStyleList {
    fn last(&self) -> Lamport {
        self.pending.map_or_else(
            || self.runs.last().map_or(0, |run| run.last),
            |id| id.lamport,
        )
    }

    fn find(&self, op: IdLp) -> Option<IdLp> {
        let i = self.runs.partition_point(|r| r.last < op.lamport);
        let run = self.runs.get(i)?;
        (op.peer == run.first.peer
            && op.lamport > run.first.lamport
            && (op.lamport - run.first.lamport).is_multiple_of(run.stride))
        .then_some(run.first)
    }
}

/// Core restore provenance table shared by values and positions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProvenanceCore {
    restored_from: FxHashMap<IdLp, RestoreLink>,
    /// Within each list, runs are disjoint and sorted.
    pinned_styles: Vec<PinnedStyleList>,
    /// Older links that expire out of order keep ordinary hash entries.
    last_candidate: Lamport,
    /// Latest non-superseded restore op per single-winner target.
    latest_single: FxHashMap<SingleTargetKey, IdLp>,
    prune_state: PruneState,
}

impl ProvenanceCore {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.restored_from.is_empty() && self.latest_single.is_empty()
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        let links = self.restored_from.capacity() * std::mem::size_of::<(IdLp, RestoreLink)>();
        let mut seen_pinned: FxHashSet<usize> = FxHashSet::default();
        let mut pinned = 0usize;
        for link in self.restored_from.values() {
            if let LinkState::Superseded {
                pinned_by: Some(arc),
                ..
            } = &link.state
            {
                let ptr = Arc::as_ptr(arc).cast::<()>() as usize;
                if seen_pinned.insert(ptr) {
                    pinned += arc.len() * std::mem::size_of::<NonEmptySpan>()
                        + 2 * std::mem::size_of::<usize>();
                }
            }
        }
        let singles =
            self.latest_single.capacity() * std::mem::size_of::<(SingleTargetKey, IdLp)>();
        links
            + pinned
            + singles
            + self.pinned_styles.capacity() * std::mem::size_of::<PinnedStyleList>()
            + self
                .pinned_styles
                .iter()
                .map(|list| list.runs.capacity())
                .sum::<usize>()
                * std::mem::size_of::<PinnedStyleRun>()
    }

    #[cfg(test)]
    pub(super) fn pinned_span_stats(&self) -> (usize, usize, usize) {
        let mut total_spans = 0usize;
        let mut unique_spans = 0usize;
        let mut distinct_arcs: FxHashSet<usize> = FxHashSet::default();
        for link in self.restored_from.values() {
            if let LinkState::Superseded {
                pinned_by: Some(arc),
                ..
            } = &link.state
            {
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
        self.prune_state.needs_prune(removed)
    }

    #[inline]
    pub(super) fn has_single_targets(&self) -> bool {
        !self.latest_single.is_empty()
    }

    fn supersede_single(&mut self, key: &SingleTargetKey, valid_until: Counter) {
        if let Some(prev_id) = self.latest_single.remove(key) {
            self.mark_superseded(prev_id, valid_until, None);
        }
    }

    fn mark_superseded(
        &mut self,
        op: IdLp,
        valid_until: Counter,
        pinned_by: Option<Arc<[NonEmptySpan]>>,
    ) {
        let Some(link) = self.restored_from.get_mut(&op) else {
            return;
        };
        let valid_until = valid_until.max(link.written.end);
        let mut became_superseded = false;
        let mut changed = false;
        match &mut link.state {
            LinkState::Active => {
                link.state = LinkState::Superseded {
                    valid_until,
                    pinned_by,
                };
                became_superseded = true;
                changed = true;
            }
            LinkState::Superseded {
                valid_until: existing,
                pinned_by: existing_pins,
            } => {
                if valid_until < *existing {
                    *existing = valid_until;
                    changed = true;
                }
                if pinned_by.is_none() && existing_pins.is_some() {
                    *existing_pins = None;
                    changed = true;
                }
            }
        }
        if changed {
            self.prune_state = match self.prune_state {
                PruneState::Idle => PruneState::Active {
                    superseded_count: usize::from(became_superseded),
                    has_chains: false,
                    watch: None,
                },
                PruneState::Active {
                    superseded_count,
                    has_chains,
                    ..
                } => PruneState::Active {
                    superseded_count: superseded_count + usize::from(became_superseded),
                    has_chains,
                    watch: None,
                },
            };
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
            self.supersede_single(&target, next_counter);
        }
    }

    fn pinned_style(&self, op: IdLp) -> Option<&RestoreLink> {
        self.pinned_styles
            .iter()
            .find_map(|list| list.find(op))
            .map(|first| &self.restored_from[&first])
    }

    /// Once a restore's own lifetime has ended, only older steps can need
    /// its original writer, e.g. for a concurrent insert between two anchors.
    /// Links to the same writer kept by the same live steps may share one
    /// entry. Pruned stack items never return under their original ids.
    fn compact_pinned_styles(&mut self, ready: &mut [IdLp], live: &[NonEmptySpan]) -> usize {
        fn pins<'a>(
            link: &'a RestoreLink,
            live: &'a [NonEmptySpan],
        ) -> impl Iterator<Item = &'a NonEmptySpan> {
            let LinkState::Superseded {
                pinned_by: Some(pins),
                ..
            } = &link.state
            else {
                unreachable!("only covered styles have pinned links")
            };
            pins.iter().filter(|&&pin| overlaps_any(live, pin))
        }

        self.pinned_styles.retain_mut(|list| {
            if list
                .pending
                .is_some_and(|id| !self.restored_from.contains_key(&id))
            {
                list.pending = None;
            }
            let old_len = list.runs.len();
            list.runs
                .retain(|run| self.restored_from.contains_key(&run.first));
            if list.runs.len() < old_len && list.runs.len() * 2 < list.runs.capacity() {
                list.runs.shrink_to_fit();
            }
            list.pending.is_some() || !list.runs.is_empty()
        });
        if self.pinned_styles.is_empty() {
            self.pinned_styles = Vec::new();
        }

        ready.sort_unstable();
        let Some(last) = ready.last() else { return 0 };
        self.last_candidate = last.lamport;
        let mut removed = 0;
        for &id in ready.iter() {
            let compatible = |first: IdLp| {
                let a = &self.restored_from[&first];
                let b = &self.restored_from[&id];
                first.peer == id.peer && a.source == b.source && pins(a, live).eq(pins(b, live))
            };
            // Each candidate is newer than all ids previously considered.
            // Prefer extending an exact run over starting a second one.
            let extend = self
                .pinned_styles
                .iter_mut()
                .filter(|list| list.pending.is_none())
                .filter_map(|list| list.runs.last_mut())
                .find(|run| id.lamport - run.last == run.stride && compatible(run.first));
            if let Some(run) = extend {
                run.last = id.lamport;
            } else if let Some(list) = self
                .pinned_styles
                .iter_mut()
                .find(|list| list.pending.is_some_and(compatible))
            {
                let first = list.pending.take().unwrap();
                list.runs.push(PinnedStyleRun {
                    first,
                    last: id.lamport,
                    stride: id.lamport - first.lamport,
                });
            } else {
                // A displaced unpaired id stays an ordinary hash entry.
                if self.pinned_styles.len() < MAX_PINNED_LISTS {
                    self.pinned_styles.push(PinnedStyleList {
                        pending: Some(id),
                        runs: Vec::new(),
                    });
                } else {
                    self.pinned_styles
                        .iter_mut()
                        .min_by_key(|list| list.last())
                        .unwrap()
                        .pending = Some(id);
                }
                continue;
            }
            self.restored_from.remove(&id);
            removed += 1;
        }
        removed
    }

    /// Compress restore chains past intermediate hops that no live or future
    /// step can contain, and drop superseded entries whose lifetime no live
    /// step overlaps (and whose overlapping older style steps have left the
    /// stacks).
    ///
    /// Returns `true` if any entry was removed.
    pub(super) fn prune(&mut self, live_spans: &[NonEmptySpan]) -> bool {
        let PruneState::Active {
            mut superseded_count,
            has_chains,
            ..
        } = self.prune_state
        else {
            return false;
        };
        if self.restored_from.is_empty() || (superseded_count == 0 && !has_chains) {
            self.prune_state = PruneState::Idle;
            return false;
        }
        debug_assert!(live_spans.windows(2).all(|w| w[0].end <= w[1].start));

        let mut next_watch: Option<NonEmptySpan> = None;
        let mut any_chain_left = false;
        if has_chains {
            let mut updates: SmallVec<[(IdLp, IdLp); 8]> = SmallVec::new();
            for (&written, link) in &self.restored_from {
                let mut cur = link.source;
                while let Some(next) = self.restored_from.get(&cur) {
                    if overlaps_any(live_spans, next.written) {
                        any_chain_left = true;
                        extend_hull(&mut next_watch, next.written);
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
        }

        let mut removed = false;
        if superseded_count > 0 {
            let mut ready = SmallVec::<[IdLp; 4]>::new();
            self.restored_from.retain(|&id, link| {
                let LinkState::Superseded {
                    valid_until,
                    pinned_by,
                } = &link.state
                else {
                    return true;
                };
                let window = NonEmptySpan::from_clamped(link.written.start, *valid_until);
                let in_window = overlaps_any(live_spans, window);
                let mut kept = in_window;
                if in_window {
                    extend_hull(&mut next_watch, window);
                }
                if let Some(pins) = pinned_by.as_deref() {
                    for &pin in pins {
                        if overlaps_any(live_spans, pin) {
                            extend_hull(&mut next_watch, pin);
                            kept = true;
                        }
                    }
                }
                if kept {
                    // Preserve live chain hops and all writes that any
                    // current or future step could still contain.
                    if !in_window && id.lamport > self.last_candidate {
                        ready.push(id);
                    }
                    return true;
                }
                superseded_count -= 1;
                removed = true;
                false
            });
            // An intermediate restore may still be a live step. Only
            // share links that point all the way to their original op.
            ready.retain(|id| {
                let source = self.restored_from[id].source;
                !self.restored_from.contains_key(&source)
            });
            let packed = self.compact_pinned_styles(&mut ready, live_spans);
            superseded_count -= packed;
            removed |= packed > 0;
        }

        if self.restored_from.is_empty() {
            self.restored_from = FxHashMap::default();
            self.last_candidate = 0;
            self.latest_single = FxHashMap::default();
            self.prune_state = PruneState::Idle;
        } else {
            if removed {
                shrink_map_if_sparse(&mut self.restored_from);
                shrink_map_if_sparse(&mut self.latest_single);
            }
            if superseded_count == 0 && !any_chain_left {
                self.prune_state = PruneState::Idle;
            } else {
                debug_assert!(next_watch.is_some());
                self.prune_state = PruneState::Active {
                    superseded_count,
                    has_chains: any_chain_left,
                    watch: next_watch,
                };
            }
        }
        removed
    }

    fn record_restore_inner(
        &mut self,
        written: IdLp,
        written_span: NonEmptySpan,
        single_key: Option<SingleTargetKey>,
        restored_op: Option<IdLp>,
        keep_local_style: bool,
    ) -> bool {
        let Some(restored_op) = restored_op else {
            // Reverted to unset / no-style: supersedes any previous restore on
            // the same single-winner target without inserting a new entry.
            if let Some(key) = single_key {
                self.supersede_single(&key, written_span.end);
            }
            return false;
        };

        // A new op's lamport is above every op it can restore, so chains
        // strictly descend and `is_own_effective_op` terminates.
        assert!(
            restored_op.lamport < written.lamport,
            "undo provenance: {written:?} cannot restore the later {restored_op:?}"
        );

        // A compacted hop has expired and points directly to a terminal op.
        // Copy the source so a new link survives expiry of the old pins.
        let restored_op = self
            .pinned_style(restored_op)
            .map_or(restored_op, |link| link.source);
        let is_chain = self.restored_from.contains_key(&restored_op);
        if !is_chain && restored_op.peer == written.peer && !keep_local_style {
            // Only text styles need the exact local restore source.
            if let Some(key) = single_key {
                self.supersede_single(&key, written_span.end);
            }
            return false;
        }

        if is_chain {
            self.prune_state = match self.prune_state {
                PruneState::Idle => PruneState::Active {
                    superseded_count: 0,
                    has_chains: true,
                    watch: None,
                },
                PruneState::Active {
                    superseded_count, ..
                } => PruneState::Active {
                    superseded_count,
                    has_chains: true,
                    watch: None,
                },
            };
        }
        if let Some(key) = single_key {
            if let Some(prev_id) = self.latest_single.insert(key, written) {
                if prev_id != written {
                    self.mark_superseded(prev_id, written_span.end, None);
                }
            }
        }

        if let Some(replaced) = self.restored_from.insert(
            written,
            RestoreLink {
                source: restored_op,
                written: written_span,
                state: LinkState::Active,
            },
        ) {
            if matches!(replaced.state, LinkState::Superseded { .. }) {
                if let PruneState::Active {
                    superseded_count,
                    has_chains,
                    watch,
                } = &mut self.prune_state
                {
                    *superseded_count -= 1;
                    if *superseded_count == 0 && !*has_chains {
                        self.prune_state = PruneState::Idle;
                    } else {
                        *watch = None;
                    }
                }
            }
        }
        true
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
    /// One hash probe per restore, then at most `MAX_PINNED_LISTS` binary
    /// searches of covered styles on a miss. A run always points to a terminal op.
    pub(crate) fn is_own_effective_op(&self, step: &StepOps, winner: IdLp) -> bool {
        self.effective_op(step, winner).peer == step.peer
    }

    /// The writes of a live step cannot be compacted in a pinned run.
    pub(super) fn has_live_restore(&self, op: IdLp) -> bool {
        self.restored_from.contains_key(&op)
    }

    /// Stop at the first write of this step, even when that write was
    /// itself a restore. Redo must recognize its undo's own write.
    pub(super) fn effective_op(&self, step: &StepOps, mut op: IdLp) -> IdLp {
        while !step.contains(op) {
            let Some(link) = self
                .restored_from
                .get(&op)
                .or_else(|| self.pinned_style(op))
            else {
                break;
            };
            op = link.source;
        }
        op
    }
}

/// Text-style-only coverage index paired with [`ProvenancePair::values`].
/// Positions never need coverage queries or a pin interning pool.
#[derive(Clone, Debug, Default)]
pub(crate) struct TextStyleCoverageIndex {
    /// Non-superseded restore ops per `(text_container, style_key)`.
    active_text_styles: FxHashMap<TextStyleTargetKey, SmallVec<[IdLp; 2]>>,
    /// Weak interning pool for shared `pinned_by` slices.
    pinned_pool: PinnedPool,
}

#[cfg(test)]
impl PartialEq for TextStyleCoverageIndex {
    fn eq(&self, other: &Self) -> bool {
        self.active_text_styles == other.active_text_styles
    }
}

#[cfg(test)]
impl Eq for TextStyleCoverageIndex {}

impl TextStyleCoverageIndex {
    pub(super) fn estimated_bytes(&self) -> usize {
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
        text_table + text_spilled + self.pinned_pool.estimated_extra_bytes()
    }
}

/// Value and position restore provenance for one `UndoManager`.
#[derive(Clone, Debug, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct ProvenancePair {
    pub(crate) values: ProvenanceCore,
    pub(crate) text_styles: TextStyleCoverageIndex,
    pub(crate) positions: ProvenanceCore,
    /// A step gave up a mark without changing its value. Its physical
    /// winner remains in the document; older steps consult the preceding
    /// covering marks at the current CRDT anchors.
    pub(super) relinquished: FxHashMap<IdLp, (Lamport, Counter)>,
}

impl ProvenancePair {
    pub(crate) fn relinquish(&mut self, ids: FxHashSet<IdLp>, step: StepOps, start: Counter) {
        for id in ids {
            self.relinquished.insert(id, (step.first, start));
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.values.estimated_bytes()
            + self.text_styles.estimated_bytes()
            + self.positions.estimated_bytes()
            + self.relinquished.capacity() * std::mem::size_of::<(IdLp, (Lamport, Counter))>()
    }

    #[inline]
    pub(super) fn needs_prune(&self, removed: RemovedSpans) -> bool {
        self.values.needs_prune(removed)
            || self.positions.needs_prune(removed)
            || (!removed.is_none() && !self.relinquished.is_empty())
    }

    pub(super) fn prune(&mut self, live_spans: &[NonEmptySpan], removed: RemovedSpans) -> bool {
        let mut changed = false;
        if !self.relinquished.is_empty() {
            let before = self.relinquished.len();
            self.relinquished
                .retain(|_, (_, until)| live_spans.first().is_some_and(|s| s.start < *until));
            changed = self.relinquished.len() != before;
            shrink_map_if_sparse(&mut self.relinquished);
        }
        if self.values.needs_prune(removed) && self.values.prune(live_spans) {
            changed = true;
            if self.values.restored_from.is_empty() {
                self.text_styles = TextStyleCoverageIndex::default();
            } else {
                self.text_styles.pinned_pool.prune_dead();
                shrink_map_if_sparse(&mut self.text_styles.active_text_styles);
            }
        }
        if self.positions.needs_prune(removed) && self.positions.prune(live_spans) {
            changed = true;
        }
        changed
    }

    /// Re-check active text style restore ops on the `(text_container, style_key)`
    /// pairs touched by the undo/redo step that just applied. Any prior restore
    /// op that now wins on zero text characters is marked superseded.
    /// Expandable marks can still win on late inserts. Pin local sources
    /// for the steps they restore and remote sources for steps with
    /// overlapping anchors. Unknown and remapped steps stay conservative.
    pub(super) fn recheck_text_style_coverage(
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
            let Some(ops) = self.text_styles.active_text_styles.get_mut(&target) else {
                continue;
            };
            if ops.is_empty() {
                self.text_styles.active_text_styles.remove(&target);
                continue;
            }
            let key = StyleKey::Key(style_key.clone());
            let mut superseded: SmallVec<[(IdLp, Option<Arc<[NonEmptySpan]>>); 4]> =
                SmallVec::new();
            let restored_from = &self.values.restored_from;
            let pinned_pool = &mut self.text_styles.pinned_pool;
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
                                    .map_or(Counter::MAX, |l| l.written.start);
                                let mut pins: SmallVec<[NonEmptySpan; 4]> = SmallVec::new();
                                for step in older_steps {
                                    let step_span = step.span();
                                    if step_span.end > written_start {
                                        continue;
                                    }
                                    let overlaps = match step {
                                        OlderStyleStep::Known { style_key: k, .. }
                                            if k != style_key =>
                                        {
                                            false
                                        }
                                        OlderStyleStep::Known { container: c, .. }
                                            if c != container =>
                                        {
                                            match_any_container
                                        }
                                        OlderStyleStep::Known {
                                            lamports: Some((first, last)),
                                            ..
                                        } => {
                                            let step = StepOps {
                                                peer,
                                                first: *first,
                                                last: *last,
                                            };
                                            let source = self.values.effective_op(&step, op_id);
                                            // A local restore matters only to the step it
                                            // restores. A remote value still protects any
                                            // older step with overlapping style anchors.
                                            if source.peer == peer {
                                                step.contains(source)
                                            } else {
                                                inner.has_active_style_overlapping(
                                                    &key,
                                                    peer,
                                                    *first,
                                                    *last,
                                                    span.clone(),
                                                )
                                            }
                                        }
                                        _ => true,
                                    };
                                    if overlaps {
                                        pins.push(step_span);
                                    }
                                }
                                if pins.is_empty() {
                                    None
                                } else {
                                    merge_spans(&mut pins);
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
                self.text_styles.active_text_styles.remove(&target);
            }
            for (op_id, pinned) in superseded {
                self.values.mark_superseded(op_id, *written_end, pinned);
            }
        }
    }

    pub(super) fn record_value_restore(
        &mut self,
        written: IdLp,
        written_span: NonEmptySpan,
        container: Option<ContainerIdx>,
        restored: ValueRestoreTarget,
    ) {
        let (single_key, restored_op, text_style_key) = match restored {
            ValueRestoreTarget::MapKey { op, key } => {
                (container.map(|c| SingleTargetKey::MapKey(c, key)), op, None)
            }
            ValueRestoreTarget::MovableElem { op, elem } => (
                container.map(|c| SingleTargetKey::MovableElem(c, elem)),
                op,
                None,
            ),
            ValueRestoreTarget::RecreatedMovableElem { op, old_elem } => {
                if let Some(c) = container {
                    self.values.supersede_single(
                        &SingleTargetKey::MovableElem(c, old_elem),
                        written_span.end,
                    );
                }
                (
                    container.map(|c| {
                        SingleTargetKey::MovableElem(
                            c,
                            CompactIdLp::new(written.peer, written.lamport),
                        )
                    }),
                    Some(op),
                    None,
                )
            }
            ValueRestoreTarget::TextStyle { op, key } => (None, op, container.map(|c| (c, key))),
            ValueRestoreTarget::Copied(op) => (None, Some(op), None),
        };
        if self.values.record_restore_inner(
            written,
            written_span,
            single_key,
            restored_op,
            text_style_key.is_some(),
        ) {
            if let Some((c, style_key)) = text_style_key {
                let entry = self
                    .text_styles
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
        }
    }

    pub(super) fn record_position_restore(
        &mut self,
        written: IdLp,
        written_span: NonEmptySpan,
        container: Option<ContainerIdx>,
        restored: PositionRestoreTarget,
    ) {
        let (single_key, restored_op) = match restored {
            PositionRestoreTarget::MovableElem { op, elem } => {
                (container.map(|c| SingleTargetKey::MovableElem(c, elem)), op)
            }
            PositionRestoreTarget::RecreatedMovableElem { op, old_elem } => {
                if let Some(c) = container {
                    self.positions.supersede_single(
                        &SingleTargetKey::MovableElem(c, old_elem),
                        written_span.end,
                    );
                }
                (
                    container.map(|c| {
                        SingleTargetKey::MovableElem(
                            c,
                            CompactIdLp::new(written.peer, written.lamport),
                        )
                    }),
                    Some(op),
                )
            }
            PositionRestoreTarget::TreeNode { op, node } => {
                (container.map(|c| SingleTargetKey::TreeNode(c, node)), op)
            }
            PositionRestoreTarget::Copied(op) => (None, Some(op)),
        };
        self.positions
            .record_restore_inner(written, written_span, single_key, restored_op, false);
    }

    /// Record what a finished step's transaction logged
    /// (`Transaction::take_restore_log`): values in `self.values`, movable-list
    /// and tree positions in `self.positions`.
    ///
    /// Returns the distinct `(text_container, style_key, max_written_end)`
    /// tuples written in this step so the caller can recheck which older text
    /// style ops are now completely covered.
    pub(crate) fn record_log(
        &mut self,
        log: Vec<RecordedRestore>,
    ) -> SmallVec<[(ContainerIdx, InternalString, Counter); 2]> {
        let mut touched_text_styles: SmallVec<[(ContainerIdx, InternalString, Counter); 2]> =
            SmallVec::new();
        for entry in log {
            let written_span = NonEmptySpan::from_clamped(entry.written_start, entry.written_end);
            if let Some(restored) = entry.restores.value {
                if let (Some(c), ValueRestoreTarget::TextStyle { key, .. }) =
                    (entry.container, &restored)
                {
                    if let Some(existing) = touched_text_styles
                        .iter_mut()
                        .find(|(ec, ek, _)| *ec == c && ek == key)
                    {
                        existing.2 = existing.2.max(written_span.end);
                    } else {
                        touched_text_styles.push((c, key.clone(), written_span.end));
                    }
                }
                self.record_value_restore(entry.written, written_span, entry.container, restored);
            }
            if let Some(restored) = entry.restores.position {
                self.record_position_restore(
                    entry.written,
                    written_span,
                    entry.container,
                    restored,
                );
            }
        }
        touched_text_styles
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::Restores;

    fn span(start: Counter, end: Counter) -> NonEmptySpan {
        NonEmptySpan::new(start, end).expect("non-empty span")
    }

    fn map_target(op: IdLp, key: &str) -> ValueRestoreTarget {
        ValueRestoreTarget::MapKey {
            op: Some(op),
            key: key.into(),
        }
    }

    fn step(peer: PeerID, first: Lamport, last: Lamport) -> StepOps {
        StepOps { peer, first, last }
    }

    #[test]
    fn pinned_pool_merges_adjacent_spans_preserves_gaps_and_shares_arcs() {
        let mut spans: SmallVec<[NonEmptySpan; 4]> =
            smallvec::smallvec![span(4, 6), span(1, 3), span(3, 5)];
        merge_spans(&mut spans);
        assert_eq!(spans.as_slice(), &[span(1, 6)]);

        let mut gapped: SmallVec<[NonEmptySpan; 4]> =
            smallvec::smallvec![span(5, 7), span(1, 3), span(2, 3)];
        merge_spans(&mut gapped);
        assert_eq!(gapped.as_slice(), &[span(1, 3), span(5, 7)]);

        let mut pool = PinnedPool::default();
        let a = pool.intern(&gapped);
        let b = pool.intern(&[span(1, 3), span(5, 7)]);
        assert!(Arc::ptr_eq(&a, &b), "identical pin sets must share one Arc");
        assert_eq!(pool.entries.len(), 1);

        drop(a);
        drop(b);
        pool.prune_dead();
        assert!(pool.entries.is_empty());
        assert_eq!(pool.estimated_extra_bytes(), 0);
    }

    #[test]
    fn pinned_style_runs_preserve_exact_ops_and_references_after_eviction() {
        let mut p = ProvenanceCore::default();
        let local = |lp| IdLp::new(1, lp);
        let (a, b, c) = (IdLp::new(2, 1), IdLp::new(2, 2), IdLp::new(3, 1));
        let (x, y) = (span(0, 1), span(2, 3));
        let links = [
            (10, a, x),
            (14, a, x),
            (15, b, y),
            (18, a, x),
            (23, a, x),
            (27, a, x), // gap changed
            (31, b, x),
            (35, b, x), // same author, different op
            (39, c, x),
            (43, c, x), // different author
            (47, c, y),
            (51, c, y), // different pin
            (55, b, x),
            (59, c, x),
            (63, b, x), // interleaved origins
        ];
        for (lp, source, pin) in links {
            let counter = lp as Counter;
            p.record_restore_inner(
                local(lp),
                span(counter, counter + 1),
                None,
                Some(source),
                true,
            );
            p.mark_superseded(local(lp), counter + 1, Some(Arc::from([pin])));
        }

        // 15 remains live inside the first run, then expires out of order.
        assert!(p.prune(&[x, y, span(15, 16)]));
        // The sixth run joins the interleaved 55 and 63, but never 59.
        assert_eq!(
            p.pinned_styles
                .iter()
                .map(|list| list.runs.len())
                .sum::<usize>(),
            6
        );
        p.prune(&[x, y]);
        for lp in 0..65 {
            let id = local(lp);
            let found = p.restored_from.get(&id).or_else(|| p.pinned_style(id));
            let expected = links.iter().find(|l| l.0 == lp).map(|l| l.1);
            assert_eq!(found.map(|link| link.source), expected, "op {id:?}");
            assert_eq!(
                p.is_own_effective_op(&step(1, 0, 0), id),
                expected.is_none()
            );
            assert!(p.pinned_style(IdLp::new(4, lp)).is_none());
        }

        // Restore both a representative and a compacted op. Neither new
        // restore may depend on x after the step pinning the run leaves.
        p.record_restore_inner(local(65), span(65, 66), None, Some(local(10)), true);
        p.record_restore_inner(local(67), span(67, 68), None, Some(local(14)), true);
        assert!(p.prune(&[y, span(65, 68)]));
        assert_eq!(p.restored_from[&local(65)].source, a);
        assert_eq!(p.restored_from[&local(67)].source, a);
        assert!(!p.restored_from.contains_key(&local(10)));
        assert!(p.pinned_style(local(14)).is_none());
        assert_eq!(p.restored_from[&local(15)].source, b);
        assert_eq!(p.pinned_style(local(51)).unwrap().source, c);
        assert!(p.prune(&[span(65, 68)]));
        assert_eq!(p.pinned_styles.capacity(), 0);
        assert_eq!(p.restored_from.len(), 2);
    }

    #[test]
    fn interleaved_covered_styles_keep_only_their_own_sources_and_pins() {
        let mut p = ProvenanceCore::default();
        let local = |lp| IdLp::new(1, lp);
        let (x, y) = (span(0, 1), span(2, 3));
        let origins = [
            (IdLp::new(2, 2), x),
            (IdLp::new(2, 3), y),
            (IdLp::new(3, 2), x),
            (IdLp::new(3, 2), y),
        ];
        let mut expected = FxHashMap::default();
        for i in 0..256 {
            for (j, (source, pin)) in origins.iter().copied().enumerate() {
                let lp = 8 + i * 12 + j as Lamport * 2;
                let counter = lp as Counter;
                p.record_restore_inner(
                    local(lp),
                    span(counter, counter + 1),
                    None,
                    Some(source),
                    true,
                );
                p.mark_superseded(local(lp), counter + 1, Some(Arc::from([pin])));
                p.prune(&[x, y]);
                expected.insert(local(lp), (source, pin));
            }
        }
        assert_eq!(p.restored_from.len(), origins.len());
        assert_eq!(p.pinned_styles.len(), origins.len());
        assert!(p.pinned_styles.iter().all(|list| list.runs.len() == 1));
        for live in [&[x, y][..], &[y][..], &[][..]] {
            p.prune(live);
            for lp in 0..3080 {
                let id = local(lp);
                let found = p.restored_from.get(&id).or_else(|| p.pinned_style(id));
                let want = expected.get(&id).filter(|(_, pin)| live.contains(pin));
                assert_eq!(
                    found.map(|l| l.source),
                    want.map(|(s, _)| *s),
                    "op {id:?} with {live:?}"
                );
                assert!(p.pinned_style(IdLp::new(2, lp)).is_none());
            }
        }
        assert_eq!(p.estimated_bytes(), 0);
    }

    #[test]
    fn evicting_an_unpaired_candidate_keeps_its_link() {
        let mut p = ProvenanceCore::default();
        let local = |lp| IdLp::new(1, lp);
        let pin = span(0, 1);
        // Every source comes back just after it loses its candidate slot.
        let count = MAX_PINNED_LISTS as Lamport + 1;
        for i in 0..2 * count {
            let lp = 8 + i * 2;
            let counter = lp as Counter;
            let source = IdLp::new(2, i % count);
            p.record_restore_inner(
                local(lp),
                span(counter, counter + 1),
                None,
                Some(source),
                true,
            );
            p.mark_superseded(local(lp), counter + 1, Some(Arc::from([pin])));
            p.prune(&[pin]);
        }
        assert_eq!(p.pinned_styles.len(), MAX_PINNED_LISTS);
        for i in 0..2 * count {
            let id = local(8 + i * 2);
            assert_eq!(p.restored_from[&id].source, IdLp::new(2, i % count));
            assert!(p.pinned_style(id).is_none());
        }
        p.prune(&[]);
        assert_eq!(p.estimated_bytes(), 0);
    }

    #[test]
    fn compacted_local_style_keeps_its_step_across_another_restore() {
        let mut p = ProvenanceCore::default();
        let local = |lp| IdLp::new(1, lp);
        let initial = step(1, 1, 1);
        let pin = span(0, 1);
        for lp in [6, 10, 14] {
            let counter = lp as Counter;
            p.record_restore_inner(
                local(lp),
                span(counter, counter + 1),
                None,
                Some(local(1)),
                true,
            );
            p.mark_superseded(local(lp), counter + 1, Some(Arc::from([pin])));
            p.prune(&[pin]);
        }
        assert_eq!(p.pinned_styles.len(), 1);
        assert_eq!(p.effective_op(&initial, local(10)), local(1));
        assert_eq!(p.effective_op(&initial, local(12)), local(12));
        p.record_restore_inner(local(20), span(20, 21), None, Some(local(10)), true);
        assert_eq!(p.effective_op(&step(1, 20, 20), local(20)), local(20));
        assert_eq!(p.effective_op(&initial, local(20)), local(1));
        p.prune(&[span(20, 21)]);
        assert!(p.pinned_styles.is_empty());
        assert_eq!(p.restored_from[&local(20)].source, local(1));
    }

    #[test]
    fn prune_state_and_watch_hull_track_superseded_and_pinned_spans() {
        let mut p = ProvenancePair::default();
        let remote = IdLp::new(2, 1);
        let local = |lp| IdLp::new(1, lp);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        assert_eq!(p.values.prune_state, PruneState::Idle);
        assert!(!p.values.needs_prune(RemovedSpans::Any));

        p.record_value_restore(local(2), span(1, 2), c0, map_target(remote, "x"));
        assert_eq!(p.values.prune_state, PruneState::Idle);

        // Mark local(2) superseded up to counter 4 and pinned by [0..1) and [6..8).
        let pins = p.text_styles.pinned_pool.intern(&[span(0, 1), span(6, 8)]);
        p.values.mark_superseded(local(2), 4, Some(pins));
        assert!(matches!(
            p.values.prune_state,
            PruneState::Active {
                superseded_count: 1,
                has_chains: false,
                watch: None
            }
        ));
        assert!(p.values.needs_prune(RemovedSpans::None));

        // Prune with live steps [0..1) and [6..8) keeps local(2) with hull [0..8).
        assert!(!p.prune(&[span(0, 1), span(6, 8)], RemovedSpans::None));
        assert_eq!(
            p.values.prune_state,
            PruneState::Active {
                superseded_count: 1,
                has_chains: false,
                watch: Some(span(0, 8)),
            }
        );
        assert!(!p.values.needs_prune(RemovedSpans::Range(span(8, 12))));
        assert!(p.values.needs_prune(RemovedSpans::Range(span(7, 9))));

        // Once [0..1) leaves, watch hull narrows to [6..8).
        assert!(!p.prune(&[span(6, 8)], RemovedSpans::Range(span(0, 1))));
        assert_eq!(
            p.values.prune_state,
            PruneState::Active {
                superseded_count: 1,
                has_chains: false,
                watch: Some(span(6, 8)),
            }
        );

        // Once [6..8) leaves live spans, local(2) is dropped and state returns to Idle.
        assert!(p.prune(&[span(8, 10)], RemovedSpans::Range(span(6, 8))));
        assert!(p.values.is_empty());
        assert_eq!(p.values.prune_state, PruneState::Idle);
    }

    #[test]
    fn pruning_compresses_expired_hops_and_drops_superseded_intermediates() {
        let mut p = ProvenancePair::default();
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
        p.record_value_restore(local(5), span(4, 5), c0, map_target(local(4), "x"));
        assert!(p.values.restored_from.is_empty());

        // Remote chain on (c0, "x"): local(2) [1..2) -> remote, local(4) [3..4) -> local(2).
        p.record_value_restore(local(2), span(1, 2), c0, map_target(remote, "x"));
        p.record_value_restore(local(4), span(3, 4), c0, map_target(local(2), "x"));
        // Separate untouched remote entry on (c1, "y").
        p.record_value_restore(local(6), span(5, 6), c1, map_target(remote, "y"));

        // While [1..2) is still live, local(4) must NOT bypass local(2) so
        // step.contains(local(2)) still matches.
        p.values.prune(&[span(1, 2), span(3, 4)]);
        assert!(p.values.is_own_effective_op(&step(1, 2, 2), local(4)));
        assert!(!p.values.is_own_effective_op(&step(1, 0, 0), local(4)));
        assert!(p.values.restored_from.contains_key(&local(2)));

        // Once [1..2) leaves live spans, local(4) compresses directly to remote,
        // while local(2) stays until [1..4) is no longer overlapped by [3..4).
        p.values.prune(&[span(3, 4)]);
        assert_eq!(p.values.restored_from[&local(4)].source, remote);
        assert!(p.values.restored_from.contains_key(&local(2)));
        // Disjoint stack removals outside [1..4) need not prune; overlapping ones do.
        assert!(!p.values.needs_prune(RemovedSpans::None));
        assert!(!p.values.needs_prune(RemovedSpans::Range(span(0, 1))));
        assert!(!p.values.needs_prune(RemovedSpans::Range(span(4, 10))));
        assert!(p.values.needs_prune(RemovedSpans::Range(span(3, 4))));
        assert!(p.values.needs_prune(RemovedSpans::Any));

        // Once live spans move past [1..4) (even with an older live step [0..1)),
        // superseded local(2) is dropped, while local(4) and untouched local(6) remain.
        assert!(p.values.prune(&[span(0, 1), span(4, 5)]));
        assert!(!p.values.restored_from.contains_key(&local(2)));
        assert!(!p.values.is_own_effective_op(&step(1, 7, 8), local(4)));
        assert!(!p.values.is_own_effective_op(&step(1, 7, 8), local(6)));
        assert!(p.values.is_own_effective_op(&step(1, 6, 6), local(6)));
        assert!(!p.values.needs_prune(RemovedSpans::None));
        assert!(!p.values.needs_prune(RemovedSpans::Any));
    }

    #[test]
    fn new_remote_restore_on_same_map_key_supersedes_previous_restore() {
        let mut p = ProvenancePair::default();
        let remote1 = IdLp::new(2, 1);
        let remote2 = IdLp::new(2, 5);
        let local = |lamport| IdLp::new(1, lamport);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));

        p.record_value_restore(local(2), span(1, 2), c0, map_target(remote1, "x"));
        p.record_value_restore(local(3), span(2, 3), c0, map_target(remote1, "y"));
        // Later round restores a brand-new remote op on "x" (not local(2)).
        p.record_value_restore(local(6), span(5, 6), c0, map_target(remote2, "x"));

        // Once live spans pass [1..6), local(2) is dropped, while "y" stays intact.
        assert!(p.values.prune(&[span(6, 7)]));
        assert!(!p.values.restored_from.contains_key(&local(2)));
        assert!(p.values.restored_from.contains_key(&local(3)));
        assert!(p.values.restored_from.contains_key(&local(6)));
        assert!(!p.values.is_own_effective_op(&step(1, 7, 8), local(3)));
        assert!(!p.values.is_own_effective_op(&step(1, 7, 8), local(6)));
    }

    #[test]
    fn non_superseding_or_cross_container_restore_keeps_previous_entry() {
        let mut p = ProvenancePair::default();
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
        p.record_value_restore(local(2), span(1, 2), c0, ValueRestoreTarget::Copied(remote));
        p.record_value_restore(
            local(4),
            span(3, 4),
            c0,
            ValueRestoreTarget::Copied(local(2)),
        );
        // Cross-container copy (M1 -> M2):
        p.record_value_restore(local(6), span(5, 6), c0, map_target(remote, "k"));
        p.record_value_restore(local(8), span(7, 8), c1, map_target(local(6), "k"));

        p.values.prune(&[span(10, 11)]);
        // Chains compress to remote, but neither local(2) nor local(6) is dropped.
        assert_eq!(p.values.restored_from[&local(4)].source, remote);
        assert_eq!(p.values.restored_from[&local(8)].source, remote);
        assert!(p.values.restored_from.contains_key(&local(2)));
        assert!(p.values.restored_from.contains_key(&local(6)));
        assert!(!p.values.is_own_effective_op(&step(1, 10, 11), local(2)));
        assert!(!p.values.is_own_effective_op(&step(1, 10, 11), local(6)));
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

        let mut provenance = ProvenancePair::default();
        provenance.record_log(log);
        assert!(!provenance
            .values
            .is_own_effective_op(&step(1, 0, 0), IdLp::new(1, 2)));
        assert!(provenance.positions.is_empty());
    }

    #[test]
    fn a_restored_op_counts_as_the_op_it_restored() {
        let mut p = ProvenancePair::default();
        let theirs = IdLp::new(2, 5);
        let mine = IdLp::new(1, 3);
        let undo_write = IdLp::new(1, 9);
        let redo_write = IdLp::new(1, 12);
        let c0 = Some(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::Map,
        ));
        p.record_value_restore(undo_write, span(8, 9), c0, map_target(theirs, "x"));
        p.record_value_restore(redo_write, span(11, 12), c0, map_target(undo_write, "x"));

        // The step that wrote `mine` no longer owns the target: the undo wrote
        // their value back.
        assert!(!p.values.is_own_effective_op(&step(1, 3, 3), undo_write));
        // An op of this peer outside the step still counts as its own.
        assert!(p
            .values
            .is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 7)));
        // The undo step that wrote `undo_write` does (redo reverts it).
        assert!(p.values.is_own_effective_op(&step(1, 9, 9), undo_write));
        assert!(p.values.is_own_effective_op(&step(1, 9, 9), redo_write));
        // A restore of my own op is still mine.
        p.record_value_restore(IdLp::new(1, 20), span(19, 20), c0, map_target(mine, "x"));
        assert!(p
            .values
            .is_own_effective_op(&step(1, 3, 3), IdLp::new(1, 20)));
        // Another peer's winner is never the step's.
        assert!(!p.values.is_own_effective_op(&step(1, 0, 100), theirs));
    }
}
