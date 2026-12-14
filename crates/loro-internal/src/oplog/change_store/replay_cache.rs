use std::sync::Arc;

use loro_common::{Counter, FxHashMap, HasCounterSpan, PeerID, ID};

use super::block::{
    search_change_by_counter, BlockChangeRef, BlockOwner, ChangesBlock, ParsedBytesCache,
};
use super::ChangeStore;
use crate::{
    change::Change,
    container::list::list_op::InnerListOp,
    op::{InnerContent, ValueSlice},
};

/// Temporary decoded history shared across the active peers of a single replay.
/// The byte budget limits the number of cached entries.
struct ReplayCache {
    budget: usize,
    entries: smallvec::SmallVec<[ReplayEntry; 2]>,
    // Stay inline on small replays. After spilling, maintain the index
    // even if the number of peers later falls below the inline capacity.
    index: FxHashMap<PeerID, usize>,
    hand: usize,
    used: usize,
    under_pressure: bool,
    tick: usize,
}

struct ReplayEntry {
    peer: PeerID,
    counter_range: (Counter, Counter),
    owner: BlockOwner,
    bytes: usize,
    referenced: bool,
    last_read: usize,
}

impl ReplayCache {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            entries: smallvec::SmallVec::new(),
            index: FxHashMap::default(),
            hand: 0,
            used: 0,
            under_pressure: false,
            tick: 0,
        }
    }

    fn find(&self, peer: PeerID) -> Option<usize> {
        if self.index.is_empty() {
            self.entries.iter().position(|e| e.peer == peer)
        } else {
            self.index.get(&peer).copied()
        }
    }

    fn remove(&mut self, i: usize) {
        let old = self.entries.swap_remove(i);
        self.used -= old.bytes;
        if !self.index.is_empty() {
            self.index.remove(&old.peer);
            if let Some(moved) = self.entries.get(i) {
                self.index.insert(moved.peer, i);
            }
        }
    }

    /// Look up `id` in the cache. On miss, evicts any stale entry for `id.peer`
    /// and returns `Err(active_peers)` describing the peer concurrency estimate
    /// for sizing a newly fetched block.
    fn get(&mut self, id: ID) -> Result<Option<BlockChangeRef>, usize> {
        self.tick = self.tick.wrapping_add(1);
        let mut active = self.entries.len() + 1;
        if let Some(i) = self.find(id.peer) {
            let entry = &mut self.entries[i];
            if (entry.counter_range.0..entry.counter_range.1).contains(&id.counter) {
                entry.referenced = true;
                entry.last_read = self.tick;
                return Ok(search_change_by_counter(entry.owner.changes(), id.counter)
                    .ok()
                    .map(|change_index| BlockChangeRef {
                        owner: entry.owner.clone(),
                        change_index,
                    }));
            }
            // At most this many peers could have been read since the
            // last hit. Let a now-sequential reader use full blocks again.
            active = (active - 1).min(self.tick.wrapping_sub(entry.last_read).max(1));
            self.remove(i);
        }
        Err(active)
    }

    /// Insert a freshly fetched block (windowing it under memory pressure when
    /// privately owned) and return the [`BlockChangeRef`] for `change_index`.
    fn insert_block(
        &mut self,
        peer: PeerID,
        block: Arc<ChangesBlock>,
        mut change_index: usize,
        active_peers: usize,
    ) -> BlockChangeRef {
        let mut counter_range = block.counter_range;
        let mut bytes = block.estimated_memory_bytes();
        let mut owner = BlockOwner::Store(block);
        // Oversized values are owned only by the caller. They should
        // neither displace the other peers nor stay alive between reads.
        if bytes <= self.budget {
            // An LRU of full blocks misses on every turn of a round-robin
            // workload just beyond capacity. On pressure, divide space
            // among the active peers and keep the next changes of each.
            self.under_pressure |= self.used > self.budget - bytes;
            if self.under_pressure {
                let share = self.budget / active_peers.next_power_of_two();
                if bytes > share {
                    owner = match owner {
                        BlockOwner::Store(store_block) => {
                            match extract_replay_window(store_block, change_index, share) {
                                Ok(window) => {
                                    counter_range = window.counter_range;
                                    change_index = 0;
                                    bytes = window.bytes;
                                    BlockOwner::Window(window.changes)
                                }
                                Err(store_block) => BlockOwner::Store(store_block),
                            }
                        }
                        other => other,
                    };
                }
            }
            self.insert_entry(peer, counter_range, owner.clone(), bytes);
        }
        BlockChangeRef {
            owner,
            change_index,
        }
    }

    fn insert_entry(
        &mut self,
        peer: PeerID,
        counter_range: (Counter, Counter),
        owner: BlockOwner,
        bytes: usize,
    ) {
        // Give a reused block a second chance without moving a queue on
        // every hit. Advance even on eviction: swap_remove brings a newer
        // entry to this slot, which must not become the next victim.
        while self.used > self.budget - bytes {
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
            self.index
                .extend(self.entries.iter().enumerate().map(|(i, e)| (e.peer, i)));
        }
        if !self.index.is_empty() {
            self.index.insert(peer, i);
        }
        self.entries.push(ReplayEntry {
            peer,
            counter_range,
            owner,
            bytes,
            referenced: false,
            last_read: self.tick,
        });
        self.used += bytes;
    }
}

#[derive(Debug)]
pub(super) struct ReplayWindow {
    pub(super) counter_range: (Counter, Counter),
    pub(super) changes: Arc<Vec<Change>>,
    pub(super) bytes: usize,
}

/// A causal replay visits a peer in increasing counter order. Other callers
/// can still seek backwards: the shortened range forces a miss.
///
/// Extracts a detached [`Vec<Change>`] window only from privately decoded
/// cold blocks (`Arc::get_mut` succeeds), never from a block shared with
/// `mem_parsed_kv` or a previous caller. Returning an `Arc<Vec<Change>>`
/// (rather than a mutated `ChangesBlock`) guarantees by type that a trimmed
/// window can never re-enter the document store.
pub(super) fn extract_replay_window(
    block: Arc<ChangesBlock>,
    start: usize,
    share: usize,
) -> Result<ReplayWindow, Arc<ChangesBlock>> {
    // Check whether the window can fit at least one change before consuming `block`,
    // so `Err(block)` always returns the original block intact.
    let overhead = std::mem::size_of::<Vec<Change>>() + 64;
    let remaining = share.saturating_sub(overhead);
    let end = {
        let Some(changes) = block.storage().try_changes() else {
            return Err(block);
        };
        let mut left = remaining;
        let mut end = start;
        for change in &changes[start..] {
            let bytes = ParsedBytesCache::change_bytes(change);
            if bytes > left {
                break;
            }
            left -= bytes;
            end += 1;
        }
        end
    };
    if end == start {
        return Err(block);
    }
    let mut changes = block.into_unique_flushed_changes()?;
    let payload_bytes: usize = changes[start..end]
        .iter()
        .map(ParsedBytesCache::change_bytes)
        .fold(0usize, usize::saturating_add);
    let counter_range = (changes[start].id.counter, changes[end - 1].ctr_end());
    let mut window: Vec<_> = changes.drain(start..end).collect();
    // A tracker may hold a single insert past the end of the window.
    // Keeping the original backing buffers pins one full decoded slab
    // per window when replay visits the same encoded block repeatedly.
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
    Ok(ReplayWindow {
        counter_range,
        changes: Arc::new(window),
        bytes: overhead.saturating_add(payload_bytes),
    })
}

impl ChangeStore {
    /// Replaying concurrent history can switch peers on every change. Keep
    /// a window of each active peer's history for this replay only. Never
    /// add cold blocks to the document cache or replace a resident block.
    pub(crate) fn replay_reader(&self) -> impl FnMut(ID) -> Option<BlockChangeRef> + '_ {
        self.replay_reader_with_budget(2 * 1024 * 1024)
    }

    pub(super) fn replay_reader_with_budget(
        &self,
        budget: usize,
    ) -> impl FnMut(ID) -> Option<BlockChangeRef> + '_ {
        let mut cache = ReplayCache::new(budget);
        move |id| {
            let active = match cache.get(id) {
                Ok(hit) => return hit,
                Err(active) => active,
            };

            let mut block = self.get_block_that_contains(id)?;
            match block.ensure_changes(&self.arena) {
                Ok(parsed) => {
                    if parsed {
                        self.arena.mark_stats_dirty();
                    }
                }
                Err(e) => {
                    let _ = self.record_parse_err(ID::new(block.peer, block.counter_range.0), &e);
                    return None;
                }
            }
            let change_index = block.get_change_index_by_counter(id.counter).ok()?;
            Some(cache.insert_block(id.peer, block, change_index, active))
        }
    }
}
