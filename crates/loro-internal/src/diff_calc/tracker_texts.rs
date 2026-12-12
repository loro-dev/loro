use std::{cell::Cell, ops::Range};

use append_only_bytes::BytesSlice;

use crate::{
    container::richtext::{richtext_state::unicode_to_utf8_index, RichtextChunk},
    utils::string_slice::unicode_range_to_byte_range,
};

/// Non-ASCII op text is cut into pieces of at most this many bytes, so that
/// finding a unicode offset inside a piece scans at most this many bytes.
const MAX_PIECE_BYTES: usize = 256;

pub(super) trait SlicePiece: Clone {
    fn slice_sub(&self, piece_len: usize, from: usize, to: usize) -> Self;
    fn try_merge_adjacent(&mut self, next: &Self) -> bool;
    fn estimated_piece_bytes(&self) -> usize;
}

/// Indexed table of op slices backing a sequence tracker's text or list chunks.
/// Reset with its tracker; see `context/text-arena-growth.md`.
#[derive(Debug)]
pub(super) struct IndexedSliceTable<P> {
    pub(super) starts: Vec<u32>,
    pub(super) slices: Vec<P>,
    pub(super) len: u32,
    hint: Cell<usize>,
}

impl<P> Default for IndexedSliceTable<P> {
    fn default() -> Self {
        Self {
            starts: Vec::new(),
            slices: Vec::new(),
            len: 0,
            hint: Cell::new(0),
        }
    }
}

impl<P: SlicePiece> IndexedSliceTable<P> {
    pub fn clear(&mut self) {
        self.starts.clear();
        self.slices.clear();
        self.len = 0;
        self.hint.set(0);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub(super) fn reserve_range(&self, add_len: u32, err_msg: &str) -> Range<u32> {
        let start = self.len;
        let end = start
            .checked_add(add_len)
            .filter(|&end| end < RichtextChunk::MOVE_ANCHOR)
            .expect(err_msg);
        start..end
    }

    #[inline]
    fn entry_end(&self, i: usize) -> u32 {
        self.starts.get(i + 1).copied().unwrap_or(self.len)
    }

    fn find(&self, pos: u32) -> usize {
        let hint = self.hint.get();
        for i in [hint, hint + 1] {
            if i < self.starts.len() && self.starts[i] <= pos && pos < self.entry_end(i) {
                return i;
            }
        }
        self.starts.partition_point(|start| *start <= pos) - 1
    }

    /// Calls `f(offset, slice)` for the entries in `range`, merging adjacent
    /// slices from the same backing buffer.
    pub fn for_each_slice(&self, range: Range<u32>, mut f: impl FnMut(usize, P)) {
        assert!(range.end <= self.len, "{range:?} is out of {}", self.len);
        if range.start >= range.end {
            return;
        }
        let mut i = self.find(range.start);
        let mut pending: Option<(usize, P)> = None;
        let mut cur = range.start;
        loop {
            let piece_start = self.starts[i];
            let piece_end = self.entry_end(i);
            let piece_len = (piece_end - piece_start) as usize;
            let from = (cur - piece_start) as usize;
            let to = (range.end.min(piece_end) - piece_start) as usize;
            let slice = if from == 0 && to == piece_len {
                self.slices[i].clone()
            } else {
                self.slices[i].slice_sub(piece_len, from, to)
            };
            let offset = (cur - range.start) as usize;
            if !pending
                .as_mut()
                .is_some_and(|(_, prev)| prev.try_merge_adjacent(&slice))
            {
                if let Some((off, prev)) = pending.replace((offset, slice)) {
                    f(off, prev);
                }
            }
            cur = piece_start + to as u32;
            if cur >= range.end {
                break;
            }
            i += 1;
        }
        self.hint.set(i);
        if let Some((off, prev)) = pending {
            f(off, prev);
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        (self.starts.capacity() * std::mem::size_of::<u32>())
            .saturating_add(self.slices.capacity() * std::mem::size_of::<P>())
            .saturating_add(
                self.slices
                    .iter()
                    .map(SlicePiece::estimated_piece_bytes)
                    .sum(),
            )
    }
}

impl SlicePiece for BytesSlice {
    fn slice_sub(&self, piece_len: usize, from: usize, to: usize) -> Self {
        let (from, to) = if self.len() == piece_len {
            (from, to)
        } else {
            unicode_range_to_byte_range(as_str(self), from, to)
        };
        self.slice_clone(from..to)
    }

    fn try_merge_adjacent(&mut self, next: &Self) -> bool {
        self.can_merge(next) && {
            self.try_merge(next).unwrap();
            true
        }
    }

    fn estimated_piece_bytes(&self) -> usize {
        self.len()
    }
}

/// The text of the ops applied to a rich-text tracker.
pub(super) type TrackerTexts = IndexedSliceTable<BytesSlice>;

impl TrackerTexts {
    /// Records the chars of `text` (`unicode_len` of them) after the first `skip`.
    pub fn push_from(&mut self, text: &BytesSlice, unicode_len: u32, skip: usize) -> Range<u32> {
        if skip == 0 {
            return self.push(text, unicode_len);
        }
        let byte = if text.len() == unicode_len as usize {
            skip
        } else {
            unicode_to_utf8_index(as_str(text), skip).expect("skip is within the op text")
        };
        self.push(&text.slice_clone(byte..), unicode_len - skip as u32)
    }

    /// Records the `unicode_len` chars of `text` and returns their range.
    pub fn push(&mut self, text: &BytesSlice, unicode_len: u32) -> Range<u32> {
        let range = self.reserve_range(
            unicode_len,
            "rich-text tracker text exceeds the u32 index space",
        );
        if unicode_len == 0 {
            return range;
        }
        if text.len() == unicode_len as usize || text.len() <= MAX_PIECE_BYTES {
            self.starts.push(range.start);
            self.slices.push(text.clone());
        } else {
            let (mut piece_byte, mut piece_unicode, mut unicode) = (0, range.start, range.start);
            for (byte, _) in as_str(text).char_indices() {
                if byte - piece_byte >= MAX_PIECE_BYTES {
                    self.starts.push(piece_unicode);
                    self.slices.push(text.slice_clone(piece_byte..byte));
                    piece_byte = byte;
                    piece_unicode = unicode;
                }
                unicode += 1;
            }
            assert_eq!(unicode, range.end, "op unicode_len does not match its text");
            self.starts.push(piece_unicode);
            self.slices.push(text.slice_clone(piece_byte..));
        }
        self.len = range.end;
        range
    }
}

fn as_str(text: &BytesSlice) -> &str {
    // SAFETY: text op content is valid UTF-8; it was decoded or created as `str`
    unsafe { std::str::from_utf8_unchecked(text) }
}

#[cfg(test)]
mod test {
    use super::*;

    fn collect(texts: &TrackerTexts, range: Range<u32>) -> Vec<(usize, String)> {
        let mut ans = Vec::new();
        texts.for_each_slice(range, |offset, s| {
            ans.push((offset, as_str(&s).to_string()));
        });
        ans
    }

    #[test]
    fn slices_across_ops_and_pieces() {
        let mut texts = TrackerTexts::default();
        let a = BytesSlice::from_bytes("hello".as_bytes());
        let long = "文字".repeat(300);
        let b = BytesSlice::from_bytes(long.as_bytes());
        assert_eq!(texts.push(&a, 5), 0..5);
        assert_eq!(texts.push(&b, 600), 5..605);
        assert!(texts.slices.len() > 2);

        let all = collect(&texts, 0..605);
        assert_eq!(all.len(), 2, "pieces of one buffer are passed merged");
        assert_eq!(all[0], (0, "hello".to_string()));
        assert_eq!(all[1], (5, long.clone()));

        let expected: String = long.chars().skip(95).take(300).collect();
        assert_eq!(collect(&texts, 100..400), vec![(0, expected)]);
        assert_eq!(
            collect(&texts, 3..7),
            vec![(0, "lo".to_string()), (2, "文字".to_string())]
        );
        assert!(collect(&texts, 4..4).is_empty());
    }

    #[test]
    fn push_from_records_only_the_suffix() {
        let mut texts = TrackerTexts::default();
        let ascii = BytesSlice::from_bytes("abcd".as_bytes());
        assert_eq!(texts.push_from(&ascii, 4, 1), 0..3);
        let wide = BytesSlice::from_bytes("文字😀x".as_bytes());
        assert_eq!(texts.push_from(&wide, 4, 2), 3..5);
        assert_eq!(
            collect(&texts, 0..5),
            vec![(0, "bcd".to_string()), (3, "😀x".to_string())]
        );
        assert_eq!(texts.push_from(&ascii, 4, 0), 5..9);
    }
}
