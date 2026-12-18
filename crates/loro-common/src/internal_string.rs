use crate::{shrink_map_if_sparse, FxHashMap, HashMapEntry};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::{
    fmt::Display,
    ops::Deref,
    sync::{Arc, Mutex, Weak},
};

#[derive(Clone)]
pub struct InternalString {
    data: InternalStringData,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum InlineLen {
    L0 = 1,
    L1 = 2,
    L2 = 3,
    L3 = 4,
    L4 = 5,
    L5 = 6,
    L6 = 7,
    L7 = 8,
}

#[derive(Clone, Copy)]
struct InlineStr {
    // Encodes `len + 1` in `1..=8`, leaving `0` and `9..=255` as niches so both
    // `InternalString` and `Option<InternalString>` share the same compact layout
    // (8B on 32-bit targets, 16B on 64-bit targets).
    len_plus_one: InlineLen,
    buf: [u8; 7],
}

impl InlineStr {
    const MAX_LEN: usize = 7;

    const fn empty() -> Self {
        Self {
            len_plus_one: InlineLen::L0,
            buf: [0; Self::MAX_LEN],
        }
    }

    #[inline]
    fn try_from_str(s: &str) -> Option<Self> {
        let len_plus_one = match s.len() {
            0 => InlineLen::L0,
            1 => InlineLen::L1,
            2 => InlineLen::L2,
            3 => InlineLen::L3,
            4 => InlineLen::L4,
            5 => InlineLen::L5,
            6 => InlineLen::L6,
            7 => InlineLen::L7,
            _ => return None,
        };
        let mut buf = [0u8; Self::MAX_LEN];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        Some(Self { len_plus_one, buf })
    }

    #[inline]
    fn len(&self) -> usize {
        (self.len_plus_one as u8 - 1) as usize
    }

    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: `InlineStr` is private to this module and is only constructed by
        // `Self::empty()` (`len == 0`) or `Self::try_from_str(s)` (`s` is valid UTF-8
        // of length `len <= 7` copied into `buf[..len]`). Neither field is mutated
        // afterwards, so `self.len() <= self.buf.len()` and `&self.buf[..self.len()]`
        // is valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len()]) }
    }
}

#[derive(Clone)]
enum InternalStringData {
    Inline(InlineStr),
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
        Self {
            data: InternalStringData::Inline(InlineStr::empty()),
        }
    }
}

impl InternalString {
    pub fn as_str(&self) -> &str {
        match &self.data {
            InternalStringData::Inline(inline) => inline.as_str(),
            InternalStringData::Dynamic(dynamic) => &dynamic.0,
        }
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
        if let Some(inline) = InlineStr::try_from_str(s) {
            Self {
                data: InternalStringData::Inline(inline),
            }
        } else {
            Self {
                data: InternalStringData::Dynamic(get_or_init_internalized_string(s)),
            }
        }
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
        // Non-ABA invariant: while `InternedStr::drop(&mut self)` is executing, `Arc`
        // still holds its implicit weak reference to `self`'s `ArcInner` allocation, so
        // the allocator cannot free or reuse `self`'s address until after `drop` returns.
        // Therefore `std::ptr::eq(entry.get().as_ptr(), self)` is true if and only if
        // the map still points to this exact dying `InternedStr` instance.
        if let HashMapEntry::Occupied(entry) = set.entry(self.0.clone()) {
            if std::ptr::eq(entry.get().as_ptr(), self) {
                entry.remove();
                shrink_map_if_sparse(&mut set, 128);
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
    fn test_inline_boundaries_and_utf8() {
        let def = InternalString::default();
        assert_eq!(def.as_str(), "");
        assert_eq!(def, InternalString::from(""));

        // Cover every inline byte length 0..=7 plus the 8-byte dynamic boundary,
        // including multi-byte UTF-8 sequences.
        let cases = [
            "", "a", "ab", "abc", "abcd", "abcde", "abcdef", "abcdefg", "abcdefgh",
            "é",     // 2 bytes
            "中",    // 3 bytes
            "🦀",    // 4 bytes
            "中🦀",  // 7 bytes (inline max)
            "中🦀!", // 8 bytes (dynamic min)
            "αβγ",   // 6 bytes
            "αβγ!",  // 7 bytes
            "αβγ!!", // 8 bytes
        ];
        for &s in &cases {
            let a = InternalString::from(s);
            let b = a.clone();
            assert_eq!(a.as_str(), s);
            assert_eq!(&*b, s);
            assert_eq!(a, b);
            assert_eq!(String::from(&a), s);
            assert_eq!(format!("{a}"), s);
            if s.len() <= 7 {
                assert!(matches!(a.data, InternalStringData::Inline(_)));
            } else {
                assert!(matches!(a.data, InternalStringData::Dynamic(_)));
            }
        }
    }

    #[test]
    fn option_internal_string_uses_niche() {
        assert_eq!(
            std::mem::size_of::<Option<InternalString>>(),
            std::mem::size_of::<InternalString>()
        );
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<InternalString>(), 8);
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
        {
            let set = STRING_SET.lock().unwrap();
            assert!(!set.contains_key(target.as_str()));
        }
        // Re-interning the same string after full eviction works cleanly.
        let s3 = InternalString::from(target.as_str());
        assert_eq!(s3.as_str(), target.as_str());
        drop(s3);
        assert!(!STRING_SET.lock().unwrap().contains_key(target.as_str()));
    }

    #[test]
    fn concurrent_reintern_preserves_the_live_entry() {
        let key = "concurrent_reintern_preserves_the_live_entry";
        let rounds = if cfg!(miri) { 16 } else { 500 };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..rounds {
                        let first = get_or_init_internalized_string(key);
                        let second = get_or_init_internalized_string(key);
                        assert!(Arc::ptr_eq(&first, &second));
                        assert_eq!(&*first.0, key);
                    }
                });
            }
        });
        assert!(!STRING_SET.lock().unwrap().contains_key(key));
    }

    #[test]
    fn concurrent_drop_does_not_leak_interned_strings() {
        let prefix = "concurrent_drop_leak_check_";
        let n = if cfg!(miri) { 32 } else { 4000usize };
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
