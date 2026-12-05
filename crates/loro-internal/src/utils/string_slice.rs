use std::{fmt::Debug, ops::Deref};

use append_only_bytes::BytesSlice;
use generic_btree::rle::{HasLength, Mergeable, Sliceable, TryInsert};
use rle::Mergable;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    container::richtext::richtext_state::{unicode_to_utf8_index, utf16_to_utf8_index},
    delta::DeltaValue,
};

use super::utf16::{count_unicode_chars, count_utf16_len};

#[inline]
fn compute_event_len(bytes: &[u8]) -> u32 {
    let len = if cfg!(feature = "wasm") {
        count_utf16_len(bytes)
    } else {
        count_unicode_chars(bytes)
    };
    u32::try_from(len).expect("StringSlice event_len overflow")
}

#[inline]
fn event_to_byte_index(s: &str, event_len: u32, pos: usize) -> Option<usize> {
    if pos == 0 {
        return Some(0);
    }
    let byte_len = s.len();
    if event_len as usize == byte_len {
        return (pos <= byte_len).then_some(pos);
    }
    if cfg!(feature = "wasm") {
        utf16_to_utf8_index(s, pos)
    } else {
        unicode_to_utf8_index(s, pos)
    }
}

#[derive(Clone)]
pub struct StringSlice {
    bytes: Variant,
    event_len: u32,
}

impl PartialEq for StringSlice {
    fn eq(&self, other: &Self) -> bool {
        self.event_len == other.event_len && self.as_str() == other.as_str()
    }
}

impl Eq for StringSlice {}

#[derive(Clone, PartialEq, Eq)]
enum Variant {
    BytesSlice(BytesSlice),
    Owned(String),
}

impl From<String> for StringSlice {
    fn from(s: String) -> Self {
        let event_len = compute_event_len(s.as_bytes());
        Self::from_parts(Variant::Owned(s), event_len)
    }
}

impl From<BytesSlice> for StringSlice {
    fn from(s: BytesSlice) -> Self {
        Self::new(s)
    }
}

impl From<&str> for StringSlice {
    fn from(s: &str) -> Self {
        let event_len = compute_event_len(s.as_bytes());
        Self::from_parts(Variant::Owned(s.to_string()), event_len)
    }
}

impl Debug for StringSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StringSlice")
            .field("bytes", &self.as_str())
            .finish()
    }
}

impl StringSlice {
    #[inline]
    fn from_parts(bytes: Variant, event_len: u32) -> Self {
        let raw: &[u8] = match &bytes {
            Variant::BytesSlice(s) => s.deref(),
            Variant::Owned(s) => s.as_bytes(),
        };
        debug_assert_eq!(compute_event_len(raw), event_len);
        Self { bytes, event_len }
    }

    pub fn new(s: BytesSlice) -> Self {
        std::str::from_utf8(&s).unwrap();
        let event_len = compute_event_len(&s);
        Self::from_parts(Variant::BytesSlice(s), event_len)
    }

    #[inline]
    fn is_ascii_fast(&self) -> bool {
        self.event_len as usize == self.len_bytes()
    }

    #[inline]
    fn event_to_byte_index(&self, pos: usize) -> Option<usize> {
        event_to_byte_index(self.as_str(), self.event_len, pos)
    }

    pub fn as_str(&self) -> &str {
        match &self.bytes {
            // SAFETY: `bytes` is always valid utf8
            Variant::BytesSlice(s) => unsafe { std::str::from_utf8_unchecked(s) },
            Variant::Owned(s) => s,
        }
    }

    pub fn len_bytes(&self) -> usize {
        match &self.bytes {
            Variant::BytesSlice(s) => s.len(),
            Variant::Owned(s) => s.len(),
        }
    }

    fn bytes(&self) -> &[u8] {
        match &self.bytes {
            Variant::BytesSlice(s) => s.deref(),
            Variant::Owned(s) => s.as_bytes(),
        }
    }

    pub fn len_unicode(&self) -> usize {
        if cfg!(not(feature = "wasm")) || self.is_ascii_fast() {
            self.event_len as usize
        } else {
            count_unicode_chars(self.bytes())
        }
    }

    pub fn len_utf16(&self) -> usize {
        if cfg!(feature = "wasm") || self.is_ascii_fast() {
            self.event_len as usize
        } else {
            count_utf16_len(self.bytes())
        }
    }

    pub fn is_empty(&self) -> bool {
        self.event_len == 0
    }

    pub fn extend(&mut self, s: &str) {
        let added = compute_event_len(s.as_bytes());
        match &mut self.bytes {
            Variant::BytesSlice(_) => {
                *self = Self::from_parts(
                    Variant::Owned(format!("{}{}", self.as_str(), s)),
                    self.event_len + added,
                );
            }
            Variant::Owned(v) => {
                v.push_str(s);
                self.event_len += added;
            }
        }
    }
}

impl std::fmt::Display for StringSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for StringSlice {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(s.into())
    }
}

impl Serialize for StringSlice {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl DeltaValue for StringSlice {
    fn value_extend(&mut self, other: Self) -> Result<(), Self> {
        let other_len = other.event_len;
        match (&mut self.bytes, &other.bytes) {
            (Variant::BytesSlice(s), Variant::BytesSlice(o)) => match s.try_merge(o) {
                Ok(_) => {
                    self.event_len += other_len;
                    Ok(())
                }
                Err(_) => Err(other),
            },
            (Variant::Owned(s), _) => {
                s.push_str(other.as_str());
                self.event_len += other_len;
                Ok(())
            }
            _ => Err(other),
        }
    }

    fn take(&mut self, length: usize) -> Self {
        let right = self.split(length);
        std::mem::replace(self, right)
    }

    /// Unicode length of the string
    /// Utf16 length when in WASM
    #[inline]
    fn length(&self) -> usize {
        self.event_len as usize
    }
}

impl HasLength for StringSlice {
    #[inline]
    fn rle_len(&self) -> usize {
        self.event_len as usize
    }
}

impl TryInsert for StringSlice {
    fn try_insert(&mut self, pos: usize, elem: Self) -> Result<(), Self>
    where
        Self: Sized,
    {
        let byte_pos = match &self.bytes {
            Variant::BytesSlice(_) => return Err(elem),
            Variant::Owned(s) => {
                if s.capacity() < s.len() + elem.len_bytes() {
                    return Err(elem);
                }
                self.event_to_byte_index(pos).unwrap()
            }
        };
        if let Variant::Owned(s) = &mut self.bytes {
            s.insert_str(byte_pos, elem.as_str());
            self.event_len += elem.event_len;
            Ok(())
        } else {
            unreachable!()
        }
    }
}

impl Mergeable for StringSlice {
    fn can_merge(&self, rhs: &Self) -> bool {
        match (&self.bytes, &rhs.bytes) {
            (Variant::BytesSlice(a), Variant::BytesSlice(b)) => a.can_merge(b),
            (Variant::Owned(a), Variant::Owned(b)) => a.len() + b.len() <= a.capacity(),
            _ => false,
        }
    }

    fn merge_right(&mut self, rhs: &Self) {
        match (&mut self.bytes, &rhs.bytes) {
            (Variant::BytesSlice(a), Variant::BytesSlice(b)) => {
                a.merge(b, &());
                self.event_len += rhs.event_len;
            }
            (Variant::Owned(a), Variant::Owned(b)) => {
                a.push_str(b.as_str());
                self.event_len += rhs.event_len;
            }
            _ => {}
        }
    }

    fn merge_left(&mut self, left: &Self) {
        match (&mut self.bytes, &left.bytes) {
            (Variant::BytesSlice(a), Variant::BytesSlice(b)) => {
                let mut new = b.clone();
                new.merge(a, &());
                *a = new;
                self.event_len += left.event_len;
            }
            (Variant::Owned(a), Variant::Owned(b)) => {
                a.insert_str(0, b.as_str());
                self.event_len += left.event_len;
            }
            _ => {}
        }
    }
}

impl Sliceable for StringSlice {
    fn _slice(&self, range: std::ops::Range<usize>) -> Self {
        let new_event_len = u32::try_from(range.len()).expect("StringSlice event_len overflow");
        let byte_range = {
            let start = self.event_to_byte_index(range.start).unwrap();
            let end = self.event_to_byte_index(range.end).unwrap();
            start..end
        };

        let bytes = match &self.bytes {
            Variant::BytesSlice(s) => Variant::BytesSlice(s.slice_clone(byte_range)),
            Variant::Owned(s) => Variant::Owned(s[byte_range].to_string()),
        };

        Self::from_parts(bytes, new_event_len)
    }

    fn split(&mut self, pos: usize) -> Self {
        let byte_pos = self.event_to_byte_index(pos).unwrap();
        let pos_u32 = u32::try_from(pos).expect("StringSlice split pos overflow");
        let right_event_len = self.event_len - pos_u32;
        self.event_len = pos_u32;

        let bytes = match &mut self.bytes {
            Variant::BytesSlice(s) => {
                let other = s.slice_clone(byte_pos..);
                s.slice_(..byte_pos);
                Variant::BytesSlice(other)
            }
            Variant::Owned(s) => {
                let other = s.split_off(byte_pos);
                Variant::Owned(other)
            }
        };

        Self::from_parts(bytes, right_event_len)
    }
}

impl Default for StringSlice {
    fn default() -> Self {
        StringSlice {
            bytes: Variant::Owned(String::with_capacity(32)),
            event_len: 0,
        }
    }
}

impl loro_delta::delta_trait::DeltaValue for StringSlice {}
pub fn unicode_range_to_byte_range(s: &str, start: usize, end: usize) -> (usize, usize) {
    debug_assert!(start <= end);
    let start_unicode_index = start;
    let end_unicode_index = end;
    let mut current_utf8_index = 0;
    let mut start_byte = 0;
    let mut end_byte = s.len();
    for (current_unicode_index, c) in s.chars().enumerate() {
        if current_unicode_index == start_unicode_index {
            start_byte = current_utf8_index;
        }

        if current_unicode_index == end_unicode_index {
            end_byte = current_utf8_index;
            break;
        }

        current_utf8_index += c.len_utf8();
    }

    (start_byte, end_byte)
}

#[cfg(test)]
mod tests {
    use append_only_bytes::AppendOnlyBytes;
    use generic_btree::rle::{HasLength, Mergeable, Sliceable, TryInsert};

    use crate::delta::DeltaValue;

    use super::*;

    #[test]
    fn owned_slice_lengths_and_unicode_boundaries_use_logical_char_indices() {
        let mut slice = StringSlice::from("aé😀b");
        assert_eq!(slice.as_str(), "aé😀b");
        assert_eq!(slice.len_bytes(), 8);
        assert_eq!(slice.len_unicode(), 4);
        assert_eq!(slice.len_utf16(), 5);
        let event_len = if cfg!(feature = "wasm") { 5 } else { 4 };
        assert_eq!(slice.length(), event_len);
        assert_eq!(slice.rle_len(), event_len);

        let middle_range = if cfg!(feature = "wasm") { 1..4 } else { 1..3 };
        let middle = slice._slice(middle_range);
        assert_eq!(middle.as_str(), "é😀");

        let right = slice.split(2);
        assert_eq!(slice.as_str(), "aé");
        assert_eq!(right.as_str(), "😀b");

        let prefix = slice.take(1);
        assert_eq!(prefix.as_str(), "a");
        assert_eq!(slice.as_str(), "é");
    }

    #[test]
    fn owned_slice_insert_and_merge_respect_capacity_contracts() {
        let mut backing = String::with_capacity(16);
        backing.push_str("a😀");
        let mut slice = StringSlice::from(backing);
        slice.try_insert(1, StringSlice::from("é")).unwrap();
        assert_eq!(slice.as_str(), "aé😀");

        let mut tight = StringSlice::from(String::from("ab"));
        let rejected = tight.try_insert(1, StringSlice::from("c")).unwrap_err();
        assert_eq!(tight.as_str(), "ab");
        assert_eq!(rejected.as_str(), "c");

        let mut left_text = String::with_capacity(8);
        left_text.push_str("ab");
        let mut left = StringSlice::from(left_text);
        let right = StringSlice::from("cd");
        assert!(left.can_merge(&right));
        left.merge_right(&right);
        assert_eq!(left.as_str(), "abcd");

        let mut suffix = StringSlice::from("cd");
        suffix.merge_left(&StringSlice::from("ab"));
        assert_eq!(suffix.as_str(), "abcd");
    }

    #[test]
    fn bytes_slice_variant_keeps_append_only_slice_semantics() {
        let mut bytes = AppendOnlyBytes::new();
        bytes.push_str("left");
        let left_bytes = bytes.slice(..);
        bytes.push_str("right");
        let right_bytes = bytes.slice(4..);

        let mut left = StringSlice::from(left_bytes.clone());
        let right = StringSlice::from(right_bytes.clone());
        assert_eq!(left.as_str(), "left");
        assert_eq!(right.as_str(), "right");
        assert!(left.can_merge(&right));
        left.value_extend(right).unwrap();
        assert_eq!(left.as_str(), "leftright");

        let mut whole = StringSlice::from(bytes.slice(..));
        let tail = whole.split(4);
        assert_eq!(whole.as_str(), "left");
        assert_eq!(tail.as_str(), "right");
        assert_eq!(
            StringSlice::from(bytes.slice(..))._slice(1..5).as_str(),
            "eftr"
        );

        let mut converted_to_owned = StringSlice::from(left_bytes);
        converted_to_owned.extend("!");
        assert_eq!(converted_to_owned.as_str(), "left!");

        let mut byte_slice = StringSlice::from(right_bytes);
        let rejected = byte_slice
            .try_insert(1, StringSlice::from("!"))
            .unwrap_err();
        assert_eq!(byte_slice.as_str(), "right");
        assert_eq!(rejected.as_str(), "!");
    }

    #[test]
    fn serde_display_default_and_range_conversion_are_string_like() {
        let empty = StringSlice::default();
        assert!(empty.is_empty());

        let slice = StringSlice::from("aé😀b");
        assert_eq!(slice.to_string(), "aé😀b");
        assert_eq!(format!("{slice:?}"), r#"StringSlice { bytes: "aé😀b" }"#);

        let encoded = serde_json::to_string(&slice).unwrap();
        assert_eq!(encoded, r#""aé😀b""#);
        let decoded: StringSlice = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, slice);

        let (start, end) = unicode_range_to_byte_range("aé😀b", 1, 3);
        assert_eq!(&"aé😀b"[start..end], "é😀");
        assert_eq!(unicode_range_to_byte_range("aé😀b", 2, 4), (3, 8));
    }

    fn assert_lengths_consistent(slice: &StringSlice) {
        let s = slice.as_str();
        let expected_unicode = s.chars().count();
        let expected_utf16 = s.encode_utf16().count();
        let expected_event = if cfg!(feature = "wasm") {
            expected_utf16
        } else {
            expected_unicode
        };
        assert_eq!(slice.len_bytes(), s.len(), "bytes mismatch for {s:?}");
        assert_eq!(
            slice.len_unicode(),
            expected_unicode,
            "unicode len mismatch for {s:?}"
        );
        assert_eq!(
            slice.len_utf16(),
            expected_utf16,
            "utf16 len mismatch for {s:?}"
        );
        assert_eq!(
            slice.rle_len(),
            expected_event,
            "rle_len mismatch for {s:?}"
        );
        assert_eq!(
            slice.length(),
            expected_event,
            "DeltaValue::length mismatch for {s:?}"
        );
    }

    #[test]
    fn rle_len_stays_in_sync_across_all_mutations() {
        for seed in ["abcdef", "aé😀b"] {
            let mut slice = StringSlice::from(seed);
            assert_lengths_consistent(&slice);

            slice.extend("é😀z");
            assert_lengths_consistent(&slice);

            let sub = slice._slice(1..slice.rle_len() - 1);
            assert_lengths_consistent(&sub);

            let right = slice.split(2);
            assert_lengths_consistent(&slice);
            assert_lengths_consistent(&right);

            let mut cap = String::with_capacity(64);
            cap.push_str(slice.as_str());
            let mut owned = StringSlice::from(cap);
            assert_lengths_consistent(&owned);
            owned.try_insert(1, StringSlice::from("x😀")).unwrap();
            assert_lengths_consistent(&owned);
            owned.merge_right(&right);
            assert_lengths_consistent(&owned);

            let taken = owned.take(2);
            assert_lengths_consistent(&taken);
            assert_lengths_consistent(&owned);

            owned.merge_left(&taken);
            assert_lengths_consistent(&owned);

            let mut bytes = AppendOnlyBytes::new();
            bytes.push_str(seed);
            let a = bytes.slice(..);
            let b_start = bytes.len();
            bytes.push_str("é😀z");
            let b = bytes.slice(b_start..);
            let mut contiguous = StringSlice::from(a);
            assert_lengths_consistent(&contiguous);
            contiguous.value_extend(StringSlice::from(b)).unwrap();
            assert_lengths_consistent(&contiguous);
            let tail = contiguous.split(2);
            assert_lengths_consistent(&contiguous);
            assert_lengths_consistent(&tail);
        }
    }
}
