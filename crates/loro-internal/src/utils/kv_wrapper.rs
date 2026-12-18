use crate::sync::Mutex;
use bytes::Bytes;
use loro_common::FxHashSet;
use loro_kv_store::{mem_store::MemKvConfig, MemKvStore};
use std::{ops::Bound, sync::Arc};

use crate::kv_store::{KvStore, SharedBlockCache};

/// This thin wrapper aims to limit the ability to modify the kv store and make
/// it easy to find all the modifications.
pub(crate) struct KvWrapper {
    kv: Arc<Mutex<dyn KvStore>>,
}

#[derive(Clone)]
pub(crate) struct WeakKvWrapper(std::sync::Weak<Mutex<dyn KvStore>>);

impl WeakKvWrapper {
    pub(crate) fn upgrade(&self) -> Option<KvWrapper> {
        self.0.upgrade().map(|kv| KvWrapper { kv })
    }
}

impl Clone for KvWrapper {
    /// Deep clone the inner kv store.
    fn clone(&self) -> Self {
        Self {
            kv: self.kv.lock().clone_store(),
        }
    }
}

impl KvWrapper {
    #[allow(dead_code)]
    pub fn new_mem() -> Self {
        Self::new_mem_with_cache(SharedBlockCache::default_per_doc())
    }

    pub fn new_mem_with_cache(block_cache: SharedBlockCache) -> Self {
        Self {
            // kv: Arc::new(Mutex::new(BTreeMap::new())),
            kv: Arc::new(Mutex::new(MemKvStore::new(
                // set false because it's depended by GC snapshot's import & export
                MemKvConfig::default()
                    .should_encode_none(false)
                    .check_entry_tag(Some(crate::state::container_store::check_state_entry))
                    .block_cache(block_cache),
            ))),
        }
    }

    pub(crate) fn downgrade(&self) -> WeakKvWrapper {
        WeakKvWrapper(Arc::downgrade(&self.kv))
    }

    pub(crate) fn new_empty_same_backend(&self) -> Self {
        Self {
            kv: self.kv.lock().new_empty_same_backend(),
        }
    }

    pub fn import(&self, bytes: impl Into<crate::kv_store::SnapshotInput>) -> Result<(), String> {
        let mut kv = self.kv.lock();
        // Snapshot bytes are external input. The document-level checksum does not replace
        // validation of the checksums embedded in each SSTable block: a producer can emit a
        // self-consistent outer envelope containing an invalid inner table.
        bytes.into().import(&mut *kv)
    }

    pub fn export(&self) -> Bytes {
        let mut kv = self.kv.lock();
        kv.export_all()
    }

    pub fn get(&self, key: &[u8]) -> Option<Bytes> {
        let kv = self.kv.lock();
        kv.get(key)
    }

    pub(crate) fn get_bounded(&self, key: &[u8], max_bytes: usize) -> crate::kv_store::BoundedGet {
        let kv = self.kv.lock();
        kv.get_bounded(key, max_bytes)
    }

    pub(crate) fn keys(&self) -> FxHashSet<Vec<u8>> {
        let kv = self.kv.lock();
        kv.scan_keys(Bound::Unbounded, Bound::Unbounded)
            .into_iter()
            .map(|k| k.to_vec())
            .collect()
    }

    /// Snapshot all entries while holding only the KV lock.
    ///
    /// Callers that also need the arena lock must use this instead of entering arena code from
    /// inside a KV-locked closure. Lazy arena parent resolution can acquire this same KV lock.
    pub(crate) fn scan_all_entries(&self) -> Vec<(Bytes, Bytes)> {
        let kv = self.kv.lock();
        kv.scan(Bound::Unbounded, Bound::Unbounded).collect()
    }

    /// Snapshot the entries whose keys are in `[lower, upper)` while holding
    /// only the KV lock. See [`Self::scan_all_entries`] for the lock-ordering
    /// rationale.
    pub(crate) fn scan_range_entries(&self, lower: &[u8], upper: &[u8]) -> Vec<(Bytes, Bytes)> {
        let kv = self.kv.lock();
        kv.scan(Bound::Included(lower), Bound::Excluded(upper))
            .collect()
    }

    pub(crate) fn scan_keys(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Vec<Bytes> {
        let kv = self.kv.lock();
        kv.scan_keys(start, end)
    }

    pub(crate) fn contains_key(&self, key: &[u8]) -> bool {
        self.kv.lock().contains_key(key)
    }

    pub fn set_all(&self, updates: Vec<(Bytes, Bytes)>) {
        let mut kv = self.kv.lock();
        for (k, v) in updates {
            kv.set(&k, v);
        }
    }

    /// Build a fresh `KvWrapper` containing only the entries in `self` whose key
    /// is in `alive_keys` and whose value differs from `old_kv` (or is absent in `old_kv`).
    ///
    /// Performs a single 3-way sorted merge scan with zero point lookups and zero
    /// tombstone insertions.
    pub(crate) fn diff_retained(
        &self,
        old_kv: &KvWrapper,
        alive_keys: &FxHashSet<Vec<u8>>,
    ) -> Self {
        let out = KvWrapper::new_mem();
        if Arc::ptr_eq(&self.kv, &old_kv.kv) || alive_keys.is_empty() {
            return out;
        }

        let this = self.kv.lock();
        let other = old_kv.kv.lock();
        let mut out_kv = out.kv.lock();

        let cur_iter = this.scan(Bound::Unbounded, Bound::Unbounded);
        let mut old_iter = other.scan(Bound::Unbounded, Bound::Unbounded).peekable();

        for (cur_k, cur_v) in cur_iter {
            if !alive_keys.contains(cur_k.as_ref()) {
                continue;
            }

            // Advance `old_iter` to >= cur_k
            while old_iter
                .peek()
                .is_some_and(|(ok, _)| ok.as_ref() < cur_k.as_ref())
            {
                old_iter.next();
            }
            let same_as_old = old_iter
                .peek()
                .is_some_and(|(ok, ov)| ok.as_ref() == cur_k.as_ref() && ov == &cur_v);
            if !same_as_old {
                out_kv.set(&cur_k, cur_v);
            }
        }
        drop(out_kv);
        out
    }

    pub(crate) fn remove(&self, k: &[u8]) -> Option<Bytes> {
        self.kv.lock().remove(k)
    }

    /// Remove all keys not in the given set
    pub(crate) fn retain_keys(&self, keys: &FxHashSet<Vec<u8>>) {
        let mut kv = self.kv.lock();
        let to_remove: Vec<Bytes> = kv
            .scan_keys(Bound::Unbounded, Bound::Unbounded)
            .into_iter()
            .filter(|k| !keys.contains(&**k))
            .collect();

        for k in to_remove {
            kv.remove(&k);
        }
    }

    pub(crate) fn insert(&self, k: &[u8], v: Bytes) {
        self.kv.lock().set(k, v);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.kv.lock().is_empty()
    }

    pub(crate) fn export_with<T>(&self, f: impl FnOnce(&mut dyn KvStore) -> T) -> T {
        let mut kv = self.kv.lock();
        f(&mut *kv)
    }

    pub(crate) fn read_epoch(&self) -> Option<crate::kv_store::ReadRevision> {
        self.kv.lock().read_epoch()
    }
    pub(crate) fn estimated_memory_bytes(&self) -> usize {
        self.kv.lock().estimated_memory_bytes()
    }

    pub(crate) fn spilled_disk_bytes(&self) -> usize {
        self.kv.lock().spilled_disk_bytes()
    }

    pub(crate) fn take_spill_error(&self) -> Option<String> {
        self.kv.lock().take_spill_error()
    }

    pub(crate) fn set_block_cache(&self, cache: SharedBlockCache) {
        self.kv.lock().set_block_cache(cache);
    }

    pub(crate) fn flush_compressed(&self) {
        self.kv.lock().flush();
    }

    /// Copy every entry into `new_backend` (a store no one else uses yet) and
    /// flush it, without installing it. Fails if the backend could not write its
    /// tables out of core; `self` is unchanged either way.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn fill_backend(&self, new_backend: &Arc<Mutex<dyn KvStore>>) -> Result<(), String> {
        let kv = self.kv.lock();
        let mut dst = new_backend.lock();
        for (k, v) in kv.scan(Bound::Unbounded, Bound::Unbounded) {
            dst.set(&k, v);
        }
        dst.flush();
        dst.take_spill_error().map_or(Ok(()), Err)
    }

    /// Install a backend filled by [`Self::fill_backend`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn install_backend(&mut self, new_backend: Arc<Mutex<dyn KvStore>>) {
        self.kv = new_backend;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_all_applies_precollected_updates() {
        let kv = KvWrapper::new_mem();

        kv.set_all(vec![(
            Bytes::from_static(b"key"),
            Bytes::from_static(b"value"),
        )]);
        assert_eq!(kv.get(b"key"), Some(Bytes::from_static(b"value")));
    }

    #[test]
    fn diff_retained_streams_and_filters_different_stores() {
        let kv = KvWrapper::new_mem();
        let old_kv = KvWrapper::new_mem();
        kv.insert(b"same", Bytes::from_static(b"value"));
        kv.insert(b"changed", Bytes::from_static(b"new"));
        kv.insert(b"dropped", Bytes::from_static(b"gone"));
        old_kv.insert(b"same", Bytes::from_static(b"value"));
        old_kv.insert(b"changed", Bytes::from_static(b"old"));

        let alive: FxHashSet<Vec<u8>> = [b"same".to_vec(), b"changed".to_vec()]
            .into_iter()
            .collect();
        let diff = kv.diff_retained(&old_kv, &alive);

        assert_eq!(diff.get(b"same"), None);
        assert_eq!(diff.get(b"dropped"), None);
        assert_eq!(diff.get(b"changed"), Some(Bytes::from_static(b"new")));
    }
}
