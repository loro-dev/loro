use crate::FxHashMap;
use serde::{Deserialize, Serialize};
use std::slice;
use std::sync::LazyLock;
use std::{
    fmt::Display,
    num::NonZeroU64,
    ops::Deref,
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
            InternalStringData::Dynamic(dynamic) => &dynamic.0,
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

// The key owns the immutable bytes, but only live strings own the wrapper.
// This lets Arc serialize the final drop without a racy strong-count check.
struct InternedStr(Arc<str>);

static STRING_SET: LazyLock<Mutex<FxHashMap<Arc<str>, Weak<InternedStr>>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

impl Drop for InternedStr {
    fn drop(&mut self) {
        let mut set = STRING_SET.lock().unwrap_or_else(|e| e.into_inner());
        // A concurrent lookup can replace our dead weak entry before we get the lock.
        if let std::collections::hash_map::Entry::Occupied(entry) = set.entry(self.0.clone()) {
            if std::ptr::eq(entry.get().as_ptr(), self) {
                entry.remove();
                if set.capacity() > 128 && set.len() * 4 < set.capacity() {
                    set.shrink_to_fit();
                }
            }
        }
    }
}

fn get_or_init_internalized_string(s: &str) -> Arc<InternedStr> {
    let mut set = STRING_SET.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((key, entry)) = set.get_key_value(s) {
        if let Some(live) = entry.upgrade() {
            return live;
        }
        // Reuse the bytes if the previous wrapper is waiting to run its destructor.
        let key = key.clone();
        let value = Arc::new(InternedStr(key.clone()));
        set.insert(key, Arc::downgrade(&value));
        return value;
    }
    let key: Arc<str> = Arc::from(s);
    let value = Arc::new(InternedStr(key.clone()));
    set.insert(key, Arc::downgrade(&value));
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_string_cache() {
        let s1 = InternalString::from("hello");
        let s3 = InternalString::from("world");

        // Content should match
        assert_eq!("hello", s1.as_str());
        assert_eq!(s3.as_str(), "world");
    }

    #[cfg(all(miri, target_pointer_width = "32"))]
    #[test]
    fn miri_dynamic_string_does_not_read_uninitialized_tag_bytes_on_32_bit() {
        let s = InternalString::from("long enough to use the dynamic representation");

        assert_eq!(s.as_str(), "long enough to use the dynamic representation");
    }

    #[test]
    fn test_long_string_cache() {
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
        let target = "test_long_string_cache_drop_".repeat(3);
        {
            let set = STRING_SET.lock().unwrap();
            assert!(!set.contains_key(target.as_str()));
        }
        {
            let s1 = InternalString::from(target.as_str());
            let s2 = InternalString::from(target.as_str());
            assert!(std::ptr::eq(s1.as_str().as_ptr(), s2.as_str().as_ptr()));
            let set = STRING_SET.lock().unwrap();
            assert!(set.contains_key(target.as_str()));
        }
        let set = STRING_SET.lock().unwrap();
        assert!(!set.contains_key(target.as_str()));
    }

    #[test]
    fn concurrent_reintern_preserves_the_live_entry() {
        let key = "concurrent_reintern_preserves_the_live_entry";
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        let first = get_or_init_internalized_string(key);
                        let second = get_or_init_internalized_string(key);
                        assert!(Arc::ptr_eq(&first, &second));
                    }
                });
            }
        });
        assert!(!STRING_SET.lock().unwrap().contains_key(key));
    }

    #[test]
    fn concurrent_drop_does_not_leak_interned_strings() {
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
                .filter(|s| set.contains_key(s.as_str()))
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
