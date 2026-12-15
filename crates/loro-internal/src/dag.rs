//! DAG (Directed Acyclic Graph) is a common data structure in distributed system.
//!
//! This mod contains the DAGs in our CRDT. It's not a general DAG, it has some specific properties that
//! we used to optimize the speed:
//! - Each node has lamport clock.
//! - Each node has its ID (client_id, counter).
//! - We use ID to refer to node rather than content addressing (hash)
//!
use std::{borrow::Cow, collections::BinaryHeap, fmt::Debug};

use loro_common::{FxHashMap, FxHashSet};
use loro_common::{IdSpanVector, LoroError, LoroResult};
use rle::{HasLength, Sliceable};
mod iter;
pub(crate) use iter::DagCausalIter;
#[cfg(feature = "test_utils")]
mod test;
#[cfg(feature = "test_utils")]
pub use test::{fuzz_alloc_tree, Interaction};

use crate::{
    change::Lamport,
    diff_calc::DiffMode,
    id::{Counter, PeerID, ID},
    span::{CounterSpan, HasId, HasIdSpan, HasLamport, HasLamportSpan, IdSpan},
    version::{Frontiers, VersionVector, VersionVectorDiff},
};

pub(crate) trait DagNode: HasLamport + HasId + HasLength + Debug + Sliceable {
    fn deps(&self) -> &Frontiers;

    #[cfg(test)]
    #[inline]
    fn get_lamport_from_counter(&self, c: Counter) -> Lamport {
        self.lamport() + c as Lamport - self.id_start().counter as Lamport
    }
}

/// Dag (Directed Acyclic Graph).
///
/// We have following invariance in DAG
/// - All deps' lamports are smaller than current node's lamport
pub(crate) trait Dag: Debug {
    type Node: DagNode;

    fn get(&self, id: ID) -> Option<Self::Node>;
    fn try_get(&self, id: ID) -> LoroResult<Option<Self::Node>> {
        Ok(self.get(id))
    }
    #[allow(unused)]
    fn frontier(&self) -> &Frontiers;
    #[allow(unused)]
    fn vv(&self) -> &VersionVector;
    fn contains(&self, id: ID) -> bool;
    fn is_pruned(&self, _id: ID) -> bool {
        false
    }
    fn is_before_shallow_root(&self, _frontiers: &Frontiers) -> bool {
        false
    }
    /// Whether `target` is `dep` or in its causal past, or `None` when this
    /// DAG cannot tell cheaply.
    fn try_does_id_cover(&self, _dep: ID, _target: ID) -> LoroResult<Option<bool>> {
        Ok(None)
    }
}

/// Whether the meet of two versions can serve as the replay base between them.
#[derive(Debug)]
pub(crate) enum MeetAsBase {
    /// The meet is a valid replay base for the returned diff mode. That makes
    /// it a critical version only in non-`Checkout` modes (spec S3). In
    /// `Checkout` mode it is just the meet, and ops above it may be concurrent
    /// with one of its heads; checkout consumers accept that (spec Q7).
    Valid(Frontiers),
    /// A concurrent branch crosses the meet, so replaying from it would
    /// leave concurrency unadjudicated. The caller must retreat to a critical
    /// version below it (see `docs/critical-version-spec.md`).
    NeedsCriticalRetreat,
}

pub(crate) trait DagUtils: Dag {
    /// The replay base for diffing `a_id` into `b_id`: the meet when it is a
    /// valid base for the diff mode, else the latest single-head critical
    /// version.
    ///
    /// This is NOT always a critical version: in `DiffMode::Checkout` it may be
    /// a meet with concurrent ops above it (see [`MeetAsBase::Valid`]). Callers
    /// that need every other op to be before or after the result, such as the
    /// shallow snapshot root, must use
    /// [`Self::latest_single_head_critical_version`] (loro-dev/loro#1095).
    ///
    /// Only the DAG tests call it: the tree calculator used to, and now takes its
    /// window from the two versions (`context/tree-checkout-window.md`).
    #[cfg(test)]
    fn find_replay_base(&self, a_id: &Frontiers, b_id: &Frontiers) -> (Frontiers, DiffMode);
    /// Like `find_replay_base`, but leaves the conservative
    /// fallback to the caller: on [`MeetAsBase::NeedsCriticalRetreat`] the
    /// caller must retreat to a critical version (via
    /// [`Self::latest_single_head_critical_version`], or a cheaper multi-head
    /// one it can find itself). Finding the single-head cut walks the whole
    /// DAG, so callers that usually have a better answer should not pay for
    /// it up front.
    #[cfg(test)]
    fn find_meet_and_mode(&self, a_id: &Frontiers, b_id: &Frontiers) -> (MeetAsBase, DiffMode) {
        self.try_find_meet_and_mode(a_id, b_id).unwrap()
    }
    fn try_find_meet_and_mode(
        &self,
        a_id: &Frontiers,
        b_id: &Frontiers,
    ) -> LoroResult<(MeetAsBase, DiffMode)>;
    #[cfg(test)]
    fn latest_single_head_critical_version(&self, a_id: &Frontiers, b_id: &Frontiers) -> Frontiers {
        self.try_latest_single_head_critical_version(a_id, b_id)
            .unwrap()
    }
    fn try_latest_single_head_critical_version(
        &self,
        a_id: &Frontiers,
        b_id: &Frontiers,
    ) -> LoroResult<Frontiers>;
    #[cfg(test)]
    fn find_path(&self, from: &Frontiers, to: &Frontiers) -> VersionVectorDiff {
        self.try_find_path(from, to).unwrap()
    }
    fn try_find_path(&self, from: &Frontiers, to: &Frontiers) -> LoroResult<VersionVectorDiff>;
}

impl<T: Dag + ?Sized> DagUtils for T {
    #[cfg(test)]
    #[inline]
    fn find_replay_base(&self, a_id: &Frontiers, b_id: &Frontiers) -> (Frontiers, DiffMode) {
        // TODO: perf: make it also return the spans to reach the replay base
        let (meet, mode) = self.find_meet_and_mode(a_id, b_id);
        let base = match meet {
            MeetAsBase::Valid(meet) => meet,
            MeetAsBase::NeedsCriticalRetreat => {
                self.latest_single_head_critical_version(a_id, b_id)
            }
        };
        (base, mode)
    }

    #[inline]
    fn try_find_meet_and_mode(
        &self,
        a_id: &Frontiers,
        b_id: &Frontiers,
    ) -> LoroResult<(MeetAsBase, DiffMode)> {
        find_meet_and_mode(&|id| self.try_get(id), a_id, b_id)
    }

    #[inline]
    fn try_latest_single_head_critical_version(
        &self,
        a_id: &Frontiers,
        b_id: &Frontiers,
    ) -> LoroResult<Frontiers> {
        latest_single_head_critical_version(
            &|id| self.try_get(id),
            &|dep, target| self.try_does_id_cover(dep, target),
            a_id,
            b_id,
        )
    }

    fn try_find_path(&self, from: &Frontiers, to: &Frontiers) -> LoroResult<VersionVectorDiff> {
        for id in from.iter().chain(to.iter()) {
            if id.counter < 0 || !self.contains(id) {
                return Err(LoroError::FrontiersNotFound(id));
            }
        }
        let mut ans = VersionVectorDiff::default();
        if from == to {
            return Ok(ans);
        }
        if self.is_before_shallow_root(from) || self.is_before_shallow_root(to) {
            return Err(LoroError::SwitchToVersionBeforeShallowRoot);
        }

        if from.len() == 1 && to.len() == 1 {
            let from = from.as_single().unwrap();
            let to = to.as_single().unwrap();
            if from.peer == to.peer {
                let from_span = self
                    .try_get(from)?
                    .ok_or(LoroError::FrontiersNotFound(from))?;
                let to_span = self.try_get(to)?.ok_or(LoroError::FrontiersNotFound(to))?;
                match same_peer_single_relation(from, &from_span, to, &to_span) {
                    Some(SamePeerOrder::LeftBeforeRight) => {
                        ans.forward.insert(
                            from.peer,
                            CounterSpan::new(from.counter + 1, to.counter + 1),
                        );
                        return Ok(ans);
                    }
                    Some(SamePeerOrder::RightBeforeLeft) => {
                        ans.retreat.insert(
                            from.peer,
                            CounterSpan::new(to.counter + 1, from.counter + 1),
                        );
                        return Ok(ans);
                    }
                    None => {}
                }
            }
        }

        _walk_to_meet(
            &|v| self.try_get(v),
            &|id| self.is_pruned(id),
            from,
            to,
            &mut |span, node_type| match node_type {
                NodeType::A => ans.merge_left(span),
                NodeType::B => ans.merge_right(span),
                NodeType::Shared => {
                    ans.subtract_start_left(span);
                    ans.subtract_start_right(span);
                }
            },
        )?;

        Ok(ans)
    }
}

/// Tracks uncovered `(peer, counter, lamport)` targets while walking DAG
/// ancestors in descending `lamport_last` order.
pub(crate) struct CoverTargets {
    by_peer: FxHashMap<PeerID, smallvec::SmallVec<[(Counter, Lamport); 1]>>,
    remaining: usize,
    pub(crate) min_lamport: Lamport,
}

impl CoverTargets {
    pub(crate) fn new() -> Self {
        Self {
            by_peer: FxHashMap::default(),
            remaining: 0,
            min_lamport: Lamport::MAX,
        }
    }

    pub(crate) fn insert(&mut self, id: ID, lamport: Lamport) {
        self.by_peer
            .entry(id.peer)
            .or_default()
            .push((id.counter, lamport));
        self.remaining += 1;
        self.min_lamport = self.min_lamport.min(lamport);
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.remaining == 0
    }

    fn retain_peer(&mut self, peer: PeerID, mut keep: impl FnMut(Counter) -> bool) -> bool {
        let Some(entries) = self.by_peer.get_mut(&peer) else {
            return false;
        };
        let before = entries.len();
        let mut dropped_min = false;
        entries.retain(|&mut (c, lp)| {
            let k = keep(c);
            if !k {
                dropped_min |= lp == self.min_lamport;
            }
            k
        });
        let removed = before - entries.len();
        if removed > 0 {
            self.remaining -= removed;
            if entries.is_empty() {
                self.by_peer.remove(&peer);
            }
            if dropped_min {
                self.recompute_min();
            }
        }
        removed > 0
    }

    pub(crate) fn take(&mut self, id: ID) -> bool {
        self.retain_peer(id.peer, |c| c != id.counter)
    }

    pub(crate) fn cover_span(&mut self, peer: PeerID, start_c: Counter, end_c: Counter) {
        self.retain_peer(peer, |c| c < start_c || c > end_c);
    }

    pub(crate) fn cover_where(&mut self, mut covered: impl FnMut(ID) -> bool) {
        let mut dropped_min = false;
        self.by_peer.retain(|&peer, entries| {
            let before = entries.len();
            entries.retain(|&mut (c, lp)| {
                if covered(ID::new(peer, c)) {
                    dropped_min |= lp == self.min_lamport;
                    false
                } else {
                    true
                }
            });
            self.remaining -= before - entries.len();
            !entries.is_empty()
        });
        if dropped_min {
            self.recompute_min();
        }
    }

    fn recompute_min(&mut self) {
        self.min_lamport = self
            .by_peer
            .values()
            .flat_map(|v| v.iter().map(|&(_, lp)| lp))
            .min()
            .unwrap_or(Lamport::MAX);
    }
}

struct CoverEntry<N> {
    lamport_last: Lamport,
    id_start: ID,
    end_counter: Counter,
    lamport_start: Lamport,
    node: N,
}

impl<N> CoverEntry<N> {
    fn key(&self) -> (Lamport, PeerID, Counter) {
        (self.lamport_last, self.id_start.peer, self.end_counter)
    }
}
impl<N> PartialEq for CoverEntry<N> {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl<N> Eq for CoverEntry<N> {}
impl<N> PartialOrd for CoverEntry<N> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<N> Ord for CoverEntry<N> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

/// Descending-lamport ancestor walker shared by frontier shrinking and causal
/// coverage queries (`shrink_ancestor_frontiers`, `all_tips_covered_by_ancestors`,
/// `version::try_shrink_frontiers`, and `AppDag::try_does_id_cover`).
pub(crate) struct AncestorCoverWalker<N> {
    heap: BinaryHeap<CoverEntry<N>>,
    visited: FxHashSet<ID>,
    pub(crate) targets: CoverTargets,
}

impl<N> AncestorCoverWalker<N> {
    pub(crate) fn new(targets: CoverTargets) -> Self {
        Self {
            heap: BinaryHeap::new(),
            visited: FxHashSet::default(),
            targets,
        }
    }

    pub(crate) fn push(
        &mut self,
        id_start: ID,
        end_counter: Counter,
        lamport_start: Lamport,
        node: N,
    ) {
        let lamport_last = lamport_start + (end_counter - id_start.counter) as Lamport;
        self.heap.push(CoverEntry {
            lamport_last,
            id_start,
            end_counter,
            lamport_start,
            node,
        });
    }

    pub(crate) fn walk_down_to(
        &mut self,
        stop_below_lamport: Lamport,
        mut expand: impl FnMut(
            &N,
            &mut CoverTargets,
            &mut dyn FnMut(ID, Counter, Lamport, N),
        ) -> LoroResult<()>,
    ) -> LoroResult<()> {
        while let Some(top) = self.heap.peek() {
            if self.targets.is_empty()
                || top.lamport_last < stop_below_lamport.max(self.targets.min_lamport)
            {
                break;
            }
            let entry = self.heap.pop().unwrap();
            self.targets.cover_span(
                entry.id_start.peer,
                entry.id_start.counter,
                entry.end_counter,
            );
            if self.targets.is_empty() || entry.lamport_start <= self.targets.min_lamport {
                continue;
            }
            if !self.visited.insert(entry.id_start) {
                continue;
            }
            let heap = &mut self.heap;
            expand(
                &entry.node,
                &mut self.targets,
                &mut |id_start, end_counter, lamport_start, node| {
                    let lamport_last = lamport_start + (end_counter - id_start.counter) as Lamport;
                    heap.push(CoverEntry {
                        lamport_last,
                        id_start,
                        end_counter,
                        lamport_start,
                        node,
                    });
                },
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct OrdIdSpan<'a> {
    id: ID,
    lamport: Lamport,
    len: usize,
    deps: Cow<'a, Frontiers>,
}

impl HasLength for OrdIdSpan<'_> {
    fn content_len(&self) -> usize {
        self.len
    }
}

impl HasId for OrdIdSpan<'_> {
    fn id_start(&self) -> ID {
        self.id
    }
}

impl HasLamport for OrdIdSpan<'_> {
    fn lamport(&self) -> Lamport {
        self.lamport
    }
}

impl PartialOrd for OrdIdSpan<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrdIdSpan<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.lamport_last()
            .cmp(&other.lamport_last())
            .then(self.id.peer.cmp(&other.id.peer))
            // If they have the same last id, we want the shorter one to be greater;
            // Otherwise, find_replay_base won't work correctly. Because we may
            // lazily load the dag node, so sometimes the longer one should be broken
            // into smaller pieces but it's already pushed to the queue.
            .then(other.len.cmp(&self.len))
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum NodeType {
    A,
    B,
    Shared,
}

impl<'a> OrdIdSpan<'a> {
    #[inline]
    fn from_dag_node<D, F>(id: ID, get: &'a F) -> LoroResult<Option<OrdIdSpan<'a>>>
    where
        D: DagNode + 'a,
        F: Fn(ID) -> LoroResult<Option<D>>,
    {
        let Some(span) = get(id)? else {
            return Ok(None);
        };
        let span_id = span.id_start();
        Ok(Some(OrdIdSpan {
            id: span_id,
            lamport: span.lamport(),
            deps: Cow::Owned(span.deps().clone()),
            len: (id.counter - span_id.counter) as usize + 1,
        }))
    }

    #[inline]
    fn get_min(&self) -> OrdIdSpan<'a> {
        OrdIdSpan {
            id: self.id,
            lamport: self.lamport,
            deps: Cow::Owned(Default::default()),
            len: 1,
        }
    }
}

enum SamePeerOrder {
    LeftBeforeRight,
    RightBeforeLeft,
}

fn same_peer_single_relation<N: DagNode>(
    left: ID,
    left_span: &N,
    right: ID,
    right_span: &N,
) -> Option<SamePeerOrder> {
    if left_span.id_start() == right_span.id_start() {
        return Some(if left.counter < right.counter {
            SamePeerOrder::LeftBeforeRight
        } else {
            SamePeerOrder::RightBeforeLeft
        });
    }
    if left_span.deps().len() == 1 && right_span.contains_id(left_span.deps().as_single().unwrap())
    {
        return Some(SamePeerOrder::RightBeforeLeft);
    }
    if right_span.deps().len() == 1 && left_span.contains_id(right_span.deps().as_single().unwrap())
    {
        return Some(SamePeerOrder::LeftBeforeRight);
    }
    None
}

fn split_span_before(
    node: &mut OrdIdSpan<'_>,
    other: &OrdIdSpan<'_>,
    align_contained: bool,
) -> bool {
    if align_contained && node.contains_id(other.id_last()) {
        node.len = (other.id_last().counter - node.id.counter + 1) as usize;
        return true;
    }
    if node.len > 1 {
        // The `min(..., len - 1)` cap guarantees strict progress when lamports tie.
        node.len = if other.lamport_last() >= node.lamport {
            (other.lamport_last() - node.lamport + 1).min(node.len as u32 - 1) as usize
        } else {
            1
        };
        return true;
    }
    false
}

struct MeetQueue<'a> {
    heap: BinaryHeap<(OrdIdSpan<'a>, NodeType, Vec<ID>)>,
    a_count: usize,
    b_count: usize,
}

impl<'a> MeetQueue<'a> {
    fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            a_count: 0,
            b_count: 0,
        }
    }

    #[inline]
    fn push(&mut self, span: OrdIdSpan<'a>, node_type: NodeType, branch_tips: Vec<ID>) {
        match node_type {
            NodeType::A => self.a_count += 1,
            NodeType::B => self.b_count += 1,
            NodeType::Shared => unreachable!(),
        }
        self.heap.push((span, node_type, branch_tips));
    }

    #[inline]
    fn pop(&mut self) -> Option<(OrdIdSpan<'a>, NodeType, Vec<ID>)> {
        let item = self.heap.pop()?;
        match item.1 {
            NodeType::A => self.a_count -= 1,
            NodeType::B => self.b_count -= 1,
            NodeType::Shared => unreachable!(),
        }
        Some(item)
    }

    #[inline]
    fn peek(&self) -> Option<&(OrdIdSpan<'a>, NodeType, Vec<ID>)> {
        self.heap.peek()
    }

    #[inline]
    fn other_side_empty(&self, node_type: NodeType) -> bool {
        match node_type {
            NodeType::A => self.b_count == 0,
            NodeType::B => self.a_count == 0,
            NodeType::Shared => unreachable!(),
        }
    }

    #[inline]
    fn drain(
        &mut self,
    ) -> std::collections::binary_heap::Drain<'_, (OrdIdSpan<'a>, NodeType, Vec<ID>)> {
        self.a_count = 0;
        self.b_count = 0;
        self.heap.drain()
    }
}

fn push_meet_side<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
    queue: &mut MeetQueue<'a>,
    side: &Frontiers,
    node_type: NodeType,
    get: &'a F,
) -> LoroResult<()> {
    for span in ids_to_ord_id_spans(side, get)?.unwrap() {
        let branch_tips = if side.len() > 1 {
            vec![span.id_last()]
        } else {
            Vec::new()
        };
        queue.push(span, node_type, branch_tips);
    }
    Ok(())
}

#[inline]
fn find_meet_and_mode<'a, F, D>(
    get: &'a F,
    a_id: &Frontiers,
    b_id: &Frontiers,
) -> LoroResult<(MeetAsBase, DiffMode)>
where
    D: DagNode + 'a,
    F: Fn(ID) -> LoroResult<Option<D>>,
{
    if b_id.is_empty() {
        return Ok((MeetAsBase::Valid(Default::default()), DiffMode::Checkout));
    }

    _find_meet_and_mode(get, a_id, b_id)
}

fn _walk_to_meet<'a, F, D, G>(
    get: &'a F,
    is_pruned: &impl Fn(ID) -> bool,
    a_ids: &Frontiers,
    b_ids: &Frontiers,
    notify: &mut G,
) -> LoroResult<()>
where
    D: DagNode + 'a,
    F: Fn(ID) -> LoroResult<Option<D>>,
    G: FnMut(IdSpan, NodeType),
{
    let mut queue: BinaryHeap<(OrdIdSpan, NodeType)> = BinaryHeap::new();
    for id in a_ids.iter() {
        let node = OrdIdSpan::from_dag_node(id, get)?.ok_or(LoroError::FrontiersNotFound(id))?;
        queue.push((node, NodeType::A));
    }
    for id in b_ids.iter() {
        let node = OrdIdSpan::from_dag_node(id, get)?.ok_or(LoroError::FrontiersNotFound(id))?;
        queue.push((node, NodeType::B));
    }
    let mut visited: FxHashMap<PeerID, (Counter, NodeType)> = FxHashMap::default();
    let mut a_count = a_ids.len();
    let mut b_count = b_ids.len();
    let mut min = None;
    while let Some((node, mut node_type)) = queue.pop() {
        match node_type {
            NodeType::A => a_count -= 1,
            NodeType::B => b_count -= 1,
            NodeType::Shared => {}
        }

        if node_type != NodeType::Shared {
            let node_start = node.get_min();
            if min.as_ref().is_none_or(|m| node_start < *m) {
                min = Some(node_start);
            }
        }

        // pop the same node in the queue
        while let Some((other_node, other_type)) = queue.peek() {
            if node.id_span() == other_node.id_span() {
                if node_type != *other_type && node_type != NodeType::Shared {
                    node_type = NodeType::Shared;
                }
                match other_type {
                    NodeType::A => a_count -= 1,
                    NodeType::B => b_count -= 1,
                    NodeType::Shared => {}
                }
                queue.pop();
            } else {
                break;
            }
        }

        // detect whether client is visited by other
        if let Some((ctr, visited_type)) = visited.get_mut(&node.id.peer) {
            debug_assert!(*ctr >= node.id_last().counter);
            if *visited_type == NodeType::Shared {
                node_type = NodeType::Shared;
            } else if *visited_type != node_type {
                *visited_type = NodeType::Shared;
                node_type = NodeType::Shared;
            }
        } else {
            visited.insert(node.id.peer, (node.id_last().counter, node_type));
        }

        notify(node.id_span(), node_type);

        match node_type {
            NodeType::A => a_count += node.deps.len(),
            NodeType::B => b_count += node.deps.len(),
            NodeType::Shared => {}
        }

        if a_count == 0 && b_count == 0 && (min.is_none() || &node <= min.as_ref().unwrap()) {
            break;
        }

        for dep_id in node.deps.as_ref().iter() {
            match OrdIdSpan::from_dag_node(dep_id, get)? {
                Some(dep) => queue.push((dep, node_type)),
                None if is_pruned(dep_id) => match node_type {
                    NodeType::A => a_count -= 1,
                    NodeType::B => b_count -= 1,
                    NodeType::Shared => {}
                },
                None => return Err(LoroError::FrontiersNotFound(dep_id)),
            }
        }

        if node_type != NodeType::Shared && queue.is_empty() {
            break;
        }
    }

    Ok(())
}

/// Resolves each frontier id to the span of its containing node, truncated at
/// that id. Returns `None` when an id is unavailable (trimmed history).
fn ids_to_ord_id_spans<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
    ids: &Frontiers,
    get: &'a F,
) -> LoroResult<Option<Vec<OrdIdSpan<'a>>>> {
    let mut ans = Vec::with_capacity(ids.len());
    for id in ids.iter() {
        if let Some(node) = OrdIdSpan::from_dag_node(id, get)? {
            ans.push(node);
        } else {
            return Ok(None);
        }
    }

    Ok(Some(ans))
}

/// The parent set of a span's first op: the node's explicit deps plus the
/// implicit same-peer predecessor when it is not already covered by one of them.
fn deps_to_ord_id_spans<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
    node: &OrdIdSpan<'a>,
    get: &'a F,
) -> LoroResult<Option<Vec<OrdIdSpan<'a>>>> {
    let Some(mut deps) = ids_to_ord_id_spans(node.deps.as_ref(), get)? else {
        return Ok(None);
    };
    if node.id.counter > 0 {
        let prev = node.id.inc(-1);
        if let Some(prev) = OrdIdSpan::from_dag_node(prev, get)? {
            if !deps.iter().any(|dep| dep.contains_id(prev.id_last())) {
                deps.push(prev);
            }
        }
    }

    Ok(Some(deps))
}

/// Like [`deps_to_ord_id_spans`], but also drops the implicit same-peer
/// predecessor when an explicit dep has it in its causal past. Such a
/// predecessor is a redundant path, not a second branch
/// (`docs/critical-version-spec.md` §1.4): kept on the heap, it stops the
/// single-head scan from narrowing whenever another peer wrote between two
/// changes of this peer.
fn critical_scan_parents<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
    node: &OrdIdSpan<'a>,
    get: &'a F,
    covers: &impl Fn(ID, ID) -> LoroResult<Option<bool>>,
) -> LoroResult<Option<Vec<OrdIdSpan<'a>>>> {
    let Some(mut deps) = deps_to_ord_id_spans(node, get)? else {
        return Ok(None);
    };
    // `deps_to_ord_id_spans` appends the predecessor after the explicit deps.
    if deps.len() > node.deps.len() {
        let prev = deps.last().unwrap().id_last();
        for dep in node.deps.iter() {
            if covers(dep, prev)? == Some(true) {
                deps.pop();
                break;
            }
        }
    }

    Ok(Some(deps))
}

/// The latest single-head critical version (Eg-walker §3.5/§3.6) of the
/// union graph `ancestry(left) ∪ ancestry(right)`: the newest event `v`
/// such that every other event in the union is an ancestor of `v` or
/// causally after `v`. Replaying from `{v}` is safe because no concurrency
/// crosses it, and it skips the fully-synced prefix of common history that
/// the old `∅` fallback would replay.
///
/// Method: a one-colour descent from both frontiers using the same
/// coalesce/align machinery as the main walk. The pending heap is always a
/// cut of the unexplored region, so the first moment it narrows to a
/// single span, that span's `id_last` is the latest such `v`. If a chain
/// dies at a root or at trimmed history while other chains remain, its
/// endpoint is concurrent with everything below the current level, so no
/// later singleton can be valid — bail out to the empty version, which is
/// the old behaviour.
fn latest_single_head_critical_version<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
    get: &'a F,
    covers: &impl Fn(ID, ID) -> LoroResult<Option<bool>>,
    left: &Frontiers,
    right: &Frontiers,
) -> LoroResult<Frontiers> {
    let mut queue: BinaryHeap<OrdIdSpan> = BinaryHeap::new();
    let mut in_heap: loro_common::FxHashSet<(ID, usize)> = Default::default();
    let push_span = |queue: &mut BinaryHeap<OrdIdSpan<'a>>,
                     in_heap: &mut loro_common::FxHashSet<(ID, usize)>,
                     span: OrdIdSpan<'a>| {
        if in_heap.insert((span.id, span.len)) {
            queue.push(span);
        }
    };
    let pop_span = |queue: &mut BinaryHeap<OrdIdSpan<'a>>,
                    in_heap: &mut loro_common::FxHashSet<(ID, usize)>|
     -> Option<OrdIdSpan<'a>> {
        let span = queue.pop()?;
        in_heap.remove(&(span.id, span.len));
        Some(span)
    };
    let Some(spans) = ids_to_ord_id_spans(left, get)? else {
        return Ok(Default::default());
    };
    for span in spans {
        push_span(&mut queue, &mut in_heap, span);
    }
    let Some(spans) = ids_to_ord_id_spans(right, get)? else {
        return Ok(Default::default());
    };
    for span in spans {
        push_span(&mut queue, &mut in_heap, span);
    }

    while let Some(mut node) = pop_span(&mut queue, &mut in_heap) {
        while let Some(other) = queue.peek() {
            if node == *other || node.id_last() == other.id_last() {
                pop_span(&mut queue, &mut in_heap);
            } else {
                break;
            }
        }

        if queue.is_empty() {
            return Ok(node.id_last().into());
        }

        if let Some(other) = queue.peek() {
            if split_span_before(&mut node, other, true) {
                push_span(&mut queue, &mut in_heap, node);
                continue;
            }
        }

        match critical_scan_parents(&node, get, covers)? {
            Some(deps) if !deps.is_empty() => {
                for dep in deps {
                    push_span(&mut queue, &mut in_heap, dep);
                }
            }
            _ => return Ok(Default::default()),
        }
    }

    Ok(Default::default())
}

/// Finds the replay base and diff mode for the transition `left -> right`.
///
/// Contract (see `docs/critical-version-spec.md` for definitions and proofs):
/// - S1: every id in the returned frontier is in the causal past of both sides;
/// - S2: the returned frontier is an antichain;
/// - S3: a non-`Checkout` mode additionally guarantees that the base equals
///   `left` and that EVERY newly imported event is causally after every head
///   of `left` (i.e. `left` is a critical version of the union graph in the
///   Eg-walker sense, arXiv:2409.14252 §3.5) — enforced for multi-head `left`
///   by `new_region_after_all_left_heads`;
/// - when a genuinely concurrent branch invalidates the candidate base, the
///   base retreats to the latest single-head critical version
///   (`latest_single_head_critical_version`), or to the empty version when no
///   such cut exists.
///
/// Downstream consumers rely on these guarantees to skip CRDT adjudication
/// (tree/map fast paths) and to bound their replay windows (tree checkout);
/// see the comment in `diff_calc/tree.rs::checkout_diff`.
fn _find_meet_and_mode<'a, F, D>(
    get: &'a F,
    left: &Frontiers,
    right: &Frontiers,
) -> LoroResult<(MeetAsBase, DiffMode)>
where
    D: DagNode + 'a,
    F: Fn(ID) -> LoroResult<Option<D>>,
{
    if right.is_empty() {
        return Ok((MeetAsBase::Valid(Default::default()), DiffMode::Checkout));
    }

    if left.is_empty() {
        if right.len() == 1 {
            let mut node_id = right.as_single().unwrap();
            let mut node = get(node_id)?.unwrap();
            while node.deps().len() == 1 {
                node_id = node.deps().as_single().unwrap();
                let Some(next) = get(node_id)? else {
                    return Ok((
                        MeetAsBase::Valid(Default::default()),
                        DiffMode::ImportGreaterUpdates,
                    ));
                };
                node = next;
            }

            if node.deps().is_empty() {
                return Ok((MeetAsBase::Valid(Default::default()), DiffMode::Linear));
            }
        }

        return Ok((
            MeetAsBase::Valid(Default::default()),
            DiffMode::ImportGreaterUpdates,
        ));
    }

    if left.len() == 1 && right.len() == 1 {
        let left = left.as_single().unwrap();
        let right = right.as_single().unwrap();
        if left.peer == right.peer {
            let left_span = get(left)?.unwrap();
            let right_span = get(right)?.unwrap();
            match same_peer_single_relation(left, &left_span, right, &right_span) {
                Some(SamePeerOrder::LeftBeforeRight) => {
                    return Ok((MeetAsBase::Valid(left.into()), DiffMode::Linear));
                }
                Some(SamePeerOrder::RightBeforeLeft) => {
                    return Ok((MeetAsBase::Valid(right.into()), DiffMode::Checkout));
                }
                None => {}
            }
        }
    }

    // Cross-peer (and multi-span) causal appends miss the same-peer fast path
    // above. A single unbranched chain whose entry parents are exactly `left`
    // is still Linear: every new op applies at its stored position.
    if is_strict_linear_extension(get, left, right)? {
        return Ok((MeetAsBase::Valid(left.clone()), DiffMode::Linear));
    }

    let mut is_linear = left.len() <= 1 && right.len() == 1;
    let mut is_right_greater = true;
    let mut unmatched_branches = FxHashSet::default();
    let mut has_unresolved_unmatched_branch = false;
    let mut ans: Frontiers = Default::default();

    fn shrink_ancestor_frontiers<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
        ids: &Frontiers,
        get: &'a F,
    ) -> LoroResult<Frontiers> {
        if ids.len() <= 1 {
            return Ok(ids.clone());
        }

        let mut spans = ids_to_ord_id_spans(ids, get)?.expect("meet candidates should be in dag");
        loro_common::compact_sort::sort_unstable(&mut spans);

        // Single shared ancestor walk from the largest-lamport candidates down:
        // every ancestor node is expanded at most once across all kept heads.
        let mut targets = CoverTargets::new();
        for span in &spans {
            targets.insert(span.id_last(), span.lamport_last());
        }
        let mut walker = AncestorCoverWalker::new(targets);
        let mut frontiers = Vec::with_capacity(spans.len());

        for span in spans.into_iter().rev() {
            let target_id = span.id_last();
            let target_lp = span.lamport_last();
            walker.walk_down_to(target_lp, |node, _, push| {
                if let Some(deps) = deps_to_ord_id_spans(node, get)? {
                    for dep in deps {
                        push(dep.id, dep.id_last().counter, dep.lamport, dep);
                    }
                }
                Ok(())
            })?;
            if walker.targets.take(target_id) {
                frontiers.push(target_id);
                walker.push(span.id, target_id.counter, span.lamport, span);
            }
        }

        Ok(frontiers.into_iter().collect())
    }

    /// `right` is one id, and `Events(right) \ Events(left)` is a single
    /// unbranched chain whose entry parents (explicit deps plus the implicit
    /// same-peer predecessor, shrunk to an antichain) equal `left`.
    ///
    /// A span that already contains `left` and extends past it is linear
    /// without looking at deps: `OrdIdSpan::from_dag_node` truncates at the
    /// queried id, so the span's deps belong to its start, not to `left`.
    /// Partial entry into one head of a multi-head `left` is not linear.
    /// Trimmed or missing nodes are not linear. The walk stops once it is
    /// older than every left head, so a non-extension does not scan history.
    fn is_strict_linear_extension<'b, D2, F2>(
        get: &'b F2,
        left: &Frontiers,
        right: &Frontiers,
    ) -> LoroResult<bool>
    where
        D2: DagNode + 'b,
        F2: Fn(ID) -> LoroResult<Option<D2>>,
    {
        const MAX_LINEAR_EXTENSION_SPANS: usize = 2048;
        if left.is_empty() || right.len() != 1 {
            return Ok(false);
        }

        let mut max_left_lamport: Lamport = 0;
        for id in left.iter() {
            let Some(node) = OrdIdSpan::from_dag_node(id, get)? else {
                return Ok(false);
            };
            let lamp = node.lamport + (id.counter - node.id.counter) as Lamport;
            max_left_lamport = max_left_lamport.max(lamp);
        }
        let mut cursor = right.as_single().unwrap();
        for _ in 0..MAX_LINEAR_EXTENSION_SPANS {
            let Some(node) = OrdIdSpan::from_dag_node(cursor, get)? else {
                return Ok(false);
            };
            if left.len() == 1 {
                let left_id = left.as_single().unwrap();
                if node.contains_id(left_id) && left_id.counter < node.id_last().counter {
                    return Ok(true);
                }
            }
            if node.lamport <= max_left_lamport {
                return Ok(false);
            }

            let Some(parents) = deps_to_ord_id_spans(&node, get)? else {
                return Ok(false);
            };
            let parent_ids: Frontiers = parents.iter().map(|span| span.id_last()).collect();
            if &parent_ids == left {
                return Ok(true);
            }
            let minimal = shrink_ancestor_frontiers(&parent_ids, get)?;
            if &minimal == left {
                return Ok(true);
            }
            if minimal.len() != 1 {
                return Ok(false);
            }
            let parent = minimal.as_single().unwrap();
            if parent == cursor || left.iter().any(|id| id == parent) {
                return Ok(false);
            }
            cursor = parent;
        }
        Ok(false)
    }

    fn has_trimmed_history_deps<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
        ids: &Frontiers,
        get: &'a F,
    ) -> LoroResult<bool> {
        for id in ids.iter() {
            let Some(node) = OrdIdSpan::from_dag_node(id, get)? else {
                return Ok(true);
            };
            if ids_to_ord_id_spans(node.deps.as_ref(), get)?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether every tip in `tips` is contained in the ancestors of `frontiers`
    /// (the tip itself counts). One walk answers all tips: it starts from every
    /// frontier with a shared visited set and prunes by the lowest lamport among
    /// the still-unproven tips, so the ancestor region is traversed at most once
    /// per call instead of once per (tip, frontier) pair.
    fn all_tips_covered_by_ancestors<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
        get: &'a F,
        frontiers: &Frontiers,
        tips: &FxHashSet<ID>,
    ) -> LoroResult<bool> {
        if tips.is_empty() {
            return Ok(true);
        }

        let mut targets = CoverTargets::new();
        for id in tips.iter() {
            let Some(span) = OrdIdSpan::from_dag_node(*id, get)? else {
                return Ok(false);
            };
            targets.insert(span.id_last(), span.lamport_last());
        }

        let mut walker = AncestorCoverWalker::new(targets);
        for frontier in frontiers.iter() {
            if let Some(node) = OrdIdSpan::from_dag_node(frontier, get)? {
                walker.push(node.id, node.id_last().counter, node.lamport, node);
            }
        }
        walker.walk_down_to(0, |node, _, push| {
            if let Some(deps) = deps_to_ord_id_spans(node, get)? {
                for dep in deps {
                    push(dep.id, dep.id_last().counter, dep.lamport, dep);
                }
            }
            Ok(())
        })?;
        Ok(walker.targets.is_empty())
    }

    /// Verifies the `ImportGreaterUpdates` contract for a multi-head `left`:
    /// every event in `Events(right) − Events(left)` must be causally after
    /// every member of `left` (i.e. `left` must be a critical version of the
    /// union graph). The main walk only proves version inclusion, which is
    /// weaker: a new branch can enter old history through one left head while
    /// staying concurrent with another, and the tree calculator's fast path
    /// applies such updates without adjudication (see
    /// `docs/critical-version-spec.md` §4.1).
    ///
    /// Method: descend from `right` over new changes only. A change whose
    /// causal parents (explicit deps plus the implicit same-peer predecessor)
    /// are all old is an entry point of the new region; its parents must
    /// causally cover every left head. Non-entry changes inherit coverage
    /// through their new parents. The common healthy shape — a change whose
    /// deps equal the left frontier — passes with a set comparison and no
    /// graph walk. Trimmed history fails conservatively.
    fn new_region_after_all_left_heads<'a, D: DagNode + 'a, F: Fn(ID) -> LoroResult<Option<D>>>(
        get: &'a F,
        left: &Frontiers,
        right: &Frontiers,
    ) -> LoroResult<bool> {
        let left_ids: FxHashSet<ID> = left.iter().collect();
        let mut old_memo: FxHashMap<ID, bool> = FxHashMap::default();
        let mut is_old = |id: ID| -> LoroResult<bool> {
            if left_ids.contains(&id) {
                return Ok(true);
            }
            if let Some(&cached) = old_memo.get(&id) {
                return Ok(cached);
            }
            let mut single = FxHashSet::default();
            single.insert(id);
            let res = all_tips_covered_by_ancestors(get, left, &single)?;
            old_memo.insert(id, res);
            Ok(res)
        };

        let mut visited: FxHashSet<ID> = FxHashSet::default();
        let mut stack: Vec<OrdIdSpan> = Vec::new();
        for id in right.iter() {
            if is_old(id)? {
                continue;
            }
            let Some(span) = OrdIdSpan::from_dag_node(id, get)? else {
                return Ok(false);
            };
            stack.push(span);
        }

        while let Some(span) = stack.pop() {
            if !visited.insert(span.id_start()) {
                continue;
            }

            let Some(parents) = deps_to_ord_id_spans(&span, get)? else {
                return Ok(false);
            };
            let mut entry_point = true;
            let mut old_parents = Frontiers::default();
            for parent in parents {
                let pid = parent.id_last();
                if is_old(pid)? {
                    old_parents.push(pid);
                } else {
                    entry_point = false;
                    stack.push(parent);
                }
            }

            if entry_point {
                if &old_parents == left {
                    continue;
                }

                if !all_tips_covered_by_ancestors(get, &old_parents, &left_ids)? {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    // The third tuple item carries the dependency tips at which this path first
    // split from its sibling paths. If the path dies without meeting the other
    // side, those tips tell us whether it was a real concurrent branch or merely
    // a redundant route into an ancestor we already found.
    let mut queue = MeetQueue::new();
    push_meet_side(&mut queue, left, NodeType::A, get)?;
    push_meet_side(&mut queue, right, NodeType::B, get)?;

    let mut record_unmatched = |node_id_last: ID, branch_tips: Vec<ID>| {
        if branch_tips.is_empty() {
            unmatched_branches.insert(node_id_last);
        } else {
            unmatched_branches.extend(branch_tips);
        }
    };

    while let Some((mut node, mut node_type, mut branch_tips)) = queue.pop() {
        while let Some((other_node, other_type, _)) = queue.peek() {
            if node == *other_node || node.id_last() == other_node.id_last() {
                if node_type != *other_type {
                    node_type = NodeType::Shared;
                }

                let (_, _, other_branch_tips) = queue.pop().unwrap();
                // Union, not concatenation. On criss-cross histories the same
                // tips arrive from both parents at every re-merge; concatenating
                // doubles the vec per sync round, and the per-dep clone below
                // then makes the walk O(2^rounds). Distinct tips stay few: they
                // are only minted for multi-head initial frontiers and at each
                // side's first split.
                for tip in other_branch_tips {
                    if !branch_tips.contains(&tip) {
                        branch_tips.push(tip);
                    }
                }
            } else {
                break;
            }
        }

        if node_type == NodeType::Shared {
            ans.push(node.id_last());
            continue;
        }

        // Once the opposite side has no entries left in the queue, no remaining
        // entry can ever meet the other side to form a new `Shared` node.
        // Without this check, a side with multiple queued entries (such as the
        // two parents of a criss-cross sync round) would walk all the way down
        // to counter 0 even though the other side is already exhausted.
        if queue.other_side_empty(node_type) {
            if node_type == NodeType::A {
                is_right_greater = false;
            }
            record_unmatched(node.id_last(), branch_tips);
            for (rem_node, rem_type, rem_tips) in queue.drain() {
                debug_assert_eq!(rem_type, node_type);
                record_unmatched(rem_node.id_last(), rem_tips);
            }
            break;
        }

        // if node_type is A, then the left side is greater or parallel to the right side
        if node_type == NodeType::A {
            is_right_greater = false;
        }

        if let Some(other) = queue.peek() {
            if split_span_before(&mut node, &other.0, node_type != other.1) {
                queue.push(node, node_type, branch_tips);
                continue;
            }
        }

        if let Some(deps) = deps_to_ord_id_spans(&node, get)? {
            if !deps.is_empty() {
                let starts_new_branches = branch_tips.is_empty() && deps.len() > 1;
                for dep in deps {
                    let child_branch_tips = if starts_new_branches {
                        vec![dep.id_last()]
                    } else {
                        branch_tips.clone()
                    };
                    queue.push(dep, node_type, child_branch_tips);
                }
                is_linear = false;
                continue;
            }
        } else {
            // The dependency is on trimmed shallow history. The exact ancestor is
            // not representable in the current DAG, so fall back to a conservative
            // checkout base. No tip needs recording: this flag short-circuits the
            // coverage check entirely.
            has_unresolved_unmatched_branch = true;
            continue;
        }

        {
            // Some checkout calculators still require replaying from a base that
            // includes every branch whose operation positions may affect the diff.
            // In non-linear checkout mode, an earlier version in the causal past of
            // both sides is a valid conservative base even when it is not the meet.
            record_unmatched(node.id_last(), branch_tips);
            continue;
        }
    }

    ans = shrink_ancestor_frontiers(&ans, get)?;
    // A branch can look unmatched merely because a shared node was found first
    // and was therefore not expanded. In that case another queued path may still
    // walk into one of the shared node's ancestors. That path is redundant, not a
    // concurrent branch. Only fall back when an unmatched tip is not causally
    // covered by the meet candidates we found.
    let has_uncovered_unmatched_branch = has_unresolved_unmatched_branch
        || !all_tips_covered_by_ancestors(get, &ans, &unmatched_branches)?;
    // A genuine concurrent branch invalidates the meet as a replay base. The
    // caller has to retreat to a critical version; which one is its choice, so
    // it can try a cheap multi-head cut before paying for the full-DAG
    // single-head descent.
    let mut needs_critical_retreat =
        has_uncovered_unmatched_branch && !has_trimmed_history_deps(&ans, get)?;

    if has_uncovered_unmatched_branch {
        is_right_greater = false;
    } else if &ans == left {
        // An A-only path may also have been a redundant path into `ans`. Once all
        // such paths are proved covered, equality with `left` is the exact proof
        // that `right` causally includes `left`.
        is_right_greater = true;
    }

    if is_right_greater && left.len() > 1 && !new_region_after_all_left_heads(get, left, right)? {
        // Version inclusion holds, but part of the new region entered old
        // history through a strict subset of the left heads and is therefore
        // concurrent with the others. `ImportGreaterUpdates` promises "no
        // update is concurrent to the current version", so claiming it here
        // lets fast paths (notably the tree calculator's) apply the new ops
        // without adjudicating against the concurrent existing branch, and the
        // materialized state diverges from a full replay. Demote to the
        // conservative mode and retreat the base to a safe cut so the
        // competing branches are replayed together.
        is_right_greater = false;
        needs_critical_retreat = true;
    }

    let mode = if is_right_greater {
        if ans.len() <= 1 {
            debug_assert_eq!(&ans, left);
        }

        if is_linear {
            debug_assert!(ans.len() <= 1);
            DiffMode::Linear
        } else {
            DiffMode::ImportGreaterUpdates
        }
    } else {
        DiffMode::Checkout
    };

    let meet = if needs_critical_retreat {
        MeetAsBase::NeedsCriticalRetreat
    } else {
        MeetAsBase::Valid(ans)
    };
    Ok((meet, mode))
}

#[cfg(any(test, feature = "test_utils"))]
#[allow(dead_code)]
pub(crate) mod mock_dag {
    use std::{cell::Cell, collections::BTreeMap, sync::Arc};

    use loro_common::{HasCounter, HasId, HasIdSpan};
    use rle::{HasLength, Sliceable};

    use super::*;

    #[derive(Debug, PartialEq, Eq, Clone)]
    pub struct TestNode {
        pub id: ID,
        pub len: usize,
        pub lamport: Lamport,
        pub deps: Arc<Frontiers>,
    }

    impl TestNode {
        pub fn new(id: ID, lamport: Lamport, deps: Frontiers, len: usize) -> Self {
            Self {
                id,
                lamport,
                deps: Arc::new(deps),
                len,
            }
        }
    }

    impl DagNode for TestNode {
        fn deps(&self) -> &Frontiers {
            &self.deps
        }
    }

    impl HasId for TestNode {
        fn id_start(&self) -> ID {
            self.id
        }
    }

    impl HasCounter for TestNode {
        fn ctr_start(&self) -> Counter {
            self.id.counter
        }
    }

    impl HasLamport for TestNode {
        fn lamport(&self) -> Lamport {
            self.lamport
        }
    }

    impl HasLength for TestNode {
        fn content_len(&self) -> usize {
            self.len
        }
    }

    impl Sliceable for TestNode {
        fn slice(&self, from: usize, to: usize) -> Self {
            Self {
                id: self.id.inc(from as Counter),
                len: to - from,
                lamport: self.lamport + from as Lamport,
                deps: if from == 0 {
                    self.deps.clone()
                } else {
                    Arc::new(self.id.inc(from as Counter - 1).into())
                },
            }
        }
    }

    #[derive(Debug)]
    pub struct TestDag {
        pub nodes: BTreeMap<ID, TestNode>,
        pub vv: VersionVector,
        pub frontier: Frontiers,
        pub reads: Cell<usize>,
    }

    impl TestDag {
        pub fn new(nodes: impl IntoIterator<Item = TestNode>, frontier: Frontiers) -> Self {
            let mut vv = VersionVector::default();
            let nodes = nodes
                .into_iter()
                .map(|node| {
                    vv.set_end(node.id_end());
                    (node.id_start(), node)
                })
                .collect();
            Self {
                nodes,
                vv,
                frontier,
                reads: Cell::new(0),
            }
        }

        pub fn reads(&self) -> usize {
            self.reads.get()
        }
    }

    impl Dag for TestDag {
        type Node = TestNode;

        fn get(&self, id: ID) -> Option<Self::Node> {
            self.reads.set(self.reads.get() + 1);
            self.nodes
                .range(..=id)
                .next_back()
                .filter(|(_, node)| node.contains_id(id))
                .map(|(_, node)| node.clone())
        }

        fn frontier(&self) -> &Frontiers {
            &self.frontier
        }

        fn vv(&self) -> &VersionVector {
            &self.vv
        }

        fn contains(&self, id: ID) -> bool {
            self.nodes
                .range(..=id)
                .next_back()
                .is_some_and(|(_, node)| node.contains_id(id))
        }
    }

    pub fn node(peer: PeerID, counter: Counter, lamport: Lamport, deps: Frontiers) -> TestNode {
        TestNode::new(ID::new(peer, counter), lamport, deps, 1)
    }

    pub fn span_node(
        peer: PeerID,
        counter: Counter,
        len: usize,
        lamport: Lamport,
        deps: Frontiers,
    ) -> TestNode {
        TestNode::new(ID::new(peer, counter), lamport, deps, len)
    }

    pub fn collect_ancestors(dag: &TestDag, id: ID, ans: &mut FxHashSet<ID>) {
        let mut stack = vec![id];
        let mut visited_targets = FxHashSet::default();
        while let Some(id) = stack.pop() {
            if !visited_targets.insert(id) {
                continue;
            }
            for node in dag.nodes.values() {
                if node.id_start().peer != id.peer || node.id_start().counter > id.counter {
                    continue;
                }
                let end = node.id_last().counter.min(id.counter);
                for counter in node.id_start().counter..=end {
                    ans.insert(ID::new(node.id_start().peer, counter));
                }
                for dep in node.deps().iter() {
                    stack.push(dep);
                }
            }
        }
    }

    pub fn ancestors_of_frontiers(dag: &TestDag, frontiers: &Frontiers) -> FxHashSet<ID> {
        let mut ans = FxHashSet::default();
        for id in frontiers.iter() {
            collect_ancestors(dag, id, &mut ans);
        }
        ans
    }

    pub fn is_ancestor(dag: &TestDag, ancestor: ID, descendant: ID) -> bool {
        let mut ancestors = FxHashSet::default();
        collect_ancestors(dag, descendant, &mut ancestors);
        ancestors.contains(&ancestor)
    }
}

#[cfg(test)]
mod tests {
    use loro_common::{HasId, HasIdSpan};
    use rand::{rngs::StdRng, Rng, SeedableRng};

    use super::mock_dag::{ancestors_of_frontiers, is_ancestor, span_node as node, TestDag};
    use super::*;

    fn maximal_frontiers(dag: &TestDag, ids: impl IntoIterator<Item = ID>) -> Frontiers {
        let mut ids = Vec::<ID>::from_iter(ids);
        ids.sort_by_key(|id| dag.get(*id).unwrap().get_lamport_from_counter(id.counter));
        let mut frontiers = Vec::new();
        for id in ids.into_iter().rev() {
            if frontiers
                .iter()
                .any(|frontier| is_ancestor(dag, id, *frontier))
            {
                continue;
            }

            frontiers.retain(|frontier| !is_ancestor(dag, *frontier, id));
            frontiers.push(id);
        }

        frontiers.into_iter().collect()
    }

    fn oracle_meet(dag: &TestDag, left: &Frontiers, right: &Frontiers) -> Frontiers {
        let left_ancestors = ancestors_of_frontiers(dag, left);
        let right_ancestors = ancestors_of_frontiers(dag, right);
        maximal_frontiers(
            dag,
            left_ancestors
                .into_iter()
                .filter(|id| right_ancestors.contains(id)),
        )
    }

    fn assert_replay_base_valid_against_oracle(dag: &TestDag, left: &Frontiers, right: &Frontiers) {
        let (actual, mode) = dag.find_replay_base(left, right);
        let expected = oracle_meet(dag, left, right);
        let left_ancestors = ancestors_of_frontiers(dag, left);
        let right_ancestors = ancestors_of_frontiers(dag, right);
        for id in actual.iter() {
            assert!(
                left_ancestors.contains(&id) && right_ancestors.contains(&id),
                "every replay-base id {id} must be common: left={left:?} right={right:?} actual={actual:?} expected={expected:?} mode={mode:?}\ndag={dag:?}",
            );
        }

        for a in actual.iter() {
            for b in actual.iter() {
                if a != b {
                    assert!(
                        !is_ancestor(dag, a, b),
                        "the replay base must be a minimal frontier set: left={left:?} right={right:?} actual={actual:?} expected={expected:?} mode={mode:?}\ndag={dag:?}",
                    );
                }
            }
        }

        if !matches!(mode, DiffMode::Checkout) {
            assert_eq!(
                actual, expected,
                "non-checkout mode should use the meet: left={left:?} right={right:?} mode={mode:?}\ndag={dag:?}",
            );
            assert_eq!(
                &actual, left,
                "non-checkout mode must use left as the replay base: left={left:?} right={right:?} mode={mode:?}"
            );
            for id in left.iter() {
                assert!(
                    right_ancestors.contains(&id),
                    "non-checkout mode requires right to include left id {id}; left={left:?} right={right:?} mode={mode:?}",
                );
            }
        }
    }

    fn all_ids(dag: &TestDag) -> Vec<ID> {
        dag.nodes
            .values()
            .flat_map(|node| {
                (0..node.content_len()).map(|offset| node.id_start().inc(offset as Counter))
            })
            .collect()
    }

    fn random_frontiers(dag: &TestDag, ids: &[ID], rng: &mut impl Rng) -> Frontiers {
        if ids.is_empty() || rng.gen_bool(0.1) {
            return Frontiers::default();
        }

        let len = rng.gen_range(1..=ids.len().min(4));
        maximal_frontiers(dag, (0..len).map(|_| ids[rng.gen_range(0..ids.len())]))
    }

    fn random_dag(seed: u64, node_count: usize) -> TestDag {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut next_counter = [0 as Counter; 8];
        let mut nodes = Vec::new();
        let mut existing_ids = Vec::new();
        for i in 0..node_count {
            let peer = rng.gen_range(1..next_counter.len() as PeerID);
            let counter = next_counter[peer as usize];
            let len = rng.gen_range(1..=3);
            next_counter[peer as usize] += len as Counter;
            let dep_count = if existing_ids.is_empty() {
                0
            } else {
                rng.gen_range(0..=existing_ids.len().min(3))
            };
            let deps = maximal_frontiers(
                &TestDag::new(nodes.clone(), Frontiers::default()),
                (0..dep_count).map(|_| existing_ids[rng.gen_range(0..existing_ids.len())]),
            );
            let node = node(peer, counter, len, i as Lamport * 4, deps);
            existing_ids.extend((0..len).map(|offset| node.id_start().inc(offset as Counter)));
            nodes.push(node);
        }

        let dag = TestDag::new(nodes, Frontiers::default());
        let frontier = maximal_frontiers(&dag, existing_ids);
        TestDag::new(dag.nodes.into_values(), frontier)
    }

    fn layered_merge_dag() -> TestDag {
        let root = node(1, 0, 3, 0, Frontiers::default());
        let left = node(1, 3, 2, 4, ID::new(1, 2).into());
        let right = node(2, 0, 3, 5, ID::new(1, 1).into());
        let late_right = node(2, 3, 2, 9, ID::new(2, 2).into());
        let third = node(3, 0, 2, 6, ID::new(1, 2).into());
        let merge_left_right = node(
            4,
            0,
            1,
            12,
            Frontiers::from([left.id_last(), right.id_last()]),
        );
        let merge_all = node(
            5,
            0,
            2,
            16,
            Frontiers::from([
                merge_left_right.id_last(),
                late_right.id_last(),
                third.id_last(),
            ]),
        );
        let independent = node(6, 0, 2, 20, Frontiers::default());
        let final_merge = node(
            7,
            0,
            1,
            25,
            Frontiers::from([merge_all.id_last(), independent.id_last()]),
        );

        TestDag::new(
            vec![
                root,
                left,
                right,
                late_right,
                third,
                merge_left_right,
                merge_all,
                independent,
                final_merge.clone(),
            ],
            final_merge.id_last().into(),
        )
    }

    #[test]
    fn replay_base_handles_empty_linear_same_span_and_parent_child_cases() {
        let first = node(1, 0, 2, 0, Frontiers::default());
        let second = node(1, 2, 2, 2, ID::new(1, 1).into());
        let dag = TestDag::new(vec![first, second], ID::new(1, 3).into());

        assert_eq!(
            dag.find_replay_base(&Frontiers::default(), &ID::new(1, 3).into()),
            (Frontiers::default(), DiffMode::Linear)
        );
        assert_eq!(
            dag.find_replay_base(&ID::new(1, 3).into(), &Frontiers::default()),
            (Frontiers::default(), DiffMode::Checkout)
        );
        assert_eq!(
            dag.find_replay_base(&ID::new(1, 0).into(), &ID::new(1, 1).into()),
            (ID::new(1, 0).into(), DiffMode::Linear)
        );
        assert_eq!(
            dag.find_replay_base(&ID::new(1, 1).into(), &ID::new(1, 0).into()),
            (ID::new(1, 0).into(), DiffMode::Checkout)
        );
        assert_eq!(
            dag.find_replay_base(&ID::new(1, 1).into(), &ID::new(1, 3).into()),
            (ID::new(1, 1).into(), DiffMode::Linear)
        );
    }

    #[test]
    fn replay_base_left_empty_stops_linear_scan_at_missing_shallow_dependency() {
        let visible = node(1, 1, 1, 1, ID::new(1, 0).into());
        let dag = TestDag::new(vec![visible], ID::new(1, 1).into());

        assert_eq!(
            dag.find_replay_base(&Frontiers::default(), &ID::new(1, 1).into()),
            (Frontiers::default(), DiffMode::ImportGreaterUpdates)
        );
    }

    #[test]
    fn replay_base_of_parallel_branches_is_shared_dependency() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let left = node(2, 0, 1, 1, root.id.into());
        let right = node(3, 0, 1, 2, root.id.into());
        let merge = node(4, 0, 1, 3, Frontiers::from([left.id, right.id]));
        let dag = TestDag::new(
            vec![root.clone(), left.clone(), right.clone(), merge.clone()],
            merge.id.into(),
        );

        let (ancestor, mode) = dag.find_replay_base(&left.id.into(), &right.id.into());
        assert_eq!(ancestor, root.id.into());
        assert_eq!(mode, DiffMode::Checkout);

        let (ancestor, _) = dag.find_replay_base(&root.id.into(), &merge.id.into());
        assert_eq!(ancestor, root.id.into());
    }

    #[test]
    fn replay_base_falls_back_before_independent_branch() {
        let left = node(1, 0, 1, 0, Frontiers::default());
        let independent = node(2, 0, 1, 1, Frontiers::default());
        let merge = node(3, 0, 1, 2, Frontiers::from([left.id, independent.id]));
        let dag = TestDag::new(
            vec![left.clone(), independent, merge.clone()],
            merge.id.into(),
        );

        let (ancestor, mode) = dag.find_replay_base(&left.id.into(), &merge.id.into());
        assert_eq!(ancestor, Frontiers::default());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_falls_back_before_unmatched_branch_with_multiple_left_frontiers() {
        let left_a = node(1, 0, 1, 0, Frontiers::default());
        let left_b = node(2, 0, 1, 1, Frontiers::default());
        let independent = node(3, 0, 1, 2, Frontiers::default());
        let left_frontiers = Frontiers::from([left_a.id, left_b.id]);
        let merge = node(
            4,
            0,
            1,
            3,
            Frontiers::from([left_a.id, left_b.id, independent.id]),
        );
        let dag = TestDag::new(
            vec![left_a.clone(), left_b.clone(), independent, merge.clone()],
            merge.id.into(),
        );

        let (ancestor, mode) = dag.find_replay_base(&left_frontiers, &merge.id.into());
        assert_eq!(ancestor, Frontiers::default());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_marks_cross_peer_direct_dependency_as_linear() {
        let left = node(1, 0, 1, 0, Frontiers::default());
        let right = node(2, 0, 1, 1, left.id.into());
        let dag = TestDag::new(vec![left.clone(), right.clone()], right.id.into());

        let (ancestor, mode) = dag.find_replay_base(&left.id.into(), &right.id.into());
        assert_eq!(ancestor, left.id.into());
        assert_eq!(mode, DiffMode::Linear);
    }

    #[test]
    fn replay_base_ignores_implicit_predecessor_covered_by_explicit_dependency() {
        let peer_one_previous = node(1, 0, 1, 0, Frontiers::default());
        let relay = node(2, 0, 1, 1, peer_one_previous.id.into());
        // This is peer 1's next change, so it implicitly depends on
        // `peer_one_previous`. Its explicit dependency on `relay` already covers
        // that predecessor, though, so the two paths are not concurrent.
        let peer_one_next = node(1, 1, 1, 2, relay.id.into());
        let dag = TestDag::new(
            vec![peer_one_previous, relay.clone(), peer_one_next.clone()],
            peer_one_next.id.into(),
        );

        let (ancestor, mode) = dag.find_replay_base(&relay.id.into(), &peer_one_next.id.into());
        assert_eq!(ancestor, relay.id.into());
        assert_eq!(mode, DiffMode::Linear);
    }

    #[test]
    fn replay_base_ignores_implicit_predecessor_covered_transitively() {
        let peer_one_previous = node(1, 0, 1, 0, Frontiers::default());
        let first_relay = node(2, 0, 1, 1, peer_one_previous.id.into());
        let current_frontier = node(3, 0, 1, 2, first_relay.id.into());
        let peer_one_next = node(1, 1, 1, 3, current_frontier.id.into());
        let dag = TestDag::new(
            vec![
                peer_one_previous,
                first_relay,
                current_frontier.clone(),
                peer_one_next.clone(),
            ],
            peer_one_next.id.into(),
        );

        let (ancestor, mode) =
            dag.find_replay_base(&current_frontier.id.into(), &peer_one_next.id.into());
        assert_eq!(ancestor, current_frontier.id.into());
        assert_eq!(mode, DiffMode::Linear);
    }

    #[test]
    fn replay_base_keeps_uncovered_implicit_predecessor_conservative() {
        let peer_one_previous = node(1, 0, 1, 0, Frontiers::default());
        let concurrent = node(2, 0, 1, 1, Frontiers::default());
        let peer_one_next = node(1, 1, 1, 2, concurrent.id.into());
        let dag = TestDag::new(
            vec![peer_one_previous, concurrent.clone(), peer_one_next.clone()],
            peer_one_next.id.into(),
        );

        let (ancestor, mode) =
            dag.find_replay_base(&concurrent.id.into(), &peer_one_next.id.into());
        assert_eq!(ancestor, Frontiers::default());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_falls_back_when_right_adds_concurrent_branch_from_shared_root() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let root_id = root.id;
        let left = node(2, 0, 1, 1, root.id.into());
        let concurrent = node(3, 0, 1, 2, root.id.into());
        let merge = node(4, 0, 1, 3, Frontiers::from([left.id, concurrent.id]));
        let dag = TestDag::new(
            vec![root, left.clone(), concurrent, merge.clone()],
            merge.id.into(),
        );

        let (ancestor, mode) = dag.find_replay_base(&left.id.into(), &merge.id.into());
        // The conservative base retreats to the latest single-head critical
        // version below both sides — here the shared root — instead of the
        // beginning of history.
        assert_eq!(ancestor, root_id.into());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_falls_back_when_right_frontiers_add_concurrent_branch() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let left = node(2, 0, 1, 1, root.id.into());
        let concurrent = node(3, 0, 1, 2, root.id.into());
        let right = Frontiers::from([left.id, concurrent.id]);
        let dag = TestDag::new(vec![root, left.clone(), concurrent], right.clone());

        let (ancestor, mode) = dag.find_replay_base(&left.id.into(), &right);
        // Conservative base = the shared root (latest single-head critical
        // version), not the beginning of history.
        assert_eq!(ancestor, ID::new(1, 0).into());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_falls_back_when_left_frontiers_add_concurrent_branch() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let shared = node(2, 0, 1, 1, root.id.into());
        let concurrent = node(3, 0, 1, 2, root.id.into());
        let left = Frontiers::from([shared.id, concurrent.id]);
        let dag = TestDag::new(vec![root, shared.clone(), concurrent], left.clone());

        // The concurrent left head walks below `shared` without ever meeting the
        // right side. Only the tip seeded for the multi-element left frontier can
        // prove it uncovered; the deep node it dies at is itself covered.
        let (ancestor, mode) = dag.find_replay_base(&left, &shared.id.into());
        // Conservative base = the shared root (latest single-head critical
        // version), not the beginning of history.
        assert_eq!(ancestor, ID::new(1, 0).into());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_falls_back_when_walk_reaches_trimmed_history() {
        // Peer 9's changes are not present in the DAG, as after shallow trimming.
        // Both sides die at the missing dependency inside the main walk, which
        // must force the conservative empty base regardless of tip coverage.
        let a = node(1, 0, 1, 5, ID::new(9, 5).into());
        let b = node(2, 0, 1, 6, ID::new(9, 7).into());
        let dag = TestDag::new(vec![a.clone(), b.clone()], Frontiers::from([a.id, b.id]));

        let (ancestor, mode) = dag.find_replay_base(&a.id.into(), &b.id.into());
        assert_eq!(ancestor, Frontiers::default());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn import_greater_updates_requires_new_ops_after_all_left_heads() {
        // Movable-tree staleness issue shape: B3 → B4..B6 and B3 → A0 → A1..A3.
        // from = {A0, B6}, to = {A3, B6}. Version inclusion holds
        // (vv(to) ⊇ vv(from)), yet A1..A3 are concurrent with the left head B6,
        // so ImportGreaterUpdates must not be claimed: the tree calculator's
        // fast path would apply A1..A3 without adjudicating against B4..B6.
        // The base must retreat to the latest critical version {B3}.
        let b_creates = node(2, 0, 4, 0, Frontiers::default());
        let b_moves = node(2, 4, 3, 4, ID::new(2, 3).into());
        let a0 = node(1, 0, 1, 4, ID::new(2, 3).into());
        let a_moves = node(1, 1, 3, 5, ID::new(1, 0).into());
        let dag = TestDag::new(
            vec![b_creates, b_moves, a0, a_moves],
            Frontiers::from([ID::new(1, 3), ID::new(2, 6)]),
        );

        let left = Frontiers::from([ID::new(1, 0), ID::new(2, 6)]);
        let right = Frontiers::from([ID::new(1, 3), ID::new(2, 6)]);
        let (ancestor, mode) = dag.find_replay_base(&left, &right);
        assert_eq!(ancestor, ID::new(2, 3).into());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn import_greater_updates_kept_when_new_ops_depend_on_all_left_heads() {
        // Healthy multi-head import: the new change's deps equal the whole
        // left frontier, so every new op is causally after all of it and the
        // fast path must be preserved (entry check passes by set equality).
        let root = node(1, 0, 1, 0, Frontiers::default());
        let x = node(2, 0, 1, 1, ID::new(1, 0).into());
        let y = node(3, 0, 1, 1, ID::new(1, 0).into());
        let merge = node(4, 0, 1, 2, Frontiers::from([ID::new(2, 0), ID::new(3, 0)]));
        let dag = TestDag::new(vec![root, x, y, merge], ID::new(4, 0).into());

        let left = Frontiers::from([ID::new(2, 0), ID::new(3, 0)]);
        let (ancestor, mode) = dag.find_replay_base(&left, &ID::new(4, 0).into());
        assert_eq!(ancestor, left);
        // The new change's parents are exactly every left head, so the new
        // region is one unbranched chain and applies as local ops.
        assert_eq!(mode, DiffMode::Linear);
    }

    #[test]
    fn replay_base_criss_cross_ladder_stays_linear() {
        // Two peers that each merge both previous heads every round — the shape
        // ordinary bidirectional sync produces. Branch tips re-merge at every
        // rung; without deduplication in the tip union the walk is O(2^rounds)
        // (~minutes at this depth), with it the walk is linear (~microseconds).
        const ROUNDS: usize = 26;
        let root = node(3, 0, 1, 0, Frontiers::default());
        let mut a_head = node(1, 0, 1, 1, root.id.into());
        let mut b_head = node(2, 0, 1, 1, root.id.into());
        let mut nodes = vec![root.clone(), a_head.clone(), b_head.clone()];
        for k in 1..=ROUNDS {
            let deps = Frontiers::from([a_head.id_last(), b_head.id_last()]);
            let lamport = (k as Lamport) * 2;
            let next_a = node(1, k as Counter, 1, lamport, deps.clone());
            let next_b = node(2, k as Counter, 1, lamport, deps);
            nodes.push(next_a.clone());
            nodes.push(next_b.clone());
            a_head = next_a;
            b_head = next_b;
        }
        let frontier = Frontiers::from([a_head.id_last(), b_head.id_last()]);
        let dag = TestDag::new(nodes, frontier.clone());

        let start = std::time::Instant::now();
        let (ancestor, mode) = dag.find_replay_base(&root.id.into(), &frontier);
        assert_eq!(ancestor, root.id.into());
        assert_eq!(mode, DiffMode::ImportGreaterUpdates);
        // Generous 4-orders-of-magnitude margin over the fixed cost; the broken
        // exponential path needs minutes here even in release mode.
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "criss-cross walk took {:?}; branch-tip growth is no longer linear",
            start.elapsed()
        );
    }

    #[test]
    fn replay_base_keeps_target_when_checking_out_to_ancestor_with_extra_branch() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let left = node(2, 0, 2, 1, root.id.into());
        let right = node(3, 0, 2, 3, root.id.into());
        let extra = node(
            4,
            0,
            1,
            5,
            Frontiers::from([left.id_last(), right.id_last()]),
        );
        let dag = TestDag::new(
            vec![root, left.clone(), right.clone(), extra.clone()],
            extra.id.into(),
        );
        let target = Frontiers::from([ID::new(2, 0), ID::new(3, 0)]);
        let current = Frontiers::from([extra.id, left.id_last(), right.id_last()]);

        let (ancestor, mode) = dag.find_replay_base(&current, &target);
        assert_eq!(ancestor, target);
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_does_not_keep_ancestor_of_shared_descendant() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let shared = node(2, 0, 1, 1, root.id.into());
        let left_only = node(3, 0, 1, 2, root.id.into());
        let right_only = node(4, 0, 1, 3, root.id.into());
        let dag = TestDag::new(
            vec![root, shared.clone(), left_only.clone(), right_only.clone()],
            Frontiers::from([shared.id, left_only.id, right_only.id]),
        );

        let (ancestor, mode) = dag.find_replay_base(
            &Frontiers::from([shared.id, left_only.id]),
            &Frontiers::from([shared.id, right_only.id]),
        );
        assert_eq!(ancestor, shared.id.into());
        assert_eq!(mode, DiffMode::Checkout);
    }

    #[test]
    fn replay_base_valid_against_slow_oracle_on_random_dags() {
        for seed in 0..128 {
            let mut rng = StdRng::seed_from_u64(seed);
            let dag = random_dag(seed, rng.gen_range(1..=18));
            let ids = all_ids(&dag);
            for _ in 0..64 {
                let left = random_frontiers(&dag, &ids, &mut rng);
                let right = random_frontiers(&dag, &ids, &mut rng);
                assert_replay_base_valid_against_oracle(&dag, &left, &right);
            }
        }
    }

    #[test]
    fn replay_base_valid_against_slow_oracle_on_all_pairs_in_small_random_dags() {
        for seed in 1000..1020 {
            let dag = random_dag(seed, 8);
            let ids = all_ids(&dag);
            let mut frontiers = vec![Frontiers::default()];
            frontiers.extend(ids.iter().copied().map(Frontiers::from));
            for chunk in ids.chunks(3) {
                frontiers.push(maximal_frontiers(&dag, chunk.iter().copied()));
            }

            for left in frontiers.iter() {
                for right in frontiers.iter() {
                    assert_replay_base_valid_against_oracle(&dag, left, right);
                }
            }
        }
    }

    #[test]
    fn replay_base_valid_against_slow_oracle_on_layered_merge_dag() {
        let dag = layered_merge_dag();
        let ids = all_ids(&dag);
        let mut frontiers = vec![Frontiers::default(), dag.frontier().clone()];
        frontiers.extend(ids.iter().copied().map(Frontiers::from));
        frontiers.extend([
            Frontiers::from([ID::new(1, 4), ID::new(2, 2)]),
            Frontiers::from([ID::new(1, 4), ID::new(3, 1)]),
            Frontiers::from([ID::new(4, 0), ID::new(2, 4), ID::new(3, 1)]),
            Frontiers::from([ID::new(5, 1), ID::new(6, 1)]),
        ]);

        for left in frontiers.iter() {
            for right in frontiers.iter() {
                assert_replay_base_valid_against_oracle(&dag, left, right);
            }
        }
    }

    #[test]
    fn replay_base_valid_against_slow_oracle_on_branchy_random_dags() {
        for seed in 2000..2064 {
            let mut rng = StdRng::seed_from_u64(seed);
            let dag = random_dag(seed, rng.gen_range(20..=36));
            let ids = all_ids(&dag);
            for _ in 0..96 {
                let left = random_frontiers(&dag, &ids, &mut rng);
                let right = random_frontiers(&dag, &ids, &mut rng);
                assert_replay_base_valid_against_oracle(&dag, &left, &right);
            }
        }
    }

    #[test]
    fn find_path_reports_forward_and_retreat_spans_for_linear_and_branch_paths() {
        let first = node(1, 0, 2, 0, Frontiers::default());
        let second = node(1, 2, 2, 2, ID::new(1, 1).into());
        let side = node(2, 0, 1, 1, ID::new(1, 1).into());
        let dag = TestDag::new(
            vec![first, second, side],
            Frontiers::from([ID::new(1, 3), ID::new(2, 0)]),
        );

        let forward = dag.find_path(&ID::new(1, 0).into(), &ID::new(1, 3).into());
        assert!(forward.retreat.is_empty());
        assert_eq!(forward.forward.get(&1), Some(&CounterSpan::new(1, 4)));

        let retreat = dag.find_path(&ID::new(1, 3).into(), &ID::new(1, 0).into());
        assert!(retreat.forward.is_empty());
        assert_eq!(retreat.retreat.get(&1), Some(&CounterSpan::new(1, 4)));

        let branch = dag.find_path(&ID::new(2, 0).into(), &ID::new(1, 3).into());
        assert_eq!(branch.retreat.get(&2), Some(&CounterSpan::new(0, 1)));
        assert_eq!(branch.forward.get(&1), Some(&CounterSpan::new(2, 4)));
    }

    #[test]
    fn ord_id_span_orders_by_last_lamport_peer_and_shorter_overlapping_span() {
        let short = OrdIdSpan {
            id: ID::new(1, 1),
            lamport: 1,
            len: 1,
            deps: Cow::Owned(Frontiers::default()),
        };
        let long = OrdIdSpan {
            id: ID::new(1, 0),
            lamport: 0,
            len: 2,
            deps: Cow::Owned(Frontiers::default()),
        };
        let later_peer = OrdIdSpan {
            id: ID::new(2, 0),
            lamport: 1,
            len: 1,
            deps: Cow::Owned(Frontiers::default()),
        };

        assert!(short > long);
        assert!(later_peer > short);
        assert_eq!(long.get_min().len, 1);
    }

    #[test]
    fn latest_single_head_critical_version_handles_64_diamond_dag_linearly() {
        let root = node(1, 0, 1, 0, Frontiers::default());
        let mut nodes = vec![root.clone()];
        let mut prev_join = root.id;
        let mut next_lamport = 1;
        for d in 0..64u64 {
            let left_peer = 100 + d * 2;
            let right_peer = 101 + d * 2;
            let join_peer = 1000 + d;
            let left_branch = node(left_peer, 0, 1, next_lamport, prev_join.into());
            let right_branch = node(right_peer, 0, 1, next_lamport, prev_join.into());
            let join = node(
                join_peer,
                0,
                1,
                next_lamport + 1,
                Frontiers::from([left_branch.id, right_branch.id]),
            );
            prev_join = join.id;
            next_lamport += 2;
            nodes.push(left_branch);
            nodes.push(right_branch);
            nodes.push(join);
        }
        let side = node(2, 0, 1, 1, root.id.into());
        nodes.push(side.clone());

        let dag = TestDag::new(nodes, Frontiers::from([prev_join, side.id]));
        let (base, mode) = dag.find_replay_base(&side.id.into(), &prev_join.into());
        assert_eq!(base, root.id.into());
        assert_eq!(mode, DiffMode::Checkout);
        let lookups = std::cell::Cell::new(0usize);
        let base = latest_single_head_critical_version(
            &|id| {
                lookups.set(lookups.get() + 1);
                Ok(dag.get(id))
            },
            &|dep, target| dag.try_does_id_cover(dep, target),
            &side.id.into(),
            &prev_join.into(),
        )
        .unwrap();
        assert_eq!(base, root.id.into());
        assert!(lookups.get() < 64 * 20, "lookups={}", lookups.get());
    }

    #[test]
    fn find_meet_and_mode_stops_in_o1_when_other_side_exhausted_on_criss_cross_dag() {
        const ROUNDS: usize = 500;
        for (peer_a, peer_b, len_b) in [
            (1, 2, 5usize),
            (2, 1, 5usize),
            (1, 2, 1usize),
            (2, 1, 1usize),
        ] {
            let mut nodes = Vec::with_capacity(ROUNDS * 2 + 2);
            let mut a_head = node(peer_a, 0, 1, 0, Frontiers::default());
            let mut b_head = node(peer_b, 0, len_b, 0, Frontiers::default());
            nodes.push(a_head.clone());
            nodes.push(b_head.clone());

            let mut next_ctr_a: Counter = 1;
            let mut next_ctr_b: Counter = len_b as Counter;
            let mut next_lamport: Lamport = len_b as Lamport;

            for _ in 0..ROUNDS {
                let deps = Frontiers::from([a_head.id_last(), b_head.id_last()]);
                let next_a = node(peer_a, next_ctr_a, 1, next_lamport, deps.clone());
                let next_b = node(peer_b, next_ctr_b, len_b, next_lamport, deps);
                next_ctr_a += 1;
                next_ctr_b += len_b as Counter;
                next_lamport += len_b as Lamport;
                nodes.push(next_a.clone());
                nodes.push(next_b.clone());
                a_head = next_a;
                b_head = next_b;
            }

            let merged = Frontiers::from([a_head.id_last(), b_head.id_last()]);
            let dag = TestDag::new(nodes, merged.clone());

            for left in [
                Frontiers::from(a_head.id_last()),
                Frontiers::from(b_head.id_last()),
            ] {
                let lookups = std::cell::Cell::new(0usize);
                let (meet, mode) = _find_meet_and_mode(
                    &|id| {
                        lookups.set(lookups.get() + 1);
                        Ok(dag.get(id))
                    },
                    &left,
                    &merged,
                )
                .unwrap();
                assert!(matches!(meet, MeetAsBase::NeedsCriticalRetreat));
                assert_eq!(mode, DiffMode::Checkout);
                assert!(
                    lookups.get() < 50,
                    "peers=({peer_a},{peer_b}) len_b={len_b} left={left:?} walked {} nodes on {ROUNDS}-round criss-cross DAG",
                    lookups.get()
                );
            }
        }
    }

    #[test]
    fn meet_drain_keeps_uncovered_sibling_of_redundant_predecessor() {
        for trimmed in [false, true] {
            let deps = if trimmed {
                ID::new(10, 0).into()
            } else {
                Frontiers::default()
            };
            let root = node(9, 0, 1, 1, deps);
            let x = node(4, 0, 1, 2, root.id.into());
            let w = node(2, 0, 1, 2, root.id.into());
            let z = node(3, 0, 1, 3, x.id.into());
            let r = node(4, 1, 1, 4, Frontiers::from([z.id, w.id]));
            let left = Frontiers::from(z.id);
            let right = Frontiers::from(r.id);
            let dag = TestDag::new([root, x, w, z, r], right.clone());

            // After meeting at z, r's implicit predecessor x and explicit
            // parent w tie on lamport. Peer 4 wins the tie, so the current
            // tip x is covered by z. Only the drained tip w proves that
            // replay from z would miss concurrency.
            for (from, to) in [(&left, &right), (&right, &left)] {
                let (meet, mode) = dag.find_meet_and_mode(from, to);
                assert!(matches!(meet, MeetAsBase::NeedsCriticalRetreat));
                assert_eq!(mode, DiffMode::Checkout);
            }
        }
    }
}
