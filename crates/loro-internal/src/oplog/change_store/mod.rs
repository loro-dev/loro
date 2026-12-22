use std::ops::Bound;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{
    atomic::{AtomicI64, Ordering as AtomicOrdering},
    Arc,
};

use bytes::Bytes;
use loro_common::{
    ContainerID, Counter, FxHashMap, FxHashSet, HasCounterSpan, HasId, HasIdSpan, IdLp, IdSpan,
    Lamport, LoroError, LoroResult, OrderedMap, PeerID, ID,
};
use loro_kv_store::{mem_store::MemKvConfig, MemKvStore};
use rle::{HasLength, RleVec, Sliceable};
use tracing::{info_span, warn};

#[cfg(debug_assertions)]
use self::block::{dag_nodes_from_header, debug_dag_nodes_of_block};
use self::block::{search_change_by_counter, BlockStorage, ChangesBlock};
#[cfg(debug_assertions)]
use self::block_encode::decode_header;
use self::block_encode::{
    decode_block, decode_block_bytes_once, decode_block_cids, decode_block_range,
    decode_lamport_and_timestamp_at, encode_block, ChangesBlockHeader,
};
use self::span_containers::SpanContainers;
use super::AppDagNode;
use crate::{
    arena::{ArenaExtent, CreatorOp, SharedArena},
    change::{Change, Timestamp},
    encoding::encode_single_change_fast_update,
    estimated_size::EstimatedSize,
    kv_store::{KvStore, SharedBlockCache, SnapshotSlice, SnapshotWriter},
    parent::register_container_and_parent_link,
    sync::Mutex,
    version::{Frontiers, ImVersionVector},
    InternalString, VersionVector,
};

mod block;
mod block_encode;
mod block_meta_encode;
mod replay_cache;
mod rollback;
mod span_containers;
#[cfg(test)]
mod tests;

pub use block::BlockChangeRef;
pub(crate) use block::BlockOpRef;
pub(crate) use block_encode::{encode_block as encode_change_block, encode_single_op_update};
pub(crate) use rollback::ChangeStoreRollback;

#[cfg(not(test))]
const MAX_BLOCK_SIZE: usize = 1024 * 4;
#[cfg(test)]
const MAX_BLOCK_SIZE: usize = 128;
const MAX_ROOT_HISTORY_NAME_BYTES: usize = 256 * 1024;

pub const START_VV_KEY: &[u8] = b"sv";
pub const START_FRONTIERS_KEY: &[u8] = b"sf";
pub const VV_KEY: &[u8] = b"vv";
pub const FRONTIERS_KEY: &[u8] = b"fr";

/// # Invariants
///
/// - No holes inside a block or between adjacent blocks of the same peer: the
///   [`Change`] sequence is continuous per peer. The first block of a peer may
///   start at `counter > 0` for shallow/trimmed history.
/// - `mem_parsed_kv` is a **sparse** resident cache of `external_kv` plus any
///   unflushed blocks. Callers must never assume a cached block is the peer's
///   latest block without checking `external_vv` (see #1409).
///   plus all unflushed (`BlockStorage::Dirty`) blocks. Resident entries always
///   shadow their `external_kv` key; missing entries for `counter < external_vv[peer]`
///   live cold in `external_kv`.
///
/// # Locking
///
/// Take locks in this strict order and release them before calling out:
/// `root_history_names` -> `external_kv` -> `inner` -> `external_vv`.
/// Parsing a block takes the arena lock under them. `parse_failures` is a leaf
/// lock: taken under any of them, takes nothing itself. Most callers hold the
/// document's op log lock, but [`ChangeStore::creator_resolver`] does not, so
/// violating this order can deadlock against it. See `context/arena-parent-links.md`.
///
/// # Encoding Schema
///
/// | Key                         | Value             |
/// | :--                         | :----             |
/// | `b"vv"`                     | VersionVector     |
/// | `b"fr"`                     | Frontiers         |
/// | `b"sv"`                     | Shallow VV        |
/// | `b"sf"`                     | Shallow Frontiers |
/// | 12 bytes `PeerID + Counter` | Encoded Block     |
///
/// The snapshot encoder may add a `cs` key for counter precision to a private
/// copy. See `encoding::counter_snapshot`.
#[derive(Debug, Clone)]
pub struct ChangeStore {
    inner: Arc<Mutex<ChangeStoreInner>>,
    arena: SharedArena,
    /// Persisted KV store. `mem_parsed_kv` shadows any dirty entries here.
    external_kv: Arc<Mutex<Box<dyn KvStore>>>,
    /// The version vector persisted in `external_kv`.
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
pub(super) struct ParseFailures {
    first: Mutex<Option<(ID, Box<str>)>>,
}

impl ParseFailures {
    fn record(&self, block_id: ID, err: &LoroError) {
        let mut first = self.first.lock();
        if first.is_none() {
            *first = Some((block_id, err.to_string().into_boxed_str()));
        }
    }

    pub(super) fn record_and_error(&self, block_id: ID, err: &LoroError) -> LoroError {
        warn!(?block_id, ?err, "failed to parse change block");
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

/// Decode a 12-byte history block key (`PeerID` + `Counter`), returning `None`
/// for short metadata keys (`"vv"`, `"fr"`, `"sv"`, `"sf"`, etc.).
#[inline]
pub(super) fn decode_block_key(key: &[u8]) -> Option<ID> {
    (key.len() == 12).then(|| ID::from_bytes(key))
}

/// Tracks whether every persisted block body in `external_kv` has been parsed
/// and verified without error, together with the `ArenaExtent` at which those
/// container/parent registrations were present.
#[derive(Debug, Clone, Copy)]
pub(super) enum BodyVerificationState {
    /// At least one cold KV block has not been parsed/verified (or a rollback
    /// dropped registrations from when it was verified).
    Unverified,
    /// Every block in `external_kv` + `mem_parsed_kv` parsed cleanly at `extent`.
    /// Any `rollback_arena` whose checkpoint does not keep `extent` resets this
    /// back to `Unverified`.
    Verified { extent: ArenaExtent },
}

impl BodyVerificationState {
    #[inline]
    pub(super) fn from_non_empty_kv(non_empty: bool) -> Self {
        if non_empty {
            Self::Unverified
        } else {
            Self::Verified {
                extent: ArenaExtent::default(),
            }
        }
    }

    #[inline]
    pub(super) fn may_have_unparsed(&self) -> bool {
        matches!(self, Self::Unverified)
    }
}

#[derive(Debug, Clone)]
pub(super) struct ChangeStoreInner {
    /// The start version vector of the first block for each peer (for shallow history).
    pub(super) start_vv: ImVersionVector,
    /// The last version of the shallow history.
    start_frontiers: Frontiers,
    /// Sparse parsed/dirty cache over `external_kv`.
    pub(super) mem_parsed_kv: OrderedMap<ID, Arc<ChangesBlock>>,
    /// Set by [`ChangeStore::retire`]: the op log replaced this store, so loading from it
    /// must not register anything in the arena any more.
    pub(super) retired: bool,
    /// True while an [`ImportRollback`] scope is open; `external_kv` and
    /// `external_vv` must stay frozen until the scope commits or rolls back.
    pub(super) active_rollback: bool,
    /// Conservative until a full history walk: headers do not validate block bodies.
    pub(super) body_verification: BodyVerificationState,
    /// Allocated only once metadata has been written or imported.
    flushed_meta: Option<Box<FlushedMeta>>,
    scans: Option<Box<SpanContainers>>,
}

impl ChangeStoreInner {
    pub(super) fn invalidate_scans(&mut self) {
        self.scans.take();
    }

    /// Return the resident block containing `id`, if cached.
    pub(super) fn block_containing(&self, id: ID) -> Option<(ID, &Arc<ChangesBlock>)> {
        // As in find_block_in_kv, no earlier block of this peer can cover
        // counter zero. A many-peer merge often reads each peer's first op.
        let (&block_id, block) = if id.counter == 0 {
            self.mem_parsed_kv.get_key_value(&id)?
        } else {
            self.mem_parsed_kv.range(..=id).next_back()?
        };
        block.contains(id).then_some((block_id, block))
    }

    fn block_containing_mut(&mut self, id: ID) -> Option<(ID, &mut Arc<ChangesBlock>)> {
        if id.counter == 0 {
            let block = self.mem_parsed_kv.get_mut(&id)?;
            return block.contains(id).then_some((id, block));
        }
        let (&block_id, block) = self.mem_parsed_kv.range_mut(..=id).next_back()?;
        block.contains(id).then_some((block_id, block))
    }

    /// Return the greatest resident block strictly before `id` for the same peer.
    /// Callers must verify `block.counter_range.1 == id.counter` against `external_vv`
    /// because intermediate flushed blocks may live only in `external_kv`.
    fn prev_for_peer_mut(&mut self, id: ID) -> Option<(ID, &mut Arc<ChangesBlock>)> {
        let (&block_id, block) = self.mem_parsed_kv.range_mut(..id).next_back()?;
        (block.peer == id.peer).then_some((block_id, block))
    }

    fn span_start_counter(&self, span: IdSpan) -> Counter {
        if span.counter.start == 0 {
            return 0;
        }
        self.mem_parsed_kv
            .range(..=span.id_start())
            .next_back()
            .filter(|(id, _)| id.peer == span.peer)
            .map_or(span.counter.start, |(id, _)| id.counter)
    }

    /// Resident blocks whose half-open counter range overlaps `span`.
    fn overlapping_blocks(
        &self,
        span: IdSpan,
    ) -> impl DoubleEndedIterator<Item = (&ID, &Arc<ChangesBlock>)> {
        let range = ID::new(span.peer, self.span_start_counter(span))..span.id_end();
        self.mem_parsed_kv.range(range).filter(move |(_, b)| {
            b.peer == span.peer
                && b.counter_range.1 > span.counter.start
                && b.counter_range.0 < span.counter.end
        })
    }

    fn overlapping_blocks_mut(
        &mut self,
        span: IdSpan,
    ) -> impl DoubleEndedIterator<Item = (&ID, &mut Arc<ChangesBlock>)> {
        let range = ID::new(span.peer, self.span_start_counter(span))..span.id_end();
        self.mem_parsed_kv.range_mut(range).filter(move |(_, b)| {
            b.peer == span.peer
                && b.counter_range.1 > span.counter.start
                && b.counter_range.0 < span.counter.end
        })
    }

    /// Reverse-scan resident blocks for `idlp.peer`, returning the greatest block
    /// whose start lamport is `<= idlp.lamport` (`(id, counter_end, lamport_end)`)
    /// along with the smallest start counter seen above `idlp.lamport`, if any.
    fn scan_for_lamport(&self, idlp: IdLp) -> (Option<(ID, Counter, Lamport)>, Option<Counter>) {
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

    /// Evict non-tail flushed blocks and downgrade remaining `FlushedParsed`
    /// tails back to `FlushedBytes`.
    fn compact_keep_latest_per_peer(&mut self) {
        let mut seen_tail_peers: FxHashSet<PeerID> = FxHashSet::default();
        let mut to_remove: Vec<ID> = Vec::new();
        for (id, block) in self.mem_parsed_kv.iter_mut().rev() {
            let is_tail = seen_tail_peers.insert(block.peer);
            if is_tail {
                block.downgrade_parsed_if(|_| true);
            } else if block.is_flushed() {
                to_remove.push(*id);
            }
        }
        for id in to_remove {
            self.mem_parsed_kv.remove(&id);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FlushedMeta {
    vv: Option<VersionVector>,
    frontiers: Option<Frontiers>,
}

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

#[must_use]
#[derive(Clone, Debug)]
pub(crate) struct BatchDecodeInfo {
    pub vv: VersionVector,
    pub frontiers: Frontiers,
    pub next_lamport: Lamport,
    pub max_timestamp: Timestamp,
    pub start_version: Option<(VersionVector, Frontiers)>,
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
    let (block_id, bytes) = kv
        .scan(Bound::Unbounded, Bound::Included(&key))
        .rev()
        .find_map(|(k, v)| decode_block_key(&k).map(|id| (id, v)))?;
    (block_id.peer == id.peer).then_some((block_id, bytes))
}

/// Double-checked lookup of the block containing `id`, respecting the strict lock
/// order (`external_kv` before `inner`). Passes the resident block directly to
/// `on_cached` to avoid a second B-tree lookup.
fn with_block_or_kv<R>(
    inner_lock: &Mutex<ChangeStoreInner>,
    external_kv_lock: &Mutex<Box<dyn KvStore>>,
    id: ID,
    mut on_cached: impl FnMut(ID, &mut Arc<ChangesBlock>, bool) -> R,
    on_kv: impl FnOnce(&mut ChangeStoreInner, ID, Bytes) -> R,
    on_miss: impl FnOnce() -> R,
) -> R {
    {
        let mut inner = inner_lock.lock();
        if inner.retired {
            return on_miss();
        }
        let may_have_unparsed = inner.body_verification.may_have_unparsed();
        if let Some((block_id, block)) = inner.block_containing_mut(id) {
            return on_cached(block_id, block, may_have_unparsed);
        }
    }

    // Lock order: `external_kv` before `inner`. Another thread may have loaded
    // the block (or retired the store) in between, so check again.
    let kv = external_kv_lock.lock();
    let mut inner = inner_lock.lock();
    if inner.retired {
        return on_miss();
    }
    let may_have_unparsed = inner.body_verification.may_have_unparsed();
    if let Some((block_id, block)) = inner.block_containing_mut(id) {
        return on_cached(block_id, block, may_have_unparsed);
    }
    match find_block_in_kv(&**kv, id) {
        Some((block_id, bytes)) => on_kv(&mut inner, block_id, bytes),
        None => on_miss(),
    }
}

/// Stream every block overlapping `span` in ascending counter order while
/// holding `kv` and `inner`, without inserting cold KV blocks into
/// `mem_parsed_kv`. Resident blocks always shadow their KV copy.
pub(super) fn visit_cold_span_blocks_locked(
    kv: &dyn KvStore,
    inner: &ChangeStoreInner,
    parse_failures: &ParseFailures,
    span: IdSpan,
    mut visit: impl FnMut(ID, &ChangesBlock, bool) -> LoroResult<()>,
) -> LoroResult<()> {
    if inner.retired || span.counter.start >= span.counter.end {
        return Ok(());
    }
    let may_have_unparsed = inner.body_verification.may_have_unparsed();
    let require_contiguous = inner.start_vv.is_empty();
    let mut cached = inner.overlapping_blocks(span).peekable();

    let prior = if span.counter.start == 0
        || cached
            .peek()
            .is_some_and(|(id, _)| id.counter <= span.counter.start)
    {
        None
    } else {
        find_block_in_kv(kv, span.id_start()).filter(|(id, _)| id.counter < span.counter.start)
    };
    let start_key = span.id_start().to_bytes();
    let end_key = span.id_end().to_bytes();
    let rest = kv
        .scan(Bound::Included(&start_key), Bound::Excluded(&end_key))
        .filter_map(|(k, v)| decode_block_key(&k).map(|id| (id, v)));

    let mut next = span.counter.start;
    let mut handle = |id: ID, block: &ChangesBlock| -> LoroResult<()> {
        if block.peer != span.peer
            || block.counter_range.1 <= span.counter.start
            || block.counter_range.0 >= span.counter.end
        {
            return Ok(());
        }
        if require_contiguous {
            if block.counter_range.0 != id.counter
                || next < id.counter
                || (next != span.counter.start && next != id.counter)
                || next >= block.counter_range.1
            {
                return Err(
                    parse_failures.record_and_error(id, &LoroError::DecodeDataCorruptionError)
                );
            }
            next = block.counter_range.1;
        }
        visit(id, block, may_have_unparsed)
    };

    for (kv_id, kv_bytes) in prior.into_iter().chain(rest) {
        while let Some((&mem_id, mem_block)) = cached.next_if(|(mem_id, _)| **mem_id < kv_id) {
            handle(mem_id, mem_block)?;
        }
        if cached.peek().is_some_and(|(mem_id, _)| **mem_id == kv_id) {
            continue;
        }
        let block = ChangesBlock::from_bytes(kv_bytes)
            .map_err(|e| parse_failures.record_and_error(kv_id, &e))?;
        handle(kv_id, &block)?;
    }
    for (&mem_id, mem_block) in cached {
        handle(mem_id, mem_block)?;
    }
    if require_contiguous && next < span.counter.end {
        return Err(parse_failures.record_and_error(
            ID::new(span.peer, next),
            &LoroError::DecodeDataCorruptionError,
        ));
    }
    Ok(())
}

type CachedHeaderMap = FxHashMap<PeerID, ((Counter, Counter), Arc<ChangesBlockHeader>)>;

pub(crate) struct ChangeHeaderReader<'a> {
    store: &'a ChangeStore,
    cached: CachedHeaderMap,
}

impl ChangeHeaderReader<'_> {
    pub(crate) fn try_iter_change_headers(
        &mut self,
        id_span: IdSpan,
    ) -> LoroResult<Vec<(ID, Frontiers)>> {
        self.store
            .try_iter_change_headers_with_cache(id_span, Some(&mut self.cached))
    }
}

fn collect_headers_from_block_header(
    counter_range: (Counter, Counter),
    header: &ChangesBlockHeader,
    id_span: IdSpan,
    out: &mut Vec<(ID, Frontiers)>,
) {
    let find_idx = |target: Counter| -> Result<usize, usize> {
        let starts = &header.counters[..header.n_changes];
        match starts.binary_search(&target) {
            Ok(i) => Ok(i),
            Err(0) => Err(0),
            Err(k) if target < header.counters[k] => Ok(k - 1),
            Err(k) => Err(k),
        }
    };
    let Some((start, end)) =
        block_change_index_range(counter_range, header.n_changes, id_span, find_idx)
    else {
        return;
    };
    for i in start..end {
        out.push((
            ID::new(header.peer, header.counters[i]),
            header.deps_groups[i].clone(),
        ));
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

fn clamp_span_min(mut span: IdSpan, min_counter: Counter) -> Option<IdSpan> {
    span.counter.start = span.counter.start.max(min_counter);
    span.counter.end = span.counter.end.max(min_counter);
    (span.counter.start < span.counter.end).then_some(span)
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
                active_rollback: false,
                body_verification: BodyVerificationState::from_non_empty_kv(false),
                flushed_meta: None,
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

    // -------------------------------------------------------------------------
    // Export & encoding
    // -------------------------------------------------------------------------

    pub(crate) fn encode_segments(
        &self,
        vv: &VersionVector,
        frontiers: &Frontiers,
        compact: bool,
    ) -> Vec<SnapshotSlice> {
        self.flush_dirty(vv, frontiers);
        let parts = self.external_kv.lock().export_segments();
        // A paged save can move new blocks to the host. Release redundant
        // resident history but retain the last block of each peer for edits.
        if compact && parts.iter().map(SnapshotSlice::len).sum::<usize>() >= 1024 * 1024 {
            self.inner.lock().compact_keep_latest_per_peer();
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
        self.flush_dirty(vv, frontiers);
        self.external_kv.lock().clone_boxed()
    }

    pub(super) fn encode_all(&self, vv: &VersionVector, frontiers: &Frontiers) -> Bytes {
        self.flush_dirty(vv, frontiers);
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
        self.flush_dirty(latest_vv, latest_frontiers);
        self.external_kv.lock().export_all()
    }

    // -------------------------------------------------------------------------
    // External KV mutation (import & flush)
    // -------------------------------------------------------------------------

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

        let frontiers = Frontiers::decode(&frontiers_bytes.unwrap_or_default())
            .map_err(|_| LoroError::DecodeDataCorruptionError)?;
        let start_frontiers_bytes = start_frontiers_bytes.unwrap_or_default();
        let start_frontiers = if start_frontiers_bytes.is_empty() {
            Default::default()
        } else {
            Frontiers::decode(&start_frontiers_bytes)
                .map_err(|_| LoroError::DecodeDataCorruptionError)?
        };

        if !start_frontiers.is_empty() && start_vv.is_empty() {
            return Err(LoroError::DecodeDataCorruptionError);
        }
        if start_frontiers.is_empty() && start_vv.values().any(|&c| c > 0) {
            return Err(LoroError::DecodeDataCorruptionError);
        }

        let (next_lamport, max_timestamp) =
            self.validate_frontiers_and_head_summary(&frontiers, &vv, &start_vv, &start_frontiers)?;

        {
            let mut inner = self.inner.lock();
            inner.body_verification = BodyVerificationState::from_non_empty_kv(!vv.is_empty());
            inner.flushed_meta = Some(Box::new(FlushedMeta {
                vv: has_vv_key.then(|| vv.clone()),
                frontiers: has_fr_key.then(|| frontiers.clone()),
            }));
        }
        *self.external_vv.lock() = vv.clone();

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
        vv: &VersionVector,
        start_vv: &VersionVector,
        start_frontiers: &Frontiers,
    ) -> Result<(Lamport, Timestamp), LoroError> {
        const CORRUPT: LoroError = LoroError::DecodeDataCorruptionError;
        for id in frontiers.iter() {
            let end = id.counter.checked_add(1).ok_or(CORRUPT)?;
            if id.counter < 0 || vv.get(&id.peer) != Some(&end) {
                return Err(CORRUPT);
            }
        }
        for (&peer, &start) in start_vv.iter() {
            if start < 0 || vv.get(&peer).copied().unwrap_or(0) < start {
                return Err(CORRUPT);
            }
        }
        for id in start_frontiers.iter() {
            if id.counter < 0 {
                return Err(CORRUPT);
            }
            let start = start_vv.get(&id.peer).copied().unwrap_or(0);
            let end = vv.get(&id.peer).copied().unwrap_or(0);
            if start != id.counter || end <= id.counter {
                return Err(CORRUPT);
            }
        }
        // Big-endian (peer, counter) order keeps peers sharing a normal
        // block adjacent even with the small one-pass snapshot cache.
        let mut ends = Vec::with_capacity(vv.len());
        for (&peer, &end) in vv.iter() {
            let start = start_vv.get(&peer).copied().unwrap_or(0);
            if start < 0 || end < start {
                return Err(CORRUPT);
            }
            if end > start {
                ends.push(ID::new(peer, end - 1));
            } else if end > 0 && frontiers.contains(&ID::new(peer, end - 1)) {
                return Err(CORRUPT);
            }
        }
        loro_common::compact_sort::sort_unstable_by_key(&mut ends, |id| id.peer);
        let mut next_lamport = 0;
        let mut max_timestamp = Timestamp::default();
        let store = self.external_kv.lock();
        for id in ends {
            // A range iterator also opens the other end of the range.
            // Seek by index to avoid pulling an unrelated photo into
            // memory on every peer, or walking every historical block.
            let (key, bytes) = store.get_le(&id.to_bytes()).ok_or(CORRUPT)?;
            let block = decode_block_key(&key).ok_or(CORRUPT)?;
            if block.peer != id.peer
                || Self::encoded_block_counter_range(&bytes)? != (block.counter, id.counter + 1)
            {
                return Err(CORRUPT);
            }
            if frontiers.contains(&id) {
                let (lp, ts) = decode_lamport_and_timestamp_at(&bytes, id, None)
                    .map_err(|_| CORRUPT)?
                    .ok_or(CORRUPT)?;
                next_lamport = next_lamport.max(lp.checked_add(1).ok_or(CORRUPT)?);
                max_timestamp = max_timestamp.max(ts);
            }
        }
        // Verify each shallow root head is continuously reachable in the block
        // chain before `AppDag::set_version_by_fast_snapshot_import` lazy-loads it.
        for id in start_frontiers.iter() {
            let mut cur_end = vv.get(&id.peer).copied().ok_or(CORRUPT)?;
            while cur_end > id.counter {
                let target = ID::new(id.peer, cur_end - 1);
                let (key, bytes) = store.get_le(&target.to_bytes()).ok_or(CORRUPT)?;
                let block = decode_block_key(&key).ok_or(CORRUPT)?;
                let (block_start, block_end) = Self::encoded_block_counter_range(&bytes)?;
                if block.peer != id.peer
                    || block_start != block.counter
                    || block_end != cur_end
                    || block_start >= block_end
                {
                    return Err(CORRUPT);
                }
                cur_end = block_start;
            }
            if cur_end != id.counter {
                return Err(CORRUPT);
            }
        }
        Ok((next_lamport, max_timestamp))
    }

    /// Flush dirty resident blocks and metadata to `external_kv`.
    /// Must not be called while a [`ChangeStoreRollback`] scope is active because
    /// dirty blocks transition to `FlushedBytes`.
    pub(crate) fn flush_dirty(&self, vv: &VersionVector, frontiers: &Frontiers) {
        self.flush_dirty_inner(vv, frontiers, false, false);
    }

    /// Flush dirty blocks and compact the resident block cache to at most the
    /// latest block per peer (downgrading `FlushedParsed` tails to `FlushedBytes`),
    /// all under a single lock acquisition. Must not be called while a
    /// [`ChangeStoreRollback`] scope is active.
    pub(crate) fn flush_and_compact_cache(
        &self,
        vv: &VersionVector,
        frontiers: &Frontiers,
        invalidate_scans: bool,
    ) {
        self.flush_dirty_inner(vv, frontiers, true, invalidate_scans);
    }

    fn flush_dirty_inner(
        &self,
        vv: &VersionVector,
        frontiers: &Frontiers,
        compact_cache: bool,
        invalidate_scans: bool,
    ) {
        let mut store = self.external_kv.lock();
        let mut inner = self.inner.lock();
        if inner.retired {
            return;
        }
        assert!(
            !inner.active_rollback,
            "ChangeStore::flush_dirty must not run while a rollback scope is active"
        );
        let mut external_vv = self.external_vv.lock();
        for (id, block) in inner.mem_parsed_kv.iter_mut() {
            if !block.is_flushed() {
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
                let bytes = block.flush_to_bytes(&self.arena);
                store.set(&id_bytes, bytes.bytes);
            }
        }

        if inner.start_vv.is_empty() {
            assert_eq!(&*external_vv, vv);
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
        if compact_cache {
            if invalidate_scans {
                inner.invalidate_scans();
            }
            inner.compact_keep_latest_per_peer();
        }
    }

    // -------------------------------------------------------------------------
    // Cold reads, comparisons & update decoding
    // -------------------------------------------------------------------------

    /// Read a cold block for comparison without caching parsed ops in the arena.
    /// Cached parsed history keeps using the ordinary, already cheap path.
    pub(crate) fn unparsed_block_bytes(&self, id: ID) -> Option<Bytes> {
        with_block_or_kv(
            &self.inner,
            &self.external_kv,
            id,
            |_, block, _| match block.storage() {
                BlockStorage::FlushedBytes(b) => Some(b.bytes.clone()),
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
        if inner.retired {
            return false;
        }
        if let Some(block) = inner.mem_parsed_kv.get(&id) {
            return match block.storage() {
                BlockStorage::FlushedBytes(b) | BlockStorage::FlushedParsed { bytes: b, .. } => {
                    b.bytes.as_ref() == bytes
                }
                BlockStorage::Dirty(_) => false,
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
        if let Some((start_vv, _)) = store.import_all(bytes)?.start_version {
            if !oplog.vv().includes_vv(&start_vv) {
                return Err(LoroError::ImportUpdatesThatDependsOnOutdatedVersion);
            }
        }
        let external = store.external_kv.lock();
        let mut changes = Vec::new();
        for (key, bytes) in external.scan(Bound::Unbounded, Bound::Unbounded) {
            let Some(id) = decode_block_key(&key) else {
                continue;
            };
            if oplog.change_store.contains_encoded_block(id, &bytes) {
                continue;
            }
            changes.extend(Self::decode_block_bytes(&bytes, &arena)?);
        }
        drop(external);
        loro_common::compact_sort::sort_unstable_by_key(&mut changes, |c| c.lamport);
        let changes = oplog.check_and_trim_known_part_in_arena(changes, values, &arena)?;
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
                for mut op in change.ops.into_iter() {
                    op.detach_insert_payload();
                    let cid = arena
                        .idx_to_id(op.container)
                        .expect("snapshot op container must exist in temporary arena");
                    let container = oplog.arena.register_container(&cid);
                    ops.push(crate::op::Op { container, ..op });
                }
                change.ops = ops;
                register_container_and_parent_link(&oplog.arena, &change);
                change
            })
            .collect())
    }

    pub(crate) fn decode_block_bytes(bytes: &[u8], arena: &SharedArena) -> LoroResult<Vec<Change>> {
        let changes = decode_block(bytes, arena, None)?;
        for change in &changes {
            register_container_and_parent_link(arena, change);
        }
        Ok(changes)
    }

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
        crate::parent::validate_parent_links_no_cycle(&self.arena, &changes)?;
        for change in &changes {
            register_container_and_parent_link(&self.arena, change);
        }
        Ok(changes)
    }

    // -------------------------------------------------------------------------
    // History walks & DAG headers
    // -------------------------------------------------------------------------

    pub fn get_dag_nodes_that_contains(&self, id: ID) -> Option<Vec<AppDagNode>> {
        // The DAG retains the extracted headers; avoid retaining a second
        // encoded copy of each cold block in `mem_parsed_kv`.
        let block = self.get_block_that_contains(id)?;
        Some(block.storage().iter_dag_nodes())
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
            inner.block_containing(id).map(|(_, block)| block.clone())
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
        self.inner.lock().body_verification.may_have_unparsed()
    }

    /// Stream every change in ID order without pinning cold KV blocks in
    /// `mem_parsed_kv`. If every block parses cleanly, marks all persisted
    /// bodies verified at the current `ArenaExtent` (so a subsequent rollback
    /// to an earlier checkpoint resets verification conservatively).
    pub(crate) fn visit_all_changes_cold(&self, f: &mut dyn FnMut(&Change)) {
        let kv = self.external_kv.lock();
        let mut inner = self.inner.lock();
        if inner.retired {
            return;
        }
        Self::visit_history_blocks_locked(&**kv, &inner, &self.parse_failures, |id, block| {
            if let Err(e) = block.with_parsed_changes(&self.arena, |changes| {
                for change in changes {
                    f(change);
                }
            }) {
                let _ = self.record_parse_err(id, &e);
            }
        });
        if self.corrupt_block_error().is_ok() {
            inner.body_verification = BodyVerificationState::Verified {
                extent: self.arena.extent(),
            };
        }
    }

    /// Merge `external_kv` and `mem_parsed_kv` in ID order. Resident blocks
    /// may be dirty and always win. Drop each cold block after visiting it.
    ///
    /// # Locking
    /// Callbacks run under both `external_kv` and `inner` locks and must not
    /// re-enter `self`.
    fn visit_history_blocks(&self, visit: impl FnMut(ID, &ChangesBlock)) {
        let kv = self.external_kv.lock();
        let inner = self.inner.lock();
        if inner.retired {
            return;
        }
        Self::visit_history_blocks_locked(&**kv, &inner, &self.parse_failures, visit);
    }

    fn visit_history_blocks_locked(
        kv: &dyn KvStore,
        inner: &ChangeStoreInner,
        parse_failures: &ParseFailures,
        mut visit: impl FnMut(ID, &ChangesBlock),
    ) {
        let mut cached = inner.mem_parsed_kv.iter().peekable();
        for (key, data) in kv.scan(Bound::Unbounded, Bound::Unbounded) {
            let Some(id) = decode_block_key(&key) else {
                continue;
            };
            while let Some((&key, block)) = cached.next_if(|(key, _)| **key < id) {
                visit(key, block);
            }
            if cached.peek().is_some_and(|(key, _)| **key == id) {
                continue;
            }
            match ChangesBlock::from_bytes(data) {
                Ok(block) => visit(id, &block),
                Err(e) => {
                    parse_failures.record(id, &e);
                }
            }
        }
        for (&id, block) in cached {
            visit(id, block);
        }
    }

    /// Stream all changes overlapping `span` without inserting cold blocks into
    /// `mem_parsed_kv`. Callbacks run under `external_kv` and `inner` locks and
    /// must not re-enter `self`.
    pub(crate) fn visit_cold_span_changes(
        &self,
        span: IdSpan,
        mut visit: impl FnMut(&Change),
    ) -> LoroResult<()> {
        let kv = self.external_kv.lock();
        let inner = self.inner.lock();
        visit_cold_span_blocks_locked(&**kv, &inner, &self.parse_failures, span, |id, block, _| {
            block
                .with_parsed_changes(&self.arena, |changes| {
                    let Some((start, end)) =
                        block_change_index_range(block.counter_range, changes.len(), span, |c| {
                            search_change_by_counter(changes, c)
                        })
                    else {
                        return;
                    };
                    for c in &changes[start..end] {
                        visit(c);
                    }
                })
                .map_err(|e| self.record_parse_err(id, &e))
        })
    }

    pub fn visit_all_changes(&self, f: &mut dyn FnMut(&Change)) {
        let _ = self.load_blocks_in_range(Bound::Unbounded, Bound::Unbounded, false);
        let mut inner = self.inner.lock();
        for (id, block) in inner.mem_parsed_kv.iter_mut() {
            if let Err(err) = block.ensure_changes(&self.arena) {
                let _ = self.record_parse_err(*id, &err);
                continue;
            }
            for c in block.storage().try_changes().unwrap() {
                f(c);
            }
        }
        if self.corrupt_block_error().is_ok() {
            inner.body_verification = BodyVerificationState::Verified {
                extent: self.arena.extent(),
            };
        }
    }

    pub fn change_num(&self) -> usize {
        let mut count = 0;
        self.visit_history_blocks(|_, block| count += block.change_num());
        count
    }

    // -------------------------------------------------------------------------
    // Root history names
    // -------------------------------------------------------------------------

    fn build_root_history_names(&self) -> RootHistoryNamesState {
        let mut names = FxHashSet::default();
        let mut name_bytes = 0;

        {
            let external = self.external_kv.lock();
            for (key, bytes) in external.scan(Bound::Unbounded, Bound::Unbounded) {
                if decode_block_key(&key).is_none() {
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
            match block.storage() {
                BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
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
                BlockStorage::FlushedBytes(bytes) => {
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
                .fetch_add(1, AtomicOrdering::Relaxed);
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
        self.root_history_scan_count.load(AtomicOrdering::Relaxed)
    }

    // -------------------------------------------------------------------------
    // Span & block iteration
    // -------------------------------------------------------------------------

    pub(super) fn iter_blocks_inner(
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
        let mut blocks = Vec::new();
        for (block_id, block) in inner.overlapping_blocks_mut(id_span) {
            if let Err(err) = block.ensure_changes(&self.arena) {
                let err = self.record_parse_err(*block_id, &err);
                if fail_on_corrupt {
                    return Err(err);
                }
                continue;
            }
            let changes = block.storage().try_changes().unwrap();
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
        let v = self.iter_blocks_inner(id_span, false).unwrap();
        #[cfg(debug_assertions)]
        {
            if !v.is_empty() && self.corrupt_block_error().is_ok() {
                assert_eq!(v[0].0.peer, id_span.peer);
                assert_eq!(v.last().unwrap().0.peer, id_span.peer);
                {
                    let (block, start, _end) = v.first().unwrap();
                    let changes = block.storage().try_changes().unwrap();
                    assert!(changes[*start].id.counter <= id_span.counter.start);
                }
                {
                    let (block, _start, end) = v.last().unwrap();
                    let changes = block.storage().try_changes().unwrap();
                    assert!(changes[*end - 1].ctr_end() >= id_span.counter.end);
                    assert!(changes[*end - 1].id.counter < id_span.counter.end);
                }
            }
        }

        v.into_iter().flat_map(move |(block, start, end)| {
            (start..end).map(move |i| BlockChangeRef::from_block(block.clone(), i))
        })
    }

    /// Load and parse every block overlapping `id_span`, returning `Err` on any
    /// corrupt block before yielding changes.
    pub(super) fn try_iter_changes(
        &self,
        id_span: IdSpan,
    ) -> LoroResult<impl Iterator<Item = BlockChangeRef>> {
        let blocks = self.iter_blocks_inner(id_span, true)?;
        Ok(blocks.into_iter().flat_map(|(block, start, end)| {
            (start..end)
                .map(move |change_index| BlockChangeRef::from_block(block.clone(), change_index))
        }))
    }

    /// Read `(change_id, change_deps)` for every change overlapping `id_span` from headers
    /// without materializing `Changes` or cold blocks into `mem_parsed_kv`.
    /// When `may_have_unparsed_bodies` is set, unverified `FlushedBytes` bodies are
    /// transiently validated so corrupt history still fails closed.
    pub(crate) fn try_iter_change_headers(
        &self,
        id_span: IdSpan,
    ) -> LoroResult<Vec<(ID, Frontiers)>> {
        self.try_iter_change_headers_with_cache(id_span, None)
    }

    /// Scoped reader for repeated header lookups across cold blocks (e.g.
    /// `try_latest_critical_version_below_meet`). Keeps at most one verified
    /// `ChangesBlockHeader` per peer for the lifetime of the reader without
    /// inserting anything into `mem_parsed_kv` or retaining block bytes.
    pub(crate) fn header_reader(&self) -> ChangeHeaderReader<'_> {
        ChangeHeaderReader {
            store: self,
            cached: FxHashMap::default(),
        }
    }

    fn try_iter_change_headers_with_cache(
        &self,
        id_span: IdSpan,
        mut cache: Option<&mut CachedHeaderMap>,
    ) -> LoroResult<Vec<(ID, Frontiers)>> {
        if id_span.counter.start >= id_span.counter.end {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        if let Some(cache) = cache.as_deref() {
            if let Some(&(counter_range, ref header)) = cache.get(&id_span.peer) {
                if counter_range.0 <= id_span.counter.start
                    && id_span.counter.end <= counter_range.1
                {
                    collect_headers_from_block_header(counter_range, header, id_span, &mut out);
                    return Ok(out);
                }
            }
        }
        let kv = self.external_kv.lock();
        let inner = self.inner.lock();
        visit_cold_span_blocks_locked(
            &**kv,
            &inner,
            &self.parse_failures,
            id_span,
            |block_id, block, may_have_unparsed| {
                match block.storage() {
                    BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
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
                    BlockStorage::FlushedBytes(b) => {
                        if may_have_unparsed && !b.body_verified.load(AtomicOrdering::Acquire) {
                            b.verify_body(&self.arena)
                                .map_err(|err| self.record_parse_err(block_id, &err))?;
                        }
                        collect_headers_from_block_header(
                            block.counter_range,
                            &b.header,
                            id_span,
                            &mut out,
                        );
                        if let Some(cache) = cache.as_deref_mut() {
                            const MAX_CACHED_PEERS: usize = 64;
                            if cache.len() >= MAX_CACHED_PEERS && !cache.contains_key(&id_span.peer)
                            {
                                cache.clear();
                            }
                            cache
                                .insert(id_span.peer, (block.counter_range, Arc::clone(&b.header)));
                        }
                    }
                }
                Ok(())
            },
        )?;
        Ok(out)
    }

    /// If `id` belongs to an unparsed `FlushedBytes` block whose verified container ID table
    /// does not contain `target_cid`, return that block's exclusive end counter so
    /// container-filtered replay can skip parsing it altogether without pinning cold blocks.
    pub(crate) fn unparsed_block_skip_end_if_missing_cid(
        &self,
        id: ID,
        target_cid: &ContainerID,
    ) -> Option<Counter> {
        let skip_end = |block: &ChangesBlock, may_have_unparsed: bool| -> Option<Counter> {
            match block.storage() {
                BlockStorage::FlushedBytes(b)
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
            |_, block, may_have_unparsed| skip_end(block, may_have_unparsed),
            |inner, _block_id, b_bytes| {
                let block = ChangesBlock::from_bytes(b_bytes).ok()?;
                if !block.contains(id) {
                    return None;
                }
                skip_end(&block, inner.body_verification.may_have_unparsed())
            },
            || None,
        )
    }

    pub(super) fn get_block_that_contains(&self, id: ID) -> Option<Arc<ChangesBlock>> {
        with_block_or_kv(
            &self.inner,
            &self.external_kv,
            id,
            |_, block, _| Some(block.clone()),
            |_inner, block_id, bytes| match ChangesBlock::from_bytes(bytes) {
                Ok(block) => block.contains(id).then(|| Arc::new(block)),
                Err(err) => {
                    let _ = self.record_parse_err(block_id, &err);
                    None
                }
            },
            || None,
        )
    }

    /// Read the change containing `id` without inserting a cold block into
    /// `mem_parsed_kv` or allocating a replay cache.
    pub(crate) fn get_change_uncached(&self, id: ID) -> Option<BlockChangeRef> {
        let block = self.get_block_that_contains(id)?;
        match block.storage() {
            BlockStorage::Dirty(_) | BlockStorage::FlushedParsed { .. } => {
                let change_index = block.get_change_index_by_counter(id.counter).ok()?;
                Some(BlockChangeRef::from_block(block, change_index))
            }
            BlockStorage::FlushedBytes(bytes) => {
                let changes = match bytes.parse(&self.arena) {
                    Ok(changes) => Arc::new(changes),
                    Err(err) => {
                        let _ =
                            self.record_parse_err(ID::new(block.peer, block.counter_range.0), &err);
                        return None;
                    }
                };
                self.arena.mark_stats_dirty();
                let change_index = search_change_by_counter(&changes, id.counter).ok()?;
                Some(BlockChangeRef::from_window(changes, change_index))
            }
        }
    }

    // -------------------------------------------------------------------------
    // Fork, backend & memory management
    // -------------------------------------------------------------------------

    pub fn fork(
        &self,
        arena: SharedArena,
        merge_interval: Arc<AtomicI64>,
        vv: &VersionVector,
        frontiers: &Frontiers,
    ) -> Self {
        self.flush_dirty(vv, frontiers);
        let external_kv = Arc::new(Mutex::new(self.external_kv.lock().clone_boxed()));
        let inner = self.inner.lock();
        Self {
            inner: Arc::new(Mutex::new(ChangeStoreInner {
                start_vv: inner.start_vv.clone(),
                start_frontiers: inner.start_frontiers.clone(),
                mem_parsed_kv: OrderedMap::new(),
                retired: false,
                active_rollback: false,
                body_verification: BodyVerificationState::from_non_empty_kv(!vv.is_empty()),
                flushed_meta: inner.flushed_meta.clone(),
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

    pub(crate) fn seal_buffer(&self) {
        self.external_kv.lock().seal_buffer(None);
    }

    pub(crate) fn seal_to_paged(&self, writer: SnapshotWriter) {
        self.external_kv.lock().seal_to_paged(writer);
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
        if let Some(scans) = inner.scans.as_ref() {
            change_cache_bytes = change_cache_bytes.saturating_add(scans.estimated_bytes());
        }
        (kv_bytes, change_cache_bytes)
    }

    /// Evicts non-tail flushed blocks and downgrades remaining `FlushedParsed` blocks
    /// to detached `FlushedBytes`.
    #[cfg(test)]
    pub(super) fn compact_parsed_blocks(&self) {
        let mut inner = self.inner.lock();
        inner.invalidate_scans();
        inner.compact_keep_latest_per_peer();
    }

    /// Evicts cached blocks whose contents are already persisted identically in `external_kv`.
    ///
    /// Safe while an `import_rollback` scope or pending txn is active because any block with
    /// unpersisted mutations is `BlockStorage::Dirty`, and flushed blocks are read-only
    /// snapshots of their KV entries that reload on demand.
    pub(crate) fn evict_flushed_cached_blocks(&self) {
        let mut inner = self.inner.lock();
        inner.mem_parsed_kv.retain(|_, block| !block.is_flushed());
        inner.invalidate_scans();
    }

    // -------------------------------------------------------------------------
    // Span streaming & copy helpers
    // -------------------------------------------------------------------------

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
        let blocks = inner
            .overlapping_blocks(span)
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
                match block.storage() {
                    BlockStorage::FlushedBytes(b)
                    | BlockStorage::FlushedParsed { bytes: b, .. } => {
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
                    BlockStorage::Dirty(changes) => {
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

            block
                .with_parsed_changes(&self.arena, |slice| {
                    let start_idx =
                        search_change_by_counter(slice, span.counter.start).unwrap_or_else(|x| x);
                    for c in &slice[start_idx..] {
                        if c.id.counter >= span.counter.end {
                            break;
                        }
                        let start =
                            ((span.counter.start - c.id.counter).max(0) as usize).min(c.atom_len());
                        let end =
                            ((span.counter.end - c.id.counter).max(0) as usize).min(c.atom_len());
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
                })
                .map_err(|err| self.record_parse_err(block_id, &err))?;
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

    // -------------------------------------------------------------------------
    // Insertions & point lookups
    // -------------------------------------------------------------------------

    /// Push a new change into the change store (either merging into the peer's
    /// previous block or starting a new dirty block). Only updates `mem_parsed_kv`.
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
        let estimated_size = if change.large_map_bytes() == 0 {
            estimated_size
        } else {
            // Mark it full. Statistics already charge the value's
            // actual bytes in ParsedBytesCache.
            estimated_size.max(MAX_BLOCK_SIZE)
        };

        let id = change.id;
        let mut inner = self.inner.lock();

        if let Some((prev_id, block)) = inner.prev_for_peer_mut(id) {
            if block.counter_range.1 == change.id.counter {
                if let Some(rollback) = &mut rollback {
                    rollback.record_block_before_mutation(prev_id, block);
                }

                match block.push_change(
                    change,
                    estimated_size,
                    if is_local {
                        self.merge_interval.load(AtomicOrdering::Acquire)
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
                    block.counter_range.1 < change.id.counter && persisted == change.id.counter,
                    "counter should be continuous: cached_end={}, persisted={}, incoming={}",
                    block.counter_range.1,
                    persisted,
                    change.id.counter,
                );
            }
        }

        let stored_ts = change.timestamp;
        let update = encode_update.then(|| encode_single_change_fast_update(&change, &self.arena));
        inner
            .mem_parsed_kv
            .insert(id, Arc::new(ChangesBlock::new(change, estimated_size)));
        drop(inner);
        debug_assert!(self.get_change(id).is_some());
        (update, stored_ts)
    }

    pub fn get_change(&self, id: ID) -> Option<BlockChangeRef> {
        let block = self.get_parsed_block(id)?;
        Some(BlockChangeRef::from_block(
            block.clone(),
            // A caller's id can be below the block that was found for it.
            block.get_change_index_by_counter(id.counter).ok()?,
        ))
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
            |block_id, block, _| {
                Some(match block.storage() {
                    BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
                        let idx = block.get_change_index_by_counter(id.counter).ok()?;
                        let c = changes.get(idx)?;
                        Ok((
                            c.lamport + (id.counter - c.id.counter) as Lamport,
                            c.timestamp,
                        ))
                    }
                    BlockStorage::FlushedBytes(bytes) => {
                        Err((block_id, bytes.bytes.clone(), Some(bytes.header.clone())))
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
        Some(BlockChangeRef::from_block(block.clone(), change_index))
    }

    /// Get the change with the given peer and lamport.
    ///
    /// If not found, return the change with the greatest lamport that is smaller than the given lamport.
    pub fn get_change_by_lamport_lte(&self, idlp: IdLp) -> Option<BlockChangeRef> {
        let try_definitive_mem = |inner: &mut ChangeStoreInner| {
            let (mem_hit, upper_bound) = inner.scan_for_lamport(idlp);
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
                let Some(block_id) = decode_block_key(&key) else {
                    continue;
                };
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
                    let ans = self.parse_block_for_lamport(block_id, &mut block, idlp.lamport)?;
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
    /// Locking: this is the only access to the store that does not hold the document's op
    /// log lock, so it relies on the store's strict lock order. See
    /// `context/arena-parent-links.md`.
    pub(crate) fn creator_resolver(
        &self,
    ) -> impl Fn(&SharedArena, ID) -> CreatorOp + Send + Sync + 'static {
        let inner = Arc::downgrade(&self.inner);
        let external_kv = Arc::downgrade(&self.external_kv);
        let parse_failures = self.parse_failures.clone();
        move |arena, id| {
            let (Some(inner), Some(external_kv)) = (inner.upgrade(), external_kv.upgrade()) else {
                return CreatorOp::Absent;
            };
            match Self::load_parsed_block(&inner, &external_kv, arena, id) {
                Ok(Some(_)) => CreatorOp::Loaded,
                Ok(None) => CreatorOp::Absent,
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

    /// `Err` once a read of this store has hit a block it cannot decode or parse.
    pub(crate) fn corrupt_block_error(&self) -> LoroResult<()> {
        match &*self.parse_failures.first.lock() {
            None => Ok(()),
            Some((block_id, err)) => Err(LoroError::DecodeError(
                format!("cannot parse change block {block_id}: {err}").into_boxed_str(),
            )),
        }
    }

    pub(super) fn record_parse_err(&self, block_id: ID, err: &LoroError) -> LoroError {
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
            |block_id, block, _| {
                let parsed = block.ensure_changes(arena);
                if matches!(parsed, Ok(true)) {
                    arena.mark_stats_dirty();
                }
                parsed
                    .map(|_| Some(block.clone()))
                    .map_err(|err| (block_id, err))
            },
            |inner, block_id, b_bytes| {
                let block = ChangesBlock::from_bytes(b_bytes).map_err(|err| (block_id, err))?;
                if !block.contains(id) {
                    return Ok(None);
                }
                let mut block = Arc::new(block);
                block.ensure_changes(arena).map_err(|err| (block_id, err))?;
                inner.mem_parsed_kv.insert(block_id, block.clone());
                // Runs without the op log lock (the creator resolver), so mark stats dirty.
                arena.mark_stats_dirty();
                Ok(Some(block))
            },
            || Ok(None),
        )
    }

    /// Load all blocks that overlap with the given ID range into `mem_parsed_kv`
    /// without parsing their op bodies.
    pub(super) fn load_blocks_in_range(
        &self,
        start: Bound<ID>,
        end: Bound<ID>,
        stop_on_error: bool,
    ) -> LoroResult<()> {
        // A range wholly in a single dirty block after the persisted frontier
        // cannot overlap any other block in the immutable table.
        if let (Bound::Included(lo), Bound::Excluded(hi)) = (&start, &end) {
            if lo.peer == hi.peer && lo.counter >= 0 && lo.counter < hi.counter {
                let inner = self.inner.lock();
                if !inner.retired
                    && inner.start_vv.is_empty()
                    && inner
                        .block_containing(*lo)
                        .is_some_and(|(_, b)| !b.is_flushed() && b.counter_range.1 >= hi.counter)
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
        if inner.retired {
            return Ok(());
        }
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
        for (id, bytes) in kv
            .scan(
                start.as_ref().map(|x| x.as_slice()),
                end.as_ref().map(|x| x.as_slice()),
            )
            .filter_map(|(key, bytes)| decode_block_key(&key).map(|id| (id, bytes)))
        {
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
