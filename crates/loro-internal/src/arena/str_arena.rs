use std::ops::{Bound, RangeBounds};

use append_only_bytes::{AppendOnlyBytes, BytesSlice};

use crate::container::richtext::richtext_state::unicode_to_utf8_index;
const INDEX_INTERVAL: u32 = 128;
const OP_TAIL_BYTES: usize = 128 * 1024;

#[derive(Default, Debug, Clone)]
pub(crate) struct StrArena {
    bytes: AppendOnlyBytes,
    // Owning op slices do not need an ever-growing document-wide string index.
    op_tail: AppendOnlyBytes,
    op_transaction: Option<loro_common::ID>,
    unicode_indexes: Vec<Index>,
    len: Index,
}

#[derive(Debug, Clone)]
pub(crate) struct StrArenaCheckpoint {
    bytes_len: usize,
    unicode_indexes_len: usize,
    len: Index,
}

#[derive(Debug, Default, Clone, Copy)]
struct Index {
    bytes: u32,
    utf16: u32,
    unicode: u32,
}

impl StrArenaCheckpoint {
    pub(super) fn bytes_len(&self) -> usize {
        self.bytes_len
    }
}

impl StrArena {
    pub(super) fn bytes_len(&self) -> usize {
        self.bytes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len.bytes == 0
    }

    #[inline]
    #[allow(dead_code)]
    pub fn len_bytes(&self) -> usize {
        self.len.bytes as usize
    }

    #[inline]
    pub fn len_utf16(&self) -> usize {
        self.len.utf16 as usize
    }

    #[inline]
    pub fn len_unicode(&self) -> usize {
        self.len.unicode as usize
    }

    pub(super) fn storage_bytes(&self) -> usize {
        self.bytes_len().saturating_add(self.op_tail.len())
    }
    fn reset_op_tail(&mut self) {
        self.op_tail = AppendOnlyBytes::new();
        self.op_transaction = None;
    }

    // Outstanding slices keep a sealed slab alive. Discarding the writable
    // handle never invalidates a committed operation, an undo step or an event.
    // Returns `(slice, oversized)` where `oversized` reports whether `op_tail`
    // has reached `OP_TAIL_BYTES` and should be released at transaction end.
    pub(super) fn alloc_op(&mut self, text: &str, start_id: loro_common::ID) -> (BytesSlice, bool) {
        // Only roll the slab at a transaction boundary. Leave room for a
        // burst of adjacent writes: growing an AppendOnlyBytes changes its
        // backing allocation and splits otherwise mergeable event inserts.
        // Small documents continue to use its ordinary geometric growth.
        if self.op_transaction != Some(start_id) {
            self.op_transaction = Some(start_id);
            const HEADROOM: usize = 4096;
            if !self.op_tail.is_empty()
                && self.op_tail.len().saturating_add(text.len().max(HEADROOM)) > OP_TAIL_BYTES
            {
                self.op_tail = AppendOnlyBytes::with_capacity(OP_TAIL_BYTES.max(text.len()));
            }
        }
        let start = self.op_tail.len();
        self.op_tail.push_str(text);
        let oversized = self.op_tail.len() >= OP_TAIL_BYTES;
        (self.op_tail.slice(start..), oversized)
    }

    pub(super) fn finish_large_transaction(&mut self) {
        if self.op_tail.len() >= OP_TAIL_BYTES {
            self.reset_op_tail();
        }
    }

    pub fn alloc(&mut self, input: &str) {
        if input.is_ascii() {
            // The char loop saves a chunk when `byte_index - last > 128`, so an
            // ASCII chunk is 129 bytes and the tail is whatever remains.
            let mut last = 0;
            while last < input.len() {
                let end = if input.len() - last > INDEX_INTERVAL as usize + 1 {
                    last + INDEX_INTERVAL as usize + 1
                } else {
                    input.len()
                };
                let n = (end - last) as u32;
                self._alloc(&input[last..end], n, n as i32);
                last = end;
            }
            return;
        }
        let mut utf16 = 0;
        let mut unicode_len = 0;
        let mut last_save_index = 0;
        for (byte_index, c) in input.char_indices() {
            let byte_index = byte_index + c.len_utf8();
            utf16 += c.len_utf16() as u32;
            unicode_len += 1;
            if byte_index - last_save_index > INDEX_INTERVAL as usize {
                self._alloc(&input[last_save_index..byte_index], utf16, unicode_len);
                last_save_index = byte_index;
                utf16 = 0;
                unicode_len = 0;
            }
        }

        if last_save_index != input.len() {
            self._alloc(&input[last_save_index..], utf16, unicode_len);
        }
    }

    fn _alloc(&mut self, input: &str, utf16: u32, unicode_len: i32) {
        let s = input;
        self.len.bytes += s.len() as u32;
        self.len.utf16 += utf16;
        self.len.unicode += unicode_len as u32;
        self.bytes.push_str(s);
        let cur_len = self.len;

        let index = &mut self.unicode_indexes;
        if index.is_empty() {
            index.push(Index {
                bytes: 0,
                utf16: 0,
                unicode: 0,
            });
        }

        let last = index.last().unwrap();
        if cur_len.bytes - last.bytes > INDEX_INTERVAL {
            self.unicode_indexes.push(cur_len);
        }
    }

    #[inline]
    pub fn slice_by_unicode(&mut self, range: impl RangeBounds<usize>) -> BytesSlice {
        let (start, end) = self.unicode_range_to_utf8_range(range);
        self.bytes.slice(start..end)
    }

    fn unicode_range_to_utf8_range(&mut self, range: impl RangeBounds<usize>) -> (usize, usize) {
        if self.is_empty() {
            return (0, 0);
        }

        let start = match range.start_bound() {
            Bound::Included(&i) => {
                unicode_to_byte_index(&self.unicode_indexes, i as u32, &self.bytes)
            }
            Bound::Excluded(&_i) => unreachable!(),
            Bound::Unbounded => 0,
        };

        let end = match range.end_bound() {
            Bound::Included(&i) => {
                unicode_to_byte_index(&self.unicode_indexes, i as u32 + 1, &self.bytes)
            }
            Bound::Excluded(&i) => {
                unicode_to_byte_index(&self.unicode_indexes, i as u32, &self.bytes)
            }
            Bound::Unbounded => self.len.bytes as usize,
        };

        (start, end)
    }

    #[inline]
    pub fn slice_bytes(&self, range: impl RangeBounds<usize>) -> BytesSlice {
        self.bytes.slice(range)
    }

    #[inline]
    pub(crate) fn checkpoint(&self) -> StrArenaCheckpoint {
        StrArenaCheckpoint {
            bytes_len: self.bytes.len(),
            unicode_indexes_len: self.unicode_indexes.len(),
            len: self.len,
        }
    }

    pub(crate) fn rollback(&mut self, checkpoint: StrArenaCheckpoint) {
        self.reset_op_tail();
        if checkpoint.bytes_len == 0 {
            *self = Self::default();
            return;
        }

        if checkpoint.bytes_len < self.bytes.len() {
            let mut bytes = AppendOnlyBytes::with_capacity(checkpoint.bytes_len);
            bytes.push_slice(&self.bytes[..checkpoint.bytes_len]);
            self.bytes = bytes;
        }
        self.unicode_indexes
            .truncate(checkpoint.unicode_indexes_len);
        self.len = checkpoint.len;
    }

    pub(crate) fn shrink_spare_capacity(&mut self) {
        let len = self.bytes.len();
        if self.bytes.capacity() > len {
            if len == 0 {
                self.bytes = AppendOnlyBytes::new();
            } else {
                let mut shrunk = AppendOnlyBytes::with_capacity(len);
                shrunk.push_slice(&self.bytes[..len]);
                self.bytes = shrunk;
            }
        }
        self.reset_op_tail();
        self.unicode_indexes.shrink_to_fit();
    }
}

fn unicode_to_byte_index(index: &[Index], unicode_index: u32, bytes: &AppendOnlyBytes) -> usize {
    let i = match index.binary_search_by_key(&unicode_index, |x| x.unicode) {
        Ok(i) => i,
        Err(i) => i - 1,
    };

    let index = index[i];
    if index.unicode == unicode_index {
        return index.bytes as usize;
    }

    // SAFETY: we know that the index must be valid, because we record and calculate the valid index
    let s = unsafe { std::str::from_utf8_unchecked(&bytes[index.bytes as usize..]) };
    unicode_to_utf8_index(s, (unicode_index - index.unicode) as usize).unwrap()
        + index.bytes as usize
}

#[cfg(test)]
mod test {
    use std::ops::Deref;

    use super::*;

    #[test]
    fn test() {
        let mut arena = StrArena::default();
        arena.alloc("Hello");
        let slice = arena.slice_by_unicode(0..5);
        assert_eq!(slice.deref(), b"Hello");
        arena.alloc("World");
        let slice = arena.slice_by_unicode(5..10);
        assert_eq!(slice.deref(), b"World");
    }

    #[test]
    fn parse_unicode_correctly() {
        let mut arena = StrArena::default();
        arena.alloc("Hello");
        arena.alloc("World");
        arena.alloc("你好");
        arena.alloc("世界");
        let slice = arena.slice_by_unicode(0..4);
        assert_eq!(slice.deref(), b"Hell");

        let slice = arena.slice_by_unicode(4..8);
        assert_eq!(slice.deref(), b"oWor");

        let slice = arena.slice_by_unicode(8..10);
        assert_eq!(slice.deref(), b"ld");

        let slice = arena.slice_by_unicode(10..12);
        assert_eq!(slice.deref(), "你好".as_bytes());

        let slice = arena.slice_by_unicode(12..14);
        assert_eq!(slice.deref(), "世界".as_bytes());
    }

    #[test]
    fn slice_long_unicode_correctly() {
        let mut arena = StrArena::default();
        let src = "一二34567八九零";
        for s in std::iter::repeat_n(src, 100) {
            arena.alloc(s);
        }

        let slice = arena.slice_by_unicode(110..120);
        assert_eq!(slice.deref(), src.as_bytes());
        let slice = arena.slice_by_unicode(111..121);
        assert_eq!(slice.deref(), "二34567八九零一".as_bytes());
    }

    #[test]
    fn crossing_op_buffer_limit_keeps_adjacent_inserts_mergeable() {
        use loro_common::ID;
        let mut arena = StrArena::default();
        let (prefix, prefix_oversized) =
            arena.alloc_op(&"x".repeat(super::OP_TAIL_BYTES - 4), ID::new(11, 0));
        assert!(!prefix_oversized);
        let start = ID::new(12, 0);
        let (a, _) = arena.alloc_op("中", start);
        let (b, _) = arena.alloc_op("🦊", start);
        assert!(a.can_merge(&b));
        let (next, _) = arena.alloc_op("!", ID::new(12, 2));
        assert!(!prefix.can_merge(&a));
        assert_eq!(next.as_ref(), b"!");
        assert_eq!(arena.storage_bytes(), 8);
        assert_eq!(prefix.len(), super::OP_TAIL_BYTES - 4);
        assert_eq!(a.as_ref(), "中".as_bytes());
        assert_eq!(b.as_ref(), "🦊".as_bytes());
        let (big, big_oversized) =
            arena.alloc_op(&"z".repeat(super::OP_TAIL_BYTES), ID::new(12, 3));
        assert!(big_oversized);
        arena.finish_large_transaction();
        assert_eq!(arena.storage_bytes(), 0);
        assert_eq!(big.len(), super::OP_TAIL_BYTES);
        let (small, _) = arena.alloc_op("retained", ID::new(12, 4));
        arena.shrink_spare_capacity();
        assert_eq!(arena.storage_bytes(), 0);
        assert_eq!(small.as_ref(), b"retained");
    }

    #[test]
    fn rollback_truncates_bytes_without_losing_prefix() {
        let mut arena = StrArena::default();
        arena.alloc("hello");
        let checkpoint = arena.checkpoint();
        arena.alloc(" transient");
        arena.rollback(checkpoint);
        arena.alloc("!");

        let slice = arena.slice_by_unicode(..);
        assert_eq!(slice.deref(), b"hello!");
    }

    #[test]
    fn shrink_spare_capacity_preserves_contiguous_slices() {
        let mut arena = StrArena::default();
        arena.alloc("Hello");
        let checkpoint = arena.checkpoint();
        arena.alloc(&"X".repeat(4096));
        arena.rollback(checkpoint);
        arena.shrink_spare_capacity();
        arena.alloc("World");

        assert_eq!(arena.slice_by_unicode(0..5).deref(), b"Hello");
        assert_eq!(arena.slice_by_unicode(4..8).deref(), b"oWor");
        assert_eq!(arena.slice_by_unicode(..).deref(), b"HelloWorld");
    }
}
