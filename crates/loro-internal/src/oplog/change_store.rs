use self::block_encode::{
    decode_block, decode_block_bytes_once, decode_block_cids, decode_cids_in_header, decode_header,
    decode_lamport_and_timestamp_at, encode_block, encode_block_with_header, ChangesBlockHeader,
};
use super::{loro_dag::AppDagNodeInner, AppDagNode};
#[cfg(feature = "low-memory")]
use crate::container::idx::ContainerIdx;
use crate::sync::Mutex;
use crate::{
    arena::{ArenaExtent, CreatorOp, SharedArena, SharedArenaRollback},
    change::{Change, Timestamp},
    encoding::encode_single_change_fast_update,
    estimated_size::EstimatedSize,
    kv_store::{KvStore, SharedBlockCache},
    op::Op,
    parent::register_container_and_parent_link,
    version::{Frontiers, ImVersionVector},
    InternalString, VersionVector,
};
use block_encode::decode_block_range;
use bytes::Bytes;
use loro_common::{
    ContainerID, Counter, FxHashMap, FxHashSet, HasCounterSpan, HasId, HasIdSpan, IdLp, IdSpan,
    Lamport, LoroError, LoroResult, OrderedMap, PeerID, ID,
};
use loro_kv_store::{mem_store::MemKvConfig, MemKvStore};
use once_cell::sync::OnceCell;
use rle::{HasLength, Mergable, RlePush, RleVec, Sliceable};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::{
    cmp::Ordering,
    ops::{Bound, Deref},
    sync::Arc,
};
use tracing::{info_span, warn};
mod block_encode;
pub(crate) use block_encode::{encode_block as encode_change_block, encode_single_op_update};
mod block_meta_encode;

#[cfg(not(test))]
const MAX_BLOCK_SIZE: usize = 1024 * 4;
#[cfg(test)]
const MAX_BLOCK_SIZE: usize = 128;
const MAX_ROOT_HISTORY_NAME_BYTES: usize = 256 * 1024;

/// # Invariance
///
/// - We don't allow holes in a block or between two blocks with the same peer id.
///   The [Change] should be continuous for each peer.
/// - However, the first block of a peer can have counter > 0 so that we can trim the history.
///
/// # Locking
///
/// Take the locks in this order, and release them before calling out: `root_history_names`,
/// `external_kv`, `inner`, `external_vv`. Parsing a block takes the arena's lock under them.
/// `parse_failures` is a leaf: it is taken under any of them and takes nothing itself.
/// Most callers hold the document's op log lock, which serializes them, but the arena's
/// creator resolver ([`ChangeStore::creator_resolver`]) does not, so a method that takes two
/// of these locks in another order can deadlock against it. See
/// `context/arena-parent-links.md`.
///
/// # Encoding Schema
///
/// It's based on the underlying KV store.
///
/// The entries of the KV store is made up of the following fields
///
/// |Key                          |Value             |
/// |:--                          |:----             |
/// |b"vv"                        |VersionVector     |
/// |b"fr"                        |Frontiers         |
/// |b"sv"                        |Shallow VV        |
/// |b"sf"                        |Shallow Frontiers |
/// |12 bytes PeerID + Counter    |Encoded Block     |
///
/// The snapshot encoder may add a `cs` key for counter precision to a
/// private copy. See `encoding::counter_snapshot`.
#[derive(Debug, Clone)]
pub struct ChangeStore {
    inner: Arc<Mutex<ChangeStoreInner>>,
    arena: SharedArena,
    /// A change may be in external_kv or in the mem_parsed_kv.
    /// mem_parsed_kv is more up-to-date.
    ///
    /// We cannot directly write into the external_kv except from the initial load
    external_kv: Arc<Mutex<Box<dyn KvStore>>>,
    /// The version vector of the external kv store.
    external_vv: Arc<Mutex<VersionVector>>,
    merge_interval: Arc<AtomicI64>,
    root_history_names: Arc<Mutex<RootHistoryNamesState>>,
    parse_failures: Arc<ParseFailures>,
    #[cfg(test)]
    root_history_scan_count: Arc<AtomicUsize>,
}

/// The blocks of a store that could not be decoded or parsed.
///
/// Snapshot import validates the KV checksums, so such a block is forged or truncated
/// external input. Every reader of the store answers "no such change" for it, because most
/// of them cannot return an error. They all record it here, so the document's fallible entry
/// points can refuse to work from a partial history. See `context/arena-parent-links.md`.
#[derive(Debug, Default)]
struct ParseFailures {
    /// The first block that failed, with its error.
    first: Mutex<Option<(ID, Box<str>)>>,
}

impl ParseFailures {
    fn record(&self, block_id: ID, err: &LoroError) {
        let mut first = self.first.lock();
        if first.is_none() {
            *first = Some((block_id, err.to_string().into_boxed_str()));
        }
    }

    fn record_and_error(&self, block_id: ID, err: &LoroError) -> LoroError {
        let mut first = self.first.lock();
        let (id, msg) = first.get_or_insert_with(|| (block_id, err.to_string().into_boxed_str()));
        LoroError::DecodeError(format!("cannot parse change block {id}: {msg}").into_boxed_str())
    }
}

/// A conservative, size-capped set of every top-level root name that appears in the store's
/// history. It only answers "may history have touched this root?", so retaining stale names
/// (e.g. from a rolled-back import) is harmless — it just forces the general diff path.
#[derive(Debug, Default)]
enum RootHistoryNamesState {
    #[default]
    Uninitialized,
    Valid {
        names: FxHashSet<InternalString>,
        name_bytes: usize,
    },
    Invalid,
}

/// Return false when retaining the name would exceed the fixed memory bound.
fn record_root_name(
    names: &mut FxHashSet<InternalString>,
    name_bytes: &mut usize,
    cid: &ContainerID,
) -> bool {
    let ContainerID::Root { name, .. } = cid else {
        return true;
    };
    if cid.is_mergeable() || names.contains(name) {
        return true;
    }

    let Some(new_bytes) = name_bytes.checked_add(name.len()) else {
        return false;
    };
    if new_bytes > MAX_ROOT_HISTORY_NAME_BYTES {
        return false;
    }

    names.insert(name.clone());
    *name_bytes = new_bytes;
    true
}

#[derive(Debug, Clone)]
struct ChangeStoreInner {
    /// The start version vector of the first block for each peer.
    /// It allows us to trim the history
    start_vv: ImVersionVector,
    /// The last version of the shallow history.
    start_frontiers: Frontiers,
    /// It's more like a parsed cache for binary_kv.
    mem_parsed_kv: OrderedMap<ID, Arc<ChangesBlock>>,
    /// Set by [`ChangeStore::retire`]: the op log replaced this store, so loading from it
    /// must not register anything in the arena any more.
    retired: bool,
    /// Conservative until a full history walk: headers do not validate block bodies.
    may_have_unparsed_bodies: bool,
    /// Allocated only once metadata has been written or imported.
    flushed_meta: Option<Box<FlushedMeta>>,
    #[cfg(feature = "low-memory")]
    scans: Option<Box<SpanContainers>>,
}

/// A concurrent import only needs the ids touched by the old span. Avoid
/// keeping its decoded changes alive after the scan. Cache only complete
/// scans of persisted spans while the covered block keys remain unchanged.
/// Keep just the latest projection per peer. A forward extension can reuse
/// an already scanned prefix after an append-only flush.
#[cfg(feature = "low-memory")]
#[derive(Debug, Clone)]
struct SpanContainers {
    revision: crate::kv_store::ReadRevision,
    spans: FxHashMap<PeerID, (IdSpan, Box<[ContainerIdx]>)>,
    entries: usize,
}

#[cfg(feature = "low-memory")]
impl SpanContainers {
    fn refresh(&mut self, revision: &crate::kv_store::ReadRevision) -> bool {
        let Some(changes) = revision.changes_since(&self.revision) else {
            return false;
        };
        if changes.is_empty() {
            return true;
        }
        for key in changes {
            if key.len() != 12 {
                continue;
            } // metadata, not a history block
            let id = ID::from_bytes(key);
            // The first intersecting block can start BEFORE the span.
            if self
                .spans
                .get(&id.peer)
                .is_some_and(|(span, _)| id.counter < span.counter.end)
            {
                self.remove(id.peer);
            }
        }
        self.revision = revision.clone();
        !self.spans.is_empty()
    }

    fn remove(&mut self, peer: PeerID) {
        if let Some((_, ids)) = self.spans.remove(&peer) {
            self.entries -= ids.len();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FlushedMeta {
    vv: Option<VersionVector>,
    frontiers: Option<Frontiers>,
}

#[derive(Debug)]
pub(crate) struct ChangeStoreRollback {
    old_vv: Arc<VersionVector>,
    /// Pre-scope blocks that an import appended to, keyed by block id. `None` means the
    /// block was flushed, so its KV copy is the pre-scope version.
    blocks_before_mutation: FxHashMap<ID, Option<BlockShape>>,
}

/// What an unflushed block looked like before an import appended to it.
///
/// Imports only append to a block (`ChangesBlock::push_change`): they push changes,
/// or push ops onto its last change, where an op may merge into the last op. So the
/// shape only needs the change count, the last change's op count and its last op.
/// Keeping an `Arc` of the whole block instead made the next append copy the block's
/// changes, and cloning the last change costs as much once remote changes keep
/// merging into it.
#[derive(Debug)]
struct BlockShape {
    counter_end: Counter,
    lamport_end: Lamport,
    estimated_size: usize,
    n_changes: usize,
    /// `(merged op count, last op)` of the last change.
    last_change_ops: Option<(usize, Option<Op>)>,
}

impl ChangeStoreRollback {
    pub(crate) fn new(old_vv: Arc<VersionVector>) -> Self {
        Self {
            old_vv,
            blocks_before_mutation: FxHashMap::default(),
        }
    }

    /// The version when the import scope began.
    pub(crate) fn old_vv(&self) -> &VersionVector {
        &self.old_vv
    }

    fn record_block_before_mutation(&mut self, id: ID, block: &ChangesBlock) {
        let old_end = self.old_vv.get(&id.peer).copied().unwrap_or(0);
        if id.counter >= old_end {
            return;
        }

        self.blocks_before_mutation.entry(id).or_insert_with(|| {
            if block.flushed {
                return None;
            }
            let changes = block
                .content
                .try_changes()
                .expect("an unflushed block always holds parsed changes");
            Some(BlockShape {
                counter_end: block.counter_range.1,
                lamport_end: block.lamport_range.1,
                estimated_size: block.estimated_size,
                n_changes: changes.len(),
                last_change_ops: changes.last().map(|c| (c.ops.len(), c.ops.last().cloned())),
            })
        });
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChangesBlock {
    peer: PeerID,
    counter_range: (Counter, Counter),
    lamport_range: (Lamport, Lamport),
    /// Estimated size of the block in bytes
    estimated_size: usize,
    flushed: bool,
    content: ChangesBlockContent,
    /// Where the arena reached when `content` was parsed from its bytes (`Both`). See
    /// [`ChangeStore::rollback_arena`].
    parsed_extent: ArenaExtent,
    /// Memory of the parsed changes in `content`. Every mutation of `content` goes
    /// through [`ChangesBlock::content_mut`], which clears it.
    parsed_bytes: ParsedBytesCache,
}

/// Temporary decoded history shared across the active peers of a single
/// replay. The byte budget limits the number of cached entries.
#[cfg(feature = "low-memory")]
#[derive(Default)]
struct ReplayCache {
    entries: smallvec::SmallVec<[ReplayEntry; 2]>,
    // Stay inline on small replays. After spilling, maintain the index
    // even if the number of peers later falls below the inline capacity.
    index: FxHashMap<PeerID, usize>,
    hand: usize,
    used: usize,
    under_pressure: bool,
    tick: usize,
}

#[cfg(feature = "low-memory")]
struct ReplayEntry {
    block: Arc<ChangesBlock>,
    bytes: usize,
    referenced: bool,
    last_read: usize,
}

#[cfg(feature = "low-memory")]
impl ReplayCache {
    fn find(&self, peer: PeerID) -> Option<usize> {
        if self.index.is_empty() {
            self.entries.iter().position(|e| e.block.peer == peer)
        } else {
            self.index.get(&peer).copied()
        }
    }

    fn remove(&mut self, i: usize) {
        let old = self.entries.swap_remove(i);
        self.used -= old.bytes;
        if !self.index.is_empty() {
            self.index.remove(&old.block.peer);
            if let Some(moved) = self.entries.get(i) {
                self.index.insert(moved.block.peer, i);
            }
        }
    }

    fn insert(&mut self, block: &Arc<ChangesBlock>, bytes: usize, budget: usize) {
        // Give a reused block a second chance without moving a queue on
        // every hit. Advance even on eviction: swap_remove brings a newer
        // entry to this slot, which must not become the next victim.
        while self.used > budget - bytes {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            let entry = &mut self.entries[self.hand];
            if entry.referenced {
                entry.referenced = false;
            } else {
                self.remove(self.hand);
            }
            self.hand += 1;
        }
        let i = self.entries.len();
        if self.index.is_empty() && i == self.entries.inline_size() {
            self.index.extend(
                self.entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.block.peer, i)),
            );
        }
        if !self.index.is_empty() {
            self.index.insert(block.peer, i);
        }
        self.entries.push(ReplayEntry {
            block: block.clone(),
            bytes,
            referenced: false,
            last_read: self.tick,
        });
        self.used += bytes;
    }
}

/// The `change_cache_bytes` contribution of a block's parsed changes: change and
/// op structs plus each op's [`Op::payload_heap_bytes`]. Computed when statistics
/// first need it after the block's content last changed, so repeated statistics
/// do not walk every op of every cached block. A block receiving appends (the
/// tail of a peer's history) is recomputed once per append that is followed by
/// a statistics read.
#[derive(Debug)]
struct ParsedBytesCache(std::sync::atomic::AtomicUsize);

impl ParsedBytesCache {
    const UNCOMPUTED: usize = usize::MAX;

    fn change_bytes(change: &Change) -> usize {
        change.ops.iter().map(Op::payload_heap_bytes).fold(
            std::mem::size_of::<Change>()
                .saturating_add(change.ops.len().saturating_mul(std::mem::size_of::<Op>())),
            usize::saturating_add,
        )
    }

    fn get_or_compute(&self, changes: &[Change]) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let cached = self.0.load(Relaxed);
        if cached != Self::UNCOMPUTED {
            return cached;
        }
        #[cfg(test)]
        PARSED_BYTES_RECOMPUTES.with(|n| n.set(n.get() + 1));
        let bytes = changes
            .iter()
            .map(Self::change_bytes)
            .fold(0usize, usize::saturating_add)
            .min(Self::UNCOMPUTED - 1);
        self.0.store(bytes, Relaxed);
        bytes
    }

    fn invalidate(&mut self) {
        *self.0.get_mut() = Self::UNCOMPUTED;
    }
}

impl Default for ParsedBytesCache {
    fn default() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(Self::UNCOMPUTED))
    }
}

impl Clone for ParsedBytesCache {
    fn clone(&self) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(
            self.0.load(std::sync::atomic::Ordering::Relaxed),
        ))
    }
}

#[cfg(test)]
thread_local! {
    #[cfg(feature = "low-memory")]
    static BLOCK_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARSED_BYTES_RECOMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone)]
pub(crate) enum ChangesBlockContent {
    Changes(Arc<Vec<Change>>),
    Bytes(ChangesBlockBytes),
    Both(Arc<Vec<Change>>, ChangesBlockBytes),
}

/// It's cheap to clone this struct because it's cheap to clone the bytes
#[derive(Clone)]
pub(crate) struct ChangesBlockBytes {
    bytes: Bytes,
    header: OnceCell<Arc<ChangesBlockHeader>>,
    body_verified: Arc<AtomicBool>,
}

pub const START_VV_KEY: &[u8] = b"sv";
pub const START_FRONTIERS_KEY: &[u8] = b"sf";
pub const VV_KEY: &[u8] = b"vv";
pub const FRONTIERS_KEY: &[u8] = b"fr";

/// DAG nodes read from a change block without writing the store.
///
/// Debug checks use this so a truncated snapshot does not panic, cache a block, or record a
/// parse failure ahead of the fallible read that reports the error.
#[cfg(debug_assertions)]
pub(crate) enum DebugHeaderNodes {
    Found(Vec<AppDagNode>),
    /// No loaded or stored block holds this id.
    Missing,
    /// The bytes are truncated or corrupt, or a lock could not be taken.
    Unreadable,
}

fn dag_nodes_from_changes(changes: &[Change]) -> Vec<AppDagNode> {
    let mut dag_nodes = Vec::new();
    for change in changes {
        dag_nodes.push_rle_element(
            AppDagNodeInner {
                peer: change.id.peer,
                cnt: change.id.counter,
                lamport: change.lamport,
                deps: change.deps.clone(),
                vv: OnceCell::new(),
                has_succ: false,
                len: change.atom_len(),
            }
            .into(),
        );
    }
    dag_nodes
}

fn dag_nodes_from_header(header: &ChangesBlockHeader) -> Option<Vec<AppDagNode>> {
    let mut dag_nodes = Vec::new();
    for i in 0..header.n_changes {
        let (&start, &end) = (header.counters.get(i)?, header.counters.get(i + 1)?);
        let len = end.checked_sub(start).filter(|&len| len >= 0)?;
        let (&lamport, deps) = (header.lamports.get(i)?, header.deps_groups.get(i)?);
        dag_nodes.push_rle_element(
            AppDagNodeInner {
                peer: header.peer,
                cnt: start,
                lamport,
                deps: deps.clone(),
                vv: OnceCell::new(),
                has_succ: false,
                len: len as usize,
            }
            .into(),
        );
    }
    Some(dag_nodes)
}

#[cfg(debug_assertions)]
fn debug_dag_nodes_of_block(block: &ChangesBlock) -> DebugHeaderNodes {
    match &block.content {
        ChangesBlockContent::Changes(changes) | ChangesBlockContent::Both(changes, _) => {
            DebugHeaderNodes::Found(dag_nodes_from_changes(changes))
        }
        ChangesBlockContent::Bytes(bytes) => decode_header(&bytes.bytes)
            .ok()
            .and_then(|header| dag_nodes_from_header(&header))
            .map_or(DebugHeaderNodes::Unreadable, DebugHeaderNodes::Found),
    }
}

impl ChangeStore {
    pub fn new_mem(a: &SharedArena, merge_interval: Arc<AtomicI64>) -> Self {
        Self::new_mem_with_cache(a, merge_interval, SharedBlockCache::default_per_doc())
    }

    pub fn new_mem_with_cache(
        a: &SharedArena,
        merge_interval: Arc<AtomicI64>,
        block_cache: SharedBlockCache,
    ) -> Self {
        Self::new_with_kv(
            a,
            merge_interval,
            Box::new(MemKvStore::new(
                MemKvConfig::default().block_cache(block_cache),
            )),
        )
    }

    pub(crate) fn new_with_kv(
        a: &SharedArena,
        merge_interval: Arc<AtomicI64>,
        external_kv: Box<dyn KvStore>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ChangeStoreInner {
                start_vv: ImVersionVector::new(),
                start_frontiers: Frontiers::default(),
                mem_parsed_kv: OrderedMap::new(),
                retired: false,
                may_have_unparsed_bodies: false,
                flushed_meta: None,
                #[cfg(feature = "low-memory")]
                scans: None,
            })),
            arena: a.clone(),
            external_vv: Arc::new(Mutex::new(VersionVector::new())),
            external_kv: Arc::new(Mutex::new(external_kv)),
            merge_interval,
            root_history_names: Arc::new(Mutex::new(RootHistoryNamesState::Uninitialized)),
            parse_failures: Default::default(),
            #[cfg(test)]
            root_history_scan_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    fn new_for_test() -> Self {
        Self::new_mem(&SharedArena::new(), Arc::new(AtomicI64::new(0)))
    }

    #[cfg(all(feature = "low-memory", any(feature = "wasm", test)))]
    pub(crate) fn encode_segments(
        &self,
        vv: &VersionVector,
        frontiers: &Frontiers,
        compact: bool,
    ) -> Vec<crate::kv_store::SnapshotSlice> {
        self.flush_and_compact(vv, frontiers);
        let parts = self.external_kv.lock().export_segments();
        // A paged save can move new blocks to the host. Release redundant
        // resident history but retain the last block of each peer for edits.
        if compact
            && parts
                .iter()
                .map(crate::kv_store::SnapshotSlice::len)
                .sum::<usize>()
                >= 1024 * 1024
        {
            compact_parsed_blocks_in(&mut self.inner.lock());
        }
        parts
    }

    /// Snapshot-only metadata must never leak into the live change store.
    #[cfg(feature = "counter")]
    pub(crate) fn snapshot_copy(
        &self,
        vv: &VersionVector,
        frontiers: &Frontiers,
    ) -> Box<dyn KvStore> {
        self.flush_and_compact(vv, frontiers);
        self.external_kv.lock().clone_boxed()
    }

    pub(super) fn encode_all(&self, vv: &VersionVector, frontiers: &Frontiers) -> Bytes {
        self.flush_and_compact(vv, frontiers);
        let mut kv = self.external_kv.lock();
        kv.export_all()
    }

    #[tracing::instrument(skip(self), level = "debug")]
    pub(super) fn export_from(
        &self,
        start_vv: &VersionVector,
        start_frontiers: &Frontiers,
        latest_vv: &VersionVector,
        latest_frontiers: &Frontiers,
    ) -> Bytes {
        let new_store = ChangeStore::new_mem(&self.arena, self.merge_interval.clone());
        for span in latest_vv.sub_iter(start_vv) {
            if self.copy_span_to_store(span, &new_store).is_err() {
                return Bytes::new();
            }
        }

        loro_common::debug!(
            "start_vv={:?} start_frontiers={:?}",
            &start_vv,
            start_frontiers
        );
        new_store.encode_from(start_vv, start_frontiers, latest_vv, latest_frontiers)
    }

    pub(super) fn export_blocks_in_range<W: std::io::Write>(&self, spans: &[IdSpan], w: &mut W) {
        if self.corrupt_block_error().is_err() {
            return;
        }
        // A change store needs each peer's counters to be contiguous, so merge the
        // ranges of each peer and put the k-th range of every peer into the k-th
        // store. The blocks of all stores are written one after another, which the
        // update decoder reads the same way (loro-dev/loro#1155).
        let mut ranges: FxHashMap<PeerID, Vec<(Counter, Counter)>> = FxHashMap::default();
        for span in spans {
            let mut span = *span;
            span.normalize_();
            let start = span.counter.start.max(0);
            let end = span.counter.end.max(0);
            if start < end {
                ranges.entry(span.peer).or_default().push((start, end));
            }
        }

        let mut layers: Vec<Vec<IdSpan>> = Vec::new();
        for (peer, mut peer_ranges) in ranges {
            loro_common::compact_sort::sort_unstable(&mut peer_ranges);
            let mut merged: Vec<(Counter, Counter)> = Vec::with_capacity(peer_ranges.len());
            for (start, end) in peer_ranges {
                match merged.last_mut() {
                    Some(last) if start <= last.1 => last.1 = last.1.max(end),
                    _ => merged.push((start, end)),
                }
            }
            for (i, (start, end)) in merged.into_iter().enumerate() {
                if layers.len() <= i {
                    layers.push(Vec::new());
                }
                layers[i].push(IdSpan::new(peer, start, end));
            }
        }

        for layer in layers {
            for span in layer {
                if self.stream_span_blocks(span, w).is_err() {
                    return;
                }
            }
        }
    }

    fn encode_from(
        &self,
        start_vv: &VersionVector,
        start_frontiers: &Frontiers,
        latest_vv: &VersionVector,
        latest_frontiers: &Frontiers,
    ) -> Bytes {
        {
            let mut store = self.external_kv.lock();
            store.set(START_VV_KEY, start_vv.encode().into());
            store.set(START_FRONTIERS_KEY, start_frontiers.encode().into());
            let mut inner = self.inner.lock();
            inner.start_frontiers = start_frontiers.clone();
            inner.start_vv = ImVersionVector::from_vv(start_vv);
        }
        self.flush_and_compact(latest_vv, latest_frontiers);
        self.external_kv.lock().export_all()
    }
}

fn find_block_in_kv(kv: &dyn KvStore, id: ID) -> Option<(ID, Bytes)> {
    if id.counter < 0 {
        return None;
    }
    let key = id.to_bytes();
    if id.counter == 0 {
        // The only nonnegative counter of this peer at or before zero
        // is the exact key. Large concurrent snapshots often have one
        // such block per peer.
        return kv.get(&key).map(|bytes| (id, bytes));
    }
    let (b_id, bytes) = kv
        .scan(Bound::Unbounded, Bound::Included(&key))
        .rfind(|(k, _)| k.len() == 12)?;
    let block_id = ID::from_bytes(&b_id);
    (block_id.peer == id.peer).then_some((block_id, bytes))
}

/// Double-checked lookup of the block containing `id`, respecting the strict lock
/// order (`external_kv` before `inner`).
fn with_block_or_kv<R>(
    inner_lock: &Mutex<ChangeStoreInner>,
    external_kv_lock: &Mutex<Box<dyn KvStore>>,
    id: ID,
    mut on_cached: impl FnMut(&mut ChangeStoreInner, ID) -> R,
    on_kv: impl FnOnce(&mut ChangeStoreInner, ID, Bytes) -> R,
    on_miss: impl FnOnce() -> R,
) -> R {
    {
        let mut inner = inner_lock.lock();
        if inner.retired {
            return on_miss();
        }
        if let Some((block_id, _)) = inner.cached_block_containing(id) {
            return on_cached(&mut inner, block_id);
        }
    }

    // Lock order: `external_kv` before `inner`. Another thread may have loaded
    // the block (or retired the store) in between, so check again.
    let kv = external_kv_lock.lock();
    let mut inner = inner_lock.lock();
    if inner.retired {
        return on_miss();
    }
    if let Some((block_id, _)) = inner.cached_block_containing(id) {
        return on_cached(&mut inner, block_id);
    }
    match find_block_in_kv(&**kv, id) {
        Some((block_id, bytes)) => on_kv(&mut inner, block_id, bytes),
        None => on_miss(),
    }
}

fn block_change_index_range(
    counter_range: (Counter, Counter),
    len: usize,
    id_span: IdSpan,
    find_idx: impl Fn(Counter) -> Result<usize, usize>,
) -> Option<(usize, usize)> {
    if id_span.counter.start <= counter_range.0 && id_span.counter.end >= counter_range.1 {
        return Some((0, len));
    }
    let start = find_idx(id_span.counter.start).unwrap_or_else(|x| x);
    let end = match find_idx(id_span.counter.end - 1) {
        Ok(end) => end + 1,
        Err(0) => return None,
        Err(end) => end,
    };
    Some((start, end))
}

impl ChangeStoreInner {
    fn cached_block_containing(&self, id: ID) -> Option<(ID, &Arc<ChangesBlock>)> {
        // As in find_block_in_kv, no earlier block of this peer can cover
        // counter zero. A many-peer merge often reads each peer's first op.
        let (&block_id, block) = if id.counter == 0 {
            self.mem_parsed_kv.get_key_value(&id)?
        } else {
            self.mem_parsed_kv.range(..=id).next_back()?
        };
        (block.peer == id.peer
            && block.counter_range.0 <= id.counter
            && id.counter < block.counter_range.1)
            .then_some((block_id, block))
    }

    fn span_block_range(&self, span: IdSpan) -> std::ops::Range<ID> {
        if span.counter.start == 0 {
            return span.id_start()..span.id_end();
        }
        let start_counter = self
            .mem_parsed_kv
            .range(..=span.id_start())
            .next_back()
            .filter(|(id, _)| id.peer == span.peer)
            .map_or(span.counter.start, |(id, _)| id.counter);
        ID::new(span.peer, start_counter)..ID::new(span.peer, span.counter.end)
    }

    /// Reverse-scan cached blocks for `idlp.peer`, returning the greatest block
    /// whose start lamport is `<= idlp.lamport` (`(id, counter_end, lamport_end)`)
    /// along with the smallest start counter seen above `idlp.lamport`, if any.
    fn scan_mem_for_lamport(
        &self,
        idlp: IdLp,
    ) -> (Option<(ID, Counter, Lamport)>, Option<Counter>) {
        let mut upper_bound = None;
        for (&id, block) in self
            .mem_parsed_kv
            .range(ID::new(idlp.peer, 0)..=ID::new(idlp.peer, Counter::MAX))
            .rev()
        {
            if block.lamport_range.0 <= idlp.lamport {
                return (
                    Some((id, block.counter_range.1, block.lamport_range.1)),
                    upper_bound,
                );
            }
            upper_bound = Some(id.counter);
        }
        (None, upper_bound)
    }
}

impl ChangeStore {
    /// Read a cold block for comparison without caching parsed ops in the arena.
    /// Cached parsed history keeps using the ordinary, already cheap path.
    pub(crate) fn unparsed_block_bytes(&self, id: ID) -> Option<Bytes> {
        with_block_or_kv(
            &self.inner,
            &self.external_kv,
            id,
            |inner, block_id| match &inner.mem_parsed_kv[&block_id].content {
                ChangesBlockContent::Bytes(b) => Some(b.bytes.clone()),
                _ => None,
            },
            |_, _, bytes| (decode_block_range(&bytes).ok()?.0 .1 > id.counter).then_some(bytes),
            || None,
        )
    }

    pub(crate) fn encoded_block_counter_range(bytes: &[u8]) -> LoroResult<(Counter, Counter)> {
        Ok(decode_block_range(bytes)?.0)
    }

    pub(crate) fn check_text_insert_block(
        &self,
        bytes: &[u8],
        mut on_insert: impl FnMut(Counter, &ContainerID, u32, &str, u32, &Frontiers) -> LoroResult<()>,
    ) -> LoroResult<bool> {
        // This reader has stricter eligibility checks than decode_block. Only
        // the normal parser may declare local history unparsable. Delay a content
        // mismatch until the entire block is eligible, otherwise fall back too.
        let mut comparison = Ok(());
        let result =
            block_encode::visit_text_insert_block(bytes, |counter, cid, pos, text, len, deps| {
                if comparison.is_ok() {
                    comparison = on_insert(counter, cid, pos, text, len, deps);
                }
                Ok(())
            });
        match result {
            Ok(true) => comparison.map(|()| true),
            Ok(false) | Err(_) => Ok(false),
        }
    }

    /// Byte-identical, fully known blocks need neither decoding nor comparison.
    /// An unflushed cached block shadows its older KV copy; never compare against
    /// that stale copy. Different encodings fall back to semantic comparison.
    pub(crate) fn contains_encoded_block(&self, id: ID, bytes: &[u8]) -> bool {
        let external = self.external_kv.lock();
        let inner = self.inner.lock();
        if let Some(block) = inner.mem_parsed_kv.get(&id) {
            return match &block.content {
                ChangesBlockContent::Bytes(b) | ChangesBlockContent::Both(_, b) => {
                    b.bytes.as_ref() == bytes
                }
                ChangesBlockContent::Changes(_) => false,
            };
        }
        external
            .get(&id.to_bytes())
            .is_some_and(|b| b.as_ref() == bytes)
    }

    /// Decode only unmatched snapshot blocks in a temporary arena. Known content
    /// never gets copied into the document's arena; move only the checked suffix.
    pub(crate) fn decode_snapshot_for_updates(
        bytes: Bytes,
        oplog: &crate::OpLog,
        values: super::ImportedValues,
        is_shallow_snapshot: bool,
    ) -> Result<Vec<Change>, LoroError> {
        let arena = SharedArena::new();
        let store = ChangeStore::new_mem(&arena, Arc::new(AtomicI64::new(0)));
        // This path merges only retained ops. The snapshot's root state can
        // initialize an empty doc, but cannot supply missing history here.
        // Check the omitted prefix before any retained ops can become pending.
        if let Some((start_vv, _)) = store.import_all(bytes)?.start_version {
            if !oplog.vv().includes_vv(&start_vv) {
                return Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion);
            }
        }
        let external = store.external_kv.lock();
        let mut inner = store.inner.lock();
        let mut changes = Vec::new();
        for (key, bytes) in external.scan(Bound::Unbounded, Bound::Unbounded) {
            if key.len() != 12 {
                continue;
            }
            let id = ID::from_bytes(&key);
            if oplog.change_store.contains_encoded_block(id, &bytes) {
                continue;
            }
            // Test builds of `import_all` may cache parsed blocks; take them directly
            // instead of parsing again or cloning changes that will be dropped.
            if let Some(block) = inner.mem_parsed_kv.remove(&id) {
                let block = Arc::try_unwrap(block).expect("temporary store owns its blocks");
                match block.content {
                    ChangesBlockContent::Changes(c) | ChangesBlockContent::Both(c, _) => {
                        changes
                            .extend(Arc::try_unwrap(c).expect("temporary store owns its changes"));
                    }
                    ChangesBlockContent::Bytes(b) => changes.extend(b.parse(&arena)?),
                }
            } else {
                changes.extend(Self::decode_block_bytes(&bytes, &arena)?);
            }
        }
        drop(inner);
        drop(external);
        loro_common::compact_sort::sort_unstable_by_key(&mut changes, |c| c.lamport);
        let changes = oplog.check_and_trim_known_part_in_arena(changes, values, &arena)?;
        // The receiver can cover the omitted prefix yet have trimmed a dep
        // of a new branch itself. Reject the whole shallow snapshot here:
        // applying other branches could leave descendants parked forever.
        // Check only new suffixes, since known ops can have trimmed deps.
        if is_shallow_snapshot && oplog.is_shallow() {
            for change in &changes {
                if oplog
                    .dag
                    .try_import_deps_before_shallow_root(&change.deps)?
                {
                    return Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion);
                }
            }
        }
        Ok(changes
            .into_iter()
            .map(|mut change| {
                let mut ops = RleVec::new();
                for op in change.ops.iter() {
                    let remote = super::local_op_to_remote(&arena, op);
                    ops.push(oplog.arena.convert_single_op(
                        &remote.container,
                        change.id.peer,
                        remote.counter,
                        change.lamport + (remote.counter - change.id.counter) as Lamport,
                        remote.content,
                    ));
                }
                change.ops = ops;
                register_container_and_parent_link(&oplog.arena, &change);
                change
            })
            .collect())
    }

    pub(crate) fn decode_block_bytes(bytes: &[u8], arena: &SharedArena) -> LoroResult<Vec<Change>> {
        // One-shot decoding has no use for a cached header or verification flag.
        let changes = decode_block(bytes, arena, None)?;
        for change in &changes {
            register_container_and_parent_link(arena, change);
        }
        Ok(changes)
    }

    /// Reuse the header on fallback so a new block is decoded only once.
    #[cfg(test)]
    pub(crate) fn decode_update_block(
        &self,
        bytes: Bytes,
        vv: &VersionVector,
    ) -> LoroResult<Vec<Change>> {
        self.decode_update_block_slice(&bytes, vv)
    }

    /// Parse an update block from borrowed bytes. The store does not retain
    /// those bytes: imported changes can merge, so the wire image would not
    /// match the in-memory block.
    pub(crate) fn decode_update_block_slice(
        &self,
        bytes: &[u8],
        vv: &VersionVector,
    ) -> LoroResult<Vec<Change>> {
        let parsed = decode_block_bytes_once(bytes, &self.arena, |header| {
            let id = ID::new(header.peer, header.counter);
            header.counters.last().copied().unwrap_or(0)
                <= vv.get(&header.peer).copied().unwrap_or(0)
                && self.contains_encoded_block(id, bytes)
        })?;
        let Some(changes) = parsed else {
            return Ok(Vec::new());
        };
        for change in &changes {
            register_container_and_parent_link(&self.arena, change);
        }
        Ok(changes)
    }

    /// Rolls back the store and the arena (to `arena`, the checkpoint taken when the import
    /// began). See [`Self::rollback_arena`].
    pub(crate) fn rollback_import(
        &self,
        rollback: ChangeStoreRollback,
        arena: SharedArenaRollback,
    ) {
        let mut inner = self.inner.lock();
        Self::rollback_changes_in(&self.arena, &mut inner, rollback);
        self.rollback_arena_in(&mut inner, arena);
    }

    /// [`Self::rollback_import`] without rolling the arena back: everything registered in it
    /// since the scope began stays registered. For a scope that only held changes whose
    /// containers were registered before it (a rolled back local transaction), where freeing
    /// the registrations made while undoing it from the state would leave state entries at
    /// freed indices.
    pub(crate) fn rollback_import_keeping_arena(&self, rollback: ChangeStoreRollback) {
        let mut inner = self.inner.lock();
        Self::rollback_changes_in(&self.arena, &mut inner, rollback);
    }

    fn rollback_changes_in(
        arena: &SharedArena,
        inner: &mut ChangeStoreInner,
        rollback: ChangeStoreRollback,
    ) {
        // The name set may already include names from changes this rollback removes. That is
        // fine: stale names only make `old_history_may_touch_root_names` conservatively true.
        let mut touched_peers = FxHashSet::default();
        inner.mem_parsed_kv.retain(|id, _| {
            let old_end = rollback.old_vv.get(&id.peer).copied().unwrap_or(0);
            let keep = id.counter < old_end;
            if !keep {
                touched_peers.insert(id.peer);
            }
            keep
        });

        for (id, shape) in rollback.blocks_before_mutation {
            touched_peers.insert(id.peer);
            let Some(shape) = shape else {
                // Flushed before the scope: the KV copy is the pre-scope block.
                inner.mem_parsed_kv.remove(&id);
                continue;
            };
            let block = inner
                .mem_parsed_kv
                .get_mut(&id)
                .expect("a block appended to during the scope stays cached");
            let block = Arc::make_mut(block);
            let changes = Arc::make_mut(
                block
                    .content_mut()
                    .changes_mut(arena)
                    .expect("an unflushed block always holds parsed changes"),
            );
            changes.truncate(shape.n_changes);
            if let Some((n_ops, last_op)) = shape.last_change_ops {
                let ops = changes.last_mut().unwrap().ops.vec_mut();
                ops.truncate(n_ops);
                if let Some(last_op) = last_op {
                    *ops.last_mut().unwrap() = last_op;
                }
            }
            block.counter_range.1 = shape.counter_end;
            block.lamport_range.1 = shape.lamport_end;
            block.estimated_size = shape.estimated_size;
        }

        // Evict flushed blocks of rolled-back peers; they match their KV copy and
        // reload on demand, keeping the cache clear of blocks read during the failed scope.
        if !touched_peers.is_empty() {
            inner
                .mem_parsed_kv
                .retain(|id, block| !block.flushed || !touched_peers.contains(&id.peer));
        }
    }

    /// Rolls the arena back to `arena`, a checkpoint taken before a failed import, and drops
    /// the parsed changes of the cached blocks that were parsed since. Every arena rollback must
    /// go through here (or [`Self::rollback_import`] / [`Self::retire`]).
    ///
    /// Parsing a block registers the containers its ops use with their parent links and
    /// allocates their values. The arena rollback truncates the values and text allocated after
    /// the checkpoint and drops the parent links of containers registered after it (their
    /// indices stay; see `SharedArena::rollback`), so a block parsed in between may hold value
    /// slices that no longer exist, and parsing it again is what registers those links again.
    /// Such a block keeps only its bytes, so the next access parses and registers again. A block parsed before the checkpoint can only refer to what was there
    /// then (its `parsed_extent`), and keeps its parsed changes. A block without bytes was built
    /// in memory from changes inserted before the import, whose containers were registered
    /// then.
    ///
    /// This happens under `inner`, where blocks are parsed. The creator resolver parses
    /// without the op log lock, so otherwise it could parse a block after the bytes are
    /// restored and before the arena is rolled back.
    pub(crate) fn rollback_arena(&self, arena: SharedArenaRollback) {
        let mut inner = self.inner.lock();
        self.rollback_arena_in(&mut inner, arena);
    }

    fn rollback_arena_in(&self, inner: &mut ChangeStoreInner, arena: SharedArenaRollback) {
        #[cfg(feature = "low-memory")]
        inner.scans.take();
        let mut dropped_body = false;
        for block in inner.mem_parsed_kv.values_mut() {
            if let ChangesBlockContent::Both(_, bytes) = &block.content {
                if !arena.keeps(block.parsed_extent) {
                    let bytes = bytes.clone();
                    *Arc::make_mut(block).content_mut() = ChangesBlockContent::Bytes(bytes);
                    dropped_body = true;
                }
            }
        }
        inner.may_have_unparsed_bodies |= dropped_body;
        self.arena.rollback(arena);
    }

    /// Rolls the arena back to `arena` after the op log replaced this store (a failed
    /// snapshot import), and stops loading from it. A creator resolver that reached this store
    /// before the replacement then finds nothing instead of registering containers of the
    /// discarded history in the arena.
    pub(crate) fn retire(&self, arena: SharedArenaRollback) {
        let mut inner = self.inner.lock();
        self.arena.rollback(arena);
        inner.mem_parsed_kv.clear();
        #[cfg(feature = "low-memory")]
        inner.scans.take();
        inner.retired = true;
    }

    pub fn get_dag_nodes_that_contains(&self, id: ID) -> Option<Vec<AppDagNode>> {
        // The DAG retains the extracted headers. In low-memory mode avoid
        // retaining a second, encoded copy of each block in the store.
        let block = self.get_block_that_contains(id)?;
        Some(block.content.iter_dag_nodes())
    }

    /// Nodes for `id` from a cached block or the KV bytes. Does not insert blocks, parse
    /// bodies, or record parse failures. A lock that cannot be taken is [`DebugHeaderNodes::Unreadable`].
    #[cfg(debug_assertions)]
    pub(crate) fn debug_read_dag_nodes(&self, id: ID) -> DebugHeaderNodes {
        let cached = {
            let Some(inner) = self.inner.try_lock() else {
                return DebugHeaderNodes::Unreadable;
            };
            if inner.retired {
                return DebugHeaderNodes::Missing;
            }
            inner
                .cached_block_containing(id)
                .map(|(_, block)| block.clone())
        };
        if let Some(block) = cached {
            return debug_dag_nodes_of_block(&block);
        }

        let Some(kv) = self.external_kv.try_lock() else {
            return DebugHeaderNodes::Unreadable;
        };
        let Some((block_id, bytes)) = find_block_in_kv(&**kv, id) else {
            return DebugHeaderNodes::Missing;
        };
        let Ok(header) = decode_header(&bytes) else {
            return DebugHeaderNodes::Unreadable;
        };
        let Some(&end) = header.counters.last() else {
            return DebugHeaderNodes::Unreadable;
        };
        if header.peer != block_id.peer {
            return DebugHeaderNodes::Unreadable;
        }
        if id.counter < header.counter || id.counter >= end {
            return DebugHeaderNodes::Missing;
        }
        dag_nodes_from_header(&header).map_or(DebugHeaderNodes::Unreadable, DebugHeaderNodes::Found)
    }

    /// Whether diff calculation may still encounter an unvalidated snapshot body.
    /// Loading all DAG headers cannot clear this; only a successful full body walk can.
    pub(crate) fn may_have_unparsed_bodies(&self) -> bool {
        self.inner.lock().may_have_unparsed_bodies
    }

    #[cfg(feature = "low-memory")]
    pub(crate) fn index_all_changes(&self, f: &mut dyn FnMut(&Change)) {
        self.visit_history_blocks(|id, mut block: Arc<ChangesBlock>| {
            if let Err(e) = block.ensure_changes(&self.arena) {
                let _ = self.record_parse_err(id, &e);
                return;
            }
            for change in block.content.try_changes().unwrap() {
                f(change);
            }
        });
    }

    /// Merge in ID order. Resident blocks may be dirty and always win.
    /// Drop each cold block after visiting it. Callbacks run under both
    /// locks and must not reenter the store.
    #[cfg(feature = "low-memory")]
    fn visit_history_blocks(&self, mut visit: impl FnMut(ID, Arc<ChangesBlock>)) {
        let kv = self.external_kv.lock();
        let inner = self.inner.lock();
        let mut cached = inner.mem_parsed_kv.iter().peekable();
        for (key, data) in kv.scan(Bound::Unbounded, Bound::Unbounded) {
            if key.len() != 12 {
                continue;
            }
            let id = ID::from_bytes(&key);
            while let Some((&key, block)) = cached.next_if(|(key, _)| **key < id) {
                visit(key, block.clone());
            }
            if cached.peek().is_some_and(|(key, _)| **key == id) {
                continue;
            }
            match ChangesBlock::from_bytes(data) {
                Ok(block) => visit(id, Arc::new(block)),
                Err(e) => {
                    let _ = self.record_parse_err(id, &e);
                }
            }
        }
        for (&id, block) in cached {
            visit(id, block.clone());
        }
        // Leave may_have_unparsed_bodies conservative. A rollback may
        // remove arena registrations without finding a cached block.
    }

    #[cfg(not(feature = "low-memory"))]
    pub(crate) fn index_all_changes(&self, f: &mut dyn FnMut(&Change)) {
        self.visit_all_changes(f)
    }

    pub fn visit_all_changes(&self, f: &mut dyn FnMut(&Change)) {
        let _ = self.load_blocks_in_range(Bound::Unbounded, Bound::Unbounded, false);
        let mut inner = self.inner.lock();
        for (id, block) in inner.mem_parsed_kv.iter_mut() {
            if let Err(err) = block.ensure_changes(&self.arena) {
                let _ = self.record_parse_err(*id, &err);
                continue;
            }
            for c in block.content.try_changes().unwrap() {
                f(c);
            }
        }
        if self.corrupt_block_error().is_ok() {
            inner.may_have_unparsed_bodies = false;
        }
    }

    fn build_root_history_names(&self) -> RootHistoryNamesState {
        let mut names = FxHashSet::default();
        let mut name_bytes = 0;

        {
            let external = self.external_kv.lock();
            for (key, bytes) in external.scan(Bound::Unbounded, Bound::Unbounded) {
                if key.len() != 12 {
                    continue;
                }
                let Ok(cids) = decode_block_cids(&bytes) else {
                    return RootHistoryNamesState::Invalid;
                };
                if !cids
                    .iter()
                    .all(|cid| record_root_name(&mut names, &mut name_bytes, cid))
                {
                    return RootHistoryNamesState::Invalid;
                }
            }
        }

        let inner = self.inner.lock();
        for block in inner.mem_parsed_kv.values() {
            match &block.content {
                ChangesBlockContent::Changes(changes) | ChangesBlockContent::Both(changes, _) => {
                    for change in changes.iter() {
                        for op in change.ops.iter() {
                            if !self.arena.idx_to_id(op.container).is_some_and(|cid| {
                                record_root_name(&mut names, &mut name_bytes, &cid)
                            }) {
                                return RootHistoryNamesState::Invalid;
                            }
                        }
                    }
                }
                ChangesBlockContent::Bytes(bytes) => {
                    let Ok(cids) = bytes.ensure_cids() else {
                        return RootHistoryNamesState::Invalid;
                    };
                    if !cids
                        .iter()
                        .all(|cid| record_root_name(&mut names, &mut name_bytes, cid))
                    {
                        return RootHistoryNamesState::Invalid;
                    }
                }
            }
        }

        RootHistoryNamesState::Valid { names, name_bytes }
    }

    fn record_change_in_root_history_names(&self, change: &Change) {
        let mut cached = self.root_history_names.lock();
        let RootHistoryNamesState::Valid { names, name_bytes } = &mut *cached else {
            return;
        };

        for op in change.ops.iter() {
            let recorded = self
                .arena
                .idx_to_id(op.container)
                .is_some_and(|cid| record_root_name(names, name_bytes, &cid));
            if !recorded {
                *cached = RootHistoryNamesState::Invalid;
                return;
            }
        }
    }

    /// Return whether the history already in this store may have touched any top-level root in
    /// `names`. Must be called before the candidate changes are inserted.
    ///
    /// The first call scans encoded block container arenas without parsing operations or
    /// populating the parsed-change cache; later inserts update the cached name set, so repeated
    /// independent imports do not rescan the old history. Decode failures or exceeding the size
    /// cap permanently disable this optimization for the store.
    pub(crate) fn old_history_may_touch_root_names(
        &self,
        names: &FxHashSet<InternalString>,
    ) -> bool {
        if names.is_empty() {
            return false;
        }

        let mut cached = self.root_history_names.lock();
        if matches!(*cached, RootHistoryNamesState::Uninitialized) {
            #[cfg(test)]
            self.root_history_scan_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *cached = self.build_root_history_names();
        }

        match &*cached {
            RootHistoryNamesState::Valid {
                names: history_names,
                ..
            } => names.iter().any(|name| history_names.contains(name)),
            RootHistoryNamesState::Invalid | RootHistoryNamesState::Uninitialized => true,
        }
    }

    #[cfg(test)]
    pub(crate) fn root_history_scan_count_for_test(&self) -> usize {
        self.root_history_scan_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Project the persisted prefix of a forward span to touched containers.
    /// Return the unpersisted suffix for the normal iterator. That iterator
    /// pins every parsed block until its consumer exits. Here only the
    /// projection survives, even when a single op holds a large value.
    /// Validate the whole overlapping block, including partial first/last
    /// changes. Any backend without revision tracking keeps the normal path.
    #[cfg(feature = "low-memory")]
    pub(crate) fn collect_cold_span(
        &self,
        span: IdSpan,
        out: &mut FxHashSet<ContainerIdx>,
    ) -> LoroResult<IdSpan> {
        if span.counter.start < 0 || span.counter.start >= span.counter.end {
            return Ok(span);
        }
        let mut kv = self.external_kv.lock();
        let mut inner = self.inner.lock();
        if inner.retired || !inner.start_vv.is_empty() {
            return Ok(span);
        }
        let persisted = self
            .external_vv
            .lock()
            .get(&span.peer)
            .copied()
            .unwrap_or(0);
        let split = span.counter.end.min(persisted);
        if split <= span.counter.start {
            return Ok(span);
        }
        let Some(revision) = kv.read_epoch() else {
            return Ok(span);
        };
        let suffix = IdSpan::new(span.peer, split, span.counter.end);
        let span = IdSpan::new(span.peer, span.counter.start, split);
        let mut first = span.id_start();
        let mut ids = FxHashSet::default();
        if let Some(index) = inner.scans.as_mut() {
            if !index.refresh(&revision) {
                inner.scans = None;
            } else if let Some((old, cached)) = index.spans.get(&span.peer) {
                if *old == span {
                    out.extend(cached.iter().copied());
                    return Ok(suffix);
                }
                if old.counter.start == first.counter && old.counter.end < split {
                    first.counter = old.counter.end;
                    ids.extend(cached.iter().copied());
                }
            }
        }
        let remainder = IdSpan::new(first.peer, first.counter, split);
        let prior = if first.counter == 0 {
            None
        } else {
            find_block_in_kv(&**kv, first).filter(|(id, _)| id.counter < first.counter)
        };
        let start = first.to_bytes();
        let end = span.id_end().to_bytes();
        let rest = kv
            .scan(Bound::Included(&start), Bound::Excluded(&end))
            .filter(|(k, _)| k.len() == 12)
            .map(|(k, v)| (ID::from_bytes(&k), v));
        let mut next = first.counter;
        let mut last = None;
        for (id, bytes) in prior.into_iter().chain(rest) {
            let mut block = Arc::new(
                ChangesBlock::from_bytes(bytes).map_err(|e| self.record_parse_err(id, &e))?,
            );
            if block.peer != span.peer
                || block.counter_range.0 != id.counter
                || next < id.counter
                || (next != first.counter && next != id.counter)
                || next >= block.counter_range.1
            {
                return Err(self.record_parse_err(id, &LoroError::DecodeDataCorruptionError));
            }
            next = block.counter_range.1;
            block
                .ensure_changes(&self.arena)
                .map_err(|e| self.record_parse_err(id, &e))?;
            for c in block.content.try_changes().unwrap().iter() {
                if c.ctr_end() <= first.counter || c.id.counter >= span.counter.end {
                    continue;
                }
                super::OpLog::add_change_containers(c, remainder, &mut ids, &mut last);
            }
        }
        if next < span.counter.end {
            return Err(self.record_parse_err(
                ID::new(span.peer, next),
                &LoroError::DecodeDataCorruptionError,
            ));
        }
        out.extend(ids.iter().copied());
        let index = inner.scans.get_or_insert_with(|| {
            Box::new(SpanContainers {
                revision,
                spans: FxHashMap::default(),
                entries: 0,
            })
        });
        index.remove(span.peer);
        if index.spans.len() < 1024 && index.entries + ids.len() <= 128 * 1024 {
            index.entries += ids.len();
            index
                .spans
                .insert(span.peer, (span, ids.into_iter().collect()));
        }
        Ok(suffix)
    }

    pub(crate) fn iter_blocks(&self, id_span: IdSpan) -> Vec<(Arc<ChangesBlock>, usize, usize)> {
        self.iter_blocks_inner(id_span, false).unwrap()
    }

    fn try_iter_blocks(
        &self,
        id_span: IdSpan,
    ) -> LoroResult<Vec<(Arc<ChangesBlock>, usize, usize)>> {
        self.iter_blocks_inner(id_span, true)
    }

    fn iter_blocks_inner(
        &self,
        id_span: IdSpan,
        fail_on_corrupt: bool,
    ) -> LoroResult<Vec<(Arc<ChangesBlock>, usize, usize)>> {
        if id_span.counter.start == id_span.counter.end {
            return Ok(vec![]);
        }
        assert!(id_span.counter.start < id_span.counter.end);
        self.load_blocks_in_range(
            Bound::Included(id_span.id_start()),
            Bound::Excluded(id_span.id_end()),
            fail_on_corrupt,
        )?;
        let mut inner = self.inner.lock();
        let range = inner.span_block_range(id_span);
        let mut blocks = Vec::new();
        for (block_id, block) in inner.mem_parsed_kv.range_mut(range) {
            if block.counter_range.1 < id_span.counter.start {
                continue;
            }
            if let Err(err) = block.ensure_changes(&self.arena) {
                let err = self.record_parse_err(*block_id, &err);
                if fail_on_corrupt {
                    return Err(err);
                }
                continue;
            }
            let changes = block.content.try_changes().unwrap();
            let Some((start, end)) =
                block_change_index_range(block.counter_range, changes.len(), id_span, |c| {
                    block.get_change_index_by_counter(c)
                })
            else {
                continue;
            };
            if start != end {
                blocks.push((block.clone(), start, end));
            }
        }
        Ok(blocks)
    }

    pub fn iter_changes(&self, id_span: IdSpan) -> impl Iterator<Item = BlockChangeRef> + '_ {
        let v = self.iter_blocks(id_span);
        #[cfg(debug_assertions)]
        {
            if !v.is_empty() && self.corrupt_block_error().is_ok() {
                assert_eq!(v[0].0.peer, id_span.peer);
                assert_eq!(v.last().unwrap().0.peer, id_span.peer);
                {
                    // Test start
                    let (block, start, _end) = v.first().unwrap();
                    let changes = block.content.try_changes().unwrap();
                    assert!(changes[*start].id.counter <= id_span.counter.start);
                }
                {
                    // Test end
                    let (block, _start, end) = v.last().unwrap();
                    let changes = block.content.try_changes().unwrap();
                    assert!(changes[*end - 1].ctr_end() >= id_span.counter.end);
                    assert!(changes[*end - 1].id.counter < id_span.counter.end);
                }
            }
        }

        v.into_iter().flat_map(move |(block, start, end)| {
            (start..end).map(move |i| BlockChangeRef {
                change_index: i,
                block: block.clone(),
            })
        })
    }

    /// Parse the range before handing any changes to a consumer: a missing middle
    /// block must not become a counter gap in an export's scratch store.
    pub(crate) fn try_iter_changes(
        &self,
        id_span: IdSpan,
    ) -> LoroResult<impl Iterator<Item = BlockChangeRef>> {
        let blocks = self.try_iter_blocks(id_span)?;
        Ok(blocks.into_iter().flat_map(|(block, start, end)| {
            (start..end).map(move |change_index| BlockChangeRef {
                change_index,
                block: block.clone(),
            })
        }))
    }

    /// Read `(change_id, change_deps)` for every change overlapping `id_span` from headers
    /// without materializing `Changes` into `mem_parsed_kv` when a block is still `Bytes`.
    /// When `may_have_unparsed_bodies` is set, unverified `Bytes` bodies are transiently
    /// validated without retaining their decoded ops so corrupt history still fails closed.
    pub(crate) fn try_iter_change_headers(
        &self,
        id_span: IdSpan,
    ) -> LoroResult<Vec<(ID, Frontiers)>> {
        if id_span.counter.start >= id_span.counter.end {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut collect = |block_id: ID,
                           block: &ChangesBlock,
                           may_have_unparsed: bool|
         -> LoroResult<()> {
            match &block.content {
                ChangesBlockContent::Changes(changes) | ChangesBlockContent::Both(changes, _) => {
                    let Some((start, end)) = block_change_index_range(
                        block.counter_range,
                        changes.len(),
                        id_span,
                        |c| block.get_change_index_by_counter(c),
                    ) else {
                        return Ok(());
                    };
                    for c in &changes[start..end] {
                        out.push((c.id, c.deps.clone()));
                    }
                }
                ChangesBlockContent::Bytes(b) => {
                    if may_have_unparsed && !b.body_verified.load(AtomicOrdering::Acquire) {
                        b.verify_body(&self.arena)
                            .map_err(|err| self.record_parse_err(block_id, &err))?;
                    }
                    b.ensure_header()
                        .map_err(|err| self.record_parse_err(block_id, &err))?;
                    let header = b.header.get().unwrap();
                    if header.counters.len() != header.n_changes + 1
                        || header.deps_groups.len() != header.n_changes
                    {
                        return Err(
                            self.record_parse_err(block_id, &LoroError::DecodeDataCorruptionError)
                        );
                    }
                    let find_idx = |target: Counter| -> Result<usize, usize> {
                        let starts = &header.counters[..header.n_changes];
                        match starts.binary_search(&target) {
                            Ok(i) => Ok(i),
                            Err(0) => Err(0),
                            Err(k) if target < header.counters[k] => Ok(k - 1),
                            Err(k) => Err(k),
                        }
                    };
                    let Some((start, end)) = block_change_index_range(
                        block.counter_range,
                        header.n_changes,
                        id_span,
                        find_idx,
                    ) else {
                        return Ok(());
                    };
                    for i in start..end {
                        out.push((
                            ID::new(header.peer, header.counters[i]),
                            header.deps_groups[i].clone(),
                        ));
                    }
                }
            }
            Ok(())
        };

        // A range of headers can cover hundreds of megabytes of compressed
        // map history. Keep one block at a time, including when only the
        // first/last change overlaps. A shallow prefix can have a gap, so
        // use the original range scan for that case.
        #[cfg(feature = "low-memory")]
        if self.inner.lock().start_vv.is_empty() {
            let mut cursor = id_span.id_start();
            let unparsed = self.may_have_unparsed_bodies();
            while cursor.counter < id_span.counter.end {
                let Some(block) = self.get_block_that_contains(cursor) else {
                    self.corrupt_block_error()?;
                    return Err(LoroError::DecodeDataCorruptionError);
                };
                if block.counter_range.1 <= cursor.counter {
                    return Err(LoroError::DecodeDataCorruptionError);
                }
                collect(ID::new(block.peer, block.counter_range.0), &block, unparsed)?;
                cursor.counter = block.counter_range.1;
            }
            return Ok(out);
        }

        self.load_blocks_in_range(
            Bound::Included(id_span.id_start()),
            Bound::Excluded(id_span.id_end()),
            true,
        )?;
        let inner = self.inner.lock();

        let range = inner.span_block_range(id_span);

        for (block_id, block) in inner.mem_parsed_kv.range(range) {
            if block.peer != id_span.peer || block.counter_range.1 <= id_span.counter.start {
                continue;
            }
            collect(*block_id, block, inner.may_have_unparsed_bodies)?;
        }
        Ok(out)
    }

    /// If `id` belongs to an unparsed `Bytes` block whose verified container ID table
    /// does not contain `target_cid`, return that block's exclusive end counter so
    /// container-filtered replay can skip parsing it altogether.
    pub(crate) fn unparsed_block_skip_end_if_missing_cid(
        &self,
        id: ID,
        target_cid: &ContainerID,
    ) -> Option<Counter> {
        let skip_end = |block: &ChangesBlock, may_have_unparsed: bool| -> Option<Counter> {
            match &block.content {
                ChangesBlockContent::Bytes(b)
                    if !may_have_unparsed || b.body_verified.load(AtomicOrdering::Acquire) =>
                {
                    let cids = b.ensure_cids().ok()?;
                    (!cids.contains(target_cid)).then_some(block.counter_range.1)
                }
                _ => None,
            }
        };
        with_block_or_kv(
            &self.inner,
            &self.external_kv,
            id,
            |inner, block_id| {
                skip_end(
                    &inner.mem_parsed_kv[&block_id],
                    inner.may_have_unparsed_bodies,
                )
            },
            |inner, block_id, b_bytes| {
                let block = ChangesBlock::from_bytes(b_bytes).ok()?;
                if block.counter_range.1 <= id.counter || block.counter_range.0 > id.counter {
                    return None;
                }
                let ans = skip_end(&block, inner.may_have_unparsed_bodies);
                inner.mem_parsed_kv.insert(block_id, Arc::new(block));
                ans
            },
            || None,
        )
    }

    pub(crate) fn get_block_that_contains(&self, id: ID) -> Option<Arc<ChangesBlock>> {
        with_block_or_kv(
            &self.inner,
            &self.external_kv,
            id,
            |inner, block_id| Some(inner.mem_parsed_kv[&block_id].clone()),
            |_inner, block_id, bytes| match ChangesBlock::from_bytes(bytes) {
                Ok(block) => {
                    let contains = block.peer == id.peer
                        && block.counter_range.0 <= id.counter
                        && id.counter < block.counter_range.1;
                    let block = Arc::new(block);
                    #[cfg(not(feature = "low-memory"))]
                    _inner.mem_parsed_kv.insert(block_id, block.clone());
                    contains.then_some(block)
                }
                Err(err) => {
                    let _ = self.record_parse_err(block_id, &err);
                    None
                }
            },
            || None,
        )
    }

    /// Replaying concurrent history can switch peers on every change. Keep
    /// a window of each active peer's history for this replay only. Never
    /// add cold blocks to the document cache or replace a resident block.
    #[cfg(feature = "low-memory")]
    pub(crate) fn replay_reader(&self) -> impl FnMut(ID) -> Option<BlockChangeRef> + '_ {
        self.replay_reader_with_budget(2 * 1024 * 1024)
    }

    #[cfg(feature = "low-memory")]
    fn replay_reader_with_budget(
        &self,
        budget: usize,
    ) -> impl FnMut(ID) -> Option<BlockChangeRef> + '_ {
        let mut cache = ReplayCache::default();
        move |id| {
            cache.tick = cache.tick.wrapping_add(1);
            let mut active = cache.entries.len() + 1;
            if let Some(i) = cache.find(id.peer) {
                let entry = &mut cache.entries[i];
                let block = &entry.block;
                if (block.counter_range.0..block.counter_range.1).contains(&id.counter) {
                    entry.referenced = true;
                    entry.last_read = cache.tick;
                    return Some(BlockChangeRef {
                        change_index: block.get_change_index_by_counter(id.counter).ok()?,
                        block: block.clone(),
                    });
                }
                // At most this many peers could have been read since the
                // last hit. Let a now-sequential reader use full blocks again.
                active = (active - 1).min(cache.tick.wrapping_sub(entry.last_read).max(1));
                cache.remove(i);
            }

            let mut block = self.get_block_that_contains(id)?;
            if let Err(e) = block.ensure_changes(&self.arena) {
                let _ = self.record_parse_err(ID::new(block.peer, block.counter_range.0), &e);
                return None;
            }
            self.arena.mark_stats_dirty();
            let mut change_index = block.get_change_index_by_counter(id.counter).ok()?;
            let mut bytes = block.estimated_memory_bytes();
            // Oversized values are owned only by the caller. They should
            // neither displace the other peers nor stay alive between reads.
            if bytes <= budget {
                // An LRU of full blocks misses on every turn of a round-robin
                // workload just beyond capacity. On pressure, divide space
                // among the active peers and keep the next changes of each.
                cache.under_pressure |= cache.used > budget - bytes;
                if cache.under_pressure {
                    let share = budget / active.next_power_of_two();
                    if bytes > share && block.retain_replay_window(change_index, share) {
                        change_index = 0;
                        bytes = block.estimated_memory_bytes();
                    }
                }
                cache.insert(&block, bytes, budget);
            }
            Some(BlockChangeRef {
                change_index,
                block,
            })
        }
    }

    #[cfg(feature = "low-memory")]
    pub fn change_num(&self) -> usize {
        let mut count = 0;
        self.visit_history_blocks(|_, block| count += block.change_num());
        count
    }

    #[cfg(not(feature = "low-memory"))]
    pub fn change_num(&self) -> usize {
        let _ = self.load_blocks_in_range(Bound::Unbounded, Bound::Unbounded, false);
        let mut inner = self.inner.lock();
        inner
            .mem_parsed_kv
            .iter_mut()
            .map(|(_, block)| block.change_num())
            .sum()
    }

    pub fn fork(
        &self,
        arena: SharedArena,
        merge_interval: Arc<AtomicI64>,
        vv: &VersionVector,
        frontiers: &Frontiers,
    ) -> Self {
        self.flush_and_compact(vv, frontiers);
        let external_kv = Arc::new(Mutex::new(self.external_kv.lock().clone_boxed()));
        let inner = self.inner.lock();
        Self {
            inner: Arc::new(Mutex::new(ChangeStoreInner {
                start_vv: inner.start_vv.clone(),
                start_frontiers: inner.start_frontiers.clone(),
                mem_parsed_kv: OrderedMap::new(),
                retired: false,
                may_have_unparsed_bodies: !vv.is_empty(),
                flushed_meta: inner.flushed_meta.clone(),
                #[cfg(feature = "low-memory")]
                scans: None,
            })),
            arena,
            external_vv: Arc::new(Mutex::new(self.external_vv.lock().clone())),
            external_kv,
            merge_interval,
            root_history_names: Arc::new(Mutex::new(RootHistoryNamesState::Uninitialized)),
            parse_failures: Default::default(),
            #[cfg(test)]
            root_history_scan_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn kv_size(&self) -> usize {
        self.external_kv
            .lock()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .map(|(k, v)| k.len() + v.len())
            .sum()
    }

    pub(crate) fn set_block_cache(&self, cache: SharedBlockCache) {
        self.external_kv.lock().set_block_cache(cache);
    }

    #[cfg(feature = "low-memory")]
    pub(crate) fn seal_buffer(&self, writer: Option<crate::kv_store::SnapshotWriter>) {
        self.external_kv.lock().seal_buffer(writer);
    }

    pub(crate) fn flush_kv(&self) {
        self.external_kv.lock().flush();
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Copy every entry into `new_backend` and flush it, without installing it.
    /// Fails if the backend could not write its tables out of core. The caller
    /// holds the op log lock until [`Self::install_kv_backend`], so no flush or
    /// compaction writes the current store in between.
    pub(crate) fn prepare_kv_backend(
        &self,
        mut new_backend: Box<dyn KvStore>,
    ) -> Result<Box<dyn KvStore>, String> {
        {
            let guard = self.external_kv.lock();
            for (k, v) in guard.scan(Bound::Unbounded, Bound::Unbounded) {
                new_backend.set(&k, v);
            }
        }
        new_backend.flush();
        match new_backend.take_spill_error() {
            Some(err) => Err(err),
            None => Ok(new_backend),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_kv_backend(&self, new_backend: Box<dyn KvStore>) {
        *self.external_kv.lock() = new_backend;
    }

    pub(crate) fn new_empty_kv_backend(&self) -> Box<dyn KvStore> {
        self.external_kv.lock().new_empty_boxed()
    }

    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.external_kv.lock().spilled_disk_bytes()
    }

    /// See [`crate::LoroDoc::take_spill_error`].
    pub(crate) fn take_spill_error(&self) -> Option<String> {
        self.external_kv.lock().take_spill_error()
    }

    pub(crate) fn estimated_memory_bytes(&self) -> (usize, usize) {
        let kv_bytes = self.external_kv.lock().estimated_memory_bytes();
        let inner = self.inner.lock();
        let mut change_cache_bytes = 0usize;
        for block in inner.mem_parsed_kv.values() {
            change_cache_bytes = change_cache_bytes.saturating_add(block.estimated_memory_bytes());
        }
        #[cfg(feature = "low-memory")]
        if let Some(scans) = inner.scans.as_ref() {
            change_cache_bytes += scans.entries * std::mem::size_of::<ContainerIdx>()
                + std::mem::size_of_val(scans.as_ref())
                + scans.spans.capacity()
                    * (std::mem::size_of::<(PeerID, IdSpan, Box<[ContainerIdx]>)>() + 1);
        }
        (kv_bytes, change_cache_bytes)
    }

    /// Evicts non-tail flushed blocks and downgrades remaining `Both` blocks to detached `Bytes`.
    /// Must not be called while a `ChangeStoreRollback` scope is active on this store.
    pub(crate) fn compact_parsed_blocks(&self) {
        let mut inner = self.inner.lock();
        #[cfg(feature = "low-memory")]
        inner.scans.take();
        compact_parsed_blocks_in(&mut inner);
    }

    /// The automatic packing window is not an explicit reclamation. Keep
    /// the bounded container index and recheck its revision on next use.
    #[cfg(feature = "low-memory")]
    pub(crate) fn pack_edits(&self, vv: &VersionVector, frontiers: &Frontiers) {
        self.flush_and_compact(vv, frontiers);
        compact_parsed_blocks_in(&mut self.inner.lock());
    }

    /// Evicts cached blocks whose contents are already persisted identically in `external_kv`.
    ///
    /// Safe while an `import_rollback` scope or pending txn is active because any block with
    /// unpersisted mutations clears `flushed` (`ChangesBlock::push_change`), and flushed blocks
    /// are read-only snapshots of their KV entries that reload on demand.
    pub(crate) fn evict_flushed_cached_blocks(&self) {
        let mut inner = self.inner.lock();
        inner.mem_parsed_kv.retain(|_, block| !block.flushed);
        #[cfg(feature = "low-memory")]
        inner.scans.take();
    }

    fn overlapping_blocks_for_span(
        &self,
        span: IdSpan,
    ) -> LoroResult<Vec<(ID, Arc<ChangesBlock>)>> {
        self.load_blocks_in_range(
            Bound::Included(span.id_start()),
            Bound::Excluded(span.id_end()),
            true,
        )?;
        let inner = self.inner.lock();
        let range = inner.span_block_range(span);
        let blocks = inner
            .mem_parsed_kv
            .range(range)
            .filter(|(_, block)| {
                block.counter_range.1 > span.counter.start
                    && block.counter_range.0 < span.counter.end
            })
            .map(|(id, block)| (*id, block.clone()))
            .collect();
        Ok(blocks)
    }

    fn flush_pending_span_block<F: FnMut(ID, Counter, either::Either<&Bytes, Vec<u8>>)>(
        pending: &mut Vec<Change>,
        pending_size: &mut usize,
        arena: &SharedArena,
        emit: &mut F,
    ) {
        if !pending.is_empty() {
            let id = pending[0].id;
            let end = pending.last().unwrap().ctr_end();
            let encoded = encode_block(pending, arena);
            emit(id, end, either::Either::Right(encoded));
            pending.clear();
            *pending_size = 0;
        }
    }

    fn visit_span_encoded_blocks(
        &self,
        span: IdSpan,
        mut emit: impl FnMut(ID, Counter, either::Either<&Bytes, Vec<u8>>),
    ) -> LoroResult<()> {
        if span.counter.start >= span.counter.end {
            return Ok(());
        }
        let blocks = self.overlapping_blocks_for_span(span)?;
        let may_have_unparsed = self.may_have_unparsed_bodies();
        let mut pending: Vec<Change> = Vec::new();
        let mut pending_size = 0usize;

        for (block_id, block) in blocks {
            let fully_contained = block.counter_range.0 >= span.counter.start
                && block.counter_range.1 <= span.counter.end;
            if fully_contained {
                Self::flush_pending_span_block(
                    &mut pending,
                    &mut pending_size,
                    &self.arena,
                    &mut emit,
                );
                match &block.content {
                    ChangesBlockContent::Bytes(b) | ChangesBlockContent::Both(_, b) => {
                        if may_have_unparsed && !b.body_verified.load(AtomicOrdering::Acquire) {
                            b.verify_body(&self.arena)
                                .map_err(|err| self.record_parse_err(block_id, &err))?;
                        }
                        emit(
                            block_id,
                            block.counter_range.1,
                            either::Either::Left(&b.bytes),
                        );
                    }
                    ChangesBlockContent::Changes(changes) => {
                        let encoded = encode_block(changes, &self.arena);
                        emit(
                            block_id,
                            block.counter_range.1,
                            either::Either::Right(encoded),
                        );
                    }
                }
                continue;
            }

            let owned_changes: Option<Vec<Change>>;
            let slice: &[Change] = match &block.content {
                ChangesBlockContent::Changes(c) | ChangesBlockContent::Both(c, _) => c.as_slice(),
                ChangesBlockContent::Bytes(b) => {
                    owned_changes = Some(
                        b.parse(&self.arena)
                            .map_err(|err| self.record_parse_err(block_id, &err))?,
                    );
                    owned_changes.as_deref().unwrap()
                }
            };

            let start_idx =
                search_change_by_counter(slice, span.counter.start).unwrap_or_else(|x| x);
            for c in &slice[start_idx..] {
                if c.id.counter >= span.counter.end {
                    break;
                }
                let start = ((span.counter.start - c.id.counter).max(0) as usize).min(c.atom_len());
                let end = ((span.counter.end - c.id.counter).max(0) as usize).min(c.atom_len());
                if start < end {
                    let ch = c.slice(start, end);
                    let ch_size = ch.estimate_storage_size();
                    if !pending.is_empty() && pending_size + ch_size > MAX_BLOCK_SIZE {
                        Self::flush_pending_span_block(
                            &mut pending,
                            &mut pending_size,
                            &self.arena,
                            &mut emit,
                        );
                    }
                    pending_size += ch_size;
                    pending.push(ch);
                }
            }
        }

        Self::flush_pending_span_block(&mut pending, &mut pending_size, &self.arena, &mut emit);
        Ok(())
    }

    fn stream_span_blocks<W: std::io::Write>(&self, span: IdSpan, w: &mut W) -> LoroResult<()> {
        self.visit_span_encoded_blocks(span, |_, _, data| {
            let bytes: &[u8] = match &data {
                either::Either::Left(b) => b.as_ref(),
                either::Either::Right(v) => v.as_slice(),
            };
            loro_common::write_uleb128_io(w, bytes.len() as u64);
            loro_common::write_all_infallible(w, bytes);
        })
    }

    fn copy_span_to_store(&self, span: IdSpan, new_store: &ChangeStore) -> LoroResult<()> {
        self.visit_span_encoded_blocks(span, |id, end, data| {
            let bytes: Bytes = match data {
                either::Either::Left(b) => b.clone(),
                either::Either::Right(v) => v.into(),
            };
            let mut kv = new_store.external_kv.lock();
            let mut external_vv = new_store.external_vv.lock();
            kv.set(&id.to_bytes(), bytes);
            external_vv.insert(id.peer, end);
        })
    }

    pub(crate) fn export_blocks_from<W: std::io::Write>(
        &self,
        start_vv: &VersionVector,
        shallow_since_vv: &ImVersionVector,
        latest_vv: &VersionVector,
        w: &mut W,
    ) {
        if self.corrupt_block_error().is_err() {
            return;
        }
        let mut spans: Vec<IdSpan> = latest_vv
            .sub_iter(start_vv)
            .filter_map(|span| {
                clamp_span_min(span, shallow_since_vv.get(&span.peer).copied().unwrap_or(0))
            })
            .collect();
        // Sort by peer so SSTable lookups advance sequentially instead of thrashing block cache.
        loro_common::compact_sort::sort_unstable_by_key(&mut spans, |s| s.peer);
        for span in spans {
            if self.stream_span_blocks(span, w).is_err() {
                return;
            }
        }
    }

    pub(crate) fn fork_changes_up_to(
        &self,
        start_vv: &ImVersionVector,
        frontiers: &Frontiers,
        vv: &VersionVector,
    ) -> LoroResult<Bytes> {
        let new_store = ChangeStore::new_mem(&self.arena, self.merge_interval.clone());
        for span in vv.sub_iter_im(start_vv) {
            if let Some(span) = clamp_span_min(span, start_vv.get(&span.peer).copied().unwrap_or(0))
            {
                self.copy_span_to_store(span, &new_store)?;
            }
        }

        Ok(new_store.encode_all(vv, frontiers))
    }
}

fn compact_parsed_blocks_in(inner: &mut ChangeStoreInner) {
    let mut seen_tail_peers: FxHashSet<PeerID> = FxHashSet::default();
    let mut to_remove: Vec<ID> = Vec::new();
    for (id, block) in inner.mem_parsed_kv.iter_mut().rev() {
        let is_tail = seen_tail_peers.insert(block.peer);
        if is_tail {
            if let ChangesBlockContent::Both(_, b) = &block.content {
                // `ChangesBlock::from_bytes` already copied a small block out of its KV block.
                let b = b.clone();
                *Arc::make_mut(block).content_mut() = ChangesBlockContent::Bytes(b);
            }
        } else if block.flushed {
            to_remove.push(*id);
        }
    }
    for id in to_remove {
        inner.mem_parsed_kv.remove(&id);
    }
}

fn clamp_span_min(mut span: IdSpan, min_counter: Counter) -> Option<IdSpan> {
    span.counter.start = span.counter.start.max(min_counter);
    span.counter.end = span.counter.end.max(min_counter);
    (span.counter.start < span.counter.end).then_some(span)
}

fn search_change_by_counter(changes: &[Change], counter: Counter) -> Result<usize, usize> {
    changes.binary_search_by(|c| {
        if c.id.counter > counter {
            Ordering::Greater
        } else if c.ctr_end() <= counter {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    })
}

mod mut_external_kv {
    //! Only this module contains the code that mutate the external kv store
    //! All other modules should only read from the external kv store
    use super::*;

    impl ChangeStore {
        // This metadata belongs to the encoded snapshot, not the live op
        // log. In particular it must not survive edits or a later export.
        #[cfg(feature = "counter")]
        pub(crate) fn take_counter_snapshot(&self) -> Option<(Bytes, Bytes, Bytes)> {
            let mut kv = self.external_kv.lock();
            let key = crate::encoding::counter_snapshot::KEY;
            if !kv.contains_key(key) {
                return None;
            }
            let data = kv.remove(key)?;
            Some((
                data,
                kv.get(START_FRONTIERS_KEY).unwrap_or_default(),
                kv.get(FRONTIERS_KEY).unwrap_or_default(),
            ))
        }

        #[tracing::instrument(skip_all, level = "debug", name = "change_store import_all")]
        pub(crate) fn import_all(
            &self,
            bytes: impl Into<crate::kv_store::SnapshotInput>,
        ) -> Result<BatchDecodeInfo, LoroError> {
            let (vv_bytes, start_vv_bytes, frontiers_bytes, start_frontiers_bytes) = {
                let mut kv_store = self.external_kv.lock();
                assert!(
                    // 2 because there are vv and frontiers
                    kv_store.len() <= 2,
                    "kv store should be empty when using decode_all"
                );
                // Snapshot/update bytes are external input. Validate the checksums embedded in each
                // SSTable block as well as the document envelope so malformed lazy blocks are rejected
                // during import instead of surfacing from a later read.
                bytes
                    .into()
                    .import(&mut **kv_store)
                    .map_err(|e| LoroError::DecodeError(e.into_boxed_str()))?;
                (
                    kv_store.get(VV_KEY),
                    kv_store.get(START_VV_KEY),
                    kv_store.get(FRONTIERS_KEY),
                    kv_store.get(START_FRONTIERS_KEY),
                )
            };
            *self.root_history_names.lock() = RootHistoryNamesState::Uninitialized;
            let has_vv_key = vv_bytes.is_some();
            let has_fr_key = frontiers_bytes.is_some();
            let vv = VersionVector::decode(&vv_bytes.unwrap_or_default())
                .map_err(|_| LoroError::DecodeDataCorruptionError)?;
            let start_vv_bytes = start_vv_bytes.unwrap_or_default();
            let start_vv = if start_vv_bytes.is_empty() {
                Default::default()
            } else {
                VersionVector::decode(&start_vv_bytes)
                    .map_err(|_| LoroError::DecodeDataCorruptionError)?
            };

            #[cfg(test)]
            {
                // This is for tests
                for (peer, cnt) in vv.iter() {
                    self.get_change(ID::new(*peer, *cnt - 1))
                        .ok_or(LoroError::DecodeDataCorruptionError)?;
                }
            }

            let frontiers = Frontiers::decode(&frontiers_bytes.unwrap_or_default())
                .map_err(|_| LoroError::DecodeDataCorruptionError)?;
            {
                let mut inner = self.inner.lock();
                inner.may_have_unparsed_bodies = !vv.is_empty();
                inner.flushed_meta = Some(Box::new(FlushedMeta {
                    vv: has_vv_key.then(|| vv.clone()),
                    frontiers: has_fr_key.then(|| frontiers.clone()),
                }));
            }
            *self.external_vv.lock() = vv.clone();
            let start_frontiers_bytes = start_frontiers_bytes.unwrap_or_default();
            let start_frontiers = if start_frontiers_bytes.is_empty() {
                Default::default()
            } else {
                Frontiers::decode(&start_frontiers_bytes)
                    .map_err(|_| LoroError::DecodeDataCorruptionError)?
            };

            let (next_lamport, max_timestamp) =
                self.validate_frontiers_and_head_summary(&frontiers)?;

            Ok(BatchDecodeInfo {
                vv,
                frontiers,
                next_lamport,
                max_timestamp,
                start_version: if start_vv.is_empty() {
                    None
                } else {
                    let mut inner = self.inner.lock();
                    inner.start_frontiers = start_frontiers.clone();
                    inner.start_vv = ImVersionVector::from_vv(&start_vv);
                    Some((start_vv, start_frontiers))
                },
            })
        }

        fn validate_frontiers_and_head_summary(
            &self,
            frontiers: &Frontiers,
        ) -> Result<(Lamport, Timestamp), LoroError> {
            if frontiers.is_empty() {
                return Ok((0, Timestamp::default()));
            }
            let mut max_next_lamport: Lamport = 0;
            let mut max_timestamp = Timestamp::default();
            let mut record = |(lp, ts): (Lamport, Timestamp)| {
                max_next_lamport = max_next_lamport.max(lp + 1);
                max_timestamp = max_timestamp.max(ts);
            };
            if let Some(id) = frontiers.as_single() {
                record(
                    self.get_lamport_and_timestamp_at(id)
                        .ok_or(LoroError::DecodeDataCorruptionError)?,
                );
                return Ok((max_next_lamport, max_timestamp));
            }

            let mut ids: Vec<ID> = frontiers.iter().collect();
            loro_common::compact_sort::sort_unstable_by_key(&mut ids, |id| (id.peer, id.counter));
            if ids.iter().any(|id| id.counter < 0) {
                return Err(LoroError::DecodeDataCorruptionError);
            }

            let store = self.external_kv.lock();
            let inner = self.inner.lock();
            if inner.retired {
                return Err(LoroError::DecodeDataCorruptionError);
            }
            let has_mem_blocks = !inner.mem_parsed_kv.is_empty();
            drop(inner);

            if !has_mem_blocks {
                let decode = |bytes: &[u8], id: ID| {
                    decode_lamport_and_timestamp_at(bytes, id, None)
                        .map_err(|_| LoroError::DecodeDataCorruptionError)?
                        .ok_or(LoroError::DecodeDataCorruptionError)
                };
                // Because `ID::to_bytes()` is big-endian `(peer, counter)`, nonnegative IDs sorted
                // by `(peer, counter)` match the SSTable's byte-lexicographic key order, allowing one
                // sequential cursor pass instead of N binary searches (even when some peers have counter > 0).
                if ids.len() >= 64 {
                    let first_key = ID::new(ids.first().unwrap().peer, 0).to_bytes();
                    let last_key = ids.last().unwrap().to_bytes();
                    let mut scan = store
                        .scan(Bound::Included(&first_key), Bound::Included(&last_key))
                        .filter(|(k, _)| k.len() == 12);
                    let mut current = scan.next();
                    let mut last_le: Option<(Bytes, Bytes)> = None;
                    for &id in &ids {
                        let target_key = id.to_bytes();
                        while current
                            .as_ref()
                            .is_some_and(|(k, _)| k.as_ref() <= target_key.as_slice())
                        {
                            last_le = current.take();
                            current = scan.next();
                        }
                        let (k, bytes) = last_le
                            .as_ref()
                            .ok_or(LoroError::DecodeDataCorruptionError)?;
                        if ID::from_bytes(k).peer != id.peer {
                            return Err(LoroError::DecodeDataCorruptionError);
                        }
                        record(decode(bytes, id)?);
                    }
                } else {
                    for &id in &ids {
                        let (_, bytes) = find_block_in_kv(&**store, id)
                            .ok_or(LoroError::DecodeDataCorruptionError)?;
                        record(decode(&bytes, id)?);
                    }
                }
                return Ok((max_next_lamport, max_timestamp));
            }
            drop(store);

            for &id in &ids {
                record(
                    self.get_lamport_and_timestamp_at(id)
                        .ok_or(LoroError::DecodeDataCorruptionError)?,
                );
            }
            Ok((max_next_lamport, max_timestamp))
        }

        /// Flush the cached change to kv_store
        pub(crate) fn flush_and_compact(&self, vv: &VersionVector, frontiers: &Frontiers) {
            let mut store = self.external_kv.lock();
            let mut inner = self.inner.lock();
            let mut external_vv = self.external_vv.lock();
            for (id, block) in inner.mem_parsed_kv.iter_mut() {
                if !block.flushed {
                    let id_bytes = id.to_bytes();
                    let counter_start = external_vv.get(&id.peer).copied().unwrap_or(0);
                    assert!(
                        counter_start < block.counter_range.1,
                        "Peer={} Block Counter Range={:?}, counter_start={}",
                        id.peer,
                        block.counter_range,
                        counter_start
                    );
                    if counter_start > block.counter_range.0 {
                        // `external_vv` and `external_kv` are always updated together under lock;
                        // keep this invariant check debug-only so release flushes do not decompress
                        // or read from disk an old block that is immediately overwritten below.
                        debug_assert!(store.get(&id_bytes).is_some());
                    }
                    external_vv.insert(id.peer, block.counter_range.1);
                    let bytes = block.to_bytes(&self.arena);
                    store.set(&id_bytes, bytes.bytes);
                    Arc::make_mut(block).flushed = true;
                }
            }

            if inner.start_vv.is_empty() {
                assert_eq!(&*external_vv, vv);
            } else {
                #[cfg(debug_assertions)]
                {
                    // TODO: makes some assertions here?
                }
            }
            let meta = inner.flushed_meta.get_or_insert_with(Default::default);
            if meta.vv.as_ref() != Some(vv) {
                let vv_bytes = vv.encode();
                store.set(VV_KEY, vv_bytes.into());
                meta.vv = Some(vv.clone());
            }
            if meta.frontiers.as_ref() != Some(frontiers) {
                let frontiers_bytes = frontiers.encode();
                store.set(FRONTIERS_KEY, frontiers_bytes.into());
                meta.frontiers = Some(frontiers.clone());
            }
        }
    }
}

mod mut_inner_kv {
    //! Only this module contains the code that mutate the internal kv store
    //! All other modules should only read from the internal kv store

    use super::*;
    impl ChangeStore {
        /// This method is the **only place** that push a new change into the change store
        ///
        /// The new change either merges with the previous block or is put into a new block.
        /// This method only updates the internal kv store.
        pub fn insert_change(
            &self,
            change: Change,
            split_when_exceeds: bool,
            is_local: bool,
        ) -> Timestamp {
            self.insert_change_inner(change, split_when_exceeds, is_local, None, false)
                .1
        }

        pub(crate) fn insert_change_with_local_update(
            &self,
            change: Change,
        ) -> (Option<Vec<u8>>, Timestamp) {
            // Larger changes may be split into several wire blocks. A known-corrupt
            // store must also use the normal range export behavior.
            let encode_update = change.ops.len() <= 8 && self.corrupt_block_error().is_ok();
            self.insert_change_inner(change, true, true, None, encode_update)
        }

        pub(crate) fn insert_change_with_rollback(
            &self,
            change: Change,
            split_when_exceeds: bool,
            is_local: bool,
            rollback: &mut ChangeStoreRollback,
        ) -> Timestamp {
            self.insert_change_inner(change, split_when_exceeds, is_local, Some(rollback), false)
                .1
        }

        fn insert_change_inner(
            &self,
            mut change: Change,
            split_when_exceeds: bool,
            is_local: bool,
            mut rollback: Option<&mut ChangeStoreRollback>,
            encode_update: bool,
        ) -> (Option<Vec<u8>>, Timestamp) {
            self.record_change_in_root_history_names(&change);

            #[cfg(debug_assertions)]
            {
                let vv = self.external_vv.lock();
                assert!(vv.get(&change.id.peer).copied().unwrap_or(0) <= change.id.counter);
            }

            let s = info_span!("change_store insert_change", id = ?change.id);
            let _e = s.enter();
            let estimated_size = change.estimate_storage_size();
            if estimated_size > MAX_BLOCK_SIZE && split_when_exceeds {
                let stored_ts = self.split_change_then_insert(change, rollback.as_deref_mut());
                return (None, stored_ts);
            }

            // Keep a large scalar in its own block. Its payload is not
            // splittable, and the op count alone cannot bound block size.
            #[cfg(feature = "low-memory")]
            let estimated_size = if change.large_map_bytes() == 0 {
                estimated_size
            } else {
                // Mark it full. Statistics already charge the value's
                // actual bytes in ParsedBytesCache.
                estimated_size.max(MAX_BLOCK_SIZE)
            };

            let id = change.id;
            let mut inner = self.inner.lock();

            // try to merge with previous block
            if let Some((_id, block)) = inner.mem_parsed_kv.range_mut(..id).next_back() {
                if block.peer == change.id.peer {
                    if block.counter_range.1 == change.id.counter {
                        if let Some(rollback) = &mut rollback {
                            rollback.record_block_before_mutation(*_id, block);
                        }

                        match block.push_change(
                            change,
                            estimated_size,
                            if is_local {
                                // local change should try to merge with previous change when
                                // the timestamp interval <= the `merge_interval`
                                self.merge_interval
                                    .load(std::sync::atomic::Ordering::Acquire)
                            } else {
                                0
                            },
                            &self.arena,
                            encode_update,
                        ) {
                            Ok((update, stored_ts)) => {
                                drop(inner);
                                debug_assert!(self.get_change(id).is_some());
                                return (update, stored_ts);
                            }
                            Err(c) => change = c,
                        }
                    } else {
                        // `mem_parsed_kv` is a sparse cache of `external_kv` plus unflushed blocks.
                        // An earlier read may have cached an older block of this peer while newer
                        // blocks up to `change.id.counter` remain cold in `external_kv`. When the
                        // persisted frontier reaches `change.id.counter`, skip merging into the
                        // stale cached block and fall through to start a fresh block at `id`.
                        let persisted = self
                            .external_vv
                            .lock()
                            .get(&change.id.peer)
                            .copied()
                            .unwrap_or(0);
                        assert!(
                            block.counter_range.1 < change.id.counter
                                && persisted == change.id.counter,
                            "counter should be continuous: cached_end={}, persisted={}, incoming={}",
                            block.counter_range.1,
                            persisted,
                            change.id.counter,
                        );
                    }
                }
            }

            let stored_ts = change.timestamp;
            let update =
                encode_update.then(|| encode_single_change_fast_update(&change, &self.arena));
            inner
                .mem_parsed_kv
                .insert(id, Arc::new(ChangesBlock::new(change, estimated_size)));
            drop(inner);
            debug_assert!(self.get_change(id).is_some());
            (update, stored_ts)
        }

        pub fn get_change(&self, id: ID) -> Option<BlockChangeRef> {
            let block = self.get_parsed_block(id)?;
            Some(BlockChangeRef {
                // A caller's id can be below the block that was found for it.
                change_index: block.get_change_index_by_counter(id.counter).ok()?,
                block: block.clone(),
            })
        }

        /// Resolve `(lamport, timestamp)` for `id` without decoding block operations/values
        /// or caching cold blocks in `mem_parsed_kv`.
        pub(crate) fn get_lamport_and_timestamp_at(&self, id: ID) -> Option<(Lamport, Timestamp)> {
            if id.counter < 0 {
                return None;
            }
            let found = with_block_or_kv(
                &self.inner,
                &self.external_kv,
                id,
                |inner, block_id| {
                    let block = &inner.mem_parsed_kv[&block_id];
                    Some(match &block.content {
                        ChangesBlockContent::Changes(changes)
                        | ChangesBlockContent::Both(changes, _) => {
                            let idx = block.get_change_index_by_counter(id.counter).ok()?;
                            let c = changes.get(idx)?;
                            Ok((
                                c.lamport + (id.counter - c.id.counter) as Lamport,
                                c.timestamp,
                            ))
                        }
                        ChangesBlockContent::Bytes(bytes) => {
                            Err((block_id, bytes.bytes.clone(), bytes.header.get().cloned()))
                        }
                    })
                },
                |_, block_id, bytes| Some(Err((block_id, bytes, None))),
                || None,
            )?;
            match found {
                Ok(res) => Some(res),
                Err((block_id, bytes, header)) => {
                    match decode_lamport_and_timestamp_at(&bytes, id, header.as_deref()) {
                        Ok(res) => res,
                        Err(err) => {
                            let _ = self.record_parse_err(block_id, &err);
                            None
                        }
                    }
                }
            }
        }

        fn parse_block_for_lamport(
            &self,
            block_id: ID,
            block: &mut Arc<ChangesBlock>,
            lamport: Lamport,
        ) -> Option<BlockChangeRef> {
            if let Err(err) = block.ensure_changes(&self.arena) {
                let _ = self.record_parse_err(block_id, &err);
                return None;
            }
            let change_index = block.get_change_index_by_lamport_lte(lamport)?;
            Some(BlockChangeRef {
                change_index,
                block: block.clone(),
            })
        }

        /// Get the change with the given peer and lamport.
        ///
        /// If not found, return the change with the greatest lamport that is smaller than the given lamport.
        pub fn get_change_by_lamport_lte(&self, idlp: IdLp) -> Option<BlockChangeRef> {
            let try_definitive_mem = |inner: &mut ChangeStoreInner| {
                let (mem_hit, upper_bound) = inner.scan_mem_for_lamport(idlp);
                if let Some((block_id, _, _)) = mem_hit
                    .filter(|&(_, end, lp_end)| idlp.lamport < lp_end || upper_bound == Some(end))
                {
                    let block = inner.mem_parsed_kv.get_mut(&block_id).unwrap();
                    Ok(self.parse_block_for_lamport(block_id, block, idlp.lamport))
                } else {
                    Err((mem_hit, upper_bound))
                }
            };
            {
                let mut inner = self.inner.lock();
                if inner.retired {
                    return None;
                }
                if let Ok(ans) = try_definitive_mem(&mut inner) {
                    return ans;
                }
            }

            // Lock order: `external_kv` before `inner`.
            let kv_store = self.external_kv.lock();
            let mut inner = self.inner.lock();
            if inner.retired {
                return None;
            }
            let (mem_hit, upper_bound) = match try_definitive_mem(&mut inner) {
                Ok(ans) => return ans,
                Err(bounds) => bounds,
            };

            let lower_bound = mem_hit.map_or(0, |(_, end, _)| end);
            if upper_bound.is_none_or(|upper| lower_bound < upper) {
                let start_key = ID::new(idlp.peer, lower_bound).to_bytes();
                let end_key = ID::new(idlp.peer, upper_bound.unwrap_or(Counter::MAX)).to_bytes();
                let end_bound = if upper_bound.is_some() {
                    Bound::Excluded(end_key.as_slice())
                } else {
                    Bound::Included(end_key.as_slice())
                };
                for (key, bytes) in kv_store
                    .scan(Bound::Included(start_key.as_slice()), end_bound)
                    .rev()
                {
                    if key.len() != 12 {
                        continue;
                    }
                    let block_id = ID::from_bytes(&key);
                    let lamport_start = match decode_block_range(&bytes) {
                        Ok((_, (lp_start, _))) => lp_start,
                        Err(err) => {
                            let _ = self.record_parse_err(block_id, &err);
                            return None;
                        }
                    };
                    if lamport_start <= idlp.lamport {
                        let mut block = match ChangesBlock::from_bytes(bytes) {
                            Ok(block) => Arc::new(block),
                            Err(err) => {
                                let _ = self.record_parse_err(block_id, &err);
                                return None;
                            }
                        };
                        let ans =
                            self.parse_block_for_lamport(block_id, &mut block, idlp.lamport)?;
                        inner.mem_parsed_kv.insert(block_id, block);
                        return Some(ans);
                    }
                }
            }

            let (block_id, _, _) = mem_hit?;
            let block = inner.mem_parsed_kv.get_mut(&block_id).unwrap();
            self.parse_block_for_lamport(block_id, block, idlp.lamport)
        }

        fn split_change_then_insert(
            &self,
            change: Change,
            mut rollback: Option<&mut ChangeStoreRollback>,
        ) -> Timestamp {
            let original_len = change.atom_len();
            let mut last_stored_ts = change.timestamp;
            let mut new_change = Change {
                ops: RleVec::new(),
                deps: change.deps,
                id: change.id,
                lamport: change.lamport,
                timestamp: change.timestamp,
                commit_msg: change.commit_msg.clone(),
            };

            let mut total_len = 0;
            let mut estimated_size = new_change.estimate_storage_size();
            'outer: for mut op in change.ops.into_iter() {
                if op.estimate_storage_size() >= MAX_BLOCK_SIZE - estimated_size {
                    new_change = self._insert_splitted_change(
                        new_change,
                        &mut total_len,
                        &mut estimated_size,
                        &mut last_stored_ts,
                        rollback.as_deref_mut(),
                    );
                }

                while let Some(end) =
                    op.check_whether_slice_content_to_fit_in_size(MAX_BLOCK_SIZE - estimated_size)
                {
                    // The new op can take the rest of the room
                    let new = op.slice(0, end);
                    new_change.ops.push(new);
                    new_change = self._insert_splitted_change(
                        new_change,
                        &mut total_len,
                        &mut estimated_size,
                        &mut last_stored_ts,
                        rollback.as_deref_mut(),
                    );

                    if end < op.atom_len() {
                        op = op.slice(end, op.atom_len());
                    } else {
                        continue 'outer;
                    }
                }

                estimated_size += op.estimate_storage_size();
                if estimated_size > MAX_BLOCK_SIZE && !new_change.ops.is_empty() {
                    new_change = self._insert_splitted_change(
                        new_change,
                        &mut total_len,
                        &mut estimated_size,
                        &mut last_stored_ts,
                        rollback.as_deref_mut(),
                    );
                    new_change.ops.push(op);
                } else {
                    new_change.ops.push(op);
                }
            }

            if !new_change.ops.is_empty() {
                total_len += new_change.atom_len();
                last_stored_ts = self
                    .insert_change_inner(new_change, false, false, rollback, false)
                    .1;
            }

            assert_eq!(total_len, original_len);
            last_stored_ts
        }

        fn _insert_splitted_change(
            &self,
            new_change: Change,
            total_len: &mut usize,
            estimated_size: &mut usize,
            last_stored_ts: &mut Timestamp,
            rollback: Option<&mut ChangeStoreRollback>,
        ) -> Change {
            if new_change.atom_len() == 0 {
                return new_change;
            }

            let ctr_end = new_change.id.counter + new_change.atom_len() as Counter;
            let next_lamport = new_change.lamport + new_change.atom_len() as Lamport;
            *total_len += new_change.atom_len();
            let ans = Change {
                ops: RleVec::new(),
                deps: ID::new(new_change.id.peer, ctr_end - 1).into(),
                id: ID::new(new_change.id.peer, ctr_end),
                lamport: next_lamport,
                timestamp: new_change.timestamp,
                commit_msg: new_change.commit_msg.clone(),
            };

            *last_stored_ts = self
                .insert_change_inner(new_change, false, false, rollback, false)
                .1;
            *estimated_size = ans.estimate_storage_size();
            ans
        }

        /// A callback for [`SharedArena::set_creator_resolver`]: loads and parses the change
        /// block holding the op with the given ID, if the store has it. Parsing registers the
        /// parent link of every container the block's ops create.
        ///
        /// It holds weak references, so the arena (which this store refers to) does not keep
        /// the store alive.
        ///
        /// Locking: this is the only access to the store that does not hold the document's op
        /// log lock (it runs under the state lock, or under none while events are emitted), so
        /// it relies on the store's lock order (see [`ChangeStore`]). It takes the arena's lock
        /// after the store's, so the arena must call it without holding its own. See
        /// `context/arena-parent-links.md`.
        pub(crate) fn creator_resolver(
            &self,
        ) -> impl Fn(&SharedArena, ID) -> CreatorOp + Send + Sync + 'static {
            let inner = Arc::downgrade(&self.inner);
            let external_kv = Arc::downgrade(&self.external_kv);
            let parse_failures = self.parse_failures.clone();
            move |arena, id| {
                let (Some(inner), Some(external_kv)) = (inner.upgrade(), external_kv.upgrade())
                else {
                    // The op log is gone, and its history with it.
                    return CreatorOp::Absent;
                };
                match Self::load_parsed_block(&inner, &external_kv, arena, id) {
                    Ok(Some(_)) => CreatorOp::Loaded,
                    Ok(None) => CreatorOp::Absent,
                    // Answering "no such op" alone would report the container as deleted,
                    // and a panic here would unwind under the state lock (and trap the
                    // WASM instance). Record the block instead; see [`ParseFailures`].
                    Err((block_id, err)) => {
                        tracing::error!(
                            %block_id, %id, ?err,
                            "cannot parse change block; the document's history is corrupt"
                        );
                        parse_failures.record(block_id, &err);
                        CreatorOp::Corrupt
                    }
                }
            }
        }

        /// `Err` once a read of this store has hit a block it cannot decode or parse. See
        /// [`ParseFailures`].
        pub(crate) fn corrupt_block_error(&self) -> LoroResult<()> {
            match &*self.parse_failures.first.lock() {
                None => Ok(()),
                Some((block_id, err)) => Err(LoroError::DecodeError(
                    format!("cannot parse change block {block_id}: {err}").into_boxed_str(),
                )),
            }
        }

        pub(super) fn record_parse_err(&self, block_id: ID, err: &LoroError) -> LoroError {
            warn!(?block_id, ?err, "failed to parse change block");
            self.parse_failures.record_and_error(block_id, err)
        }

        fn get_parsed_block(&self, id: ID) -> Option<Arc<ChangesBlock>> {
            match Self::load_parsed_block(&self.inner, &self.external_kv, &self.arena, id) {
                Ok(block) => block,
                Err((block_id, err)) => {
                    let _ = self.record_parse_err(block_id, &err);
                    None
                }
            }
        }

        /// The parsed block holding `id`, `Ok(None)` if the store has no such block, or the ID
        /// of a block of `id`'s peer that cannot be decoded or parsed.
        fn load_parsed_block(
            inner: &Mutex<ChangeStoreInner>,
            external_kv: &Mutex<Box<dyn KvStore>>,
            arena: &SharedArena,
            id: ID,
        ) -> Result<Option<Arc<ChangesBlock>>, (ID, LoroError)> {
            with_block_or_kv(
                inner,
                external_kv,
                id,
                |inner, block_id| {
                    let block = inner.mem_parsed_kv.get_mut(&block_id).unwrap();
                    let parsed = block.ensure_changes(arena);
                    arena.mark_stats_dirty();
                    parsed
                        .map(|()| Some(block.clone()))
                        .map_err(|err| (block_id, err))
                },
                |inner, block_id, b_bytes| {
                    let block = ChangesBlock::from_bytes(b_bytes).map_err(|err| (block_id, err))?;
                    if block.counter_range.1 <= id.counter {
                        return Ok(None);
                    }
                    let mut block = Arc::new(block);
                    block.ensure_changes(arena).map_err(|err| (block_id, err))?;
                    inner.mem_parsed_kv.insert(block_id, block.clone());
                    // This runs without the op log lock (the creator resolver), so tell the
                    // document's statistics; see `crate::loro::DocStatsDirty`.
                    arena.mark_stats_dirty();
                    Ok(Some(block))
                },
                || Ok(None),
            )
        }

        /// Load all the blocks that overlap with the given ID range into `mem_parsed_kv`
        /// without parsing their op bodies.
        pub(super) fn load_blocks_in_range(
            &self,
            start: Bound<ID>,
            end: Bound<ID>,
            stop_on_error: bool,
        ) -> LoroResult<()> {
            // A range wholly in a single dirty block after the persisted
            // frontier cannot overlap any other block in the immutable table.
            // Keep the slow path for missing ranges and cold or shallow data.
            #[cfg(feature = "low-memory")]
            if let (Bound::Included(lo), Bound::Excluded(hi)) = (&start, &end) {
                if lo.peer == hi.peer && lo.counter >= 0 && lo.counter < hi.counter {
                    let inner = self.inner.lock();
                    if !inner.retired
                        && inner.start_vv.is_empty()
                        && inner
                            .cached_block_containing(*lo)
                            .is_some_and(|(_, b)| !b.flushed && b.counter_range.1 >= hi.counter)
                        && lo.counter >= self.external_vv.lock().get(&lo.peer).copied().unwrap_or(0)
                    {
                        return Ok(());
                    }
                }
            }
            let mut need_scan_backward = match start {
                // The forward scan already includes the only possible
                // block at or before this peer's first counter.
                Bound::Included(id) if id.counter == 0 => None,
                Bound::Included(id) => Some(id),
                Bound::Excluded(id) => Some(id.inc(1)),
                Bound::Unbounded => None,
            };

            let start = start.map(|id| id.to_bytes());
            let end = end.map(|id| id.to_bytes());
            let kv = self.external_kv.lock();
            let mut inner = self.inner.lock();
            let mut insert_kv_block = |id: ID, bytes: Bytes| -> LoroResult<()> {
                if inner.mem_parsed_kv.contains_key(&id) {
                    return Ok(());
                }
                match ChangesBlock::from_bytes(bytes) {
                    Ok(block) => {
                        inner.mem_parsed_kv.insert(id, Arc::new(block));
                        Ok(())
                    }
                    Err(err) => {
                        let err = self.record_parse_err(id, &err);
                        if stop_on_error {
                            Err(err)
                        } else {
                            Ok(())
                        }
                    }
                }
            };
            for (key, bytes) in kv
                .scan(
                    start.as_ref().map(|x| x.as_slice()),
                    end.as_ref().map(|x| x.as_slice()),
                )
                .filter(|(key, _)| key.len() == 12)
            {
                let id = ID::from_bytes(&key);
                if need_scan_backward == Some(id) {
                    need_scan_backward = None;
                }
                insert_kv_block(id, bytes)?;
            }

            if let Some(start_id) = need_scan_backward {
                if let Some((prev_id, prev_bytes)) = find_block_in_kv(&**kv, start_id) {
                    insert_kv_block(prev_id, prev_bytes)?;
                }
            }
            Ok(())
        }
    }
}

#[must_use]
#[derive(Clone, Debug)]
pub(crate) struct BatchDecodeInfo {
    pub vv: VersionVector,
    pub frontiers: Frontiers,
    pub next_lamport: Lamport,
    pub max_timestamp: Timestamp,
    pub start_version: Option<(VersionVector, Frontiers)>,
}

#[derive(Clone, Debug)]
pub struct BlockChangeRef {
    block: Arc<ChangesBlock>,
    change_index: usize,
}

impl Deref for BlockChangeRef {
    type Target = Change;
    fn deref(&self) -> &Change {
        &self.block.content.try_changes().unwrap()[self.change_index]
    }
}

impl BlockChangeRef {
    pub(crate) fn get_op_with_counter(&self, counter: Counter) -> Option<BlockOpRef> {
        if counter >= self.ctr_end() {
            return None;
        }

        let index = self.ops.search_atom_index(counter);
        Some(BlockOpRef {
            block: self.block.clone(),
            change_index: self.change_index,
            op_index: index,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BlockOpRef {
    pub block: Arc<ChangesBlock>,
    pub change_index: usize,
    pub op_index: usize,
}

impl Deref for BlockOpRef {
    type Target = Op;

    fn deref(&self) -> &Op {
        &self.block.content.try_changes().unwrap()[self.change_index].ops[self.op_index]
    }
}

impl BlockOpRef {
    pub fn lamport(&self) -> Lamport {
        let change = &self.block.content.try_changes().unwrap()[self.change_index];
        let op = &change.ops[self.op_index];
        (op.counter - change.id.counter) as Lamport + change.lamport
    }
}

impl ChangesBlock {
    /// Use the same accounting for resident blocks and temporary replay blocks.
    fn estimated_memory_bytes(&self) -> usize {
        let base = std::mem::size_of::<ChangesBlock>() + 64;
        let parsed_bytes = |changes: &Arc<Vec<Change>>| {
            self.parsed_bytes
                .get_or_compute(changes)
                .saturating_add(self.estimated_size)
        };
        let raw_bytes = |b: &ChangesBlockBytes| {
            b.bytes
                .len()
                .saturating_add(if b.header.get().is_some() { 128 } else { 0 })
        };
        let content_bytes = match &self.content {
            ChangesBlockContent::Changes(changes) => parsed_bytes(changes),
            ChangesBlockContent::Bytes(b) => raw_bytes(b),
            ChangesBlockContent::Both(changes, b) => {
                parsed_bytes(changes).saturating_add(raw_bytes(b))
            }
        };
        base.saturating_add(content_bytes)
    }

    /// A causal replay visits a peer in increasing counter order. Other
    /// callers can still seek backwards: the shortened range forces a miss.
    /// Trim only privately decoded blocks, never the resident store or a
    /// previous result. A window never goes back into the document store.
    #[cfg(feature = "low-memory")]
    fn retain_replay_window(self: &mut Arc<Self>, start: usize, share: usize) -> bool {
        use loro_common::HasLamportSpan;
        let Some(block) = Arc::get_mut(self) else {
            return false;
        };
        let ChangesBlockContent::Both(changes, _) = &mut block.content else {
            return false;
        };
        let Some(changes) = Arc::get_mut(changes) else {
            return false;
        };
        let mut remaining = share.saturating_sub(std::mem::size_of::<Self>() + 64);
        let mut end = start;
        for change in &changes[start..] {
            let bytes = ParsedBytesCache::change_bytes(change);
            if bytes > remaining {
                break;
            }
            remaining -= bytes;
            end += 1;
        }
        if end == start {
            return false;
        }
        let first = &changes[start];
        let last = &changes[end - 1];
        block.counter_range = (first.id.counter, last.ctr_end());
        block.lamport_range = (first.lamport, last.lamport_end());
        let mut window: Vec<_> = changes.drain(start..end).collect();
        // A tracker may hold a single insert past the end of the window.
        // Keeping the original backing buffers pins one full decoded slab
        // per window when replay visits the same encoded block repeatedly.
        use crate::{
            container::list::list_op::InnerListOp,
            op::{InnerContent, ValueSlice},
        };
        for change in &mut window {
            for op in change.ops.iter_mut() {
                match &mut op.content {
                    InnerContent::List(InnerListOp::InsertText { slice, .. }) => {
                        *slice = append_only_bytes::BytesSlice::from_bytes(slice.as_bytes());
                    }
                    InnerContent::List(InnerListOp::Insert { slice, .. }) if slice.len() > 1 => {
                        *slice = ValueSlice::new(slice.as_slice().to_vec());
                    }
                    _ => {}
                }
            }
        }
        // The raw bytes and header are gone. Parsed bytes include the detached payloads.
        block.estimated_size = 0;
        *block.content_mut() = ChangesBlockContent::Changes(Arc::new(window));
        true
    }

    /// Every caller keeps the block in `mem_parsed_kv`, so once the header is valid a
    /// small block is copied out of the KV block it was read from (`detach_small_kv_value`).
    fn from_bytes(bytes: Bytes) -> LoroResult<Self> {
        let len = bytes.len();
        let mut bytes = ChangesBlockBytes::new(bytes);
        bytes.ensure_header()?;
        let header = bytes
            .header
            .get()
            .expect("header should be initialized after ensure_header");
        let block_err = |msg: &'static str| LoroError::DecodeError(msg.into());
        let peer = header.peer;
        let counter_range = (
            header.counter,
            *header
                .counters
                .last()
                .ok_or_else(|| block_err("Decode block error: missing counters"))?,
        );
        // `header.lamports` only stores the start lamport of each change (n entries),
        // while `header.counters` has n + 1 entries ending with the block's end counter.
        // The block's exclusive end lamport is the last change's start lamport plus its len.
        let last_change_start = *header
            .counters
            .len()
            .checked_sub(2)
            .and_then(|i| header.counters.get(i))
            .ok_or_else(|| block_err("Decode block error: missing counters"))?;
        let last_change_len = counter_range.1 - last_change_start;
        let lamport_range = (
            *header
                .lamports
                .first()
                .ok_or_else(|| block_err("Decode block error: missing lamports"))?,
            header
                .lamports
                .last()
                .ok_or_else(|| block_err("Decode block error: missing lamports"))?
                .checked_add(last_change_len as Lamport)
                .ok_or_else(|| block_err("Decode block error: lamport overflow"))?,
        );
        // The decoded header owns its data, so it does not borrow the bytes being replaced.
        bytes.bytes = crate::utils::detach_small_kv_value(std::mem::take(&mut bytes.bytes));
        let content = ChangesBlockContent::Bytes(bytes);
        Ok(Self {
            peer,
            estimated_size: len,
            counter_range,
            lamport_range,
            flushed: true,
            content,
            parsed_extent: ArenaExtent::default(),
            parsed_bytes: ParsedBytesCache::default(),
        })
    }

    /// The only way to change `content`: clears the cached parsed-change bytes.
    fn content_mut(&mut self) -> &mut ChangesBlockContent {
        self.parsed_bytes.invalidate();
        &mut self.content
    }

    fn new(change: Change, estimated_size: usize) -> Self {
        let atom_len = change.atom_len();
        let counter_range = (change.id.counter, change.id.counter + atom_len as Counter);
        let lamport_range = (change.lamport, change.lamport + atom_len as Lamport);
        let peer = change.id.peer;
        let content = ChangesBlockContent::Changes(Arc::new(vec![change]));
        Self {
            peer,
            counter_range,
            lamport_range,
            estimated_size,
            content,
            flushed: false,
            parsed_extent: ArenaExtent::default(),
            parsed_bytes: ParsedBytesCache::default(),
        }
    }

    #[allow(clippy::result_large_err)]
    fn push_change(
        self: &mut Arc<Self>,
        mut change: Change,
        new_change_size: usize,
        merge_interval: i64,
        a: &SharedArena,
        encode_update: bool,
    ) -> Result<(Option<Vec<u8>>, Timestamp), Change> {
        if self.counter_range.1 != change.id.counter {
            return Err(change);
        }

        let atom_len = change.atom_len();
        let next_lamport = change.lamport + atom_len as Lamport;
        let next_counter = change.id.counter + atom_len as Counter;

        let is_full = new_change_size + self.estimated_size > MAX_BLOCK_SIZE;
        let this = Arc::make_mut(self);
        this.parsed_bytes.invalidate();
        let changes = this.content.changes_mut(a).unwrap();
        let changes = Arc::make_mut(changes);
        let (update, stored_ts) = match changes.last_mut() {
            Some(last)
                if last.can_merge_right(&change, merge_interval)
                    && (!is_full
                        || (change.ops.len() == 1
                            && last.ops.last().unwrap().is_mergable(&change.ops[0], &()))) =>
            {
                let stored_ts = last.timestamp;
                let start = (change.id.counter - last.id.counter) as usize;
                // A delete run can change direction when it coalesces across
                // the boundary. Encode its stored slice to retain the op bytes.
                let coalescing_delete =
                    matches!(
                        change.ops[0].content,
                        crate::op::InnerContent::List(
                            crate::container::list::list_op::InnerListOp::Delete(_)
                        )
                    ) && last.ops.last().unwrap().is_mergable(&change.ops[0], &());
                let before_merge = (encode_update && !coalescing_delete).then(|| {
                    change.timestamp = last.timestamp;
                    change.deps = Frontiers::from_id(change.id.inc(-1));
                    encode_single_change_fast_update(&change, a)
                });
                for op in change.ops.into_iter() {
                    let size = op.estimate_storage_size();
                    if !last.ops.push(op) {
                        this.estimated_size += size;
                    }
                }
                let update = if let Some(bytes) = before_merge {
                    debug_assert_eq!(
                        bytes,
                        encode_single_change_fast_update(&last.slice(start, start + atom_len), a)
                    );
                    Some(bytes)
                } else {
                    encode_update.then(|| {
                        encode_single_change_fast_update(&last.slice(start, start + atom_len), a)
                    })
                };
                (update, stored_ts)
            }
            _ => {
                if is_full {
                    return Err(change);
                } else {
                    this.estimated_size += new_change_size;
                    let stored_ts = change.timestamp;
                    let update =
                        encode_update.then(|| encode_single_change_fast_update(&change, a));
                    changes.push(change);
                    (update, stored_ts)
                }
            }
        };

        this.flushed = false;
        this.counter_range.1 = next_counter;
        this.lamport_range.1 = next_lamport;
        Ok((update, stored_ts))
    }

    fn to_bytes(self: &mut Arc<Self>, a: &SharedArena) -> ChangesBlockBytes {
        let bytes = match &self.content {
            ChangesBlockContent::Bytes(bytes) => return bytes.clone(),
            ChangesBlockContent::Both(_, bytes) => bytes.clone(),
            ChangesBlockContent::Changes(changes) => ChangesBlockBytes::serialize(changes, a),
        };
        let this = Arc::make_mut(self);
        *this.content_mut() = ChangesBlockContent::Bytes(bytes.clone());
        bytes
    }

    fn ensure_changes(self: &mut Arc<Self>, a: &SharedArena) -> LoroResult<()> {
        match &self.content {
            ChangesBlockContent::Changes(_) => Ok(()),
            ChangesBlockContent::Both(_, _) => Ok(()),
            ChangesBlockContent::Bytes(bytes) => {
                let changes = bytes.parse(a)?;
                let b = bytes.clone();
                let this = Arc::make_mut(self);
                *this.content_mut() = ChangesBlockContent::Both(Arc::new(changes), b);
                this.parsed_extent = a.extent();
                Ok(())
            }
        }
    }

    fn get_change_index_by_counter(&self, counter: Counter) -> Result<usize, usize> {
        search_change_by_counter(self.content.try_changes().unwrap(), counter)
    }

    fn get_change_index_by_lamport_lte(&self, lamport: Lamport) -> Option<usize> {
        let changes = self.content.try_changes().unwrap();
        let r = changes.binary_search_by(|c| {
            if c.lamport > lamport {
                Ordering::Greater
            } else if (c.lamport + c.content_len() as Lamport) <= lamport {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        });

        match r {
            Ok(found) => Some(found),
            Err(idx) => {
                if idx == 0 {
                    None
                } else {
                    Some(idx - 1)
                }
            }
        }
    }

    pub fn change_num(&self) -> usize {
        match &self.content {
            ChangesBlockContent::Changes(c) | ChangesBlockContent::Both(c, _) => c.len(),
            ChangesBlockContent::Bytes(b) => b.len_changes(),
        }
    }
}

impl ChangesBlockContent {
    // TODO: PERF: We can use Iter to replace Vec
    pub fn iter_dag_nodes(&self) -> Vec<AppDagNode> {
        match self {
            ChangesBlockContent::Changes(c) | ChangesBlockContent::Both(c, _) => {
                dag_nodes_from_changes(c)
            }
            ChangesBlockContent::Bytes(b) => {
                b.ensure_header().unwrap();
                dag_nodes_from_header(b.header.get().unwrap()).unwrap()
            }
        }
    }

    /// Note that this method will invalidate the stored bytes
    fn changes_mut(&mut self, a: &SharedArena) -> LoroResult<&mut Arc<Vec<Change>>> {
        match self {
            ChangesBlockContent::Changes(changes) => Ok(changes),
            ChangesBlockContent::Both(changes, _) => {
                *self = ChangesBlockContent::Changes(std::mem::take(changes));
                self.changes_mut(a)
            }
            ChangesBlockContent::Bytes(bytes) => {
                let changes = bytes.parse(a)?;
                *self = ChangesBlockContent::Changes(Arc::new(changes));
                self.changes_mut(a)
            }
        }
    }

    pub(crate) fn try_changes(&self) -> Option<&Vec<Change>> {
        match self {
            ChangesBlockContent::Changes(changes) | ChangesBlockContent::Both(changes, _) => {
                Some(changes)
            }
            ChangesBlockContent::Bytes(_) => None,
        }
    }
}

impl std::fmt::Debug for ChangesBlockContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChangesBlockContent::Changes(changes) => f
                .debug_tuple("ChangesBlockContent::Changes")
                .field(changes)
                .finish(),
            ChangesBlockContent::Bytes(_bytes) => {
                f.debug_tuple("ChangesBlockContent::Bytes").finish()
            }
            ChangesBlockContent::Both(changes, _bytes) => f
                .debug_tuple("ChangesBlockContent::Both")
                .field(changes)
                .finish(),
        }
    }
}

impl ChangesBlockBytes {
    fn new(bytes: Bytes) -> Self {
        Self {
            header: OnceCell::new(),
            bytes,
            body_verified: Arc::new(AtomicBool::new(false)),
        }
    }

    fn ensure_header(&self) -> LoroResult<()> {
        self.header
            .get_or_try_init(|| decode_header(&self.bytes).map(Arc::new))?;
        Ok(())
    }

    fn ensure_cids(&self) -> LoroResult<&[ContainerID]> {
        self.ensure_header()?;
        let header = self.header.get().unwrap();
        decode_cids_in_header(&self.bytes, header)
    }

    fn verify_body(&self, a: &SharedArena) -> LoroResult<()> {
        if self.body_verified.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        self.parse(a)?;
        Ok(())
    }

    fn parse(&self, a: &SharedArena) -> LoroResult<Vec<Change>> {
        #[cfg(all(test, feature = "low-memory"))]
        BLOCK_PARSES.with(|n| n.set(n.get() + 1));
        self.ensure_header()?;
        let ans: Vec<Change> = decode_block(&self.bytes, a, self.header.get().map(|h| h.as_ref()))?;
        for c in ans.iter() {
            // PERF: This can be made faster (low priority)
            register_container_and_parent_link(a, c)
        }
        self.body_verified.store(true, AtomicOrdering::Release);

        Ok(ans)
    }

    fn serialize(changes: &[Change], a: &SharedArena) -> Self {
        let (bytes, header) = encode_block_with_header(changes, a);
        Self {
            bytes: Bytes::from(bytes),
            header: OnceCell::with_value(Arc::new(header)),
            body_verified: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Length of the changes
    fn len_changes(&self) -> usize {
        self.ensure_header().unwrap();
        self.header.get().unwrap().n_changes
    }
}

#[cfg(test)]
mod test {
    use crate::cursor::PosType;
    use crate::tests::{exchange, peer};
    use crate::{
        loro::ExportMode, oplog::convert_change_to_remote, state::TreeParentId, ListHandler,
        LoroDoc, MovableListHandler, TextHandler, TreeHandler,
    };

    use super::*;

    fn parsed_bytes_recomputes() -> usize {
        PARSED_BYTES_RECOMPUTES.with(|n| n.get())
    }

    fn doc_from_snapshot(snapshot: &[u8]) -> LoroDoc {
        let doc = LoroDoc::new();
        doc.import(snapshot).unwrap();
        doc
    }

    fn doc_with_truncated_block(snapshot: &[u8], peer: PeerID) -> LoroDoc {
        let doc = doc_from_snapshot(snapshot);
        truncate_block(&doc.oplog().lock().change_store, ID::new(peer, 0));
        doc
    }

    fn encode_oplog_and_end(doc: &LoroDoc) -> (Bytes, Counter) {
        let oplog = doc.oplog().lock();
        let end = oplog.vv().get(&1).copied().unwrap();
        let bytes = oplog
            .change_store
            .encode_all(oplog.vv(), oplog.dag.frontiers());
        (bytes, end)
    }

    fn kv_only_store_with_truncated_first_block() -> (ChangeStore, Counter) {
        let (store, end, _) = kv_only_store_and_next_change();
        truncate_block(&store, ID::new(1, 0));
        (store, end)
    }

    fn assert_corrupt<T, E: std::fmt::Display>(res: Result<T, E>) {
        let err = res.err().expect("expected corrupt block error");
        assert!(
            err.to_string().contains("cannot parse change block"),
            "{err}"
        );
    }

    /// Statistics include the boxed payload of parsed ops, and only blocks whose
    /// content changed since the last statistics read are walked again.
    #[test]
    fn parsed_block_statistics_count_payloads_and_walk_only_changed_blocks() {
        let doc = peer(1);
        for i in 0..8 {
            doc.get_map("m")
                .insert("k", format!("{i:08}").repeat(8 * 1024).as_str())
                .unwrap();
            doc.commit_then_renew();
        }
        let first = doc.memory_stats();
        assert!(
            first.change_cache_bytes >= 8 * 64 * 1024,
            "the overwritten values held by parsed history ops must be counted: {}",
            first.change_cache_bytes
        );

        for peer in 2..=8u64 {
            doc.set_peer_id(peer).unwrap();
            doc.get_map("m").insert("p", peer as i64).unwrap();
            doc.commit_then_renew();
        }
        let first = doc.memory_stats();
        let before = parsed_bytes_recomputes();
        let again = doc.memory_stats();
        assert_eq!(
            parsed_bytes_recomputes(),
            before,
            "clean blocks reuse their sums"
        );
        assert_eq!(again.change_cache_bytes, first.change_cache_bytes);

        doc.get_map("m").insert("k", 1).unwrap();
        doc.commit_then_renew();
        let before = parsed_bytes_recomputes();
        let _ = doc.memory_stats();
        assert_eq!(
            parsed_bytes_recomputes() - before,
            1,
            "only the appended block"
        );
    }

    #[test]
    fn ordinary_export_preserves_warm_parsed_blocks_and_lazy_metadata() {
        let doc = LoroDoc::new_auto_commit();
        {
            let oplog = doc.oplog().lock();
            assert!(oplog.change_store.inner.lock().flushed_meta.is_none());
        }
        doc.get_text("t")
            .insert(0, "hello", PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        let oplog = doc.oplog().lock();
        let store = &oplog.change_store;
        let id = oplog.frontiers().iter().next().unwrap();
        let before = store.get_change(id).unwrap().block;
        let first = store.encode_all(oplog.vv(), oplog.frontiers());
        let after = store.get_change(id).unwrap().block;
        // Flushing may clone a dirty block; exporting it again must leave the
        // parsed representation in place, rather than detaching the tail.
        assert!(matches!(after.content, ChangesBlockContent::Both(..)));
        let second = store.encode_all(oplog.vv(), oplog.frontiers());
        assert!(Arc::ptr_eq(&after, &store.get_change(id).unwrap().block));
        assert_eq!(first, second);
        assert_eq!(before.counter_range, after.counter_range);
    }

    fn test_encode_decode(doc: LoroDoc) {
        doc.commit_then_renew();
        let oplog = doc.oplog().lock();
        let bytes = oplog
            .change_store
            .encode_all(oplog.vv(), oplog.dag.frontiers());
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(bytes.clone()).unwrap();
        assert_eq!(store.external_kv.lock().export_all(), bytes);
        let mut changes_parsed = Vec::new();
        let a = store.arena.clone();
        store.visit_all_changes(&mut |c| {
            changes_parsed.push(convert_change_to_remote(&a, c));
        });
        let mut changes = Vec::new();
        oplog.change_store.visit_all_changes(&mut |c| {
            changes.push(convert_change_to_remote(&oplog.arena, c));
        });
        assert_eq!(changes_parsed, changes);
    }

    #[test]
    fn identical_encoded_block_stays_lazy_and_dirty_cache_shadows_kv() {
        let source = peer(1);
        source.set_change_merge_interval(-1);
        for _ in 0..40 {
            let text = source.get_text("t");
            text.insert(text.len_unicode(), "abcd", PosType::Unicode)
                .unwrap();
            source.commit_then_renew();
        }
        let bytes = {
            let oplog = source.oplog().lock();
            oplog.change_store.encode_all(oplog.vv(), oplog.frontiers())
        };
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(bytes).unwrap();
        let (id, block_bytes) = store
            .external_kv
            .lock()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .find(|(key, _)| key.len() == 12)
            .map(|(key, bytes)| (ID::from_bytes(&key), bytes))
            .unwrap();
        assert!(!store.inner.lock().mem_parsed_kv.contains_key(&id));
        let before = store.arena.utf16_len();
        assert!(store
            .decode_update_block(block_bytes.clone(), &source.oplog_vv())
            .unwrap()
            .is_empty());
        assert_eq!(store.arena.utf16_len(), before);
        assert!(!store.inner.lock().mem_parsed_kv.contains_key(&id));

        let original = store.get_change(id).unwrap();
        let mut dirty = original.block.as_ref().clone();
        // Model an unflushed mutation. Its stale KV copy must not authorize a
        // shortcut, even if the imported bytes match that old copy exactly.
        let mut changes = dirty.content.try_changes().unwrap().clone();
        changes[0].deps = Frontiers::from_id(ID::new(9, 0));
        *dirty.content_mut() = ChangesBlockContent::Changes(Arc::new(changes));
        dirty.flushed = false;
        store.inner.lock().mem_parsed_kv.insert(id, Arc::new(dirty));
        assert!(!store.contains_encoded_block(id, &block_bytes));
        assert!(!store
            .decode_update_block(block_bytes, &source.oplog_vv())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn merged_cold_text_overlap_is_accepted_without_parsing_the_known_block() {
        let history = peer(1);
        history.set_change_merge_interval(-1);
        for i in 0..40 {
            history.get_text("t").insert_unicode(i * 2, "a😀").unwrap();
            history.commit_then_renew();
        }
        let target = doc_from_snapshot(&history.export(ExportMode::Snapshot).unwrap());

        let merged = peer(1);
        merged
            .get_text("t")
            .insert_unicode(0, &("a😀".repeat(40) + "Z"))
            .unwrap();
        merged.commit_then_renew();
        {
            let incoming = merged.oplog().lock();
            let change = (*incoming.get_change_at(ID::new(1, 0)).unwrap()).clone();
            let local = target.oplog().lock();
            // cfg(test) loads the frontier block at snapshot import; explicitly
            // clear that cache to exercise the real cold-block comparison.
            local.change_store.inner.lock().mem_parsed_kv.clear();
            let id = ID::new(1, 0);
            let bytes = local.change_store.unparsed_block_bytes(id).unwrap();
            assert_ne!(
                bytes.as_ref(),
                block_encode::encode_block(std::slice::from_ref(&change), &incoming.arena)
            );
            let suffix = local
                .check_and_trim_known_part_in_arena(
                    vec![change],
                    crate::oplog::known_history::ImportedValues::Exact,
                    &incoming.arena,
                )
                .unwrap();
            assert_eq!(suffix.len(), 1);
            assert_eq!(suffix[0].id, ID::new(1, 80));
            // A general comparison would have populated the parsed cache.
            assert!(local.change_store.unparsed_block_bytes(id).is_some());
        }
        target
            .import(&merged.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        assert_eq!(target.get_deep_value(), merged.get_deep_value());
        assert_eq!(target.oplog_vv(), merged.oplog_vv());
    }

    #[test]
    fn repeated_snapshot_updates_allocate_only_the_new_text_and_list_values() {
        let source = peer(1);
        source.set_change_merge_interval(-1);
        for i in 0..40 {
            let text = source.get_text("t");
            text.insert(text.len_unicode(), "wörld 😀", PosType::Unicode)
                .unwrap();
            source.get_list("l").push(i).unwrap();
            source.commit_then_renew();
        }
        let target = doc_from_snapshot(&source.export(ExportMode::Snapshot).unwrap());
        // Once local history is parsed, repeated snapshots must not allocate
        // another copy of any known strings, even with Unicode. List values
        // have no shared store: ops own them.
        target
            .oplog()
            .lock()
            .change_store
            .visit_all_changes(&mut |_| {});
        let text_before = target.oplog().lock().arena.utf16_len();
        for i in 0..4 {
            let text = source.get_text("t");
            text.insert(text.len_unicode(), "Z", PosType::Unicode)
                .unwrap();
            source.get_list("l").push(100 + i).unwrap();
            source.commit_then_renew();
            target
                .import(&source.export(ExportMode::Snapshot).unwrap())
                .unwrap();
            assert_eq!(
                target.oplog().lock().arena.utf16_len(),
                text_before + i as usize + 1
            );
        }
        assert_eq!(target.get_deep_value(), source.get_deep_value());
    }

    #[test]
    fn decoded_block_lamport_range_matches_counter_range() {
        // Regression test for a checkout hang after snapshot import.
        // `ChangesBlock::from_bytes` used the start lamport of the block's last
        // change as the block's end lamport, producing degenerate lamport
        // ranges (empty for single-change blocks). The binary search in
        // `get_change_by_lamport_lte` then misclassified the block containing
        // the target lamport and looped forever.
        let doc = peer(1);
        // One big commit that splits into many blocks, with enough ops that
        // lamport lookups engage the binary search path
        // (lamport gap > MAX_BLOCK_SIZE * 8).
        for i in 0..100 {
            let text = doc.get_text(format!("t{i}").as_str());
            text.insert(0, &"x".repeat(30), PosType::Unicode).unwrap();
        }
        doc.commit_then_renew();

        let (bytes, end_counter) = encode_oplog_and_end(&doc);

        let store = ChangeStore::new_for_test();
        let _ = store.import_all(bytes).unwrap();
        // Parse every block out of the external kv store
        let mut c = 0;
        while c < end_counter {
            let change = store.get_change(ID::new(1, c)).unwrap();
            c = change.id.counter + change.atom_len() as Counter;
        }

        {
            let inner = store.inner.lock();
            assert!(
                inner.mem_parsed_kv.len() > 1,
                "the change should be split into multiple blocks"
            );
            for (id, block) in inner.mem_parsed_kv.iter() {
                // Single-peer linear history: lamport == counter for every op
                assert_eq!(id.counter, block.counter_range.0);
                assert_eq!(block.lamport_range.0 as Counter, block.counter_range.0);
                assert_eq!(block.lamport_range.1 as Counter, block.counter_range.1);
            }
        }

        for l in (0..end_counter as Lamport).step_by(7) {
            let change = store.get_change_by_lamport_lte(IdLp::new(1, l)).unwrap();
            assert!(change.lamport <= l);
            assert!(l < change.lamport + change.atom_len() as Lamport);
        }
    }

    /// Peer 1 history split into many blocks, encoded into a fresh store's KV only
    /// (nothing parsed into `mem_parsed_kv`), plus the change that comes next.
    fn kv_only_store_and_next_change() -> (ChangeStore, Counter, Change) {
        let doc = peer(1);
        for i in 0..100 {
            let text = doc.get_text(format!("t{i}").as_str());
            text.insert(0, &"x".repeat(30), PosType::Unicode).unwrap();
            doc.commit_then_renew();
        }
        let (bytes, end) = encode_oplog_and_end(&doc);
        doc.get_text("t0").insert(0, "y", PosType::Unicode).unwrap();
        doc.commit_then_renew();
        let next = {
            let oplog = doc.oplog().lock();
            let change = oplog.get_change_at(ID::new(1, end)).unwrap();
            (*change).clone()
        };
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(bytes).unwrap();
        // Test builds of `import_all` parse each peer's last block; release builds do not.
        store.inner.lock().mem_parsed_kv.clear();
        (store, end, next)
    }

    #[test]
    fn lamport_lookup_reads_kv_only_blocks() {
        // Regression: `decode_block_range` read a version varint the block encoding
        // does not have, shifting every field. KV-only blocks that did not start at
        // counter 0 were skipped and block `0@P` got its lamport length as its start.
        let (store, end, _) = kv_only_store_and_next_change();
        for l in (0..end as Lamport).step_by(13) {
            store.inner.lock().mem_parsed_kv.clear();
            let change = store
                .get_change_by_lamport_lte(IdLp::new(1, l))
                .unwrap_or_else(|| panic!("lamport {l} should be found"));
            assert!(change.lamport <= l);
            assert!(l < change.lamport + change.atom_len() as Lamport);
        }
    }

    #[test]
    fn rollback_drops_only_blocks_parsed_after_the_checkpoint() {
        // A failed import must not keep blocks it parsed (they may refer to what the arena
        // rollback drops), but the blocks parsed before it are still valid, and reparsing them
        // after every failed import would cost a full history pass.
        let (store, end, _) = kv_only_store_and_next_change();
        let is_parsed = |id: ID| {
            let inner = store.inner.lock();
            let (_, block) = inner.mem_parsed_kv.range(..=id).next_back().unwrap();
            matches!(block.content, ChangesBlockContent::Both(..))
        };
        let early = ID::new(1, 0);
        let late = ID::new(1, end - 1);
        store.get_change(early).unwrap();
        let checkpoint = store.arena.checkpoint_for_rollback();
        // Something the failed import registered.
        store.arena.register_container(&ContainerID::new_root(
            "new",
            loro_common::ContainerType::Map,
        ));
        store.get_change(late).unwrap();
        assert!(is_parsed(early) && is_parsed(late));
        store.rollback_arena(checkpoint);
        assert!(is_parsed(early));
        assert!(!is_parsed(late));
        assert!(store.get_change(late).is_some());
    }

    #[test]
    fn a_retired_store_resolves_nothing() {
        // A resolver that reached the store before a failed snapshot import replaced it
        // must not register containers of the discarded history.
        let (store, _, _) = kv_only_store_and_next_change();
        let resolve = store.creator_resolver();
        let checkpoint = store.arena.checkpoint_for_rollback();
        assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Loaded);
        store.retire(checkpoint);
        assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Absent);
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
    }

    /// Truncates the stored bytes of the block holding `id`: its header still names the
    /// counter range, but the body no longer parses.
    fn truncate_block(store: &ChangeStore, id: ID) {
        let mut kv = store.external_kv.lock();
        let (key, bytes) = kv
            .scan(Bound::Unbounded, Bound::Included(&id.to_bytes()))
            .rfind(|(key, _)| key.len() == 12)
            .unwrap();
        assert_eq!(ID::from_bytes(&key).peer, id.peer);
        kv.set(&key, bytes.slice(..bytes.len() / 2));
        drop(kv);
        store.inner.lock().mem_parsed_kv.clear();
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn unflushed_range_does_not_pull_in_the_previous_block() {
        let (store, end, next) = kv_only_store_and_next_change();
        store.insert_change(next, true, false);
        let fresh = IdSpan::new(1, end, end + 1);
        assert_eq!(store.try_iter_changes(fresh).unwrap().count(), 1);
        assert_eq!(store.inner.lock().mem_parsed_kv.len(), 1);
        // A range reaching back into persisted history still has to
        // retrieve the preceding block, including validation of its data.
        let both = IdSpan::new(1, end - 1, end + 1);
        assert_eq!(store.try_iter_changes(both).unwrap().count(), 2);
        assert!(store.inner.lock().mem_parsed_kv.len() > 1);
        truncate_block(&store, ID::new(1, 0));
        assert_corrupt(store.try_iter_changes(IdSpan::new(1, 0, end + 1)));
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn replay_reader_evicts_by_recency_and_skips_oversized_blocks() {
        let source = peer(1);
        for id in 1..=4 {
            source.set_peer_id(id).unwrap();
            let value = if id == 4 {
                "x".repeat(65536)
            } else {
                id.to_string()
            };
            source.get_map("m").insert("key", value).unwrap();
            source.commit_then_renew();
        }
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(encode_oplog_and_end(&source).0).unwrap();
        store.inner.lock().mem_parsed_kv.clear();
        let id = |peer| ID::new(peer, 0);
        let sizes = [1, 2, 3].map(|p| {
            store.replay_reader()(id(p))
                .unwrap()
                .block
                .estimated_memory_bytes()
        });
        let budget = sizes[0] + sizes[1].max(sizes[2]);
        let mut read = store.replay_reader_with_budget(budget);
        let first = Arc::downgrade(&read(id(1)).unwrap().block);
        let second = Arc::downgrade(&read(id(2)).unwrap().block);
        assert!(Arc::ptr_eq(
            &first.upgrade().unwrap(),
            &read(id(1)).unwrap().block
        ));
        let third = Arc::downgrade(&read(id(3)).unwrap().block);
        assert!(second.upgrade().is_none());
        let large = Arc::downgrade(&read(id(4)).unwrap().block);
        assert!(large.upgrade().is_none());
        assert!(first.upgrade().is_some() && third.upgrade().is_some());
        drop(read);
        assert!(first.upgrade().is_none() && third.upgrade().is_none());
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
    }

    #[cfg(feature = "low-memory")]
    fn stored_block_count(store: &ChangeStore) -> usize {
        store
            .external_kv
            .lock()
            .scan(Bound::Unbounded, Bound::Unbounded)
            .filter(|(key, _)| key.len() == 12)
            .count()
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn interleaved_replay_decodes_each_cold_block_once() {
        let a = peer(1);
        let b = peer(2);
        let ta = a.get_text("body");
        let tb = b.get_text("body");
        for _ in 0..128 {
            ta.insert_unicode(ta.len_unicode(), "a").unwrap();
            tb.insert_unicode(tb.len_unicode(), "b").unwrap();
            a.commit_then_renew();
            b.commit_then_renew();
            exchange(&a, &b);
        }
        let doc = LoroDoc::from_snapshot(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
        let oplog = doc.oplog().lock();
        let store = oplog.change_store();
        store.inner.lock().mem_parsed_kv.clear();
        let blocks = stored_block_count(store);
        // Feed the alternating causal order directly to the reader. Other
        // checkout work can warm blocks before replay in debug builds.
        let before = BLOCK_PARSES.with(|n| n.get());
        let mut read = store.replay_reader();
        for counter in 0..128 {
            for peer in [1, 2] {
                let id = ID::new(peer, counter);
                assert_eq!(read(id).unwrap().id, id);
            }
        }
        assert!(blocks > 2 && blocks < 256);
        assert_eq!(BLOCK_PARSES.with(|n| n.get()) - before, blocks);
        assert!(store.inner.lock().mem_parsed_kv.is_empty());
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn map_checkout_reads_cold_winners_in_block_order() {
        for count in [1usize, 100] {
            let doc = peer(1);
            let maps: Vec<_> = (0..count).map(|n| doc.get_map(format!("m{n}"))).collect();
            let keys = 2000;
            for i in 0..keys {
                maps[i % count].insert(&i.to_string(), i as i64).unwrap();
                doc.commit_then_renew();
            }
            let early = doc.state_frontiers();
            for i in 0..keys {
                maps[i % count]
                    .insert(&i.to_string(), (i + keys) as i64)
                    .unwrap();
                doc.commit_then_renew();
            }
            let reopened =
                LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot).unwrap()).unwrap();
            let blocks = {
                let oplog = reopened.oplog().lock();
                let store = oplog.change_store();
                store.inner.lock().mem_parsed_kv.clear();
                stored_block_count(store)
            };
            let before = BLOCK_PARSES.with(|n| n.get());
            reopened.checkout(&early).unwrap();
            let parses = BLOCK_PARSES.with(|n| n.get()) - before;
            // Includes index construction, causal replay and endpoint lookups.
            assert!(
                blocks > 2 && parses <= blocks * 4,
                "{parses} parses for {blocks} blocks"
            );
            let reopened_maps: Vec<_> = (0..count)
                .map(|n| reopened.get_map(format!("m{n}")))
                .collect();
            for i in 0..keys {
                assert_eq!(
                    reopened_maps[i % count].get(&i.to_string()),
                    Some((i as i64).into())
                );
            }
        }
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn interleaved_replay_shares_budget_across_many_peers() {
        // A small budget reproduces the release-build pressure with the
        // 128-byte blocks used in unit tests. Each commit spans two IDs.
        for peers in [24, 40, 64] {
            let doc = peer(1);
            let text = doc.get_text("body");
            let rounds = 32;
            for _ in 0..rounds {
                for p in 1..=peers {
                    doc.set_peer_id(p).unwrap();
                    text.push_str("a🦊").unwrap();
                    doc.commit_then_renew();
                }
            }
            let store = ChangeStore::new_for_test();
            let _ = store.import_all(encode_oplog_and_end(&doc).0).unwrap();
            store.inner.lock().mem_parsed_kv.clear();
            let first = store.replay_reader()(ID::new(1, 0)).unwrap();
            let budget = first.block.estimated_memory_bytes() * 16;
            let blocks = stored_block_count(&store);
            let before = BLOCK_PARSES.with(|n| n.get());
            let mut read = store.replay_reader_with_budget(budget);
            for i in 0..rounds {
                for p in 1..=peers {
                    let c = read(ID::new(p, 2 * i + 1)).unwrap();
                    assert_eq!(c.id, ID::new(p, 2 * i));
                    assert_eq!(c.lamport, (i as u64 * peers + p - 1) as u32 * 2);
                    assert!(c.get_op_with_counter(2 * i + 1).is_some());
                }
            }
            let parses = BLOCK_PARSES.with(|n| n.get()) - before;

            assert!(
                parses <= blocks * 6,
                "{peers} peers: {parses} parses for {blocks} blocks"
            );
            // Random queries (e.g. map winners) may seek behind the window.
            assert_eq!(read(ID::new(1, 0)).unwrap().id, first.id);
            assert_eq!(read(ID::new(1, 1)).unwrap().ctr_end(), first.ctr_end());
            assert!(store.inner.lock().mem_parsed_kv.is_empty());
        }
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn replay_window_detaches_insert_buffers_and_preserves_positions() {
        use crate::{container::list::list_op::InnerListOp, op::InnerContent};

        let doc = peer(1);
        let text = doc.get_text("body");
        let list = doc.get_list("rows");
        for _ in 0..4 {
            for p in [1, 2] {
                doc.set_peer_id(p).unwrap();
                text.push_str("🦊x").unwrap();
                list.push("a").unwrap();
                list.push("b").unwrap();
                doc.commit_then_renew();
            }
        }
        let store = ChangeStore::new_for_test();
        let _ = store.import_all(encode_oplog_and_end(&doc).0).unwrap();
        store.inner.lock().mem_parsed_kv.clear();
        let mut block = store.get_block_that_contains(ID::new(1, 5)).unwrap();
        block.ensure_changes(&store.arena).unwrap();
        let i = block.get_change_index_by_counter(5).unwrap();
        let original = block.content.try_changes().unwrap()[i].clone();
        let limit =
            std::mem::size_of::<ChangesBlock>() + 64 + ParsedBytesCache::change_bytes(&original);
        let shared = block.clone();
        assert!(!block.retain_replay_window(i, limit));
        drop(shared);
        assert!(block.retain_replay_window(i, limit));
        assert_eq!(block.counter_range, (4, 8));
        assert_eq!(block.lamport_range, (8, 12));
        assert!(block.estimated_memory_bytes() <= limit);
        let kept = &block.content.try_changes().unwrap()[0];
        assert_eq!(kept.id, original.id);
        assert_eq!(kept.deps, original.deps);
        assert_eq!(kept.ops.len(), 2);
        let inserts = |c: &Change| {
            let InnerContent::List(InnerListOp::InsertText { slice: text, .. }) = &c.ops[0].content
            else {
                panic!()
            };
            let InnerContent::List(InnerListOp::Insert { slice: list, .. }) = &c.ops[1].content
            else {
                panic!()
            };
            (text.clone(), list.clone())
        };
        let (t, l) = inserts(kept);
        let (old_t, old_l) = inserts(&original);
        assert_eq!(t, old_t);
        assert_eq!(l, old_l);
        assert_ne!(t.as_bytes().as_ptr(), old_t.as_bytes().as_ptr());
        assert_ne!(l.as_slice().as_ptr(), old_l.as_slice().as_ptr());
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn replay_reader_drops_cold_blocks_and_records_parse_errors() {
        let (store, end, _) = kv_only_store_and_next_change();
        {
            let full = store
                .try_iter_change_headers(IdSpan::new(1, 0, end))
                .unwrap();
            let partial = store.try_iter_change_headers(IdSpan::new(1, 1, 2)).unwrap();
            assert_eq!(partial, full[..1]);
            assert!(store.inner.lock().mem_parsed_kv.is_empty());
            let mut read = store.replay_reader();
            let first = read(ID::new(1, 0)).unwrap();
            let same = read(ID::new(1, 1)).unwrap();
            assert!(Arc::ptr_eq(&first.block, &same.block));
            let weak = Arc::downgrade(&first.block);
            let next = first.block.counter_range.1;
            assert!(next < end);
            drop((first, same));
            assert!(read(ID::new(1, next)).is_some());
            assert!(weak.upgrade().is_none());
            for counter in (0..end).rev().step_by(17) {
                let change = read(ID::new(1, counter)).unwrap();
                assert!(change.id.counter <= counter && counter < change.ctr_end());
            }
            assert!(read(ID::new(2, 0)).is_none());
            assert!(store.inner.lock().mem_parsed_kv.is_empty());
            store.corrupt_block_error().unwrap();
        }
        let id = ID::new(1, 0);
        truncate_block(&store, id);
        assert!(store.replay_reader()(id).is_none());
        assert_corrupt(store.corrupt_block_error());
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn streamed_index_matches_history_order_and_keeps_only_resident_changes() {
        let source = peer(7);
        for peer_id in [7, 11, 3] {
            source.set_peer_id(peer_id).unwrap();
            for i in 0..8 {
                source
                    .get_map("values")
                    .insert(&format!("key{i}"), peer_id.to_string().repeat(6000))
                    .unwrap();
                source.commit_then_renew();
            }
        }
        let target = LoroDoc::new_auto_commit();
        target
            .import(&source.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        target.set_peer_id(5).unwrap();
        target.get_map("values").insert("other", 5).unwrap();
        target.commit_then_renew();
        let oplog = target.oplog().lock();
        let store = &oplog.change_store;
        assert!(store.get_change(ID::new(3, 2)).is_some());
        let before = store.inner.lock().mem_parsed_kv.len();
        let mut indexed = Vec::new();
        store.index_all_changes(&mut |c| indexed.push((c.id, c.ctr_end())));
        assert_eq!(before, store.inner.lock().mem_parsed_kv.len());
        assert!(store.may_have_unparsed_bodies());
        let mut expected = Vec::new();
        store.visit_all_changes(&mut |c| expected.push((c.id, c.ctr_end())));
        assert_eq!(indexed, expected);
        assert_eq!(indexed.len(), 25);
        truncate_block(store, ID::new(7, 3));
        store.index_all_changes(&mut |_| {});
        assert_corrupt(store.corrupt_block_error());
    }

    #[cfg(feature = "low-memory")]
    #[test]
    fn cold_spans_project_only_overlapping_ops_and_do_not_pin_history() {
        let source = peer(1);
        for i in 0..48 {
            source
                .get_text(format!("t{i}").as_str())
                .insert_unicode(0, &"x".repeat(512))
                .unwrap();
        }
        source.commit_then_renew();
        let snapshot = source.export(ExportMode::Snapshot).unwrap();
        let target = LoroDoc::from_snapshot_source(Arc::new(Bytes::from(snapshot))).unwrap();
        let oplog = target.oplog().lock();
        let store = &oplog.change_store;
        let before = store.inner.lock().mem_parsed_kv.len();
        // Start/end inside two different ops, across multiple blocks.
        let span = IdSpan::new(1, 512 + 51, 512 * 44 + 1);
        let mut found = FxHashSet::default();
        assert_eq!(
            store.collect_cold_span(span, &mut found).unwrap(),
            IdSpan::new(1, span.counter.end, span.counter.end)
        );
        assert_eq!(found.len(), 44);
        assert_eq!(store.inner.lock().mem_parsed_kv.len(), before);
        assert_eq!(store.inner.lock().scans.as_ref().unwrap().spans.len(), 1);
        assert_eq!(
            oplog
                .try_containers_in_spans(std::iter::once(span))
                .unwrap(),
            found
        );
        assert_eq!(store.inner.lock().scans.as_ref().unwrap().spans.len(), 1);

        for s in [
            IdSpan::new(1, 2000, 1000),
            IdSpan::new(1, 512 * 48, 512 * 48 + 8),
        ] {
            assert_eq!(
                store
                    .collect_cold_span(s, &mut FxHashSet::default())
                    .unwrap(),
                s
            );
        }
        let mut extended = FxHashSet::default();
        store
            .collect_cold_span(IdSpan::new(1, span.counter.start, 512 * 47), &mut extended)
            .unwrap();
        assert_eq!(extended.len(), 46);
        assert!(extended.is_superset(&found));
        assert_eq!(store.inner.lock().scans.as_ref().unwrap().entries, 46);
        let suffix = store
            .collect_cold_span(IdSpan::new(1, 51, 512 * 48 + 8), &mut FxHashSet::default())
            .unwrap();
        assert_eq!(suffix, IdSpan::new(1, 512 * 48, 512 * 48 + 8));
        let mut expected = FxHashSet::default();
        for change in store.try_iter_changes(span).unwrap() {
            for op in change.ops.iter() {
                if op.ctr_last() >= span.counter.start && op.counter < span.counter.end {
                    expected.insert(op.container);
                }
            }
        }
        assert_eq!(found, expected);
        store.compact_parsed_blocks();
        assert!(store.inner.lock().scans.is_none());
        let mut second = FxHashSet::default();
        assert_eq!(
            store.collect_cold_span(span, &mut second).unwrap(),
            IdSpan::new(1, span.counter.end, span.counter.end)
        );
        assert_eq!(second, found);

        // Even an identical span must be checked after a KV mutation.
        truncate_block(store, ID::new(1, 512 * 20));
        let mut failed = FxHashSet::default();
        assert_corrupt(store.collect_cold_span(span, &mut failed));
        assert!(failed.is_empty());
        assert!(store.inner.lock().scans.is_none());
        assert_corrupt(store.corrupt_block_error());
    }

    #[test]
    fn legacy_block_iteration_skips_only_the_broken_block() {
        for position in 0..3 {
            let (store, end, _) = kv_only_store_and_next_change();
            let ids: Vec<_> = store
                .external_kv
                .lock()
                .scan(Bound::Unbounded, Bound::Unbounded)
                .filter(|(key, _)| key.len() == 12)
                .map(|(key, _)| ID::from_bytes(&key))
                .collect();
            assert!(ids.len() >= 3);
            let broken = ids[match position {
                0 => 0,
                1 => ids.len() / 2,
                _ => ids.len() - 1,
            }];
            truncate_block(&store, broken);
            let span = IdSpan::new(1, 0, end);
            let blocks = store.iter_blocks(span);
            assert_eq!(blocks.len(), ids.len() - 1, "position={position}");
            assert!(blocks
                .iter()
                .all(|(block, _, _)| block.counter_range.0 != broken.counter));
            assert_corrupt(store.corrupt_block_error());
            // The legacy iterator also yields the healthy portions, without bounds asserts.
            assert!(store.iter_changes(span).count() > 0);
            assert_corrupt(store.try_iter_blocks(span));
        }
    }

    #[test]
    fn body_validation_stays_lazy_after_header_reads_and_can_be_reset_by_rollback() {
        let (store, end, _) = kv_only_store_and_next_change();
        assert!(store.may_have_unparsed_bodies());
        assert!(store.get_dag_nodes_that_contains(ID::new(1, 0)).is_some());
        assert!(store.may_have_unparsed_bodies());
        let arena = store.arena.checkpoint_for_rollback();
        store.visit_all_changes(&mut |_| {});
        assert!(!store.may_have_unparsed_bodies());
        store.rollback_arena(arena);
        assert!(store.may_have_unparsed_bodies());
        assert!(store.get_change(ID::new(1, end - 1)).is_some());
        store.visit_all_changes(&mut |_| {});
        assert!(!store.may_have_unparsed_bodies());
    }

    #[test]
    fn the_creator_resolver_reports_an_unparsable_block_instead_of_panicking() {
        let (store, _) = kv_only_store_with_truncated_first_block();
        let resolve = store.creator_resolver();
        assert!(store.corrupt_block_error().is_ok());
        assert_eq!(resolve(&store.arena, ID::new(1, 0)), CreatorOp::Corrupt);
        let err = store.corrupt_block_error().unwrap_err();
        assert!(
            matches!(&err, LoroError::DecodeError(msg) if msg.contains("cannot parse change block")),
            "{err}"
        );
    }

    #[test]
    fn every_reader_records_an_unparsable_block() {
        let (store, end) = kv_only_store_with_truncated_first_block();
        // Readers of the other blocks do not record anything.
        assert!(store.get_change(ID::new(1, end - 1)).is_some());
        assert!(store.corrupt_block_error().is_ok());
        assert!(store.get_change(ID::new(1, 0)).is_none());
        assert!(store.corrupt_block_error().is_err());

        let (store, _) = kv_only_store_with_truncated_first_block();
        let mut visited = 0;
        store.visit_all_changes(&mut |_| visited += 1);
        assert!(visited > 0);
        assert!(store.corrupt_block_error().is_err());

        let (store, _) = kv_only_store_with_truncated_first_block();
        assert!(store.get_change_by_lamport_lte(IdLp::new(1, 0)).is_none());
        assert!(store.corrupt_block_error().is_err());
    }

    /// A doc loaded from a snapshot whose history holds the metadata of a tree node that was
    /// created under a deleted parent: only the change that created the node knows the
    /// container (loro-dev/loro#1158), and that change is in a block that is not parsed at
    /// load. Returns the snapshot, the metadata id, and the peer that created the node.
    fn snapshot_with_a_container_only_the_history_knows() -> (Vec<u8>, ContainerID, PeerID) {
        let a = peer(1);
        let tree = a.get_tree("tree");
        let parent = tree.create(TreeParentId::Root).unwrap();
        a.commit_then_renew();
        let b = a.fork();
        b.set_peer_id(2).unwrap();
        let child = b
            .get_tree("tree")
            .create(TreeParentId::Node(parent))
            .unwrap();
        b.commit_then_renew();
        // Test builds parse each peer's last block at load, so push the create out of it.
        for _ in 0..60 {
            b.get_text("filler")
                .insert(0, &"x".repeat(30), PosType::Unicode)
                .unwrap();
            b.commit_then_renew();
        }
        tree.delete(parent).unwrap();
        a.commit_then_renew();
        a.import(&b.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let snapshot = a.export(ExportMode::Snapshot).unwrap();
        (snapshot, child.associated_meta_container(), 2)
    }

    #[test]
    fn a_doc_with_an_unparsable_block_neither_panics_nor_exports_partial_history() {
        let (snapshot, meta, peer_id) = snapshot_with_a_container_only_the_history_knows();
        // With the block intact, the lookup finds the container through the history.
        assert!(doc_from_snapshot(&snapshot).has_container(&meta));

        let doc = doc_with_truncated_block(&snapshot, peer_id);
        let value = doc.get_deep_value();
        // The same lookup reaches the creator resolver, which used to panic under the state
        // lock. It now answers "not a container" and records the block.
        assert!(!doc.has_container(&meta));
        assert_eq!(doc.get_deep_value(), value);

        // Entry points that return a `Result` refuse to work from the partial history.
        let mid = Frontiers::from(ID::new(peer_id, 10));
        assert_corrupt(doc.checkout(&mid));
        assert_corrupt(doc.diff(&mid, &doc.oplog_frontiers()));
        assert_corrupt(doc.import(&snapshot));
        assert_corrupt(doc.fork_at(&doc.oplog_frontiers()).map(|_| ()));
        assert!(doc.export(ExportMode::all_updates()).is_err());
        assert!(doc.export(ExportMode::Snapshot).is_err());
        assert!(LoroDoc::new().merge(&doc).is_err());
        assert_eq!(doc.get_deep_value(), value);
    }

    #[test]
    fn the_first_dag_reader_reports_unparsable_tree_history_without_changing_state() {
        let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
        for api in ["checkout", "diff", "revert", "frontiers", "travel", "cmp"] {
            let doc = doc_with_truncated_block(&snapshot, peer_id);
            assert!(doc.oplog().lock().check_history_parsable().is_ok());
            let value = doc.get_deep_value();
            let state_frontiers = doc.state_frontiers();
            let mid = Frontiers::from(ID::new(peer_id, 10));
            let result = match api {
                "checkout" => doc.checkout(&mid).map_err(|err| err.to_string()),
                "diff" => doc
                    .diff(&mid, &state_frontiers)
                    .map(|_| ())
                    .map_err(|err| err.to_string()),
                "revert" => doc.revert_to(&mid).map_err(|err| err.to_string()),
                "frontiers" => doc
                    .try_frontiers_to_vv(&mid)
                    .map(|_| ())
                    .map_err(|err| err.to_string()),
                "travel" => doc
                    .travel_change_ancestors(&[ID::new(peer_id, 10)], &mut |_| {
                        std::ops::ControlFlow::Continue(())
                    })
                    .map_err(|err| err.to_string()),
                "cmp" => doc
                    .cmp_frontiers(&mid, &state_frontiers)
                    .map(|_| ())
                    .map_err(|err| err.to_string()),
                _ => unreachable!(),
            };
            assert!(
                result.unwrap_err().contains("cannot parse change block"),
                "{api}"
            );
            assert_eq!(doc.get_deep_value(), value, "{api}");
            assert_eq!(doc.state_frontiers(), state_frontiers, "{api}");
            assert!(matches!(
                doc.oplog().lock().check_history_parsable(),
                Err(LoroError::DecodeError(_))
            ));
        }
    }

    #[test]
    fn a_detached_fork_records_unparsable_history_before_its_infallible_boundary_panics() {
        let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
        let doc = doc_with_truncated_block(&snapshot, peer_id);
        let value = doc.get_deep_value();
        doc.detach();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| doc.fork())).is_err());
        assert_eq!(doc.get_deep_value(), value);
        assert_corrupt(doc.checkout(&doc.oplog_frontiers()));
    }

    #[test]
    fn a_recorded_parse_failure_does_not_panic_where_no_error_can_be_returned() {
        // `undo`, `checkout_to_latest` and a detached `fork` run the same checkout and export
        // code as the public entry points, and `unwrap` its result. So the recorded failure
        // must only be checked by the entry points that return it. It is recorded by hand
        // here: with a block that is really broken, these calls can still panic when the DAG
        // needs a node of that block, as they did before the failure was recorded at all.
        let (snapshot, _, _) = snapshot_with_a_container_only_the_history_knows();
        let doc = doc_from_snapshot(&snapshot);
        doc.set_peer_id(9).unwrap();
        doc.start_auto_commit();
        let undo = crate::UndoManager::new(&doc);
        doc.get_text("new")
            .insert(0, "edit", PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        let latest = doc.oplog_frontiers();
        doc.oplog()
            .lock()
            .change_store
            .parse_failures
            .record(ID::new(2, 0), &LoroError::DecodeDataCorruptionError);

        assert!(doc.checkout(&latest).is_err());
        assert!(doc.export(ExportMode::Snapshot).is_err());
        assert!(doc.fork_at(&latest).is_err());
        assert!(doc.diff(&latest, &latest).is_err());
        assert!(doc.revert_to(&latest).is_err());

        doc.detach();
        let fork = doc.fork();
        assert_eq!(fork.get_deep_value(), doc.get_deep_value());
        doc.checkout_to_latest();
        assert!(!doc.is_detached());
        assert_eq!(doc.fork().get_deep_value(), doc.get_deep_value());
        assert!(undo.undo().unwrap());
        assert_eq!(doc.get_text("new").to_string(), "");
    }

    #[test]
    fn an_export_that_finds_an_unparsable_block_fails_instead_of_skipping_it() {
        // Nothing has recorded the block yet, so the export starts; it must not return
        // updates that silently leave the block's changes out.
        let (snapshot, _, peer_id) = snapshot_with_a_container_only_the_history_knows();
        let doc = doc_with_truncated_block(&snapshot, peer_id);
        assert_corrupt(doc.export(ExportMode::all_updates()));
    }

    #[test]
    fn rollback_evicts_older_blocks_cached_during_the_scope() {
        // An import creates the peer's newest block without loading the older ones,
        // then a read caches an old KV block (the element lookup of the movable-list
        // validator does this). Rolling back removes the newest block; the cached old
        // block must not end up right before the next insert of the same change.
        let (store, end, next) = kv_only_store_and_next_change();
        let mut old_vv = VersionVector::new();
        old_vv.insert(1, end);
        let mut rollback = ChangeStoreRollback::new(Arc::new(old_vv));
        let arena = store.arena.checkpoint_for_rollback();
        store.insert_change_with_rollback(next.clone(), true, false, &mut rollback);
        assert!(store.get_change(ID::new(1, 0)).is_some());
        store.rollback_import(rollback, arena);
        store.insert_change(next, true, false);
        assert!(store.get_change(ID::new(1, end)).is_some());
        assert!(store.get_change(ID::new(1, 0)).is_some());
    }

    #[test]
    fn insert_after_caching_early_block_skips_stale_merge() {
        let (store, end, next) = kv_only_store_and_next_change();
        // Caching only an early block leaves middle blocks cold in `external_kv`.
        assert!(store.get_change(ID::new(1, 0)).is_some());
        assert_eq!(store.inner.lock().mem_parsed_kv.len(), 1);
        assert!(
            store
                .inner
                .lock()
                .mem_parsed_kv
                .values()
                .next()
                .unwrap()
                .counter_range
                .1
                < end
        );

        store.insert_change(next.clone(), true, false);
        assert!(store.get_change(ID::new(1, end)).is_some());
        assert!(store.get_change(ID::new(1, end / 2)).is_some());

        // Flushing and re-encoding skips the already-flushed cached prefix and persists the new block.
        let mut vv = VersionVector::new();
        vv.insert(1, end + next.atom_len() as Counter);
        let frontiers = Frontiers::from_id(next.id_last());
        let encoded = store.encode_all(&vv, &frontiers);

        let reopened = ChangeStore::new_for_test();
        let _ = reopened.import_all(encoded).unwrap();
        assert!(reopened.get_change(ID::new(1, 0)).is_some());
        assert!(reopened.get_change(ID::new(1, end / 2)).is_some());
        assert!(reopened.get_change(ID::new(1, end)).is_some());
    }

    #[test]
    fn split_insert_and_evict_with_early_cached_block() {
        let src = peer(1);
        for i in 0..100 {
            src.get_text(format!("t{i}").as_str())
                .insert(0, &"x".repeat(30), PosType::Unicode)
                .unwrap();
            src.commit_then_renew();
        }
        let end = src.oplog_vv().get(&1).copied().unwrap();
        let snap = src.export(ExportMode::Snapshot).unwrap();

        let doc = doc_from_snapshot(&snap);
        doc.set_peer_id(1).unwrap();
        doc.start_auto_commit();
        {
            let oplog = doc.oplog().lock();
            oplog.change_store.evict_flushed_cached_blocks();
            assert!(oplog.get_change_at(ID::new(1, 0)).is_some());
            assert_eq!(oplog.change_store.inner.lock().mem_parsed_kv.len(), 1);
        }

        // Build a single commit that exceeds `MAX_BLOCK_SIZE` so `split_change_then_insert` runs.
        for i in 0..8 {
            doc.get_text(format!("big{i}").as_str())
                .insert(0, &"z".repeat(40), PosType::Unicode)
                .unwrap();
        }
        doc.commit_then_renew();
        let big_end = doc.oplog_vv().get(&1).copied().unwrap();
        assert!(big_end > end);

        {
            let oplog = doc.oplog().lock();
            assert!(oplog.change_store.inner.lock().mem_parsed_kv.len() > 2);
            for c in [0, end / 2, end, (end + big_end) / 2, big_end - 1] {
                assert!(oplog.get_change_at(ID::new(1, c)).is_some(), "counter {c}");
            }
        }

        let reexported = doc.export(ExportMode::Snapshot).unwrap();
        let reopened = doc_from_snapshot(&reexported);
        assert_eq!(reopened.get_deep_value(), doc.get_deep_value());
        assert_eq!(reopened.oplog_vv(), doc.oplog_vv());
        let oplog = reopened.oplog().lock();
        for c in [0, end / 2, end, (end + big_end) / 2, big_end - 1] {
            assert!(
                oplog.get_change_at(ID::new(1, c)).is_some(),
                "reopened counter {c}"
            );
        }
    }

    #[test]
    fn rollback_restores_unflushed_block_that_was_appended_to() {
        // The rollback keeps only the shape of a block an import appended to and
        // truncates back to it. Appends both push changes and merge ops into the last
        // change, so the restored store must encode exactly like one that never saw
        // the rolled-back changes.
        let doc = peer(1);
        // Keep the commits as separate changes; the store below merges them itself.
        doc.set_change_merge_interval(-1);
        let text = doc.get_text("t");
        for i in 0..40 {
            text.insert(i, "a", PosType::Unicode).unwrap();
            if i % 3 == 0 {
                doc.get_map("m").insert("k", i as i64).unwrap();
            }
            doc.commit_then_renew();
        }
        let mut changes = Vec::new();
        let arena = {
            let oplog = doc.oplog().lock();
            oplog
                .change_store
                .visit_all_changes(&mut |c| changes.push(c.clone()));
            oplog.arena.clone()
        };
        // The changes reference the doc's containers and values.
        let new_store = || ChangeStore::new_mem(&arena, Arc::new(AtomicI64::new(0)));
        assert!(changes.len() > 10);
        let (first, rest) = changes.split_at(changes.len() / 2);
        let vv_of = |cs: &[Change]| {
            let mut vv = VersionVector::new();
            vv.insert(1, cs.last().unwrap().ctr_end());
            vv
        };

        let rolled_back = new_store();
        for c in first {
            rolled_back.insert_change(c.clone(), true, false);
        }
        let mut rollback = ChangeStoreRollback::new(Arc::new(vv_of(first)));
        let arena_checkpoint = arena.checkpoint_for_rollback();
        for c in &rest[..rest.len() / 2] {
            rolled_back.insert_change_with_rollback(c.clone(), true, false, &mut rollback);
        }
        rolled_back.rollback_import(rollback, arena_checkpoint);
        assert!(rolled_back
            .get_change(ID::new(1, vv_of(first)[&1]))
            .is_none());
        for c in rest {
            rolled_back.insert_change(c.clone(), true, false);
        }

        let direct = new_store();
        for c in &changes {
            direct.insert_change(c.clone(), true, false);
        }
        let vv = vv_of(&changes);
        let frontiers = Frontiers::from_id(changes.last().unwrap().id_last());
        assert_eq!(
            rolled_back.encode_all(&vv, &frontiers),
            direct.encode_all(&vv, &frontiers)
        );
    }

    #[test]
    fn lamport_lookup_finds_unflushed_mem_blocks() {
        // Regression: when the lamport binary search bails out, the fallback
        // used to scan only the external kv store. Local changes may exist
        // solely in `mem_parsed_kv` before any flush, so a lookup targeting a
        // lamport gap incorrectly returned `None`.
        let doc = peer(1);
        let text = doc.get_text("t");
        text.insert(0, &"x".repeat(500), PosType::Unicode).unwrap();
        doc.commit_then_renew();

        // An independent large change from peer 2 pushes peer 1's next
        // lamport far above its first change (gap > MAX_BLOCK_SIZE * 8, so
        // lookups below engage the binary search path).
        let doc2 = peer(2);
        let text2 = doc2.get_text("t2");
        text2
            .insert(0, &"y".repeat(3000), PosType::Unicode)
            .unwrap();
        doc2.commit_then_renew();
        doc.import(&doc2.export(ExportMode::all_updates()).unwrap())
            .unwrap();

        let text = doc.get_text("t");
        text.insert(0, &"z".repeat(500), PosType::Unicode).unwrap();
        doc.commit_then_renew();

        // Query a lamport inside the gap between peer 1's two changes,
        // without flushing the change store. The answer (the tail of peer 1's
        // first commit) lives only in `mem_parsed_kv`.
        let oplog = doc.oplog().lock();
        let change = oplog
            .change_store
            .get_change_by_lamport_lte(IdLp::new(1, 700))
            .expect("the change should be found in the unflushed mem blocks");
        assert_eq!(change.id.peer, 1);
        assert!(change.lamport <= 700);
        assert_eq!(change.id.counter + change.atom_len() as Counter, 500);
    }

    #[test]
    fn root_history_names_reject_oversized_name_without_retaining_it() {
        let mut names = FxHashSet::default();
        let mut name_bytes = 0;
        let oversized_name = "x".repeat(MAX_ROOT_HISTORY_NAME_BYTES + 1);
        let oversized = ContainerID::new_root(&oversized_name, crate::ContainerType::Map);

        assert!(!record_root_name(&mut names, &mut name_bytes, &oversized));
        assert!(names.is_empty());
        assert_eq!(name_bytes, 0);
    }

    #[test]
    fn test_change_store() {
        let doc = LoroDoc::new_auto_commit();
        doc.set_record_timestamp(true);
        let t = doc.get_text("t");
        t.insert(0, "hello", PosType::Unicode).unwrap();
        doc.commit_then_renew();
        let t = doc.get_list("t");
        t.insert(0, "hello").unwrap();
        test_encode_decode(doc);
    }

    #[test]
    fn test_synced_doc() -> LoroResult<()> {
        let doc_a = LoroDoc::new_auto_commit();
        let doc_b = LoroDoc::new_auto_commit();
        let doc_c = LoroDoc::new_auto_commit();

        {
            // A: Create initial structure
            let map = doc_a.get_map("root");
            map.insert_container("text", TextHandler::new_detached())?;
            map.insert_container("list", ListHandler::new_detached())?;
            map.insert_container("tree", TreeHandler::new_detached())?;
        }

        {
            // Sync initial state to B and C
            let initial_state = doc_a.export(ExportMode::all_updates()).unwrap();
            doc_b.import(&initial_state)?;
            doc_c.import(&initial_state)?;
        }

        {
            // B: Edit text and list
            let map = doc_b.get_map("root");
            let text = map
                .insert_container("text", TextHandler::new_detached())
                .unwrap();
            text.insert(0, "Hello, ", PosType::Unicode)?;

            let list = map
                .insert_container("list", ListHandler::new_detached())
                .unwrap();
            list.push("world")?;
        }

        {
            // C: Edit tree and movable list
            let map = doc_c.get_map("root");
            let tree = map
                .insert_container("tree", TreeHandler::new_detached())
                .unwrap();
            let node_id = tree.create(TreeParentId::Root)?;
            tree.get_meta(node_id)?.insert("key", "value")?;
            let node_b = tree.create(TreeParentId::Root)?;
            tree.move_to(node_b, TreeParentId::Root, 0).unwrap();

            let movable_list = map
                .insert_container("movable", MovableListHandler::new_detached())
                .unwrap();
            movable_list.push("item1".into())?;
            movable_list.push("item2".into())?;
            movable_list.mov(0, 1)?;
        }

        exchange(&doc_a, &doc_b);
        exchange(&doc_a, &doc_c);

        test_encode_decode(doc_a);
        Ok(())
    }
}
