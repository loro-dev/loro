use std::{
    cmp::Ordering,
    ops::Deref,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
        Arc,
    },
};

use bytes::Bytes;
use loro_common::{ContainerID, Counter, HasCounterSpan, Lamport, LoroError, LoroResult, PeerID};
use once_cell::sync::OnceCell;
use rle::{HasLength, Mergable, RlePush, Sliceable};

use super::block_encode::{
    decode_block, decode_cids_in_header, decode_header, encode_block_with_header,
    ChangesBlockHeader,
};
use super::MAX_BLOCK_SIZE;
use crate::{
    arena::{ArenaExtent, SharedArena},
    change::{Change, Timestamp},
    encoding::encode_single_change_fast_update,
    estimated_size::EstimatedSize,
    op::Op,
    oplog::{loro_dag::AppDagNodeInner, AppDagNode},
    parent::register_container_and_parent_link,
    version::Frontiers,
};

#[cfg(test)]
thread_local! {
    pub(super) static BLOCK_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static PARSED_BYTES_RECOMPUTES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The three legal persistence/parsing states of a [`ChangesBlock`].
///
/// Encoding persistence directly in the enum makes impossible states
/// unrepresentable: an unflushed block always holds parsed changes and has no
/// wire copy, while a flushed block always retains its wire copy (and tracks
/// `parsed_extent` only when parsed changes are also cached).
#[derive(Clone)]
pub(crate) enum BlockStorage {
    /// Unflushed in-memory changes; not yet persisted in `external_kv`.
    Dirty(Arc<Vec<Change>>),
    /// Persisted in `external_kv`; raw wire bytes only (lazy body).
    FlushedBytes(ChangesBlockBytes),
    /// Persisted in `external_kv` and parsed into changes.
    /// `parsed_extent` records where the arena reached when `changes` was
    /// parsed so `ChangeStore::rollback_arena` can drop only post-checkpoint
    /// bodies back to `FlushedBytes`.
    FlushedParsed {
        changes: Arc<Vec<Change>>,
        bytes: ChangesBlockBytes,
        parsed_extent: ArenaExtent,
    },
}

impl std::fmt::Debug for BlockStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockStorage::Dirty(changes) => {
                f.debug_tuple("BlockStorage::Dirty").field(changes).finish()
            }
            BlockStorage::FlushedBytes(_) => f.debug_tuple("BlockStorage::FlushedBytes").finish(),
            BlockStorage::FlushedParsed { changes, .. } => f
                .debug_tuple("BlockStorage::FlushedParsed")
                .field(changes)
                .finish(),
        }
    }
}

impl BlockStorage {
    #[inline]
    pub(super) fn is_flushed(&self) -> bool {
        !matches!(self, BlockStorage::Dirty(_))
    }

    pub(crate) fn try_changes(&self) -> Option<&Vec<Change>> {
        match self {
            BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
                Some(changes)
            }
            BlockStorage::FlushedBytes(_) => None,
        }
    }

    pub(super) fn iter_dag_nodes(&self) -> Vec<AppDagNode> {
        match self {
            BlockStorage::Dirty(c) | BlockStorage::FlushedParsed { changes: c, .. } => {
                dag_nodes_from_changes(c)
            }
            BlockStorage::FlushedBytes(b) => {
                b.ensure_header().unwrap();
                dag_nodes_from_header(b.header.get().unwrap()).unwrap()
            }
        }
    }

    /// Transition into `Dirty` and return a mutable handle to its changes.
    /// Callers must only invoke this once committed to mutating the block.
    pub(super) fn make_dirty_changes_mut(
        &mut self,
        arena: &SharedArena,
    ) -> LoroResult<&mut Arc<Vec<Change>>> {
        match self {
            BlockStorage::Dirty(changes) => Ok(changes),
            BlockStorage::FlushedParsed { changes, .. } => {
                let changes = std::mem::take(changes);
                *self = BlockStorage::Dirty(changes);
                let BlockStorage::Dirty(changes) = self else {
                    unreachable!()
                };
                Ok(changes)
            }
            BlockStorage::FlushedBytes(bytes) => {
                let changes = bytes.parse(arena)?;
                *self = BlockStorage::Dirty(Arc::new(changes));
                let BlockStorage::Dirty(changes) = self else {
                    unreachable!()
                };
                Ok(changes)
            }
        }
    }
}

/// It's cheap to clone this struct because it's cheap to clone the bytes.
#[derive(Clone)]
pub(crate) struct ChangesBlockBytes {
    pub(super) bytes: Bytes,
    pub(super) header: OnceCell<Arc<ChangesBlockHeader>>,
    pub(super) body_verified: Arc<AtomicBool>,
}

impl ChangesBlockBytes {
    pub(super) fn new(bytes: Bytes) -> Self {
        Self {
            header: OnceCell::new(),
            bytes,
            body_verified: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn ensure_header(&self) -> LoroResult<()> {
        self.header
            .get_or_try_init(|| decode_header(&self.bytes).map(Arc::new))?;
        Ok(())
    }

    pub(super) fn ensure_cids(&self) -> LoroResult<&[ContainerID]> {
        self.ensure_header()?;
        let header = self.header.get().unwrap();
        decode_cids_in_header(&self.bytes, header)
    }

    pub(super) fn verify_body(&self, arena: &SharedArena) -> LoroResult<()> {
        if self.body_verified.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        self.parse(arena)?;
        Ok(())
    }

    pub(super) fn parse(&self, arena: &SharedArena) -> LoroResult<Vec<Change>> {
        #[cfg(test)]
        BLOCK_PARSES.with(|n| n.set(n.get() + 1));
        self.ensure_header()?;
        let ans: Vec<Change> =
            decode_block(&self.bytes, arena, self.header.get().map(|h| h.as_ref()))?;
        for c in ans.iter() {
            // PERF: This can be made faster (low priority)
            register_container_and_parent_link(arena, c);
        }
        self.body_verified.store(true, AtomicOrdering::Release);
        Ok(ans)
    }

    pub(super) fn serialize(changes: &[Change], arena: &SharedArena) -> Self {
        let (bytes, header) = encode_block_with_header(changes, arena);
        Self {
            bytes: Bytes::from(bytes),
            header: OnceCell::with_value(Arc::new(header)),
            body_verified: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(super) fn len_changes(&self) -> usize {
        self.ensure_header().unwrap();
        self.header.get().unwrap().n_changes
    }
}

/// The `change_cache_bytes` contribution of a block's parsed changes: change and
/// op structs plus each op's [`Op::payload_heap_bytes`]. Computed when statistics
/// first need it after the block's content last changed, so repeated statistics
/// do not walk every op of every cached block.
#[derive(Debug)]
pub(super) struct ParsedBytesCache(AtomicUsize);

impl ParsedBytesCache {
    const UNCOMPUTED: usize = usize::MAX;

    pub(super) fn change_bytes(change: &Change) -> usize {
        change.ops.iter().map(Op::payload_heap_bytes).fold(
            std::mem::size_of::<Change>()
                .saturating_add(change.ops.len().saturating_mul(std::mem::size_of::<Op>())),
            usize::saturating_add,
        )
    }

    pub(super) fn get_or_compute(&self, changes: &[Change]) -> usize {
        let cached = self.0.load(AtomicOrdering::Relaxed);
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
        self.0.store(bytes, AtomicOrdering::Relaxed);
        bytes
    }

    pub(super) fn invalidate(&mut self) {
        *self.0.get_mut() = Self::UNCOMPUTED;
    }
}

impl Default for ParsedBytesCache {
    fn default() -> Self {
        Self(AtomicUsize::new(Self::UNCOMPUTED))
    }
}

impl Clone for ParsedBytesCache {
    fn clone(&self) -> Self {
        Self(AtomicUsize::new(self.0.load(AtomicOrdering::Relaxed)))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ChangesBlock {
    pub(super) peer: PeerID,
    pub(super) counter_range: (Counter, Counter),
    pub(super) lamport_range: (Lamport, Lamport),
    /// Estimated size of the block in bytes.
    pub(super) estimated_size: usize,
    pub(super) storage: BlockStorage,
    /// Memory of the parsed changes in `storage`. Every mutation of `storage`
    /// goes through [`ChangesBlock::storage_mut`], which clears it.
    parsed_bytes: ParsedBytesCache,
}

impl ChangesBlock {
    pub(super) fn new(change: Change, estimated_size: usize) -> Self {
        let atom_len = change.atom_len();
        let counter_range = (change.id.counter, change.id.counter + atom_len as Counter);
        let lamport_range = (change.lamport, change.lamport + atom_len as Lamport);
        let peer = change.id.peer;
        Self {
            peer,
            counter_range,
            lamport_range,
            estimated_size,
            storage: BlockStorage::Dirty(Arc::new(vec![change])),
            parsed_bytes: ParsedBytesCache::default(),
        }
    }

    /// Decode the block header and wrap the wire bytes as a flushed lazy block.
    /// Once the header is valid, a small block is copied out of its backing KV
    /// block (`detach_small_kv_value`) so retaining the block cannot pin a
    /// larger SSTable data block.
    pub(super) fn from_bytes(bytes: Bytes) -> LoroResult<Self> {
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
        Ok(Self {
            peer,
            estimated_size: len,
            counter_range,
            lamport_range,
            storage: BlockStorage::FlushedBytes(bytes),
            parsed_bytes: ParsedBytesCache::default(),
        })
    }

    #[inline]
    pub(super) fn is_flushed(&self) -> bool {
        self.storage.is_flushed()
    }

    /// The only way to change `storage`: clears the cached parsed-change bytes.
    pub(super) fn storage_mut(&mut self) -> &mut BlockStorage {
        self.parsed_bytes.invalidate();
        &mut self.storage
    }

    /// Use the same accounting for resident blocks and temporary replay blocks.
    pub(super) fn estimated_memory_bytes(&self) -> usize {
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
        let content_bytes = match &self.storage {
            BlockStorage::Dirty(changes) => parsed_bytes(changes),
            BlockStorage::FlushedBytes(b) => raw_bytes(b),
            BlockStorage::FlushedParsed { changes, bytes, .. } => {
                parsed_bytes(changes).saturating_add(raw_bytes(bytes))
            }
        };
        base.saturating_add(content_bytes)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn push_change(
        self: &mut Arc<Self>,
        mut change: Change,
        new_change_size: usize,
        merge_interval: i64,
        arena: &SharedArena,
        encode_update: bool,
    ) -> Result<(Option<Vec<u8>>, Timestamp), Change> {
        if self.counter_range.1 != change.id.counter {
            return Err(change);
        }

        let is_full = new_change_size + self.estimated_size > MAX_BLOCK_SIZE;
        // Reject full blocks BEFORE touching `self.storage` or clearing
        // `FlushedBytes`/`FlushedParsed`: a full block can only accept a
        // single-op change that merges into its last op.
        if is_full && change.ops.len() != 1 {
            return Err(change);
        }

        // Parse non-destructively first so that if a full flushed block turns
        // out not to be mergeable we return `Err(change)` with its flushed
        // state and wire bytes completely intact.
        self.ensure_changes(arena).unwrap();
        let can_merge = self
            .storage
            .try_changes()
            .and_then(|cs| cs.last())
            .is_some_and(|last| {
                last.can_merge_right(&change, merge_interval)
                    && (!is_full || last.ops.last().unwrap().is_mergable(&change.ops[0], &()))
            });
        if is_full && !can_merge {
            return Err(change);
        }

        let atom_len = change.atom_len();
        let next_lamport = change.lamport + atom_len as Lamport;
        let next_counter = change.id.counter + atom_len as Counter;

        let this = Arc::make_mut(self);
        this.parsed_bytes.invalidate();
        let changes = Arc::make_mut(this.storage.make_dirty_changes_mut(arena).unwrap());
        let mut added_size = 0usize;
        let (update, stored_ts) = if can_merge {
            let last = changes.last_mut().unwrap();
            let stored_ts = last.timestamp;
            let start = (change.id.counter - last.id.counter) as usize;
            // A delete run can change direction when it coalesces across
            // the boundary. Encode its stored slice to retain the op bytes.
            let coalescing_delete = matches!(
                change.ops[0].content,
                crate::op::InnerContent::List(
                    crate::container::list::list_op::InnerListOp::Delete(_)
                )
            ) && last.ops.last().unwrap().is_mergable(&change.ops[0], &());
            let before_merge = (encode_update && !coalescing_delete).then(|| {
                change.timestamp = last.timestamp;
                change.deps = Frontiers::from_id(change.id.inc(-1));
                encode_single_change_fast_update(&change, arena)
            });
            for op in change.ops.into_iter() {
                let size = op.estimate_storage_size();
                if !last.ops.push(op) {
                    added_size += size;
                }
            }
            let update = if let Some(bytes) = before_merge {
                debug_assert_eq!(
                    bytes,
                    encode_single_change_fast_update(&last.slice(start, start + atom_len), arena)
                );
                Some(bytes)
            } else {
                encode_update.then(|| {
                    encode_single_change_fast_update(&last.slice(start, start + atom_len), arena)
                })
            };
            (update, stored_ts)
        } else {
            added_size = new_change_size;
            let stored_ts = change.timestamp;
            let update = encode_update.then(|| encode_single_change_fast_update(&change, arena));
            changes.push(change);
            (update, stored_ts)
        };

        this.estimated_size += added_size;
        this.counter_range.1 = next_counter;
        this.lamport_range.1 = next_lamport;
        Ok((update, stored_ts))
    }

    pub(super) fn flush_to_bytes(self: &mut Arc<Self>, arena: &SharedArena) -> ChangesBlockBytes {
        let bytes = match &self.storage {
            BlockStorage::FlushedBytes(bytes) => return bytes.clone(),
            BlockStorage::FlushedParsed { bytes, .. } => bytes.clone(),
            BlockStorage::Dirty(changes) => ChangesBlockBytes::serialize(changes, arena),
        };
        let this = Arc::make_mut(self);
        *this.storage_mut() = BlockStorage::FlushedBytes(bytes.clone());
        bytes
    }

    pub(super) fn ensure_changes(self: &mut Arc<Self>, arena: &SharedArena) -> LoroResult<()> {
        match &self.storage {
            BlockStorage::Dirty(_) | BlockStorage::FlushedParsed { .. } => Ok(()),
            BlockStorage::FlushedBytes(bytes) => {
                let changes = bytes.parse(arena)?;
                let bytes = bytes.clone();
                let this = Arc::make_mut(self);
                *this.storage_mut() = BlockStorage::FlushedParsed {
                    changes: Arc::new(changes),
                    bytes,
                    parsed_extent: arena.extent(),
                };
                Ok(())
            }
        }
    }

    /// Borrow parsed changes without mutating `self` or inserting parsed bodies
    /// into a shared `FlushedBytes` block.
    pub(super) fn with_parsed_changes<R>(
        &self,
        arena: &SharedArena,
        f: impl FnOnce(&[Change]) -> R,
    ) -> LoroResult<R> {
        match &self.storage {
            BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
                Ok(f(changes.as_slice()))
            }
            BlockStorage::FlushedBytes(bytes) => {
                let parsed = bytes.parse(arena)?;
                Ok(f(&parsed))
            }
        }
    }

    pub(super) fn get_change_index_by_counter(&self, counter: Counter) -> Result<usize, usize> {
        search_change_by_counter(self.storage.try_changes().unwrap(), counter)
    }

    pub(super) fn get_change_index_by_lamport_lte(&self, lamport: Lamport) -> Option<usize> {
        let changes = self.storage.try_changes().unwrap();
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
            Err(idx) => idx.checked_sub(1),
        }
    }

    pub fn change_num(&self) -> usize {
        match &self.storage {
            BlockStorage::Dirty(c) | BlockStorage::FlushedParsed { changes: c, .. } => c.len(),
            BlockStorage::FlushedBytes(b) => b.len_changes(),
        }
    }
}

/// Ownership backing a [`BlockChangeRef`] or [`BlockOpRef`].
///
/// Separating `Store` blocks from transient `Window` slices guarantees by type
/// that a trimmed replay window can never be inserted into `SparseBlockCache`.
#[derive(Clone, Debug)]
pub(super) enum BlockOwner {
    Store(Arc<ChangesBlock>),
    Window(Arc<Vec<Change>>),
}

impl BlockOwner {
    #[inline]
    pub(super) fn changes(&self) -> &[Change] {
        match self {
            BlockOwner::Store(block) => block.storage.try_changes().unwrap().as_slice(),
            BlockOwner::Window(changes) => changes.as_slice(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BlockChangeRef {
    pub(super) owner: BlockOwner,
    pub(super) change_index: usize,
}

impl Deref for BlockChangeRef {
    type Target = Change;
    fn deref(&self) -> &Change {
        &self.owner.changes()[self.change_index]
    }
}

impl BlockChangeRef {
    pub(super) fn from_block(block: Arc<ChangesBlock>, change_index: usize) -> Self {
        Self {
            owner: BlockOwner::Store(block),
            change_index,
        }
    }

    pub(super) fn from_window(changes: Arc<Vec<Change>>, change_index: usize) -> Self {
        Self {
            owner: BlockOwner::Window(changes),
            change_index,
        }
    }

    pub(crate) fn get_op_with_counter(&self, counter: Counter) -> Option<BlockOpRef> {
        if counter >= self.ctr_end() {
            return None;
        }

        let index = self.ops.search_atom_index(counter);
        Some(BlockOpRef {
            owner: self.owner.clone(),
            change_index: self.change_index,
            op_index: index,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BlockOpRef {
    owner: BlockOwner,
    change_index: usize,
    op_index: usize,
}

impl Deref for BlockOpRef {
    type Target = Op;

    fn deref(&self) -> &Op {
        &self.owner.changes()[self.change_index].ops[self.op_index]
    }
}

impl BlockOpRef {
    pub fn lamport(&self) -> Lamport {
        let change = &self.owner.changes()[self.change_index];
        let op = &change.ops[self.op_index];
        (op.counter - change.id.counter) as Lamport + change.lamport
    }
}

pub(super) fn search_change_by_counter(
    changes: &[Change],
    counter: Counter,
) -> Result<usize, usize> {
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

pub(super) fn dag_nodes_from_changes(changes: &[Change]) -> Vec<AppDagNode> {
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

pub(super) fn dag_nodes_from_header(header: &ChangesBlockHeader) -> Option<Vec<AppDagNode>> {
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
pub(super) fn debug_dag_nodes_of_block(block: &ChangesBlock) -> super::DebugHeaderNodes {
    match &block.storage {
        BlockStorage::Dirty(changes) | BlockStorage::FlushedParsed { changes, .. } => {
            super::DebugHeaderNodes::Found(dag_nodes_from_changes(changes))
        }
        BlockStorage::FlushedBytes(bytes) => decode_header(&bytes.bytes)
            .ok()
            .and_then(|header| dag_nodes_from_header(&header))
            .map_or(
                super::DebugHeaderNodes::Unreadable,
                super::DebugHeaderNodes::Found,
            ),
    }
}
