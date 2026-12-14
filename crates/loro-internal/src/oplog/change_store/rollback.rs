use std::sync::Arc;

use loro_common::{Counter, FxHashMap, FxHashSet, Lamport, ID};

use super::block::{BlockStorage, ChangesBlock};
use super::{ChangeStore, ChangeStoreInner};
use crate::{
    arena::{SharedArena, SharedArenaRollback},
    op::Op,
    VersionVector,
};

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

    pub(super) fn record_block_before_mutation(&mut self, id: ID, block: &ChangesBlock) {
        let old_end = self.old_vv.get(&id.peer).copied().unwrap_or(0);
        if id.counter >= old_end {
            return;
        }

        self.blocks_before_mutation
            .entry(id)
            .or_insert_with(|| match &block.storage {
                BlockStorage::FlushedBytes(_) | BlockStorage::FlushedParsed { .. } => None,
                BlockStorage::Dirty(changes) => Some(BlockShape {
                    counter_end: block.counter_range.1,
                    lamport_end: block.lamport_range.1,
                    estimated_size: block.estimated_size,
                    n_changes: changes.len(),
                    last_change_ops: changes.last().map(|c| (c.ops.len(), c.ops.last().cloned())),
                }),
            });
    }
}

impl ChangeStore {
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
                    .storage_mut()
                    .make_dirty_changes_mut(arena)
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
                .retain(|id, block| !block.is_flushed() || !touched_peers.contains(&id.peer));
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
    /// Such a block keeps only its bytes, so the next access parses and registers again. A block
    /// parsed before the checkpoint can only refer to what was there then (its `parsed_extent`),
    /// and keeps its parsed changes. A block without bytes was built in memory from changes
    /// inserted before the import, whose containers were registered then.
    ///
    /// This happens under `inner`, where blocks are parsed. The creator resolver parses
    /// without the op log lock, so otherwise it could parse a block after the bytes are
    /// restored and before the arena is rolled back.
    pub(crate) fn rollback_arena(&self, arena: SharedArenaRollback) {
        let mut inner = self.inner.lock();
        self.rollback_arena_in(&mut inner, arena);
    }

    fn rollback_arena_in(&self, inner: &mut ChangeStoreInner, arena: SharedArenaRollback) {
        inner.invalidate_scans();
        let mut dropped_body = false;
        for block in inner.mem_parsed_kv.values_mut() {
            if let BlockStorage::FlushedParsed {
                bytes,
                parsed_extent,
                ..
            } = &block.storage
            {
                if !arena.keeps(*parsed_extent) {
                    let bytes = bytes.clone();
                    *Arc::make_mut(block).storage_mut() = BlockStorage::FlushedBytes(bytes);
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
        inner.invalidate_scans();
        inner.retired = true;
    }
}
