use super::{ContainerCreationContext, State};
use crate::arena::LoadAllFlag;
#[cfg(not(target_arch = "wasm32"))]
use crate::kv_store::KvStore;
use crate::kv_store::SharedBlockCache;
use crate::sync::{AtomicU64, Mutex};
use crate::{
    arena::SharedArena, configure::Configure, container::idx::ContainerIdx,
    utils::kv_wrapper::KvWrapper, version::Frontiers,
};
use bytes::Bytes;
use inner_store::InnerStore;
use loro_common::{ContainerID, InternalString, LoroResult, LoroValue};
use once_cell::sync::OnceCell;
use rustc_hash::FxHashSet;
use std::sync::Arc;

pub(crate) use container_wrapper::ContainerWrapper;
pub(crate) use inner_store::DemoteResult;
#[cfg(test)]
pub(crate) use inner_store::{cold_state_demotions_for_test, reset_cold_state_demotions_for_test};

mod container_wrapper;
mod inner_store;

/// Encoding Schema for Container Store
///
/// KV-Store:
/// - Key: Encoded Container ID
/// - Value: Encoded Container State
///
/// ─ ─ ─ ─ ─ ─ ─ For Each Container Type ─ ─ ─ ─ ─ ─ ─ ─
///
/// ┌────────────────┬──────────────────────────────────┐
/// │   u16 Depth    │             ParentID             │
/// └────────────────┴──────────────────────────────────┘
/// ┌───────────────────────────────────────────────────┐
/// │ ┌───────────────────────────────────────────────┐ │
/// │ │                Into<LoroValue>                │ │
/// │ └───────────────────────────────────────────────┘ │
/// │                                                   │
/// │             Container Specific Encode             │
/// │                                                   │
/// │                                                   │
/// │                                                   │
/// │                                                   │
/// └───────────────────────────────────────────────────┘
/// Backends filled by [`ContainerStore::prepare_kv_backend`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct PreparedKvBackend {
    main: Arc<Mutex<dyn KvStore>>,
    root: Option<Arc<Mutex<dyn KvStore>>>,
}

pub(crate) struct ContainerStore {
    arena: SharedArena,
    store: InnerStore,
    shallow_root_store: Option<Arc<GcStore>>,
    conf: Configure,
    peer: Arc<AtomicU64>,
}

pub(crate) const FRONTIERS_KEY: &[u8] = b"fr";
impl std::fmt::Debug for ContainerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerStore")
            .field("store", &self.store)
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct GcStore {
    pub shallow_root_frontiers: Frontiers,
    pub encoded_state_bytes: Bytes,
    pub store: Mutex<InnerStore>,
    /// This root with the containers the retention walk does not reach removed,
    /// computed on the first export that reuses the root (see
    /// `shallow_snapshot::prune_cached_root`). `None` means nothing is removed,
    /// which holds unless the root came from an exporter that kept containers
    /// deleted before the root. The root never changes, so neither does this.
    pub pruned_root: OnceCell<Option<PrunedRootState>>,
}

/// A cached shallow root state with unretained containers removed.
#[derive(Debug)]
pub(crate) struct PrunedRootState {
    /// Encoded pruned root state, including the frontiers key.
    pub state_bytes: Bytes,
    /// Keys removed from the cached root.
    pub removed: Vec<Bytes>,
}

macro_rules! ctx {
    ($self:expr) => {
        ContainerCreationContext {
            configure: &$self.conf,
            peer: $self.peer.load(std::sync::atomic::Ordering::Relaxed),
        }
    };
}

impl ContainerStore {
    #[allow(dead_code)]
    pub fn new(arena: SharedArena, conf: Configure, peer: Arc<AtomicU64>) -> Self {
        Self::new_with_cache(arena, conf, peer, SharedBlockCache::default_per_doc())
    }

    pub(crate) fn new_with_cache(
        arena: SharedArena,
        conf: Configure,
        peer: Arc<AtomicU64>,
        block_cache: SharedBlockCache,
    ) -> Self {
        ContainerStore {
            store: InnerStore::new_with_cache(arena.clone(), conf.clone(), block_cache),
            arena,
            conf,
            shallow_root_store: None,
            peer,
        }
    }

    pub fn can_import_snapshot(&self) -> bool {
        if self.shallow_root_store.is_some() {
            return false;
        }

        self.store.can_import_snapshot()
    }

    pub(crate) fn set_decoded_value_cache_limit(&mut self, limit: usize) {
        self.conf.set_decoded_value_cache_limit(limit);
        self.store.trim_value_cache();
        if let Some(root) = &self.shallow_root_store {
            root.store.lock().trim_value_cache();
        }
    }

    pub fn get_container_mut(&mut self, idx: ContainerIdx) -> Option<&mut State> {
        self.store
            .get_mut(idx)
            .map(|x| x.get_state_mut(idx, ctx!(self)))
    }

    #[allow(unused)]
    pub fn get_container(&mut self, idx: ContainerIdx) -> Option<&State> {
        self.store
            .get_mut(idx)
            .map(|x| x.get_state(idx, ctx!(self)))
    }

    pub fn shallow_root_store(&self) -> Option<&Arc<GcStore>> {
        self.shallow_root_store.as_ref()
    }

    pub fn get_value(&mut self, idx: ContainerIdx) -> Option<LoroValue> {
        self.store
            .with_container_for_read(idx, |c| c.get_value(idx, ctx!(self)))
    }

    /// Query only already resident map metadata, without decoding or retaining a value.
    pub(crate) fn resident_map_is_empty(&self, idx: ContainerIdx) -> Option<bool> {
        self.store.resident_map_is_empty(idx)
    }

    pub(crate) fn get_value_ephemeral(&mut self, idx: ContainerIdx) -> Option<LoroValue> {
        self.try_get_value_ephemeral(idx)
            .expect("snapshot-backed container should decode")
    }

    pub(crate) fn try_get_value_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<LoroValue>> {
        self.store.try_get_value_ephemeral(idx, ctx!(self))
    }

    pub(crate) fn try_get_shallow_value_shared_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<super::ContainerShallowValue>> {
        self.store
            .try_get_shallow_value_shared_ephemeral(idx, ctx!(self))
    }

    pub(crate) fn try_get_parent_and_value_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<(Option<ContainerID>, LoroValue)>> {
        self.store
            .try_get_parent_and_value_ephemeral(idx, ctx!(self))
    }

    pub(crate) fn try_get_parent_and_tree_meta_ids_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<(Option<ContainerID>, Vec<ContainerID>)>> {
        self.store
            .try_get_parent_and_tree_meta_ids_ephemeral(idx, ctx!(self))
    }

    pub(crate) fn get_parent_ephemeral(
        &mut self,
        idx: ContainerIdx,
    ) -> LoroResult<Option<Option<ContainerID>>> {
        self.store.get_parent_ephemeral(idx)
    }

    pub fn map_get(&mut self, idx: ContainerIdx, key: &str) -> Option<LoroValue> {
        self.store
            .with_container_for_read(idx, |c| c.map_get(idx, ctx!(self), key))?
    }

    #[cfg(feature = "jsonpath")]
    pub fn map_with_value<R>(
        &mut self,
        idx: ContainerIdx,
        key: &str,
        f: impl FnOnce(&LoroValue) -> R,
    ) -> Option<R> {
        self.store
            .with_container_for_read(idx, |c| c.map_with_value(idx, ctx!(self), key, f))?
    }

    pub fn for_each_map_entry(&mut self, idx: ContainerIdx, f: impl FnMut(&str, &LoroValue)) {
        let _ = self
            .store
            .with_container_for_read(idx, |c| c.for_each_map_entry(idx, ctx!(self), f));
    }

    pub fn for_each_list_value(&mut self, idx: ContainerIdx, f: impl FnMut(&LoroValue)) {
        let _ = self
            .store
            .with_container_for_read(idx, |c| c.for_each_list_value(idx, ctx!(self), f));
    }

    pub fn map_len(&mut self, idx: ContainerIdx) -> usize {
        self.store
            .with_container_for_read(idx, |c| c.map_len(idx, ctx!(self)))
            .unwrap_or(0)
    }

    pub fn map_keys(&mut self, idx: ContainerIdx) -> Vec<InternalString> {
        self.store
            .with_container_for_read(idx, |c| c.map_keys(idx, ctx!(self)))
            .unwrap_or_default()
    }

    pub fn map_entries(&mut self, idx: ContainerIdx) -> Vec<(InternalString, LoroValue)> {
        self.store
            .with_container_for_read(idx, |c| c.map_entries(idx, ctx!(self)))
            .unwrap_or_default()
    }

    pub fn list_get(&mut self, idx: ContainerIdx, index: usize) -> Option<LoroValue> {
        self.store
            .with_container_for_read(idx, |c| c.list_get(idx, ctx!(self), index))?
    }

    pub fn list_len(&mut self, idx: ContainerIdx) -> usize {
        self.store
            .with_container_for_read(idx, |c| c.list_len(idx, ctx!(self)))
            .unwrap_or(0)
    }

    pub fn text_unicode_len(&mut self, idx: ContainerIdx) -> Option<usize> {
        self.store
            .with_container_for_read(idx, |c| c.text_unicode_len(idx, ctx!(self)))?
    }

    pub fn text_utf16_len(&mut self, idx: ContainerIdx) -> Option<usize> {
        self.store
            .with_container_for_read(idx, |c| c.text_utf16_len(idx, ctx!(self)))?
    }

    pub fn text_utf8_len(&mut self, idx: ContainerIdx) -> Option<usize> {
        self.store
            .with_container_for_read(idx, |c| c.text_utf8_len(idx, ctx!(self)))?
    }

    pub fn has_decoded_state(&mut self, idx: ContainerIdx) -> bool {
        self.store.has_decoded_state(idx)
    }

    pub fn encode(&mut self) -> Bytes {
        self.store.encode()
    }

    pub(crate) fn flush(&mut self) {
        self.store.flush()
    }

    pub fn shallow_root_frontiers(&self) -> Option<&Frontiers> {
        self.shallow_root_store
            .as_ref()
            .map(|x| &x.shallow_root_frontiers)
    }

    pub(crate) fn shallow_root_state_for_export(&self) -> Option<(Bytes, KvWrapper)> {
        let shallow_root = self.shallow_root_store.as_ref()?;
        let shallow_root_kv = shallow_root.store.lock().get_kv_clone();
        Some((shallow_root.encoded_state_bytes.clone(), shallow_root_kv))
    }

    pub(crate) fn decode(&mut self, bytes: Bytes) -> LoroResult<Option<Frontiers>> {
        self.store.decode(bytes)
    }

    pub(crate) fn decode_gc(
        &mut self,
        shallow_bytes: Bytes,
        start_frontiers: Frontiers,
        config: Configure,
    ) -> LoroResult<Option<Frontiers>> {
        assert!(self.shallow_root_store.is_none());
        let mut inner = self
            .store
            .new_empty_same_backend(self.arena.clone(), config);
        let encoded_state_bytes = shallow_bytes.clone();
        let f = inner.decode(shallow_bytes)?;
        let encoded_state_bytes = if f.as_ref() == Some(&start_frontiers) {
            encoded_state_bytes
        } else {
            let kv = inner.get_kv_clone();
            kv.insert(FRONTIERS_KEY, start_frontiers.encode().into());
            kv.export()
        };
        self.shallow_root_store = Some(Arc::new(GcStore {
            shallow_root_frontiers: start_frontiers,
            encoded_state_bytes,
            store: Mutex::new(inner),
            pruned_root: OnceCell::new(),
        }));
        Ok(f)
    }

    pub(crate) fn decode_state_by_two_bytes(
        &mut self,
        shallow_bytes: Bytes,
        state_bytes: Bytes,
    ) -> LoroResult<()> {
        self.store
            .decode_twice(shallow_bytes.clone(), state_bytes)?;
        Ok(())
    }

    pub(crate) fn tree_fractional_index_settings(
        &self,
    ) -> Vec<(ContainerIdx, super::FractionalIndexSetting)> {
        self.store.tree_fractional_index_settings()
    }

    pub fn iter_and_decode_all(&mut self) -> impl Iterator<Item = &mut State> {
        self.store.iter_all_containers_mut().map(|(idx, v)| {
            v.get_state_mut(
                idx,
                ContainerCreationContext {
                    configure: &self.conf,
                    peer: self.peer.load(std::sync::atomic::Ordering::Relaxed),
                },
            )
        })
    }

    pub fn get_kv_clone(&self) -> KvWrapper {
        self.store.get_kv_clone()
    }

    pub(crate) fn kv(&self) -> &KvWrapper {
        self.store.kv()
    }

    pub fn contains_id(&mut self, id: &ContainerID) -> bool {
        self.store.contains_id(id)
    }

    pub fn iter_all_containers(
        &mut self,
    ) -> impl Iterator<Item = (ContainerIdx, &mut ContainerWrapper)> {
        self.store.iter_all_containers_mut()
    }

    pub fn iter_all_container_ids(&mut self) -> impl Iterator<Item = ContainerID> + '_ {
        self.store.iter_all_container_ids()
    }

    pub fn load_root_containers(&mut self) -> LoadAllFlag {
        self.store.load_roots();
        LoadAllFlag
    }

    pub(crate) fn begin_created_journal(&mut self) {
        self.store.begin_created_journal();
    }

    pub(crate) fn take_created_journal(&mut self) -> Vec<ContainerIdx> {
        self.store.take_created_journal()
    }

    pub(crate) fn commit_top_created_journal(&mut self) {
        self.store.commit_top_created_journal();
    }

    pub(crate) fn clear_created_journals(&mut self) {
        self.store.clear_created_journals();
    }

    pub(crate) fn remove_created(&mut self, created: &[ContainerIdx]) {
        self.store.remove_created(created);
    }

    pub(crate) fn evict_value_cache_to_bytes(&mut self, max_bytes: usize) -> usize {
        let mut evicted = self.store.evict_value_cache_to_bytes(max_bytes);
        if let Some(root) = &self.shallow_root_store {
            evicted += root.store.lock().evict_value_cache_to_bytes(0);
        }
        evicted
    }

    pub(crate) fn value_cache_bytes(&self) -> usize {
        self.store.value_cache_bytes()
            + self
                .shallow_root_store
                .as_ref()
                .map_or(0, |root| root.store.lock().value_cache_bytes())
    }

    pub(crate) fn estimated_state_bytes(&self) -> usize {
        self.store.estimated_state_bytes()
    }

    pub(crate) fn kv_estimated_bytes(&self) -> usize {
        self.store.kv_estimated_bytes()
            + self.shallow_root_store.as_ref().map_or(0, |root| {
                let s = root.store.lock();
                s.kv_estimated_bytes() + s.estimated_state_bytes() + root.encoded_state_bytes.len()
            })
    }

    pub(crate) fn take_spill_error(&self) -> Option<String> {
        let root = self
            .shallow_root_store
            .as_ref()
            .and_then(|root| root.store.lock().take_spill_error());
        join_spill_errors(self.store.take_spill_error(), root)
    }

    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.store.spilled_disk_bytes()
            + self
                .shallow_root_store
                .as_ref()
                .map_or(0, |root| root.store.lock().spilled_disk_bytes())
    }

    pub(crate) fn set_block_cache(&mut self, cache: SharedBlockCache) {
        self.store.set_block_cache(cache.clone());
        if let Some(root) = &self.shallow_root_store {
            root.store.lock().set_block_cache(cache);
        }
    }

    pub(crate) fn flush_kv(&mut self) {
        self.store.flush_kv();
    }

    pub(crate) fn new_empty_same_backend(
        &self,
        arena: SharedArena,
        conf: Configure,
        peer: Arc<AtomicU64>,
    ) -> Self {
        ContainerStore {
            store: self
                .store
                .new_empty_same_backend(arena.clone(), conf.clone()),
            arena,
            conf,
            shallow_root_store: None,
            peer,
        }
    }

    /// Fill `kv` (and a backend of the same kind for the shallow root) with this
    /// store's entries without installing them. See [`Self::install_kv_backend`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn prepare_kv_backend(
        &self,
        kv: Arc<Mutex<dyn KvStore>>,
    ) -> Result<PreparedKvBackend, String> {
        self.store.fill_kv_backend(&kv)?;
        let root = match &self.shallow_root_store {
            Some(root) => {
                let empty_gc = kv.lock().new_empty_same_backend();
                root.store.lock().fill_kv_backend(&empty_gc)?;
                Some(empty_gc)
            }
            None => None,
        };
        Ok(PreparedKvBackend { main: kv, root })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_kv_backend(&mut self, prepared: PreparedKvBackend) {
        if let (Some(root), Some(root_kv)) = (&self.shallow_root_store, prepared.root) {
            root.store.lock().install_kv_backend(root_kv);
        }
        self.store.install_kv_backend(prepared.main);
    }

    pub(crate) fn advance_access_epoch(&mut self) {
        self.store.advance_access_epoch();
    }

    pub(crate) fn take_had_refaults(&mut self) -> bool {
        self.store.take_had_refaults()
    }

    pub(crate) fn demote_cold_states(
        &mut self,
        target_state_bytes: usize,
        pinned: &FxHashSet<ContainerIdx>,
        hard_or_force: bool,
    ) -> DemoteResult {
        self.store
            .demote_cold_states(target_state_bytes, pinned, hard_or_force)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) -> usize {
        let mut freed = self.store.reclaim_auxiliary_caches();
        if let Some(root) = &self.shallow_root_store {
            freed = freed.saturating_add(root.store.lock().reclaim_auxiliary_caches());
        }
        freed
    }

    pub(super) fn get_or_create_mut(&mut self, idx: ContainerIdx) -> &mut State {
        self.store
            .get_or_insert_with(idx, || {
                let state = super::create_state_(
                    idx,
                    &self.conf,
                    self.peer.load(std::sync::atomic::Ordering::Relaxed),
                );
                ContainerWrapper::new(state, &self.arena)
            })
            .get_state_mut(idx, ctx!(self))
    }

    pub(crate) fn ensure_container(&mut self, id: &loro_common::ContainerID) -> ContainerIdx {
        let idx = self.arena.register_container(id);
        self.store.ensure_container(idx, || {
            let state = super::create_state_(
                idx,
                &self.conf,
                self.peer.load(std::sync::atomic::Ordering::Relaxed),
            );
            ContainerWrapper::new(state, &self.arena)
        });
        idx
    }

    pub(super) fn get_or_create_imm(&mut self, idx: ContainerIdx) -> &State {
        self.store
            .get_or_insert_with(idx, || {
                let state = super::create_state_(
                    idx,
                    &self.conf,
                    self.peer.load(std::sync::atomic::Ordering::Relaxed),
                );
                ContainerWrapper::new(state, &self.arena)
            })
            .get_state(idx, ctx!(self))
    }

    pub(crate) fn fork(
        &mut self,
        arena: SharedArena,
        peer: Arc<AtomicU64>,
        config: Configure,
    ) -> ContainerStore {
        ContainerStore {
            store: self.store.fork(arena.clone(), &config),
            arena,
            conf: config,
            peer,
            shallow_root_store: None,
        }
    }

    #[allow(unused)]
    fn check_eq_after_parsing(&mut self, other: &mut ContainerStore) {
        for (idx, container) in self.store.iter_all_containers_mut() {
            let id = self.arena.get_container_id(idx).unwrap();
            let other_idx = other.arena.register_container(&id);
            let other_container = other
                .store
                .get_mut(other_idx)
                .expect("container not found on other store");
            let other_id = other.arena.get_container_id(other_idx).unwrap();
            assert_eq!(
                id, other_id,
                "container id mismatch {:?} {:?}",
                id, other_id
            );
            assert_eq!(
                container.get_value(idx, ctx!(self)),
                other_container.get_value(other_idx, ctx!(other)),
                "value mismatch"
            );

            if container.encode() != other_container.encode() {
                panic!(
                    "container mismatch Origin: {:#?}, New: {:#?}",
                    &container, &other_container
                );
            }

            other_container
                .decode_state(other_idx, ctx!(other))
                .unwrap();
            other_container.clear_bytes();
            if container.encode() != other_container.encode() {
                panic!(
                    "container mismatch Origin: {:#?}, New: {:#?}",
                    &container, &other_container
                );
            }
        }
    }
}

/// Both errors, when both stores failed to spill.
pub(crate) fn join_spill_errors(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        configure::DEFAULT_DECODED_VALUE_CACHE_LIMIT, cursor::PosType, handler::HandlerTrait,
        state::TreeParentId, ContainerType, ListHandler, LoroDoc, MapHandler, MovableListHandler,
    };

    fn decode_container_store(bytes: Bytes) -> ContainerStore {
        let mut new_store = ContainerStore::new(
            SharedArena::new(),
            Configure::default(),
            Arc::new(AtomicU64::new(233)),
        );

        new_store.decode(bytes).unwrap();
        new_store
    }

    fn init_doc() -> LoroDoc {
        let doc = LoroDoc::new();
        doc.start_auto_commit();
        let text = doc.get_text("text");
        text.insert(0, "hello", PosType::Unicode).unwrap();
        let map = doc.get_map("map");
        map.insert("key", "value").unwrap();

        let list = doc.get_list("list");
        list.push("item1").unwrap();

        let tree = doc.get_tree("tree");
        let root = tree.create(TreeParentId::Root).unwrap();
        tree.create_at(TreeParentId::Node(root), 0).unwrap();

        let movable_list = doc.get_movable_list("movable_list");
        movable_list.insert(0, "movable_item").unwrap();

        // Create child containers
        let child_map = map
            .insert_container("child_map", MapHandler::new_detached())
            .unwrap();
        child_map.insert("child_key", "child_value").unwrap();

        let child_list = list
            .insert_container(0, ListHandler::new_detached())
            .unwrap();
        child_list.push("child_item").unwrap();
        let child_movable_list = movable_list
            .insert_container(0, MovableListHandler::new_detached())
            .unwrap();
        child_movable_list.insert(0, "child_movable_item").unwrap();
        doc
    }

    fn export_container_store(doc: &LoroDoc) -> Bytes {
        let mut state = doc.app_state().lock();
        state.ensure_all_alive_containers().unwrap();
        state.store.encode()
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shallow_root_import_uses_the_preconfigured_spill_backend() {
        struct TempDir(std::path::PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(std::env::temp_dir().join(format!(
                "loro-shallow-backend-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        let source = crate::LoroDoc::new_auto_commit();
        for i in 0..32 {
            source
                .get_map("map")
                .insert(&format!("k{i}"), format!("value-{i}"))
                .unwrap();
        }
        source.commit_then_renew();
        let shallow = source.oplog_frontiers();
        source.get_map("map").insert("tail", true).unwrap();
        source.commit_then_renew();
        let snapshot = source
            .export(crate::loro::ExportMode::shallow_snapshot(&shallow))
            .unwrap();
        let doc = crate::LoroDoc::new_auto_commit();
        doc.set_memory_budget(crate::memory::MemoryBudget::new().with_spill_dir(&dir.0));
        doc.import(&snapshot).unwrap();
        let state = doc.app_state().lock();
        let root = state.store.shallow_root_store.as_ref().unwrap();
        assert!(root.store.lock().spilled_disk_bytes() > 0);
        drop(state);
        assert_eq!(doc.get_deep_value(), source.get_deep_value());
        let fork = doc.fork();
        let fork_state = fork.app_state().lock();
        assert!(
            fork_state
                .store
                .shallow_root_store
                .as_ref()
                .unwrap()
                .store
                .lock()
                .spilled_disk_bytes()
                > 0
        );
        drop(fork_state);
        assert_eq!(fork.get_deep_value(), source.get_deep_value());
    }

    #[test]
    fn test_container_store_exports_imports() {
        let doc = init_doc();
        let bytes = export_container_store(&doc);
        let mut new_store = decode_container_store(bytes);
        let mut s = doc.app_state().lock();
        s.store.check_eq_after_parsing(&mut new_store);
    }

    #[test]
    fn first_lazy_read_caches_value() {
        let doc = init_doc();
        let bytes = export_container_store(&doc);
        let mut store = decode_container_store(bytes);
        let map_id = ContainerID::new_root("map", ContainerType::Map);
        let map_idx = store.arena.register_container(&map_id);

        assert!(!store.store.has_cached_value_for_test(map_idx));
        assert_eq!(store.map_len(map_idx), 2);
        assert!(store.store.has_cached_value_for_test(map_idx));

        // The cache is bounded (loro-dev/loro#1092): reading more containers
        // than the bound evicts older cached values, and re-reading an evicted
        // container transparently re-decodes it from the KV store.
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 2;
        let source = doc_with_many_child_maps(n);
        let bytes = export_container_store(&source);
        let mut store = decode_container_store(bytes);
        let list_idx = store
            .arena
            .register_container(&ContainerID::new_root("list", ContainerType::List));
        let mut child_ids = Vec::new();
        for i in 0..n {
            let value = store.list_get(list_idx, i).unwrap();
            child_ids.push(value.as_container().unwrap().clone());
            let child_idx = store.arena.register_container(child_ids.last().unwrap());
            assert_eq!(store.map_get(child_idx, "key"), Some((i as i64).into()));
        }

        assert!(
            store.store.cached_value_count_for_test() <= DEFAULT_DECODED_VALUE_CACHE_LIMIT,
            "cached decoded values must stay bounded, got {}",
            store.store.cached_value_count_for_test()
        );
        // The first children were evicted; re-reading must fall back to KV.
        let first_idx = store.arena.register_container(&child_ids[0]);
        assert_eq!(store.map_get(first_idx, "key"), Some(0i64.into()));
    }

    #[test]
    fn ephemeral_lazy_read_does_not_cache_value() {
        let doc = init_doc();
        let bytes = export_container_store(&doc);
        let mut store = decode_container_store(bytes);
        let map_id = ContainerID::new_root("map", ContainerType::Map);
        let map_idx = store.arena.register_container(&map_id);

        assert!(!store.store.has_cached_value_for_test(map_idx));
        assert_eq!(
            store
                .get_value_ephemeral(map_idx)
                .and_then(|value| value.as_map().map(|map| map.len())),
            Some(2)
        );
        assert!(!store.store.has_cached_value_for_test(map_idx));
    }

    #[test]
    fn combined_ephemeral_parent_and_value_read_does_not_cache_value() {
        let doc = init_doc();
        let bytes = export_container_store(&doc);
        let mut store = decode_container_store(bytes);
        let map_id = ContainerID::new_root("map", ContainerType::Map);
        let map_idx = store.arena.register_container(&map_id);

        assert!(!store.store.has_cached_value_for_test(map_idx));
        let (parent, value) = store
            .try_get_parent_and_value_ephemeral(map_idx)
            .unwrap()
            .unwrap();
        assert_eq!(parent, None);
        assert_eq!(value.as_map().map(|map| map.len()), Some(2));
        assert!(!store.store.has_cached_value_for_test(map_idx));
    }

    #[test]
    fn root_map_emptiness_tracks_live_entries_not_retained_tombstones() {
        let doc = LoroDoc::new_auto_commit();
        let map = doc.get_map("map");
        let map_id = ContainerID::new_root("map", ContainerType::Map);
        let check = |expected| {
            let mut state = doc.app_state().lock();
            let idx = state.store.arena.register_container(&map_id);
            assert_eq!(state.root_container_is_empty(idx), expected);
        };

        map.insert("first", 1).unwrap();
        map.insert("second", 2).unwrap();
        check(false);
        map.delete("first").unwrap();
        check(false);
        map.delete("second").unwrap();
        check(true);
        map.insert("first", 3).unwrap();
        check(false);
    }

    #[test]
    fn root_map_emptiness_preserves_cold_and_cached_lazy_ownership() {
        let source = init_doc();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new();
        imported.import(&snapshot).unwrap();
        let map_id = ContainerID::new_root("map", ContainerType::Map);
        {
            let mut state = imported.app_state().lock();
            let idx = state.store.arena.register_container(&map_id);
            assert!(!state.store.store.has_cached_value_for_test(idx));
            assert!(!state.root_container_is_empty(idx));
            assert!(!state.store.store.has_cached_value_for_test(idx));
        }

        // A real key read establishes the ordinary bounded lazy cache, without
        // constructing the full map value. Root selection must keep that state.
        assert_eq!(imported.get_map("map").get("key"), Some("value".into()));
        {
            let mut state = imported.app_state().lock();
            let idx = state.store.arena.register_container(&map_id);
            let count = state.store.store.cached_value_count_for_test();
            assert!(state.store.store.has_cached_value_for_test(idx));
            assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            for _ in 0..32 {
                assert!(!state.root_container_is_empty(idx));
            }
            assert_eq!(state.store.store.cached_value_count_for_test(), count);
            assert!(!state.store.store.has_materialized_map_value_for_test(idx));

            // If an ordinary value read already materialized it, keep it so.
            assert_eq!(
                state.store.get_value(idx).unwrap().as_map().unwrap().len(),
                2
            );
            assert!(state.store.store.has_materialized_map_value_for_test(idx));
            assert!(!state.root_container_is_empty(idx));
            assert!(state.store.store.has_materialized_map_value_for_test(idx));

            let text_idx = state
                .store
                .arena
                .register_container(&ContainerID::new_root("text", ContainerType::Text));
            assert!(!state.root_container_is_empty(text_idx));
        }
    }

    #[test]
    fn cached_empty_root_map_keeps_same_name_nonempty_text_preferred() {
        let source = LoroDoc::new_auto_commit();
        let map = source.get_map("shared");
        map.insert("gone", 1).unwrap();
        map.delete("gone").unwrap();
        source
            .get_text("shared")
            .insert(0, "live", PosType::Unicode)
            .unwrap();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new();
        imported.import(&snapshot).unwrap();

        // Decode the empty/tombstone-only map through its ordinary key API.
        assert_eq!(imported.get_map("shared").get("gone"), None);
        let map_id = ContainerID::new_root("shared", ContainerType::Map);
        let text_id = ContainerID::new_root("shared", ContainerType::Text);
        let mut state = imported.app_state().lock();
        let map_idx = state.store.arena.register_container(&map_id);
        let text_idx = state.store.arena.register_container(&text_id);
        let count = state.store.store.cached_value_count_for_test();
        assert!(state.store.store.has_cached_value_for_test(map_idx));
        assert!(!state
            .store
            .store
            .has_materialized_map_value_for_test(map_idx));
        for _ in 0..32 {
            assert!(state.root_container_is_empty(map_idx));
            assert!(!state.root_container_is_empty(text_idx));
            assert_eq!(
                state.preferred_root_container_idx_by_key(&"shared".into()),
                Some(text_idx)
            );
            assert_eq!(
                state.get_value_by_path(&[crate::event::Index::Key("shared".into())]),
                Some(LoroValue::Container(text_id.clone()))
            );
            let roots = state.preferred_root_containers();
            assert!(roots.contains(&text_idx));
            assert!(!roots.contains(&map_idx));
        }
        assert_eq!(state.store.store.cached_value_count_for_test(), count);
        assert!(!state
            .store
            .store
            .has_materialized_map_value_for_test(map_idx));
    }

    #[test]
    fn root_map_emptiness_survives_zero_cache_and_limit_transitions() {
        let source = LoroDoc::new_auto_commit();
        source.get_map("live").insert("keep", 17).unwrap();
        let empty = source.get_map("shared");
        empty.insert("gone", 1).unwrap();
        empty.delete("gone").unwrap();
        source
            .get_text("shared")
            .insert(0, "present", PosType::Unicode)
            .unwrap();
        source.get_map("edited").insert("seed", 9).unwrap();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new_auto_commit();
        imported.set_decoded_value_cache_limit(8);
        imported.import(&snapshot).unwrap();

        let live_id = ContainerID::new_root("live", ContainerType::Map);
        let empty_id = ContainerID::new_root("shared", ContainerType::Map);
        let text_id = ContainerID::new_root("shared", ContainerType::Text);
        let edited_id = ContainerID::new_root("edited", ContainerType::Map);
        let (live_idx, empty_idx, text_idx, edited_idx) = {
            let state = imported.app_state().lock();
            (
                state.store.arena.register_container(&live_id),
                state.store.arena.register_container(&empty_id),
                state.store.arena.register_container(&text_id),
                state.store.arena.register_container(&edited_id),
            )
        };
        let check_roots = |state: &mut crate::state::DocState| {
            for _ in 0..8 {
                assert!(!state.root_container_is_empty(live_idx));
                assert!(state.root_container_is_empty(empty_idx));
                assert!(!state.root_container_is_empty(text_idx));
                assert!(!state.root_container_is_empty(edited_idx));
                assert_eq!(
                    state.preferred_root_container_idx_by_key(&"shared".into()),
                    Some(text_idx)
                );
                assert_eq!(
                    state.get_value_by_path(&[crate::event::Index::Key("shared".into())]),
                    Some(LoroValue::Container(text_id.clone()))
                );
                let roots = state.preferred_root_containers();
                assert!(roots.contains(&live_idx));
                assert!(roots.contains(&edited_idx));
                assert!(roots.contains(&text_idx));
                assert!(!roots.contains(&empty_idx));
            }
        };

        // Establish ordinary decoded lazy values before lowering the limit.
        assert_eq!(imported.get_map("live").get("keep"), Some(17.into()));
        assert_eq!(imported.get_map("shared").get("gone"), None);
        assert_eq!(imported.get_map("edited").get("seed"), Some(9.into()));
        {
            let mut state = imported.app_state().lock();
            assert_eq!(state.store.store.cached_value_count_for_test(), 3);
            for idx in [live_idx, empty_idx, edited_idx] {
                assert!(state.store.store.has_cached_value_for_test(idx));
                assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            }
            check_roots(&mut state);
            assert_eq!(state.store.store.cached_value_count_for_test(), 3);
            for idx in [live_idx, empty_idx, edited_idx] {
                assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            }
        }

        // Use the real setter: zero immediately trims flushed lazy wrappers.
        // Root probes must use their cold path without recreating a cache entry.
        imported.set_decoded_value_cache_limit(0);
        {
            let mut state = imported.app_state().lock();
            assert_eq!(state.store.store.cached_value_count_for_test(), 0);
            for idx in [live_idx, empty_idx, edited_idx] {
                assert!(!state.store.store.has_cached_value_for_test(idx));
            }
            check_roots(&mut state);
            assert_eq!(state.store.store.cached_value_count_for_test(), 0);
            for idx in [live_idx, empty_idx, edited_idx] {
                assert!(!state.store.store.has_cached_value_for_test(idx));
                assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            }
        }

        // A successful ordinary key read at zero may be immediately evicted.
        assert_eq!(imported.get_map("live").get("keep"), Some(17.into()));
        assert_eq!(imported.get_map("shared").get("gone"), None);
        assert_eq!(imported.get_map("edited").get("seed"), Some(9.into()));
        {
            let mut state = imported.app_state().lock();
            check_roots(&mut state);
            assert_eq!(state.store.store.cached_value_count_for_test(), 0);
            for idx in [live_idx, empty_idx, edited_idx] {
                assert!(!state.store.store.has_cached_value_for_test(idx));
            }
        }

        // Dirty full state is outside the evictable-value budget. It must stay
        // visible at zero, including deletion of the original snapshot value.
        let edited = imported.get_map("edited");
        edited.insert("local", 23).unwrap();
        edited.delete("seed").unwrap();
        assert_eq!(edited.get("local"), Some(23.into()));
        assert_eq!(edited.get("seed"), None);
        {
            let mut state = imported.app_state().lock();
            assert!(state.store.store.has_cached_value_for_test(edited_idx));
            assert_eq!(state.store.store.cached_value_count_for_test(), 0);
            check_roots(&mut state);
            assert!(state.store.store.has_cached_value_for_test(edited_idx));
            assert!(!state.store.store.has_cached_value_for_test(live_idx));
            assert!(!state.store.store.has_cached_value_for_test(empty_idx));
            assert_eq!(state.store.store.cached_value_count_for_test(), 0);
        }

        // Re-enable caching and repeat normal key reads and root selection.
        imported.set_decoded_value_cache_limit(8);
        assert_eq!(imported.get_map("live").get("keep"), Some(17.into()));
        assert_eq!(imported.get_map("shared").get("gone"), None);
        assert_eq!(edited.get("local"), Some(23.into()));
        {
            let mut state = imported.app_state().lock();
            assert_eq!(state.store.store.cached_value_count_for_test(), 2);
            for idx in [live_idx, empty_idx] {
                assert!(state.store.store.has_cached_value_for_test(idx));
                assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            }
            check_roots(&mut state);
            assert_eq!(state.store.store.cached_value_count_for_test(), 2);
            for idx in [live_idx, empty_idx] {
                assert!(!state.store.store.has_materialized_map_value_for_test(idx));
            }
        }

        // Full usable snapshot restoration is an output check after the cache
        // assertions, because export/deep reads can change state residency.
        let restored = LoroDoc::new();
        restored
            .import(
                &imported
                    .export(crate::encoding::ExportMode::Snapshot)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(restored.get_map("live").get("keep"), Some(17.into()));
        assert_eq!(restored.get_map("shared").get("gone"), None);
        assert_eq!(restored.get_map("edited").get("local"), Some(23.into()));
        assert_eq!(restored.get_map("edited").get("seed"), None);
        assert_eq!(restored.get_deep_value(), imported.get_deep_value());
    }

    #[test]
    fn snapshot_export_does_not_materialize_map_value_after_key_read() {
        let source = init_doc();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new();
        imported.import(&snapshot).unwrap();
        let map_id = ContainerID::new_root("map", ContainerType::Map);

        assert_eq!(imported.get_map("map").get("key"), Some("value".into()));
        {
            let mut state = imported.app_state().lock();
            let map_idx = state.store.arena.register_container(&map_id);
            assert!(state.store.store.has_cached_value_for_test(map_idx));
            assert!(!state
                .store
                .store
                .has_materialized_map_value_for_test(map_idx));
        }

        imported
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();

        let mut state = imported.app_state().lock();
        let map_idx = state.store.arena.register_container(&map_id);
        assert!(!state
            .store
            .store
            .has_materialized_map_value_for_test(map_idx));
    }

    #[test]
    fn snapshot_export_keeps_imported_state_lazy() {
        let source = init_doc();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new();
        imported.import(&snapshot).unwrap();
        let map_id = ContainerID::new_root("map", ContainerType::Map);

        {
            let mut state = imported.app_state().lock();
            let map_idx = state.store.arena.register_container(&map_id);
            assert!(!state.store.store.has_cached_value_for_test(map_idx));
        }

        let exported = imported
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        assert!(!exported.is_empty());
        let exported_again = imported
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        assert_eq!(exported_again, exported);

        let mut state = imported.app_state().lock();
        let map_idx = state.store.arena.register_container(&map_id);
        assert!(!state.store.store.has_cached_value_for_test(map_idx));
    }

    #[test]
    fn snapshot_export_includes_empty_root_without_version_change() {
        let doc = LoroDoc::new_auto_commit();
        doc.get_map("first");
        doc.export(crate::encoding::ExportMode::Snapshot).unwrap();
        let version_before = doc.state_frontiers();

        let second_id = ContainerID::new_root("second", ContainerType::Map);
        doc.get_map("second");
        assert_eq!(doc.state_frontiers(), version_before);

        let snapshot = doc.export(crate::encoding::ExportMode::Snapshot).unwrap();
        let round_tripped = LoroDoc::new();
        round_tripped.import(&snapshot).unwrap();
        let mut state = round_tripped.app_state().lock();
        assert!(state.store.contains_id(&second_id));
    }

    #[test]
    fn snapshot_export_includes_new_empty_child() {
        let doc = LoroDoc::new_auto_commit();
        let root = doc.get_map("root");
        root.insert("value", 1).unwrap();
        doc.export(crate::encoding::ExportMode::Snapshot).unwrap();

        let child = root
            .insert_container("child", MapHandler::new_detached())
            .unwrap();
        let child_id = child.id();
        let snapshot = doc.export(crate::encoding::ExportMode::Snapshot).unwrap();
        let round_tripped = LoroDoc::new();
        round_tripped.import(&snapshot).unwrap();
        let mut state = round_tripped.app_state().lock();
        assert!(state.store.contains_id(&child_id));
    }

    /// An empty child created by a remote peer has no ops of its own, so the importer only
    /// applies the parent's diff. The diff-apply hook must still create a store entry for the
    /// child, or the importer's own full snapshot would silently drop it.
    #[test]
    fn snapshot_export_includes_remote_empty_child() {
        let a = LoroDoc::new_auto_commit();
        let map_child_id = a
            .get_map("map")
            .insert_container("child", MapHandler::new_detached())
            .unwrap()
            .id();
        let list_child_id = a
            .get_list("list")
            .insert_container(0, ListHandler::new_detached())
            .unwrap()
            .id();
        let movable_child_id = a
            .get_movable_list("movable")
            .insert_container(0, MovableListHandler::new_detached())
            .unwrap()
            .id();
        let updates = a
            .export(crate::encoding::ExportMode::all_updates())
            .unwrap();

        let b = LoroDoc::new_auto_commit();
        b.import(&updates).unwrap();
        let snapshot = b.export(crate::encoding::ExportMode::Snapshot).unwrap();

        let c = LoroDoc::new();
        c.import(&snapshot).unwrap();
        assert_eq!(a.get_deep_value(), c.get_deep_value());
        let mut state = c.app_state().lock();
        for id in [&map_child_id, &list_child_id, &movable_child_id] {
            assert!(state.store.contains_id(id), "missing {id:?}");
        }
    }

    /// A remote tree node's associated meta map has no ops until someone writes metadata; the
    /// tree diff's `Create` action must ensure its store entry on the importer.
    #[test]
    fn snapshot_export_includes_remote_tree_meta() {
        let a = LoroDoc::new_auto_commit();
        let node = a.get_tree("tree").create(TreeParentId::Root).unwrap();
        let meta_id = node.associated_meta_container();
        let updates = a
            .export(crate::encoding::ExportMode::all_updates())
            .unwrap();

        let b = LoroDoc::new_auto_commit();
        b.import(&updates).unwrap();
        let snapshot = b.export(crate::encoding::ExportMode::Snapshot).unwrap();

        let c = LoroDoc::new();
        c.import(&snapshot).unwrap();
        let mut state = c.app_state().lock();
        assert!(state.store.contains_id(&meta_id));
    }

    /// An ensured-but-empty mergeable child has no store entry anywhere — the parent map's
    /// marker is its single source of truth. A full snapshot round-trip through an importer
    /// must keep the child resolvable by id without materializing an entry for it.
    #[test]
    fn snapshot_export_keeps_empty_marker_child_resolvable_without_entry() {
        let a = LoroDoc::new_auto_commit();
        let child_id = a
            .get_map("state")
            .ensure_mergeable_text("notes")
            .unwrap()
            .id();
        let updates = a
            .export(crate::encoding::ExportMode::all_updates())
            .unwrap();

        let b = LoroDoc::new_auto_commit();
        b.import(&updates).unwrap();
        let snapshot = b.export(crate::encoding::ExportMode::Snapshot).unwrap();

        let c = LoroDoc::new();
        c.import(&snapshot).unwrap();
        let mut state = c.app_state().lock();
        assert!(!state.store.contains_id(&child_id));
        assert!(
            state.does_container_exist(&child_id),
            "empty mergeable child must resolve from the marker after round-trip"
        );
    }

    #[test]
    fn deep_value_read_keeps_imported_state_lazy() {
        let source = init_doc();
        let expected = source.get_deep_value();
        let child_map_id = source
            .get_map("map")
            .get("child_map")
            .and_then(|value| value.as_container().cloned())
            .unwrap();
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new();
        imported.import(&snapshot).unwrap();
        let map_id = ContainerID::new_root("map", ContainerType::Map);

        assert_eq!(imported.get_deep_value(), expected);
        assert_eq!(imported.get_deep_value(), expected);

        let mut state = imported.app_state().lock();
        let map_idx = state.store.arena.register_container(&map_id);
        let child_map_idx = state.store.arena.register_container(&child_map_id);
        assert!(!state.store.store.has_cached_value_for_test(map_idx));
        assert!(!state.store.store.has_cached_value_for_test(child_map_idx));
    }

    #[test]
    fn snapshot_export_persists_empty_alive_child() {
        let source = LoroDoc::new_auto_commit();
        let child = source
            .get_map("root")
            .insert_container("empty", MapHandler::new_detached())
            .unwrap();
        let child_id = child.id();
        let updates = source
            .export(crate::encoding::ExportMode::all_updates())
            .unwrap();
        let target = LoroDoc::new();
        target.import(&updates).unwrap();
        {
            // The diff-apply hook creates the empty child's store entry at import time; full
            // snapshot export relies on this invariant instead of walking the alive graph.
            let mut state = target.app_state().lock();
            assert!(state.store.contains_id(&child_id));
        }

        let snapshot = target
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let round_tripped = LoroDoc::new();
        round_tripped.import(&snapshot).unwrap();

        let mut state = round_tripped.app_state().lock();
        assert!(state.store.contains_id(&child_id));
    }

    fn doc_with_many_child_maps(n: usize) -> LoroDoc {
        let doc = LoroDoc::new_auto_commit();
        let list = doc.get_list("list");
        for i in 0..n {
            let map = list
                .insert_container(i, MapHandler::new_detached())
                .unwrap();
            map.insert("key", i as i64).unwrap();
        }
        doc
    }

    /// Count the actual lazy-value misses before each handler read, rather than
    /// relying on timings. A full walk above the limit otherwise decodes every
    /// child again on the next walk (loro-dev/loro#1191).
    fn walk_child_maps_and_count_decodes(doc: &LoroDoc, n: usize) -> usize {
        let list = doc.get_list("list");
        let mut decodes = 0;
        for i in 0..n {
            let id = list.get(i).unwrap().as_container().unwrap().clone();
            let idx = doc.arena().register_container(&id);
            if !doc
                .app_state()
                .lock()
                .store
                .store
                .has_cached_value_for_test(idx)
            {
                decodes += 1;
            }
            assert_eq!(doc.get_map(id).get("key"), Some((i as i64).into()));
        }
        decodes
    }

    fn cached_value_count(doc: &LoroDoc) -> usize {
        doc.app_state()
            .lock()
            .store
            .store
            .cached_value_count_for_test()
    }

    #[test]
    fn repeated_handle_walks_respect_decoded_value_cache_limit() {
        // Exercise the production-sized budget even in the unit-test build.
        let limit = 2048;
        for n in [limit / 2, limit * 2] {
            let source = doc_with_many_child_maps(n);
            let snapshot = source
                .export(crate::encoding::ExportMode::Snapshot)
                .unwrap();
            let doc = LoroDoc::new_auto_commit();
            doc.set_decoded_value_cache_limit(limit);
            doc.import(&snapshot).unwrap();

            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), n);
            let warm_decodes = if n > limit { n } else { 0 };
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), warm_decodes);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), warm_decodes);

            // Include the root list in the budget. After one warm-up walk, no
            // child needs decoding, even when the document exceeds the default.
            doc.set_decoded_value_cache_limit(n + 1);
            walk_child_maps_and_count_decodes(&doc, n);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), 0);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), 0);

            // A short window is enough to check tiny limits; repeatedly
            // decoding the large root list is deliberately expensive at zero.
            let n = n.min(32);
            doc.set_decoded_value_cache_limit(1);
            assert!(cached_value_count(&doc) <= 1);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), n);
            assert!(cached_value_count(&doc) <= 1);

            doc.set_decoded_value_cache_limit(0);
            assert_eq!(cached_value_count(&doc), 0);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), n);
            assert_eq!(walk_child_maps_and_count_decodes(&doc, n), n);
            assert_eq!(cached_value_count(&doc), 0);
        }
    }

    #[test]
    fn lowering_decoded_value_cache_limit_preserves_local_edits() {
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 2;
        let source = doc_with_many_child_maps(n);
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let doc = LoroDoc::new_auto_commit();
        // Setting the limit before import must also work.
        doc.set_decoded_value_cache_limit(n + 1);
        doc.import(&snapshot).unwrap();
        walk_child_maps_and_count_decodes(&doc, n);

        let id = doc
            .get_list("list")
            .get(0)
            .unwrap()
            .as_container()
            .unwrap()
            .clone();
        let first = doc.get_map(id);
        first.insert("edited", true).unwrap();
        // This also exercises the stale queue entry left by lazy -> State.
        doc.set_decoded_value_cache_limit(0);
        assert_eq!(cached_value_count(&doc), 0);
        assert_eq!(first.get("edited"), Some(true.into()));
        walk_child_maps_and_count_decodes(&doc, n);

        let restored = LoroDoc::new();
        restored
            .import(&doc.export(crate::encoding::ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(restored.get_deep_value(), doc.get_deep_value());
    }

    /// Regression test for loro-dev/loro#1092: walking an imported document
    /// container by container must not pin every decoded value in memory.
    #[test]
    fn handle_reads_bound_cached_container_values() {
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 4;
        let source = doc_with_many_child_maps(n);
        let bytes = export_container_store(&source);
        let mut store = decode_container_store(bytes);

        let list_idx = store
            .arena
            .register_container(&ContainerID::new_root("list", ContainerType::List));
        assert_eq!(store.list_len(list_idx), n);
        for i in 0..n {
            let value = store.list_get(list_idx, i).unwrap();
            let child_id = value.as_container().unwrap().clone();
            let child_idx = store.arena.register_container(&child_id);
            assert_eq!(store.map_get(child_idx, "key"), Some((i as i64).into()));
        }

        assert!(
            store.store.cached_value_count_for_test() <= DEFAULT_DECODED_VALUE_CACHE_LIMIT,
            "cached decoded values must stay bounded, got {}",
            store.store.cached_value_count_for_test()
        );
    }

    /// Only a lazy wrapper that stays resident copies its small KV value out of the decoded
    /// block; every other read shares the block's bytes. See `context/memory-analysis.md`,
    /// "Small KV values are copied when retained".
    #[test]
    fn only_resident_lazy_wrappers_copy_small_kv_values() {
        use crate::utils::DETACHED_KV_COPIES;
        let source = doc_with_many_child_maps(5);
        let mut store = decode_container_store(export_container_store(&source));
        let list_idx = store
            .arena
            .register_container(&ContainerID::new_root("list", ContainerType::List));
        let children: Vec<ContainerIdx> = (0..5)
            .map(|i| {
                let value = store.list_get(list_idx, i).unwrap();
                store
                    .arena
                    .register_container(value.as_container().unwrap())
            })
            .collect();
        // The block cache keeps the decoded block, so every KV read of a key returns a
        // slice at the same address.
        let kv_ptr = |store: &ContainerStore, idx: ContainerIdx| {
            let key = store.arena.get_container_id(idx).unwrap().to_bytes();
            store.store.kv_get_for_test(&key).unwrap().as_ptr()
        };
        let copies = || DETACHED_KV_COPIES.with(|n| n.get());

        let before = copies();
        let value = store.get_value_ephemeral(children[0]).unwrap();
        assert_eq!(value.as_map().unwrap().get("key"), Some(&0i64.into()));
        assert_eq!(
            copies(),
            before,
            "an ephemeral read keeps nothing and copies nothing"
        );
        assert!(store.store.lazy_bytes_ptr_for_test(children[0]).is_none());

        assert!(store.get_value(children[0]).is_some());
        let resident = store.store.lazy_bytes_ptr_for_test(children[0]).unwrap();
        assert_ne!(
            resident,
            kv_ptr(&store, children[0]),
            "a cached cold read copies"
        );

        let id = store.arena.get_container_id(children[1]).unwrap();
        store.ensure_container(&id);
        let resident = store.store.lazy_bytes_ptr_for_test(children[1]).unwrap();
        assert_ne!(
            resident,
            kv_ptr(&store, children[1]),
            "ensure_container copies"
        );
        assert_eq!(copies(), before + 2);

        // `get_mut` callers decode the state at once, so the wrapper shares the block.
        store.store.get_mut(children[2]).unwrap();
        let shared = store.store.lazy_bytes_ptr_for_test(children[2]).unwrap();
        assert_eq!(shared, kv_ptr(&store, children[2]));

        // A full load holds every entry of the block anyway.
        store.store.load_all();
        let shared = store.store.lazy_bytes_ptr_for_test(children[3]).unwrap();
        assert_eq!(shared, kv_ptr(&store, children[3]));
        assert_eq!(copies(), before + 2);
    }

    /// Evicted containers are pure KV caches: re-reading and editing them after
    /// eviction must return and preserve the correct values.
    #[test]
    fn evicted_containers_stay_readable_and_editable() {
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 4;
        let source = doc_with_many_child_maps(n);
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let imported = LoroDoc::new_auto_commit();
        imported.import(&snapshot).unwrap();

        let read_all = |doc: &LoroDoc| {
            let list = doc.get_list("list");
            for i in 0..n {
                let value = list.get(i).unwrap();
                let child_id = value.as_container().unwrap().clone();
                let child = doc.get_map(child_id);
                assert_eq!(child.get("key"), Some((i as i64).into()));
            }
        };

        // The first walk evicts the early children; the second walk re-reads
        // them through the KV fallback.
        read_all(&imported);
        read_all(&imported);

        // Mutating an evicted-then-reloaded container must persist.
        let first_id = imported
            .get_list("list")
            .get(0)
            .unwrap()
            .as_container()
            .unwrap()
            .clone();
        imported.get_map(first_id).insert("edited", true).unwrap();

        let snapshot = imported
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let round_tripped = LoroDoc::new();
        round_tripped.import(&snapshot).unwrap();
        assert_eq!(round_tripped.get_deep_value(), imported.get_deep_value());
    }

    /// `load_all` (and GC snapshot imports) put the store in `AllLoaded` mode;
    /// evicted entries must still be re-created from the KV store there.
    #[test]
    fn evicted_entries_stay_readable_when_all_loaded() {
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 4;
        let source = doc_with_many_child_maps(n);
        let bytes = export_container_store(&source);
        let mut store = decode_container_store(bytes);

        let list_idx = store
            .arena
            .register_container(&ContainerID::new_root("list", ContainerType::List));
        store.store.load_all();

        for i in 0..n {
            let value = store.list_get(list_idx, i).unwrap();
            let child_id = value.as_container().unwrap().clone();
            let child_idx = store.arena.register_container(&child_id);
            assert_eq!(store.map_get(child_idx, "key"), Some((i as i64).into()));
        }

        assert!(
            store.store.cached_value_count_for_test() <= DEFAULT_DECODED_VALUE_CACHE_LIMIT,
            "cached decoded values must stay bounded, got {}",
            store.store.cached_value_count_for_test()
        );

        // `AllLoaded` must not blind full enumeration to evicted entries: once
        // an eviction has happened, `load_all` re-scans the KV store instead of
        // short-circuiting on `load_state`.
        assert_eq!(store.store.iter_all_container_ids().count(), n + 1);

        // The first children were evicted during the walk; re-reading them must
        // fall back to the KV store even in AllLoaded mode.
        for i in 0..n {
            let value = store.list_get(list_idx, i).unwrap();
            let child_id = value.as_container().unwrap().clone();
            let child_idx = store.arena.register_container(&child_id);
            assert_eq!(store.map_get(child_idx, "key"), Some((i as i64).into()));
        }
    }

    /// Mergeable children and tree meta maps are reachable through a parent
    /// marker / a tree node rather than a plain value slot. Evicting their
    /// cached values must not lose them: re-read through the parent/path,
    /// mutate, and snapshot round-trip.
    #[test]
    fn evicted_mergeable_child_and_tree_meta_survive_round_trip() {
        let filler = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 2;
        let source = LoroDoc::new_auto_commit();
        source
            .get_map("state")
            .ensure_mergeable_text("notes")
            .unwrap()
            .insert(0, "hello", PosType::Unicode)
            .unwrap();
        let node = source.get_tree("tree").create(TreeParentId::Root).unwrap();
        source
            .get_tree("tree")
            .get_meta(node)
            .unwrap()
            .insert("k", "v")
            .unwrap();
        let list = source.get_list("list");
        for i in 0..filler {
            let map = list
                .insert_container(i, MapHandler::new_detached())
                .unwrap();
            map.insert("key", i as i64).unwrap();
        }
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();

        let doc = LoroDoc::new_auto_commit();
        doc.import(&snapshot).unwrap();

        // Cache the mergeable child and the tree meta values, then evict them
        // by reading more containers than the cache bound.
        let notes = doc.get_map("state").ensure_mergeable_text("notes").unwrap();
        assert_eq!(notes.to_string(), "hello");
        let meta = doc.get_tree("tree").get_meta(node).unwrap();
        assert_eq!(meta.get("k"), Some("v".into()));
        let list = doc.get_list("list");
        for i in 0..filler {
            let child_id = list.get(i).unwrap().as_container().unwrap().clone();
            assert_eq!(doc.get_map(child_id).get("key"), Some((i as i64).into()));
        }
        {
            let state = doc.app_state().lock();
            assert!(
                state.store.store.cached_value_count_for_test()
                    <= DEFAULT_DECODED_VALUE_CACHE_LIMIT,
                "the walk must have evicted cached values, got {}",
                state.store.store.cached_value_count_for_test()
            );
        }

        // Re-read through the parent marker / tree path after eviction, then
        // mutate both.
        let notes = doc.get_map("state").ensure_mergeable_text("notes").unwrap();
        assert_eq!(notes.to_string(), "hello");
        notes.insert(5, "!", PosType::Unicode).unwrap();
        let meta = doc.get_tree("tree").get_meta(node).unwrap();
        assert_eq!(meta.get("k"), Some("v".into()));
        meta.insert("k2", "v2").unwrap();

        let snapshot = doc.export(crate::encoding::ExportMode::Snapshot).unwrap();
        let round_tripped = LoroDoc::new();
        round_tripped.import(&snapshot).unwrap();
        assert_eq!(round_tripped.get_deep_value(), doc.get_deep_value());
        assert_eq!(
            round_tripped
                .get_map("state")
                .ensure_mergeable_text("notes")
                .unwrap()
                .to_string(),
            "hello!"
        );
        assert_eq!(
            round_tripped
                .get_tree("tree")
                .get_meta(node)
                .unwrap()
                .get("k2"),
            Some("v2".into())
        );
    }

    /// A wrapper that is mutated while enqueued in the value-cache queue
    /// materializes into a full state, leaving a stale queue entry behind.
    /// Eviction must skip the stale entry without losing the mutation or
    /// wedging the queue.
    #[test]
    fn stale_queue_entry_after_lazy_to_state_conversion() {
        let n = DEFAULT_DECODED_VALUE_CACHE_LIMIT * 2;
        let source = doc_with_many_child_maps(n);
        let snapshot = source
            .export(crate::encoding::ExportMode::Snapshot)
            .unwrap();
        let doc = LoroDoc::new_auto_commit();
        doc.import(&snapshot).unwrap();

        // Read child 0 (cached + enqueued), then mutate it: the lazy wrapper
        // materializes into a full state and its queue entry becomes stale.
        let list = doc.get_list("list");
        let first_id = list.get(0).unwrap().as_container().unwrap().clone();
        let first_map = doc.get_map(first_id);
        assert_eq!(first_map.get("key"), Some(0i64.into()));
        first_map.insert("edited", true).unwrap();

        // Keep reading past the bound so eviction pops the stale entry.
        for i in 0..n {
            let child_id = list.get(i).unwrap().as_container().unwrap().clone();
            assert_eq!(doc.get_map(child_id).get("key"), Some((i as i64).into()));
        }
        {
            let state = doc.app_state().lock();
            assert!(
                state.store.store.cached_value_count_for_test()
                    <= DEFAULT_DECODED_VALUE_CACHE_LIMIT,
                "cached decoded values must stay bounded, got {}",
                state.store.store.cached_value_count_for_test()
            );
        }

        assert_eq!(first_map.get("edited"), Some(true.into()));
        let round_tripped = LoroDoc::new();
        round_tripped
            .import(&doc.export(crate::encoding::ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(round_tripped.get_deep_value(), doc.get_deep_value());
    }
}
