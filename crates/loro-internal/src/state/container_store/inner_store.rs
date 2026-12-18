use crate::{
    arena::{LoadAllFlag, SharedArena},
    configure::Configure,
    container::idx::ContainerIdx,
    kv_store::SharedBlockCache,
    state::{
        container_store::FRONTIERS_KEY, ContainerCreationContext, ContainerState,
        FractionalIndexSetting, State,
    },
    sync::AtomicU64,
    utils::kv_wrapper::KvWrapper,
    version::Frontiers,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{kv_store::KvStore, sync::Mutex};
use bytes::Bytes;
use loro_common::{ContainerID, ContainerType, LoroResult, LoroValue};
use loro_common::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::sync::Arc;

use super::container_wrapper::{ContainerWrapper, ListReadView, MapReadView};

const PAGE_SIZE: usize = 64;
const REFAULT_WINDOW_EPOCHS: u64 = 4;
const REFAULT_COOLDOWN_EPOCHS: u64 = 16;
const MAX_REFAULT_TRACKED: usize = 512;

/// Bounded FIFO-evicting `ContainerIdx -> u64` epoch table.
/// Each insert gets a monotonic `seq` so tombstones left by `remove()`/`retain()`
/// can never alias a later re-insert of the same `idx` at the same `epoch`.
struct BoundedEpochMap<const CAP: usize> {
    map: FxHashMap<ContainerIdx, (u64, u64)>,
    order: VecDeque<(ContainerIdx, u64)>,
    next_seq: u64,
}

impl<const CAP: usize> Default for BoundedEpochMap<CAP> {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
            order: VecDeque::new(),
            next_seq: 1,
        }
    }
}

impl<const CAP: usize> BoundedEpochMap<CAP> {
    fn upsert(&mut self, idx: ContainerIdx, epoch: u64, keep_max: bool) {
        let seq = self.next_seq;
        if let Some((existing_epoch, existing_seq)) = self.map.get_mut(&idx) {
            let next = if keep_max {
                (*existing_epoch).max(epoch)
            } else {
                epoch
            };
            if next == *existing_epoch {
                return;
            }
            self.next_seq = self.next_seq.wrapping_add(1);
            *existing_epoch = next;
            *existing_seq = seq;
        } else {
            while self.map.len() >= CAP {
                let Some((old_idx, old_seq)) = self.order.pop_front() else {
                    break;
                };
                if self.map.get(&old_idx).map(|&(_, s)| s) == Some(old_seq) {
                    self.map.remove(&old_idx);
                }
            }
            self.next_seq = self.next_seq.wrapping_add(1);
            self.map.insert(idx, (epoch, seq));
        }
        self.order.push_back((idx, seq));
        if self.order.len() > CAP * 2 {
            self.order
                .retain(|(i, s)| self.map.get(i).map(|&(_, cur)| cur) == Some(*s));
        }
    }

    #[inline]
    fn get(&self, idx: &ContainerIdx) -> Option<u64> {
        self.map.get(idx).map(|&(epoch, _)| epoch)
    }

    #[inline]
    fn remove(&mut self, idx: &ContainerIdx) -> Option<u64> {
        self.map.remove(idx).map(|(epoch, _)| epoch)
    }

    fn retain(&mut self, mut f: impl FnMut(&ContainerIdx, &mut u64) -> bool) {
        self.map.retain(|idx, (epoch, _)| f(idx, epoch));
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DemoteResult {
    pub reclaimed_bytes: usize,
    pub blocked_by_protection: bool,
    pub had_refaults: bool,
}

#[cfg(test)]
thread_local! {
    static PAGE_STATS_RECOMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COLD_STATE_DEMOTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn cold_state_demotions_for_test() -> usize {
    COLD_STATE_DEMOTIONS.with(|n| n.get())
}

#[cfg(test)]
pub(crate) fn reset_cold_state_demotions_for_test() {
    COLD_STATE_DEMOTIONS.with(|n| n.set(0));
}

#[derive(Debug)]
struct StorePage {
    slots: Vec<Option<ContainerWrapper>>, // length <= PAGE_SIZE
    live_count: u8,
    cached_state_bytes: std::cell::Cell<Option<usize>>,
}

impl StorePage {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            live_count: 0,
            cached_state_bytes: std::cell::Cell::new(None),
        }
    }

    fn state_bytes(&self) -> usize {
        if let Some(bytes) = self.cached_state_bytes.get() {
            return bytes;
        }
        #[cfg(test)]
        PAGE_STATS_RECOMPUTES.with(|n| n.set(n.get() + 1));
        let bytes = self
            .slots
            .iter()
            .flatten()
            .filter(|c| c.is_materialized_state())
            .map(|c| c.estimated_state_bytes())
            .sum();
        self.cached_state_bytes.set(Some(bytes));
        bytes
    }

    fn overhead_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.slots.capacity() * std::mem::size_of::<Option<ContainerWrapper>>()
    }
}

/// The invariants about this struct:
///
/// - `kv` is either the same or older than `pages`.
/// - `pages` is a cache over `kv`: every container in `kv` is either present in
///   `pages` or was evicted from it by the bounded decoded-value cache
///   (see `Configure::decoded_value_cache_limit`). Evicted entries are re-created from
///   `kv` on the next access, so lookups must always fall back to `kv` on a
///   `pages` miss, regardless of `load_state`.
/// - `load_state == AllLoaded` means every `kv` entry was materialized into
///   `pages` at some point; it does NOT mean `pages` is still complete. Once
///   `evicted_since_full_load` is set, `load_all()` must re-scan `kv`.
///
/// Invariants: it should be agnostic to the users of this struct whether a container is stored in `kv` or `pages`
pub(crate) struct InnerStore {
    pub(super) arena: SharedArena,
    pages: Vec<Option<Box<StorePage>>>,
    live_pages: usize,
    kv: KvWrapper,
    load_state: LoadState,
    pub(super) config: Configure,
    pub(super) peer: Arc<AtomicU64>,
    /// FIFO (with a second-chance bit on each wrapper) of containers whose
    /// decoded value is currently cached in `store`. Bounded by
    /// `Configure::decoded_value_cache_limit()`. Entries may be stale (the wrapper was
    /// dropped or materialized into a full state); eviction skips those.
    /// Cached value queue bounded by `decoded_value_cache_limit()` and
    /// `decoded_value_cache_bytes_limit()`.
    value_cache_queue: VecDeque<ContainerIdx>,
    /// Approximate heap bytes currently held by wrappers tracked in `value_cache_queue`.
    value_cache_bytes: usize,
    /// Clock hand for three-pass cold state demotion (`demote_cold_states`).
    demote_clock_hand: usize,
    /// Whether `self.arena` already has a KV parent resolver pointing at `self.kv`.
    parent_resolver_installed: bool,
    /// Stack of active created-container journals so nested rollback scopes
    /// can roll back independently or merge into an enclosing scope on success.
    created_journal_stack: Vec<Vec<ContainerIdx>>,
    /// Monotonic counter incremented per actual `demote_cold_states` sweep.
    demote_epoch: u64,
    /// Monotonic counter bumped across transactions / diff applications / direct imports.
    access_epoch: u64,
    /// Bounded recent soft-demotion history (`ContainerIdx -> demote_epoch`).
    recently_demoted: BoundedEpochMap<MAX_REFAULT_TRACKED>,
    /// Bounded cooldown set (`ContainerIdx -> protected_until_demote_epoch`) for refaulting containers.
    refault_protected: BoundedEpochMap<MAX_REFAULT_TRACKED>,
    /// Whether any container re-materialized within `REFAULT_WINDOW_EPOCHS` since the last sweep.
    refaults_since_last_sweep: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadState {
    Lazy,
    RootsLoaded,
    /// `complete == true` means every KV entry is currently resident in `pages`;
    /// once any wrapper is evicted, `complete` becomes `false` so `load_all()`
    /// re-scans `kv`.
    AllLoaded {
        complete: bool,
    },
}

impl LoadState {
    #[inline]
    fn mark_evicted(&mut self) {
        if let Self::AllLoaded { complete } = self {
            *complete = false;
        }
    }
}

impl std::fmt::Debug for InnerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InnerStore").finish()
    }
}

/// This impl block contains all the mutation code that may break the invariants of this struct
impl InnerStore {
    #[inline]
    fn slot(idx: ContainerIdx) -> usize {
        idx.to_index() as usize
    }

    #[inline]
    fn page_and_offset(slot: usize) -> (usize, usize) {
        (slot / PAGE_SIZE, slot % PAGE_SIZE)
    }

    #[inline]
    fn get_entry_in(
        pages: &[Option<Box<StorePage>>],
        idx: ContainerIdx,
    ) -> Option<&ContainerWrapper> {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        let page = pages.get(page_idx)?.as_ref()?;
        let entry = page.slots.get(offset)?.as_ref()?;
        debug_assert_eq!(entry.kind(), idx.get_type());
        Some(entry)
    }

    #[inline]
    fn get_entry_mut_in(
        pages: &mut [Option<Box<StorePage>>],
        idx: ContainerIdx,
    ) -> Option<&mut ContainerWrapper> {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        let page = pages.get_mut(page_idx)?.as_mut()?;
        page.cached_state_bytes.set(None);
        let entry = page.slots.get_mut(offset)?.as_mut()?;
        debug_assert_eq!(entry.kind(), idx.get_type());
        Some(entry)
    }

    #[inline]
    fn get_entry_mut_preserve_state_bytes(
        &mut self,
        idx: ContainerIdx,
    ) -> Option<&mut ContainerWrapper> {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        let page = self.pages.get_mut(page_idx)?.as_mut()?;
        let entry = page.slots.get_mut(offset)?.as_mut()?;
        debug_assert_eq!(entry.kind(), idx.get_type());
        Some(entry)
    }

    #[inline]
    fn contains_idx_in(pages: &[Option<Box<StorePage>>], idx: ContainerIdx) -> bool {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        pages
            .get(page_idx)
            .and_then(|page| page.as_ref())
            .and_then(|page| page.slots.get(offset))
            .and_then(|entry| entry.as_ref())
            .is_some_and(|entry| entry.kind() == idx.get_type())
    }

    #[inline]
    fn contains_idx(&self, idx: ContainerIdx) -> bool {
        Self::contains_idx_in(&self.pages, idx)
    }

    fn insert_entry(
        pages: &mut Vec<Option<Box<StorePage>>>,
        live_pages: &mut usize,
        idx: ContainerIdx,
        container: ContainerWrapper,
    ) -> Option<ContainerWrapper> {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        if pages.len() <= page_idx {
            pages.resize_with(page_idx + 1, || None);
        }
        if pages[page_idx].is_none() {
            pages[page_idx] = Some(Box::new(StorePage::new()));
            *live_pages += 1;
        }
        let page = pages[page_idx].as_mut().unwrap();
        page.cached_state_bytes.set(None);
        if page.slots.len() <= offset {
            page.slots.resize_with(offset + 1, || None);
        }
        let prev = page.slots[offset].replace(container);
        if prev.is_none() {
            page.live_count += 1;
        }
        prev
    }

    fn take_slot_in(
        pages: &mut [Option<Box<StorePage>>],
        live_pages: &mut usize,
        slot: usize,
    ) -> Option<ContainerWrapper> {
        let (page_idx, offset) = Self::page_and_offset(slot);
        let page = pages.get_mut(page_idx)?.as_mut()?;
        page.cached_state_bytes.set(None);
        let taken = page.slots.get_mut(offset)?.take()?;
        page.live_count -= 1;
        if page.live_count == 0 {
            pages[page_idx] = None;
            *live_pages -= 1;
        } else {
            while page.slots.last().is_some_and(Option::is_none) {
                page.slots.pop();
            }
            if page.slots.capacity() > page.slots.len().saturating_mul(2).max(4) {
                page.slots.shrink_to_fit();
            }
        }
        Some(taken)
    }

    fn compact_trailing_empty_pages(&mut self) {
        while self.pages.last().is_some_and(Option::is_none) {
            self.pages.pop();
        }
        if self.pages.is_empty() {
            self.demote_clock_hand = 0;
            self.pages.shrink_to_fit();
        } else {
            self.demote_clock_hand %= self.pages.len() * PAGE_SIZE;
            if self.pages.capacity() > self.pages.len().saturating_mul(2).max(4) {
                self.pages.shrink_to_fit();
            }
        }
    }

    fn iter_pages(
        pages: &[Option<Box<StorePage>>],
    ) -> impl Iterator<Item = (usize, &ContainerWrapper)> {
        pages
            .iter()
            .enumerate()
            .filter_map(|(page_idx, page)| page.as_ref().map(|p| (page_idx * PAGE_SIZE, p)))
            .flat_map(|(base, page)| {
                page.slots
                    .iter()
                    .enumerate()
                    .filter_map(move |(offset, entry)| entry.as_ref().map(|c| (base + offset, c)))
            })
    }

    fn iter_pages_mut_inner(
        pages: &mut [Option<Box<StorePage>>],
        invalidate_stats: bool,
    ) -> impl Iterator<Item = (usize, &mut ContainerWrapper)> {
        pages
            .iter_mut()
            .enumerate()
            .filter_map(|(page_idx, page)| page.as_mut().map(|p| (page_idx * PAGE_SIZE, p)))
            .flat_map(move |(base, page)| {
                if invalidate_stats {
                    page.cached_state_bytes.set(None);
                }
                page.slots
                    .iter_mut()
                    .enumerate()
                    .filter_map(move |(offset, entry)| entry.as_mut().map(|c| (base + offset, c)))
            })
    }

    fn iter_pages_mut(
        pages: &mut [Option<Box<StorePage>>],
    ) -> impl Iterator<Item = (usize, &mut ContainerWrapper)> {
        Self::iter_pages_mut_inner(pages, true)
    }

    pub(super) fn iter_entries(&self) -> impl Iterator<Item = (usize, &ContainerWrapper)> {
        Self::iter_pages(&self.pages)
    }

    fn iter_entries_mut(&mut self) -> impl Iterator<Item = (usize, &mut ContainerWrapper)> {
        Self::iter_pages_mut(&mut self.pages)
    }

    #[inline]
    fn make_ctx<'a>(config: &'a Configure, peer: &AtomicU64) -> ContainerCreationContext<'a> {
        ContainerCreationContext {
            configure: config,
            peer: peer.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    pub(crate) fn advance_access_epoch(&mut self) {
        self.access_epoch = self.access_epoch.saturating_add(1).max(1);
    }

    pub(crate) fn take_had_refaults(&mut self) -> bool {
        std::mem::take(&mut self.refaults_since_last_sweep)
    }

    fn note_state_loaded_from_kv(&mut self, idx: ContainerIdx) {
        if let Some(evicted_epoch) = self.recently_demoted.remove(&idx) {
            if self.demote_epoch.saturating_sub(evicted_epoch) <= REFAULT_WINDOW_EPOCHS {
                let until = self.demote_epoch.saturating_add(REFAULT_COOLDOWN_EPOCHS);
                self.refault_protected.upsert(idx, until, true);
                self.refaults_since_last_sweep = true;
            }
        }
    }

    fn prune_expired_refault_state(&mut self) {
        let epoch = self.demote_epoch;
        self.refault_protected.retain(|_, until| epoch <= *until);
        self.recently_demoted
            .retain(|_, evicted| epoch.saturating_sub(*evicted) <= REFAULT_WINDOW_EPOCHS);
    }

    fn new_empty_wrapper(&self, idx: ContainerIdx) -> ContainerWrapper {
        let state = super::super::create_state_(
            idx,
            &self.config,
            self.peer.load(std::sync::atomic::Ordering::Relaxed),
        );
        ContainerWrapper::new(state, &self.arena)
    }

    fn ensure_entry_loaded(&mut self, idx: ContainerIdx) -> bool {
        if !self.contains_idx(idx) {
            let id = self.arena.get_container_id(idx).unwrap();
            let Some(v) = self.kv.get(&id.to_bytes()) else {
                return false;
            };
            // Zero-copy: callers (`get_container_mut`, `get_container`, `get_or_create_*`)
            // decode the state right away, which drops these bytes.
            Self::insert_entry(
                &mut self.pages,
                &mut self.live_pages,
                idx,
                ContainerWrapper::new_from_bytes(v),
            );
            self.note_state_loaded_from_kv(idx);
        }
        true
    }

    fn ensure_or_insert_empty(&mut self, idx: ContainerIdx) {
        if !self.ensure_entry_loaded(idx) {
            if let Some(journal) = self.created_journal_stack.last_mut() {
                journal.push(idx);
            }
            let wrapper = self.new_empty_wrapper(idx);
            Self::insert_entry(&mut self.pages, &mut self.live_pages, idx, wrapper);
        }
    }

    pub(crate) fn get_container_mut(&mut self, idx: ContainerIdx) -> Option<&mut State> {
        if !self.ensure_entry_loaded(idx) {
            return None;
        }
        let epoch = self.access_epoch;
        let ctx = Self::make_ctx(&self.config, &self.peer);
        let entry = Self::get_entry_mut_in(&mut self.pages, idx)?;
        entry.set_last_access_epoch(epoch);
        let dropped = entry.decode_state(idx, ctx).unwrap();
        self.value_cache_bytes = self.value_cache_bytes.saturating_sub(dropped);
        Some(entry.get_state_mut(idx, ctx))
    }

    pub(crate) fn get_container(&mut self, idx: ContainerIdx) -> Option<&State> {
        if !self.ensure_entry_loaded(idx) {
            return None;
        }
        let epoch = self.access_epoch;
        let ctx = Self::make_ctx(&self.config, &self.peer);
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        let page = self.pages.get_mut(page_idx)?.as_mut()?;
        let entry = page.slots.get_mut(offset)?.as_mut()?;
        debug_assert_eq!(entry.kind(), idx.get_type());
        entry.set_last_access_epoch(epoch);
        let was_fully = entry.is_fully_materialized_state();
        let dropped = entry.decode_state(idx, ctx).unwrap();
        self.value_cache_bytes = self.value_cache_bytes.saturating_sub(dropped);
        if !was_fully && entry.is_materialized_state() {
            page.cached_state_bytes.set(None);
        }
        Some(entry.get_state(idx, ctx))
    }

    pub(crate) fn get_or_create_mut(&mut self, idx: ContainerIdx) -> &mut State {
        self.ensure_or_insert_empty(idx);
        self.get_container_mut(idx).unwrap()
    }

    pub(crate) fn get_or_create_imm(&mut self, idx: ContainerIdx) -> &State {
        self.ensure_or_insert_empty(idx);
        self.get_container(idx).unwrap()
    }

    pub(crate) fn ensure_container(&mut self, id: &ContainerID) -> ContainerIdx {
        let idx = self.arena.register_container(id);
        if self.contains_idx(idx) {
            return idx;
        }

        let key = id.to_bytes();
        if let Some(v) = self.kv.get(&key) {
            // This lazy wrapper stays in `pages` (a handler only registers it), so a
            // small value must not keep its whole decoded KV block alive.
            let mut c = ContainerWrapper::new_from_bytes(v);
            c.detach_small_kv_bytes();
            Self::insert_entry(&mut self.pages, &mut self.live_pages, idx, c);
            self.note_state_loaded_from_kv(idx);
            return idx;
        }

        if let Some(journal) = self.created_journal_stack.last_mut() {
            journal.push(idx);
        }
        let c = self.new_empty_wrapper(idx);
        Self::insert_entry(&mut self.pages, &mut self.live_pages, idx, c);
        idx
    }

    /// Start recording the containers that get new state.
    pub(crate) fn begin_created_journal(&mut self) {
        self.created_journal_stack.push(Vec::new());
    }

    /// Stop recording the innermost journal and return the containers that got
    /// new state since its [`Self::begin_created_journal`].
    pub(crate) fn take_created_journal(&mut self) -> Vec<ContainerIdx> {
        self.created_journal_stack.pop().unwrap_or_default()
    }

    /// Commit the innermost journal without rolling it back; when nested inside
    /// an outer rollback scope, merge its created containers into the parent scope.
    pub(crate) fn commit_top_created_journal(&mut self) {
        let popped = self.created_journal_stack.pop().unwrap_or_default();
        if let Some(parent) = self.created_journal_stack.last_mut() {
            parent.extend(popped);
        }
    }

    pub(crate) fn clear_created_journals(&mut self) {
        self.created_journal_stack.clear();
    }

    /// Drop the state of containers that got new state while a rolled back
    /// local transaction ran. They had no state and no KV entry before it (the
    /// KV store is only written by `flush`), so this restores the store.
    pub(crate) fn remove_created(&mut self, created: &[ContainerIdx]) {
        for &idx in created {
            debug_assert!(self
                .arena
                .get_container_id(idx)
                .is_none_or(|id| self.kv.get(&id.to_bytes()).is_none()));
            self.recently_demoted.remove(&idx);
            self.refault_protected.remove(&idx);
            if let Some(mut removed) =
                Self::take_slot_in(&mut self.pages, &mut self.live_pages, Self::slot(idx))
            {
                self.value_cache_bytes = self
                    .value_cache_bytes
                    .saturating_sub(removed.take_accounted_value_cache_bytes());
            }
        }
        if !created.is_empty() {
            self.compact_trailing_empty_pages();
        }
    }

    pub(crate) fn get_mut(&mut self, idx: ContainerIdx) -> Option<&mut ContainerWrapper> {
        if !self.ensure_entry_loaded(idx) {
            return None;
        }
        let epoch = self.access_epoch;
        let entry = Self::get_entry_mut_in(&mut self.pages, idx)?;
        entry.set_last_access_epoch(epoch);
        Some(entry)
    }

    #[inline(never)]
    fn finish_resident_read(
        &mut self,
        idx: ContainerIdx,
        page_idx: usize,
        offset: usize,
        was_materialized: bool,
        was_fully_materialized: bool,
        epoch: u64,
    ) {
        let page = self.pages[page_idx].as_mut().unwrap();
        let entry = page.slots[offset].as_mut().unwrap();
        let now_materialized = entry.is_materialized_state();
        if !was_fully_materialized && now_materialized {
            page.cached_state_bytes.set(None);
        }
        if now_materialized {
            entry.set_last_access_epoch(epoch);
        }
        let track_cache = entry.needs_value_cache_tracking() && !entry.try_mark_value_cache_hit();
        if track_cache {
            self.track_value_cache(idx);
        }
        if !was_materialized && now_materialized {
            self.note_state_loaded_from_kv(idx);
        }
    }

    #[inline(never)]
    fn load_kv_container(&self, idx: ContainerIdx) -> Option<ContainerWrapper> {
        let id = self.arena.get_container_id(idx).unwrap();
        let key = id.to_bytes();
        self.kv.get(&key).map(ContainerWrapper::new_from_bytes)
    }

    #[inline(never)]
    fn finish_kv_read(&mut self, idx: ContainerIdx, mut container: ContainerWrapper, epoch: u64) {
        if container.has_cached_value() {
            // Only a wrapper that stays resident copies its bytes; a read that keeps
            // nothing drops the slice with the temporary wrapper.
            container.detach_small_kv_bytes();
            let now_materialized = container.is_materialized_state();
            if now_materialized {
                container.set_last_access_epoch(epoch);
            }
            Self::insert_entry(&mut self.pages, &mut self.live_pages, idx, container);
            if now_materialized {
                self.note_state_loaded_from_kv(idx);
            }
            self.track_value_cache(idx);
        }
    }

    pub(crate) fn with_container_for_read<R>(
        &mut self,
        idx: ContainerIdx,
        f: impl FnOnce(&mut ContainerWrapper, ContainerCreationContext<'_>) -> R,
    ) -> Option<R> {
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        let epoch = self.access_epoch;
        let ctx = Self::make_ctx(&self.config, &self.peer);
        if let Some(page) = self.pages.get_mut(page_idx).and_then(Option::as_mut) {
            if let Some(entry) = page.slots.get_mut(offset).and_then(Option::as_mut) {
                debug_assert_eq!(entry.kind(), idx.get_type());
                let was_materialized = entry.is_materialized_state();
                let was_fully_materialized = entry.is_fully_materialized_state();
                let ans = f(entry, ctx);
                self.finish_resident_read(
                    idx,
                    page_idx,
                    offset,
                    was_materialized,
                    was_fully_materialized,
                    epoch,
                );
                return Some(ans);
            }
        }

        if let Some(mut container) = self.load_kv_container(idx) {
            let ans = f(&mut container, ctx);
            self.finish_kv_read(idx, container, epoch);
            return Some(ans);
        }

        None
    }

    pub fn get_value(&mut self, idx: ContainerIdx) -> Option<LoroValue> {
        self.with_container_for_read(idx, |c, ctx| c.get_value(idx, ctx))
    }

    pub(crate) fn with_map_read<R>(
        &mut self,
        idx: ContainerIdx,
        f: impl FnOnce(MapReadView<'_>) -> R,
    ) -> Option<R> {
        self.with_container_for_read(idx, |c, ctx| c.with_map_read(idx, ctx, f))?
    }

    pub(crate) fn with_list_read<R>(
        &mut self,
        idx: ContainerIdx,
        f: impl FnOnce(ListReadView<'_>) -> R,
    ) -> Option<R> {
        self.with_container_for_read(idx, |c, ctx| c.with_list_read(idx, ctx, f))?
    }

    pub(crate) fn map_get(&mut self, idx: ContainerIdx, key: &str) -> Option<LoroValue> {
        self.with_map_read(idx, |m| m.get(key).cloned())?
    }

    /// Track a wrapper whose read may have populated the decoded-value cache,
    /// and evict the oldest cached values once the cache exceeds
    /// the configured limit (2048 by default).
    ///
    /// Eviction drops the whole wrapper from `store`; the wrapper is a pure
    /// cache over the KV bytes (`ContainerWrapper::is_evictable_cached_value`
    /// requires a flushed lazy wrapper), so the next read re-creates it from
    /// the KV store.
    fn track_value_cache(&mut self, idx: ContainerIdx) {
        let Some((old_bytes, new_bytes, need_enqueue)) = ({
            let Some(entry) = self.get_entry_mut_preserve_state_bytes(idx) else {
                return;
            };
            if !entry.is_evictable_cached_value() {
                Some((entry.take_accounted_value_cache_bytes(), 0, false))
            } else {
                let new_bytes = entry.estimated_cached_value_bytes();
                let old_bytes = entry.replace_accounted_value_cache_bytes(new_bytes);
                let need_enqueue = !entry.is_in_value_cache_queue();
                if need_enqueue {
                    entry.set_in_value_cache_queue(true);
                }
                entry.mark_value_cache_referenced();
                Some((old_bytes, new_bytes, need_enqueue))
            }
        }) else {
            return;
        };

        self.value_cache_bytes = self
            .value_cache_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);

        if need_enqueue {
            self.value_cache_queue.push_back(idx);
        }
        if new_bytes > 0 {
            self.trim_value_cache();
        }
    }

    /// Second-chance FIFO: hot ancestors survive an eviction pass during deep
    /// walks. Only flushed lazy wrappers are evictable; dirty state stays pinned.
    pub(super) fn trim_value_cache(&mut self) {
        let count_limit = self.config.decoded_value_cache_limit();
        let bytes_limit = self.config.decoded_value_cache_bytes_limit();
        self.trim_value_cache_with_limits(count_limit, bytes_limit);
    }

    pub(crate) fn evict_value_cache_to_bytes(&mut self, target_bytes: usize) -> usize {
        let before = self.value_cache_bytes;
        let count_limit = if target_bytes == 0 {
            0
        } else {
            self.config.decoded_value_cache_limit()
        };
        self.trim_value_cache_with_limits(count_limit, target_bytes);
        before.saturating_sub(self.value_cache_bytes)
    }

    fn trim_value_cache_with_limits(&mut self, count_limit: usize, bytes_limit: usize) {
        let mut evicted_any = false;
        while self.value_cache_queue.len() > count_limit
            || (self.value_cache_bytes > bytes_limit && !self.value_cache_queue.is_empty())
        {
            let Some(victim) = self.value_cache_queue.pop_front() else {
                break;
            };
            enum Action {
                Skip,
                Requeue,
                Evict,
            }
            let mut dropped_bytes = 0usize;
            let action = match self.get_entry_mut_preserve_state_bytes(victim) {
                Some(entry) if entry.is_evictable_cached_value() => {
                    if entry.take_value_cache_referenced() {
                        Action::Requeue
                    } else {
                        entry.set_in_value_cache_queue(false);
                        Action::Evict
                    }
                }
                // Stale entry: the wrapper was dropped or materialized into a
                // full state since it was enqueued.
                Some(entry) => {
                    entry.set_in_value_cache_queue(false);
                    dropped_bytes = entry.take_accounted_value_cache_bytes();
                    Action::Skip
                }
                None => Action::Skip,
            };
            self.value_cache_bytes = self.value_cache_bytes.saturating_sub(dropped_bytes);
            match action {
                Action::Skip => {}
                Action::Requeue => self.value_cache_queue.push_back(victim),
                Action::Evict => {
                    let slot = Self::slot(victim);
                    if let Some(mut removed) =
                        Self::take_slot_in(&mut self.pages, &mut self.live_pages, slot)
                    {
                        self.value_cache_bytes = self
                            .value_cache_bytes
                            .saturating_sub(removed.take_accounted_value_cache_bytes());
                        evicted_any = true;
                    }
                    // `pages` may no longer mirror `kv`: a full enumeration has
                    // to re-scan `kv` even in `AllLoaded` mode.
                    self.load_state.mark_evicted();
                }
            }
        }
        if evicted_any {
            self.compact_trailing_empty_pages();
        }
    }

    const LARGE_READ_THRESHOLD_BYTES: usize = 1024 * 1024;

    pub(crate) fn is_large_snapshot_read(&self) -> bool {
        self.kv_estimated_bytes() >= Self::LARGE_READ_THRESHOLD_BYTES
    }

    /// Copy only resident overrides. Cloning the KV isolates this read from
    /// reentrant writes without decoding the whole graph under a lock.
    pub(crate) fn snapshot_for_large_read(
        &mut self,
        read: crate::SnapshotRead<'_>,
    ) -> LoroResult<Option<crate::state::SnapshotReader>> {
        use crate::state::OverlayEntry;
        const CACHED_READ_THRESHOLD_BYTES: usize = 256 * 1024;
        const CONTAINER_READ_MAX_OVERLAY: usize = 8 * 1024;
        let cache = matches!(
            read,
            crate::SnapshotRead::Cached | crate::SnapshotRead::Incremental { .. }
        );
        // Small documents are cheaper on the usual fast path. Avoid copying
        // a large mutable state to service a potentially tiny container read.
        let threshold = if cache {
            CACHED_READ_THRESHOLD_BYTES
        } else {
            Self::LARGE_READ_THRESHOLD_BYTES
        };
        // A replica bootstrapped from incremental updates can have a
        // large resident graph and no encoded state at all. Its dirty
        // wrappers already form a complete overlay. Never flush, commit
        // or export just to make a read eligible for the JSON cache.
        if self.kv_estimated_bytes() < threshold
            && (!cache || self.estimated_state_bytes() < threshold)
        {
            return Ok(None);
        }
        // A large number of *clean* wrappers is common just after export.
        // Only modified ones need an overlay; check their count up front before
        // materializing any overlay values so bailing out above 8,192 dirty
        // wrappers never allocates unrelated container snapshots.
        if matches!(read, crate::SnapshotRead::Container)
            && self.live_pages > CONTAINER_READ_MAX_OVERLAY / PAGE_SIZE
            && self
                .iter_entries()
                .filter(|(_, entry)| !entry.is_flushed())
                .nth(CONTAINER_READ_MAX_OVERLAY)
                .is_some()
        {
            return Ok(None);
        }
        let mut overlay = FxHashMap::default();
        let epoch = if cache { self.kv.read_epoch() } else { None };
        // After a flush or a new KV generation even entries with an old
        // stamp may be requested by the consumer. Keep their values then.
        let already_rendered = match read {
            crate::SnapshotRead::Incremental {
                previous,
                already_rendered,
            } if epoch
                .as_ref()
                .and_then(|e| e.changes_since_cursor(previous))
                .is_some_and(|keys| keys.is_empty()) =>
            {
                Some(already_rendered)
            }
            _ => None,
        };
        let stamp = cache.then(|| std::sync::Arc::new(()));
        let ctx = Self::make_ctx(&self.config, &self.peer);
        // Only dirty wrappers are read or stamped here; no wrapper transitions
        // to/from materialized `State`, so page state byte caches stay valid.
        for (slot, entry) in Self::iter_pages_mut_inner(&mut self.pages, false) {
            let Some(marker) = entry.dirty_read_stamp(stamp.as_ref()) else {
                continue;
            };
            let idx = ContainerIdx::from_index_and_type(slot as u32, entry.kind());
            let id = self.arena.get_container_id(idx).unwrap();
            let value = if let Some(s) = marker
                .as_ref()
                .filter(|s| already_rendered.is_some_and(|f| f(&id, s)))
            {
                OverlayEntry::AlreadyRendered(s.clone())
            } else {
                OverlayEntry::Value {
                    value: entry.try_get_shallow_value_shared_ephemeral(idx, ctx)?,
                    stamp: marker,
                }
            };
            overlay.insert(id, value);
        }
        let kv = self.kv.clone();
        kv.set_block_cache(SharedBlockCache::for_snapshot_read(1024 * 1024));
        Ok(Some(crate::state::SnapshotReader {
            epoch,
            kv,
            overlay,
            arena: self.arena.clone(),
            config: self.config.clone(),
            peer: ctx.peer,
        }))
    }

    /// Read a container without retaining a wrapper loaded only for this read.
    fn try_read_ephemeral<R>(
        &mut self,
        idx: ContainerIdx,
        on_resident: impl FnOnce(&mut ContainerWrapper, ContainerCreationContext<'_>) -> LoroResult<R>,
        on_kv_bytes: impl FnOnce(Bytes, ContainerCreationContext<'_>) -> LoroResult<R>,
    ) -> LoroResult<Option<R>> {
        let ctx = Self::make_ctx(&self.config, &self.peer);
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        if let Some(page) = self.pages.get_mut(page_idx).and_then(Option::as_mut) {
            if let Some(entry) = page.slots.get_mut(offset).and_then(Option::as_mut) {
                debug_assert_eq!(entry.kind(), idx.get_type());
                let was_fully = entry.is_fully_materialized_state();
                let res = on_resident(entry, ctx);
                if !was_fully && entry.is_materialized_state() {
                    page.cached_state_bytes.set(None);
                }
                return res.map(Some);
            }
        }
        let id = self.arena.get_container_id(idx).unwrap();
        match self.kv.get(&id.to_bytes()) {
            Some(bytes) => on_kv_bytes(bytes, ctx).map(Some),
            None => Ok(None),
        }
    }

    /// Unlike a handler read, this does not load KV bytes, enqueue a wrapper,
    /// mark a cache reference, or materialize a LoroValue.
    pub(crate) fn resident_map_is_empty(&self, idx: ContainerIdx) -> Option<bool> {
        if idx.get_type() != ContainerType::Map {
            return None;
        }
        let entry = Self::get_entry_in(&self.pages, idx)?;
        entry.resident_map_is_empty()
    }

    pub(crate) fn get_value_ephemeral(&mut self, idx: ContainerIdx) -> Option<LoroValue> {
        self.try_get_value_ephemeral(idx)
            .expect("snapshot-backed container should decode")
    }

    /// Read a container's current value without retaining a wrapper loaded only for this read.
    pub(crate) fn try_get_value_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<LoroValue>> {
        self.try_read_ephemeral(
            idx,
            |entry, ctx| entry.try_get_value_ephemeral(idx, ctx),
            |bytes, ctx| ContainerWrapper::try_new_from_bytes(bytes)?.try_get_value(idx, ctx),
        )
    }

    pub(crate) fn try_get_shallow_value_shared_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<crate::state::ContainerShallowValue>> {
        self.try_read_ephemeral(
            idx,
            |entry, ctx| entry.try_get_shallow_value_shared_ephemeral(idx, ctx),
            |bytes, ctx| ContainerWrapper::shallow_value_from_cold_bytes(bytes, idx, ctx),
        )
    }

    /// Bounded variant of [`Self::try_get_shallow_value_shared_ephemeral`].
    /// Missing keys return `Ok(Some(default_value))`; `Ok(None)` unambiguously
    /// means the container exceeded `max_children` or `max_bytes`.
    pub(crate) fn try_get_shallow_value_bounded(
        &mut self,
        idx: ContainerIdx,
        max_children: usize,
        max_bytes: usize,
    ) -> LoroResult<Option<crate::state::ContainerShallowValue>> {
        let ctx = Self::make_ctx(&self.config, &self.peer);
        let (page_idx, offset) = Self::page_and_offset(Self::slot(idx));
        if let Some(page) = self.pages.get_mut(page_idx).and_then(Option::as_mut) {
            if let Some(entry) = page.slots.get_mut(offset).and_then(Option::as_mut) {
                debug_assert_eq!(entry.kind(), idx.get_type());
                let was_fully = entry.is_fully_materialized_state();
                let res = entry.try_get_shallow_value_bounded(idx, ctx, max_children, max_bytes);
                if !was_fully && entry.is_materialized_state() {
                    page.cached_state_bytes.set(None);
                }
                return res;
            }
        }
        let id = self.arena.get_container_id(idx).unwrap();
        match self.kv.get_bounded(&id.to_bytes(), max_bytes) {
            crate::kv_store::BoundedGet::ExceedsLimit => Ok(None),
            crate::kv_store::BoundedGet::Found(bytes) => {
                ContainerWrapper::shallow_value_from_cold_bytes(bytes, idx, ctx).map(Some)
            }
            crate::kv_store::BoundedGet::Missing => Ok(Some(
                crate::state::ContainerShallowValue::Value(idx.get_type().default_value()),
            )),
        }
    }

    /// Read a container's encoded parent and shallow value together in one KV probe without
    /// retaining a wrapper or materializing cold maps/lists.
    pub(crate) fn try_get_parent_and_shallow_value_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<(Option<ContainerID>, crate::state::ContainerShallowValue)>> {
        self.try_read_ephemeral(
            idx,
            |entry, ctx| {
                Ok((
                    entry.parent().cloned(),
                    entry.try_get_shallow_value_shared_ephemeral(idx, ctx)?,
                ))
            },
            |bytes, ctx| {
                ContainerWrapper::parent_and_shallow_value_from_cold_bytes(bytes, idx, ctx)
            },
        )
    }

    /// Tree counterpart of [`Self::try_get_parent_and_shallow_value_ephemeral`]: the encoded parent
    /// and the meta map ids of every node, deleted nodes included.
    pub(crate) fn try_get_parent_and_tree_meta_ids_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<(Option<ContainerID>, Vec<ContainerID>)>> {
        self.try_read_ephemeral(
            idx,
            |entry, ctx| {
                Ok((
                    entry.parent().cloned(),
                    entry.try_get_tree_meta_ids_ephemeral(idx, ctx)?,
                ))
            },
            |bytes, ctx| {
                let mut container = ContainerWrapper::try_new_from_bytes(bytes)?;
                let parent = container.parent().cloned();
                let _ = container.decode_state(idx, ctx)?;
                let ids = container.try_get_state().unwrap().get_child_containers();
                Ok((parent, ids))
            },
        )
    }

    /// Read the parent encoded in a container wrapper without retaining a wrapper loaded only
    /// for this probe.
    ///
    /// The outer `Option` distinguishes a missing wrapper from a wrapper whose encoded parent is
    /// `None`.
    pub(crate) fn get_parent_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<Option<ContainerID>>> {
        self.try_read_ephemeral(
            idx,
            |entry, _| Ok(entry.parent().cloned()),
            |bytes, _| ContainerWrapper::try_decode_parent(&bytes),
        )
    }

    pub(crate) fn has_decoded_state(&self, idx: ContainerIdx) -> bool {
        Self::get_entry_in(&self.pages, idx).is_some_and(|entry| entry.try_get_state().is_some())
    }

    pub(crate) fn contains_id(&mut self, id: &ContainerID) -> bool {
        if let Some(idx) = self.arena.id_to_idx(id) {
            if self.contains_idx(idx) {
                return true;
            }
        }

        let key = id.to_bytes();
        self.kv.contains_key(&key)
    }

    /// Tree and MovableList containers, found without decoding any other
    /// container. A kv key starts with the container type byte, with the high
    /// bit set for root ids (see `ContainerID::encode`), so each type is a key range.
    pub(crate) fn tree_and_movable_list_idxs(&mut self) -> Vec<ContainerIdx> {
        let mut keys: Vec<Bytes> = Vec::new();
        for ty in [ContainerType::Tree, ContainerType::MovableList] {
            for root_bit in [0u8, 0b1000_0000] {
                let lo = ty.to_u8() | root_bit;
                keys.extend(self.kv.scan_keys(
                    std::ops::Bound::Included(&[lo]),
                    std::ops::Bound::Excluded(&[lo + 1]),
                ));
            }
        }
        let mut out: FxHashSet<ContainerIdx> = FxHashSet::default();
        self.arena.with_guards(|guards| {
            for k in keys {
                out.insert(guards.register_container(&ContainerID::from_bytes(&k)));
            }
        });
        // Loaded entries can be newer than kv or absent from it.
        for (slot, c) in self.iter_entries() {
            if matches!(c.kind(), ContainerType::Tree | ContainerType::MovableList) {
                out.insert(ContainerIdx::from_index_and_type(slot as u32, c.kind()));
            }
        }
        out.into_iter().collect()
    }

    /// Fractional-index settings of decoded tree states that differ from the
    /// default. A setting can only be changed on a decoded state, so lazy
    /// entries are skipped without decoding them.
    pub(crate) fn tree_fractional_index_settings(
        &self,
    ) -> Vec<(ContainerIdx, FractionalIndexSetting)> {
        self.iter_entries()
            .filter_map(|(slot, entry)| {
                let State::TreeState(tree) = entry.try_get_state()? else {
                    return None;
                };
                let setting = tree.fractional_index_setting();
                (setting != FractionalIndexSetting::Jitter(0)).then(|| {
                    (
                        ContainerIdx::from_index_and_type(slot as u32, ContainerType::Tree),
                        setting,
                    )
                })
            })
            .collect()
    }

    pub(crate) fn iter_and_decode_all(&mut self) -> impl Iterator<Item = &mut State> {
        self.load_all();
        let ctx = Self::make_ctx(&self.config, &self.peer);
        let value_cache_bytes = &mut self.value_cache_bytes;
        let value_cache_queue = &mut self.value_cache_queue;
        Self::iter_pages_mut(&mut self.pages).map(move |(slot, c)| {
            let idx = ContainerIdx::from_index_and_type(slot as u32, c.kind());
            let dropped = c.decode_state(idx, ctx).unwrap();
            *value_cache_bytes = value_cache_bytes.saturating_sub(dropped);
            if *value_cache_bytes == 0 {
                value_cache_queue.clear();
            }
            c.get_state_mut(idx, ctx)
        })
    }

    pub(crate) fn iter_all_containers_mut(
        &mut self,
    ) -> impl Iterator<Item = (ContainerIdx, &mut ContainerWrapper)> {
        self.load_all();
        self.iter_entries_mut().map(|(slot, container)| {
            (
                ContainerIdx::from_index_and_type(slot as u32, container.kind()),
                container,
            )
        })
    }

    pub(crate) fn iter_all_container_ids(&mut self) -> impl Iterator<Item = ContainerID> + '_ {
        // PERF: we don't need to load all the containers here
        self.load_all();
        let arena = &self.arena;
        Self::iter_pages(&self.pages).map(move |(slot, container)| {
            let idx = ContainerIdx::from_index_and_type(slot as u32, container.kind());
            arena.get_container_id(idx).unwrap()
        })
    }

    pub(crate) fn encode(&mut self) -> Bytes {
        self.flush();
        self.kv.export()
    }

    pub(crate) fn flush(&mut self) {
        // Containers created inside an active rollback journal must stay out of
        // `self.kv` so `remove_created()` can drop them cleanly on rollback.
        let journal_set: Option<FxHashSet<ContainerIdx>> = (!self.created_journal_stack.is_empty())
            .then(|| {
                self.created_journal_stack
                    .iter()
                    .flat_map(|v| v.iter().copied())
                    .collect()
            });
        let deleted = self.config.deleted_root_containers.lock();
        let mut updates = Vec::new();
        let mut deleted_roots = Vec::new();
        let arena = &self.arena;

        for (page_idx, page) in self.pages.iter_mut().enumerate() {
            let Some(page) = page.as_mut() else {
                continue;
            };
            page.cached_state_bytes.set(None);
            let base = page_idx * PAGE_SIZE;
            for (offset, entry) in page.slots.iter_mut().enumerate() {
                let Some(c) = entry.as_mut() else {
                    continue;
                };
                let idx = ContainerIdx::from_index_and_type((base + offset) as u32, c.kind());
                if journal_set.as_ref().is_some_and(|set| set.contains(&idx)) {
                    continue;
                }
                let cid = arena.get_container_id(idx).unwrap();
                if cid.is_root() && deleted.contains(&cid) && c.is_deleted_root_value_cleared() {
                    deleted_roots.push(cid.to_bytes());
                    c.mark_flushed();
                    continue;
                }

                if c.is_flushed() {
                    continue;
                }

                let cid: Bytes = cid.to_bytes().into();
                let value = c.encode();
                c.mark_flushed();
                updates.push((cid, value));
            }
        }

        drop(deleted);
        for cid in deleted_roots {
            self.kv.remove(&cid);
        }
        self.kv.set_all(updates);
    }

    pub(crate) fn get_kv_clone(&self) -> KvWrapper {
        self.kv.clone()
    }

    pub(crate) fn kv(&self) -> &KvWrapper {
        &self.kv
    }

    fn reset_after_kv_import(&mut self) {
        self.ensure_parent_resolver_installed();

        self.pages.clear();
        self.live_pages = 0;
        self.value_cache_queue.clear();
        self.value_cache_bytes = 0;
        self.demote_clock_hand = 0;
        self.demote_epoch = 0;
        self.access_epoch = 1;
        self.recently_demoted.clear();
        self.refault_protected.clear();
        self.refaults_since_last_sweep = false;
        self.load_state = LoadState::Lazy;
    }

    pub(crate) fn decode(
        &mut self,
        bytes: impl Into<crate::kv_store::SnapshotInput>,
    ) -> Result<Option<Frontiers>, loro_common::LoroError> {
        assert!(self.kv.is_empty());
        let mut fr = None;
        self.kv
            .import(bytes)
            .map_err(|e| loro_common::LoroError::DecodeError(e.into_boxed_str()))?;
        if let Some(f) = self.kv.remove(FRONTIERS_KEY) {
            fr = Some(Frontiers::decode(&f)?);
        }
        self.reset_after_kv_import();
        Ok(fr)
    }

    pub(crate) fn decode_state_by_two_bytes(
        &mut self,
        shallow_bytes: Bytes,
        state_bytes: Bytes,
    ) -> LoroResult<()> {
        self.decode_twice(shallow_bytes, state_bytes)
    }

    pub(crate) fn decode_twice(
        &mut self,
        bytes_a: bytes::Bytes,
        bytes_b: bytes::Bytes,
    ) -> Result<(), loro_common::LoroError> {
        assert!(self.kv.is_empty());
        // TODO: add assert that all containers in the store should be empty right now
        self.kv
            .import(bytes_a)
            .map_err(|e| loro_common::LoroError::DecodeError(e.into_boxed_str()))?;
        self.kv
            .import(bytes_b)
            .map_err(|e| loro_common::LoroError::DecodeError(e.into_boxed_str()))?;
        self.kv.remove(FRONTIERS_KEY);
        self.reset_after_kv_import();
        Ok(())
    }

    pub fn load_all(&mut self) {
        if self.load_state == (LoadState::AllLoaded { complete: true }) {
            return;
        }

        let entries = self.kv.scan_all_entries();
        let pages = &mut self.pages;
        let live_pages = &mut self.live_pages;
        let arena = &self.arena;
        arena.with_guards(|guards| {
            for (k, v) in entries {
                let cid = ContainerID::from_bytes(&k);
                let idx = guards.register_container(&cid);
                if Self::contains_idx_in(pages, idx) {
                    // the container is already loaded
                    // the content in `pages` is guaranteed to be newer than the content in `kv`
                    continue;
                }

                // Zero-copy on purpose: a full load keeps every entry of every block, so
                // copying them would free nothing and add one allocation per container.
                let container = ContainerWrapper::new_from_bytes(v);
                Self::insert_entry(pages, live_pages, idx, container);
            }
        });

        self.load_state = LoadState::AllLoaded { complete: true };
    }

    pub fn load_root_containers(&mut self) -> LoadAllFlag {
        self.load_roots();
        LoadAllFlag
    }

    pub fn load_roots(&mut self) {
        if self.load_state != LoadState::Lazy {
            return;
        }

        let arena = &self.arena;
        // Root container keys all carry the high bit (`0b1000_0000`) on byte 0,
        // while normal container keys and `FRONTIERS_KEY` start below `0x80`.
        let keys = self.kv.scan_keys(
            std::ops::Bound::Included(&[0x80]),
            std::ops::Bound::Unbounded,
        );
        arena.with_guards(|guards| {
            for k in keys {
                let cid = ContainerID::from_bytes(&k);
                if cid.is_root() {
                    guards.register_container(&cid);
                }
            }
        });
        self.load_state = LoadState::RootsLoaded;
    }

    pub(crate) fn can_import_snapshot(&self) -> bool {
        if !self.kv.is_empty() {
            return false;
        }

        self.iter_entries().all(|(_, c)| c.is_state_empty())
    }

    #[cfg(test)]
    pub(super) fn all_page_state_byte_caches_populated_for_test(&self) -> bool {
        self.pages
            .iter()
            .flatten()
            .all(|page| page.cached_state_bytes.get().is_some())
    }

    #[cfg(test)]
    pub(super) fn has_cached_value_for_test(&self, idx: ContainerIdx) -> bool {
        Self::get_entry_in(&self.pages, idx).is_some_and(|entry| entry.has_cached_value_for_test())
    }

    /// Number of wrappers currently holding an evictable cached decoded value.
    /// Must stay bounded by the configured limit no matter how many
    /// containers have been read (loro-dev/loro#1092).
    /// Address of the lazy bytes a resident wrapper keeps, to tell a copy from a slice of
    /// the KV store's block.
    #[cfg(test)]
    pub(super) fn lazy_bytes_ptr_for_test(&self, idx: ContainerIdx) -> Option<*const u8> {
        Self::get_entry_in(&self.pages, idx)?.lazy_bytes_ptr_for_test()
    }

    #[cfg(test)]
    pub(super) fn kv_get_for_test(&self, key: &[u8]) -> Option<Bytes> {
        self.kv.get(key)
    }

    #[cfg(test)]
    pub(super) fn cached_value_count_for_test(&self) -> usize {
        self.iter_entries()
            .filter(|(_, entry)| entry.is_evictable_cached_value())
            .count()
    }

    #[cfg(test)]
    pub(super) fn has_materialized_map_value_for_test(&self, idx: ContainerIdx) -> bool {
        Self::get_entry_in(&self.pages, idx)
            .is_some_and(|entry| entry.has_materialized_map_value_for_test())
    }
}

impl InnerStore {
    #[cfg(test)]
    pub(crate) fn new(arena: SharedArena, config: Configure) -> Self {
        Self::new_with_peer_and_cache(
            arena,
            config,
            Arc::new(AtomicU64::new(0)),
            SharedBlockCache::default_per_doc(),
        )
    }

    fn from_kv(arena: SharedArena, config: Configure, peer: Arc<AtomicU64>, kv: KvWrapper) -> Self {
        Self {
            arena,
            pages: Vec::new(),
            live_pages: 0,
            kv,
            load_state: LoadState::AllLoaded { complete: true },
            config,
            peer,
            value_cache_queue: VecDeque::new(),
            value_cache_bytes: 0,
            demote_clock_hand: 0,
            parent_resolver_installed: false,
            created_journal_stack: Vec::new(),
            demote_epoch: 0,
            access_epoch: 1,
            recently_demoted: BoundedEpochMap::default(),
            refault_protected: BoundedEpochMap::default(),
            refaults_since_last_sweep: false,
        }
    }

    pub(super) fn new_with_peer_and_cache(
        arena: SharedArena,
        config: Configure,
        peer: Arc<AtomicU64>,
        block_cache: SharedBlockCache,
    ) -> Self {
        Self::from_kv(
            arena,
            config,
            peer,
            KvWrapper::new_mem_with_cache(block_cache),
        )
    }

    pub(crate) fn value_cache_bytes(&self) -> usize {
        self.value_cache_bytes
    }

    pub(crate) fn estimated_state_bytes(&self) -> usize {
        let total = self
            .pages
            .iter()
            .filter_map(Option::as_deref)
            .map(|p| p.state_bytes().saturating_add(p.overhead_bytes()))
            .sum::<usize>()
            .saturating_add(self.pages.capacity() * std::mem::size_of::<Option<Box<StorePage>>>());
        #[cfg(debug_assertions)]
        {
            let fresh = self
                .iter_entries()
                .filter(|(_, c)| c.is_materialized_state())
                .map(|(_, c)| c.estimated_state_bytes())
                .sum::<usize>()
                + self
                    .pages
                    .iter()
                    .filter_map(Option::as_deref)
                    .map(StorePage::overhead_bytes)
                    .sum::<usize>()
                + self.pages.capacity() * std::mem::size_of::<Option<Box<StorePage>>>();
            assert_eq!(total, fresh, "page statistics cache is stale");
        }
        total
    }

    pub(crate) fn kv_estimated_bytes(&self) -> usize {
        self.kv.estimated_memory_bytes()
    }

    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.kv.spilled_disk_bytes()
    }

    pub(crate) fn take_spill_error(&self) -> Option<String> {
        self.kv.take_spill_error()
    }

    pub(crate) fn set_block_cache(&mut self, cache: SharedBlockCache) {
        self.kv.set_block_cache(cache);
    }

    pub(crate) fn flush_kv(&mut self) {
        self.kv.flush_compressed();
    }

    pub(crate) fn new_empty_same_backend(
        &self,
        arena: SharedArena,
        config: Configure,
        peer: Arc<AtomicU64>,
    ) -> Self {
        Self::from_kv(arena, config, peer, self.kv.new_empty_same_backend())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn fill_kv_backend(
        &self,
        new_backend: &Arc<Mutex<dyn KvStore>>,
    ) -> Result<(), String> {
        self.kv.fill_backend(new_backend)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_kv_backend(&mut self, new_backend: Arc<Mutex<dyn KvStore>>) {
        self.kv.install_backend(new_backend);
        self.parent_resolver_installed = false;
        self.ensure_parent_resolver_installed();
    }

    fn ensure_parent_resolver_installed(&mut self) {
        if self.parent_resolver_installed {
            return;
        }
        let kv = self.kv.downgrade();
        self.arena
            .set_parent_resolver(Some(move |child_id: ContainerID| {
                let kv = kv.upgrade()?;
                let k = child_id.to_bytes();
                let v = kv.get(&k)?;
                let c = ContainerWrapper::new_from_bytes(v);
                c.parent().cloned()
            }));
        self.parent_resolver_installed = true;
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) -> usize {
        let mut freed = 0usize;
        for (_, c) in self.iter_entries_mut() {
            if c.is_materialized_state() {
                let before = c.estimated_state_bytes();
                c.reclaim_auxiliary_caches();
                let after = c.estimated_state_bytes();
                freed = freed.saturating_add(before.saturating_sub(after));
            }
        }
        freed
    }

    /// Demote cold materialized container states to `self.kv` until
    /// materialized state bytes drop to `target_state_bytes`.
    ///
    /// In soft watermark mode (`hard_or_force == false`), this uses three passes:
    /// - Pass 0: give referenced or current-epoch containers a second chance and
    ///   skip refault-protected hot containers.
    /// - Pass 1: demote older-epoch containers first without evicting containers
    ///   touched in the current operation epoch or refault-protected containers.
    /// - Pass 2: if still above `target_state_bytes`, demote remaining
    ///   non-refault-protected containers (while keeping `refault_protected` hot
    ///   containers pinned until cooldown expires).
    ///
    /// In hard/forced mode (`hard_or_force == true`), refault and current-epoch
    /// protections are bypassed so `reclaim_memory()` and hard limits stay
    /// deterministic.
    pub(crate) fn demote_cold_states(
        &mut self,
        target_state_bytes: usize,
        pinned: &FxHashSet<ContainerIdx>,
        hard_or_force: bool,
    ) -> DemoteResult {
        let had_refaults = self.take_had_refaults();
        let mut cur_bytes = self.estimated_state_bytes();
        if cur_bytes <= target_state_bytes || self.live_pages == 0 {
            return DemoteResult {
                reclaimed_bytes: 0,
                blocked_by_protection: false,
                had_refaults,
            };
        }

        self.demote_epoch = self.demote_epoch.saturating_add(1);
        self.prune_expired_refault_state();
        self.ensure_parent_resolver_installed();
        let journal_set: FxHashSet<ContainerIdx> = self
            .created_journal_stack
            .iter()
            .flat_map(|v| v.iter().copied())
            .collect();
        let total_slots = self.pages.len() * PAGE_SIZE;
        let current_epoch = self.access_epoch;
        let max_passes = if hard_or_force { 2 } else { 3 };
        let mut reclaimed = 0usize;
        let mut blocked_by_protection = false;
        let mut updates: Vec<(Bytes, Bytes)> = Vec::new();
        let mut demoted_idxs: Vec<ContainerIdx> = Vec::new();
        let mut refreshed_hot_idxs: Vec<ContainerIdx> = Vec::new();
        let deleted = self.config.deleted_root_containers.lock();

        for pass in 0..max_passes {
            let start_hand = self.demote_clock_hand % total_slots;
            let mut step = 0usize;
            while step < total_slots {
                if cur_bytes <= target_state_bytes || self.live_pages == 0 {
                    break;
                }
                let slot = (start_hand + step) % total_slots;
                let (page_idx, offset) = Self::page_and_offset(slot);
                let Some(page) = self.pages[page_idx].as_mut() else {
                    step += (PAGE_SIZE - offset).min(total_slots - step);
                    continue;
                };
                step += 1;
                page.cached_state_bytes.set(None);
                let Some(c) = page.slots.get_mut(offset).and_then(Option::as_mut) else {
                    continue;
                };
                if !c.is_materialized_state() {
                    continue;
                }
                let before_aux = c.estimated_state_bytes();
                c.reclaim_auxiliary_caches();
                let after_aux = c.estimated_state_bytes();
                let aux_freed = before_aux.saturating_sub(after_aux);
                if aux_freed > 0 {
                    reclaimed = reclaimed.saturating_add(aux_freed);
                    cur_bytes = cur_bytes.saturating_sub(aux_freed);
                    if cur_bytes <= target_state_bytes {
                        self.demote_clock_hand = (slot + 1) % total_slots;
                        break;
                    }
                }

                let kind = c.kind();
                let idx = ContainerIdx::from_index_and_type(slot as u32, kind);
                if pinned.contains(&idx) || journal_set.contains(&idx) || c.is_state_empty() {
                    continue;
                }
                if !hard_or_force {
                    if self
                        .refault_protected
                        .get(&idx)
                        .is_some_and(|until| self.demote_epoch <= until)
                    {
                        if pass == 0 && c.last_access_epoch() >= current_epoch {
                            refreshed_hot_idxs.push(idx);
                        }
                        if pass == max_passes - 1 {
                            blocked_by_protection = true;
                        }
                        continue;
                    }
                    if pass == 0 {
                        if c.last_access_epoch() >= current_epoch {
                            let _ = c.take_state_referenced();
                            continue;
                        }
                        if c.take_state_referenced() {
                            continue;
                        }
                    } else if pass == 1 && c.last_access_epoch() >= current_epoch {
                        continue;
                    }
                } else if pass == 0 && c.take_state_referenced() {
                    continue;
                }
                let Some(cid) = self.arena.get_container_id(idx) else {
                    continue;
                };
                if cid.is_root() && deleted.contains(&cid) && c.is_deleted_root_value_cleared() {
                    continue;
                }

                let entry_bytes = c.estimated_state_bytes();
                let encoded = (!c.is_flushed()).then(|| c.encode());
                if let Some(value) = encoded {
                    updates.push((cid.to_bytes().into(), value));
                }
                let page_overhead_before = self.pages[page_idx]
                    .as_deref()
                    .map_or(0, StorePage::overhead_bytes);
                if let Some(mut old) =
                    Self::take_slot_in(&mut self.pages, &mut self.live_pages, slot)
                {
                    self.value_cache_bytes = self
                        .value_cache_bytes
                        .saturating_sub(old.take_accounted_value_cache_bytes());
                }
                demoted_idxs.push(idx);
                #[cfg(test)]
                COLD_STATE_DEMOTIONS.with(|n| n.set(n.get() + 1));
                let page_overhead_after = self.pages[page_idx]
                    .as_deref()
                    .map_or(0, StorePage::overhead_bytes);
                let page_freed = page_overhead_before.saturating_sub(page_overhead_after);
                let freed = entry_bytes.saturating_add(page_freed);
                self.load_state.mark_evicted();
                reclaimed = reclaimed.saturating_add(freed);
                cur_bytes = cur_bytes.saturating_sub(freed);
                self.demote_clock_hand = (slot + 1) % total_slots;
            }
            if cur_bytes <= target_state_bytes || self.live_pages == 0 {
                break;
            }
        }
        drop(deleted);
        if !hard_or_force {
            let epoch = self.demote_epoch;
            let extended_until = epoch.saturating_add(REFAULT_COOLDOWN_EPOCHS);
            for idx in refreshed_hot_idxs {
                self.refault_protected.upsert(idx, extended_until, true);
            }
            for idx in demoted_idxs {
                self.recently_demoted.upsert(idx, epoch, false);
            }
        } else {
            for idx in demoted_idxs {
                self.recently_demoted.remove(&idx);
                self.refault_protected.remove(&idx);
            }
        }
        self.compact_trailing_empty_pages();

        if !updates.is_empty() {
            self.kv.set_all(updates);
        }
        DemoteResult {
            reclaimed_bytes: reclaimed,
            blocked_by_protection,
            had_refaults,
        }
    }

    pub(crate) fn fork(
        &mut self,
        arena: SharedArena,
        peer: Arc<AtomicU64>,
        config: &Configure,
    ) -> InnerStore {
        // PERF: we can try to reuse
        let bytes = self.encode();
        let mut new_store = Self::new_with_peer_and_cache(
            arena,
            config.clone(),
            peer,
            SharedBlockCache::default_per_doc(),
        );
        new_store.decode(bytes).unwrap();
        new_store
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro_common::{ContainerType, ID};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[test]
    fn budget_statistics_recompute_only_the_modified_page() {
        let doc = crate::LoroDoc::new_auto_commit();
        for i in 0..PAGE_SIZE * 8 {
            doc.get_map(format!("page-{i}")).insert("v", 0).unwrap();
        }
        doc.commit_then_renew();
        doc.set_memory_budget(crate::memory::MemoryBudget::new().with_max_doc_bytes(1 << 30));
        let map = doc.get_map("page-0");
        let _ = doc.memory_stats();
        PAGE_STATS_RECOMPUTES.with(|n| n.set(0));
        for i in 1..=20 {
            map.insert("v", i).unwrap();
            doc.commit_then_renew();
            let _ = doc.memory_stats();
        }
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 20));
    }

    #[test]
    fn read_only_hits_do_not_recompute_page_statistics() {
        let doc = crate::LoroDoc::new_auto_commit();
        let map = doc.get_map("map");
        map.insert("v", 42).unwrap();
        let list = doc.get_list("list");
        list.push("item").unwrap();
        let text = doc.get_text("text");
        text.insert(0, "hello", crate::cursor::PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();

        // Import into a fresh doc so the text state starts out unloaded.
        let snapshot = doc.export(crate::encoding::ExportMode::Snapshot).unwrap();
        let loaded = crate::LoroDoc::new_auto_commit();
        loaded.import(&snapshot).unwrap();
        let loaded_map = loaded.get_map("map");
        let loaded_list = loaded.get_list("list");
        let loaded_text = loaded.get_text("text");
        // Materialize map and list first, leaving the text unloaded in its wrapper.
        assert_eq!(loaded_map.get("v"), Some(42.into()));
        assert_eq!(loaded_list.get(0), Some("item".into()));
        let _ = loaded.memory_stats();

        PAGE_STATS_RECOMPUTES.with(|n| n.set(0));
        // Repeated read-only hits on materialized map/list do not invalidate page stats.
        for _ in 0..10 {
            assert_eq!(loaded_map.get("v"), Some(42.into()));
            assert_eq!(loaded_list.get(0), Some("item".into()));
            let _ = loaded.memory_stats();
        }
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 0));

        // `to_string` decodes `LazyDecodedValue::Text` without materializing `State`,
        // so page state statistics stay valid across both initial decode and cache hits.
        for _ in 0..10 {
            assert_eq!(loaded_text.to_string(), "hello");
            let _ = loaded.memory_stats();
        }
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 0));

        // Lazy `slice` (Unicode) reads from `LazyDecodedValue::Text` without
        // materializing `State`, so page state statistics remain valid.
        assert_eq!(
            loaded_text
                .slice(0, 5, crate::cursor::PosType::Unicode)
                .unwrap(),
            "hello"
        );
        let _ = loaded.memory_stats();
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 0));

        // `slice` with `PosType::Entity` materializes `State::RichtextState`,
        // invalidating the page once; subsequent reads on the materialized text
        // state do not recompute page stats.
        assert_eq!(
            loaded_text
                .slice(0, 5, crate::cursor::PosType::Entity)
                .unwrap(),
            "hello"
        );
        let _ = loaded.memory_stats();
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 1));

        PAGE_STATS_RECOMPUTES.with(|n| n.set(0));
        for _ in 0..10 {
            assert_eq!(loaded_text.to_string(), "hello");
            assert_eq!(loaded_text.len_unicode(), 5);
            let _ = loaded.memory_stats();
        }
        PAGE_STATS_RECOMPUTES.with(|n| assert_eq!(n.get(), 0));
    }

    #[test]
    fn full_clock_sweep_visits_every_cold_container() {
        for count in [5, 100, 1000] {
            for hand in [0, 3] {
                let doc = crate::LoroDoc::new_auto_commit();
                for i in 0..count {
                    doc.get_map(format!("m{i}")).insert("k", i as i64).unwrap();
                }
                doc.commit_then_renew();
                let expected = doc.get_deep_value();
                {
                    let mut state = doc.app_state().lock();
                    let store = &mut state.store.store;
                    store.demote_clock_hand = hand;
                    store.demote_cold_states(0, &Default::default(), true);
                    assert!(
                        store
                            .iter_entries()
                            .all(|(_, c)| !c.is_materialized_state()),
                        "count={count}, hand={hand}"
                    );
                }
                assert_eq!(doc.get_deep_value(), expected);
                doc.get_map("m0").insert("after", true).unwrap();
                doc.commit_then_renew();
            }
        }
    }

    fn encoded_container_header(kind: ContainerType, parent: Option<ContainerID>) -> Bytes {
        let mut output = Vec::new();
        output.push(kind.to_u8());
        leb128::write::unsigned(&mut output, 2).unwrap();
        postcard::to_io(&parent, &mut output).unwrap();
        output.into()
    }

    fn mergeable_child_entry() -> (ContainerID, Bytes) {
        let parent_id = ContainerID::new_normal(ID::new(1, 0), ContainerType::Map);
        let child_id = ContainerID::new_mergeable(&parent_id, "field", ContainerType::Text);
        let value = encoded_container_header(ContainerType::Text, Some(parent_id));
        (child_id, value)
    }

    fn install_parent_resolver_guard(
        arena: &SharedArena,
        loading: Arc<AtomicBool>,
    ) -> Arc<AtomicBool> {
        let resolver_called = Arc::new(AtomicBool::new(false));
        let called = resolver_called.clone();
        arena.set_parent_resolver(Some(move |_child_id: ContainerID| {
            assert!(
                !loading.load(Ordering::SeqCst),
                "lazy parent resolver must not run while loading from KV"
            );
            called.store(true, Ordering::SeqCst);
            None
        }));
        resolver_called
    }

    fn kv_bytes_with_entry(cid: ContainerID, value: Bytes) -> Bytes {
        let kv = KvWrapper::new_mem();
        kv.set_all(vec![(Bytes::from(cid.to_bytes()), value)]);
        kv.export()
    }

    #[test]
    fn load_all_does_not_resolve_parent_while_loading_from_kv() {
        let arena = SharedArena::new();
        let mut store = InnerStore::new(arena.clone(), Configure::default());
        let loading = Arc::new(AtomicBool::new(false));
        let resolver_called = install_parent_resolver_guard(&arena, loading.clone());
        let (child_id, value) = mergeable_child_entry();
        let child_id_for_depth = child_id.clone();
        store.load_state = LoadState::Lazy;
        store
            .kv
            .set_all(vec![(Bytes::from(child_id.to_bytes()), value)]);

        loading.store(true, Ordering::SeqCst);
        store.load_all();
        loading.store(false, Ordering::SeqCst);
        assert!(!resolver_called.load(Ordering::SeqCst));

        let child_idx = arena.id_to_idx(&child_id_for_depth).unwrap();
        let _ = arena.get_depth(child_idx);
        assert!(
            resolver_called.load(Ordering::SeqCst),
            "lazy parent resolver should still work after load_all returns"
        );
    }

    #[test]
    fn load_roots_does_not_resolve_parent_while_loading_from_kv() {
        let arena = SharedArena::new();
        let mut store = InnerStore::new(arena.clone(), Configure::default());
        let loading = Arc::new(AtomicBool::new(false));
        let resolver_called = install_parent_resolver_guard(&arena, loading.clone());
        let (child_id, value) = mergeable_child_entry();
        let child_id_for_depth = child_id.clone();
        store.load_state = LoadState::Lazy;
        store
            .kv
            .set_all(vec![(Bytes::from(child_id.to_bytes()), value)]);

        loading.store(true, Ordering::SeqCst);
        store.load_roots();
        loading.store(false, Ordering::SeqCst);
        assert!(!resolver_called.load(Ordering::SeqCst));

        let child_idx = arena.id_to_idx(&child_id_for_depth).unwrap();
        let _ = arena.get_depth(child_idx);
        assert!(
            resolver_called.load(Ordering::SeqCst),
            "lazy parent resolver should still work after load_roots returns"
        );
    }

    #[test]
    fn decode_twice_does_not_resolve_parent_while_loading_from_kv() {
        let arena = SharedArena::new();
        let mut store = InnerStore::new(arena.clone(), Configure::default());
        let loading = Arc::new(AtomicBool::new(false));
        let resolver_called = install_parent_resolver_guard(&arena, loading.clone());
        let root_id = ContainerID::new_root("root", ContainerType::Map);
        let child_id = ContainerID::new_normal(ID::new(1, 0), ContainerType::Text);
        let value = encoded_container_header(ContainerType::Text, Some(root_id.clone()));
        let bytes = kv_bytes_with_entry(child_id.clone(), value);

        loading.store(true, Ordering::SeqCst);
        store.decode_twice(bytes, Bytes::new()).unwrap();
        loading.store(false, Ordering::SeqCst);
        assert!(!resolver_called.load(Ordering::SeqCst));
        assert_eq!(store.load_state, LoadState::Lazy);
        assert!(
            arena.id_to_idx(&child_id).is_none(),
            "decode_twice should keep containers lazy until accessed"
        );

        let child_idx = arena.register_container(&child_id);
        let root_idx = arena.register_container(&root_id);
        assert_eq!(arena.get_parent(child_idx), Some(root_idx));
        assert_eq!(arena.get_depth(child_idx).map(|d| d.get()), Some(2));
    }

    #[test]
    fn sparse_high_index_uses_single_page_and_frees_on_remove() {
        let arena = SharedArena::new();
        for i in 0..500 {
            let cid = ContainerID::new_root(&format!("r{i}"), ContainerType::List);
            arena.register_container(&cid);
        }
        let target_cid = ContainerID::new_root("target", ContainerType::List);
        let target_idx = arena.register_container(&target_cid);
        assert_eq!(target_idx.to_index(), 500);

        let mut store = InnerStore::new(arena, Configure::default());
        store.begin_created_journal();
        store.ensure_container(&target_cid);
        assert_eq!(store.live_pages, 1);
        assert_eq!(store.pages.len(), 500 / PAGE_SIZE + 1);
        assert!(store.pages[0].is_none());

        let created = store.take_created_journal();
        store.remove_created(&created);
        assert_eq!(store.live_pages, 0);
        assert!(store.pages.is_empty());
    }

    #[test]
    fn dropping_inner_store_releases_parent_resolver_kv_store() {
        let arena = SharedArena::new();
        arena.set_creator_resolver(|_, _| crate::arena::CreatorOp::Absent);
        let root_id = ContainerID::new_root("root", ContainerType::Map);
        let child_id = ContainerID::new_normal(ID::new(1, 0), ContainerType::Text);
        let child_idx = arena.register_container(&child_id);
        let value = encoded_container_header(ContainerType::Text, Some(root_id));
        let bytes = kv_bytes_with_entry(child_id, value);

        let mut store = InnerStore::new(arena.clone(), Configure::default());
        store.decode_twice(bytes, Bytes::new()).unwrap();
        let kv_weak = store.kv.downgrade();
        assert!(kv_weak.upgrade().is_some());

        drop(store);
        assert!(
            kv_weak.upgrade().is_none(),
            "parent_resolver must hold a Weak KvStore so dropping InnerStore frees it"
        );
        assert_eq!(arena.get_parent(child_idx), None);
    }
}
