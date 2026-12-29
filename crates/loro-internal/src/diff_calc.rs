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
use loro_common::{FxHashMap, FxHashSet};
use loro_delta::DeltaRope;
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
    delta::{ElementDelta, MapDelta, MapValue, MovableListDeltaItem, MovableListInnerDelta},
    event::{DiffVariant, InternalDiff},
    op::{InnerContent, ListRawSlice, RichOp, SliceWithId},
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
/// Maximum number of new ops (`after \ covered_vv`) allowed on the incremental
/// `ConcurrentImportCache` fast path. Larger bulk concurrent branches fall back
/// to a fresh `DagCausalIter` replay so its peer-ordering avoids O(M * N) Fugue
/// right-origin scans (`tests::replay_order`).
const MAX_INCREMENTAL_CONCURRENT_DELTA_OPS: i64 = 64;

/// Cached CRDT trackers kept across consecutive concurrent forward imports
/// while no critical version separates them (e.g. two peers continuously
/// interleaving edits without fully syncing). Dropped as soon as `before` or
/// the previous `covered_vv` becomes critical (peers synced), a rollback
/// occurs, or memory pressure reclaims diff caches.
#[derive(Debug)]
struct ConcurrentImportCache {
    /// Critical replay base `V_base` from which all cached trackers were seeded.
    /// Every op in `covered_vv \ base_vv` has been verified to be causally after `base_vv`.
    base_vv: VersionVector,
    /// Version vector up to which all ops of cached containers in `(base_vv, covered_vv]`
    /// have been applied.
    covered_vv: VersionVector,
    /// Exact frontiers corresponding to `covered_vv`, used to detect sync points
    /// occurring between two consecutive concurrent imports in O(|after \ covered_vv|).
    covered_frontiers: Frontiers,
    trackers: FxHashMap<ContainerIdx, RichtextDiffCalculator>,
}

impl ConcurrentImportCache {
    fn estimated_bytes(&self) -> usize {
        let map_table_bytes = self.trackers.capacity()
            * (std::mem::size_of::<ContainerIdx>()
                + std::mem::size_of::<RichtextDiffCalculator>()
                + 8);
        let tracker_bytes: usize = self.trackers.values().map(|t| t.estimated_bytes()).sum();
        let vv_bytes = (self.base_vv.len() + self.covered_vv.len()) * 16
            + self.covered_frontiers.len() * std::mem::size_of::<ID>();
        std::mem::size_of::<Self>()
            .saturating_add(map_table_bytes)
            .saturating_add(tracker_bytes)
            .saturating_add(vv_bytes)
    }
}

/// TODO: persist diffCalculator and skip processed version
#[derive(Debug)]
pub struct DiffCalculator {
    /// ContainerIdx -> cached container diff calculator with depth and LRU tick
    calculators: FxHashMap<ContainerIdx, CachedContainerCalc>,
    concurrent_import_cache: Option<ConcurrentImportCache>,
    access_tick: u64,
    retain_mode: DiffCalculatorRetainMode,
    /// Report how the two versions of a tree differ rather than each op between them.
    /// Set for the diffs that are written back as ops (`Recording::is_net`).
    pub(crate) net_tree_diffs: bool,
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
    /// See [`DiffCalculator::net_tree_diffs`].
    net_tree_diffs: bool,
}

impl DiffCalcVersionInfo<'_> {
    fn has_retreat(&self) -> bool {
        let (mut retreat, _) = self.from_vv.diff_iter(self.to_vv);
        retreat.next().is_some()
    }

    fn base_is_trustworthy(&self, allow_critical: bool, source_not_in_op_context: bool) -> bool {
        (self.replay_base_is_critical && allow_critical)
            || (self.replay_base_vv == self.from_vv && !source_not_in_op_context)
    }

    fn merged_vv(&self) -> VersionVector {
        let mut merged = self.from_vv.clone();
        merged.merge(self.to_vv);
        merged
    }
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
            concurrent_import_cache: None,
            access_tick: 0,
            retain_mode: if persist {
                DiffCalculatorRetainMode::Persist
            } else {
                DiffCalculatorRetainMode::Once { used: false }
            },
            net_tree_diffs: false,
        }
    }

    pub(crate) fn clear_concurrent_import_cache(&mut self) {
        self.concurrent_import_cache = None;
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

    #[cfg(test)]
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
        let import_cache_bytes = self
            .concurrent_import_cache
            .as_ref()
            .map_or(0, |c| c.estimated_bytes());
        std::mem::size_of::<Self>()
            .saturating_add(map_table_bytes)
            .saturating_add(calc_bytes)
            .saturating_add(import_cache_bytes)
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
                loro_common::compact_sort::sort_by_key(&mut by_recency, |(idx, tick, bytes)| {
                    (std::cmp::Reverse(*tick), *bytes, *idx)
                });
                for (idx, _, _) in by_recency.into_iter().skip(keep_hot) {
                    self.calculators.remove(&idx);
                }
            }
            self.calculators.shrink_to_fit();
        } else if self.calculators.is_empty() && self.calculators.capacity() > 0 {
            self.calculators.shrink_to_fit();
        }
        // `concurrent_import_cache` is an easily rebuilt acceleration cache;
        // drop it as a whole on any Stage 1/2/full reclamation pass.
        self.concurrent_import_cache = None;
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

    /// Calculate the diff for an attached forward import (`after > before`),
    /// reusing a cached concurrent-import tracker when consecutive imports
    /// remain in an unresolved concurrent window with no critical version
    /// between them.
    pub(crate) fn try_calc_import_diff(
        &mut self,
        oplog: &super::oplog::OpLog,
        before: &crate::VersionVector,
        before_frontiers: &Frontiers,
        after: &crate::VersionVector,
        after_frontiers: &Frontiers,
        mut touched_out: Option<&mut Vec<ContainerIdx>>,
    ) -> loro_common::LoroResult<(Vec<InternalContainerDiff>, DiffMode)> {
        if before == after {
            return Ok((Vec::new(), DiffMode::Linear));
        }
        if let Some(cache) = self.concurrent_import_cache.as_ref() {
            if !oplog.shallow_since_vv().is_empty()
                || !before.includes_vv(&cache.base_vv)
                || !after.includes_vv(&cache.covered_vv)
            {
                self.concurrent_import_cache = None;
            }
        }

        if self.concurrent_import_cache.is_some() {
            match oplog.uncovered_entry_parents(before, before_frontiers, after)? {
                Some(uncovered) if uncovered.is_empty() => {
                    // `before` is critical: the concurrent episode has ended,
                    // so drop the cached trackers and take the fast linear/IGU path.
                    self.concurrent_import_cache = None;
                }
                Some(_) => {
                    // Check whether peers reached a full sync point at `covered_vv`
                    // between the previous import and this one: if every change in
                    // `after \ covered_vv` covers `covered_frontiers`, then `covered_vv`
                    // is critical and all older tracker history can be discarded cleanly
                    // via a small fresh replay from `covered_vv`.
                    let covered_is_critical = {
                        let cache = self.concurrent_import_cache.as_ref().unwrap();
                        cache.covered_vv != *after
                            && oplog
                                .uncovered_entry_parents(
                                    &cache.covered_vv,
                                    &cache.covered_frontiers,
                                    after,
                                )?
                                .is_some_and(|u| u.is_empty())
                    };
                    if covered_is_critical {
                        self.concurrent_import_cache = None;
                    }
                    let changed = if self.concurrent_import_cache.is_some() {
                        changed_containers_between(oplog, before, after)?
                    } else {
                        FxHashSet::default()
                    };
                    let all_cached = !changed.is_empty()
                        && self.concurrent_import_cache.as_ref().is_some_and(|c| {
                            if !changed.iter().all(|idx| c.trackers.contains_key(idx)) {
                                return false;
                            }
                            let delta_ops: i64 = c
                                .covered_vv
                                .diff(after)
                                .forward
                                .values()
                                .map(|s| s.content_len() as i64)
                                .sum();
                            delta_ops <= MAX_INCREMENTAL_CONCURRENT_DELTA_OPS
                        });
                    if all_cached {
                        let cache = self.concurrent_import_cache.as_mut().unwrap();
                        let mut base_still_critical = true;
                        let iter =
                            oplog.try_iter_changes_causally_in_span(&cache.covered_vv, after)?;
                        for item in iter {
                            let (change, (start_counter, end_counter), vv) = item?;
                            if !cache.base_vv.is_empty() {
                                let change_peer = change.peer();
                                let vv_ref = vv.borrow();
                                let covers_base = cache.base_vv.iter().all(|(&p, &end)| {
                                    if end <= 0 {
                                        true
                                    } else if p == change_peer {
                                        start_counter >= end
                                            || vv_ref.get(&p).copied().unwrap_or(0) >= end
                                    } else {
                                        vv_ref.get(&p).copied().unwrap_or(0) >= end
                                    }
                                });
                                if !covers_base {
                                    base_still_critical = false;
                                    break;
                                }
                            }
                            let mut visited = FxHashSet::default();
                            for_each_sliced_op_in_change(
                                &change,
                                start_counter,
                                end_counter,
                                &vv,
                                |_| true,
                                |op_vv, op| {
                                    if let Some(calc) = cache.trackers.get_mut(&op.container) {
                                        let checkout_vv =
                                            visited.insert(op.container).then_some(op_vv);
                                        calc.apply_change(
                                            oplog,
                                            RichOp::new_by_change(&change, op),
                                            checkout_vv,
                                        );
                                    }
                                },
                            );
                        }
                        if base_still_critical {
                            cache.covered_vv = after.clone();
                            cache.covered_frontiers = after_frontiers.clone();
                            let info = DiffCalcVersionInfo {
                                from_vv: before,
                                to_vv: after,
                                from_frontiers: before_frontiers,
                                to_frontiers: after_frontiers,
                                replay_base_vv: &cache.base_vv,
                                replay_base_is_critical: true,
                                net_tree_diffs: false,
                            };
                            let mut ordered: Vec<_> = changed
                                .into_iter()
                                .map(|idx| (oplog.arena.get_depth(idx), idx))
                                .collect();
                            loro_common::compact_sort::sort_by_key(&mut ordered, |x| x.0);
                            let mut diffs = Vec::with_capacity(ordered.len());
                            for (_, idx) in ordered {
                                if let Some(out) = touched_out.as_deref_mut() {
                                    out.push(idx);
                                }
                                let calc = cache.trackers.get_mut(&idx).unwrap();
                                let (diff, diff_mode) =
                                    calc.calculate_diff(idx, oplog, info, &mut |_| {});
                                calc.finish_this_round();
                                if !diff.is_empty() {
                                    diffs.push(InternalContainerDiff {
                                        idx,
                                        bring_back: false,
                                        diff: diff.into(),
                                        diff_mode,
                                        kept: None,
                                    });
                                }
                            }
                            #[cfg(test)]
                            {
                                DIFF_CALCS.with(|n| n.set(n.get() + 1));
                                CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.set(n.get() + 1));
                            }
                            return Ok((diffs, DiffMode::Import));
                        } else {
                            self.concurrent_import_cache = None;
                        }
                    }
                }
                None => {}
            }
        }

        let mut once_calc = DiffCalculator::new(false);
        let (diffs, mode, new_cache) = once_calc.try_calc_diff_internal_inner(
            oplog,
            before,
            before_frontiers,
            after,
            after_frontiers,
            None,
            true,
            touched_out,
        )?;
        if let Some(new_cache) = new_cache {
            self.concurrent_import_cache = Some(new_cache);
        }
        Ok((diffs, mode))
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
        let (diffs, mode, _) = self.try_calc_diff_internal_inner(
            oplog,
            before,
            before_frontiers,
            after,
            after_frontiers,
            container_filter,
            false,
            None,
        )?;
        Ok((diffs, mode))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_calc_diff_internal_inner(
        &mut self,
        oplog: &super::oplog::OpLog,
        before: &crate::VersionVector,
        before_frontiers: &Frontiers,
        after: &crate::VersionVector,
        after_frontiers: &Frontiers,
        container_filter: Option<&dyn Fn(ContainerIdx) -> bool>,
        capture_concurrent_cache: bool,
        touched_out: Option<&mut Vec<ContainerIdx>>,
    ) -> loro_common::LoroResult<(
        Vec<InternalContainerDiff>,
        DiffMode,
        Option<ConcurrentImportCache>,
    )> {
        if before == after {
            return Ok((Vec::new(), DiffMode::Linear, None));
        }
        #[cfg(test)]
        DIFF_CALCS.with(|n| n.set(n.get() + 1));

        let s = tracing::span!(tracing::Level::INFO, "DiffCalc", ?before, ?after,);
        let _e = s.enter();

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

        loro_common::debug!("replay_base: {:?} mode={:?}", &replay_base, calc_mode);
        let eligible_for_map_suffix_scan = is_once
            && matches!(
                origin_diff_mode,
                DiffMode::Import | DiffMode::ImportGreaterUpdates
            )
            && !oplog.is_shallow()
            && before.len() <= 256;
        // Lazily check `has_history_cache` only if a Map container actually
        // enters `DiffMode::Import`, avoiding its mutex on non-map diffs.
        let mut allow_map_suffix_scan: Option<bool> = None;
        let mut affected_set = FxHashSet::default();
        let replay_res: loro_common::LoroResult<()> = (|| {
            for item in iter {
                let (change, (start_counter, end_counter), vv) = item?;
                let mut visited = FxHashSet::default();
                let change_peer = change.peer();
                let before_peer_end = before.get(&change_peer).copied().unwrap_or(0);
                let other_peers_include_before = {
                    let vv_ref = vv.borrow();
                    before.iter().all(|(&p, &end)| {
                        p == change_peer || end <= 0 || vv_ref.get(&p).copied().unwrap_or(0) >= end
                    })
                };
                for_each_sliced_op_in_change(
                    &change,
                    start_counter,
                    end_counter,
                    &vv,
                    |idx| {
                        changed_containers
                            .as_ref()
                            .is_none_or(|containers| containers.contains(&idx))
                            && container_filter.is_none_or(|filter| filter(idx))
                    },
                    |vv, op| {
                        let container = op.container;
                        let depth = oplog.arena.get_depth(container);
                        let (old_depth, calculator) = self.get_or_create_calc(container, depth);
                        // checkout use the same diff_calculator, the depth of calculator is not updated
                        // That may cause the container to be considered deleted
                        if *old_depth != depth {
                            *old_depth = depth;
                        }

                        if affected_set.insert(container) {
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
                            if let ContainerDiffCalculator::Map(map) = calculator {
                                let track_mode = match container_mode {
                                    DiffMode::Checkout => MapTrackMode::KeysOnly,
                                    DiffMode::Import => {
                                        let allow =
                                            *allow_map_suffix_scan.get_or_insert_with(|| {
                                                eligible_for_map_suffix_scan
                                                    && !oplog.has_history_cache()
                                            });
                                        if allow {
                                            MapTrackMode::ImportCandidates
                                        } else {
                                            MapTrackMode::KeysOnly
                                        }
                                    }
                                    DiffMode::Linear => MapTrackMode::DirectLinear,
                                    DiffMode::ImportGreaterUpdates => {
                                        MapTrackMode::DirectGreaterUpdates
                                    }
                                };
                                map.start_tracking_mode(track_mode);
                            } else {
                                calculator.start_tracking(oplog, &replay_base, container_mode);
                            }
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
                            change_peer,
                        );

                        if calculator.ignores_ops_shared_by_both_versions() {
                            let op_id = ID::new(change_peer, op.ctr_last());
                            if before.includes_id(op_id) && after.includes_id(op_id) {
                                return;
                            }
                        }

                        let checkout_vv = if visited.insert(container) {
                            Some(vv)
                        } else {
                            // don't checkout if we have already checked out this container in this round
                            None
                        };
                        calculator.apply_change(
                            oplog,
                            RichOp::new_by_change(&change, op),
                            checkout_vv,
                        );
                    },
                );
            }

            // Resolve map values together (bounded suffix scan first, history cache
            // fallback otherwise) before delivering child notifications in depth order.
            self.resolve_map_diffs(
                &affected_set,
                oplog,
                before,
                before_frontiers,
                after,
                after_frontiers,
            )
        })();
        if let Err(err) = replay_res {
            for idx in affected_set {
                if let Some(entry) = self.calculators.get_mut(&idx) {
                    entry.inner.1.finish_this_round();
                }
            }
            return Err(err);
        }

        // Because we need to get correct `bring_back` value that indicates container is created during this round of diff calc,
        // we need to iterate from parents to children. i.e. from smaller depth to larger depth.
        let mut new_containers = FxHashSet::default();
        let mut container_id_to_depth = FxHashMap::default();
        let round_tick = self.next_access_tick();
        let mut all: Vec<(Option<NonZeroU32>, ContainerIdx)> = affected_set
            .into_iter()
            .map(|x| {
                let entry = self.calculators.get_mut(&x).unwrap();
                entry.last_used_tick = round_tick;
                (entry.inner.0, x)
            })
            .collect();
        let mut ans = FxHashMap::default();
        let info = DiffCalcVersionInfo {
            from_vv: before,
            to_vv: after,
            from_frontiers: before_frontiers,
            to_frontiers: after_frontiers,
            replay_base_vv: &replay_base,
            replay_base_is_critical,
            net_tree_diffs: self.net_tree_diffs,
        };
        let should_capture_cache = capture_concurrent_cache
            && is_once
            && oplog.shallow_since_vv().is_empty()
            && origin_diff_mode == DiffMode::Import
            && replay_base_is_critical
            && &replay_base != before;
        while !all.is_empty() {
            // sort by depth and lamport, ensure we iterate from top to bottom
            loro_common::compact_sort::sort_by_key(&mut all, |x| x.0);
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
                            .calculate_diff(container_idx, oplog, info, &mut |c| {
                                new_containers.insert(c.clone());
                                container_id_to_depth
                                    .insert(c.clone(), depth.and_then(|d| d.checked_add(1)));
                                oplog.arena.register_container(c);
                            });
                    entry.inner.1.finish_this_round();
                    let keep_for_cache = should_capture_cache
                        && matches!(
                            &entry.inner.1,
                            ContainerDiffCalculator::Richtext(rt)
                                if matches!(&*rt.mode, RichtextCalcMode::Crdt { .. })
                        );
                    if is_once && !keep_for_cache {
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

        if let Some(out) = touched_out {
            out.extend(self.calculators.keys().copied());
        }
        let captured_cache = if should_capture_cache {
            let mut trackers = FxHashMap::default();
            for (idx, entry) in self.calculators.drain() {
                if let ContainerDiffCalculator::Richtext(rt) = entry.inner.1 {
                    if matches!(&*rt.mode, RichtextCalcMode::Crdt { .. }) {
                        trackers.insert(idx, rt);
                    }
                }
            }
            (!trackers.is_empty()).then(|| ConcurrentImportCache {
                base_vv: replay_base,
                covered_vv: after.clone(),
                covered_frontiers: after_frontiers.clone(),
                trackers,
            })
        } else {
            None
        };

        Ok((
            ans.into_values().map(|x| x.1).collect_vec(),
            origin_diff_mode,
            captured_cache,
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
                crate::ContainerType::Map => ContainerDiffCalculator::Map(MapDiffCalculator::new()),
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

impl DiffCalculator {
    /// Resolve map diffs for all affected map calculators in this round.
    ///
    /// Maps tracking `ImportCandidates` try a bounded cold-suffix scan first so
    /// monotonic imports avoid building the full map history index. Any maps
    /// still unresolved (plus `KeysOnly` checkout maps) are resolved together
    /// through `MapHistoryCache::resolve_winners`.
    fn resolve_map_diffs(
        &mut self,
        affected: &FxHashSet<ContainerIdx>,
        oplog: &OpLog,
        before: &VersionVector,
        before_frontiers: &Frontiers,
        after: &VersionVector,
        after_frontiers: &Frontiers,
    ) -> loro_common::LoroResult<()> {
        let mut earliest: Option<Lamport> = None;
        let mut has_import_candidates = false;
        for &idx in affected {
            let Some(calc) = self.calculators.get(&idx) else {
                continue;
            };
            if let ContainerDiffCalculator::Map(map) = &calc.inner.1 {
                if let Some(map_earliest) = map.earliest_import_candidate_lamport() {
                    has_import_candidates = true;
                    earliest =
                        Some(earliest.map_or(map_earliest, |x: Lamport| x.min(map_earliest)));
                } else if map.has_import_candidates_mode() {
                    has_import_candidates = true;
                }
            }
        }

        let imports_resolved = has_import_candidates
            && earliest.is_some_and(|e| e < Lamport::MAX)
            && self.resolve_recent_map_imports(earliest.unwrap(), oplog, before)?;

        let mut maps = SmallVec::<[(ContainerIdx, MapDelta); 1]>::new();
        for &idx in affected {
            let entry = self.calculators.get_mut(&idx).unwrap();
            if let ContainerDiffCalculator::Map(map) = &mut entry.inner.1 {
                if let Some(delta) = map.resolve_or_take_for_history_cache(imports_resolved) {
                    maps.push((idx, delta));
                }
            }
        }
        if maps.is_empty() {
            return Ok(());
        }

        use crate::history_cache::VersionLamportBound;
        let from = VersionLamportBound {
            vv: before,
            max_lamport: max_lamport_for_frontiers(oplog, before_frontiers),
        };
        let to = VersionLamportBound {
            vv: after,
            max_lamport: max_lamport_for_frontiers(oplog, after_frontiers),
        };
        oplog.with_history_cache(|h| {
            for (idx, _) in &maps {
                h.ensure_shallow_map_seeded(*idx);
            }
            h.get_checkout_index()
                .map
                .resolve_winners(&mut maps, from, to, oplog);
        });
        for (idx, delta) in maps {
            let ContainerDiffCalculator::Map(map) =
                &mut self.calculators.get_mut(&idx).unwrap().inner.1
            else {
                unreachable!()
            };
            map.set_resolved_delta(delta);
        }
        Ok(())
    }

    /// A monotonic import only adds writes. A key changes winner iff the
    /// highest incoming (lamport, peer) beats every old write to the same
    /// key. Looking at live state is not sufficient because deleted roots
    /// and dead maps may no longer have their winning metadata.
    ///
    /// Each peer's lamport grows by at least one per counter. Starting at
    /// its last *old* counter, stream only the cold suffix that can tie or beat
    /// the earliest incoming candidate (without pinning cold blocks in
    /// `mem_parsed_kv`). Fall back to the full index for wide windows.
    fn resolve_recent_map_imports(
        &mut self,
        earliest: Lamport,
        oplog: &OpLog,
        before: &VersionVector,
    ) -> loro_common::LoroResult<bool> {
        oplog.check_history_parsable()?;
        let mut spans = Vec::new();
        let mut remaining = 8192u32;
        for (&peer, &end) in before.iter() {
            if end <= 0 {
                continue;
            }
            let Some(last) = oplog.dag.try_get_lamport(&ID::new(peer, end - 1))? else {
                return Ok(false);
            };
            if last < earliest {
                continue;
            }
            let count = (last - earliest).saturating_add(1).min(end as u32);
            if count > remaining {
                return Ok(false);
            }
            remaining -= count;
            spans.push(IdSpan::new(peer, end - count as Counter, end));
        }
        for span in spans {
            oplog
                .change_store()
                .visit_cold_span_changes(span, |change| {
                    let start = change
                        .ops
                        .binary_search_by(|op| op.ctr_last().cmp(&span.counter.start))
                        .unwrap_or_else(|e| e);
                    for op in &change.ops.vec()[start..] {
                        if op.counter >= span.counter.end {
                            break;
                        }
                        if op.counter < span.counter.start {
                            continue;
                        }
                        let InnerContent::Map(old) = &op.content else {
                            continue;
                        };
                        let Some(calc) = self.calculators.get_mut(&op.container) else {
                            continue;
                        };
                        let ContainerDiffCalculator::Map(map) = &mut calc.inner.1 else {
                            continue;
                        };
                        let old_lamp = RichOp::new_by_change(change, op).lamport();
                        map.suppress_candidate_if_beaten(&old.key, old_lamp, change.peer());
                    }
                })?;
        }
        Ok(true)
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
        on_new_container: &mut dyn FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode);
    /// This round of diff calc is finished, we can clear the cache
    fn finish_this_round(&mut self);
    fn mark_source_not_in_op_context(&mut self) {}
}

#[enum_dispatch]
pub(crate) trait DiffCalculatorMemory {
    fn estimated_bytes(&self) -> usize;
    fn release_transient_memory(&mut self, idx: ContainerIdx);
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

#[enum_dispatch(DiffCalculatorTrait, DiffCalculatorMemory)]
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
}

#[cfg(feature = "counter")]
impl DiffCalculatorMemory for CounterDiffCalculator {
    fn estimated_bytes(&self) -> usize {
        CounterDiffCalculator::estimated_bytes(self)
    }

    fn release_transient_memory(&mut self, idx: ContainerIdx) {
        *self = Self::new(idx);
    }
}

impl DiffCalculatorMemory for UnknownDiffCalculator {
    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }

    fn release_transient_memory(&mut self, _idx: ContainerIdx) {}
}

fn for_each_sliced_op_in_change(
    change: &crate::change::Change,
    start_counter: Counter,
    end_counter: Counter,
    vv: &std::cell::RefCell<VersionVector>,
    mut should_include: impl FnMut(ContainerIdx) -> bool,
    mut on_op: impl FnMut(&VersionVector, &crate::op::Op),
) {
    let iter_start = change
        .ops
        .binary_search_by(|op| op.ctr_last().cmp(&start_counter))
        .unwrap_or_else(|e| e);
    for mut op in &change.ops.vec()[iter_start..] {
        if op.counter >= end_counter {
            break;
        }
        if !should_include(op.container) || op.ctr_last() < start_counter {
            continue;
        }
        // PERF: we can skip the slice by using RichOp::new_slice
        let stack_sliced_op;
        if op.counter < start_counter || op.ctr_end() > end_counter {
            stack_sliced_op = Some(op.slice(
                (start_counter as usize).saturating_sub(op.counter as usize),
                op.atom_len().min((end_counter - op.counter) as usize),
            ));
            op = stack_sliced_op.as_ref().unwrap();
        }
        let mut vv = vv.borrow_mut();
        vv.extend_to_include_end_id(ID::new(change.peer(), op.counter));
        on_op(&vv, op);
    }
}

#[cold]
#[inline(never)]
fn full_rebuild_sequence_tracker(
    idx: ContainerIdx,
    oplog: &OpLog,
    vv: &VersionVector,
    mut apply: impl FnMut(&VersionVector, RichOp<'_>),
) {
    #[cfg(test)]
    FULL_TRACKER_REBUILD_COUNT.with(|c| c.set(c.get() + 1));
    replay_container_ops(idx, oplog, &VersionVector::default(), vv, &mut apply);
}

#[inline]
fn needs_sequence_tracker_reset(
    tracker: &RichtextTracker,
    start_vv: &VersionVector,
    vv: &VersionVector,
) -> bool {
    !vv.includes_vv(start_vv) || !tracker.all_vv().includes_vv(vv)
}

fn emit_rope_delta<V: loro_delta::delta_trait::DeltaValue>(
    items: impl IntoIterator<Item = CrdtRopeDelta>,
    mut on_insert: impl FnMut(&mut DeltaRope<V, ()>, RichtextChunk, ID, Option<Lamport>),
) -> DeltaRope<V, ()> {
    let mut delta = DeltaRope::new();
    for item in items {
        match item {
            CrdtRopeDelta::Retain(len) => {
                delta.push_retain(len, ());
            }
            CrdtRopeDelta::Insert { chunk, id, lamport } => {
                on_insert(&mut delta, chunk, id, lamport);
            }
            CrdtRopeDelta::Delete(len) => {
                delta.push_delete(len);
            }
        }
    }
    delta
}

/// Resolves an unknown ID span `[id, id + len)` from the shallow-root history cache
/// (for counters below `shallow_since_vv`) and then from `oplog.iter_ops`.
/// `on_shallow` returns the atom count emitted from the shallow-root prefix.
fn resolve_unknown_id_span<C>(
    oplog: &OpLog,
    mut id: ID,
    len: u32,
    ctx: &mut C,
    mut on_shallow: impl FnMut(&mut C, &crate::history_cache::ContainerHistoryCache, IdSpan) -> usize,
    mut on_op: impl FnMut(&mut C, RichOp<'_>),
) {
    // assert not unknown id
    assert_ne!(id.peer, PeerID::MAX);
    let mut acc_len = 0;
    let end = id.counter + len as Counter;
    let shallow_root = oplog.shallow_since_vv().get(&id.peer).copied().unwrap_or(0);
    if id.counter < shallow_root {
        let target_end = shallow_root.min(end);
        oplog.with_history_cache(|h| {
            acc_len += on_shallow(ctx, h, IdSpan::new(id.peer, id.counter, target_end));
        });
        id.counter = shallow_root;
    }

    if id.counter < end {
        for rich_op in oplog.iter_ops(IdSpan::new(id.peer, id.counter, end)) {
            acc_len += rich_op.content_len();
            on_op(ctx, rich_op);
        }
    }

    debug_assert_eq!(acc_len, len as usize);
}

fn notify_new_containers(slice: &SliceWithId, mut on_new_container: impl FnMut(&ContainerID)) {
    match &slice.values {
        Either::Left(values) => {
            for v in values.as_slice() {
                if let LoroValue::Container(c) = v {
                    on_new_container(c);
                }
            }
        }
        Either::Right(LoroValue::Container(c)) => on_new_container(c),
        Either::Right(_) => {}
    }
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
    visitor: &mut dyn FnMut(&VersionVector, RichOp<'_>),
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
        for_each_sliced_op_in_change(
            &change,
            start_counter,
            end_counter,
            &vv,
            |container| container == idx,
            |vv, op| visitor(vv, RichOp::new_by_change(&change, op)),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapTrackMode {
    /// Collect only touched keys; values are resolved via `MapHistoryCache`.
    KeysOnly,
    /// Collect highest incoming `(lamport, peer)` per key for a bounded cold
    /// suffix scan; falls back to `MapHistoryCache` if the window is too wide.
    ImportCandidates,
    /// Directly accumulate winning writes for linear forward diffs.
    DirectLinear,
    /// Directly accumulate winning writes for strictly greater updates.
    DirectGreaterUpdates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectMapMode {
    Linear,
    ImportGreaterUpdates,
}

/// Phase-explicit state machine for [`MapDiffCalculator`].
///
/// Unresolved tracking states (`KeysOnly`, `ImportCandidates`) must transition
/// through `DiffCalculator::resolve_map_diffs` into `Resolved` before
/// `calculate_diff` is called; direct modes (`Direct`) bypass history-cache
/// resolution.
#[derive(Debug, Default)]
enum MapCalcState {
    #[default]
    Idle,
    KeysOnly(FxHashSet<InternalString>),
    ImportCandidates(FxHashMap<InternalString, MapValue>),
    Direct {
        mode: DirectMapMode,
        updated: FxHashMap<InternalString, Option<MapValue>>,
    },
    Resolved(MapDelta),
}

#[derive(Debug)]
pub(crate) struct MapDiffCalculator {
    state: MapCalcState,
}

impl MapDiffCalculator {
    fn new() -> Self {
        Self {
            state: MapCalcState::Idle,
        }
    }

    fn start_tracking_mode(&mut self, mode: MapTrackMode) {
        self.state = match mode {
            MapTrackMode::KeysOnly => MapCalcState::KeysOnly(Default::default()),
            MapTrackMode::ImportCandidates => MapCalcState::ImportCandidates(Default::default()),
            MapTrackMode::DirectLinear => MapCalcState::Direct {
                mode: DirectMapMode::Linear,
                updated: Default::default(),
            },
            MapTrackMode::DirectGreaterUpdates => MapCalcState::Direct {
                mode: DirectMapMode::ImportGreaterUpdates,
                updated: Default::default(),
            },
        };
    }

    fn has_import_candidates_mode(&self) -> bool {
        matches!(self.state, MapCalcState::ImportCandidates(_))
    }

    fn earliest_import_candidate_lamport(&self) -> Option<Lamport> {
        let MapCalcState::ImportCandidates(candidates) = &self.state else {
            return None;
        };
        candidates.values().map(|write| write.lamp).min()
    }

    fn suppress_candidate_if_beaten(
        &mut self,
        key: &InternalString,
        old_lamp: Lamport,
        peer: PeerID,
    ) {
        let MapCalcState::ImportCandidates(candidates) = &mut self.state else {
            return;
        };
        if let Some(incoming) = candidates.get(key) {
            if (old_lamp, peer) >= (incoming.lamp, incoming.peer) {
                candidates.remove(key);
            }
        }
    }

    /// Finalize this map after the bounded suffix scan (`imports_resolved`).
    /// Returns `Some(delta)` when the map still needs `MapHistoryCache`
    /// resolution (leaving the calculator in `Idle` until `set_resolved_delta`
    /// transitions it to `Resolved`), or `None` when already resolved / direct.
    fn resolve_or_take_for_history_cache(&mut self, imports_resolved: bool) -> Option<MapDelta> {
        match std::mem::take(&mut self.state) {
            MapCalcState::KeysOnly(keys) => Some(MapDelta {
                updated: keys.into_iter().map(|k| (k, None)).collect(),
            }),
            MapCalcState::ImportCandidates(candidates) => {
                let updated = candidates.into_iter().map(|(k, v)| (k, Some(v))).collect();
                if imports_resolved {
                    self.state = MapCalcState::Resolved(MapDelta { updated });
                    None
                } else {
                    Some(MapDelta { updated })
                }
            }
            other @ (MapCalcState::Idle
            | MapCalcState::Direct { .. }
            | MapCalcState::Resolved(_)) => {
                self.state = other;
                None
            }
        }
    }

    fn set_resolved_delta(&mut self, delta: MapDelta) {
        debug_assert!(matches!(self.state, MapCalcState::Idle));
        self.state = MapCalcState::Resolved(delta);
    }
}

impl DiffCalculatorMemory for MapDiffCalculator {
    fn estimated_bytes(&self) -> usize {
        match &self.state {
            MapCalcState::Idle => 0,
            MapCalcState::KeysOnly(keys) => {
                keys.capacity() * (std::mem::size_of::<InternalString>() + 8)
            }
            MapCalcState::ImportCandidates(candidates) => {
                candidates.capacity()
                    * (std::mem::size_of::<InternalString>() + std::mem::size_of::<MapValue>() + 8)
                    + candidates
                        .values()
                        .filter_map(|mv| mv.value.as_ref())
                        .map(LoroValue::estimated_extra_heap_bytes)
                        .sum::<usize>()
            }
            MapCalcState::Direct { updated, .. } | MapCalcState::Resolved(MapDelta { updated }) => {
                updated.capacity()
                    * (std::mem::size_of::<InternalString>()
                        + std::mem::size_of::<Option<MapValue>>()
                        + 8)
                    + updated
                        .values()
                        .filter_map(|v| v.as_ref().and_then(|mv| mv.value.as_ref()))
                        .map(LoroValue::estimated_extra_heap_bytes)
                        .sum::<usize>()
            }
        }
    }

    fn release_transient_memory(&mut self, _idx: ContainerIdx) {
        self.state = MapCalcState::Idle;
    }
}

impl DiffCalculatorTrait for MapDiffCalculator {
    fn start_tracking(
        &mut self,
        _oplog: &crate::OpLog,
        _vv: &crate::VersionVector,
        mode: DiffMode,
    ) {
        let track_mode = match mode {
            DiffMode::Checkout | DiffMode::Import => MapTrackMode::KeysOnly,
            DiffMode::Linear => MapTrackMode::DirectLinear,
            DiffMode::ImportGreaterUpdates => MapTrackMode::DirectGreaterUpdates,
        };
        self.start_tracking_mode(track_mode);
    }

    fn apply_change(
        &mut self,
        _oplog: &crate::OpLog,
        op: crate::op::RichOp,
        _vv: Option<&crate::VersionVector>,
    ) {
        let map = op.raw_op().content.as_map().unwrap();
        let lamp = op.lamport();
        match &mut self.state {
            MapCalcState::KeysOnly(keys) => {
                if !keys.contains(&map.key) {
                    keys.insert(map.key.clone());
                }
            }
            MapCalcState::ImportCandidates(candidates) => {
                if let Some(old) = candidates.get(&map.key) {
                    if (old.lamp, old.peer) > (lamp, op.peer) {
                        return;
                    }
                }
                candidates.insert(
                    map.key.clone(),
                    MapValue {
                        value: map.value.clone(),
                        peer: op.peer,
                        lamp,
                    },
                );
            }
            MapCalcState::Direct { updated, .. } => {
                if let Some(Some(old)) = updated.get(&map.key) {
                    if (old.lamp, old.peer) > (lamp, op.peer) {
                        return;
                    }
                }
                updated.insert(
                    map.key.clone(),
                    Some(MapValue {
                        value: map.value.clone(),
                        peer: op.peer,
                        lamp,
                    }),
                );
            }
            MapCalcState::Idle | MapCalcState::Resolved(_) => {
                unreachable!("MapDiffCalculator::apply_change called outside tracking phase")
            }
        }
    }

    fn finish_this_round(&mut self) {
        self.state = MapCalcState::Idle;
    }

    fn calculate_diff(
        &mut self,
        _idx: ContainerIdx,
        _oplog: &super::oplog::OpLog,
        _info: DiffCalcVersionInfo,
        on_new_container: &mut dyn FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        match std::mem::take(&mut self.state) {
            MapCalcState::Resolved(delta) => {
                for write in delta.updated.values().flatten() {
                    if let Some(LoroValue::Container(id)) = &write.value {
                        on_new_container(id);
                    }
                }
                (InternalDiff::Map(delta), DiffMode::Checkout)
            }
            MapCalcState::Direct { mode, updated } => {
                let diff_mode = match mode {
                    DirectMapMode::Linear => DiffMode::Linear,
                    DirectMapMode::ImportGreaterUpdates => DiffMode::ImportGreaterUpdates,
                };
                (InternalDiff::Map(MapDelta { updated }), diff_mode)
            }
            MapCalcState::Idle => (InternalDiff::Map(MapDelta::new()), DiffMode::Checkout),
            MapCalcState::KeysOnly(_) | MapCalcState::ImportCandidates(_) => {
                unreachable!("MapDiffCalculator::calculate_diff called before resolve_map_diffs")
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

/// A list tracker and the values its chunks point into, replaced together.
#[derive(Default)]
struct ListTracker {
    tracker: RichtextTracker,
    values: TrackerValues,
    /// Positional B-tree delta while `DiffMode::Linear`. `None` means the CRDT tracker is in use.
    /// Movable lists never set this: their `start_tracking` does not call through to here.
    linear: Option<loro_delta::DeltaRope<ListRawSlice, ()>>,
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

    fn reset_if_needed(&mut self, vv: &VersionVector) -> bool {
        if needs_sequence_tracker_reset(&self.tracker, &self.start_vv, vv) {
            self.tracker.reset();
            self.start_vv = vv.clone();
            true
        } else {
            false
        }
    }

    /// A certified-critical replay base can be trusted for the same reason as
    /// in richtext (see the soundness comment in
    /// `RichtextDiffCalculator::calculate_diff`) — with less machinery, as
    /// list trackers have no style anchors. The critical arm additionally
    /// requires a non-shallow doc, which preserves the old behavior exactly:
    /// list trackers have no shallow-root seeding, and the pre-existing
    /// `base == from` arm never had a shallow term.
    fn should_rebuild(&self, info: DiffCalcVersionInfo, oplog: &OpLog) -> bool {
        let base_is_trustworthy = info.base_is_trustworthy(
            oplog.shallow_since_vv().is_empty(),
            self.source_not_in_op_context,
        );
        // A retreat never goes below a critical base, so it can only bring back
        // opaque content that a replayed op deleted.
        !base_is_trustworthy || (info.has_retreat() && self.tracker.has_deleted_unknown())
    }
}

impl DiffCalculatorMemory for ListDiffCalculator {
    fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<ListTracker>()
            .saturating_add(self.start_vv.len() * 16)
            .saturating_add(self.tracker.tracker.estimated_heap_bytes())
            .saturating_add(self.tracker.values.estimated_bytes())
    }

    fn release_transient_memory(&mut self, _idx: ContainerIdx) {
        *self.tracker = ListTracker {
            tracker: RichtextTracker::new_empty(),
            values: TrackerValues::default(),
            linear: None,
        };
        self.start_vv = VersionVector::new();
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
}

impl DiffCalculatorMemory for MovableListDiffCalculator {
    fn estimated_bytes(&self) -> usize {
        let inner = &self.inner;
        let elem_changes_bytes = inner.changed_elements.capacity()
            * (std::mem::size_of::<CompactIdLp>() + std::mem::size_of::<ElementDelta>() + 8)
            + inner
                .changed_elements
                .values()
                .map(|delta| delta.value.estimated_extra_heap_bytes())
                .sum::<usize>();
        let move_map_bytes = inner.move_id_to_elem_id.capacity()
            * (std::mem::size_of::<ID>() + std::mem::size_of::<IdLp>() + 8);
        std::mem::size_of::<ListDiffCalculator>()
            .saturating_add(std::mem::size_of::<MovableListInner>())
            .saturating_add(self.list.estimated_bytes())
            .saturating_add(elem_changes_bytes)
            .saturating_add(move_map_bytes)
    }

    fn release_transient_memory(&mut self, idx: ContainerIdx) {
        *self = Self::new(idx);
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
        self.reset_if_needed(vv);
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
                        ListRawSlice(Some(SliceWithId {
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

    fn mark_source_not_in_op_context(&mut self) {
        self.source_not_in_op_context = true;
    }

    fn calculate_diff(
        &mut self,
        idx: ContainerIdx,
        oplog: &OpLog,
        info: DiffCalcVersionInfo,
        mut on_new_container: &mut dyn FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        if let Some(rope) = self.tracker.linear.take() {
            for item in rope.iter() {
                if let loro_delta::DeltaItem::Replace {
                    value: ListRawSlice(Some(insert)),
                    ..
                } = item
                {
                    notify_new_containers(insert, &mut on_new_container);
                }
            }
            return (InternalDiff::ListRaw(rope), DiffMode::Linear);
        }

        let should_rebuild = matches!(idx.get_type(), crate::ContainerType::List)
            && self.should_rebuild(info, oplog);
        if should_rebuild {
            *self.tracker = ListTracker::default();
            let merged = info.merged_vv();
            full_rebuild_sequence_tracker(idx, oplog, &merged, |vv, op| {
                self.tracker.checkout(vv);
                self.tracker.apply_op(&op);
            });
        }

        let ListTracker {
            tracker, values, ..
        } = &mut *self.tracker;
        let has_deleted_unknown = tracker.has_deleted_unknown();
        let delta = emit_rope_delta(
            tracker.diff(info.from_vv, info.to_vv),
            |delta, value, id, lamport| {
                debug_assert!(
                    should_rebuild
                        || has_deleted_unknown
                        || !matches!(value.value(), RichtextChunkValue::Unknown(_)),
                    "the opaque below-base span leaked into a list diff"
                );
                match value.value() {
                    RichtextChunkValue::Text(range) => {
                        let lamport = lamport.unwrap();
                        values.for_each_slice(range, |offset, vals| {
                            let slice = SliceWithId {
                                values: Either::Left(vals),
                                id: IdFull::new(
                                    id.peer,
                                    id.counter + offset as Counter,
                                    lamport + offset as Lamport,
                                ),
                                elem_id: None,
                            };
                            notify_new_containers(&slice, &mut on_new_container);
                            delta.push_insert(ListRawSlice(Some(slice)), ());
                        });
                    }
                    RichtextChunkValue::StyleAnchor { .. } => unreachable!(),
                    RichtextChunkValue::Unknown(len) => {
                        resolve_unknown_list_span(idx, id, oplog, len, &mut on_new_container, delta)
                    }
                    RichtextChunkValue::MoveAnchor => {
                        resolve_unknown_list_span(idx, id, oplog, 1, &mut on_new_container, delta)
                    }
                }
            },
        );

        fn resolve_unknown_list_span(
            idx: ContainerIdx,
            id: ID,
            oplog: &OpLog,
            len: u32,
            on_new_container: &mut impl FnMut(&ContainerID),
            delta: &mut DeltaRope<ListRawSlice, ()>,
        ) {
            resolve_unknown_id_span(
                oplog,
                id,
                len,
                &mut (delta, on_new_container),
                |(delta, on_new), h, span| {
                    let mut n = 0;
                    for c in h.find_list_chunks_in(idx, span) {
                        n += c.len();
                        assert!(c.values.is_right());
                        notify_new_containers(&c, &mut **on_new);
                        delta.push_insert(ListRawSlice(Some(c)), ());
                    }
                    n
                },
                |(delta, on_new), rich_op| {
                    let op = rich_op.op();
                    let id_full = IdFull::new(id.peer, op.counter, rich_op.lamport());
                    let slice = match op.content.as_list().unwrap() {
                        InnerListOp::Insert { slice, .. } => SliceWithId {
                            values: Either::Left(slice.clone()),
                            id: id_full,
                            elem_id: None,
                        },
                        InnerListOp::Move { elem_id, .. } => SliceWithId {
                            // We do NOT need an actual value range,
                            // movable list container will only use the id info
                            values: Either::Right(LoroValue::Null),
                            id: id_full,
                            elem_id: Some(elem_id.compact()),
                        },
                        _ => return,
                    };
                    notify_new_containers(&slice, &mut **on_new);
                    delta.push_insert(ListRawSlice(Some(slice)), ());
                },
            );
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

fn max_lamport_for_frontiers(oplog: &OpLog, frontiers: &Frontiers) -> Lamport {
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
    fn style(&self, idx: usize) -> &Arc<StyleOp> {
        &self.entries[idx].0
    }

    #[inline]
    fn end_pos(&self, idx: usize) -> usize {
        self.entries[idx].1
    }

    #[inline]
    fn set_end_pos(&mut self, idx: usize, end_pos: usize) {
        self.entries[idx].1 = end_pos;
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
                    std::mem::size_of::<StyleOp>()
                        .saturating_add(op.value.estimated_extra_heap_bytes())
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

impl DiffCalculatorMemory for RichtextDiffCalculator {
    fn estimated_bytes(&self) -> usize {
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

    fn release_transient_memory(&mut self, _idx: ContainerIdx) {
        *self.mode = RichtextCalcMode::Uninitialized;
    }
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
                StyleOp::from_style_start(start_op.lamport(), style_start_id, style),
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

                        loro_common::compact_sort::sort_unstable_by_key(
                            &mut segments,
                            |(_, pos, _)| *pos,
                        );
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
                            Arc::new(StyleOp::from_style_start(op.lamport(), id, style)),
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
                    let style_id = styles.get_idx(start_id).unwrap_or_else(|| {
                        let (style, end) = Self::style_for_end_anchor(oplog, &op)
                            .expect("Unhandled checkout case");
                        styles.push(Arc::new(style), end)
                    });
                    let end_pos = styles.end_pos(style_id);
                    tracker.insert(
                        op.id_full(),
                        // need to shift 1 because we insert the start style anchor before this pos
                        (end_pos + 1).min(tracker.len()),
                        RichtextChunk::new_style_anchor(style_id as u32, AnchorType::End),
                    );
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

                    let style_id = styles
                        .get_idx(style.id())
                        .unwrap_or_else(|| styles.push(style.clone(), pos));

                    if anchor_type == AnchorType::End {
                        styles.set_end_pos(style_id, pos.saturating_sub(1));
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

        loro_common::compact_sort::sort_unstable_by_key(&mut seed_items, |item| {
            (item.id.peer, item.id.counter)
        });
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
                        replay_container_ops(
                            full.container,
                            oplog,
                            &full.vv,
                            &target,
                            &mut |vv: &VersionVector, op: RichOp<'_>| {
                                tracker.checkout(vv);
                                Self::apply_crdt_op_to_tracker(oplog, tracker, styles, texts, op);
                            },
                        );
                        full.vv = target;
                    }
                } else if needs_sequence_tracker_reset(tracker, start_vv, vv) {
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

    fn mark_source_not_in_op_context(&mut self) {
        if let RichtextCalcMode::Crdt {
            source_not_in_op_context,
            ..
        } = &mut *self.mode
        {
            *source_not_in_op_context = true;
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
                        let style_op = Arc::new(StyleOp::from_style_start(
                            op.lamport(),
                            op.id_start(),
                            style,
                        ));

                        *last_style_start = Some((style_op.clone(), style.end));
                        diff.insert_value(
                            style.start as usize,
                            RichtextStateChunk::new_style(style_op, AnchorType::Start),
                            (),
                        );
                    }
                    InnerListOp::StyleEnd => {
                        let matches_last = last_style_start.as_ref().is_some_and(|(s, _)| {
                            s.peer == op.peer && s.cnt == op.id_start().counter - 1
                        });
                        let (style_op, pos) = if matches_last {
                            last_style_start.take().unwrap()
                        } else {
                            let Some((style_op, pos)) = Self::style_for_end_anchor(oplog, &op)
                            else {
                                panic!("Unhandled checkout case")
                            };
                            (Arc::new(style_op), pos as u32)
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
        _: &mut dyn FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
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
                let base_is_trustworthy = info.base_is_trustworthy(true, *source_not_in_op_context);
                // A full tracker has no opaque span to distrust: it holds
                // every op up to the replay base, and the replay added the
                // rest up to both versions.
                let should_rebuild = !oplog.shallow_since_vv().is_empty()
                    || (full.is_none() && (info.has_retreat() || !base_is_trustworthy));
                if should_rebuild {
                    // Preserve correctness by replacing the visible source state with the
                    // target state reconstructed from CRDT ids. Shallow docs seed from the
                    // shallow-root state and replay only the retained suffix of history.
                    **tracker = RichtextTracker::new_with_unknown();
                    *styles = StyleTable::default();
                    *texts = TrackerTexts::default();
                    let merged = info.merged_vv();
                    if !oplog.shallow_since_vv().is_empty() {
                        Self::seed_tracker_from_shallow_root(idx, oplog, tracker, styles, &merged);
                    }
                    full_rebuild_sequence_tracker(idx, oplog, &merged, |vv, op| {
                        tracker.checkout(vv);
                        Self::apply_crdt_op_to_tracker(oplog, tracker, styles, texts, op);
                    });
                    // `start_vv` is deliberately left as-is: the rebuild's real seed is even
                    // lower (the empty version, or the shallow root), so the reseed test in
                    // `start_tracking` only becomes more conservative.
                    // A tracker seeded from a shallow root keeps that root's state as seeded
                    // spans, so only one built from empty history is kept as full.
                    *full = oplog.shallow_since_vv().is_empty().then_some(FullTracker {
                        container: idx,
                        vv: merged,
                    });
                } else if let Some(full) = full {
                    full.vv.merge(info.from_vv);
                    full.vv.merge(info.to_vv);
                }

                let delta = emit_rope_delta(
                    tracker.diff(info.from_vv, info.to_vv),
                    |delta, value, id, lamport| {
                        // When `!should_rebuild`, `has_retreat` ensures a forward-only diff
                        // cannot emit the opaque span as an insert (a full tracker may retreat
                        // here because its opaque span stands for no content).
                        debug_assert!(
                            should_rebuild
                                || !matches!(value.value(), RichtextChunkValue::Unknown(_)),
                            "the opaque below-base span leaked into a richtext diff"
                        );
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
                                        style: styles.style(id as usize).clone(),
                                        anchor_type,
                                    },
                                    (),
                                );
                            }
                            RichtextChunkValue::Unknown(len) => resolve_unknown_id_span(
                                oplog,
                                id,
                                len,
                                delta,
                                |delta, h, span| {
                                    let mut n = 0;
                                    for c in h.find_text_chunks_in(idx, span) {
                                        n += c.rle_len();
                                        delta.push_insert(c, ());
                                    }
                                    n
                                },
                                |delta, rich_op| {
                                    let op = rich_op.op();
                                    let content = op.content.as_list().unwrap();
                                    match content {
                                        InnerListOp::InsertText { slice, .. } => {
                                            delta.push_insert(
                                                RichtextStateChunk::Text(TextChunk::new(
                                                    slice.clone(),
                                                    IdFull::new(
                                                        id.peer,
                                                        op.counter,
                                                        rich_op.lamport(),
                                                    ),
                                                )),
                                                (),
                                            );
                                        }
                                        _ => unreachable!("{:?}", content),
                                    }
                                },
                            ),
                            RichtextChunkValue::MoveAnchor => unreachable!(),
                        }
                    },
                );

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
        self.inner.changed_elements.clear();
        if self.list.reset_if_needed(vv) {
            self.inner.move_id_to_elem_id.clear();
        }
        self.list.tracker.checkout(vv);
        self.inner.current_mode = mode;
    }

    fn mark_source_not_in_op_context(&mut self) {
        self.list.mark_source_not_in_op_context();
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
                let change = self
                    .inner
                    .changed_elements
                    .entry(elem_id.compact())
                    .or_insert_with(ElementDelta::placeholder);
                if change.pos.is_none_or(|p| p <= idlp) {
                    change.pos = Some(idlp);
                }
            }
            InnerListOp::Set(set) => {
                let idlp = IdLp::new(op.peer, op.lamport());
                let change = self
                    .inner
                    .changed_elements
                    .entry(set.elem_id.compact())
                    .or_insert_with(ElementDelta::placeholder);
                if change.value_id.is_none_or(|v| v <= idlp) {
                    change.value_id = Some(idlp);
                    change.value_updated = true;
                    if !skip_value_clone {
                        change.value = set.value.clone();
                    }
                }
            }
            InnerListOp::StyleStart { .. }
            | InnerListOp::StyleEnd
            | InnerListOp::InsertText { .. } => unreachable!(),
        }

        let is_checkout = matches!(self.inner.current_mode, DiffMode::Checkout);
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
        on_new_container: &mut dyn FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        // As for lists: the element phase reads positions and values from the
        // checkout index, and every replayed move is in `move_id_to_elem_id`.
        if self.list.should_rebuild(info, oplog) {
            *self.list.tracker = ListTracker::default();
            self.inner.move_id_to_elem_id = FxHashMap::default();
            let merged = info.merged_vv();
            full_rebuild_sequence_tracker(idx, oplog, &merged, |vv, op| {
                self.list.tracker.checkout(vv);
                Self::apply_op_to_tracker(
                    &mut self.list.tracker,
                    &mut self.inner.move_id_to_elem_id,
                    oplog,
                    &op,
                    true,
                );
            });
        }

        let (InternalDiff::ListRaw(list_diff), diff_mode) =
            self.list.calculate_diff(idx, oplog, info, &mut |_| {})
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

        let mut list_items = Vec::new();
        for x in list_diff.iter() {
            match x {
                loro_delta::DeltaItem::Retain { len, .. } => {
                    list_items.push(MovableListDeltaItem::Retain(*len));
                }
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if let Some(insert) = &value.0 {
                        let len = insert.len();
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
                        list_items.push(MovableListDeltaItem::Insert(new_insert));
                    }
                    if *delete > 0 {
                        list_items.push(MovableListDeltaItem::Delete(*delete));
                    }
                }
            }
        }
        let list_diff = list_items;

        if is_checkout {
            let from_max_lamport = max_lamport_for_frontiers(oplog, info.from_frontiers);
            let to_max_lamport = max_lamport_for_frontiers(oplog, info.to_frontiers);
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
                    let is_new = old_pos.is_none() && old_value.is_none();
                    if is_new {
                        if let LoroValue::Container(c) = &value.value {
                            on_new_container(c);
                        }
                    }
                    // TODO: PERF: can be filtered based on the list_diff and whether the pos/value are updated
                    *change = ElementDelta {
                        pos: Some(pos.idlp()),
                        value: value.value.clone(),
                        value_id: Some(IdLp::new(value.peer, value.lamport)),
                        value_updated: is_new || old_value.unwrap().value != value.value,
                    };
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
fn checkout_lamport_bound_leaves_cold_endpoints_unparsed() {
    use crate::{cursor::PosType, LoroDoc};
    let doc = LoroDoc::new_auto_commit();
    doc.set_peer_id(1).unwrap();
    doc.get_map("m")
        .insert("key", "x".repeat(128 * 1024))
        .unwrap();
    doc.get_text("body")
        .insert(0, "abc", PosType::Unicode)
        .unwrap();
    doc.commit_then_renew();
    doc.compact_change_store();
    let before = doc.memory_stats().change_cache_bytes;
    {
        let oplog = doc.oplog().lock();
        // A single change with a map op followed by a three-character
        // insertion. Even inside the insertion the bound uses its first ID.
        let expected = oplog.get_lamport_at(ID::new(1, 1)).unwrap();
        for counter in 0..4 {
            assert_eq!(oplog.get_max_lamport_at(ID::new(1, counter)), expected);
        }
    }
    assert_eq!(doc.memory_stats().change_cache_bytes, before);
}

#[test]
fn recent_map_import_matches_full_index_and_falls_back_on_wide_window() {
    use crate::{loro::ExportMode, LoroDoc, MapHandler};
    // 1. Bounded suffix scan: ties, deletions, child containers, and cold-cache preservation.
    for (a, b) in [(1, 2), (2, 1)] {
        let base = LoroDoc::new_auto_commit();
        base.set_peer_id(99).unwrap();
        base.get_map("m").insert("race", 1).unwrap();
        base.commit_then_renew();
        let left = base.fork();
        left.set_peer_id(a).unwrap();
        let right = base.fork();
        right.set_peer_id(b).unwrap();
        for (doc, peer) in [(&left, a), (&right, b)] {
            let m = doc.get_map("m");
            if peer == a {
                m.delete("race").unwrap();
            } else {
                m.insert("race", 2).unwrap();
            }
            m.insert("equal", "same").unwrap();
            m.insert_container("child", MapHandler::new_detached())
                .unwrap()
                .insert("writer", peer as i32)
                .unwrap();
            doc.commit_then_renew();
        }
        let body = left.export(ExportMode::snapshot()).unwrap();
        let update = right.export(ExportMode::updates(&left.oplog_vv())).unwrap();
        let cold = LoroDoc::from_snapshot(&body).unwrap();
        let indexed = LoroDoc::from_snapshot(&body).unwrap();
        indexed
            .oplog()
            .lock()
            .with_history_cache(|h| h.ensure_all_caches_exist());
        assert!(indexed.has_history_cache());
        cold.import(&update).unwrap();
        indexed.import(&update).unwrap();
        assert!(!cold.has_history_cache());
        assert_eq!(cold.get_state_deep_value(), indexed.get_state_deep_value());
        assert_eq!(cold.oplog_vv(), indexed.oplog_vv());
        let m = cold.get_map("m");
        assert_eq!(m.get_last_editor("equal"), Some(2));
        assert_eq!(m.get("race"), (a < b).then(|| 2.into()));
        assert_eq!(m.get("child"), indexed.get_map("m").get("child"));
        // Suffix scan must not have pinned peer 99's cold base block in `mem_parsed_kv`.
        assert!(cold
            .oplog()
            .lock()
            .change_store()
            .unparsed_block_bytes(ID::new(99, 0))
            .is_some());
    }

    // 2. Wide lamport window (> 8192): falls back to full history cache.
    let left = LoroDoc::new_auto_commit();
    left.set_peer_id(1).unwrap();
    let right = LoroDoc::new_auto_commit();
    right.set_peer_id(2).unwrap();
    left.get_map("m").insert("k", "early").unwrap();
    left.get_text("body")
        .insert(0, &"a".repeat(9000), crate::cursor::PosType::Unicode)
        .unwrap();
    left.get_map("m").insert("k", "late").unwrap();
    left.commit_then_renew();
    right.get_map("m").insert("k", "other").unwrap();
    let update = right.export(ExportMode::all_updates()).unwrap();
    left.import(&update).unwrap();
    assert!(left.has_history_cache());
    assert_eq!(left.get_map("m").get("k"), Some("late".into()));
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

#[test]
fn concurrent_import_cache_hits_on_interleaved_edits_and_clears_on_sync() {
    use crate::cursor::PosType;
    use crate::encoding::ExportMode;

    let a = crate::LoroDoc::new_auto_commit();
    let b = crate::LoroDoc::new_auto_commit();
    a.set_peer_id(1).unwrap();
    b.set_peer_id(2).unwrap();
    a.get_text("text")
        .insert(0, "hello world", PosType::Unicode)
        .unwrap();
    a.commit_then_renew();
    let snap = a.export(ExportMode::Snapshot).unwrap();
    b.import(&snap).unwrap();
    let server = crate::LoroDoc::new_auto_commit();
    server.import(&snap).unwrap();

    let ta = a.get_text("text");
    let tb = b.get_text("text");
    let mut to_a: Option<Vec<u8>> = None;
    let mut to_b: Option<Vec<u8>> = None;

    let hits_before = CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get());
    for k in 0..30 {
        let va = a.oplog_vv();
        ta.insert(1, "a", PosType::Unicode).unwrap();
        a.commit_then_renew();
        let ua = a.export(ExportMode::updates(&va)).unwrap();

        let vb = b.oplog_vv();
        tb.insert(tb.len_unicode() - 1, "b", PosType::Unicode)
            .unwrap();
        b.commit_then_renew();
        let ub = b.export(ExportMode::updates(&vb)).unwrap();

        server.import(&ua).unwrap();
        server.import(&ub).unwrap();
        if let Some(u) = to_a.replace(ub) {
            a.import(&u).unwrap();
        }
        if let Some(u) = to_b.replace(ua) {
            b.import(&u).unwrap();
        }
        if k == 15 {
            // Reclaiming caches mid-stream must remain sound and re-populate cleanly.
            a.free_diff_calculator();
        }
    }
    let hits = CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get()) - hits_before;
    // Every subsequent concurrent import on a, b, and server should hit the cache.
    assert!(
        hits >= 80,
        "expected concurrent import cache hits across peers and server, got {hits}"
    );
    assert!(a.diff_calculator.lock().concurrent_import_cache.is_some());
    assert!(b.diff_calculator.lock().concurrent_import_cache.is_some());
    assert!(server
        .diff_calculator
        .lock()
        .concurrent_import_cache
        .is_some());

    // Deliver the remaining in-flight updates so both peers reach full sync,
    // then perform one causally-greater edit: the cache must be cleared.
    if let Some(u) = to_a.take() {
        a.import(&u).unwrap();
    }
    if let Some(u) = to_b.take() {
        b.import(&u).unwrap();
    }
    assert_eq!(ta.to_string(), tb.to_string());
    assert_eq!(ta.to_string(), server.get_text("text").to_string());

    let va = a.oplog_vv();
    ta.insert(0, "!", PosType::Unicode).unwrap();
    a.commit_then_renew();
    let sync_update = a.export(ExportMode::updates(&va)).unwrap();
    b.import(&sync_update).unwrap();
    server.import(&sync_update).unwrap();
    assert!(
        b.diff_calculator.lock().concurrent_import_cache.is_none(),
        "concurrent import cache must clear once before is critical"
    );
    assert!(
        server
            .diff_calculator
            .lock()
            .concurrent_import_cache
            .is_none(),
        "server concurrent import cache must clear once before is critical"
    );
    assert_eq!(ta.to_string(), tb.to_string());
    assert_eq!(ta.to_string(), server.get_text("text").to_string());
}

#[test]
fn warm_concurrent_cache_hit_hard_rollback_and_late_branch() {
    use crate::{cursor::PosType, encoding::ExportMode, LoroDoc, MemoryBudget};

    for late in [false, true] {
        let a = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        let c = a.fork();
        c.set_peer_id(3).unwrap();
        c.get_text("t").insert_unicode(0, "C").unwrap();
        c.commit_then_renew();

        a.get_text("t").insert_unicode(0, "prefix").unwrap();
        a.commit_then_renew();
        let b = a.fork();
        b.set_peer_id(2).unwrap();

        // Keep peers in an unresolved lag=1 concurrent window above the non-empty
        // "prefix" base so `covered_vv` is NOT critical and the next import hits the cache.
        let mut to_a: Option<Vec<u8>> = None;
        let mut to_b: Option<Vec<u8>> = None;
        for _ in 0..5 {
            let va = a.oplog_vv();
            a.get_text("t").insert_unicode(1, "a").unwrap();
            a.commit_then_renew();
            let ua = a.export(ExportMode::updates(&va)).unwrap();

            let vb = b.oplog_vv();
            b.get_text("t").insert_unicode(1, "b").unwrap();
            b.commit_then_renew();
            let ub = b.export(ExportMode::updates(&vb)).unwrap();

            if let Some(u) = to_a.replace(ub) {
                a.import(&u).unwrap();
            }
            if let Some(u) = to_b.replace(ua) {
                b.import(&u).unwrap();
            }
        }
        let base = a
            .diff_calculator
            .lock()
            .concurrent_import_cache
            .as_ref()
            .unwrap()
            .base_vv
            .clone();
        assert!(!base.is_empty());

        let hits = CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get());
        if late {
            // Peer C's op is below non-empty `base_vv`: cache must invalidate without a hit.
            a.import(&c.export(ExportMode::all_updates()).unwrap())
                .unwrap();
            assert_eq!(hits, CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get()));
            assert!(a
                .diff_calculator
                .lock()
                .concurrent_import_cache
                .as_ref()
                .is_none_or(|cache| cache.base_vv.is_empty()));
        } else {
            // Next update from B hits the warm cache, then fails hard budget and rolls back,
            // clearing the cache; retrying with a different update reusing the same op id succeeds.
            let inflight = to_a.take().unwrap();
            a.import(&inflight).unwrap();
            let v = b.oplog_vv();
            let b2 = b.fork();
            b2.set_peer_id(2).unwrap();
            a.get_text("t").insert_unicode(1, "local").unwrap();
            a.commit_then_renew();
            let mut x = 4u64;
            let payload: String = (0..100_000)
                .map(|_| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (65 + ((x >> 32) % 26) as u8) as char
                })
                .collect();
            b.get_text("t")
                .mark(0, 1, "bold", payload.into(), PosType::Unicode)
                .unwrap();
            b.commit_then_renew();
            let bad = b.export(ExportMode::updates(&v)).unwrap();

            let old = a.get_text("t").get_delta();
            let vv = a.oplog_vv();
            let hits_before_bad = CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get());
            a.set_memory_budget(
                MemoryBudget::default().with_max_doc_bytes(a.memory_stats().total_bytes + 30_000),
            );
            assert!(a.diff_calculator.lock().concurrent_import_cache.is_some());
            assert!(a.import(&bad).is_err());
            assert_eq!(
                hits_before_bad + 1,
                CONCURRENT_IMPORT_CACHE_HITS.with(|n| n.get())
            );
            assert!(a.diff_calculator.lock().concurrent_import_cache.is_none());
            assert_eq!(a.oplog_vv(), vv);
            assert_eq!(a.get_text("t").get_delta(), old);

            a.set_memory_budget(Default::default());
            b2.get_text("t").insert_unicode(1, "different").unwrap();
            b2.commit_then_renew();
            a.import(&b2.export(ExportMode::updates(&v)).unwrap())
                .unwrap();
        }
        let oracle = LoroDoc::new_auto_commit();
        oracle
            .import(&a.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(
            a.get_text("t").get_delta(),
            oracle.get_text("t").get_delta()
        );
    }
}

#[cfg(test)]
thread_local! {
    /// Diffs computed between two different versions on this thread.
    pub(crate) static DIFF_CALCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Incremental concurrent-import cache hits on this thread.
    pub(crate) static CONCURRENT_IMPORT_CACHE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
