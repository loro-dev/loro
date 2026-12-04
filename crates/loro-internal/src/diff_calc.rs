use std::{num::NonZeroU32, sync::Arc};

#[cfg(feature = "counter")]
mod counter;
#[cfg(feature = "counter")]
pub(crate) use counter::CounterDiffCalculator;
mod tracker_texts;
mod tracker_values;
pub(super) mod tree;
mod unknown;
use either::Either;
use generic_btree::rle::{HasLength as _, Sliceable as _};
use itertools::Itertools;
use rle::{HasLength as _, Sliceable as _};
use tracker_texts::TrackerTexts;
use tracker_values::TrackerValues;

use enum_dispatch::enum_dispatch;
use loro_common::{
    CompactIdLp, ContainerID, Counter, HasCounterSpan, IdFull, IdLp, IdSpan, LoroValue, PeerID, ID,
};
use loro_delta::DeltaRope;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use tracing::{info_span, instrument};

use crate::{
    change::Lamport,
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::{
            richtext_state::{RichtextStateChunk, TextChunk},
            AnchorType, CrdtRopeDelta, RichtextChunk, RichtextChunkValue, RichtextTracker, StyleOp,
        },
    },
    cursor::AbsolutePosition,
    delta::{
        Delta, DeltaItem, DeltaValue, ElementDelta, MapDelta, MapValue, MovableListInnerDelta,
    },
    event::{DiffVariant, InternalDiff},
    op::{InnerContent, RichOp, SliceWithId},
    span::{HasId, HasLamport},
    version::Frontiers,
    InternalString, VersionVector,
};

use self::tree::TreeDiffCalculator;

use self::unknown::UnknownDiffCalculator;

use super::{
    event::InternalContainerDiff,
    oplog::{OpLog, ReplayBase},
};

#[derive(Debug)]
struct CachedContainerCalc {
    /// `(depth, calculator)` — `None` depth means it needs to be recalculated.
    inner: (Option<NonZeroU32>, ContainerDiffCalculator),
    last_used_tick: u64,
}

/// Calculate the diff between two versions. given [OpLog][super::oplog::OpLog]
/// and [AppState][super::state::AppState].
///
/// TODO: persist diffCalculator and skip processed version
#[derive(Debug)]
pub struct DiffCalculator {
    /// ContainerIdx -> cached container diff calculator with depth and LRU tick
    calculators: FxHashMap<ContainerIdx, CachedContainerCalc>,
    access_tick: u64,
    retain_mode: DiffCalculatorRetainMode,
}

#[derive(Debug)]
enum DiffCalculatorRetainMode {
    /// The diff calculator can only be used once.
    Once { used: bool },
    /// The diff calculator will be persisted and can be reused after the diff calc is done.
    Persist,
}

/// This mode defines how the diff is calculated and how it should be applied on the state.
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub(crate) enum DiffMode {
    /// This is the most general mode of diff calculation.
    ///
    /// When applying `Checkout` diff, we already know the current state of the affected registers.
    /// So there is no need to compare the lamport values.
    ///
    /// It can be used whenever a user want to switch to a different version.
    /// But it is also the slowest mode. It relies on the `ContainerHistoryCache`, which is expensive to build and maintain in memory.
    Checkout,
    /// This mode is used when the user imports new updates.
    ///
    /// When applying `Import` diff, we may need to know the the current state.
    /// For example, we may need to compare the current register's lamport with the update's lamport to decide
    /// what's the new value.
    ///
    /// It has stricter requirements than `Checkout`:
    ///
    /// - The target version vector must be greater than the current version vector.
    Import,
    /// This mode is used when the user imports new updates and all the updates are guaranteed to greater than the current version.
    ///
    /// It has stricter requirements than `Import`.
    /// - All the updates are greater than the current version. No update is concurrent to the current version.
    /// - So the replay base is always the `from` version
    ImportGreaterUpdates,
    /// This mode is used when we don't need to build CRDTs to calculate the difference. It is the fastest mode.
    ///
    /// It has stricter requirements than `ImportGreaterUpdates`.
    /// - In `ImportGreaterUpdates`, all the updates are guaranteed to be greater than the current version.
    /// - In `Linear`, all the updates are ordered, no concurrent update exists.
    Linear,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DiffCalcVersionInfo<'a> {
    from_vv: &'a VersionVector,
    to_vv: &'a VersionVector,
    from_frontiers: &'a Frontiers,
    to_frontiers: &'a Frontiers,
    replay_base_vv: &'a VersionVector,
    /// The replay base is a critical version of `ancestry(from) ∪ ancestry(to)`:
    /// nothing above it is concurrent with anything below it. See
    /// `OpLog::try_iter_from_replay_base_causally`.
    replay_base_is_critical: bool,
}

fn changed_containers_between(
    oplog: &OpLog,
    before: &VersionVector,
    after: &VersionVector,
) -> loro_common::LoroResult<FxHashSet<ContainerIdx>> {
    let (retreat, forward) = before.diff_iter(after);
    oplog.try_containers_in_spans(retreat.chain(forward))
}

impl DiffCalculator {
    /// Create a new diff calculator.
    ///
    /// If `persist` is true, the diff calculator will be persisted after the diff calc is done.
    /// This is useful when we need to cache the diff calculator for future use. But it is slower
    /// for importing updates and requires more memory.
    pub fn new(persist: bool) -> Self {
        Self {
            calculators: Default::default(),
            access_tick: 0,
            retain_mode: if persist {
                DiffCalculatorRetainMode::Persist
            } else {
                DiffCalculatorRetainMode::Once { used: false }
            },
        }
    }

    #[inline]
    fn next_access_tick(&mut self) -> u64 {
        self.access_tick = self.access_tick.saturating_add(1);
        self.access_tick
    }

    /// The containers touched by the ranges this calculator has computed diffs for.
    pub(crate) fn touched_containers(&self) -> impl Iterator<Item = ContainerIdx> + '_ {
        self.calculators.keys().copied()
    }

    #[allow(unused)]
    pub(crate) fn get_calc(&self, container: ContainerIdx) -> Option<&ContainerDiffCalculator> {
        self.calculators.get(&container).map(|entry| &entry.inner.1)
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        let map_table_bytes = self.calculators.capacity()
            * (std::mem::size_of::<ContainerIdx>()
                + std::mem::size_of::<CachedContainerCalc>()
                + 8);
        let calc_bytes: usize = self
            .calculators
            .values()
            .map(|entry| entry.inner.1.estimated_bytes())
            .sum();
        std::mem::size_of::<Self>()
            .saturating_add(map_table_bytes)
            .saturating_add(calc_bytes)
    }

    /// Evict cold cached per-container diff calculators down to `keep_hot` entries,
    /// retaining the most recently used entries (LRU, tie-breaking by smaller size).
    pub(crate) fn reclaim_cold_caches(&mut self, keep_hot: usize) -> usize {
        let before = self.estimated_bytes();
        if self.calculators.len() > keep_hot {
            if keep_hot == 0 {
                self.calculators.clear();
            } else {
                let mut by_recency: Vec<(ContainerIdx, u64, usize)> = self
                    .calculators
                    .iter()
                    .map(|(&idx, entry)| {
                        (idx, entry.last_used_tick, entry.inner.1.estimated_bytes())
                    })
                    .collect();
                // Keep the `keep_hot` most recently used trackers; break ties by smaller size.
                by_recency
                    .sort_by_key(|(idx, tick, bytes)| (std::cmp::Reverse(*tick), *bytes, *idx));
                for (idx, _, _) in by_recency.into_iter().skip(keep_hot) {
                    self.calculators.remove(&idx);
                }
            }
            self.calculators.shrink_to_fit();
        } else if self.calculators.is_empty() && self.calculators.capacity() > 0 {
            self.calculators.shrink_to_fit();
        }
        before.saturating_sub(self.estimated_bytes())
    }

    /// Calculate the diff between two versions.
    ///
    /// Return the diff and the origin diff mode (it's not the diff mode used by the diff calculator.
    /// It's the expected diff mode inferred from the two version, which can reflect the direction of the
    /// change).
    pub(crate) fn calc_diff_internal(
        &mut self,
        oplog: &OpLog,
        before: &VersionVector,
        before_frontiers: &Frontiers,
        after: &VersionVector,
        after_frontiers: &Frontiers,
        container_filter: Option<&dyn Fn(ContainerIdx) -> bool>,
    ) -> (Vec<InternalContainerDiff>, DiffMode) {
        self.try_calc_diff_internal(
            oplog,
            before,
            before_frontiers,
            after,
            after_frontiers,
            container_filter,
        )
        .unwrap()
    }

    pub(crate) fn try_calc_diff_internal(
        &mut self,
        oplog: &super::oplog::OpLog,
        before: &crate::VersionVector,
        before_frontiers: &Frontiers,
        after: &crate::VersionVector,
        after_frontiers: &Frontiers,
        container_filter: Option<&dyn Fn(ContainerIdx) -> bool>,
    ) -> loro_common::LoroResult<(Vec<InternalContainerDiff>, DiffMode)> {
        if before == after {
            return Ok((Vec::new(), DiffMode::Linear));
        }
        #[cfg(test)]
        DIFF_CALCS.with(|n| n.set(n.get() + 1));

        let s = tracing::span!(tracing::Level::INFO, "DiffCalc", ?before, ?after,);
        let _e = s.enter();

        let mut merged = before.clone();
        merged.merge(after);
        let (
            ReplayBase {
                vv: replay_base,
                diff_mode: origin_diff_mode,
                is_critical: replay_base_is_critical,
                concurrent_containers,
            },
            iter,
        ) = oplog.try_iter_from_replay_base_causally(
            before,
            before_frontiers,
            after,
            after_frontiers,
        )?;
        // A conservative replay base may be much older than `before`. The causal replay
        // still needs that common history as position context, but containers
        // whose ops are present on both sides cannot contribute to the diff.
        // Without this filter, every such List/Text/MovableList can trigger its
        // own full-history safety rebuild below.
        let changed_containers = (&replay_base != before)
            .then(|| changed_containers_between(oplog, before, after))
            .transpose()?;
        // Two distinct mode values live in this function — do not conflate them:
        // - `origin_diff_mode` describes the DIRECTION of the transition
        //   (Checkout can go backwards; the other modes imply `after ⊇ before`).
        //   It is what this function returns, and its consumer
        //   (`DocState::apply_diff`) uses it only for direction-sensitive
        //   policies such as the dead-containers cache.
        // - `calc_mode` is the mode the calculators actually COMPUTE with. A
        //   persistent calculator always computes in Checkout mode, and each
        //   calculator reports its own effective mode in the per-container
        //   `InternalContainerDiff::diff_mode`, which is what the state layer's
        //   per-container logic (`need_check` / `need_compare`) consumes.
        let mut calc_mode = origin_diff_mode;
        let is_once = match &mut self.retain_mode {
            DiffCalculatorRetainMode::Once { used } => {
                if *used {
                    panic!("DiffCalculator with retain_mode Once can only be used once");
                }
                *used = true;
                true
            }
            DiffCalculatorRetainMode::Persist => {
                calc_mode = DiffMode::Checkout;
                false
            }
        };

        let affected_set = {
            loro_common::debug!("replay_base: {:?} mode={:?}", &replay_base, calc_mode);
            let mut started_set = FxHashSet::default();
            for item in iter {
                let (change, (start_counter, end_counter), vv) = item?;
                let iter_start = change
                    .ops
                    .binary_search_by(|op| op.ctr_last().cmp(&start_counter))
                    .unwrap_or_else(|e| e);
                let mut visited = FxHashSet::default();
                let change_peer = change.peer();
                let before_peer_end = before.get(&change_peer).copied().unwrap_or(0);
                let other_peers_include_before = {
                    let vv_ref = vv.borrow();
                    before.iter().all(|(&p, &end)| {
                        p == change_peer || end <= 0 || vv_ref.get(&p).copied().unwrap_or(0) >= end
                    })
                };
                for mut op in &change.ops.vec()[iter_start..] {
                    if op.counter >= end_counter {
                        break;
                    }

                    let idx = op.container;
                    if changed_containers
                        .as_ref()
                        .is_some_and(|containers| !containers.contains(&idx))
                    {
                        continue;
                    }

                    if let Some(filter) = container_filter {
                        if !filter(idx) {
                            continue;
                        }
                    }

                    // slice the op if needed
                    // PERF: we can skip the slice by using the RichOp::new_slice
                    let stack_sliced_op;
                    if op.ctr_last() < start_counter {
                        continue;
                    }

                    if op.counter < start_counter || op.ctr_end() > end_counter {
                        stack_sliced_op = Some(op.slice(
                            (start_counter as usize).saturating_sub(op.counter as usize),
                            op.atom_len().min((end_counter - op.counter) as usize),
                        ));
                        op = stack_sliced_op.as_ref().unwrap();
                    }

                    let vv = &mut vv.borrow_mut();
                    vv.extend_to_include_end_id(ID::new(change.peer(), op.counter));
                    let container = op.container;
                    let depth = oplog.arena.get_depth(container);
                    let (old_depth, calculator) = self.get_or_create_calc(container, depth);
                    // checkout use the same diff_calculator, the depth of calculator is not updated
                    // That may cause the container to be considered deleted
                    if *old_depth != depth {
                        *old_depth = depth;
                    }

                    if !started_set.contains(&op.container) {
                        started_set.insert(container);
                        // A container that also has ops in the concurrent old
                        // history (a register, or the oplog would not have let
                        // us replay from `before`) must resolve its values from
                        // history instead of trusting the state's metadata.
                        let container_mode = if concurrent_containers
                            .as_ref()
                            .is_some_and(|set| set.contains(&container))
                        {
                            DiffMode::Import
                        } else {
                            calc_mode
                        };
                        calculator.start_tracking(oplog, &replay_base, container_mode);
                    }

                    // A change whose version misses part of `before` is being
                    // applied against a source state it never saw. When the
                    // oplog proved which containers that missing history
                    // touches, only those calculators lose their op context;
                    // the others see exactly the state their ops were made in.
                    let vv_includes_before = other_peers_include_before
                        && (before_peer_end <= 0
                            || vv.get(&change_peer).copied().unwrap_or(0) >= before_peer_end);
                    if !vv_includes_before
                        && concurrent_containers
                            .as_ref()
                            .is_none_or(|set| set.contains(&container))
                    {
                        calculator.mark_source_not_in_op_context();
                    }

                    // A replayed op concurrent with the replay base would
                    // contradict the base's claimed criticality.
                    debug_assert!(
                        !replay_base_is_critical || vv.includes_vv(&replay_base),
                        "op {}@{} is concurrent with a replay base claimed critical",
                        op.counter,
                        change.peer(),
                    );

                    if calculator.ignores_ops_shared_by_both_versions() {
                        let op_id = ID::new(change.peer(), op.ctr_last());
                        if before.includes_id(op_id) && after.includes_id(op_id) {
                            continue;
                        }
                    }

                    if visited.contains(&op.container) {
                        // don't checkout if we have already checked out this container in this round
                        calculator.apply_change(oplog, RichOp::new_by_change(&change, op), None);
                    } else {
                        calculator.apply_change(
                            oplog,
                            RichOp::new_by_change(&change, op),
                            Some(vv),
                        );
                        visited.insert(container);
                    }
                }
            }

            Some(started_set)
        };

        // Because we need to get correct `bring_back` value that indicates container is created during this round of diff calc,
        // we need to iterate from parents to children. i.e. from smaller depth to larger depth.
        let mut new_containers = FxHashSet::default();
        let mut container_id_to_depth = FxHashMap::default();
        let round_tick = self.next_access_tick();
        let mut all: Vec<(Option<NonZeroU32>, ContainerIdx)> = if let Some(set) = affected_set {
            // only visit the affected containers
            set.into_iter()
                .map(|x| {
                    let entry = self.calculators.get_mut(&x).unwrap();
                    entry.last_used_tick = round_tick;
                    (entry.inner.0, x)
                })
                .collect()
        } else {
            self.calculators
                .iter_mut()
                .map(|(x, entry)| (entry.inner.0, *x))
                .collect()
        };
        let mut ans = FxHashMap::default();
        let info = DiffCalcVersionInfo {
            from_vv: before,
            to_vv: after,
            from_frontiers: before_frontiers,
            to_frontiers: after_frontiers,
            replay_base_vv: &replay_base,
            replay_base_is_critical,
        };
        while !all.is_empty() {
            // sort by depth and lamport, ensure we iterate from top to bottom
            all.sort_by_key(|x| x.0);
            for (_, container_idx) in std::mem::take(&mut all) {
                if ans.contains_key(&container_idx) {
                    continue;
                }
                let entry = self.calculators.get_mut(&container_idx).unwrap();
                if entry.inner.0.is_none() {
                    let d = oplog.arena.get_depth(container_idx);
                    if d != entry.inner.0 {
                        entry.inner.0 = d;
                        all.push((entry.inner.0, container_idx));
                        continue;
                    }
                }
                let depth = entry.inner.0;
                let id = oplog.arena.idx_to_id(container_idx).unwrap();
                let bring_back = new_containers.remove(&id);

                info_span!("CalcDiff", ?id).in_scope(|| {
                    let (diff, diff_mode) =
                        entry
                            .inner
                            .1
                            .calculate_diff(container_idx, oplog, info, |c| {
                                new_containers.insert(c.clone());
                                container_id_to_depth
                                    .insert(c.clone(), depth.and_then(|d| d.checked_add(1)));
                                oplog.arena.register_container(c);
                            });
                    entry.inner.1.finish_this_round();
                    if is_once {
                        entry.inner.1.release_transient_memory(container_idx);
                    }
                    if !diff.is_empty() || bring_back {
                        entry.last_used_tick = round_tick;
                        ans.insert(
                            container_idx,
                            (
                                depth,
                                InternalContainerDiff {
                                    idx: container_idx,
                                    bring_back,
                                    diff: diff.into(),
                                    diff_mode,
                                    kept: None,
                                },
                            ),
                        );
                    }
                });
            }
        }

        while !new_containers.is_empty() {
            for id in std::mem::take(&mut new_containers) {
                // Registration can be lazy; ensure it is registered so we can proceed
                let idx = oplog.arena.register_container(&id);
                if ans.contains_key(&idx) {
                    continue;
                }
                let depth = container_id_to_depth.remove(&id).unwrap();
                ans.insert(
                    idx,
                    (
                        depth,
                        InternalContainerDiff {
                            idx,
                            bring_back: true,
                            diff: DiffVariant::None,
                            diff_mode: DiffMode::Checkout,
                            kept: None,
                        },
                    ),
                );
            }
        }

        Ok((
            ans.into_values().map(|x| x.1).collect_vec(),
            origin_diff_mode,
        ))
    }

    // TODO: we may remove depth info
    pub(crate) fn get_or_create_calc(
        &mut self,
        idx: ContainerIdx,
        depth: Option<NonZeroU32>,
    ) -> &mut (Option<NonZeroU32>, ContainerDiffCalculator) {
        let tick = self.next_access_tick();
        let entry = self.calculators.entry(idx).or_insert_with(|| {
            let calc = match idx.get_type() {
                crate::ContainerType::Text => {
                    ContainerDiffCalculator::Richtext(RichtextDiffCalculator::new())
                }
                crate::ContainerType::Map => {
                    ContainerDiffCalculator::Map(MapDiffCalculator::new(idx))
                }
                crate::ContainerType::List => {
                    ContainerDiffCalculator::List(ListDiffCalculator::default())
                }
                crate::ContainerType::Tree => {
                    ContainerDiffCalculator::Tree(TreeDiffCalculator::new(idx))
                }
                crate::ContainerType::Unknown(_) => {
                    ContainerDiffCalculator::Unknown(unknown::UnknownDiffCalculator)
                }
                crate::ContainerType::MovableList => {
                    ContainerDiffCalculator::MovableList(MovableListDiffCalculator::new(idx))
                }
                #[cfg(feature = "counter")]
                crate::ContainerType::Counter => {
                    ContainerDiffCalculator::Counter(CounterDiffCalculator::new(idx))
                }
            };
            CachedContainerCalc {
                inner: (depth, calc),
                last_used_tick: tick,
            }
        });
        entry.last_used_tick = tick;
        &mut entry.inner
    }
}

/// DiffCalculator should track the history first before it can calculate the difference.
///
/// So we need it to first apply all the ops between the two versions.
///
/// NOTE: not every op between two versions are included in a certain container.
/// So there may be some ops that cannot be seen by the container.
///
#[enum_dispatch]
pub(crate) trait DiffCalculatorTrait {
    fn start_tracking(&mut self, oplog: &OpLog, vv: &crate::VersionVector, mode: DiffMode);
    fn apply_change(
        &mut self,
        oplog: &OpLog,
        op: crate::op::RichOp,
        vv: Option<&crate::VersionVector>,
    );
    fn calculate_diff(
        &mut self,
        idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode);
    /// This round of diff calc is finished, we can clear the cache
    fn finish_this_round(&mut self);
}

#[cfg(test)]
thread_local! {
    /// Counts full-history CRDT tracker rebuilds so tests can assert the
    /// incremental path actually short-circuits them. Test observability
    /// only; thread-local so concurrently running tests cannot disturb each
    /// other's counts (diff calc runs on the importing thread).
    pub(crate) static FULL_TRACKER_REBUILD_COUNT: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

#[enum_dispatch(DiffCalculatorTrait)]
#[derive(Debug)]
pub(crate) enum ContainerDiffCalculator {
    Map(MapDiffCalculator),
    List(ListDiffCalculator),
    Richtext(RichtextDiffCalculator),
    Tree(TreeDiffCalculator),
    MovableList(MovableListDiffCalculator),
    #[cfg(feature = "counter")]
    Counter(counter::CounterDiffCalculator),
    Unknown(UnknownDiffCalculator),
}

impl ContainerDiffCalculator {
    /// Whether ops that both versions already contain can be skipped.
    ///
    /// A conservative replay base can be far below `before`, so most replayed
    /// ops are shared by both versions. Trackers still need them as position
    /// context, but a register (map) resolves per key from the history cache,
    /// so a shared op can never change the diff: it only makes the calculator
    /// look up a key that must resolve to the same value on both sides.
    fn ignores_ops_shared_by_both_versions(&self) -> bool {
        matches!(self, Self::Map(_))
    }

    fn mark_source_not_in_op_context(&mut self) {
        match self {
            Self::Richtext(calc) => calc.mark_source_not_in_op_context(),
            Self::List(calc) => calc.mark_source_not_in_op_context(),
            Self::MovableList(calc) => calc.mark_source_not_in_op_context(),
            _ => {}
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            Self::Map(calc) => calc.estimated_bytes(),
            Self::List(calc) => calc.estimated_bytes(),
            Self::Richtext(calc) => calc.estimated_bytes(),
            Self::Tree(calc) => calc.estimated_bytes(),
            Self::MovableList(calc) => calc.estimated_bytes(),
            #[cfg(feature = "counter")]
            Self::Counter(calc) => calc.estimated_bytes(),
            Self::Unknown(_) => std::mem::size_of::<UnknownDiffCalculator>(),
        }
    }

    fn release_transient_memory(&mut self, idx: ContainerIdx) {
        match self {
            Self::Map(_) => *self = Self::Map(MapDiffCalculator::new(idx)),
            Self::List(calc) => {
                *calc.tracker = ListTracker {
                    tracker: RichtextTracker::new_empty(),
                    values: TrackerValues::default(),
                    linear: None,
                };
                calc.start_vv = VersionVector::new();
            }
            Self::Richtext(calc) => {
                *calc.mode = RichtextCalcMode::Uninitialized;
            }
            Self::Tree(_) => *self = Self::Tree(TreeDiffCalculator::new(idx)),
            Self::MovableList(_) => *self = Self::MovableList(MovableListDiffCalculator::new(idx)),
            #[cfg(feature = "counter")]
            Self::Counter(_) => *self = Self::Counter(CounterDiffCalculator::new(idx)),
            Self::Unknown(_) => {}
        }
    }
}

trait RebuildOpVisitor {
    fn visit(&mut self, vv: &VersionVector, op: RichOp<'_>);
}

#[cold]
#[inline(never)]
fn replay_container_ops_from_empty(
    idx: ContainerIdx,
    oplog: &OpLog,
    vv: &VersionVector,
    visitor: &mut dyn RebuildOpVisitor,
) {
    replay_container_ops(idx, oplog, &VersionVector::default(), vv, visitor);
}

/// Replays the ops of one container from `from` up to `to` (`to ⊇ from`) in
/// causal order, each with the version it was made at. The replay can start
/// below `from` (see `OpLog::iter_from_replay_base_causally_filtered`), so the
/// visitor may see ops it has already applied.
fn replay_container_ops(
    idx: ContainerIdx,
    oplog: &OpLog,
    from: &VersionVector,
    to: &VersionVector,
    visitor: &mut dyn RebuildOpVisitor,
) {
    let from_frontiers = oplog.dag.vv_to_frontiers(from);
    let to_frontiers = oplog.dag.vv_to_frontiers(to);
    let (_, iter) = oplog.iter_from_replay_base_causally_filtered(
        from,
        &from_frontiers,
        to,
        &to_frontiers,
        Some(idx),
    );

    for (change, (start_counter, end_counter), vv) in iter {
        let iter_start = change
            .ops
            .binary_search_by(|op| op.ctr_last().cmp(&start_counter))
            .unwrap_or_else(|e| e);
        for mut op in &change.ops.vec()[iter_start..] {
            if op.counter >= end_counter {
                break;
            }

            if op.container != idx || op.ctr_last() < start_counter {
                continue;
            }

            let stack_sliced_op;
            if op.counter < start_counter || op.ctr_end() > end_counter {
                stack_sliced_op = Some(op.slice(
                    (start_counter as usize).saturating_sub(op.counter as usize),
                    op.atom_len().min((end_counter - op.counter) as usize),
                ));
                op = stack_sliced_op.as_ref().unwrap();
            }

            let vv = &mut vv.borrow_mut();
            vv.extend_to_include_end_id(ID::new(change.peer(), op.counter));
            visitor.visit(vv, RichOp::new_by_change(&change, op));
        }
    }
}

#[derive(Debug)]
pub(crate) struct MapDiffCalculator {
    container_idx: ContainerIdx,
    /// In `ImportGreaterUpdates`/`Linear` this holds the resolved new value per key.
    ///
    /// In `Checkout`/`Import` the values come from the history cache instead, so
    /// only the key set matters (values stay `None`): a key that no op in the
    /// replayed span writes has the same ops on both sides and therefore the
    /// same winner, so it cannot appear in the diff. Restricting the history
    /// cache lookup to these keys keeps map diffing proportional to the update
    /// instead of to the size of the map.
    changed: FxHashMap<InternalString, Option<MapValue>>,
    current_mode: DiffMode,
}

impl MapDiffCalculator {
    pub(crate) fn new(container_idx: ContainerIdx) -> Self {
        Self {
            container_idx,
            changed: Default::default(),
            current_mode: DiffMode::Checkout,
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.changed.capacity()
            * (std::mem::size_of::<InternalString>() + std::mem::size_of::<Option<MapValue>>() + 8)
            + self
                .changed
                .values()
                .filter_map(|v| v.as_ref().and_then(|mv| mv.value.as_ref()))
                .map(|v| {
                    v.estimated_heap_bytes()
                        .saturating_sub(std::mem::size_of::<LoroValue>())
                })
                .sum::<usize>()
    }
}

impl DiffCalculatorTrait for MapDiffCalculator {
    fn start_tracking(
        &mut self,
        _oplog: &crate::OpLog,
        _vv: &crate::VersionVector,
        mode: DiffMode,
    ) {
        self.changed.clear();
        self.current_mode = mode;
    }

    fn apply_change(
        &mut self,
        _oplog: &crate::OpLog,
        op: crate::op::RichOp,
        _vv: Option<&crate::VersionVector>,
    ) {
        let map = op.raw_op().content.as_map().unwrap();
        if matches!(self.current_mode, DiffMode::Checkout | DiffMode::Import) {
            // The value is resolved from the history cache; only record which
            // keys this span could have changed.
            if !self.changed.contains_key(&map.key) {
                self.changed.insert(map.key.clone(), None);
            }
            return;
        }

        let new_value = MapValue {
            value: map.value.clone(),
            peer: op.peer,
            lamp: op.lamport(),
        };
        match self.changed.get(&map.key) {
            Some(Some(old_value)) if old_value > &new_value => {}
            _ => {
                self.changed.insert(map.key.clone(), Some(new_value));
            }
        }
    }

    fn finish_this_round(&mut self) {
        self.changed.clear();
        self.current_mode = DiffMode::Checkout;
    }

    fn calculate_diff(
        &mut self,
        _idx: ContainerIdx,
        oplog: &super::oplog::OpLog,
        DiffCalcVersionInfo {
            from_vv,
            to_vv,
            from_frontiers,
            to_frontiers,
            ..
        }: DiffCalcVersionInfo,
        mut on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        match self.current_mode {
            DiffMode::Checkout | DiffMode::Import => oplog.with_history_cache(|h| {
                h.ensure_shallow_map_seeded(self.container_idx);
                let checkout_index = &h.get_checkout_index().map;
                let keys = std::mem::take(&mut self.changed);
                let max_lamport_for = |frontiers: &Frontiers| -> Lamport {
                    if frontiers.is_empty() {
                        return 0;
                    }
                    if frontiers.len() > 32 {
                        return Lamport::MAX;
                    }
                    frontiers
                        .iter()
                        .map(|id| oplog.get_max_lamport_at(id))
                        .max()
                        .unwrap_or(0)
                };
                let from_max_lamport = max_lamport_for(from_frontiers);
                let to_max_lamport = max_lamport_for(to_frontiers);
                // Every key whose winning op differs is emitted, even when both
                // winners carry the same value: the state keeps the winner's
                // lamport/peer, and a shallow root state encoded from stale
                // metadata collides with a retained op in this index and loses
                // the root entry. The state is at `from` and already holds the
                // `from` value, so `MapState` tells value changes from
                // metadata-only updates in the same write, and the `from` value
                // is never fetched here.
                let changed = checkout_index.changed_winners_for_keys(
                    self.container_idx,
                    from_vv,
                    to_vv,
                    from_max_lamport,
                    to_max_lamport,
                    keys.into_keys(),
                    oplog,
                );

                let mut updated =
                    FxHashMap::with_capacity_and_hasher(changed.len(), Default::default());
                for (key, value) in changed {
                    let value = value.map(|v| {
                        // A normal container id is minted by one op, so a new
                        // winner holding a container always changes the value.
                        if let Some(LoroValue::Container(c)) = &v.value {
                            on_new_container(c);
                        }

                        MapValue {
                            value: v.value,
                            lamp: v.lamport,
                            peer: v.peer,
                        }
                    });

                    updated.insert(key, value);
                }

                (InternalDiff::Map(MapDelta { updated }), DiffMode::Checkout)
            }),
            DiffMode::ImportGreaterUpdates | DiffMode::Linear => {
                let changed = std::mem::take(&mut self.changed);
                let mode = self.current_mode;
                // Reset this field to avoid we use `has_all` to cache the diff calc and use it next round
                // (In the next round we need to use the checkout mode)
                self.current_mode = DiffMode::Checkout;
                (InternalDiff::Map(MapDelta { updated: changed }), mode)
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ListDiffCalculator {
    start_vv: VersionVector,
    tracker: Box<ListTracker>,
    source_not_in_op_context: bool,
}

/// Thin wrapper allowing `SliceWithId` to live inside a B-tree `DeltaRope`
/// for O(N log N) linear list diff composition instead of O(N^2) Vec compose.
#[derive(Debug, Clone, Default)]
struct LinearListSlice(Option<SliceWithId>);

impl generic_btree::rle::HasLength for LinearListSlice {
    fn rle_len(&self) -> usize {
        match &self.0 {
            Some(s) => s.length(),
            None => 0,
        }
    }
}

impl generic_btree::rle::Sliceable for LinearListSlice {
    fn _slice(&self, range: std::ops::Range<usize>) -> Self {
        if range.start >= range.end {
            return Self(None);
        }
        let Some(s) = &self.0 else {
            return Self(None);
        };
        let len = s.length();
        if range.start == 0 && range.end == len {
            return Self(Some(s.clone()));
        }
        match &s.values {
            Either::Left(v) => Self(Some(SliceWithId {
                values: Either::Left(v.slice(range.start, range.end)),
                id: s.id.inc(range.start as Counter),
                elem_id: s.elem_id,
            })),
            Either::Right(_) => {
                debug_assert_eq!(range, 0..1);
                Self(Some(s.clone()))
            }
        }
    }
}

impl generic_btree::rle::Mergeable for LinearListSlice {
    fn can_merge(&self, rhs: &Self) -> bool {
        match (&self.0, &rhs.0) {
            (None, _) | (_, None) => true,
            (Some(l), Some(r)) => {
                if l.id.peer != r.id.peer
                    || l.id.counter + l.length() as Counter != r.id.counter
                    || l.id.lamport + l.length() as Lamport != r.id.lamport
                {
                    return false;
                }
                match (&l.values, &r.values) {
                    (Either::Left(lv), Either::Left(rv)) => {
                        let mut probe = lv.clone();
                        probe.extend_if_adjacent(rv)
                    }
                    _ => false,
                }
            }
        }
    }

    fn merge_right(&mut self, rhs: &Self) {
        match (&mut self.0, &rhs.0) {
            (_, None) => {}
            (None, Some(r)) => self.0 = Some(r.clone()),
            (Some(l), Some(r)) => {
                let Either::Left(lv) = &mut l.values else {
                    unreachable!()
                };
                let Either::Left(rv) = &r.values else {
                    unreachable!()
                };
                let ok = lv.extend_if_adjacent(rv);
                debug_assert!(ok);
            }
        }
    }

    fn merge_left(&mut self, left: &Self) {
        let mut combined = left.clone();
        combined.merge_right(self);
        *self = combined;
    }
}

impl generic_btree::rle::TryInsert for LinearListSlice {
    fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self>
    where
        Self: Sized,
    {
        if self.0.is_none() {
            *self = elem;
            Ok(())
        } else if elem.0.is_none() {
            Ok(())
        } else {
            Err(elem)
        }
    }
}

impl loro_delta::delta_trait::DeltaValue for LinearListSlice {}

/// A list tracker and the values its chunks point into, replaced together.
#[derive(Default)]
struct ListTracker {
    tracker: RichtextTracker,
    values: TrackerValues,
    /// Positional B-tree delta while `DiffMode::Linear`. `None` means the CRDT tracker is in use.
    /// Movable lists never set this: their `start_tracking` does not call through to here.
    linear: Option<loro_delta::DeltaRope<LinearListSlice, ()>>,
}

impl ListTracker {
    /// Reseeds the tracker; the value table keeps its capacity.
    fn reset(&mut self) {
        self.tracker = RichtextTracker::new_with_unknown();
        self.values.clear();
        self.linear = None;
    }

    #[inline(never)]
    fn apply_op(&mut self, op: &crate::op::RichOp<'_>) {
        match &op.op().content {
            crate::op::InnerContent::List(l) => match l {
                InnerListOp::Insert { slice, pos } => {
                    // Record only what the tracker has not applied yet: a
                    // checkout can replay ops the tracker already has.
                    let values = &mut self.values;
                    self.tracker
                        .insert_with(op.id_full(), *pos as usize, slice.len(), |skip| {
                            RichtextChunk::new_text(values.push(slice.slice(skip, slice.len())))
                        });
                }
                InnerListOp::Delete(del) => {
                    self.tracker.delete(
                        op.id_start(),
                        del.id_start,
                        del.start() as usize,
                        del.atom_len(),
                        del.is_reversed(),
                    );
                }
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    }
}

impl std::ops::Deref for ListTracker {
    type Target = RichtextTracker;

    fn deref(&self) -> &Self::Target {
        &self.tracker
    }
}

impl std::ops::DerefMut for ListTracker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tracker
    }
}

impl ListDiffCalculator {
    /// Test-only: how many values the value table holds, to pin that
    /// re-replayed inserts do not grow it.
    #[cfg(test)]
    pub(crate) fn tracked_values_len(&self) -> usize {
        self.tracker.values.len()
    }

    pub(crate) fn get_id_latest_pos(&self, id: ID) -> Option<crate::cursor::AbsolutePosition> {
        self.tracker.get_target_id_latest_index_at_new_version(id)
    }

    fn mark_source_not_in_op_context(&mut self) {
        self.source_not_in_op_context = true;
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<ListTracker>()
            .saturating_add(self.start_vv.len() * 16)
            .saturating_add(self.tracker.tracker.estimated_heap_bytes())
            .saturating_add(self.tracker.values.estimated_bytes())
    }

    /// A retreat never goes below a critical base, so it can only bring back
    /// opaque content that a replayed op deleted.
    fn retreat_is_trustworthy(&self) -> bool {
        !self.tracker.has_deleted_unknown()
    }

    #[cold]
    #[inline(never)]
    fn build_full_tracker(idx: ContainerIdx, oplog: &OpLog, vv: &VersionVector) -> ListTracker {
        struct ListRebuildVisitor<'a> {
            tracker: &'a mut ListTracker,
        }

        impl RebuildOpVisitor for ListRebuildVisitor<'_> {
            fn visit(&mut self, vv: &VersionVector, op: RichOp<'_>) {
                self.tracker.checkout(vv);
                self.tracker.apply_op(&op);
            }
        }

        let mut tracker = ListTracker::default();
        let mut visitor = ListRebuildVisitor {
            tracker: &mut tracker,
        };
        replay_container_ops_from_empty(idx, oplog, vv, &mut visitor);

        tracker
    }
}

impl MovableListDiffCalculator {
    #[cfg(test)]
    pub(crate) fn tracked_values_len(&self) -> usize {
        self.list.tracked_values_len()
    }

    pub(crate) fn get_id_latest_pos(&self, id: ID) -> Option<crate::cursor::AbsolutePosition> {
        self.list
            .tracker
            .get_target_id_latest_index_at_new_version(id)
    }

    fn mark_source_not_in_op_context(&mut self) {
        self.list.mark_source_not_in_op_context();
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        let inner = &self.inner;
        let elem_changes_bytes = inner.changed_elements.capacity()
            * (std::mem::size_of::<CompactIdLp>() + std::mem::size_of::<ElementDelta>() + 8)
            + inner
                .changed_elements
                .values()
                .map(|delta| {
                    delta
                        .value
                        .estimated_heap_bytes()
                        .saturating_sub(std::mem::size_of::<LoroValue>())
                })
                .sum::<usize>();
        let move_map_bytes = inner.move_id_to_elem_id.capacity()
            * (std::mem::size_of::<ID>() + std::mem::size_of::<IdLp>() + 8);
        std::mem::size_of::<ListDiffCalculator>()
            .saturating_add(std::mem::size_of::<MovableListInner>())
            .saturating_add(self.list.estimated_bytes())
            .saturating_add(elem_changes_bytes)
            .saturating_add(move_map_bytes)
    }
}

impl std::fmt::Debug for ListDiffCalculator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListDiffCalculator")
            // .field("tracker", &self.tracker)
            .finish()
    }
}

impl DiffCalculatorTrait for ListDiffCalculator {
    fn start_tracking(&mut self, _oplog: &OpLog, vv: &crate::VersionVector, mode: DiffMode) {
        self.source_not_in_op_context = false;
        if mode == DiffMode::Linear {
            // Stored positions are the document positions. Skip the tracker checkout.
            self.tracker.linear = Some(loro_delta::DeltaRope::new());
            return;
        }
        self.tracker.linear = None;
        if !vv.includes_vv(&self.start_vv) || !self.tracker.all_vv().includes_vv(vv) {
            self.tracker.reset();
            self.start_vv = vv.clone();
        }

        self.tracker.checkout(vv);
    }

    fn apply_change(
        &mut self,
        _oplog: &OpLog,
        op: crate::op::RichOp,
        vv: Option<&crate::VersionVector>,
    ) {
        if let Some(acc) = self.tracker.linear.as_mut() {
            match &op.op().content {
                InnerContent::List(InnerListOp::Insert { slice, pos }) => {
                    acc.insert_value(
                        *pos as usize,
                        LinearListSlice(Some(SliceWithId {
                            values: Either::Left(slice.clone()),
                            id: op.id_full(),
                            elem_id: None,
                        })),
                        (),
                    );
                }
                InnerContent::List(InnerListOp::Delete(del)) => {
                    let start = usize::try_from(del.start()).unwrap_or(0);
                    acc.delete(start, rle::HasLength::atom_len(del));
                }
                _ => unreachable!(),
            }
            return;
        }

        if let Some(vv) = vv {
            self.tracker.checkout(vv);
        }

        self.tracker.apply_op(&op);
    }

    fn finish_this_round(&mut self) {}

    fn calculate_diff(
        &mut self,
        idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        mut on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        if let Some(rope) = self.tracker.linear.take() {
            let mut delta = Delta::new();
            for item in rope.iter() {
                match item {
                    loro_delta::DeltaItem::Retain { len, .. } => {
                        delta = delta.retain(*len);
                    }
                    loro_delta::DeltaItem::Replace { value, delete, .. } => {
                        if let Some(insert) = &value.0 {
                            match &insert.values {
                                Either::Left(values) => {
                                    for v in values.as_slice() {
                                        if let LoroValue::Container(container) = v {
                                            on_new_container(container);
                                        }
                                    }
                                }
                                Either::Right(LoroValue::Container(container)) => {
                                    on_new_container(container);
                                }
                                Either::Right(_) => {}
                            }
                            delta = delta.insert(insert.clone());
                        }
                        if *delete > 0 {
                            delta = delta.delete(*delete);
                        }
                    }
                }
            }
            return (InternalDiff::ListRaw(delta), DiffMode::Linear);
        }

        let mut delta = Delta::new();
        let (mut retreat, _) = info.from_vv.diff_iter(info.to_vv);
        let has_retreat = retreat.next().is_some();
        let should_rebuild = matches!(idx.get_type(), crate::ContainerType::List) && {
            // A certified-critical replay base can be trusted for the same
            // reason as in richtext (see the soundness comment in
            // `RichtextDiffCalculator::calculate_diff`) — with less
            // machinery, as list trackers have no style anchors. The critical
            // arm additionally requires a non-shallow doc, which preserves
            // the old behavior exactly: list trackers have no shallow-root
            // seeding, and the pre-existing `base == from` arm never had a
            // shallow term.
            let base_is_trustworthy = (info.replay_base_is_critical
                && oplog.shallow_since_vv().is_empty())
                || (info.replay_base_vv == info.from_vv && !self.source_not_in_op_context);
            !base_is_trustworthy || (has_retreat && !self.retreat_is_trustworthy())
        };
        let diff_items = if should_rebuild {
            #[cfg(test)]
            FULL_TRACKER_REBUILD_COUNT.with(|c| c.set(c.get() + 1));
            *self.tracker = ListTracker {
                tracker: RichtextTracker::new_empty(),
                values: TrackerValues::default(),
                linear: None,
            };
            let mut merged = info.from_vv.clone();
            merged.merge(info.to_vv);
            let mut full_tracker = Self::build_full_tracker(idx, oplog, &merged);
            let diff_items = full_tracker.diff(info.from_vv, info.to_vv).collect_vec();
            *self.tracker = full_tracker;
            diff_items
        } else {
            let diff_items = self.tracker.diff(info.from_vv, info.to_vv).collect_vec();
            debug_assert!(
                self.tracker.has_deleted_unknown()
                    || diff_items.iter().all(|item| !matches!(
                        item,
                        CrdtRopeDelta::Insert { chunk, .. }
                            if matches!(chunk.value(), RichtextChunkValue::Unknown(_))
                    )),
                "the opaque below-base span leaked into a list diff"
            );
            diff_items
        };

        for item in diff_items {
            match item {
                CrdtRopeDelta::Retain(len) => {
                    delta = delta.retain(len);
                }
                CrdtRopeDelta::Insert {
                    chunk: value,
                    id,
                    lamport,
                } => match value.value() {
                    RichtextChunkValue::Text(range) => {
                        let lamport = lamport.unwrap();
                        self.tracker.values.for_each_slice(range, |offset, values| {
                            for v in values.as_slice() {
                                if let LoroValue::Container(c) = v {
                                    on_new_container(c);
                                }
                            }
                            delta = std::mem::take(&mut delta).insert(SliceWithId {
                                values: Either::Left(values),
                                id: IdFull::new(
                                    id.peer,
                                    id.counter + offset as Counter,
                                    lamport + offset as Lamport,
                                ),
                                elem_id: None,
                            });
                        });
                    }
                    RichtextChunkValue::StyleAnchor { .. } => unreachable!(),
                    RichtextChunkValue::Unknown(len) => {
                        delta = handle_unknown(idx, id, oplog, len, &mut on_new_container, delta);
                    }
                    RichtextChunkValue::MoveAnchor => {
                        delta = handle_unknown(idx, id, oplog, 1, &mut on_new_container, delta);
                    }
                },
                CrdtRopeDelta::Delete(len) => {
                    delta = delta.delete(len);
                }
            }
        }

        /// Handle span with unknown content when calculating diff
        ///
        /// We can lookup the content of the span by the id in the oplog
        fn handle_unknown(
            idx: ContainerIdx,
            mut id: ID,
            oplog: &OpLog,
            len: u32,
            on_new_container: &mut dyn FnMut(&ContainerID),
            mut delta: Delta<SliceWithId>,
        ) -> Delta<SliceWithId> {
            // assert not unknown id
            assert_ne!(id.peer, PeerID::MAX);
            let mut acc_len = 0;
            let end = id.counter + len as Counter;
            let shallow_root = oplog.shallow_since_vv().get(&id.peer).copied().unwrap_or(0);
            if id.counter < shallow_root {
                // need to find the content between id.counter ~ target_end in gc state
                let target_end = shallow_root.min(end);
                delta = oplog.with_history_cache(|h| {
                    let chunks =
                        h.find_list_chunks_in(idx, IdSpan::new(id.peer, id.counter, target_end));
                    for c in chunks {
                        acc_len += c.length();
                        match &c.values {
                            Either::Left(_) => unreachable!(),
                            Either::Right(r) => {
                                if let LoroValue::Container(c) = r {
                                    on_new_container(c)
                                }
                            }
                        }
                        delta = delta.insert(c);
                    }

                    delta
                });
                id.counter = shallow_root;
            }

            if id.counter < end {
                for rich_op in oplog.iter_ops(IdSpan::new(id.peer, id.counter, end)) {
                    acc_len += rich_op.content_len();
                    let op = rich_op.op();
                    let lamport = rich_op.lamport();

                    if let InnerListOp::Insert { slice, pos: _ } = op.content.as_list().unwrap() {
                        for v in slice.as_slice() {
                            if let LoroValue::Container(c) = v {
                                (on_new_container)(c);
                            }
                        }

                        delta = delta.insert(SliceWithId {
                            values: Either::Left(slice.clone()),
                            id: IdFull::new(id.peer, op.counter, lamport),
                            elem_id: None,
                        });
                    } else if let InnerListOp::Move { elem_id, .. } = op.content.as_list().unwrap()
                    {
                        delta = delta.insert(SliceWithId {
                            // We do NOT need an actual value range,
                            // movable list container will only use the id info
                            values: Either::Right(LoroValue::Null),
                            id: IdFull::new(id.peer, op.counter, lamport),
                            elem_id: Some(elem_id.compact()),
                        });
                    }
                }
            }

            debug_assert_eq!(acc_len, len as usize);
            delta
        }

        (InternalDiff::ListRaw(delta), DiffMode::Checkout)
    }
}

#[derive(Debug)]
pub(crate) struct RichtextDiffCalculator {
    mode: Box<RichtextCalcMode>,
}

/// See `RichtextCalcMode::Crdt::full`.
#[derive(Debug)]
struct FullTracker {
    container: ContainerIdx,
    vv: VersionVector,
}

#[derive(Debug, Default)]
struct StyleTable {
    entries: Vec<(Arc<StyleOp>, usize)>,
    id_to_idx: FxHashMap<ID, usize>,
}

impl StyleTable {
    #[inline]
    fn get_idx(&self, id: ID) -> Option<usize> {
        self.id_to_idx.get(&id).copied()
    }

    #[inline]
    fn push(&mut self, op: Arc<StyleOp>, end_pos: usize) -> usize {
        let idx = self.entries.len();
        self.id_to_idx.insert(ID::new(op.peer, op.cnt), idx);
        self.entries.push((op, end_pos));
        idx
    }

    #[inline]
    fn clear(&mut self) {
        self.entries.clear();
        self.id_to_idx.clear();
    }

    fn estimated_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<(Arc<StyleOp>, usize)>()
            + self.id_to_idx.capacity() * (std::mem::size_of::<ID>() + std::mem::size_of::<usize>())
            + self
                .entries
                .iter()
                .map(|(op, _)| {
                    std::mem::size_of::<StyleOp>().saturating_add(
                        op.value
                            .estimated_heap_bytes()
                            .saturating_sub(std::mem::size_of::<LoroValue>()),
                    )
                })
                .sum::<usize>()
    }
}

#[derive(Debug)]
enum RichtextCalcMode {
    /// No tracker yet. `new` stays here so a linear import does not allocate a `RichtextTracker`.
    Uninitialized,
    Crdt {
        tracker: Box<RichtextTracker>,
        /// (op, end_pos) indexed by style id for O(1) lookup.
        styles: StyleTable,
        /// The text the tracker's text chunks point into.
        texts: TrackerTexts,
        start_vv: VersionVector,
        source_not_in_op_context: bool,
        shallow_root_seeded: bool,
        /// Set while the tracker holds every op of the container up to this
        /// version by its id, as a rebuild from empty history leaves it. With
        /// no opaque base span, it can diff between any two versions it
        /// holds, retreats included, and only needs the ops it has not seen.
        full: Option<FullTracker>,
    },
    Linear {
        diff: DeltaRope<RichtextStateChunk, ()>,
        last_style_start: Option<(Arc<StyleOp>, u32)>,
    },
}

impl RichtextDiffCalculator {
    pub fn new() -> Self {
        Self {
            mode: Box::new(RichtextCalcMode::Uninitialized),
        }
    }

    fn new_crdt_mode() -> RichtextCalcMode {
        RichtextCalcMode::Crdt {
            tracker: Box::new(RichtextTracker::new_with_unknown()),
            styles: StyleTable::default(),
            texts: TrackerTexts::default(),
            start_vv: VersionVector::new(),
            source_not_in_op_context: false,
            shallow_root_seeded: false,
            full: None,
        }
    }

    fn mark_source_not_in_op_context(&mut self) {
        if let RichtextCalcMode::Crdt {
            source_not_in_op_context,
            ..
        } = &mut *self.mode
        {
            *source_not_in_op_context = true;
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        let mode_bytes = match &*self.mode {
            RichtextCalcMode::Uninitialized => 0,
            RichtextCalcMode::Crdt {
                tracker,
                styles,
                texts,
                start_vv,
                full,
                ..
            } => {
                let styles_bytes = styles.estimated_bytes();
                let full_bytes = full.as_ref().map_or(0, |f| {
                    std::mem::size_of::<FullTracker>().saturating_add(f.vv.len() * 16)
                });
                std::mem::size_of::<RichtextTracker>()
                    .saturating_add(tracker.estimated_heap_bytes())
                    .saturating_add(styles_bytes)
                    .saturating_add(texts.estimated_bytes())
                    .saturating_add(start_vv.len() * 16)
                    .saturating_add(full_bytes)
            }
            RichtextCalcMode::Linear { diff, .. } => {
                diff.node_len() * (std::mem::size_of::<RichtextStateChunk>() + 16)
            }
        };
        std::mem::size_of::<RichtextCalcMode>().saturating_add(mode_bytes)
    }

    /// Test-only: how many chars the text table holds, to pin that
    /// re-replayed inserts do not grow it.
    #[cfg(test)]
    pub(crate) fn tracked_text_len(&self) -> usize {
        match &*self.mode {
            RichtextCalcMode::Crdt { texts, .. } => texts.len(),
            RichtextCalcMode::Linear { .. } => unreachable!(),
            RichtextCalcMode::Uninitialized => 0,
        }
    }

    /// Test-only: the ids of the style table's entries, to pin that
    /// re-replayed style ops do not grow the table.
    #[cfg(test)]
    pub(crate) fn tracked_style_ids(&self) -> Vec<ID> {
        match &*self.mode {
            RichtextCalcMode::Crdt { styles, .. } => styles
                .entries
                .iter()
                .map(|(s, _)| ID::new(s.peer, s.cnt))
                .collect(),
            RichtextCalcMode::Linear { .. } => unreachable!(),
            RichtextCalcMode::Uninitialized => Vec::new(),
        }
    }

    fn style_for_end_anchor(oplog: &OpLog, op: &RichOp) -> Option<(StyleOp, usize)> {
        let style_start_id = op.id().inc(-1);
        if let Some(start_op) = oplog.get_op_that_includes(style_start_id) {
            let InnerListOp::StyleStart(style) = start_op.content.as_list().unwrap() else {
                unreachable!()
            };

            Some((
                StyleOp {
                    lamport: start_op.lamport(),
                    peer: style_start_id.peer,
                    cnt: style_start_id.counter,
                    key: style.key.clone(),
                    value: style.value.clone(),
                    info: style.info,
                },
                style.end as usize,
            ))
        } else {
            oplog.with_history_cache(|history_cache| {
                history_cache
                    .find_text_style_end_in_shallow_root(op.raw_op().container, style_start_id)
            })
        }
    }

    fn shallow_delete_range_matches_tracker(
        tracker: &RichtextTracker,
        target_start: ID,
        pos: usize,
        len: usize,
    ) -> bool {
        let mut remaining = len;
        let mut pos = pos;
        let mut expected = target_start;
        while remaining > 0 {
            let Some((real_id, available)) = tracker.active_real_span_at(pos) else {
                return false;
            };

            if real_id.peer != expected.peer || real_id.counter != expected.counter {
                return false;
            }

            let take = remaining.min(available);
            expected = expected.inc(take as Counter);
            pos += take;
            remaining -= take;
        }

        true
    }

    fn shallow_clamped_tracker_pos(oplog: &OpLog, tracker: &RichtextTracker, pos: usize) -> usize {
        if oplog.shallow_since_vv().is_empty() {
            pos
        } else {
            pos.min(tracker.len())
        }
    }

    /// This should be called after calc_diff
    ///
    /// TODO: Refactor, this can be simplified
    pub fn get_id_latest_pos(&self, id: ID) -> Option<AbsolutePosition> {
        match &*self.mode {
            RichtextCalcMode::Crdt { tracker, .. } => {
                tracker.get_target_id_latest_index_at_new_version(id)
            }
            RichtextCalcMode::Linear { .. } => unreachable!(),
            RichtextCalcMode::Uninitialized => None,
        }
    }

    fn apply_crdt_op_to_tracker(
        oplog: &OpLog,
        tracker: &mut RichtextTracker,
        styles: &mut StyleTable,
        texts: &mut TrackerTexts,
        op: RichOp,
    ) {
        match &op.raw_op().content {
            crate::op::InnerContent::List(l) => match l {
                InnerListOp::Insert { .. } | InnerListOp::Move { .. } | InnerListOp::Set { .. } => {
                    unreachable!()
                }
                InnerListOp::InsertText {
                    slice,
                    unicode_len: len,
                    pos,
                } => {
                    let pos = Self::shallow_clamped_tracker_pos(oplog, tracker, *pos as usize);
                    // Record only what the tracker has not applied yet: a
                    // checkout can replay ops the tracker already has.
                    tracker.insert_with(op.id_full(), pos, *len as usize, |skip| {
                        RichtextChunk::new_text(texts.push_from(slice, *len, skip))
                    });
                }
                InnerListOp::Delete(del) => {
                    let is_shallow = !oplog.shallow_since_vv().is_empty();
                    let pos = del.start() as usize;
                    if is_shallow
                        && !Self::shallow_delete_range_matches_tracker(
                            tracker,
                            del.id_start,
                            pos,
                            del.atom_len(),
                        )
                    {
                        let atom_len = del.atom_len();
                        let mut segments =
                            tracker.active_segments_of_real_id_span(del.id_start, atom_len);
                        if segments.is_empty() {
                            return;
                        }

                        segments.sort_unstable_by_key(|(_, pos, _)| *pos);
                        if del.is_reversed() {
                            for (target_id, pos, len) in segments.into_iter().rev() {
                                let target_offset =
                                    (target_id.counter - del.id_start.counter) as usize;
                                debug_assert!(target_offset + len <= atom_len);
                                let op_offset = atom_len - target_offset - len;
                                tracker.delete(
                                    op.id_start().inc(op_offset as Counter),
                                    target_id,
                                    pos,
                                    len,
                                    true,
                                );
                            }
                        } else {
                            let mut deleted_before = 0;
                            for (target_id, pos, len) in segments {
                                let target_offset =
                                    (target_id.counter - del.id_start.counter) as usize;
                                debug_assert!(pos >= deleted_before);
                                tracker.delete(
                                    op.id_start().inc(target_offset as Counter),
                                    target_id,
                                    pos.saturating_sub(deleted_before),
                                    len,
                                    false,
                                );
                                deleted_before += len;
                            }
                        }

                        return;
                    }

                    tracker.delete(
                        op.id_start(),
                        del.id_start,
                        pos,
                        del.atom_len(),
                        del.is_reversed(),
                    );
                }
                InnerListOp::StyleStart(style) => {
                    debug_assert!(
                        style.start < style.end,
                        "start: {}, end: {}",
                        style.start,
                        style.end
                    );
                    // A persisted tracker replays ops it has already
                    // applied whenever the replay base sits below the
                    // version the tracker reached on an earlier round. The
                    // tracker itself skips those inserts (`skip_applied`),
                    // so pushing again would only grow the table with an
                    // unreferenced duplicate; reuse the entry pushed the
                    // first time instead. All entries for one op id are
                    // content-equal: seeded entries (whose position slot is
                    // not the op's `end` field) only cover ops below the
                    // shallow root, which are trimmed from the oplog and
                    // never replayed here. StyleStart is a single atom, so
                    // applied-vv membership is exact.
                    let id = op.id_start();
                    let existing_style_id = if tracker.all_vv().includes_id(id) {
                        styles.get_idx(id)
                    } else {
                        None
                    };
                    let style_id = match existing_style_id {
                        Some(style_id) => style_id,
                        None => styles.push(
                            Arc::new(StyleOp {
                                lamport: op.lamport(),
                                peer: id.peer,
                                cnt: id.counter,
                                key: style.key.clone(),
                                value: style.value.clone(),
                                info: style.info,
                            }),
                            style.end as usize,
                        ),
                    };
                    let start =
                        Self::shallow_clamped_tracker_pos(oplog, tracker, style.start as usize);
                    tracker.insert(
                        op.id_full(),
                        start,
                        RichtextChunk::new_style_anchor(style_id as u32, AnchorType::Start),
                    );
                }
                InnerListOp::StyleEnd => {
                    let id = op.id();
                    let start_id = ID::new(id.peer, id.counter - 1);
                    if let Some(style_id) = styles.get_idx(start_id) {
                        let (_start_op, end_pos) = &styles.entries[style_id];
                        tracker.insert(
                            op.id_full(),
                            // need to shift 1 because we insert the start style anchor before this pos
                            (*end_pos + 1).min(tracker.len()),
                            RichtextChunk::new_style_anchor(style_id as u32, AnchorType::End),
                        );
                    } else {
                        let Some((style, end)) = Self::style_for_end_anchor(oplog, &op) else {
                            panic!("Unhandled checkout case")
                        };
                        let style_id = styles.push(Arc::new(style), end);
                        tracker.insert(
                            op.id_full(),
                            // need to shift 1 because we insert the start style anchor before this pos
                            (end + 1).min(tracker.len()),
                            RichtextChunk::new_style_anchor(style_id as u32, AnchorType::End),
                        );
                    }
                }
            },
            _ => unreachable!(),
        }
    }

    #[cold]
    #[inline(never)]
    fn seed_tracker_from_shallow_root(
        idx: ContainerIdx,
        oplog: &OpLog,
        tracker: &mut RichtextTracker,
        styles: &mut StyleTable,
        vv: &VersionVector,
    ) {
        if oplog.shallow_since_vv().is_empty() {
            return;
        }

        *tracker = RichtextTracker::new_empty();
        styles.clear();
        let shallow_root_vv = oplog
            .dag
            .frontiers_to_vv(oplog.shallow_since_frontiers())
            .unwrap_or_else(|| oplog.shallow_since_vv().to_vv());
        let seed_vv = if vv.includes_vv(&shallow_root_vv) {
            &shallow_root_vv
        } else {
            vv
        };

        #[derive(Debug, Clone, Copy)]
        struct SeedItem {
            order: usize,
            id: IdFull,
            content: RichtextChunk,
        }

        struct Fenwick {
            tree: Vec<usize>,
        }

        impl Fenwick {
            fn new(len: usize) -> Self {
                Self {
                    tree: vec![0; len + 1],
                }
            }

            fn add(&mut self, mut index: usize, value: usize) {
                index += 1;
                while index < self.tree.len() {
                    self.tree[index] += value;
                    index += index & index.wrapping_neg();
                }
            }

            fn prefix_sum(&self, mut end: usize) -> usize {
                let mut sum = 0;
                while end > 0 {
                    sum += self.tree[end];
                    end -= end & end.wrapping_neg();
                }

                sum
            }
        }

        let chunks = oplog.with_history_cache(|h| h.find_text_chunks_in_shallow_root_order(idx));
        let mut pos = 0;
        let mut seed_items = Vec::new();
        let mut style_id_to_index = FxHashMap::default();
        for chunk in chunks {
            match chunk {
                RichtextStateChunk::Text(text) => {
                    let id = text.id_full();
                    let vv_end = seed_vv.get(&id.peer).copied().unwrap_or(0);
                    if vv_end <= id.counter {
                        continue;
                    }

                    let end = vv_end.min(id.counter + text.unicode_len() as Counter);
                    let len = (end - id.counter) as usize;
                    if len == 0 {
                        continue;
                    }

                    seed_items.push(SeedItem {
                        order: seed_items.len(),
                        id,
                        content: RichtextChunk::new_unknown(len as u32),
                    });
                    pos += len;
                }
                RichtextStateChunk::Style { style, anchor_type } => {
                    let id = match anchor_type {
                        AnchorType::Start => style.id(),
                        AnchorType::End => style.id().inc(1),
                    };
                    if !seed_vv.includes_id(id) {
                        continue;
                    }

                    let style_id = if let Some(id) = style_id_to_index.get(&style.id()) {
                        *id
                    } else {
                        let id = styles.push(style.clone(), pos);
                        style_id_to_index.insert(style.id(), id);
                        id
                    };

                    if anchor_type == AnchorType::End {
                        styles.entries[style_id].1 = pos.saturating_sub(1);
                    }

                    seed_items.push(SeedItem {
                        order: seed_items.len(),
                        id: IdFull::new(
                            id.peer,
                            id.counter,
                            style.lamport + (id.counter - style.cnt) as u32,
                        ),
                        content: RichtextChunk::new_style_anchor(style_id as u32, anchor_type),
                    });
                    pos += 1;
                }
            }
        }

        seed_items.sort_unstable_by_key(|item| (item.id.peer, item.id.counter));
        let mut seen_end_by_peer: FxHashMap<PeerID, Counter> = FxHashMap::default();
        let mut normalized_items = Vec::with_capacity(seed_items.len());
        for mut item in seed_items {
            let end = item.id.counter + item.content.len() as Counter;
            let seen_end = seen_end_by_peer.entry(item.id.peer).or_default();
            if end <= *seen_end {
                continue;
            }

            if item.id.counter < *seen_end {
                let skip = (*seen_end - item.id.counter) as usize;
                item.id = item.id.inc(skip as Counter);
                item.content = item.content.slice(skip..item.content.len());
            }

            *seen_end = end;
            normalized_items.push(item);
        }

        let seed_items = normalized_items;
        let fenwick_len = seed_items
            .iter()
            .map(|item| item.order)
            .max()
            .map_or(0, |order| order + 1);
        let mut inserted = Fenwick::new(fenwick_len);
        for item in seed_items {
            let pos = inserted.prefix_sum(item.order);
            tracker.insert_seeded(pos, item.content, item.id);
            inserted.add(item.order, item.content.len());
        }

        tracker.mark_shallow_root_applied(seed_vv);
    }

    #[cold]
    #[inline(never)]
    fn build_full_crdt_tracker(
        idx: ContainerIdx,
        oplog: &OpLog,
        vv: &VersionVector,
    ) -> (RichtextTracker, StyleTable, TrackerTexts) {
        let mut tracker = RichtextTracker::new_with_unknown();
        let mut styles = StyleTable::default();
        let mut texts = TrackerTexts::default();
        if !oplog.shallow_since_vv().is_empty() {
            Self::seed_tracker_from_shallow_root(idx, oplog, &mut tracker, &mut styles, vv);
        }

        let mut visitor = RichtextRebuildVisitor {
            oplog,
            tracker: &mut tracker,
            styles: &mut styles,
            texts: &mut texts,
        };
        replay_container_ops_from_empty(idx, oplog, vv, &mut visitor);

        (tracker, styles, texts)
    }
}

struct RichtextRebuildVisitor<'a> {
    oplog: &'a OpLog,
    tracker: &'a mut RichtextTracker,
    styles: &'a mut StyleTable,
    texts: &'a mut TrackerTexts,
}

impl RebuildOpVisitor for RichtextRebuildVisitor<'_> {
    fn visit(&mut self, vv: &VersionVector, op: RichOp<'_>) {
        self.tracker.checkout(vv);
        RichtextDiffCalculator::apply_crdt_op_to_tracker(
            self.oplog,
            self.tracker,
            self.styles,
            self.texts,
            op,
        );
    }
}

impl DiffCalculatorTrait for RichtextDiffCalculator {
    fn start_tracking(
        &mut self,
        oplog: &super::oplog::OpLog,
        vv: &crate::VersionVector,
        mode: DiffMode,
    ) {
        match mode {
            DiffMode::Linear => {
                *self.mode = RichtextCalcMode::Linear {
                    diff: DeltaRope::new(),
                    last_style_start: None,
                };
            }
            _ => {
                // A calculator that just ran in linear mode has no CRDT tracker.
                // Allocate one here instead of panicking on the next import.
                if !matches!(&*self.mode, RichtextCalcMode::Crdt { .. }) {
                    *self.mode = Self::new_crdt_mode();
                }
            }
        }

        match &mut *self.mode {
            RichtextCalcMode::Crdt {
                tracker,
                styles,
                texts,
                start_vv,
                source_not_in_op_context,
                shallow_root_seeded,
                full,
            } => {
                *source_not_in_op_context = false;
                if let Some(full) = full {
                    // Rebuilding it from empty history on the next retreat
                    // (every undo, every checkout back in time) would cost
                    // the whole history again; replaying the ops that
                    // arrived since it was built keeps it complete.
                    if !full.vv.includes_vv(vv) {
                        let mut target = full.vv.clone();
                        target.merge(vv);
                        let mut visitor = RichtextRebuildVisitor {
                            oplog,
                            tracker,
                            styles,
                            texts,
                        };
                        replay_container_ops(
                            full.container,
                            oplog,
                            &full.vv,
                            &target,
                            &mut visitor,
                        );
                        full.vv = target;
                    }
                } else if !vv.includes_vv(start_vv) || !tracker.all_vv().includes_vv(vv) {
                    **tracker = RichtextTracker::new_with_unknown();
                    styles.clear();
                    texts.clear();
                    *start_vv = vv.clone();
                    *shallow_root_seeded = false;
                }

                tracker.checkout(vv);
            }
            RichtextCalcMode::Linear { .. } => {}
            RichtextCalcMode::Uninitialized => {
                unreachable!("start_tracking initializes the richtext calculator")
            }
        }
    }

    fn apply_change(
        &mut self,
        oplog: &super::oplog::OpLog,
        op: crate::op::RichOp,
        vv: Option<&crate::VersionVector>,
    ) {
        match &mut *self.mode {
            RichtextCalcMode::Linear {
                diff,
                last_style_start,
            } => match &op.raw_op().content {
                crate::op::InnerContent::List(l) => match l {
                    InnerListOp::Insert { .. }
                    | InnerListOp::Move { .. }
                    | InnerListOp::Set { .. } => {
                        unreachable!()
                    }
                    InnerListOp::InsertText { slice, pos, .. } => {
                        diff.insert_value(
                            *pos as usize,
                            RichtextStateChunk::new_text(slice.clone(), op.id_full()),
                            (),
                        );
                    }
                    InnerListOp::Delete(del) => {
                        diff.delete(del.start() as usize, del.atom_len());
                    }
                    InnerListOp::StyleStart(style) => {
                        debug_assert!(
                            style.start < style.end,
                            "start: {}, end: {}",
                            style.start,
                            style.end
                        );
                        let style_op = Arc::new(StyleOp {
                            lamport: op.lamport(),
                            peer: op.peer,
                            cnt: op.id_start().counter,
                            key: style.key.clone(),
                            value: style.value.clone(),
                            info: style.info,
                        });

                        *last_style_start = Some((style_op.clone(), style.end));
                        diff.insert_value(
                            style.start as usize,
                            RichtextStateChunk::new_style(style_op, AnchorType::Start),
                            (),
                        );
                    }
                    InnerListOp::StyleEnd => {
                        let (style_op, pos) = match last_style_start.take() {
                            Some((style_op, pos)) => (style_op, pos),
                            None => {
                                let Some((style_op, pos)) = Self::style_for_end_anchor(oplog, &op)
                                else {
                                    panic!("Unhandled checkout case")
                                };

                                (Arc::new(style_op), pos as u32)
                            }
                        };
                        assert_eq!(style_op.peer, op.peer);
                        assert_eq!(style_op.cnt, op.id_start().counter - 1);
                        diff.insert_value(
                            pos as usize + 1,
                            RichtextStateChunk::new_style(style_op, AnchorType::End),
                            (),
                        );
                    }
                },
                _ => unreachable!(),
            },
            RichtextCalcMode::Crdt {
                tracker,
                styles,
                texts,
                start_vv,
                source_not_in_op_context: _,
                shallow_root_seeded,
                full,
            } => {
                if !*shallow_root_seeded && !oplog.shallow_since_vv().is_empty() {
                    Self::seed_tracker_from_shallow_root(
                        op.raw_op().container,
                        oplog,
                        tracker,
                        styles,
                        start_vv,
                    );
                    // The seeded tracker replaced the old one and holds no text chunks.
                    texts.clear();
                    *shallow_root_seeded = true;
                    *full = None;
                }

                if let Some(vv) = vv {
                    tracker.checkout(vv);
                }
                Self::apply_crdt_op_to_tracker(oplog, tracker, styles, texts, op);
            }
            RichtextCalcMode::Uninitialized => {
                unreachable!("apply_change before start_tracking")
            }
        }
    }

    fn calculate_diff(
        &mut self,
        idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        _: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        #[allow(clippy::too_many_arguments)]
        fn push_tracker_chunk(
            delta: &mut DeltaRope<RichtextStateChunk, ()>,
            idx: ContainerIdx,
            oplog: &OpLog,
            styles: &StyleTable,
            texts: &TrackerTexts,
            value: RichtextChunk,
            id: ID,
            lamport: Option<Lamport>,
        ) {
            match value.value() {
                RichtextChunkValue::Text(text) => {
                    let lamport = lamport.unwrap();
                    texts.for_each_slice(text, |offset, bytes| {
                        delta.push_insert(
                            RichtextStateChunk::Text(TextChunk::new(
                                bytes,
                                IdFull::new(
                                    id.peer,
                                    id.counter + offset as Counter,
                                    lamport + offset as Lamport,
                                ),
                            )),
                            (),
                        );
                    });
                }
                RichtextChunkValue::StyleAnchor { id, anchor_type } => {
                    delta.push_insert(
                        RichtextStateChunk::Style {
                            style: styles.entries[id as usize].0.clone(),
                            anchor_type,
                        },
                        (),
                    );
                }
                RichtextChunkValue::Unknown(len) => {
                    // assert not unknown id
                    assert_ne!(id.peer, PeerID::MAX);
                    let mut id = id;
                    let mut acc_len = 0;
                    let end = id.counter + len as Counter;
                    let shallow_root = oplog.shallow_since_vv().get(&id.peer).copied().unwrap_or(0);
                    if id.counter < shallow_root {
                        // need to find the content between id.counter ~ target_end in gc state
                        let target_end = shallow_root.min(end);
                        oplog.with_history_cache(|h| {
                            let chunks = h.find_text_chunks_in(
                                idx,
                                IdSpan::new(id.peer, id.counter, target_end),
                            );
                            for c in chunks {
                                acc_len += c.rle_len();
                                delta.push_insert(c, ());
                            }
                        });
                        id.counter = shallow_root;
                    }

                    if id.counter < end {
                        for rich_op in oplog.iter_ops(IdSpan::new(id.peer, id.counter, end)) {
                            acc_len += rich_op.content_len();
                            let op = rich_op.op();
                            let lamport = rich_op.lamport();
                            let content = op.content.as_list().unwrap();
                            match content {
                                InnerListOp::InsertText { slice, .. } => {
                                    delta.push_insert(
                                        RichtextStateChunk::Text(TextChunk::new(
                                            slice.clone(),
                                            IdFull::new(id.peer, op.counter, lamport),
                                        )),
                                        (),
                                    );
                                }
                                _ => unreachable!("{:?}", content),
                            }
                        }
                    }

                    debug_assert_eq!(acc_len, len as usize);
                }
                RichtextChunkValue::MoveAnchor => unreachable!(),
            }
        }

        fn push_tracker_delta_item(
            delta: &mut DeltaRope<RichtextStateChunk, ()>,
            idx: ContainerIdx,
            oplog: &OpLog,
            styles: &StyleTable,
            texts: &TrackerTexts,
            item: CrdtRopeDelta,
        ) {
            match item {
                CrdtRopeDelta::Retain(len) => {
                    delta.push_retain(len, ());
                }
                CrdtRopeDelta::Insert {
                    chunk: value,
                    id,
                    lamport,
                } => push_tracker_chunk(delta, idx, oplog, styles, texts, value, id, lamport),
                CrdtRopeDelta::Delete(len) => {
                    delta.push_delete(len);
                }
            }
        }

        match &mut *self.mode {
            RichtextCalcMode::Uninitialized => {
                unreachable!("calculate_diff before start_tracking")
            }
            RichtextCalcMode::Linear { diff, .. } => (
                InternalDiff::RichtextRaw(std::mem::take(diff)),
                DiffMode::Linear,
            ),
            RichtextCalcMode::Crdt {
                tracker,
                styles,
                texts,
                source_not_in_op_context,
                full,
                ..
            } => {
                let (mut retreat, _) = info.from_vv.diff_iter(info.to_vv);
                let has_retreat = retreat.next().is_some();
                // The tracker models everything below its seed version as one
                // opaque "unknown" span: it can never be retreated and its
                // interior has no ids. Trusting it is sound exactly when no
                // replayed op is concurrent with anything below the replay
                // base — the definition of a critical base (spec D8b). Every
                // concurrent pair the Fugue adjudication has to order is then
                // inside the replayed region, and the alive-set of below-base
                // content is identical at every checkout the replay performs,
                // so the opaque span is a faithful, length-stable model of
                // the base state. A reused tracker may be seeded even lower
                // (`start_vv` ⊆ base); criticality transfers down, because an
                // op concurrent with an event in `Events(start_vv)` would be
                // concurrent with that same event in `Events(base)`.
                // A base only known to lie in the causal past of both sides
                // gives no such promise (`source_not_in_op_context` then
                // reports replayed ops whose causal context misses the source
                // state), so fall back to reconstructing the target state from
                // CRDT ids.
                let base_is_trustworthy = info.replay_base_is_critical
                    || (info.replay_base_vv == info.from_vv && !*source_not_in_op_context);
                // A full tracker has no opaque span to distrust: it holds
                // every op up to the replay base, and the replay added the
                // rest up to both versions.
                let should_rebuild = !oplog.shallow_since_vv().is_empty()
                    || (full.is_none() && (has_retreat || !base_is_trustworthy));
                if should_rebuild {
                    // Richtext diffs can start from a tracker that only knows the replay-base
                    // state as unknown spans. Expressing a rollback or an import from a base
                    // older than `from` as local
                    // edits can target the wrong visible text when the source state contains
                    // concurrent inserts or sliced ops. The same risk exists when an op is replayed
                    // from a dependency version that does not include the visible source state.
                    // Preserve correctness by replacing the visible source state with the target
                    // state reconstructed from CRDT ids. Shallow docs seed this tracker from the
                    // shallow-root state and replay only the retained suffix of history.
                    #[cfg(test)]
                    FULL_TRACKER_REBUILD_COUNT.with(|c| c.set(c.get() + 1));
                    **tracker = RichtextTracker::new_empty();
                    *styles = StyleTable::default();
                    *texts = TrackerTexts::default();
                    let mut merged = info.from_vv.clone();
                    merged.merge(info.to_vv);
                    let (mut full_tracker, full_styles, full_texts) =
                        Self::build_full_crdt_tracker(idx, oplog, &merged);

                    let mut delta = DeltaRope::new();
                    for item in full_tracker.diff(info.from_vv, info.to_vv) {
                        push_tracker_delta_item(
                            &mut delta,
                            idx,
                            oplog,
                            &full_styles,
                            &full_texts,
                            item,
                        );
                    }
                    **tracker = full_tracker;
                    *styles = full_styles;
                    *texts = full_texts;
                    // `start_vv` is deliberately left as-is: the rebuild's
                    // real seed is even lower (the empty version, or the
                    // shallow root), so the reseed test in `start_tracking`
                    // only becomes more conservative.
                    // A tracker seeded from a shallow root keeps that root's
                    // state as seeded spans, so only one built from empty
                    // history is kept as full.
                    *full = oplog.shallow_since_vv().is_empty().then_some(FullTracker {
                        container: idx,
                        vv: merged,
                    });

                    return (InternalDiff::RichtextRaw(delta), DiffMode::Checkout);
                }

                if let Some(full) = full {
                    full.vv.merge(info.from_vv);
                    full.vv.merge(info.to_vv);
                }

                let mut delta = DeltaRope::new();
                for item in tracker.diff(info.from_vv, info.to_vv) {
                    // `has_retreat` in `should_rebuild` is load-bearing for
                    // this loop: a retreat is the only way to un-delete
                    // below-base content, so a forward-only diff can never
                    // emit the opaque span as an insert (which would abort in
                    // `push_tracker_chunk`). A full tracker may retreat here:
                    // its opaque span stands for no content, which no op
                    // deletes.
                    #[cfg(debug_assertions)]
                    if let CrdtRopeDelta::Insert { chunk, .. } = &item {
                        debug_assert!(
                            !matches!(chunk.value(), RichtextChunkValue::Unknown(_)),
                            "the opaque below-base span leaked into a richtext diff"
                        );
                    }
                    push_tracker_delta_item(&mut delta, idx, oplog, styles, texts, item);
                }

                (InternalDiff::RichtextRaw(delta), DiffMode::Checkout)
            }
        }
    }

    fn finish_this_round(&mut self) {
        match &mut *self.mode {
            RichtextCalcMode::Crdt { .. } | RichtextCalcMode::Uninitialized => {}
            RichtextCalcMode::Linear {
                diff,
                last_style_start,
            } => {
                *diff = DeltaRope::new();
                last_style_start.take();
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct MovableListDiffCalculator {
    list: Box<ListDiffCalculator>,
    inner: Box<MovableListInner>,
}

#[derive(Debug)]
struct MovableListInner {
    changed_elements: FxHashMap<CompactIdLp, ElementDelta>,
    move_id_to_elem_id: FxHashMap<ID, IdLp>,
    current_mode: DiffMode,
}

impl DiffCalculatorTrait for MovableListDiffCalculator {
    fn start_tracking(&mut self, _oplog: &OpLog, vv: &crate::VersionVector, mode: DiffMode) {
        self.list.source_not_in_op_context = false;
        if !vv.includes_vv(&self.list.start_vv) || !self.list.tracker.all_vv().includes_vv(vv) {
            self.list.tracker.reset();
            self.inner.move_id_to_elem_id.clear();
            self.list.start_vv = vv.clone();
        }

        self.list.tracker.checkout(vv);
        self.inner.current_mode = mode;
    }

    fn apply_change(
        &mut self,
        oplog: &OpLog,
        op: crate::op::RichOp,
        vv: Option<&crate::VersionVector>,
    ) {
        let InnerContent::List(l) = &op.raw_op().content else {
            unreachable!()
        };

        // collect the elements that are moved, updated, or inserted

        // If it's checkout or import mode, `calculate_diff` rebuilds values from `checkout_index`,
        // so we only need the element ids without cloning values here.
        let skip_value_clone = matches!(
            self.inner.current_mode,
            DiffMode::Checkout | DiffMode::Import
        );
        match l {
            InnerListOp::Insert { slice, pos: _ } => {
                let op_id = op.id_full().idlp();
                for (i, value) in slice.as_slice().iter().enumerate() {
                    let id = op_id.inc(i as Counter);

                    self.inner.changed_elements.insert(
                        id.compact(),
                        ElementDelta {
                            pos: Some(id),
                            value: if skip_value_clone {
                                LoroValue::Null
                            } else {
                                value.clone()
                            },
                            value_updated: true,
                            value_id: Some(id),
                        },
                    );
                }
            }
            InnerListOp::Delete(_) => {}
            InnerListOp::Move { elem_id, .. } => {
                let idlp = IdLp::new(op.peer, op.lamport());
                match self.inner.changed_elements.get_mut(&elem_id.compact()) {
                    Some(change) => {
                        if change.pos.is_some() && change.pos.as_ref().unwrap() > &idlp {
                        } else {
                            change.pos = Some(idlp);
                        }
                    }
                    None => {
                        self.inner.changed_elements.insert(
                            elem_id.compact(),
                            ElementDelta {
                                pos: Some(idlp),
                                value: LoroValue::Null,
                                value_updated: false,
                                value_id: None,
                            },
                        );
                    }
                }
            }
            InnerListOp::Set(set) => {
                let elem_id = &set.elem_id;
                let value = &set.value;
                let idlp = IdLp::new(op.peer, op.lamport());
                match self.inner.changed_elements.get_mut(&elem_id.compact()) {
                    Some(change) => {
                        if change.value_id.is_some() && change.value_id.as_ref().unwrap() > &idlp {
                        } else {
                            change.value_id = Some(idlp);
                            change.value_updated = true;
                            if !skip_value_clone {
                                change.value = value.clone();
                            }
                        }
                    }
                    None => {
                        self.inner.changed_elements.insert(
                            elem_id.compact(),
                            ElementDelta {
                                pos: None,
                                value: if skip_value_clone {
                                    LoroValue::Null
                                } else {
                                    value.clone()
                                },
                                value_updated: true,
                                value_id: Some(idlp),
                            },
                        );
                    }
                }
            }

            InnerListOp::StyleStart { .. } => unreachable!(),
            InnerListOp::StyleEnd => unreachable!(),
            InnerListOp::InsertText { .. } => unreachable!(),
        }

        let is_checkout = matches!(self.inner.current_mode, DiffMode::Checkout);

        {
            // Apply change on the list items
            if let Some(vv) = vv {
                self.list.tracker.checkout(vv);
            }
            Self::apply_op_to_tracker(
                &mut self.list.tracker,
                &mut self.inner.move_id_to_elem_id,
                oplog,
                &op,
                is_checkout,
            );
        };
    }

    fn finish_this_round(&mut self) {
        self.list.finish_this_round();
        self.inner.changed_elements.clear();
    }

    #[instrument(skip(self, oplog, on_new_container))]
    fn calculate_diff(
        &mut self,
        idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        mut on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        let (mut retreat, _) = info.from_vv.diff_iter(info.to_vv);
        let has_retreat = retreat.next().is_some();
        // As for lists: the element phase reads positions and values from the
        // checkout index, and every replayed move is in `move_id_to_elem_id`.
        let base_is_trustworthy = (info.replay_base_is_critical
            && oplog.shallow_since_vv().is_empty())
            || (info.replay_base_vv == info.from_vv && !self.list.source_not_in_op_context);
        if !base_is_trustworthy || (has_retreat && !self.list.retreat_is_trustworthy()) {
            #[cfg(test)]
            FULL_TRACKER_REBUILD_COUNT.with(|c| c.set(c.get() + 1));
            let mut merged = info.from_vv.clone();
            merged.merge(info.to_vv);
            self.rebuild_full_tracker(idx, oplog, &merged);
        }

        let (InternalDiff::ListRaw(list_diff), diff_mode) =
            self.list.calculate_diff(idx, oplog, info, |_| {})
        else {
            unreachable!()
        };

        assert_eq!(diff_mode, DiffMode::Checkout);
        let is_checkout = matches!(
            self.inner.current_mode,
            DiffMode::Checkout | DiffMode::Import
        );
        let mut element_changes = std::mem::take(&mut self.inner.changed_elements);
        if is_checkout {
            for change in element_changes.values_mut() {
                *change = ElementDelta::placeholder();
            }
        }

        let list_diff: Delta<SmallVec<[IdFull; 1]>, ()> = Delta {
            vec: list_diff
                .iter()
                .map(|x| match x {
                    &DeltaItem::Retain { retain, .. } => DeltaItem::Retain {
                        retain,
                        attributes: (),
                    },
                    DeltaItem::Insert { insert, .. } => {
                        let len = insert.length();
                        let id = insert.id;
                        let mut new_insert = SmallVec::with_capacity(len);
                        for i in 0..len {
                            let id = id.inc(i as i32);
                            let elem_id =
                                if let Some(e) = self.inner.move_id_to_elem_id.get(&id.id()) {
                                    e.compact()
                                } else {
                                    insert.elem_id.unwrap_or_else(|| id.idlp().compact())
                                };
                            if is_checkout {
                                // add the related element id
                                element_changes.insert(elem_id, ElementDelta::placeholder());
                            }
                            new_insert.push(id);
                        }

                        DeltaItem::Insert {
                            insert: new_insert,
                            attributes: (),
                        }
                    }
                    &DeltaItem::Delete { delete, .. } => DeltaItem::Delete {
                        delete,
                        attributes: (),
                    },
                })
                .collect(),
        };

        if is_checkout {
            let max_lamport_for = |frontiers: &Frontiers| -> Lamport {
                if frontiers.is_empty() {
                    return 0;
                }
                if frontiers.len() > 32 {
                    return Lamport::MAX;
                }
                frontiers
                    .iter()
                    .map(|id| oplog.get_max_lamport_at(id))
                    .max()
                    .unwrap_or(0)
            };
            let from_max_lamport = max_lamport_for(info.from_frontiers);
            let to_max_lamport = max_lamport_for(info.to_frontiers);
            oplog.with_history_cache(|history_cache| {
                let checkout_index = &history_cache.get_checkout_index().movable_list;
                element_changes.retain(|id, change| {
                    let id = id.to_id();
                    // It can be None if the target does not exist before the `to` version
                    // But we don't need to calc from, because the deletion is handled by the diff from list items

                    let Some(pos) = checkout_index.last_pos(id, info.to_vv, to_max_lamport, oplog)
                    else {
                        return false;
                    };
                    let value = checkout_index
                        .last_value(id, info.to_vv, to_max_lamport, oplog)
                        .unwrap();
                    let old_pos =
                        checkout_index.last_pos(id, info.from_vv, from_max_lamport, oplog);
                    let old_value =
                        checkout_index.last_value(id, info.from_vv, from_max_lamport, oplog);
                    if old_pos.is_none() && old_value.is_none() {
                        if let LoroValue::Container(c) = &value.value {
                            on_new_container(c);
                        }
                        *change = ElementDelta {
                            pos: Some(pos.idlp()),
                            value: value.value.clone(),
                            value_id: Some(IdLp::new(value.peer, value.lamport)),
                            value_updated: true,
                        };
                    } else {
                        // TODO: PERF: can be filtered based on the list_diff and whether the pos/value are updated
                        *change = ElementDelta {
                            pos: Some(pos.idlp()),
                            value: value.value.clone(),
                            value_updated: old_value.unwrap().value != value.value,
                            value_id: Some(IdLp::new(value.peer, value.lamport)),
                        };
                    }

                    true
                });
            });
        }

        let diff = MovableListInnerDelta {
            list: list_diff,
            elements: element_changes,
        };

        (InternalDiff::MovableList(diff), self.inner.current_mode)
    }
}

impl MovableListDiffCalculator {
    fn new(_container: ContainerIdx) -> MovableListDiffCalculator {
        MovableListDiffCalculator {
            list: Default::default(),
            inner: Box::new(MovableListInner {
                changed_elements: Default::default(),
                current_mode: DiffMode::Checkout,
                move_id_to_elem_id: Default::default(),
            }),
        }
    }

    fn apply_op_to_tracker(
        tracker: &mut ListTracker,
        move_id_to_elem_id: &mut FxHashMap<ID, IdLp>,
        oplog: &OpLog,
        op: &RichOp<'_>,
        is_checkout: bool,
    ) {
        let real_op = op.op();
        match &real_op.content {
            InnerContent::List(l) => match l {
                InnerListOp::Insert { .. } | InnerListOp::Delete(_) => tracker.apply_op(op),
                InnerListOp::Move { from, elem_id, to } => {
                    move_id_to_elem_id.insert(op.id(), *elem_id);
                    if !tracker.current_vv().includes_id(op.id()) {
                        let last_pos = if is_checkout {
                            oplog.with_history_cache(|h| {
                                let list = &h.get_checkout_index().movable_list;
                                list.last_pos(*elem_id, tracker.current_vv(), op.lamport(), oplog)
                                    .expect("moved element should have a visible source position")
                                    .id()
                            })
                        } else {
                            // In import/linear mode this id is only needed if the tracker is later
                            // checked out before the source version, which those modes do not do.
                            ID::new(PeerID::MAX - 2, 0)
                        };
                        tracker.move_item(op.id_full(), last_pos, *from as usize, *to as usize);
                    }
                }
                InnerListOp::Set { .. } => {}
                InnerListOp::InsertText { .. }
                | InnerListOp::StyleStart { .. }
                | InnerListOp::StyleEnd => unreachable!(),
            },
            _ => unreachable!(),
        }
    }

    #[cold]
    #[inline(never)]
    fn rebuild_full_tracker(&mut self, idx: ContainerIdx, oplog: &OpLog, vv: &VersionVector) {
        struct MovableListRebuildVisitor<'a> {
            oplog: &'a OpLog,
            tracker: &'a mut ListTracker,
            move_id_to_elem_id: &'a mut FxHashMap<ID, IdLp>,
        }

        impl RebuildOpVisitor for MovableListRebuildVisitor<'_> {
            fn visit(&mut self, vv: &VersionVector, op: RichOp<'_>) {
                self.tracker.checkout(vv);
                MovableListDiffCalculator::apply_op_to_tracker(
                    self.tracker,
                    self.move_id_to_elem_id,
                    self.oplog,
                    &op,
                    true,
                );
            }
        }

        let mut tracker = ListTracker::default();
        let mut move_id_to_elem_id = FxHashMap::default();
        let mut visitor = MovableListRebuildVisitor {
            oplog,
            tracker: &mut tracker,
            move_id_to_elem_id: &mut move_id_to_elem_id,
        };
        replay_container_ops_from_empty(idx, oplog, vv, &mut visitor);

        *self.list.tracker = tracker;
        self.inner.move_id_to_elem_id = move_id_to_elem_id;
    }
}

#[test]
fn test_size() {
    let text = RichtextDiffCalculator::new();
    let size = std::mem::size_of_val(&text);
    assert!(size < 50, "RichtextDiffCalculator size: {}", size);
    let list = MovableListDiffCalculator::new(ContainerIdx::from_index_and_type(
        0,
        loro_common::ContainerType::MovableList,
    ));
    let size = std::mem::size_of_val(&list);
    assert!(size < 50, "MovableListDiffCalculator size: {}", size);
    let calc = ContainerDiffCalculator::Richtext(text);
    let size = std::mem::size_of_val(&calc);
    assert!(size < 50, "ContainerDiffCalculator size: {}", size);
}

/// A doc with a movable list "items" holding a nested map (`value: 0`) plus
/// unrelated list/text containers, committed as peer 1.
#[cfg(test)]
fn movable_list_fixture() -> crate::LoroDoc {
    use crate::{LoroDoc, MapHandler};

    let base = LoroDoc::new_auto_commit();
    base.set_peer_id(1).unwrap();
    let nested = base
        .get_movable_list("items")
        .push_container(MapHandler::new_detached())
        .unwrap();
    nested.insert("value", 0).unwrap();
    base.get_list("unrelated-list").push("a").unwrap();
    base.get_text("unrelated-text")
        .insert(0, "a", crate::cursor::PosType::Unicode)
        .unwrap();
    base.commit_then_renew();
    base
}

#[cfg(test)]
fn nested_map(doc: &crate::LoroDoc) -> crate::MapHandler {
    use crate::handler::ValueOrHandler;

    match doc.get_movable_list("items").get_(0).unwrap() {
        ValueOrHandler::Handler(handler) => handler.into_map().unwrap(),
        ValueOrHandler::Value(value) => panic!("expected nested map, got {value:?}"),
    }
}

/// Asserts the diff round produced exactly one internal map diff, for
/// `expected_idx`, whose `key` entry resolves to `expected`.
#[cfg(test)]
fn assert_single_map_value_diff(
    diffs: &[InternalContainerDiff],
    expected_idx: ContainerIdx,
    key: &str,
    expected: LoroValue,
) {
    assert_eq!(diffs.len(), 1);
    let diff = &diffs[0];
    assert_eq!(diff.idx, expected_idx);
    let DiffVariant::Internal(InternalDiff::Map(map_diff)) = &diff.diff else {
        panic!("expected an internal map diff, got {:?}", diff.diff);
    };
    let value = map_diff
        .updated
        .get(&InternalString::from(key))
        .unwrap_or_else(|| panic!("map diff has no entry for {key:?}: {map_diff:?}"))
        .as_ref()
        .and_then(|map_value| map_value.value.clone());
    assert_eq!(value, Some(expected));
}

#[test]
fn causal_existing_peer_import_uses_current_version_as_replay_base() {
    use crate::{handler::HandlerTrait, loro::ExportMode};

    let base = movable_list_fixture();
    let target = base.fork();
    let source = base.fork();
    let relay = base.fork();
    // Continue an existing peer after another peer has become the current
    // frontier. This gives the new change both an explicit dependency on the
    // relay and an implicit dependency on its own previous counter.
    source.set_peer_id(1).unwrap();
    relay.set_peer_id(2).unwrap();
    relay.get_map("relay").insert("ready", true).unwrap();
    relay.commit_then_renew();
    let relay_updates = relay.export(ExportMode::updates(&base.oplog_vv())).unwrap();
    target.import(&relay_updates).unwrap();
    source.import(&relay_updates).unwrap();

    let before = target.oplog_vv();
    let before_frontiers = target.oplog_frontiers();
    nested_map(&source).insert("value", 1).unwrap();
    source.commit_then_renew();
    let nested_update = source.export(ExportMode::updates(&before)).unwrap();

    // Import only into the oplog so this test can inspect the exact diff round.
    target.detach();
    target.import(&nested_update).unwrap();
    let after = target.oplog_vv();
    let after_frontiers = target.oplog_frontiers();
    let expected_idx = nested_map(&target).idx();

    let oplog = target.oplog().lock();
    let (base, _) =
        oplog.iter_from_replay_base_causally(&before, &before_frontiers, &after, &after_frontiers);
    assert_eq!(base.vv, before);
    // The new op's minimal parents are exactly the relay frontier, so the
    // extension is linear. The replay base stays `before`.
    assert_eq!(base.diff_mode, DiffMode::Linear);
    assert_eq!(
        changed_containers_between(&oplog, &before, &after).unwrap(),
        [expected_idx].into_iter().collect()
    );

    let mut calculator = DiffCalculator::new(false);
    let (diffs, _) = calculator.calc_diff_internal(
        &oplog,
        &before,
        &before_frontiers,
        &after,
        &after_frontiers,
        None,
    );
    assert_eq!(calculator.calculators.len(), 1);
    assert!(calculator.get_calc(expected_idx).is_some());
    assert_single_map_value_diff(&diffs, expected_idx, "value", 1.into());
}

#[test]
fn conservative_replay_only_builds_calculators_for_changed_containers() {
    use crate::{handler::HandlerTrait, loro::ExportMode};

    let base = movable_list_fixture();
    let target = base.fork();
    target.set_peer_id(2).unwrap();
    target.get_map("relay").insert("ready", true).unwrap();
    // Concurrent edits on the same list are what force the conservative
    // replay; register-only concurrency would be replayed from `before`.
    target.get_list("unrelated-list").push("b").unwrap();
    target.commit_then_renew();

    let source = base.fork();
    source.set_peer_id(3).unwrap();
    nested_map(&source).insert("value", 1).unwrap();
    source.get_list("unrelated-list").push("c").unwrap();
    source.commit_then_renew();

    let before = target.oplog_vv();
    let before_frontiers = target.oplog_frontiers();
    let nested_update = source.export(ExportMode::updates(&before)).unwrap();

    // Import only into the oplog so this test can inspect the exact diff round.
    target.detach();
    target.import(&nested_update).unwrap();
    let after = target.oplog_vv();
    let after_frontiers = target.oplog_frontiers();
    let expected_idx = nested_map(&target).idx();
    let list_idx = target.get_list("unrelated-list").idx();

    let oplog = target.oplog().lock();
    let (base, _) =
        oplog.iter_from_replay_base_causally(&before, &before_frontiers, &after, &after_frontiers);
    assert_ne!(
        base.vv, before,
        "the fixture must exercise conservative replay"
    );
    assert_eq!(base.diff_mode, DiffMode::Import);
    assert_eq!(
        changed_containers_between(&oplog, &before, &after).unwrap(),
        [expected_idx, list_idx].into_iter().collect()
    );

    let mut calculator = DiffCalculator::new(false);
    let (diffs, _) = calculator.calc_diff_internal(
        &oplog,
        &before,
        &before_frontiers,
        &after,
        &after_frontiers,
        None,
    );
    assert_eq!(calculator.calculators.len(), 2);
    assert!(calculator.get_calc(expected_idx).is_some());
    assert!(calculator.get_calc(list_idx).is_some());
    let map_diffs: Vec<_> = diffs
        .iter()
        .filter(|d| d.idx == expected_idx)
        .cloned()
        .collect();
    assert_single_map_value_diff(&map_diffs, expected_idx, "value", 1.into());
}

#[test]
fn conservative_checkout_replay_filters_to_retreat_changed_containers() {
    use crate::{handler::HandlerTrait, loro::ExportMode};

    let base = movable_list_fixture();
    let target = base.fork();
    target.set_peer_id(2).unwrap();
    target.get_map("relay").insert("ready", true).unwrap();
    target.commit_then_renew();

    let source = base.fork();
    source.set_peer_id(3).unwrap();
    nested_map(&source).insert("value", 1).unwrap();
    source.commit_then_renew();

    // `after` is the older version; the concurrent nested-map edit exists only
    // on the `before` side, so the changed set comes from the retreat spans.
    let after = target.oplog_vv();
    let after_frontiers = target.oplog_frontiers();
    let nested_update = source
        .export(ExportMode::updates(&base.oplog_vv()))
        .unwrap();

    // Import only into the oplog so this test can inspect the exact diff round.
    target.detach();
    target.import(&nested_update).unwrap();
    let before = target.oplog_vv();
    let before_frontiers = target.oplog_frontiers();
    let expected_idx = nested_map(&target).idx();

    let oplog = target.oplog().lock();
    let (base, _) =
        oplog.iter_from_replay_base_causally(&before, &before_frontiers, &after, &after_frontiers);
    assert_ne!(
        base.vv, before,
        "the fixture must exercise conservative replay"
    );
    assert_eq!(base.diff_mode, DiffMode::Checkout);
    assert_eq!(
        changed_containers_between(&oplog, &before, &after).unwrap(),
        [expected_idx].into_iter().collect()
    );

    let mut calculator = DiffCalculator::new(false);
    let (diffs, _) = calculator.calc_diff_internal(
        &oplog,
        &before,
        &before_frontiers,
        &after,
        &after_frontiers,
        None,
    );
    assert_eq!(calculator.calculators.len(), 1);
    assert!(calculator.get_calc(expected_idx).is_some());
    // Checking out backward removes the concurrent edit again.
    assert_single_map_value_diff(&diffs, expected_idx, "value", 0.into());
}

/// A persisted calculator (the shape `LoroDoc::checkout` drives) replays
/// ops its tracker has already applied whenever the tracker was rebuilt
/// past `from`: here a retreat rebuilds it over the whole history, and the
/// forward walk that follows re-replays every op. The tracker skips those
/// inserts, but the style table must not grow a duplicate entry per
/// re-replayed StyleStart.
#[test]
fn persisted_walk_does_not_duplicate_style_entries() {
    use crate::{cursor::PosType, handler::HandlerTrait, LoroDoc};

    let a = LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    a.get_text("t")
        .insert(0, "seed text", PosType::Unicode)
        .unwrap();
    a.commit_then_renew();
    let marks = 5;
    let mut stops = vec![a.oplog_frontiers()];
    for round in 0..marks {
        let t = a.get_text("t");
        t.insert(0, "x", PosType::Unicode).unwrap();
        t.mark(0, 4, "bold", (round % 2 == 0).into(), PosType::Unicode)
            .unwrap();
        a.commit_then_renew();
        stops.push(a.oplog_frontiers());
    }

    let oplog = a.oplog().lock();
    let idx = a.get_text("t").idx();
    let vv = |f: &Frontiers| oplog.dag.frontiers_to_vv(f).unwrap();
    let mut calc = DiffCalculator::new(true);
    let first = &stops[0];
    let last = stops.last().unwrap();
    calc.calc_diff_internal(&oplog, &vv(first), first, &vv(last), last, None);
    calc.calc_diff_internal(&oplog, &vv(last), last, &vv(first), first, None);
    for w in stops.windows(2) {
        calc.calc_diff_internal(&oplog, &vv(&w[0]), &w[0], &vv(&w[1]), &w[1], None);
    }

    let (_, c) = calc.get_or_create_calc(idx, oplog.arena.get_depth(idx));
    let ContainerDiffCalculator::Richtext(text) = c else {
        panic!("expected a richtext calculator");
    };
    let ids = text.tracked_style_ids();
    assert_eq!(ids.len(), marks, "duplicate style entries: {ids:?}");
}

#[test]
fn reclaim_cold_caches_keeps_most_recently_used_large_tracker() {
    use crate::{cursor::PosType, handler::HandlerTrait, LoroDoc};

    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();

    // Populate 4 tiny cold maps first.
    let mut cold_idxs = Vec::new();
    for i in 0..4 {
        let m = doc.get_map(format!("cold_{i}"));
        m.insert("k", i as i64).unwrap();
        cold_idxs.push(m.idx());
    }
    doc.commit_then_renew();
    let v_after_cold = doc.oplog_frontiers();

    // Populate a much larger hot text container later.
    let hot = doc.get_text("hot_big");
    let hot_idx = hot.idx();
    for i in 0..50 {
        hot.insert(0, &format!("chunk_{i:04}_abcdefghij"), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
    }
    let v_after_hot = doc.oplog_frontiers();

    let oplog = doc.oplog().lock();
    let vv = |f: &Frontiers| oplog.dag.frontiers_to_vv(f).unwrap();
    let empty_f = Frontiers::default();
    let empty_vv = VersionVector::default();

    let mut calc = DiffCalculator::new(true);
    // Round 1: diff cold maps.
    calc.calc_diff_internal(
        &oplog,
        &empty_vv,
        &empty_f,
        &vv(&v_after_cold),
        &v_after_cold,
        None,
    );
    // Round 2: diff hot text (more recent and much larger).
    calc.calc_diff_internal(
        &oplog,
        &vv(&v_after_cold),
        &v_after_cold,
        &vv(&v_after_hot),
        &v_after_hot,
        None,
    );
    assert_eq!(calc.calculators.len(), 5);
    let hot_bytes = calc.get_calc(hot_idx).unwrap().estimated_bytes();
    let max_cold_bytes = cold_idxs
        .iter()
        .map(|idx| calc.get_calc(*idx).unwrap().estimated_bytes())
        .max()
        .unwrap();
    assert!(hot_bytes > max_cold_bytes);

    // Keeping 2 hot trackers must keep the large recently-used text tracker and evict cold maps.
    let _ = calc.reclaim_cold_caches(2);
    assert_eq!(calc.calculators.len(), 2);
    assert!(
        calc.get_calc(hot_idx).is_some(),
        "reclaim_cold_caches must keep the most recently used tracker even when it is the largest"
    );
}

#[cfg(test)]
thread_local! {
    /// Diffs computed between two different versions on this thread.
    pub(crate) static DIFF_CALCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
