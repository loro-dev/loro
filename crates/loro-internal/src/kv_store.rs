use crate::sync::Mutex;
use bytes::Bytes;
use loro_common::OrderedMap;
pub use loro_kv_store::compress::CompressionType;
#[cfg(not(target_arch = "wasm32"))]
pub use loro_kv_store::FileKvStore;
pub use loro_kv_store::{
    BoundedGet, MemKvConfig, MemKvStore, ReadCursor, ReadRevision, SharedBlockCache, SnapshotSlice,
    SnapshotSource, SnapshotWriter,
};
use std::ops::Bound;
use std::sync::Arc;

pub(crate) enum SnapshotInput {
    Owned(Bytes),
    External(SnapshotSlice),
}

impl From<Bytes> for SnapshotInput {
    fn from(bytes: Bytes) -> Self {
        Self::Owned(bytes)
    }
}

impl SnapshotInput {
    pub(crate) fn import(self, store: &mut dyn KvStore) -> Result<(), String> {
        match self {
            Self::Owned(data) => store.import_all(data),
            Self::External(data) => store.import_snapshot_slice(data),
        }
    }

    pub(crate) fn into_bytes(self) -> Bytes {
        match self {
            Self::Owned(data) => data,
            Self::External(data) => data.load_all(),
        }
    }
}

pub trait KvStore: std::fmt::Debug + Send + Sync {
    fn get(&self, key: &[u8]) -> Option<Bytes>;
    #[doc(hidden)]
    fn get_bounded(&self, key: &[u8], max_bytes: usize) -> BoundedGet {
        match self.get(key) {
            Some(v) if v.len() > max_bytes => BoundedGet::ExceedsLimit,
            Some(v) => BoundedGet::Found(v),
            None => BoundedGet::Missing,
        }
    }
    fn get_le(&self, key: &[u8]) -> Option<(Bytes, Bytes)> {
        self.scan(Bound::Unbounded, Bound::Included(key))
            .next_back()
    }
    fn set(&mut self, key: &[u8], value: Bytes);
    fn compare_and_swap(&mut self, key: &[u8], old: Option<Bytes>, new: Bytes) -> bool;
    fn remove(&mut self, key: &[u8]) -> Option<Bytes>;
    fn contains_key(&self, key: &[u8]) -> bool;
    fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Box<dyn DoubleEndedIterator<Item = (Bytes, Bytes)> + '_>;
    /// Scans all live keys in `[start, end]` in sorted order without decoding large values
    /// where the backend can inspect key metadata directly.
    fn scan_keys(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Vec<Bytes> {
        self.scan(start, end).map(|(k, _)| k).collect()
    }
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool;
    fn size(&self) -> usize;
    fn export_all(&mut self) -> Bytes;
    #[doc(hidden)]
    fn export_segments(&mut self) -> Vec<SnapshotSlice> {
        vec![self.export_all().into()]
    }
    fn import_all(&mut self, bytes: Bytes) -> Result<(), String>;
    #[doc(hidden)]
    fn import_snapshot_slice(&mut self, bytes: SnapshotSlice) -> Result<(), String> {
        self.import_all(bytes.load_all())
    }
    /// Like [`Self::import_all`], but skips per-block checksum and structural
    /// validation. Only safe for trusted bytes produced by this crate (or after
    /// inner blocks have already been validated); an outer envelope checksum
    /// alone is insufficient because malformed inner blocks can panic on lazy
    /// reads. The default falls back to the checked [`Self::import_all`].
    fn import_all_unchecked(&mut self, bytes: Bytes) -> Result<(), String> {
        self.import_all(bytes)
    }
    #[doc(hidden)]
    fn read_epoch(&mut self) -> Option<ReadRevision> {
        None
    }
    fn clone_store(&self) -> Arc<Mutex<dyn KvStore>>;
    fn clone_boxed(&self) -> Box<dyn KvStore> {
        Box::new(SharedKvStore(self.clone_store()))
    }
    fn new_empty_same_backend(&self) -> Arc<Mutex<dyn KvStore>> {
        Arc::new(Mutex::new(OrderedMap::<Bytes, Bytes>::new()))
    }
    fn new_empty_boxed(&self) -> Box<dyn KvStore> {
        Box::new(OrderedMap::<Bytes, Bytes>::new())
    }
    fn estimated_memory_bytes(&self) -> usize {
        self.size()
    }
    fn spilled_disk_bytes(&self) -> usize {
        0
    }
    fn set_block_cache(&mut self, _cache: SharedBlockCache) {}
    fn flush(&mut self) {}
    /// Optionally compress pending writes without merging old tables.
    fn seal_buffer(&mut self, _writer: Option<SnapshotWriter>) {}
    /// Ensure this store is backed by a paged table using `writer`.
    #[doc(hidden)]
    fn seal_to_paged(&mut self, writer: SnapshotWriter) {
        self.seal_buffer(Some(writer));
    }
    /// The first failure to write spilled tables to disk since the previous call.
    /// Such tables stay in memory; only out-of-core backends report anything.
    fn take_spill_error(&mut self) -> Option<String> {
        None
    }
}

#[derive(Debug)]
struct SharedKvStore(Arc<Mutex<dyn KvStore>>);

macro_rules! impl_kv_store_common {
    (@target $self:ident, locked) => {
        $self.0.lock()
    };
    (@target $self:ident, direct) => {
        $self
    };
    ($mode:ident) => {
        fn get_le(&self, key: &[u8]) -> Option<(Bytes, Bytes)> {
            impl_kv_store_common!(@target self, $mode).get_le(key)
        }
        fn get(&self, key: &[u8]) -> Option<Bytes> {
            impl_kv_store_common!(@target self, $mode).get(key)
        }
        fn get_bounded(&self, key: &[u8], max_bytes: usize) -> BoundedGet {
            impl_kv_store_common!(@target self, $mode).get_bounded(key, max_bytes)
        }
        fn set(&mut self, key: &[u8], value: Bytes) {
            impl_kv_store_common!(@target self, $mode).set(key, value)
        }
        fn compare_and_swap(&mut self, key: &[u8], old: Option<Bytes>, new: Bytes) -> bool {
            impl_kv_store_common!(@target self, $mode).compare_and_swap(key, old, new)
        }
        fn contains_key(&self, key: &[u8]) -> bool {
            impl_kv_store_common!(@target self, $mode).contains_key(key)
        }
        fn scan_keys(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Vec<Bytes> {
            impl_kv_store_common!(@target self, $mode).scan_keys(start, end)
        }
        fn len(&self) -> usize {
            impl_kv_store_common!(@target self, $mode).len()
        }
        fn is_empty(&self) -> bool {
            impl_kv_store_common!(@target self, $mode).is_empty()
        }
        fn size(&self) -> usize {
            impl_kv_store_common!(@target self, $mode).size()
        }
        fn export_all(&mut self) -> Bytes {
            impl_kv_store_common!(@target self, $mode).export_all()
        }
        fn import_all(&mut self, bytes: Bytes) -> Result<(), String> {
            impl_kv_store_common!(@target self, $mode).import_all(bytes)
        }
        fn import_all_unchecked(&mut self, bytes: Bytes) -> Result<(), String> {
            impl_kv_store_common!(@target self, $mode).import_all_unchecked(bytes)
        }
        fn estimated_memory_bytes(&self) -> usize {
            impl_kv_store_common!(@target self, $mode).estimated_memory_bytes()
        }
        fn set_block_cache(&mut self, cache: SharedBlockCache) {
            impl_kv_store_common!(@target self, $mode).set_block_cache(cache)
        }
        fn flush(&mut self) {
            impl_kv_store_common!(@target self, $mode).flush()
        }
    };
}

macro_rules! impl_kv_store_backend {
    ($ty:ty $(, { $($extra:tt)* })?) => {
        impl KvStore for $ty {
            impl_kv_store_common!(direct);

            fn remove(&mut self, key: &[u8]) -> Option<Bytes> {
                let ans = self.get(key);
                self.remove(key);
                ans
            }

            fn scan(
                &self,
                start: Bound<&[u8]>,
                end: Bound<&[u8]>,
            ) -> Box<dyn DoubleEndedIterator<Item = (Bytes, Bytes)> + '_> {
                self.scan(start, end)
            }

            fn clone_store(&self) -> Arc<Mutex<dyn KvStore>> {
                Arc::new(Mutex::new(self.clone()))
            }

            fn clone_boxed(&self) -> Box<dyn KvStore> {
                Box::new(self.clone())
            }

            fn new_empty_same_backend(&self) -> Arc<Mutex<dyn KvStore>> {
                Arc::new(Mutex::new(self.empty_like()))
            }

            fn new_empty_boxed(&self) -> Box<dyn KvStore> {
                Box::new(self.empty_like())
            }

            fn read_epoch(&mut self) -> Option<ReadRevision> {
                Some(<$ty>::read_epoch(self))
            }

            $($($extra)*)?
        }
    };
}

impl KvStore for SharedKvStore {
    impl_kv_store_common!(locked);

    fn remove(&mut self, key: &[u8]) -> Option<Bytes> {
        self.0.lock().remove(key)
    }

    fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Box<dyn DoubleEndedIterator<Item = (Bytes, Bytes)> + '_> {
        let entries: Vec<(Bytes, Bytes)> = self.0.lock().scan(start, end).collect();
        Box::new(entries.into_iter())
    }

    fn clone_store(&self) -> Arc<Mutex<dyn KvStore>> {
        self.0.lock().clone_store()
    }

    fn clone_boxed(&self) -> Box<dyn KvStore> {
        self.0.lock().clone_boxed()
    }

    fn new_empty_same_backend(&self) -> Arc<Mutex<dyn KvStore>> {
        self.0.lock().new_empty_same_backend()
    }

    fn new_empty_boxed(&self) -> Box<dyn KvStore> {
        self.0.lock().new_empty_boxed()
    }

    fn spilled_disk_bytes(&self) -> usize {
        self.0.lock().spilled_disk_bytes()
    }

    fn take_spill_error(&mut self) -> Option<String> {
        self.0.lock().take_spill_error()
    }

    fn export_segments(&mut self) -> Vec<SnapshotSlice> {
        self.0.lock().export_segments()
    }

    fn import_snapshot_slice(&mut self, bytes: SnapshotSlice) -> Result<(), String> {
        self.0.lock().import_snapshot_slice(bytes)
    }

    fn read_epoch(&mut self) -> Option<ReadRevision> {
        self.0.lock().read_epoch()
    }

    fn seal_buffer(&mut self, writer: Option<SnapshotWriter>) {
        self.0.lock().seal_buffer(writer)
    }

    fn seal_to_paged(&mut self, writer: SnapshotWriter) {
        self.0.lock().seal_to_paged(writer)
    }
}

fn get_common_prefix_len_and_strip<'a, T: AsRef<[u8]> + ?Sized>(
    this: &'a T,
    last: &T,
) -> (u8, &'a [u8]) {
    let mut common_prefix_len = 0;
    for (i, (a, b)) in this.as_ref().iter().zip(last.as_ref().iter()).enumerate() {
        if a != b || i == 255 {
            common_prefix_len = i;
            break;
        }
    }

    let suffix = &this.as_ref()[common_prefix_len..];
    (common_prefix_len as u8, suffix)
}

impl_kv_store_backend!(MemKvStore, {
    fn export_segments(&mut self) -> Vec<SnapshotSlice> {
        MemKvStore::export_segments(self)
    }
    fn import_snapshot_slice(&mut self, bytes: SnapshotSlice) -> Result<(), String> {
        MemKvStore::import_snapshot_slice(self, bytes)
    }
    fn seal_buffer(&mut self, writer: Option<SnapshotWriter>) {
        if let Some(writer) = writer {
            self.seal_to_writer(writer);
        } else {
            MemKvStore::seal_buffer(self);
        }
    }
    fn seal_to_paged(&mut self, writer: SnapshotWriter) {
        MemKvStore::seal_to_paged(self, writer);
    }
});

#[cfg(not(target_arch = "wasm32"))]
impl_kv_store_backend!(FileKvStore, {
    fn spilled_disk_bytes(&self) -> usize {
        self.spilled_disk_bytes()
    }

    fn take_spill_error(&mut self) -> Option<String> {
        self.take_spill_error()
    }
});

mod default_binary_format {
    //! Default binary format for the key-value store.
    //!
    //! It will compress the prefix of the keys that are common with the previous key.

    use bytes::Bytes;

    use super::get_common_prefix_len_and_strip;

    pub fn export_by_scan(store: &impl super::KvStore) -> bytes::Bytes {
        let mut buf = Vec::new();
        let mut last_key: Option<Bytes> = None;
        for (k, v) in store.scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded) {
            {
                // Write the key
                match last_key.take() {
                    None => {
                        loro_common::write_uleb128(&mut buf, k.len() as u64);
                        buf.extend_from_slice(&k);
                    }
                    Some(last) => {
                        let (common, suffix) = get_common_prefix_len_and_strip(&k, &last);
                        buf.push(common);
                        loro_common::write_uleb128(&mut buf, suffix.len() as u64);
                        buf.extend_from_slice(suffix);
                    }
                };

                last_key = Some(k);
            }

            // Write the value
            loro_common::write_uleb128(&mut buf, v.len() as u64);
            buf.extend_from_slice(&v);
        }

        buf.into()
    }

    pub fn import(store: &mut impl super::KvStore, bytes: bytes::Bytes) -> Result<(), String> {
        let mut bytes: &[u8] = &bytes;
        let mut last_key: Option<Vec<u8>> = None;

        while !bytes.is_empty() {
            // Read the key
            let mut key = Vec::new();
            match &last_key {
                None => {
                    let key_len = leb128::read::unsigned(&mut bytes).map_err(|e| e.to_string())?;
                    let key_len = usize::try_from(key_len).map_err(|_| "invalid key length")?;
                    let key_bytes = bytes.get(..key_len).ok_or("truncated key")?;
                    key.extend_from_slice(key_bytes);
                    bytes = &bytes[key_len..];
                }
                Some(prev) => {
                    let common_prefix_len = bytes[0] as usize;
                    bytes = &bytes[1..];
                    let prefix = prev
                        .get(..common_prefix_len)
                        .ok_or("invalid common prefix length")?;
                    key.extend_from_slice(prefix);
                    let suffix_len =
                        leb128::read::unsigned(&mut bytes).map_err(|e| e.to_string())?;
                    let suffix_len =
                        usize::try_from(suffix_len).map_err(|_| "invalid key suffix length")?;
                    let suffix = bytes.get(..suffix_len).ok_or("truncated key suffix")?;
                    key.extend_from_slice(suffix);
                    bytes = &bytes[suffix_len..];
                }
            }

            // Read the value
            let value_len = leb128::read::unsigned(&mut bytes).map_err(|e| e.to_string())?;
            let value_len = usize::try_from(value_len).map_err(|_| "invalid value length")?;
            let value_bytes = bytes.get(..value_len).ok_or("truncated value")?;
            let value = Bytes::copy_from_slice(value_bytes);
            bytes = &bytes[value_len..];

            // Store the key-value pair
            store.set(&key, value);

            last_key = Some(key);
        }

        Ok(())
    }
}

impl KvStore for OrderedMap<Bytes, Bytes> {
    fn get(&self, key: &[u8]) -> Option<Bytes> {
        self.get(key).cloned()
    }

    fn set(&mut self, key: &[u8], value: Bytes) {
        self.insert(Bytes::copy_from_slice(key), value);
    }

    fn compare_and_swap(&mut self, key: &[u8], old: Option<Bytes>, new: Bytes) -> bool {
        let key = Bytes::copy_from_slice(key);
        match self.get_mut(&key) {
            Some(v) => {
                if old.as_ref() == Some(v) {
                    self.insert(key, new);
                    true
                } else {
                    false
                }
            }
            None => {
                if old.is_none() {
                    self.insert(key, new);
                    true
                } else {
                    false
                }
            }
        }
    }

    fn remove(&mut self, key: &[u8]) -> Option<Bytes> {
        self.remove(key)
    }

    fn contains_key(&self, key: &[u8]) -> bool {
        self.contains_key(key)
    }

    fn scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Box<dyn DoubleEndedIterator<Item = (Bytes, Bytes)> + '_> {
        Box::new(
            self.range::<[u8], _>((start, end))
                .map(|(k, v)| (k.clone(), v.clone())),
        )
    }

    fn len(&self) -> usize {
        self.len()
    }

    fn is_empty(&self) -> bool {
        self.is_empty()
    }

    fn size(&self) -> usize {
        self.iter().fold(0, |acc, (k, v)| acc + k.len() + v.len())
    }

    fn export_all(&mut self) -> Bytes {
        default_binary_format::export_by_scan(self)
    }

    fn import_all(&mut self, bytes: Bytes) -> Result<(), String> {
        default_binary_format::import(self, bytes)
    }

    fn clone_store(&self) -> Arc<Mutex<dyn KvStore>> {
        Arc::new(Mutex::new(self.clone()))
    }

    fn clone_boxed(&self) -> Box<dyn KvStore> {
        Box::new(self.clone())
    }
}
