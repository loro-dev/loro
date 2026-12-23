use std::sync::Arc;

use loro_common::{FxHashMap, FxHashSet, ID};

use super::block::{BlockCheckpoint, ChangesBlock};
use super::{ChangeStore, ChangeStoreInner};
use crate::{
    arena::{SharedArena, SharedArenaRollback},
    VersionVector,
};

#[derive(Debug)]
pub(crate) struct ChangeStoreRollback {
    old_vv: Arc<VersionVector>,
    /// Pre-scope blocks that an import appended to, keyed by block id. `None` means the
    /// block was flushed, so its KV copy is the pre-scope version.
    blocks_before_mutation: FxHashMap<ID, Option<BlockCheckpoint>>,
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
            .or_insert_with(|| block.checkpoint());
    }
}

impl ChangeStore {
    pub(crate) fn begin_rollback(&self) {
        let mut inner = self.inner.lock();
        assert!(
            !inner.active_rollback,
            "nested ChangeStore rollback scopes are not allowed"
        );
        inner.active_rollback = true;
    }

    pub(crate) fn commit_rollback(&self) {
        self.inner.lock().active_rollback = false;
    }

    /// Rolls back the store and the arena (to `arena`, the checkpoint taken when the import
    /// began). See [`Self::rollback_arena`].
    pub(crate) fn rollback_import(
        &self,
        rollback: ChangeStoreRollback,
        arena: SharedArenaRollback,
    ) {
        let mut inner = self.inner.lock();
        inner.active_rollback = false;
        let kept_vv = rollback.old_vv.clone();
        Self::rollback_changes_in(&self.arena, &mut inner, rollback);
        self.rollback_arena_in(&mut inner, arena, Some(&kept_vv));
    }

    /// [`Self::rollback_import`] without rolling the arena back: everything registered in it
    /// since the scope began stays registered. For a scope that only held changes whose
    /// containers were registered before it (a rolled back local transaction), where freeing
    /// the registrations made while undoing it from the state would leave state entries at
    /// freed indices.
    pub(crate) fn rollback_import_keeping_arena(&self, rollback: ChangeStoreRollback) {
        let mut inner = self.inner.lock();
        inner.active_rollback = false;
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

        for (id, checkpoint) in rollback.blocks_before_mutation {
            touched_peers.insert(id.peer);
            let Some(checkpoint) = checkpoint else {
                // Flushed before the scope: the KV copy is the pre-scope block.
                inner.mem_parsed_kv.remove(&id);
                continue;
            };
            let block = inner
                .mem_parsed_kv
                .get_mut(&id)
                .expect("a block appended to during the scope stays cached");
            Arc::make_mut(block).restore_checkpoint(checkpoint, arena);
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
        // Decode and preflight have not added anything to history.
        self.rollback_arena_in(&mut inner, arena, None);
    }

    fn rollback_arena_in(
        &self,
        inner: &mut ChangeStoreInner,
        arena: SharedArenaRollback,
        kept_vv: Option<&VersionVector>,
    ) {
        inner.invalidate_scans();
        let mut dropped_body = false;
        for block in inner.mem_parsed_kv.values_mut() {
            dropped_body |= block.downgrade_parsed_if(|extent| !arena.keeps(extent));
        }
        if dropped_body
            || matches!(
                inner.body_verification,
                super::BodyVerificationState::Verified { extent } if !arena.keeps(extent)
            )
        {
            inner.body_verification = super::BodyVerificationState::Unverified;
        }
        self.arena.rollback(arena, kept_vv);
    }

    /// Rolls the arena back to `arena` after the op log replaced this store (a failed
    /// snapshot import), and stops loading from it. A creator resolver that reached this store
    /// before the replacement then finds nothing instead of registering containers of the
    /// discarded history in the arena.
    pub(crate) fn retire(&self, arena: SharedArenaRollback) {
        let mut inner = self.inner.lock();
        // A failed snapshot bootstrap restores an empty applied history.
        self.arena.rollback(arena, Some(&VersionVector::default()));
        inner.mem_parsed_kv.clear();
        inner.invalidate_scans();
        inner.active_rollback = false;
        inner.retired = true;
    }
}
