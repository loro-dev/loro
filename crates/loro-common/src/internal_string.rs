use crate::FxHashSet;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::slice;
use std::sync::LazyLock;
use std::{
    fmt::Display,
    num::NonZeroU64,
    ops::Deref,
    ptr::NonNull,
    sync::{Arc, Mutex, Weak},
};

const INLINE_TAG: u8 = 0b_01;
const TAG_MASK: u64 = 0b_11;
const LEN_OFFSET: u64 = 4;
const LEN_MASK: u64 = 0xF0;

#[derive(Clone)]
pub struct InternalString {
    data: InternalStringData,
}

#[derive(Clone)]
enum InternalStringData {
    Inline(NonZeroU64),
    Dynamic(Arc<InternedStr>),
}

impl std::fmt::Debug for InternalString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InternalString(")?;
        std::fmt::Debug::fmt(self.as_str(), f)?;
        f.write_str(")")
    }
}

impl std::hash::Hash for InternalString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq for InternalString {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for InternalString {}

impl PartialOrd for InternalString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for InternalString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Serialize for InternalString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for InternalString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(InternalString::from(s.as_str()))
    }
}

impl Default for InternalString {
    fn default() -> Self {
        let v: u64 = INLINE_TAG as u64;
        Self {
            // SAFETY: INLINE_TAG is non-zero
            data: InternalStringData::new_inline(unsafe { NonZeroU64::new_unchecked(v) }),
        }
    }
}

impl InternalString {
    pub fn as_str(&self) -> &str {
        match &self.data {
            InternalStringData::Inline(inline) => unsafe {
                let len = (inline.get() & LEN_MASK) >> LEN_OFFSET;
                let src = inline_atom_slice(inline);
                // SAFETY: the chosen range is guaranteed to be valid str
                std::str::from_utf8_unchecked(&src[..(len as usize)])
            },
            InternalStringData::Dynamic(dynamic) => dynamic.as_str(),
        }
    }
}

impl InternalStringData {
    fn new_inline(inline: NonZeroU64) -> Self {
        debug_assert_eq!((inline.get() & TAG_MASK) as u8, INLINE_TAG);
        Self::Inline(inline)
    }

    fn new_dynamic(dynamic: Arc<InternedStr>) -> Self {
        Self::Dynamic(dynamic)
    }
}

impl AsRef<str> for InternalString {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for InternalString {
    #[inline]
    fn from(s: &str) -> Self {
        if s.len() <= 7 {
            let mut v: u64 = (INLINE_TAG as u64) | ((s.len() as u64) << LEN_OFFSET);
            let arr = inline_atom_slice_mut(&mut v);
            arr[..s.len()].copy_from_slice(s.as_bytes());
            Self {
                // SAFETY: The tag is 1
                data: InternalStringData::new_inline(unsafe { NonZeroU64::new_unchecked(v) }),
            }
        } else {
            let ans: Arc<InternedStr> = get_or_init_internalized_string(s);
            Self {
                data: InternalStringData::new_dynamic(ans),
            }
        }
    }
}

#[inline(always)]
fn inline_atom_slice(x: &NonZeroU64) -> &[u8] {
    unsafe {
        let x: *const NonZeroU64 = x;
        let mut data = x as *const u8;
        // All except the lowest byte, which is first in little-endian, last in big-endian.
        if cfg!(target_endian = "little") {
            data = data.offset(1);
        }
        let len = 7;
        slice::from_raw_parts(data, len)
    }
}

#[inline(always)]
fn inline_atom_slice_mut(x: &mut u64) -> &mut [u8] {
    unsafe {
        let x: *mut u64 = x;
        let mut data = x as *mut u8;
        // All except the lowest byte, which is first in little-endian, last in big-endian.
        if cfg!(target_endian = "little") {
            data = data.offset(1);
        }
        let len = 7;
        slice::from_raw_parts_mut(data, len)
    }
}

impl From<String> for InternalString {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl From<&InternalString> for String {
    #[inline]
    fn from(value: &InternalString) -> Self {
        value.as_str().to_string()
    }
}

impl Display for InternalString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl Deref for InternalString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

struct InternedStr {
    // Heap-allocated immutable `str` owned by this `InternedStr`.
    // Freed in `Drop` only after its `WeakEntry` is removed from `STRING_SET`.
    ptr: NonNull<str>,
}

// SAFETY: `ptr` points to an immutable heap-allocated `str` owned by `InternedStr`.
unsafe impl Send for InternedStr {}
unsafe impl Sync for InternedStr {}

impl InternedStr {
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: `ptr` remains valid and immutable for the entire lifetime of `InternedStr`.
        unsafe { self.ptr.as_ref() }
    }
}

impl Drop for InternedStr {
    fn drop(&mut self) {
        {
            let mut set = STRING_SET.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = set.get(self.as_str()) {
                if std::ptr::addr_eq(existing.ptr.as_ptr(), self.ptr.as_ptr()) {
                    set.remove(self.as_str());
                    if set.len() < set.capacity() / 2 && set.capacity() > 128 {
                        set.shrink_to_fit();
                    }
                }
            }
        }
        // SAFETY: `ptr` came from `Box::into_raw`, the `Arc` strong count is 0,
        // and any matching entry in `STRING_SET` has been removed above.
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

struct WeakEntry {
    ptr: NonNull<str>,
    weak: Weak<InternedStr>,
}

// SAFETY: `WeakEntry` is only accessed while holding `STRING_SET`. Because
// `InternedStr::drop` locks `STRING_SET` and removes its entry before freeing
// `ptr`, every entry present in `STRING_SET` points to a valid immutable `str`.
unsafe impl Send for WeakEntry {}
unsafe impl Sync for WeakEntry {}

impl WeakEntry {
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: see `Send`/`Sync` invariant above; callers hold `STRING_SET`.
        unsafe { self.ptr.as_ref() }
    }
}

impl std::hash::Hash for WeakEntry {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialEq for WeakEntry {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for WeakEntry {}

impl Borrow<str> for WeakEntry {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

static STRING_SET: LazyLock<Mutex<FxHashSet<WeakEntry>>> =
    LazyLock::new(|| Mutex::new(FxHashSet::default()));

fn get_or_init_internalized_string(s: &str) -> Arc<InternedStr> {
    let mut set = STRING_SET.lock().unwrap();
    if let Some(entry) = set.get(s) {
        if let Some(arc) = entry.weak.upgrade() {
            return arc;
        }
        // The last strong reference just dropped on another thread whose
        // `InternedStr::drop` is waiting for `STRING_SET`. Replace the dead
        // entry; the dying thread will see `existing.ptr != self.ptr` and skip
        // removing our new entry.
        set.remove(s);
    }

    let boxed: Box<str> = Box::from(s);
    // SAFETY: `Box::into_raw` is always non-null.
    let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(boxed)) };
    let ans = Arc::new(InternedStr { ptr });
    let weak = Arc::downgrade(&ans);
    set.insert(WeakEntry { ptr, weak });
    ans
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_string_cache() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s1 = InternalString::from("hello");
        let s3 = InternalString::from("world");

        // Content should match
        assert_eq!("hello", s1.as_str());
        assert_eq!(s3.as_str(), "world");
    }

    #[cfg(all(miri, target_pointer_width = "32"))]
    #[test]
    fn miri_dynamic_string_does_not_read_uninitialized_tag_bytes_on_32_bit() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s = InternalString::from("long enough to use the dynamic representation");

        assert_eq!(s.as_str(), "long enough to use the dynamic representation");
    }

    #[test]
    fn test_long_string_cache() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let long_str1 = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua.";
        let long_str2 = "A very long string that contains lots of repeated characters: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        let s1 = InternalString::from(long_str1);
        let s2 = InternalString::from(long_str1);
        let s3 = InternalString::from(long_str2);

        // Same long strings should be equal
        assert_eq!(s1, s2);

        // Different long strings should be different
        assert_ne!(s1, s3);

        // Content should match exactly
        assert_eq!(s1.as_str(), long_str1);
        assert_eq!(s1.as_str(), long_str1);
        assert_eq!(s2.as_str(), long_str1);
        assert_eq!(s3.as_str(), long_str2);

        // Internal pointers should be same for equal strings
        assert!(std::ptr::eq(s1.as_str().as_ptr(), s2.as_str().as_ptr()));
        assert!(!std::ptr::eq(s1.as_str().as_ptr(), s3.as_str().as_ptr()));
    }

    #[test]
    fn test_long_string_cache_drop() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = "test_long_string_cache_drop_".repeat(3);
        {
            let set = STRING_SET.lock().unwrap();
            assert!(!set.contains(target.as_str()));
        }
        {
            let s1 = InternalString::from(target.as_str());
            let s2 = InternalString::from(target.as_str());
            assert!(std::ptr::eq(s1.as_str().as_ptr(), s2.as_str().as_ptr()));
            let set = STRING_SET.lock().unwrap();
            assert!(set.contains(target.as_str()));
        }
        let set = STRING_SET.lock().unwrap();
        assert!(!set.contains(target.as_str()));
    }

    #[test]
    fn concurrent_drop_does_not_leak_interned_strings() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = "concurrent_drop_leak_check_";
        let n = 4000usize;
        let strings: Vec<String> = (0..n).map(|i| format!("{prefix}{i}")).collect();
        let pair_a: Vec<InternalString> = strings
            .iter()
            .map(|s| InternalString::from(s.as_str()))
            .collect();
        let pair_b = pair_a.clone();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let b_ref = &barrier;
            scope.spawn(move || {
                b_ref.wait();
                for s in pair_b {
                    drop(s);
                }
            });
            b_ref.wait();
            for s in pair_a {
                drop(s);
            }
        });
        let leaked: Vec<&String> = {
            let set = STRING_SET.lock().unwrap();
            strings
                .iter()
                .filter(|s| set.contains(s.as_str()))
                .collect()
        };
        assert!(
            leaked.is_empty(),
            "leaked {} interned strings (first: {:?})",
            leaked.len(),
            leaked.first()
        );
    }
}
