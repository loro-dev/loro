use std::{marker::PhantomData, sync::Arc};

use crate::sync::Mutex;
use either::Either;
use generic_btree::rle::{HasLength as _, Sliceable};
use loro_common::{
    ContainerType, Counter, FxHashMap, FxHashSet, HasLamport, IdFull, IdLp, InternalString,
    LoroValue, OrderedMap, OrderedSet, PeerID, ID,
};
use rle::HasLength;

use crate::{
    change::{Change, Lamport},
    container::{
        idx::ContainerIdx,
        list::list_op::InnerListOp,
        richtext::{richtext_state::RichtextStateChunk, AnchorType, StyleOp},
        tree::tree_op::TreeOp,
    },
    delta::{MapDelta, MapValue},
    diff_calc::tree::{MoveLamportAndID, TreeCacheForDiff},
    encoding::value_register::ValueRegister,
    op::{InnerContent, RichOp, SliceWithId},
    oplog::ChangeStore,
    state::{ContainerCreationContext, GcStore, TreeParentId},
    OpLog, VersionVector,
};

/// A cache for the history of a container.
///
/// There are cases where a container needs a view of the history of the container.
/// For example, when switching to an older version, a map container may need to know the value of a key at a certain version.
/// This cache provides a faster way to do that than scanning the oplog.
#[derive(Debug)]
pub(crate) struct ContainerHistoryCache {
    change_store: ChangeStore,
    shallow_root_state: Option<Arc<GcStore>>,
    for_checkout: Option<ForCheckout>,
    for_importing: Option<FxHashMap<ContainerIdx, TreeOpGroup>>,
    /// Maps whose shallow-root entries are already in the checkout index.
    /// Map entries are seeded per container on first use; see
    /// [`Self::ensure_shallow_map_seeded`].
    shallow_maps_seeded: FxHashSet<ContainerIdx>,
}

#[derive(Debug, Default)]
pub(crate) struct ForCheckout {
    pub(crate) map: MapHistoryCache,
    pub(crate) movable_list: MovableListHistoryCache,
}

#[derive(Clone, Copy)]
pub(crate) struct HasImportingCacheMark {
    _private: PhantomData<()>,
}

impl ForCheckout {
    fn insert(&mut self, op: &RichOp) {
        match op.raw_op().container.get_type() {
            ContainerType::Map => self.map.insert(op),
            ContainerType::MovableList => self.movable_list.insert(op),
            _ => {}
        }
    }
}

impl ContainerHistoryCache {
    pub(crate) fn new(change_store: ChangeStore, gc: Option<Arc<GcStore>>) -> Self {
        Self {
            change_store,
            for_checkout: Default::default(),
            for_importing: Default::default(),
            shallow_root_state: gc,
            shallow_maps_seeded: Default::default(),
        }
    }

    fn insert_change_ops(
        for_checkout: &mut Option<ForCheckout>,
        for_importing: &mut Option<FxHashMap<ContainerIdx, TreeOpGroup>>,
        change: &Change,
        record_checkout: bool,
        record_importing: bool,
    ) {
        for op in change.ops.iter() {
            match op.container.get_type() {
                ContainerType::Map | ContainerType::MovableList if record_checkout => {
                    if let Some(cache) = for_checkout.as_mut() {
                        let rich_op = RichOp::new_by_change(change, op);
                        cache.insert(&rich_op);
                    }
                }
                ContainerType::Tree if record_importing => {
                    if let Some(map) = for_importing.as_mut() {
                        let rich_op = RichOp::new_by_change(change, op);
                        map.entry(op.container).or_default().insert(&rich_op);
                    }
                }
                _ => continue,
            }
        }
    }

    pub(crate) fn insert_by_new_change(
        &mut self,
        change: &Change,
        for_checkout: bool,
        for_importing: bool,
    ) {
        if self.for_checkout.is_none() && self.for_importing.is_none() {
            return;
        }
        Self::insert_change_ops(
            &mut self.for_checkout,
            &mut self.for_importing,
            change,
            for_checkout,
            for_importing,
        );
    }

    pub(crate) fn get_checkout_index(&mut self) -> &ForCheckout {
        self.ensure_all_caches_exist();
        self.for_checkout.as_ref().unwrap()
    }

    pub(crate) fn ensure_all_caches_exist(&mut self) {
        let mut record_for_checkout = false;
        let mut record_for_importing = false;
        if self.for_checkout.is_none() {
            self.for_checkout = Some(ForCheckout::default());
            record_for_checkout = true;
        }

        if self.for_importing.is_none() {
            self.for_importing = Some(FxHashMap::default());
            record_for_importing = true;
        }

        if !record_for_checkout && !record_for_importing {
            return;
        }

        self.init_cache_by_visit_all_change_slow(record_for_checkout, record_for_importing);
    }

    #[cfg(test)]
    pub(crate) fn has_importing_caches(&self) -> bool {
        self.for_importing.is_some()
    }

    pub(crate) fn ensure_importing_caches_exist(&mut self) -> HasImportingCacheMark {
        if self.for_importing.is_some() {
            return HasImportingCacheMark {
                _private: PhantomData,
            };
        }

        self.for_importing = Some(FxHashMap::default());
        self.init_cache_by_visit_all_change_slow(false, true);
        HasImportingCacheMark {
            _private: PhantomData,
        }
    }

    fn init_cache_by_visit_all_change_slow(&mut self, for_checkout: bool, for_importing: bool) {
        if self.for_checkout.is_none() && self.for_importing.is_none() {
            return;
        }

        if !for_checkout && !for_importing {
            return;
        }

        let (for_checkout_cache, for_importing_cache) =
            (&mut self.for_checkout, &mut self.for_importing);
        self.change_store.index_all_changes(&mut |c| {
            Self::insert_change_ops(
                for_checkout_cache,
                for_importing_cache,
                c,
                for_checkout,
                for_importing,
            );
        });

        let default_ctx = ContainerCreationContext {
            configure: &Default::default(),
            peer: 0,
        };

        if let Some(state) = self.shallow_root_state.as_ref() {
            ensure_cov::notify_cov(
                "loro_internal::history_cache::init_cache_by_visit_all_change_slow::visit_gc",
            );
            let mut store = state.store.lock();
            // Maps are seeded per container on first use, so only movable lists
            // and trees are loaded here; decoding every container of a large
            // shallow root dominated the first concurrent map import.
            for idx in store.tree_and_movable_list_idxs() {
                let Some(c) = store.get_mut(idx) else {
                    continue;
                };
                if !matches!(
                    idx.get_type(),
                    ContainerType::MovableList | ContainerType::Tree
                ) {
                    continue;
                }

                match c.get_state(idx, default_ctx) {
                    crate::state::State::MovableListState(l) => {
                        if for_checkout {
                            let c = self.for_checkout.as_mut().unwrap();
                            for (idlp, elem) in l.elements() {
                                let item = l.get_list_item(elem.pos).unwrap();
                                c.movable_list.record_shallow_root_state(
                                    item.id,
                                    elem.value_id,
                                    idlp.peer,
                                    idlp.lamport.into(),
                                    elem.value.clone(),
                                );
                            }
                        }
                    }
                    crate::state::State::TreeState(t) => {
                        if for_importing {
                            let tree = self.for_importing.as_mut().unwrap().entry(idx).or_default();
                            // Deleted nodes are seeded too: a retained op can revive a node
                            // deleted before the shallow root (e.g. move a child out of a
                            // deleted parent), and the diff calculator then needs the node's
                            // subtree at the root to re-create it and to retreat later moves.
                            tree.record_shallow_root_state(
                                t.tree_nodes()
                                    .into_iter()
                                    .chain(t.deleted_tree_nodes())
                                    .map(|node| MoveLamportAndID {
                                        id: node.last_move_op,
                                        op: Arc::new(if node.parent == TreeParentId::Deleted {
                                            TreeOp::Delete { target: node.id }
                                        } else {
                                            TreeOp::Create {
                                                target: node.id,
                                                parent: node.parent.tree_id(),
                                                position: node.fractional_index.clone(),
                                            }
                                        }),
                                        effected: true,
                                    })
                                    .collect(),
                            );
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    pub(crate) fn get_tree(
        &self,
        container_idx: &ContainerIdx,
        _: HasImportingCacheMark,
    ) -> Option<&TreeOpGroup> {
        self.for_importing.as_ref().unwrap().get(container_idx)
    }

    pub(crate) fn has_cache(&self) -> bool {
        self.for_checkout.is_some()
    }

    pub(crate) fn free(&mut self) {
        self.for_checkout = None;
        self.shallow_maps_seeded.clear();
    }

    pub(crate) fn free_all(&mut self) {
        self.for_checkout = None;
        self.for_importing = None;
        self.shallow_maps_seeded.clear();
    }

    pub(crate) fn estimated_memory_bytes(&self) -> usize {
        let checkout_bytes = self.for_checkout.as_ref().map_or(0, |c| {
            c.map
                .map
                .len()
                .saturating_mul(std::mem::size_of::<MapHistoryCacheEntry>() + 32)
                .saturating_add(c.map.keys.len().saturating_mul(32))
                .saturating_add(
                    c.movable_list
                        .move_set
                        .len()
                        .saturating_mul(std::mem::size_of::<MovableListDeltaEntry<Counter>>() + 32),
                )
                .saturating_add(c.movable_list.set_set.len().saturating_mul(
                    std::mem::size_of::<MovableListDeltaEntry<Either<Counter, Box<LoroValue>>>>()
                        + 32,
                ))
        });
        let importing_bytes = self.for_importing.as_ref().map_or(0, |map| {
            map.values()
                .map(|t| {
                    t.ops
                        .len()
                        .saturating_mul(std::mem::size_of::<(IdLp, GroupedTreeOpInfo)>() + 48)
                })
                .sum::<usize>()
                .saturating_add(map.capacity().saturating_mul(48))
        });
        let seeded_bytes = self
            .shallow_maps_seeded
            .capacity()
            .saturating_mul(std::mem::size_of::<ContainerIdx>() + 8);
        checkout_bytes
            .saturating_add(importing_bytes)
            .saturating_add(seeded_bytes)
    }

    pub(crate) fn set_shallow_root_store(&mut self, shallow_root_store: Option<Arc<GcStore>>) {
        self.shallow_root_state = shallow_root_store;
        self.shallow_maps_seeded.clear();
    }

    fn with_shallow_root_state<R>(
        shallow_root_state: Option<&Arc<GcStore>>,
        idx: ContainerIdx,
        f: impl FnOnce(&crate::state::State) -> R,
    ) -> Option<R> {
        let state = shallow_root_state?;
        let mut store = state.store.lock();
        let wrapper = store.get_mut(idx)?;
        let ctx = ContainerCreationContext {
            configure: &Default::default(),
            peer: 0,
        };
        Some(f(wrapper.get_state(idx, ctx)))
    }

    /// Ensure the checkout index exists and holds `idx`'s shallow-root map entries.
    ///
    /// Seed only the maps a diff needs, before resolving their changed keys
    /// together. Loading the entire shallow root can be expensive.
    pub(crate) fn ensure_shallow_map_seeded(&mut self, idx: ContainerIdx) {
        self.ensure_all_caches_exist();
        if !self.shallow_maps_seeded.insert(idx) {
            return;
        }
        let cache = self.for_checkout.as_mut().unwrap();
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            if let crate::state::State::MapState(m) = state {
                for (k, v) in m.iter() {
                    cache.map.record_shallow_root_state_entry(idx, k, v);
                }
            }
        });
    }

    /// Whether the tree `idx` holds node `target` in the shallow root state, deleted
    /// nodes included. Nodes created before the shallow root cannot be resolved from the
    /// trimmed history.
    pub(crate) fn shallow_root_has_tree_node(
        &self,
        idx: ContainerIdx,
        target: loro_common::TreeID,
    ) -> bool {
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            matches!(state, crate::state::State::TreeState(t) if !t.is_node_unexist(&target))
        })
        .unwrap_or(false)
    }

    /// Whether the movable list `idx` holds `elem_id` in the shallow root state.
    ///
    /// Elements created before the shallow root cannot be resolved from the trimmed
    /// history; the checkout index only knows the ones still alive at the root
    /// (`MovableListHistoryCache::record_shallow_root_state`).
    pub(crate) fn shallow_root_has_movable_list_elem(
        &self,
        idx: ContainerIdx,
        elem_id: IdLp,
    ) -> bool {
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            matches!(
                state,
                crate::state::State::MovableListState(l) if l.elements().contains_key(&elem_id.compact())
            )
        })
        .unwrap_or(false)
    }

    pub(crate) fn find_text_chunks_in(
        &self,
        idx: ContainerIdx,
        target_span: loro_common::IdSpan,
    ) -> Vec<RichtextStateChunk> {
        ensure_cov::notify_cov("loro_internal::history_cache::find_text_chunks_in");
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            let text_state = state.as_richtext_state().unwrap();
            // TODO: FIXME: This could be super slow in some cases
            let mut ans = Vec::new();
            text_state.iter_raw(&mut |chunk| {
                let c_span = chunk.get_id_span();
                if let Some(range) = target_span.get_slice_range_on(&c_span) {
                    ans.push(chunk.slice(range.0..range.1));
                }
            });

            loro_common::compact_sort::sort_unstable_by_key(&mut ans, |x| x.counter());
            let mut normalized = Vec::with_capacity(ans.len());
            let mut covered_end = target_span.counter.start;
            for chunk in ans {
                let span = chunk.get_id_span();
                let start = span.counter.start.max(covered_end);
                let end = span.counter.end.min(target_span.counter.end);
                if start >= end {
                    continue;
                }

                normalized.push(chunk.slice(
                    (start - span.counter.start) as usize..(end - span.counter.start) as usize,
                ));
                covered_end = end;
            }

            normalized
        })
        .unwrap_or_default()
    }

    pub(crate) fn find_text_chunks_in_shallow_root_order(
        &self,
        idx: ContainerIdx,
    ) -> Vec<RichtextStateChunk> {
        ensure_cov::notify_cov(
            "loro_internal::history_cache::find_text_chunks_in_shallow_root_order",
        );
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            let text_state = state.as_richtext_state().unwrap();
            let mut ans = Vec::new();
            text_state.iter_raw(&mut |chunk| {
                ans.push(chunk.slice(0..chunk.rle_len()));
            });
            ans
        })
        .unwrap_or_default()
    }

    pub(crate) fn find_text_style_end_in_shallow_root(
        &self,
        idx: ContainerIdx,
        style_start_id: ID,
    ) -> Option<(StyleOp, usize)> {
        ensure_cov::notify_cov("loro_internal::history_cache::find_text_style_end_in_shallow_root");
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |state| {
            let text_state = state.as_richtext_state().unwrap();
            let mut entity_index = 0;
            let mut ans = None;
            text_state.iter_raw(&mut |chunk| {
                if ans.is_some() {
                    return;
                }

                match chunk {
                    RichtextStateChunk::Text(text) => {
                        entity_index += text.unicode_len() as usize;
                    }
                    RichtextStateChunk::Style { style, anchor_type } => {
                        if style.id() == style_start_id && *anchor_type == AnchorType::End {
                            ans = Some((style.as_ref().clone(), entity_index.saturating_sub(1)));
                        }
                        entity_index += 1;
                    }
                }
            });
            ans
        })
        .flatten()
    }

    pub(crate) fn find_list_chunks_in(
        &self,
        idx: ContainerIdx,
        target_span: loro_common::IdSpan,
    ) -> Vec<SliceWithId> {
        ensure_cov::notify_cov("loro_internal::history_cache::find_list_chunks_in");
        Self::with_shallow_root_state(self.shallow_root_state.as_ref(), idx, |list_state| {
            let mut ans = Vec::with_capacity(target_span.atom_len());
            match list_state {
                crate::state::State::ListState(list) => {
                    for v in list.iter_with_id() {
                        if target_span.contains(v.id.id()) {
                            ans.push(SliceWithId {
                                values: Either::Right(v.v.clone()),
                                id: v.id,
                                elem_id: None,
                            })
                        }
                    }
                }
                crate::state::State::MovableListState(list) => {
                    for (move_id, elem_id, v) in list.iter_with_last_move_id_and_elem_id() {
                        if target_span.contains(move_id.id()) {
                            ans.push(SliceWithId {
                                values: Either::Right(v.clone()),
                                id: move_id,
                                elem_id: Some(elem_id),
                            })
                        }
                    }
                }
                _ => unreachable!(),
            }

            loro_common::compact_sort::sort_unstable_by_key(&mut ans, |x| x.id.counter);
            ans
        })
        .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GroupedMapOpInfo<T = Option<LoroValue>> {
    pub(crate) value: T,
    pub(crate) lamport: Lamport,
    pub(crate) peer: PeerID,
}

#[derive(Debug, Clone)]
struct HistoryCacheEntry<K, V> {
    key: K,
    lamport: Lamport,
    peer: PeerID,
    value: V,
}

impl<K: Ord, V> HistoryCacheEntry<K, V> {
    fn sort_key(&self) -> (&K, Lamport, PeerID) {
        (&self.key, self.lamport, self.peer)
    }
}

impl<K: Ord, V> PartialEq for HistoryCacheEntry<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.sort_key() == other.sort_key()
    }
}

impl<K: Ord, V> Eq for HistoryCacheEntry<K, V> {}

impl<K: Ord, V> PartialOrd for HistoryCacheEntry<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, V> Ord for HistoryCacheEntry<K, V> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_key().cmp(&other.sort_key())
    }
}

fn latest_visible_entry<'a, K: Ord + Copy, V>(
    set: &'a OrderedSet<HistoryCacheEntry<K, V>>,
    key: K,
    max_lamport: Lamport,
    vv: &VersionVector,
    mut dummy_value: impl FnMut() -> V,
    counter_of: impl Fn(&V) -> Option<Counter>,
) -> Option<&'a HistoryCacheEntry<K, V>> {
    let lo = HistoryCacheEntry {
        key,
        lamport: 0,
        peer: 0,
        value: dummy_value(),
    };
    let hi = HistoryCacheEntry {
        key,
        lamport: max_lamport,
        peer: PeerID::MAX,
        value: dummy_value(),
    };
    set.range(lo..=hi).rev().find(|e| {
        counter_of(&e.value).is_none_or(|cnt| vv.get(&e.peer).copied().unwrap_or(0) > cnt)
    })
}

type MapHistoryCacheEntry =
    HistoryCacheEntry<(ContainerIdx, u32), Either<Counter, Box<Option<LoroValue>>>>;

#[derive(Debug, Default)]
pub(crate) struct MapHistoryCache {
    keys: ValueRegister<InternalString>,
    map: OrderedSet<MapHistoryCacheEntry>,
}

impl MapHistoryCache {
    fn insert(&mut self, op: &RichOp) {
        let container = op.raw_op().container;
        let key = match &op.raw_op().content {
            InnerContent::Map(map) => map.key.clone(),
            _ => unreachable!(),
        };

        let key_idx = self.keys.register(&key);
        self.map.insert(HistoryCacheEntry {
            key: (container, key_idx as u32),
            lamport: op.lamport(),
            peer: op.peer,
            value: Either::Left(op.counter()),
        });
    }
    fn record_shallow_root_state_entry(
        &mut self,
        idx: ContainerIdx,
        k: &InternalString,
        v: &MapValue,
    ) {
        let key_idx = self.keys.register(k);
        self.map.insert(HistoryCacheEntry {
            key: (idx, key_idx as u32),
            lamport: v.lamport(),
            peer: v.peer,
            value: Either::Right(Box::new(v.value.clone())),
        });
    }

    /// The entry of the op that wins `key` at `vv`, if any.
    fn latest_entry_at_vv(
        &self,
        container: ContainerIdx,
        key: u32,
        vv: &VersionVector,
        max_lamport: Lamport,
    ) -> Option<&MapHistoryCacheEntry> {
        // Shallow-root (`Either::Right`) entries are part of every version the doc can reach.
        latest_visible_entry(
            &self.map,
            (container, key),
            max_lamport,
            vv,
            || Either::Left(0),
            |v| match v {
                Either::Left(cnt) => Some(*cnt),
                Either::Right(_) => None,
            },
        )
    }

    fn entry_info(
        entry: &MapHistoryCacheEntry,
        read: &mut impl FnMut(ID) -> Option<crate::oplog::BlockChangeRef>,
    ) -> MapValue {
        let value = match &entry.value {
            Either::Left(cnt) => {
                let op = read(ID::new(entry.peer, *cnt))
                    .and_then(|c| c.get_op_with_counter(*cnt))
                    .unwrap();
                debug_assert_eq!(op.atom_len(), 1);
                match &op.content {
                    InnerContent::Map(map) => map.value.clone(),
                    _ => unreachable!(),
                }
            }
            Either::Right(v) => (**v).clone(),
        };
        MapValue {
            value,
            lamp: entry.lamport,
            peer: entry.peer,
        }
    }

    /// Keep only keys with different winning IDs. A different winner can carry
    /// an equal value. MapState needs its writer even when no event is emitted.
    /// A missing winner removes the key, distinct from a winning delete op.
    pub(crate) fn resolve_winners(
        &self,
        maps: &mut [(ContainerIdx, MapDelta)],
        from: VersionLamportBound<'_>,
        to: VersionLamportBound<'_>,
        oplog: &OpLog,
    ) {
        #[cfg(feature = "low-memory")]
        let mut pending = smallvec::SmallVec::<[(usize, &MapHistoryCacheEntry); 4]>::new();
        #[cfg(not(feature = "low-memory"))]
        let mut read = |id| oplog.get_change_at(id);
        #[cfg_attr(not(feature = "low-memory"), allow(clippy::unused_enumerate_index))]
        for (_slot, (container, map)) in maps.iter_mut().enumerate() {
            map.updated.retain(|key, value| {
                let Some(idx) = self.keys.get(key) else {
                    return false;
                };
                let idx = idx as u32;
                let old = self.latest_entry_at_vv(*container, idx, from.vv, from.max_lamport);
                let new = self.latest_entry_at_vv(*container, idx, to.vv, to.max_lamport);
                match (old, new) {
                    (None, None) => return false,
                    (Some(a), Some(b)) if a.lamport == b.lamport && a.peer == b.peer => {
                        return false
                    }
                    (Some(_), None) => *value = None,
                    (_, Some(entry)) => {
                        #[cfg(feature = "low-memory")]
                        {
                            *value = None;
                            pending.push((_slot, entry));
                        }
                        #[cfg(not(feature = "low-memory"))]
                        {
                            *value = Some(Self::entry_info(entry, &mut read));
                        }
                    }
                }
                true
            });
        }

        #[cfg(feature = "low-memory")]
        {
            // Within a peer Lamport order is counter order. Sort across maps:
            // interleaved writes to many small maps share the same blocks.
            // The original tables keep their iteration order for callbacks.
            loro_common::compact_sort::sort_unstable_by_key(&mut pending, |(_, e)| {
                (e.peer, e.lamport)
            });
            for group in pending.chunk_by(|a, b| a.1.peer == b.1.peer) {
                let mut read = oplog.change_store().replay_reader();
                for (slot, entry) in group {
                    // The immutable index owns the interned keys for this entire read.
                    let key = &self.keys.vec()[entry.key.1 as usize];
                    let value = maps[*slot].1.updated.get_mut(key).unwrap();
                    *value = Some(Self::entry_info(entry, &mut read));
                }
            }
        }
    }
}

/// A version vector paired with its upper-bound lamport timestamp for pruning
/// checkout-index scans.
#[derive(Clone, Copy)]
pub struct VersionLamportBound<'a> {
    pub vv: &'a VersionVector,
    pub max_lamport: Lamport,
}

#[derive(Debug, Clone)]
pub(crate) struct GroupedTreeOpInfo {
    pub(crate) counter: Counter,
    pub(crate) value: Arc<TreeOp>,
}

#[derive(Debug, Default)]
pub(crate) struct TreeOpGroup {
    ops: OrderedMap<IdLp, GroupedTreeOpInfo>,
    tree_for_diff: Mutex<TreeCacheForDiff>,
}

impl TreeOpGroup {
    fn insert(&mut self, op: &RichOp) {
        let tree_op = op.raw_op().content.as_tree().unwrap();
        self.ops.insert(
            op.idlp(),
            GroupedTreeOpInfo {
                value: tree_op.clone(),
                counter: op.raw_op().counter,
            },
        );
    }

    pub fn ops(&self) -> &OrderedMap<IdLp, GroupedTreeOpInfo> {
        &self.ops
    }

    pub fn tree(&self) -> &Mutex<TreeCacheForDiff> {
        &self.tree_for_diff
    }

    pub(crate) fn record_shallow_root_state(&mut self, nodes: Vec<MoveLamportAndID>) {
        let mut tree = self.tree_for_diff.lock();
        for node in nodes.iter() {
            self.ops.insert(
                node.id.idlp(),
                GroupedTreeOpInfo {
                    counter: node.id.counter,
                    value: node.op.clone(),
                },
            );
        }
        tree.init_tree_with_shallow_root_version(nodes);
    }
}

type MovableListDeltaEntry<V> = HistoryCacheEntry<(Lamport, PeerID), V>;

#[derive(Debug, Default)]
pub(crate) struct MovableListHistoryCache {
    move_set: OrderedSet<MovableListDeltaEntry<Counter>>,
    set_set: OrderedSet<MovableListDeltaEntry<Either<Counter, Box<LoroValue>>>>,
}

impl MovableListHistoryCache {
    fn insert(&mut self, op: &RichOp) {
        let cur_id = op.id_full();
        match &op.op().content {
            InnerContent::List(l) => match l {
                crate::container::list::list_op::InnerListOp::Move { elem_id, .. } => {
                    self.move_set.insert(HistoryCacheEntry {
                        key: (elem_id.lamport, elem_id.peer),
                        lamport: cur_id.lamport,
                        peer: cur_id.peer,
                        value: cur_id.counter,
                    });
                }
                crate::container::list::list_op::InnerListOp::Set(set) => {
                    let elem_id = &set.elem_id;
                    self.set_set.insert(HistoryCacheEntry {
                        key: (elem_id.lamport, elem_id.peer),
                        lamport: cur_id.lamport,
                        peer: cur_id.peer,
                        value: Either::Left(cur_id.counter),
                    });
                }
                _ => {}
            },
            _ => unreachable!(),
        }
    }

    /// `id` is the winning move of the element and `value_id` its winning
    /// set. They can come from different peers, so they are seeded apart.
    pub(crate) fn record_shallow_root_state(
        &mut self,
        id: IdFull,
        value_id: IdLp,
        elem_peer: PeerID,
        elem_lamport: Lamport,
        value: LoroValue,
    ) {
        let key = (elem_lamport, elem_peer);
        self.set_set.insert(HistoryCacheEntry {
            key,
            lamport: value_id.lamport,
            peer: value_id.peer,
            value: Either::Right(Box::new(value)),
        });
        self.move_set.insert(HistoryCacheEntry {
            key,
            lamport: id.lamport,
            peer: id.peer,
            value: id.counter,
        });
    }

    pub(crate) fn last_value(
        &self,
        key: IdLp,
        vv: &VersionVector,
        max_lamport: Lamport,
        oplog: &OpLog,
    ) -> Option<GroupedMapOpInfo<LoroValue>> {
        latest_visible_entry(
            &self.set_set,
            (key.lamport, key.peer),
            max_lamport,
            vv,
            || Either::Left(0),
            |v| match v {
                Either::Left(c) => Some(*c),
                Either::Right(_) => None,
            },
        )
        .map_or_else(
            || {
                let id = oplog.idlp_to_id(key).unwrap();
                if vv.get(&id.peer).copied().unwrap_or(0) <= id.counter {
                    return None;
                }
                let op = oplog.get_op_that_includes(id).unwrap();
                let offset = id.counter - op.counter;
                match &op.content {
                    InnerContent::List(InnerListOp::Insert { slice, .. }) => {
                        let value = slice.as_slice()[offset as usize].clone();
                        Some(GroupedMapOpInfo {
                            value,
                            lamport: key.lamport,
                            peer: id.peer,
                        })
                    }
                    _ => unreachable!(),
                }
            },
            |e| {
                let (lamport, value) = match &e.value {
                    Either::Left(c) => {
                        let id = ID::new(e.peer, *c);
                        let op = oplog.get_op_that_includes(id).unwrap();
                        debug_assert_eq!(op.atom_len(), 1);
                        let lamport = op.lamport();
                        match &op.content {
                            InnerContent::List(InnerListOp::Set(set)) => {
                                (lamport, set.value.clone())
                            }
                            _ => unreachable!(),
                        }
                    }
                    Either::Right(v) => (e.lamport, v.as_ref().clone()),
                };
                Some(GroupedMapOpInfo {
                    value,
                    lamport,
                    peer: e.peer,
                })
            },
        )
    }

    pub(crate) fn last_pos(
        &self,
        key: IdLp,
        vv: &VersionVector,
        max_lamport: Lamport,
        oplog: &OpLog,
    ) -> Option<IdFull> {
        latest_visible_entry(
            &self.move_set,
            (key.lamport, key.peer),
            max_lamport,
            vv,
            || 0,
            |c| Some(*c),
        )
        .map_or_else(
            || {
                let id = oplog.idlp_to_id(key).unwrap();
                if vv.get(&id.peer).copied().unwrap_or(0) > id.counter {
                    Some(IdFull::new(id.peer, id.counter, key.lamport))
                } else {
                    None
                }
            },
            |e| Some(IdFull::new(e.peer, e.value, e.lamport)),
        )
    }
}

#[cfg(test)]
mod reclamation_tests {
    #[test]
    fn freeing_checkout_cache_keeps_tree_import_index() {
        let doc = crate::LoroDoc::new_auto_commit();
        let oplog = doc.oplog().lock();
        oplog.with_history_cache(|cache| {
            cache.ensure_all_caches_exist();
            assert!(cache.for_checkout.is_some());
            assert!(cache.for_importing.is_some());
        });
        oplog.free_history_cache();
        oplog.with_history_cache(|cache| {
            assert!(cache.for_checkout.is_none());
            assert!(cache.for_importing.is_some());
            cache.free_all();
            assert!(cache.for_importing.is_none());
        });
    }
}
