use append_only_bytes::BytesSlice;
use generic_btree::{
    rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
    BTree, BTreeTrait, Cursor, LeafIndex,
};
use loro_common::{
    Counter, IdFull, IdLp, IdSpan, InternalString, Lamport, LoroError, LoroResult, LoroValue,
    PeerID, ID,
};
use loro_common::{FxHashMap, FxHashSet};
use query::{ByteQuery, ByteQueryT};
use serde::{ser::SerializeStruct, Serialize};
use smallvec::SmallVec;
use std::{
    collections::BTreeMap,
    fmt::{Display, Formatter},
    ops::{Bound, RangeBounds},
};
use std::{
    ops::{AddAssign, Range, Sub},
    str::Utf8Error,
    sync::Arc,
};
use tracing::instrument;

use crate::{
    container::richtext::style_range_map::EMPTY_STYLES,
    delta::StyleMeta,
    utils::query_by_len::{EntityIndexQueryWithEventIndex, IndexQueryWithEntityIndex, QueryByLen},
};

use self::query::{
    EntityQuery, EntityQueryT, EventIndexQuery, EventIndexQueryT, UnicodeQuery, UnicodeQueryT,
    Utf16Query, Utf16QueryT,
};

use super::{
    style_range_map::{EntityTree, StyleRangeMap, Styles},
    AnchorType, RichtextSpan, StyleKey, StyleOp, TextStyleInfoFlag,
};

pub(crate) use crate::cursor::PosType;

/// What an undo/redo step does to a text's styles, from
/// [`RichtextState::undo_style_overrides`].
#[derive(Debug, Default, PartialEq)]
pub(crate) struct UndoStyleOverrides {
    /// Sorted, disjoint event ranges, each with the style keys the step's
    /// positional diff must not write there. Text outside them is not listed.
    pub(crate) keep: Vec<(Range<usize>, SmallVec<[InternalString; 2]>)>,
    /// Style writes the step makes instead, in event positions. Each comes from
    /// one restored op (or none, for no style), so each becomes its own op and
    /// keeps its own provenance.
    pub(crate) marks: Vec<StyleMark>,
}

/// Set `key` to `value` on `start..end` (event positions; `Null` unmarks).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StyleMark {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) key: InternalString,
    pub(crate) value: LoroValue,
    /// The op whose value it writes back.
    pub(crate) restored: Option<IdLp>,
}

/// Accumulates [`UndoStyleOverrides`] style range by style range, in entity
/// order.
struct Decider<'a> {
    text: &'a RichtextState,
    in_step: &'a dyn Fn(&StyleOp) -> bool,
    may_revert: &'a dyn Fn(&StyleOp) -> bool,
    ans: UndoStyleOverrides,
    /// The mark being extended for each key.
    open: FxHashMap<InternalString, StyleMark>,
}

impl<'a> Decider<'a> {
    fn new(
        text: &'a RichtextState,
        in_step: &'a dyn Fn(&StyleOp) -> bool,
        may_revert: &'a dyn Fn(&StyleOp) -> bool,
    ) -> Self {
        Self {
            text,
            in_step,
            may_revert,
            ans: UndoStyleOverrides::default(),
            open: FxHashMap::default(),
        }
    }

    fn range(&mut self, range: Range<usize>, styles: &Styles, check_others: bool) {
        if range.is_empty() {
            return;
        }
        let mut keep: SmallVec<[InternalString; 2]> = SmallVec::new();
        // The range in event positions, computed on the first decision.
        let mut event: Option<Range<usize>> = None;
        for (style_key, value) in styles.iter() {
            let winner = value.winner();
            let StyleKey::Key(key) = style_key;
            let writes = (self.in_step)(winner);
            // Another peer's op in effect, where the diff styles the text.
            let others = !writes && check_others && !(self.may_revert)(winner);
            if !writes && !others {
                continue;
            }
            let ev = event
                .get_or_insert_with(|| {
                    self.text.entity_index_to_event_index(range.start)
                        ..self.text.entity_index_to_event_index(range.end)
                })
                .clone();
            if ev.start >= ev.end {
                return;
            }
            keep.push(key.clone());
            if writes {
                let style_ranges = self.text.style_ranges.as_ref().unwrap();
                let patches = style_ranges.latest_covering_without(
                    style_key,
                    range.clone(),
                    self.in_step,
                    &self.text.tree,
                );
                for (sub_range, restored) in patches {
                    let (sub_start, sub_end) = if sub_range == range {
                        (ev.start, ev.end)
                    } else {
                        (
                            self.text.entity_index_to_event_index(sub_range.start),
                            self.text.entity_index_to_event_index(sub_range.end),
                        )
                    };
                    if sub_start < sub_end {
                        self.push_mark(StyleMark {
                            start: sub_start,
                            end: sub_end,
                            key: key.clone(),
                            value: restored
                                .as_ref()
                                .map_or(LoroValue::Null, |op| op.value.clone()),
                            restored: restored.as_ref().map(|op| op.idlp()),
                        });
                    }
                }
            }
        }
        let Some(ev) = event else {
            return;
        };
        match self.ans.keep.last_mut() {
            Some((last, keys)) if last.end == ev.start && *keys == keep => last.end = ev.end,
            _ => self.ans.keep.push((ev, keep)),
        }
    }

    /// Extend the open mark of `mark.key` when `mark` continues it, else start
    /// a new one.
    fn push_mark(&mut self, mark: StyleMark) {
        match self.open.get_mut(&mark.key) {
            Some(last)
                if last.end == mark.start
                    && last.value == mark.value
                    && last.restored == mark.restored =>
            {
                last.end = mark.end;
            }
            Some(last) => self.ans.marks.push(std::mem::replace(last, mark)),
            None => {
                self.open.insert(mark.key.clone(), mark);
            }
        }
    }

    fn finish(mut self) -> Option<UndoStyleOverrides> {
        self.ans.marks.extend(self.open.into_values());
        if self.ans.keep.is_empty() {
            return None;
        }
        loro_common::compact_sort::sort_by(&mut self.ans.marks, |a, b| {
            (a.start, &a.key).cmp(&(b.start, &b.key))
        });
        Some(self.ans)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RichtextState {
    tree: BTree<RichtextTreeTrait>,
    style_ranges: Option<Box<StyleRangeMap>>,
    cached_cursor: Option<CachedCursor>,
}

impl Display for RichtextState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for span in self.tree.iter() {
            match span {
                RichtextStateChunk::Style { .. } => {}
                RichtextStateChunk::Text(s) => {
                    f.write_str(s.as_str())?;
                }
            }
        }

        Ok(())
    }
}

use cache::CachedCursor;

mod cache {
    use super::*;

    const UNSET: usize = usize::MAX;
    #[cfg(debug_assertions)]
    const POSITION_TYPES: [PosType; 5] = [
        PosType::Bytes,
        PosType::Unicode,
        PosType::Utf16,
        PosType::Event,
        PosType::Entity,
    ];

    #[derive(Clone, Copy, Debug)]
    pub(super) struct CachedCursor {
        leaf: LeafIndex,
        index: [usize; 5],
    }

    impl RichtextState {
        pub(super) fn clear_cache(&mut self) {
            self.cached_cursor = None;
        }

        pub(super) fn record_cache(
            &mut self,
            leaf: LeafIndex,
            pos: usize,
            pos_type: PosType,
            entity_offset: usize,
            entity_index: Option<usize>,
        ) {
            let offset = if entity_offset != 0 {
                let elem = self.tree.get_elem(leaf).unwrap();
                entity_offset_to_pos_type_offset(pos_type, elem, entity_offset)
            } else {
                0
            };
            let mut cursor = self
                .cached_cursor
                .filter(|cursor| cursor.leaf == leaf)
                .unwrap_or(CachedCursor {
                    leaf,
                    index: [UNSET; 5],
                });
            cursor.index[pos_type as usize] = pos - offset;
            if let Some(entity_index) = entity_index {
                cursor.index[PosType::Entity as usize] = entity_index - entity_offset;
            }
            self.cached_cursor = Some(cursor);
        }

        pub(super) fn try_get_cached_cursor(
            &mut self,
            index: usize,
            pos_type: PosType,
        ) -> Option<Cursor> {
            let leaf = self.cached_cursor?.leaf;
            let start = self.get_cache_leaf_start_index(pos_type)?;
            let relative = index.checked_sub(start)?;
            let offset = if relative == 0 {
                0
            } else {
                let elem = self.tree.get_elem(leaf)?;
                let len = elem.len_with(pos_type);
                if relative == len {
                    elem.len_with(PosType::Entity)
                } else if relative < len {
                    pos_type_offset_to_entity_offset(pos_type, elem, relative)?
                } else {
                    return None;
                }
            };
            let cursor = Cursor { leaf, offset };
            debug_assert_eq!(self.get_index_from_cursor(cursor, pos_type), Some(index));
            Some(cursor)
        }

        pub(super) fn get_cache_entity_index(&mut self) -> Option<usize> {
            self.get_cache_leaf_start_index(PosType::Entity)
        }

        pub(super) fn get_cache_leaf_start_index(&mut self, pos_type: PosType) -> Option<usize> {
            let mut cursor = self.cached_cursor?;
            let index = &mut cursor.index[pos_type as usize];
            if *index == UNSET {
                *index = self.get_index_from_cursor(
                    Cursor {
                        leaf: cursor.leaf,
                        offset: 0,
                    },
                    pos_type,
                )?;
                let computed = *index;
                self.cached_cursor = Some(cursor);
                Some(computed)
            } else {
                Some(*index)
            }
        }

        /// Resolve the `pos_type` index of an arbitrary cursor using the cached
        /// leaf, avoiding a full `visit_previous_caches` walk when the cursor
        /// lands in the currently cached leaf. Returns `None` (miss) otherwise.
        pub(super) fn cursor_index_via_cache(
            &mut self,
            cursor: Cursor,
            pos_type: PosType,
        ) -> Option<usize> {
            match &self.cached_cursor {
                Some(c) if c.leaf == cursor.leaf => {}
                _ => return None,
            }
            let leaf_start = self.get_cache_leaf_start_index(pos_type)?;
            if cursor.offset == 0 {
                return Some(leaf_start);
            }
            let elem = self.tree.get_elem(cursor.leaf)?;
            Some(leaf_start + entity_offset_to_pos_type_offset(pos_type, elem, cursor.offset))
        }

        pub(crate) fn check_cache(&self) {
            #[cfg(debug_assertions)]
            {
                if let Some(c) = &self.cached_cursor {
                    for pos_type in POSITION_TYPES {
                        let index = c.index[pos_type as usize];
                        if index == UNSET {
                            continue;
                        }
                        let actual = self.get_index_from_cursor(
                            Cursor {
                                leaf: c.leaf,
                                offset: 0,
                            },
                            pos_type,
                        );
                        assert_eq!(actual, Some(index));
                    }
                }
            }
        }
    }
}

pub(crate) use text_chunk::TextChunk;
mod text_chunk {
    use std::ops::Range;

    use append_only_bytes::BytesSlice;
    use loro_common::{IdFull, ID};

    #[derive(Clone, PartialEq)]
    pub(crate) struct TextChunk {
        bytes: BytesSlice,
        unicode_len: i32,
        utf16_len: i32,
        id: IdFull,
    }

    fn byte_offset(text: &str, scalars: usize, pos: usize) -> usize {
        let mut from_end = scalars.checked_sub(pos).expect("offset within the chunk");
        if text.len() == scalars {
            return pos;
        }
        // Chars::nth skips scalars in bulk. Prefer that forward path unless
        // the suffix, even at four bytes per scalar, is shorter than the prefix.
        if pos <= from_end.saturating_mul(char::MAX.len_utf8()) {
            let mut chars = text.chars();
            if pos > 0 {
                chars.nth(pos - 1).expect("offset within the chunk");
            }
            return text.len() - chars.as_str().len();
        }

        // The last N bytes overlap at most N scalars. Round the start back
        // to include the first one and use str's bulk scalar count.
        let mut end = text.len();
        while from_end > 0 {
            let mut start = end - from_end;
            while !text.is_char_boundary(start) {
                start -= 1;
            }
            from_end -= text[start..end].chars().count();
            end = start;
        }
        end
    }

    /// Both ends have known byte and UTF-16 offsets. Each four-byte UTF-8
    /// scalar adds one extra UTF-16 unit to the scalar count.
    fn encoded_offsets(
        text: &str,
        scalars: usize,
        utf16_units: usize,
        pos: usize,
    ) -> (usize, usize) {
        let byte = byte_offset(text, scalars, pos);
        let extra_units = |s: &[u8]| s.iter().filter(|&&b| b >= 0xf0).count();
        let unit = if utf16_units == scalars {
            pos
        } else if byte <= text.len() / 2 {
            pos + extra_units(&text.as_bytes()[..byte])
        } else {
            utf16_units - (scalars - pos) - extra_units(&text.as_bytes()[byte..])
        };
        (byte, unit)
    }

    impl std::fmt::Debug for TextChunk {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TextChunk")
                .field("text", &self.as_str())
                .field("unicode_len", &self.unicode_len)
                .field("utf16_len", &self.utf16_len)
                .field("id", &self.id)
                .finish()
        }
    }

    impl TextChunk {
        pub fn new(bytes: BytesSlice, id: IdFull) -> Self {
            let mut utf16_len = 0;
            let mut unicode_len = 0;
            for c in std::str::from_utf8(&bytes).unwrap().chars() {
                utf16_len += c.len_utf16();
                unicode_len += 1;
            }

            Self {
                unicode_len,
                bytes,
                utf16_len: utf16_len as i32,
                id,
            }
        }

        #[inline]
        pub fn id(&self) -> ID {
            self.id.id()
        }

        #[inline]
        #[allow(unused)]
        pub fn id_full(&self) -> IdFull {
            self.id
        }

        #[inline]
        pub fn bytes(&self) -> &BytesSlice {
            &self.bytes
        }

        #[inline]
        pub fn as_str(&self) -> &str {
            // SAFETY: We know that the text is valid UTF-8
            unsafe { std::str::from_utf8_unchecked(&self.bytes) }
        }

        #[inline]
        pub fn len(&self) -> i32 {
            self.unicode_len
        }

        #[inline]
        pub fn utf8_len(&self) -> i32 {
            self.bytes.len() as i32
        }

        #[inline]
        pub fn unicode_len(&self) -> i32 {
            self.unicode_len
        }

        #[inline]
        pub fn utf16_len(&self) -> i32 {
            self.utf16_len
        }

        #[inline]
        pub fn event_len(&self) -> i32 {
            if cfg!(feature = "wasm") {
                self.utf16_len
            } else {
                self.unicode_len
            }
        }

        /// Convert a unicode index on this text to an event index
        pub fn convert_unicode_offset_to_event_offset(&self, offset: usize) -> usize {
            if cfg!(feature = "wasm") {
                self.unicode_offset_to_utf16(offset).unwrap()
            } else {
                offset
            }
        }

        pub fn new_empty() -> Self {
            Self {
                unicode_len: 0,
                bytes: BytesSlice::empty(),
                utf16_len: 0,
                // This is a dummy value.
                // It's fine because the length is 0. We never actually use this value.
                id: IdFull::NONE_ID,
            }
        }

        /// Whether every char in this chunk is in the Basic Multilingual Plane,
        /// i.e. each char is a single UTF-16 code unit. When true, UTF-16 offsets
        /// equal unicode offsets, so conversions are O(1) instead of O(offset).
        #[inline]
        fn is_all_bmp(&self) -> bool {
            self.utf16_len == self.unicode_len
        }

        /// Whether this chunk is pure ASCII, i.e. each char is a single byte.
        /// When true, byte offsets equal unicode offsets.
        #[inline]
        fn is_all_ascii(&self) -> bool {
            self.bytes.len() as i32 == self.unicode_len
        }

        /// On a split surrogate pair, return the scalar that contains the offset.
        pub fn utf16_offset_to_unicode(&self, offset: usize) -> Result<usize, usize> {
            if self.is_all_bmp() {
                return Ok(offset);
            }
            let scalars = self.unicode_len as usize;
            let from_end = (self.utf16_len as usize)
                .checked_sub(offset)
                .ok_or(scalars)?;

            fn scan(
                mut chars: impl Iterator<Item = char>,
                mut units: usize,
            ) -> Result<usize, usize> {
                let mut n = 0;
                while units > 0 {
                    let c = chars.next().expect("offset within the chunk");
                    units = units.checked_sub(c.len_utf16()).ok_or(n)?;
                    n += 1;
                }
                Ok(n)
            }

            if offset <= from_end {
                scan(self.as_str().chars(), offset)
            } else {
                scan(self.as_str().chars().rev(), from_end)
                    .map(|n| scalars - n)
                    .map_err(|n| scalars - n - 1)
            }
        }

        /// On a split UTF-8 character, return the scalar that contains the offset.
        pub fn utf8_offset_to_unicode(&self, offset: usize) -> Result<usize, usize> {
            if self.is_all_ascii() {
                return Ok(offset);
            }
            let s = self.as_str();
            if offset > s.len() {
                return Err(self.unicode_len as usize);
            }
            let mut boundary = offset;
            while !s.is_char_boundary(boundary) {
                boundary -= 1;
            }
            let index = if boundary <= s.len() / 2 {
                s[..boundary].chars().count()
            } else {
                self.unicode_len as usize - s[boundary..].chars().count()
            };
            if boundary == offset {
                Ok(index)
            } else {
                Err(index)
            }
        }

        fn encoded_offsets(&self, pos: usize) -> (usize, usize) {
            encoded_offsets(
                self.as_str(),
                self.unicode_len as usize,
                self.utf16_len as usize,
                pos,
            )
        }

        /// Resolve the end within the suffix beginning at start. A short range
        /// in the middle then only scans from the edge of the chunk once.
        fn encoded_range(&self, range: Range<usize>) -> (Range<usize>, Range<usize>) {
            assert!(range.start <= range.end);
            let (byte, unit) = self.encoded_offsets(range.start);
            let (bytes, units) = encoded_offsets(
                &self.as_str()[byte..],
                self.unicode_len as usize - range.start,
                self.utf16_len as usize - unit,
                range.len(),
            );
            (byte..byte + bytes, unit..unit + units)
        }

        pub fn unicode_offset_to_utf16(&self, offset: usize) -> Option<usize> {
            if self.is_all_bmp() {
                return Some(offset);
            }
            let from_end = (self.unicode_len as usize).checked_sub(offset)?;
            if offset <= from_end {
                Some(
                    self.as_str()
                        .chars()
                        .take(offset)
                        .map(char::len_utf16)
                        .sum(),
                )
            } else {
                Some(self.encoded_offsets(offset).1)
            }
        }

        pub fn unicode_offset_to_utf8(&self, offset: usize) -> Option<usize> {
            if self.is_all_ascii() {
                return Some(offset);
            }
            let len = self.unicode_len as usize;
            (offset <= len).then(|| byte_offset(self.as_str(), len, offset))
        }

        pub fn unicode_slice(&self, start: usize, end: usize) -> Result<&str, ()> {
            if start > end || end > self.unicode_len as usize {
                return Err(());
            }
            let (bytes, _) = self.encoded_range(start..end);
            Ok(&self.as_str()[bytes])
        }

        pub(super) fn char_at(&self, pos: usize) -> Option<char> {
            let byte = self.unicode_offset_to_utf8(pos)?;
            self.as_str().get(byte..)?.chars().next()
        }

        pub(crate) fn delete_by_entity_index(
            &mut self,
            unicode_offset: usize,
            unicode_len: usize,
        ) -> (Option<Self>, usize) {
            let end = unicode_offset + unicode_len;
            let (bytes, units) = self.encoded_range(unicode_offset..end);
            let event_len = if cfg!(feature = "wasm") {
                units.len()
            } else {
                unicode_len
            };
            let next = match (unicode_offset == 0, end == self.unicode_len as usize) {
                (true, true) => {
                    self.bytes = BytesSlice::empty();
                    self.unicode_len = 0;
                    self.utf16_len = 0;
                    None
                }
                (true, false) => {
                    self.bytes.slice_(bytes.end..);
                    self.unicode_len -= unicode_len as i32;
                    self.utf16_len -= units.len() as i32;
                    self.id = self.id.inc(end as i32);
                    None
                }
                (false, at_end) => {
                    let right = (!at_end).then(|| Self {
                        bytes: self.bytes.slice_clone(bytes.end..),
                        unicode_len: self.unicode_len - end as i32,
                        utf16_len: self.utf16_len - units.end as i32,
                        id: self.id.inc(end as i32),
                    });
                    self.bytes.slice_(..bytes.start);
                    self.unicode_len = unicode_offset as i32;
                    self.utf16_len = units.start as i32;
                    right
                }
            };

            self.check();
            if let Some(next) = next.as_ref() {
                next.check();
            }
            (next, event_len)
        }

        fn check(&self) {
            if !cfg!(any(debug_assertions, test)) {
                return;
            }

            let bytes_len = self.bytes.len() as i32;
            if bytes_len == self.unicode_len {
                assert_eq!(self.utf16_len, self.unicode_len);
                return;
            }

            assert_eq!(self.unicode_len, self.as_str().chars().count() as i32);
            assert_eq!(
                self.utf16_len,
                self.as_str().chars().map(|c| c.len_utf16()).sum::<usize>() as i32
            );
        }

        pub(crate) fn entity_range_to_event_range(&self, range: Range<usize>) -> Range<usize> {
            if cfg!(feature = "wasm") {
                if self.is_all_bmp() {
                    return range;
                }
                self.encoded_range(range).1
            } else {
                range
            }
        }
    }

    impl generic_btree::rle::HasLength for TextChunk {
        fn rle_len(&self) -> usize {
            self.unicode_len as usize
        }
    }

    impl generic_btree::rle::Sliceable for TextChunk {
        fn _slice(&self, range: Range<usize>) -> Self {
            assert!(range.start < range.end);
            let total_unicode_len = self.unicode_len as usize;
            if range.start == 0 && range.end == total_unicode_len {
                return self.clone();
            }

            let (bytes, units) = self.encoded_range(range.clone());
            let ans = Self {
                bytes: self.bytes.slice_clone(bytes),
                unicode_len: range.len() as i32,
                utf16_len: units.len() as i32,
                id: self.id.inc(range.start as i32),
            };
            ans.check();
            ans
        }

        fn split(&mut self, pos: usize) -> Self {
            let (byte_offset, utf16_len) = self.encoded_offsets(pos);
            let right = Self {
                unicode_len: self.unicode_len - pos as i32,
                bytes: self.bytes.slice_clone(byte_offset..),
                utf16_len: self.utf16_len - utf16_len as i32,
                id: self.id.inc(pos as i32),
            };

            self.unicode_len = pos as i32;
            self.utf16_len = utf16_len as i32;
            self.bytes.slice_(..byte_offset);
            right.check();
            self.check();
            right
        }
    }

    impl generic_btree::rle::Mergeable for TextChunk {
        fn can_merge(&self, rhs: &Self) -> bool {
            self.bytes.can_merge(&rhs.bytes) && self.id.inc(self.unicode_len) == rhs.id
        }

        fn merge_right(&mut self, rhs: &Self) {
            self.bytes.try_merge(&rhs.bytes).unwrap();
            self.utf16_len += rhs.utf16_len;
            self.unicode_len += rhs.unicode_len;
            self.check();
        }

        fn merge_left(&mut self, left: &Self) {
            let mut new = left.bytes.clone();
            new.try_merge(&self.bytes).unwrap();
            self.bytes = new;
            self.utf16_len += left.utf16_len;
            self.unicode_len += left.unicode_len;
            self.id = left.id;
            self.check();
        }
    }
}

// TODO: change visibility back to crate after #116 is done
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RichtextStateChunk {
    Text(TextChunk),
    Style {
        style: Arc<StyleOp>,
        anchor_type: AnchorType,
    },
}

impl Default for RichtextStateChunk {
    fn default() -> Self {
        Self::new_empty()
    }
}

impl RichtextStateChunk {
    pub fn new_text(s: BytesSlice, id: IdFull) -> Self {
        Self::Text(TextChunk::new(s, id))
    }

    pub fn new_empty() -> Self {
        Self::Text(TextChunk::new_empty())
    }

    pub fn new_style(style: Arc<StyleOp>, anchor_type: AnchorType) -> Self {
        Self::Style { style, anchor_type }
    }

    pub(crate) fn get_id_span(&self) -> IdSpan {
        match self {
            RichtextStateChunk::Text(t) => {
                let id = t.id();
                IdSpan::new(id.peer, id.counter, id.counter + t.unicode_len() as Counter)
            }
            RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                AnchorType::Start => style.id().into(),
                AnchorType::End => {
                    let id = style.id();
                    id.to_span(1)
                }
            },
        }
    }

    pub(crate) fn counter(&self) -> Counter {
        match self {
            RichtextStateChunk::Text(t) => t.id().counter,
            RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                AnchorType::Start => style.id().counter,
                AnchorType::End => {
                    let id = style.id();
                    id.counter + 1
                }
            },
        }
    }

    pub fn entity_range_to_event_range(&self, range: Range<usize>) -> Range<usize> {
        match self {
            RichtextStateChunk::Text(t) => t.entity_range_to_event_range(range),
            RichtextStateChunk::Style { .. } => {
                assert_eq!(range.start, 0);
                assert_eq!(range.end, 1);
                0..1
            }
        }
    }

    pub fn len_with(&self, pos_type: PosType) -> usize {
        match self {
            RichtextStateChunk::Text(t) => match pos_type {
                PosType::Bytes => t.utf8_len() as usize,
                PosType::Utf16 => t.utf16_len() as usize,
                PosType::Event if cfg!(feature = "wasm") => t.utf16_len() as usize,
                PosType::Event => t.unicode_len() as usize,
                PosType::Entity => t.unicode_len() as usize,
                PosType::Unicode => t.unicode_len() as usize,
            },
            RichtextStateChunk::Style { .. } => {
                if let PosType::Entity = pos_type {
                    1
                } else {
                    0
                }
            }
        }
    }
}

impl loro_delta::delta_trait::DeltaValue for RichtextStateChunk {}

impl Serialize for RichtextStateChunk {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            RichtextStateChunk::Text(text) => {
                let mut state = serializer.serialize_struct("RichtextStateChunk", 3)?;
                state.serialize_field("type", "Text")?;
                state.serialize_field("unicode_len", &text.unicode_len())?;
                state.serialize_field("text", text.as_str())?;
                state.end()
            }
            RichtextStateChunk::Style { style, anchor_type } => {
                let mut state = serializer.serialize_struct("RichtextStateChunk", 3)?;
                state.serialize_field("type", "Style")?;
                state.serialize_field("style", &style.key)?;
                state.serialize_field("anchor_type", anchor_type)?;
                state.end()
            }
        }
    }
}

impl RichtextStateChunk {
    pub fn try_new(s: BytesSlice, id: IdFull) -> Result<Self, Utf8Error> {
        std::str::from_utf8(&s)?;
        Ok(RichtextStateChunk::Text(TextChunk::new(s, id)))
    }
}

impl HasLength for RichtextStateChunk {
    fn rle_len(&self) -> usize {
        match self {
            RichtextStateChunk::Text(s) => s.rle_len(),
            RichtextStateChunk::Style { .. } => 1,
        }
    }
}

impl Mergeable for RichtextStateChunk {
    fn can_merge(&self, rhs: &Self) -> bool {
        match (self, rhs) {
            (RichtextStateChunk::Text(l), RichtextStateChunk::Text(r)) => l.can_merge(r),
            _ => false,
        }
    }

    fn merge_right(&mut self, rhs: &Self) {
        match (self, rhs) {
            (RichtextStateChunk::Text(l), RichtextStateChunk::Text(r)) => l.merge_right(r),
            _ => unreachable!(),
        }
    }

    fn merge_left(&mut self, left: &Self) {
        match (self, left) {
            (RichtextStateChunk::Text(this), RichtextStateChunk::Text(left)) => {
                this.merge_left(left)
            }
            _ => unreachable!(),
        }
    }
}

impl Sliceable for RichtextStateChunk {
    fn _slice(&self, range: Range<usize>) -> Self {
        match self {
            RichtextStateChunk::Text(s) => RichtextStateChunk::Text(s._slice(range)),
            RichtextStateChunk::Style { style, anchor_type } => {
                assert_eq!(range.start, 0);
                assert_eq!(range.end, 1);
                RichtextStateChunk::Style {
                    style: style.clone(),
                    anchor_type: *anchor_type,
                }
            }
        }
    }

    fn split(&mut self, pos: usize) -> Self {
        match self {
            RichtextStateChunk::Text(s) => RichtextStateChunk::Text(s.split(pos)),
            RichtextStateChunk::Style { .. } => {
                unreachable!()
            }
        }
    }
}

impl TryInsert for RichtextStateChunk {
    fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self>
    where
        Self: Sized,
    {
        Err(elem)
    }
}

impl CanRemove for RichtextStateChunk {
    fn can_remove(&self) -> bool {
        self.rle_len() == 0
    }
}

pub(crate) fn unicode_to_utf8_index(s: &str, unicode_index: usize) -> Option<usize> {
    if unicode_index == 0 {
        return Some(0);
    }
    if s.is_ascii() {
        return (unicode_index <= s.len()).then_some(unicode_index);
    }
    let mut current_unicode_index = 0;
    for (byte_index, _) in s.char_indices() {
        if current_unicode_index == unicode_index {
            return Some(byte_index);
        }
        current_unicode_index += 1;
    }

    if current_unicode_index == unicode_index {
        return Some(s.len());
    }

    None
}

pub(crate) fn utf16_to_utf8_index(s: &str, utf16_index: usize) -> Option<usize> {
    if utf16_index == 0 {
        return Some(0);
    }
    if s.is_ascii() {
        return (utf16_index <= s.len()).then_some(utf16_index);
    }

    let mut current_utf16_index = 0;
    for (byte_index, c) in s.char_indices() {
        let len = c.len_utf16();
        current_utf16_index += len;
        if current_utf16_index == utf16_index {
            return Some(byte_index + c.len_utf8());
        }
    }

    if current_utf16_index == utf16_index {
        return Some(s.len());
    }

    None
}

#[derive(Clone, Debug, Copy, PartialEq, Eq, Default)]
pub(crate) struct PosCache {
    pub(super) unicode_len: i32,
    pub(super) bytes: i32,
    pub(super) utf16_len: i32,
    pub(crate) entity_len: i32,
}

impl PosCache {
    pub(crate) fn event_len(&self) -> i32 {
        if cfg!(feature = "wasm") {
            self.utf16_len
        } else {
            self.unicode_len
        }
    }

    #[allow(unused)]
    pub(super) fn get_len(&self, pos_type: PosType) -> i32 {
        match pos_type {
            PosType::Bytes => self.bytes,
            PosType::Unicode => self.unicode_len,
            PosType::Utf16 => self.utf16_len,
            PosType::Entity => self.entity_len,
            PosType::Event => self.event_len(),
        }
    }
}

impl AddAssign for PosCache {
    #[inline(always)]
    fn add_assign(&mut self, rhs: Self) {
        self.unicode_len += rhs.unicode_len;
        self.bytes += rhs.bytes;
        self.utf16_len += rhs.utf16_len;
        self.entity_len += rhs.entity_len;
    }
}

impl Sub for PosCache {
    type Output = Self;

    #[inline(always)]
    fn sub(self, rhs: Self) -> Self::Output {
        Self {
            unicode_len: self.unicode_len - rhs.unicode_len,
            bytes: self.bytes - rhs.bytes,
            utf16_len: self.utf16_len - rhs.utf16_len,
            entity_len: self.entity_len - rhs.entity_len,
        }
    }
}

impl CanRemove for PosCache {
    fn can_remove(&self) -> bool {
        self.bytes == 0
    }
}

/// Implements [`BTreeTrait`] (and optionally [`generic_btree::UseLengthFinder`])
/// for a tree whose internal cache is the additive sum of its children's caches.
macro_rules! impl_additive_btree {
    (
        $trait_ty:ty,
        elem: $elem:ty,
        cache: $cache:ty,
        get_elem_cache: |$e:ident| $get_cache:expr
        $(, use_length_finder: |$c:ident| $get_len:expr)? $(,)?
    ) => {
        impl ::generic_btree::BTreeTrait for $trait_ty {
            type Elem = $elem;
            type Cache = $cache;
            type CacheDiff = $cache;

            fn calc_cache_internal(
                cache: &mut Self::Cache,
                caches: &[::generic_btree::Child<Self>],
            ) -> Self::CacheDiff {
                let mut new_cache = <$cache as Default>::default();
                for child in caches {
                    new_cache += *child.cache();
                }
                let diff = new_cache - *cache;
                *cache = new_cache;
                diff
            }

            #[inline(always)]
            fn merge_cache_diff(diff1: &mut Self::CacheDiff, diff2: &Self::CacheDiff) {
                *diff1 += *diff2;
            }

            #[inline(always)]
            fn apply_cache_diff(cache: &mut Self::Cache, diff: &Self::CacheDiff) {
                *cache += *diff;
            }

            #[inline]
            fn get_elem_cache($e: &Self::Elem) -> Self::Cache {
                $get_cache
            }

            #[inline(always)]
            fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff {
                *cache
            }

            #[inline(always)]
            fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff {
                *cache_lhs - *cache_rhs
            }
        }

        $(
            impl ::generic_btree::UseLengthFinder<$trait_ty> for $trait_ty {
                fn get_len($c: &$cache) -> usize {
                    $get_len
                }
            }
        )?
    };
}
pub(crate) use impl_additive_btree;

pub(crate) struct RichtextTreeTrait;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EntityRangeInfo {
    pub id_start: ID,
    pub entity_start: usize,
    pub entity_end: usize,
    pub event_len: usize,
}

/// Entity ranges produced by a single text query. Inline storage avoids a heap
/// allocation on the per-op delete hot path, where a contiguous delete is
/// usually a single merged range.
pub(crate) type EntityRanges = SmallVec<[EntityRangeInfo; 2]>;

impl EntityRangeInfo {
    pub fn entity_len(&self) -> usize {
        self.entity_end - self.entity_start
    }
}

impl_additive_btree!(
    RichtextTreeTrait,
    elem: RichtextStateChunk,
    cache: PosCache,
    get_elem_cache: |elem| match elem {
        RichtextStateChunk::Text(s) => PosCache {
            bytes: s.bytes().len() as i32,
            unicode_len: s.unicode_len(),
            utf16_len: s.utf16_len(),
            entity_len: s.unicode_len(),
        },
        RichtextStateChunk::Style { .. } => PosCache {
            bytes: 0,
            unicode_len: 0,
            utf16_len: 0,
            entity_len: 1,
        },
    },
);

// This query implementation will prefer right element when both left element and right element are valid.
mod query {
    use crate::utils::query_by_len::{IndexQuery, QueryByLen};

    use super::*;

    pub(super) type EndQuery<T> = IndexQuery<T, RichtextTreeTrait, true>;

    #[cfg(not(feature = "wasm"))]
    pub(super) type EventIndexQuery = UnicodeQuery;
    #[cfg(feature = "wasm")]
    pub(super) type EventIndexQuery = Utf16Query;

    #[cfg(not(feature = "wasm"))]
    pub(super) type EventIndexQueryT = UnicodeQueryT;
    #[cfg(feature = "wasm")]
    pub(super) type EventIndexQueryT = Utf16QueryT;

    macro_rules! impl_richtext_query {
        (
            $vis:vis $name:ident,
            $alias:ident,
            cache: $cache_field:ident,
            text_len: |$s:ident| $text_len:expr,
            style_len: $style_len:expr,
            text_offset: |$ts:ident, $left:ident| $text_offset:expr,
            style_offset: |$sleft:ident| $style_offset:expr $(,)?
        ) => {
            $vis struct $name;
            $vis type $alias = IndexQuery<$name, RichtextTreeTrait>;

            impl QueryByLen<RichtextTreeTrait> for $name {
                fn get_cache_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
                    cache.$cache_field as usize
                }

                fn get_elem_len(elem: &<RichtextTreeTrait as BTreeTrait>::Elem) -> usize {
                    match elem {
                        RichtextStateChunk::Text($s) => $text_len,
                        RichtextStateChunk::Style { .. } => $style_len,
                    }
                }

                fn get_offset_and_found(
                    left: usize,
                    elem: &<RichtextTreeTrait as BTreeTrait>::Elem,
                ) -> (usize, bool) {
                    match elem {
                        RichtextStateChunk::Text($ts) => {
                            let $left = left;
                            $text_offset
                        }
                        RichtextStateChunk::Style { .. } => {
                            let $sleft = left;
                            $style_offset
                        }
                    }
                }

                fn get_cache_entity_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
                    cache.entity_len as usize
                }
            }
        };
    }

    impl_richtext_query!(
        pub(super) UnicodeQueryT,
        UnicodeQuery,
        cache: unicode_len,
        text_len: |s| s.rle_len(),
        style_len: 0,
        text_offset: |s, left| (left, s.rle_len() >= left),
        style_offset: |_left| (1, false),
    );

    // Allow `left` to fall off a UTF-16 / UTF-8 boundary, falling back to the
    // last scalar start. TODO: if we remove `query(pos - 1)`, this fallback
    // will no longer be needed.
    impl_richtext_query!(
        pub(crate) Utf16QueryT,
        Utf16Query,
        cache: utf16_len,
        text_len: |s| s.utf16_len() as usize,
        style_len: 0,
        text_offset: |s, left| if left == 0 {
            (0, true)
        } else {
            (s.utf16_offset_to_unicode(left).unwrap_or_else(|e| e), true)
        },
        style_offset: |_left| (1, false),
    );

    impl_richtext_query!(
        pub(super) EntityQueryT,
        EntityQuery,
        cache: entity_len,
        text_len: |s| s.rle_len(),
        style_len: 1,
        text_offset: |s, left| (left, s.rle_len() >= left),
        style_offset: |left| (left, left == 0),
    );

    impl_richtext_query!(
        pub(super) ByteQueryT,
        ByteQuery,
        cache: bytes,
        text_len: |s| s.utf8_len() as usize,
        style_len: 0,
        text_offset: |s, left| if left == 0 {
            (0, true)
        } else {
            (s.utf8_offset_to_unicode(left).unwrap_or_else(|e| e), true)
        },
        style_offset: |_left| (1, false),
    );
}

/// Whether new text inserted right in front of this anchor stays in front of
/// it: the start of an unmark (case 1 of `find_best_insert_pos`), or an anchor
/// that prefers inserts before it (case 2).
fn insert_stays_before_anchor(style: &StyleOp, anchor_type: AnchorType) -> bool {
    (anchor_type == AnchorType::Start && (style.value.is_null() || style.value.is_false()))
        || style.info.prefer_insert_before(anchor_type)
}

fn tree_index_from_cursor(
    tree: &BTree<RichtextTreeTrait>,
    cursor: Cursor,
    pos_type: PosType,
) -> usize {
    let mut index = 0;
    tree.visit_previous_caches(cursor, |cache| match cache {
        generic_btree::PreviousCache::NodeCache(c) => {
            index += c.get_len(pos_type) as usize;
        }
        generic_btree::PreviousCache::PrevSiblingElem(c) => {
            index += c.len_with(pos_type);
        }
        generic_btree::PreviousCache::ThisElemAndOffset { elem, offset } => {
            if offset != 0 {
                index += entity_offset_to_pos_type_offset(pos_type, elem, offset);
            }
        }
    });
    index
}

impl EntityTree for BTree<RichtextTreeTrait> {
    fn leaf_at_entity(&self, pos: usize) -> Option<LeafIndex> {
        let q = self.query::<EntityQuery>(&pos)?;
        self.prefer_right(q.cursor).map(|c| c.leaf)
    }

    fn entity_index_of_leaf(&self, leaf: LeafIndex) -> usize {
        tree_index_from_cursor(self, Cursor { leaf, offset: 0 }, PosType::Entity)
    }

    fn visit_start_anchors_in_range(
        &self,
        range: Range<usize>,
        key: &StyleKey,
        f: &mut dyn FnMut(&StyleOp),
    ) {
        if range.is_empty() || self.is_empty() {
            return;
        }
        let Some(start) = self.query::<EntityQuery>(&range.start) else {
            return;
        };
        let Some(end) = self.query::<EntityQuery>(&range.end) else {
            return;
        };
        for span in self.iter_range(start.cursor..end.cursor) {
            let s = span.start.unwrap_or(0);
            let e = span.end.unwrap_or(span.elem.rle_len());
            if e <= s {
                continue;
            }
            if let RichtextStateChunk::Style {
                style,
                anchor_type: AnchorType::Start,
            } = span.elem
            {
                if style.key == *key.key() {
                    f(style.as_ref());
                }
            }
        }
    }

    fn for_each_chunk(&self, f: &mut dyn FnMut(LeafIndex, &RichtextStateChunk)) {
        let mut cursor = self.first_leaf().map(|leaf| Cursor { leaf, offset: 0 });
        while let Some(c) = cursor {
            f(c.leaf, self.get_elem(c.leaf).unwrap());
            cursor = self.next_elem(c);
        }
    }
}

/// See [`RichtextState::locate_insert_gap`].
enum InsertGap {
    Direct(Option<Cursor>, usize),
    Anchors {
        first_anchor: Cursor,
        entity_index: usize,
    },
}

/// A style that a local insert must write on the inserted text because no
/// position among the style anchors gives it the styles its displayed
/// neighbours imply (see [`RichtextState::get_entity_index_for_local_text_insert`]).
/// A null `value` removes the key.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InsertStyleFix {
    pub(crate) key: InternalString,
    pub(crate) value: LoroValue,
    pub(crate) info: TextStyleInfoFlag,
}

type ResolvedStyles = FxHashMap<InternalString, Arc<StyleOp>>;

/// The value each key resolves to among `styles`: the greatest
/// `(lamport, peer)`, with null meaning absent. Ops are kept so the expand
/// setting of the winner can be read.
fn resolve_styles<'a>(styles: impl IntoIterator<Item = &'a Arc<StyleOp>>) -> ResolvedStyles {
    let mut ans: ResolvedStyles = FxHashMap::default();
    for op in styles {
        match ans.get_mut(&op.key) {
            Some(cur) => {
                if **cur < **op {
                    *cur = op.clone();
                }
            }
            None => {
                ans.insert(op.key.clone(), op.clone());
            }
        }
    }
    ans.retain(|_, op| !op.value.is_null());
    ans
}

fn same_style_op(a: &StyleOp, b: &StyleOp) -> bool {
    a.peer == b.peer && a.cnt == b.cnt && a.lamport == b.lamport
}

fn same_resolved_values(a: &ResolvedStyles, b: &ResolvedStyles) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| b.get(k).is_some_and(|w| w.value == v.value))
}

/// Work counter for the local insert planner, so tests can check its
/// complexity without timing (`insert_pos_cache_test`). Counts anchors walked,
/// steps, and the Level B candidates `StyleRangeMap::find_highest_covering_below`
/// scans (also when the text insert itself calls it).
pub(super) mod plan_work {
    #[cfg(test)]
    thread_local! {
        static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[inline(always)]
    pub(in crate::container::richtext) fn add(_n: usize) {
        #[cfg(test)]
        WORK.with(|w| w.set(w.get() + _n));
    }

    #[cfg(test)]
    pub(super) fn take() -> usize {
        WORK.with(|w| w.replace(0))
    }
}

/// The styles covering one gap of an anchor run, kept incrementally while the
/// planner steps over the run (see `RichtextState::plan_insert_in_anchor_run`):
/// per key, the ops started in the run that have not ended, and the highest
/// op covering the left neighbour that the run has not closed yet. Each step
/// updates one key's winner and whether it differs from `desired`.
struct GapCover<'a> {
    desired: &'a ResolvedStyles,
    /// Entity index of the left neighbour (for Level B lookups).
    left_index: usize,
    started: FxHashMap<InternalString, BTreeMap<(Lamport, PeerID), &'a Arc<StyleOp>>>,
    left_head: FxHashMap<InternalString, Arc<StyleOp>>,
    /// Left ops whose end anchor the run has passed.
    closed_left: FxHashSet<ID>,
    /// Keys whose resolved value differs from `desired`.
    wrong: FxHashSet<InternalString>,
}

impl<'a> GapCover<'a> {
    fn new(left: &Styles, desired: &'a ResolvedStyles, entity_index: usize) -> Self {
        let mut this = Self {
            desired,
            left_index: entity_index.saturating_sub(1),
            started: FxHashMap::default(),
            left_head: left
                .values()
                .map(|v| (v.winner().key.clone(), v.winner().clone()))
                .collect(),
            closed_left: FxHashSet::default(),
            wrong: FxHashSet::default(),
        };
        let keys: Vec<InternalString> = this
            .left_head
            .keys()
            .chain(desired.keys())
            .cloned()
            .collect();
        for key in keys {
            this.refresh(&key);
        }
        plan_work::add(this.left_head.len() + desired.len());
        this
    }

    fn winner(&self, key: &InternalString) -> Option<&Arc<StyleOp>> {
        let started = self
            .started
            .get(key)
            .and_then(|m| m.last_key_value())
            .map(|(_, op)| *op);
        match (self.left_head.get(key), started) {
            (Some(a), Some(b)) => Some(if **a < **b { b } else { a }),
            (a, b) => a.or(b),
        }
    }

    fn refresh(&mut self, key: &InternalString) {
        let value = self
            .winner(key)
            .map(|op| &op.value)
            .filter(|v| !v.is_null());
        if value != self.desired.get(key).map(|op| &op.value) {
            self.wrong.insert(key.clone());
        } else {
            self.wrong.remove(key);
        }
    }

    /// Step over one anchor of the run.
    fn cross(
        &mut self,
        style: &'a Arc<StyleOp>,
        anchor_type: AnchorType,
        style_ranges: &StyleRangeMap,
        tree: &BTree<RichtextTreeTrait>,
    ) {
        plan_work::add(1);
        let prio = (style.lamport, style.peer);
        match anchor_type {
            // A start whose end is not in this version (an op-level
            // frontier, loro-dev/loro#1165) applies to nothing; it still
            // counts as an entity position.
            AnchorType::Start if style_ranges.unclosed_start_leaf(style.id()).is_some() => return,
            AnchorType::Start => {
                self.started
                    .entry(style.key.clone())
                    .or_default()
                    .insert(prio, style);
            }
            AnchorType::End => {
                let ended_in_run = self
                    .started
                    .get_mut(&style.key)
                    .and_then(|m| m.remove(&prio))
                    .is_some();
                if !ended_in_run {
                    // It covered the left neighbour.
                    self.closed_left.insert(style.id());
                    if self
                        .left_head
                        .get(&style.key)
                        .is_some_and(|head| same_style_op(head, style))
                    {
                        // Leaves keep only each key's winner
                        // (`style-range-map.md`): find the next op of this
                        // key covering the left neighbour that the run has
                        // not closed.
                        let key = StyleKey::Key(style.key.clone());
                        let mut head = self.left_head.remove(&style.key).unwrap();
                        while let Some(next) =
                            style_ranges.highest_covering_below(&key, &head, self.left_index, tree)
                        {
                            plan_work::add(1);
                            head = next;
                            if !self.closed_left.contains(&head.id()) {
                                self.left_head.insert(style.key.clone(), head);
                                break;
                            }
                        }
                    }
                }
            }
        }
        self.refresh(&style.key);
    }
}

impl RichtextState {
    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        let cache = self.tree.root_cache();
        let bytes_len = cache.bytes.max(0) as usize;
        let entity_len = cache.entity_len.max(0) as usize;
        let style_bytes = if self.style_ranges.is_some() {
            std::mem::size_of::<StyleRangeMap>() + entity_len.saturating_mul(16)
        } else {
            0
        };
        std::mem::size_of::<Self>()
            .saturating_add(bytes_len)
            .saturating_add(entity_len.saturating_mul(24))
            .saturating_add(style_bytes)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        self.clear_cache();
    }

    pub(crate) fn from_chunks<I: Iterator<Item = impl Into<RichtextStateChunk>>>(i: I) -> Self {
        Self {
            tree: i.collect(),
            style_ranges: Default::default(),
            cached_cursor: None,
        }
    }

    /// Build a `RichtextState` from chunks and construct its `StyleRangeMap`
    /// in a single O((T + M) log M) sweep instead of M repeated `annotate` calls.
    pub(crate) fn from_chunks_with_styles<I: Iterator<Item = impl Into<RichtextStateChunk>>>(
        chunks: I,
        has_closed_styles: bool,
        unclosed_start_ids: &FxHashSet<ID>,
    ) -> Self {
        let tree: BTree<RichtextTreeTrait> = chunks.collect();
        let style_ranges = if has_closed_styles || !unclosed_start_ids.is_empty() {
            Some(Box::new(StyleRangeMap::from_content_tree(
                &tree,
                unclosed_start_ids,
            )))
        } else {
            None
        };

        Self {
            tree,
            style_ranges,
            cached_cursor: None,
        }
    }

    pub(crate) fn unclosed_start_entity_and_event_index(&self, id: ID) -> Option<(usize, usize)> {
        let leaf = self.style_ranges.as_ref()?.unclosed_start_leaf(id)?;
        let mut entity_index = 0usize;
        let mut event_index = 0usize;
        self.tree
            .visit_previous_caches(Cursor { leaf, offset: 0 }, |cache| match cache {
                generic_btree::PreviousCache::NodeCache(c) => {
                    entity_index += c.entity_len as usize;
                    event_index += c.get_len(PosType::Event) as usize;
                }
                generic_btree::PreviousCache::PrevSiblingElem(c) => {
                    entity_index += c.rle_len();
                    event_index += c.len_with(PosType::Event);
                }
                generic_btree::PreviousCache::ThisElemAndOffset { .. } => {}
            });
        Some((entity_index, event_index))
    }

    pub(crate) fn get_entity_index_for_text_insert(
        &mut self,
        pos: usize,
        pos_type: PosType,
    ) -> Result<(usize, Option<Cursor>), LoroError> {
        self.check_cache();
        let result = {
            if self.tree.is_empty() {
                return Ok((0, None));
            }

            // A cached cursor next to a style anchor would skip the anchor
            // rules of `find_best_insert_pos`.
            let cached = self
                .try_get_cached_cursor(pos, pos_type)
                .filter(|c| !self.has_styles() || !self.anchor_rules_may_move_insert(*c));
            if let Some(c) = cached {
                let entity_index = self.get_cache_entity_index().unwrap();
                Ok((entity_index + c.offset, Some(c)))
            } else {
                let (c, entity_index) = match pos_type {
                    PosType::Bytes => self.find_best_insert_pos::<ByteQueryT>(pos),
                    PosType::Unicode => self.find_best_insert_pos::<UnicodeQueryT>(pos),
                    PosType::Utf16 => self.find_best_insert_pos::<Utf16QueryT>(pos),
                    PosType::Entity => self.find_best_insert_pos::<EntityQueryT>(pos),
                    PosType::Event => self.find_best_insert_pos::<EventIndexQueryT>(pos),
                };

                if let Some(c) = c {
                    debug_assert_eq!(
                        self.get_index_from_cursor(c, PosType::Entity).unwrap(),
                        entity_index
                    );
                    self.record_cache(
                        c.leaf,
                        entity_index,
                        PosType::Entity,
                        c.offset,
                        Some(entity_index),
                    );
                }
                Ok((entity_index, c))
            }
        };
        self.check_cache();
        result
    }

    /// Where a local text insert at `pos` goes, and the styles it must write
    /// on the inserted text (loro-dev/loro#1240).
    ///
    /// The inserted text should take, for each key, what its two displayed
    /// neighbours imply (see [`Self::desired_insert_styles`]), whatever style
    /// anchors lie between them. Among the positions in that run of anchors,
    /// this picks one whose covering styles resolve to exactly those values,
    /// preferring the one closest to the legacy pick of `find_best_insert_pos`.
    /// When none does (concurrent anchors in an unlucky order), it picks the
    /// position with the fewest wrong keys and returns marks that fix them.
    ///
    /// `PosType::Entity` names an exact entity position and keeps the legacy
    /// rule.
    pub(crate) fn get_entity_index_for_local_text_insert(
        &mut self,
        pos: usize,
        pos_type: PosType,
    ) -> Result<(usize, Option<Cursor>, Vec<InsertStyleFix>), LoroError> {
        if pos_type == PosType::Entity || !self.has_styles() || self.tree.is_empty() {
            let (index, cursor) = self.get_entity_index_for_text_insert(pos, pos_type)?;
            return Ok((index, cursor, Vec::new()));
        }

        self.check_cache();
        let cached = self.try_get_cached_cursor(pos, pos_type).and_then(|c| {
            let elem = self.tree.get_elem(c.leaf)?;
            if !matches!(elem, RichtextStateChunk::Text { .. }) {
                return None;
            }
            if c.offset == 0 {
                // At the start of a text chunk: only safe when no anchor
                // precedes it.
                let after_anchor = self.tree.prev_elem(c).is_some_and(|prev| {
                    matches!(
                        self.tree.get_elem(prev.leaf),
                        Some(RichtextStateChunk::Style { .. })
                    )
                });
                return (!after_anchor).then_some((c, None));
            }
            if c.offset < elem.rle_len() {
                return Some((c, None));
            }
            match self.tree.next_elem(c) {
                Some(next)
                    if matches!(
                        self.tree.get_elem(next.leaf),
                        Some(RichtextStateChunk::Style { .. })
                    ) =>
                {
                    Some((c, Some(next)))
                }
                _ => Some((c, None)),
            }
        });

        let (index, cursor, fixes) = match cached {
            Some((c, None)) => {
                let index = self.get_cache_entity_index().unwrap() + c.offset;
                (index, Some(c), Vec::new())
            }
            Some((c, Some(first_anchor))) => {
                let index = self.get_cache_entity_index().unwrap() + c.offset;
                let (cursor, index, fixes) = self.plan_insert_in_anchor_run(first_anchor, index);
                (index, Some(cursor), fixes)
            }
            None => {
                let gap = match pos_type {
                    PosType::Bytes => self.locate_insert_gap::<ByteQueryT>(pos),
                    PosType::Unicode => self.locate_insert_gap::<UnicodeQueryT>(pos),
                    PosType::Utf16 => self.locate_insert_gap::<Utf16QueryT>(pos),
                    PosType::Event => self.locate_insert_gap::<EventIndexQueryT>(pos),
                    PosType::Entity => unreachable!(),
                };
                match gap {
                    InsertGap::Direct(cursor, index) => (index, cursor, Vec::new()),
                    InsertGap::Anchors {
                        first_anchor,
                        entity_index,
                    } => {
                        let (cursor, index, fixes) =
                            self.plan_insert_in_anchor_run(first_anchor, entity_index);
                        (index, Some(cursor), fixes)
                    }
                }
            }
        };

        if let Some(c) = cursor {
            debug_assert_eq!(
                self.get_index_from_cursor(c, PosType::Entity).unwrap(),
                index
            );
            self.record_cache(c.leaf, index, PosType::Entity, c.offset, Some(index));
        }
        self.check_cache();
        Ok((index, cursor, fixes))
    }

    /// The values a character inserted between `left` and `right` (the
    /// displayed neighbours, empty at a text end) should have, per key:
    ///
    /// - the value both neighbours share;
    /// - else the left neighbour's value if its style expands after;
    /// - else the right neighbour's value if its style expands before;
    /// - else nothing.
    ///
    /// The expand setting is the one of the style op the neighbour's value
    /// comes from. An unmark leaves no value, so it never extends.
    fn desired_insert_styles(left: &ResolvedStyles, right: &ResolvedStyles) -> ResolvedStyles {
        let mut ans = FxHashMap::default();
        for key in left.keys().chain(right.keys()) {
            if ans.contains_key(key) {
                continue;
            }
            let l = left.get(key);
            let r = right.get(key);
            let chosen = match (l, r) {
                (Some(l), Some(r)) if l.value == r.value => Some(l),
                _ => l
                    .filter(|l| l.info.expand_after())
                    .or_else(|| r.filter(|r| r.info.expand_before())),
            };
            if let Some(op) = chosen {
                ans.insert(key.clone(), op.clone());
            }
        }
        ans
    }

    /// See [`Self::get_entity_index_for_local_text_insert`]. `first_anchor`
    /// is the first anchor of the run after the left neighbour (or at the
    /// text start), at entity index `entity_index`.
    ///
    /// Gap `k` of the run is the position in front of its `k`-th anchor
    /// (`n` = after the last one). A gap between the start and end anchor of
    /// one style that both lie in the run is never chosen: that style covers
    /// no displayed character, and typing into it would bring it back (and
    /// make full and shallow-redacted replicas disagree,
    /// `context/shallow-snapshot-style-redaction.md`). Gaps `0` and `n` are
    /// never inside such a pair, so a candidate always exists.
    ///
    /// Cost: O(K + log N) when the legacy pick is gap 0 and the left
    /// neighbour's styles are already the desired ones (typing at the end of
    /// a style); O(n + K) when it is gap `n` and the right neighbour's styles
    /// are; otherwise O(n log n + K) for a run of `n` anchors and `K` keys,
    /// plus the Level B lookups for winners the run closes
    /// (`StyleRangeMap::highest_covering_below`). Each lookup can scan every
    /// lower-priority op of that key, so this last term depends on how many
    /// ops of the key exist elsewhere, not on `n`.
    fn plan_insert_in_anchor_run(
        &self,
        first_anchor: Cursor,
        entity_index: usize,
    ) -> (Cursor, usize, Vec<InsertStyleFix>) {
        let style_ranges = self.style_ranges.as_ref().unwrap();
        let left_styles: &Styles = if entity_index > 0 {
            style_ranges.styles_at(entity_index - 1)
        } else {
            &EMPTY_STYLES
        };
        let left_resolved = resolve_styles(left_styles.values().map(|v| v.winner()));

        // Fast path: the legacy pick is gap 0 (the first anchor stays after
        // new text), and gap 0, covered by exactly the left neighbour's
        // styles, already gives the desired values. Nothing can beat it, so
        // the run need not be walked.
        if let Some(RichtextStateChunk::Style { style, anchor_type }) =
            self.tree.get_elem(first_anchor.leaf)
        {
            if insert_stays_before_anchor(style, *anchor_type) {
                let right_resolved = match self.right_neighbour_after_anchors(first_anchor) {
                    Some(right_index) => resolve_styles(
                        style_ranges
                            .styles_at(right_index)
                            .values()
                            .map(|v| v.winner()),
                    ),
                    None => FxHashMap::default(),
                };
                let desired = Self::desired_insert_styles(&left_resolved, &right_resolved);
                plan_work::add(1);
                if same_resolved_values(&left_resolved, &desired) {
                    return (first_anchor, entity_index, Vec::new());
                }
            }
        }

        let mut anchors: Vec<(&Arc<StyleOp>, AnchorType, Cursor)> = Vec::new();
        let mut iter = Some(first_anchor);
        let mut has_right = false;
        while let Some(c) = iter {
            match self.tree.get_elem(c.leaf) {
                Some(RichtextStateChunk::Style { style, anchor_type }) => {
                    anchors.push((style, *anchor_type, c));
                    iter = self.tree.next_elem(c);
                }
                Some(RichtextStateChunk::Text(_)) => {
                    has_right = true;
                    break;
                }
                None => break,
            }
        }
        let n = anchors.len();
        debug_assert!(n > 0);
        plan_work::add(n);
        let position_cursor = |k: usize| -> Cursor {
            if k < n {
                anchors[k].2
            } else {
                iter.unwrap_or_else(|| self.tree.end_cursor().unwrap())
            }
        };

        // The pick of `find_best_insert_pos`, used to break ties.
        let legacy = anchors
            .iter()
            .position(|(s, t, _)| insert_stays_before_anchor(s, *t))
            .unwrap_or(n);

        // Gaps inside a pair whose two anchors are both in the run, by a
        // difference array over the gaps.
        let mut inside_pair = vec![false; n + 1];
        {
            let mut start_at: FxHashMap<ID, usize> = FxHashMap::default();
            let mut diff = vec![0i32; n + 2];
            for (i, (style, anchor_type, _)) in anchors.iter().enumerate() {
                match anchor_type {
                    AnchorType::Start => {
                        start_at.insert(style.id(), i);
                    }
                    AnchorType::End => {
                        if let Some(&j) = start_at.get(&style.id()) {
                            diff[j + 1] += 1;
                            diff[i + 1] -= 1;
                        }
                    }
                }
            }
            let mut depth = 0;
            for (gap, inside) in inside_pair.iter_mut().enumerate() {
                depth += diff[gap];
                *inside = depth > 0;
            }
        }

        let right_resolved = if has_right {
            resolve_styles(
                style_ranges
                    .styles_at(entity_index + n)
                    .values()
                    .map(|v| v.winner()),
            )
        } else {
            FxHashMap::default()
        };
        let desired = Self::desired_insert_styles(&left_resolved, &right_resolved);

        // The mirror of the fast path above: gap `n` is covered by exactly the
        // right neighbour's styles (every style covering it ends after the
        // run). If that is the legacy pick and already gives the desired
        // values, nothing beats it, and the Level B lookups of the full walk
        // (which can scan many ops of a key far away) are skipped.
        if legacy == n && same_resolved_values(&right_resolved, &desired) {
            return (position_cursor(n), entity_index + n, Vec::new());
        }

        let new_cover = || GapCover::new(left_styles, &desired, entity_index);
        let mut cover = new_cover();
        let mut best: Option<(usize, usize, usize)> = None;
        for k in 0..=n {
            if k > 0 {
                let (style, anchor_type, _) = anchors[k - 1];
                cover.cross(style, anchor_type, style_ranges, &self.tree);
            }
            if inside_pair[k] {
                continue;
            }
            let wrong = cover.wrong.len();
            let distance = k.abs_diff(legacy);
            if best.is_none_or(|(_, w, d)| (wrong, distance) < (w, d)) {
                best = Some((k, wrong, distance));
            }
        }

        let (k, wrong, _) = best.unwrap();
        let mut fixes = Vec::with_capacity(wrong);
        if wrong > 0 {
            // Replay up to `k` to know which keys are wrong there.
            let mut cover = new_cover();
            for (style, anchor_type, _) in &anchors[..k] {
                cover.cross(style, *anchor_type, style_ranges, &self.tree);
            }
            for key in cover.wrong.iter() {
                match desired.get(key) {
                    Some(op) => fixes.push(InsertStyleFix {
                        key: key.clone(),
                        value: op.value.clone(),
                        info: op.info,
                    }),
                    None => {
                        let info = cover.winner(key).unwrap().info.to_delete();
                        fixes.push(InsertStyleFix {
                            key: key.clone(),
                            value: LoroValue::Null,
                            info,
                        });
                    }
                }
            }
            // Deterministic op order.
            fixes.sort_by(|a, b| a.key.cmp(&b.key));
        }

        (position_cursor(k), entity_index + k, fixes)
    }

    /// The entity index of the first text element after the run of anchors
    /// that starts at `first_anchor`, or `None` at the text end. One tree
    /// query by Unicode index: anchors have Unicode length 0, so the query
    /// lands on the right neighbour.
    fn right_neighbour_after_anchors(&self, first_anchor: Cursor) -> Option<usize> {
        type Query = IndexQueryWithEntityIndex<UnicodeQueryT, RichtextTreeTrait>;
        let unicode = tree_index_from_cursor(&self.tree, first_anchor, PosType::Unicode);
        if unicode >= self.len_unicode() {
            return None;
        }
        let (q, f) = self.tree.query_with_finder_return::<Query>(&unicode);
        let q = q.unwrap();
        debug_assert!(matches!(
            self.tree.get_elem(q.leaf()),
            Some(RichtextStateChunk::Text(_))
        ));
        debug_assert_eq!(q.cursor.offset, 0);
        Some(f.entity_index() + q.cursor.offset)
    }

    /// Whether the anchor rules of `find_best_insert_pos` could put an insert
    /// somewhere other than `cursor`. They cannot inside a text chunk, between
    /// two text chunks, or at the end of a text chunk followed by an anchor
    /// that new text stays in front of (the rules stop at that anchor).
    fn anchor_rules_may_move_insert(&self, cursor: Cursor) -> bool {
        let Some(elem) = self.tree.get_elem(cursor.leaf) else {
            return true;
        };
        if !matches!(elem, RichtextStateChunk::Text { .. }) {
            return true;
        }
        if cursor.offset == 0 {
            return self.tree.prev_elem(cursor).is_some_and(|prev| {
                matches!(
                    self.tree.get_elem(prev.leaf),
                    Some(RichtextStateChunk::Style { .. })
                )
            });
        }
        if cursor.offset < elem.rle_len() {
            return false;
        }
        match self
            .tree
            .next_elem(cursor)
            .and_then(|next| self.tree.get_elem(next.leaf))
        {
            Some(RichtextStateChunk::Style { style, anchor_type }) => {
                !insert_stays_before_anchor(style, *anchor_type)
            }
            _ => false,
        }
    }

    pub(crate) fn has_styles(&self) -> bool {
        self.style_ranges
            .as_ref()
            .map(|x| x.has_style())
            .unwrap_or(false)
    }

    /// True if any closed active style OR unclosed `StyleStart` anchor is present.
    /// Rebuilding the content tree from plain chunks (`from_chunks`) is only valid when
    /// this is `false`, otherwise `unclosed_starts` LeafIndex entries would be dropped.
    pub(crate) fn has_style_anchors(&self) -> bool {
        self.style_ranges
            .as_ref()
            .is_some_and(|x| x.has_style_anchors())
    }

    pub(crate) fn range_has_style_key(&mut self, range: Range<usize>, key: &StyleKey) -> bool {
        self.check_cache();
        self.style_ranges
            .as_ref()
            .is_some_and(|s| s.range_contains_key(range, key))
    }

    /// Whether every position in the entity range already resolves `key` to
    /// `value`, in which case a mark with that key and value can be skipped.
    pub(crate) fn range_has_style_key_value(
        &mut self,
        range: Range<usize>,
        key: &str,
        value: &LoroValue,
    ) -> bool {
        self.check_cache();
        self.style_ranges
            .as_ref()
            .is_some_and(|s| s.range_has_key_value(range, key, value))
    }

    /// Return the entity range and text styles at the given range.
    /// If in the target range the leaves are not in the same span, the returned styles would be None
    pub(crate) fn get_entity_range_and_text_styles_at_range(
        &mut self,
        range: Range<usize>,
        pos_type: PosType,
    ) -> (Range<usize>, Option<&Styles>) {
        self.check_cache();
        if self.tree.is_empty() {
            return (0..0, None);
        }

        let (start, _) = self
            .get_entity_index_for_text_insert(range.start, pos_type)
            .unwrap();
        let (end, _) = self
            .get_entity_index_for_text_insert(range.end, pos_type)
            .unwrap();
        let styles = self
            .has_styles()
            .then(|| {
                self.style_ranges
                    .as_ref()
                    .unwrap()
                    .get_styles_of_range(start..end)
            })
            .flatten();
        self.check_cache();
        (start..end, styles)
    }

    /// Get the insert text styles at the given entity index if we insert text at that position
    ///
    // TODO: PERF we can avoid this calculation by getting it when inserting new text
    // but that requires a lot of changes
    pub(crate) fn get_styles_at_entity_index_for_insert(
        &mut self,
        entity_index: usize,
    ) -> StyleMeta {
        self.check_cache();
        if !self.has_styles() {
            return Default::default();
        }
        self.style_ranges
            .as_ref()
            .unwrap()
            .get_styles_for_insert_with_resolver(entity_index, &self.tree)
    }

    /// This is used to accept changes from DiffCalculator
    pub(crate) fn insert_at_entity_index(
        &mut self,
        entity_index: usize,
        text: BytesSlice,
        id: IdFull,
    ) -> Cursor {
        self.check_cache();
        let result = {
            let elem = RichtextStateChunk::try_new(text, id).unwrap();
            if let Some(style_ranges) = self.style_ranges.as_mut() {
                style_ranges.insert_with_resolver(entity_index, elem.rle_len(), &self.tree);
            }
            let q = &entity_index;
            if let Some(c) = self.try_get_cached_cursor(entity_index, PosType::Entity) {
                let p = self.tree.prefer_left(c).unwrap_or(c);
                self.tree.insert_by_path(p, elem).0
            } else {
                match self.tree.query::<EntityQuery>(q) {
                    Some(result) => {
                        let p = self
                            .tree
                            .prefer_left(result.cursor)
                            .unwrap_or(result.cursor);
                        self.tree.insert_by_path(p, elem).0
                    }
                    None => self.tree.push(elem),
                }
            }
        };
        self.record_cache(
            result.leaf,
            entity_index,
            PosType::Entity,
            result.offset,
            None,
        );
        self.check_cache();
        result
    }

    fn query_insert_entity_pos(
        &mut self,
        entity_index: usize,
    ) -> (Option<generic_btree::Cursor>, usize) {
        self.clear_cache();
        debug_assert!(
            entity_index <= self.len_entity(),
            "entity_index={} len={} self={:#?}",
            entity_index,
            self.len_entity(),
            self
        );

        let (c, f) = self
            .tree
            .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&entity_index);
        let cursor = c.map(|x| x.cursor);
        let event_index = if cursor.is_some() { f.event_index } else { 0 };
        (cursor, event_index)
    }

    /// Insert a text chunk from DiffCalculator at `entity_index`, returning
    /// `(event_index, covering_styles)` without redundant `StyleRangeMap` lookups.
    pub(crate) fn insert_text_at_entity_index(
        &mut self,
        entity_index: usize,
        text: TextChunk,
    ) -> (usize, &Styles) {
        let (cursor, event_index) = self.query_insert_entity_pos(entity_index);
        let elem_len = text.rle_len();
        let elem = RichtextStateChunk::Text(text);

        let styles: &Styles = match self.style_ranges.as_mut() {
            Some(sr) => sr.insert_with_resolver(entity_index, elem_len, &self.tree),
            None => &EMPTY_STYLES,
        };
        match cursor {
            Some(cursor) => {
                self.tree.insert_by_path(cursor, elem);
            }
            None => {
                self.tree.push(elem);
            }
        }
        (event_index, styles)
    }

    /// Insert a style anchor from DiffCalculator (or local mark) at `entity_index`,
    /// returning `(event_index, inserted_leaf)`.
    pub(crate) fn insert_style_anchor_at_entity_index(
        &mut self,
        entity_index: usize,
        style: Arc<StyleOp>,
        anchor_type: AnchorType,
    ) -> (usize, LeafIndex) {
        let (cursor, event_index) = self.query_insert_entity_pos(entity_index);

        if let Some(style_ranges) = self.style_ranges.as_mut() {
            style_ranges.insert_with_resolver(entity_index, 1, &self.tree);
        }
        let elem = RichtextStateChunk::Style {
            style: style.clone(),
            anchor_type,
        };
        let inserted_cursor = match cursor {
            Some(cursor) => self.tree.insert_by_path(cursor, elem).0,
            None => self.tree.push(elem),
        };
        debug_assert!(matches!(
            self.tree.get_elem(inserted_cursor.leaf),
            Some(RichtextStateChunk::Style { .. })
        ));
        if anchor_type == AnchorType::Start {
            self.ensure_style_ranges_mut()
                .record_start_anchor(&style, inserted_cursor.leaf);
        }
        (event_index, inserted_cursor.leaf)
    }

    /// Convert cursor position to event index:
    ///
    /// - If feature="wasm", index is utf16 index,
    /// - If feature!="wasm", index is unicode index,
    pub(crate) fn cursor_to_event_index(&self, cursor: Cursor) -> usize {
        self.check_cache();
        self.get_index_from_cursor(cursor, PosType::Event).unwrap()
    }

    /// Cache-aware (`&mut`) variant of [`Self::cursor_to_event_index`] for the
    /// per-op insert hot path. When the cursor lands in the currently cached
    /// leaf, this reuses the memoized event-index start instead of doing a fresh
    /// `visit_previous_caches` walk on every insert.
    pub(crate) fn cursor_to_event_index_cached(&mut self, cursor: Cursor) -> usize {
        self.check_cache();
        let ans = match self.cursor_index_via_cache(cursor, PosType::Event) {
            Some(i) => {
                debug_assert_eq!(
                    i,
                    self.get_index_from_cursor(cursor, PosType::Event).unwrap()
                );
                i
            }
            None => self.get_index_from_cursor(cursor, PosType::Event).unwrap(),
        };
        self.check_cache();
        ans
    }

    /// This method only updates `style_ranges`.
    /// When this method is called, the style start anchor and the style end anchor should already have been inserted.
    pub(crate) fn annotate_style_range(
        &mut self,
        range: Range<usize>,
        style: Arc<StyleOp>,
        end_leaf: LeafIndex,
    ) {
        self.check_cache();
        self.ensure_style_ranges_mut()
            .annotate(range, style, end_leaf, None);
        self.check_cache();
    }

    /// This method only updates `style_ranges`.
    /// When this method is called, the style start anchor and the style end anchor should already have been inserted.
    ///
    /// This method will return the event of this annotation in event length
    pub(crate) fn annotate_style_range_with_event(
        &mut self,
        range: Range<usize>,
        style: Arc<StyleOp>,
        end_leaf: LeafIndex,
    ) -> impl Iterator<Item = (StyleMeta, usize)> + '_ {
        self.check_cache();
        let mut ranges_in_entity_index: Vec<(StyleMeta, Range<usize>)> = Vec::new();
        let mut start = range.start;
        let end = range.end;
        self.ensure_style_ranges_mut().annotate(
            range,
            style,
            end_leaf,
            Some(&mut |s, len| {
                let range = start..start + len;
                start += len;
                ranges_in_entity_index.push((s.into(), range));
            }),
        );

        assert_eq!(ranges_in_entity_index.last().unwrap().1.end, end);
        self.check_cache();
        // Entity ranges are emitted in ascending order; memoize the last leaf
        // to avoid re-querying the tree when consecutive boundaries share a leaf.
        let this: &RichtextState = self;
        let mut last: Option<(usize, Cursor, usize, usize)> = None;
        let mut to_event = move |entity_index: usize| -> usize {
            if let Some((last_entity, last_cursor, last_event, elem_len)) = last {
                if last_entity == entity_index {
                    return last_event;
                }
                assert!(entity_index > last_entity);
                let offset = last_cursor.offset + (entity_index - last_entity);
                if offset < elem_len {
                    let cursor = Cursor {
                        leaf: last_cursor.leaf,
                        offset,
                    };
                    let event = this.cursor_to_event_index(cursor);
                    last = Some((entity_index, cursor, event, elem_len));
                    return event;
                }
            }
            let cursor = this
                .tree
                .query::<EntityQuery>(&entity_index)
                .unwrap()
                .cursor;
            let event = this.cursor_to_event_index(cursor);
            let elem_len = this.tree.get_elem(cursor.leaf).unwrap().rle_len();
            last = Some((entity_index, cursor, event, elem_len));
            event
        };
        ranges_in_entity_index
            .into_iter()
            .filter_map(move |(meta, range)| {
                let start = to_event(range.start);
                let end = to_event(range.end);
                (end != start).then_some((meta, end - start))
            })
    }

    /// init style ranges if not initialized
    fn ensure_style_ranges_mut(&mut self) -> &mut StyleRangeMap {
        self.style_ranges.get_or_insert_with(Box::default)
    }

    pub(crate) fn get_char_by_event_index(&self, pos: usize) -> Result<char, ()> {
        self.check_cache();
        let cursor = self.tree.query::<EventIndexQuery>(&pos).unwrap().cursor;
        let Some(RichtextStateChunk::Text(text)) = self.tree.get_elem(cursor.leaf) else {
            return Err(());
        };
        // Every query returns a scalar offset within the leaf, including UTF-16 queries.
        text.char_at(cursor.offset).ok_or(())
    }

    /// Find the best insert position based on the rich-text CRDT algorithm.
    ///
    /// The result is only different from `query` when there are style anchors around the insert pos.
    /// Returns the right neighbor of the insert pos and the entity index.
    ///
    /// 1. Insertions occur before style anchors that contain the beginning of new marks.
    /// 2. Insertions occur before style anchors that contain the end of bold-like marks
    /// 3. Insertions occur after style anchors that contain the end of link-like marks
    ///
    /// Rule 1 should be satisfied before rules 2 and 3 to avoid creating a new style out of nowhere
    ///
    /// The current method will scan forward to find the last position that satisfies 1 and 2.
    /// Then it scans backward to find the first position that satisfies 3.
    fn find_best_insert_pos<Q: QueryByLen<RichtextTreeTrait>>(
        &self,
        pos: usize,
    ) -> (Option<generic_btree::Cursor>, usize) {
        type Query<Q> = IndexQueryWithEntityIndex<Q, RichtextTreeTrait>;
        if self.tree.is_empty() {
            return (None, 0);
        }

        // Consecutive style anchors share the same text index because their
        // length is zero in text coordinates. Walk forward once and stop at the
        // first anchor where `insert_stays_before_anchor` holds (which includes
        // every `prefer_insert_before` anchor).
        let (mut iter, mut entity_index, stop_on_nonzero_len) = if pos == 0 {
            let left = self.tree.start_cursor().unwrap();
            let elem = self.tree.get_elem(left.leaf).unwrap();
            if matches!(elem, RichtextStateChunk::Text { .. }) || Q::get_elem_len(elem) != 0 {
                return (Some(left), 0);
            }
            (left, 0usize, true)
        } else {
            // The query prefers right when there are empty elements (style anchors),
            // so the nodes between (pos-1) and pos are all style anchors.
            let (q, f) = self.tree.query_with_finder_return::<Query<Q>>(&(pos - 1));
            let q = q.unwrap();
            let mut entity_index = f.entity_index();

            let elem = self.tree.get_elem(q.leaf()).unwrap();
            let mut right = q.cursor;
            right.offset += 1;
            entity_index += 1;
            if elem.rle_len() > right.offset {
                return (Some(right), entity_index);
            }

            match self.tree.next_elem(q.cursor) {
                None => return (self.tree.end_cursor(), entity_index),
                Some(x) => {
                    assert_eq!(right.offset, elem.rle_len());
                    let elem = self.tree.get_elem(x.leaf).unwrap();
                    if matches!(elem, RichtextStateChunk::Text { .. }) {
                        return (Some(x), entity_index);
                    }
                    (x, entity_index, false)
                }
            }
        };

        while let Some(elem) = self.tree.get_elem(iter.leaf) {
            if stop_on_nonzero_len && Q::get_elem_len(elem) != 0 {
                break;
            }
            let (style, anchor_type) = match elem {
                RichtextStateChunk::Text { .. } => break,
                RichtextStateChunk::Style { style, anchor_type } => (style, *anchor_type),
            };

            if insert_stays_before_anchor(style, anchor_type) {
                break;
            }

            entity_index += 1;
            match self.tree.next_elem(iter) {
                Some(x) => iter = x,
                None => {
                    iter = self.tree.end_cursor().unwrap();
                    break;
                }
            }
        }

        (Some(iter), entity_index)
    }

    /// Where text inserted at `pos` (in `Q` units) may go: directly at a
    /// cursor when no style anchor is there, or anywhere in the run of anchors
    /// that starts at `first_anchor` (at `entity_index`). Same lookup as
    /// [`Self::find_best_insert_pos`], without choosing a gap.
    fn locate_insert_gap<Q: QueryByLen<RichtextTreeTrait>>(&self, pos: usize) -> InsertGap {
        type Query<Q> = IndexQueryWithEntityIndex<Q, RichtextTreeTrait>;
        if self.tree.is_empty() {
            return InsertGap::Direct(None, 0);
        }

        if pos == 0 {
            let first = self.tree.start_cursor().unwrap();
            let elem = self.tree.get_elem(first.leaf).unwrap();
            if matches!(elem, RichtextStateChunk::Text { .. }) || Q::get_elem_len(elem) != 0 {
                return InsertGap::Direct(Some(first), 0);
            }
            return InsertGap::Anchors {
                first_anchor: first,
                entity_index: 0,
            };
        }

        // The query prefers right when there are empty elements (style
        // anchors), so the nodes between (pos-1) and pos are all anchors.
        let (q, f) = self.tree.query_with_finder_return::<Query<Q>>(&(pos - 1));
        let q = q.unwrap();
        let entity_index = f.entity_index() + 1;
        let elem = self.tree.get_elem(q.leaf()).unwrap();
        let mut right = q.cursor;
        right.offset += 1;
        if elem.rle_len() > right.offset {
            return InsertGap::Direct(Some(right), entity_index);
        }
        match self.tree.next_elem(q.cursor) {
            None => InsertGap::Direct(self.tree.end_cursor(), entity_index),
            Some(x) => {
                if matches!(
                    self.tree.get_elem(x.leaf),
                    Some(RichtextStateChunk::Text { .. })
                ) {
                    InsertGap::Direct(Some(x), entity_index)
                } else {
                    InsertGap::Anchors {
                        first_anchor: x,
                        entity_index,
                    }
                }
            }
        }
    }

    fn get_entity_index_from_path(&self, right: generic_btree::Cursor) -> usize {
        self.get_index_from_cursor(right, PosType::Entity).unwrap()
    }

    pub fn get_index_from_cursor(
        &self,
        cursor: generic_btree::Cursor,
        pos_type: PosType,
    ) -> Option<usize> {
        Some(tree_index_from_cursor(&self.tree, cursor, pos_type))
    }

    fn query_cursor(&self, index: usize, pos_type: PosType) -> Option<Cursor> {
        match pos_type {
            PosType::Bytes => self.tree.query::<ByteQuery>(&index),
            PosType::Unicode => self.tree.query::<UnicodeQuery>(&index),
            PosType::Utf16 => self.tree.query::<Utf16Query>(&index),
            PosType::Entity => self.tree.query::<EntityQuery>(&index),
            PosType::Event => self.tree.query::<EventIndexQuery>(&index),
        }
        .map(|q| q.cursor)
    }

    fn query_range_cursors(
        &self,
        start_index: usize,
        end_index: usize,
        pos_type: PosType,
    ) -> (Option<Cursor>, Option<Cursor>) {
        let start = self.query_cursor(start_index, pos_type);
        let end = match pos_type {
            PosType::Bytes => self.tree.query::<query::EndQuery<ByteQueryT>>(&end_index),
            PosType::Unicode => self
                .tree
                .query::<query::EndQuery<UnicodeQueryT>>(&end_index),
            PosType::Utf16 => self.tree.query::<query::EndQuery<Utf16QueryT>>(&end_index),
            PosType::Entity => self.tree.query::<EntityQuery>(&end_index),
            PosType::Event => self
                .tree
                .query::<query::EndQuery<EventIndexQueryT>>(&end_index),
        }
        .map(|q| q.cursor);
        (start, end)
    }

    /// Event and entity lengths can coincide accidentally when a document
    /// has both astral text and style anchors. Check both against scalars.
    fn event_positions_are_entities(&self) -> bool {
        self.len_unicode() == self.len_entity() && self.len_event() == self.len_unicode()
    }

    /// The handler has already validated both ends in event coordinates.
    pub(crate) fn text_ranges_for_delete(
        &mut self,
        pos: usize,
        len: usize,
    ) -> LoroResult<EntityRanges> {
        if len == 0 || !self.event_positions_are_entities() {
            return self.get_text_entity_ranges(pos, len, PosType::Event);
        }

        // At a leaf boundary a deletion takes its first ID from the right.
        // Save this lookup for drain_by_entity_index under the same transaction.
        let start = self
            .try_get_cached_cursor(pos, PosType::Entity)
            .and_then(|c| self.tree.prefer_right(c))
            .or_else(|| self.query_cursor(pos, PosType::Entity))
            .expect("validated non-empty text range");
        self.record_cache(start.leaf, pos, PosType::Entity, start.offset, None);
        let Some(RichtextStateChunk::Text(text)) = self.tree.get_elem(start.leaf) else {
            unreachable!("a tree without anchors contains only text");
        };
        let ranges = if start.offset + len <= text.rle_len() {
            smallvec::smallvec![EntityRangeInfo {
                id_start: text.id().inc(start.offset as i32),
                entity_start: pos,
                entity_end: pos + len,
                event_len: len,
            }]
        } else {
            let end = self
                .tree
                .query::<query::EndQuery<EventIndexQueryT>>(&(pos + len))
                .expect("validated text range end")
                .cursor;
            self.text_ranges_between(start, end, pos)
        };
        debug_assert_eq!(
            ranges,
            self.get_text_entity_ranges(pos, len, PosType::Event)?
        );
        Ok(ranges)
    }

    pub(crate) fn get_text_entity_ranges(
        &self,
        pos: usize,
        len: usize,
        pos_type: PosType,
    ) -> LoroResult<EntityRanges> {
        self.check_cache();
        if self.tree.is_empty() || len == 0 || pos + len > self.len(pos_type) {
            return Ok(EntityRanges::new());
        }

        let (start_q, end_q) = self.query_range_cursors(pos, pos + len, pos_type);
        let (start, end) = (start_q.unwrap(), end_q.unwrap());
        Ok(self.text_ranges_between(start, end, self.get_entity_index_from_path(start)))
    }

    fn text_ranges_between(
        &self,
        start: Cursor,
        end: Cursor,
        mut entity_index: usize,
    ) -> EntityRanges {
        let mut ans: EntityRanges = SmallVec::new();
        for span in self.tree.iter_range(start..end) {
            let start = span.start.unwrap_or(0);
            let end = span.end.unwrap_or(span.elem.rle_len());
            if end == 0 {
                break;
            }

            let len = end - start;
            match span.elem {
                RichtextStateChunk::Text(s) => {
                    let event_len = s.entity_range_to_event_range(start..end).len();
                    let id = s.id().inc(start as i32);
                    match ans.last_mut() {
                        // Every entity of a range is text, so its IDs advance by
                        // the entity length (not the UTF-16 event length).
                        Some(last)
                            if last.entity_end == entity_index
                                && last.id_start.inc(last.entity_len() as i32) == id =>
                        {
                            last.entity_end += len;
                            last.event_len += event_len;
                        }
                        _ => {
                            ans.push(EntityRangeInfo {
                                id_start: id,
                                entity_start: entity_index,
                                entity_end: entity_index + len,
                                event_len,
                            });
                        }
                    }
                    entity_index += len;
                }
                RichtextStateChunk::Style { .. } => {
                    entity_index += 1;
                }
            }
        }

        ans
    }

    pub(crate) fn get_text_slice_by_event_index(
        &self,
        pos: usize,
        len: usize,
    ) -> LoroResult<String> {
        self.check_cache();
        if self.tree.is_empty() || len == 0 {
            return Ok(String::new());
        }

        if pos + len > self.len_event() {
            return Err(LoroError::OutOfBound {
                pos: pos + len,
                len: self.len_event(),
                info: crate::utils::source_position_info!(file!(), line!()),
            });
        }

        let mut ans = String::new();
        let (start, end) = self.query_range_cursors(pos, pos + len, PosType::Event);
        let (start, end) = (start.unwrap(), end.unwrap());

        for span in self.tree.iter_range(start..end) {
            let start = span.start.unwrap_or(0);
            let end = span.end.unwrap_or(span.elem.rle_len());
            if end == 0 {
                break;
            }

            if let RichtextStateChunk::Text(s) = span.elem {
                match s.unicode_slice(start, end) {
                    Ok(x) => ans.push_str(x),
                    Err(()) => return Err(LoroError::UTF16InUnicodeCodePoint { pos: pos + len }),
                }
            }
        }

        Ok(ans)
    }

    pub(crate) fn slice_delta(
        &self,
        start_index: usize,
        end_index: usize,
        pos_type: PosType,
    ) -> LoroResult<Vec<(String, StyleMeta)>> {
        if end_index < start_index {
            return Err(LoroError::EndIndexLessThanStartIndex {
                start: start_index,
                end: end_index,
            });
        }
        if end_index == start_index {
            return Ok(Vec::new());
        }

        self.check_cache();
        let (start_cursor, end_cursor) = self.query_range_cursors(start_index, end_index, pos_type);
        let out_of_bound = |pos| LoroError::OutOfBound {
            pos,
            len: self.len(pos_type),
            info: "".into(),
        };
        let start_cursor = start_cursor.ok_or_else(|| out_of_bound(start_index))?;
        let end_cursor = end_cursor.ok_or_else(|| out_of_bound(end_index))?;
        let start_entity = self.get_entity_index_from_path(start_cursor);
        let end_entity = self.get_entity_index_from_path(end_cursor);

        let mut ans: Vec<(String, StyleMeta)> = Vec::new();
        let mut cached_style: Option<(&Styles, StyleMeta)> = None;
        for item in
            self.iter_range_by_cursors(Some(start_cursor..end_cursor), start_entity..end_entity)
        {
            let RichtextStateChunk::Text(t) = item.chunk else {
                continue;
            };
            let slice_end = item.chunk_offset + item.entity_len;
            let text_content = t.unicode_slice(item.chunk_offset, slice_end).map_err(|_| {
                LoroError::OutOfBound {
                    pos: slice_end,
                    len: t.unicode_len() as usize,
                    info: "Slice delta out of bound".into(),
                }
            })?;
            let styles = resolve_style_meta(&mut cached_style, item.styles);
            if let Some((last_text, _)) = ans.last_mut().filter(|(_, s)| s == styles) {
                last_text.push_str(text_content);
            } else {
                ans.push((text_content.to_string(), styles.clone()));
            }
        }
        Ok(ans)
    }

    // PERF: can be splitted into two methods. One is without cursor_to_event_index
    /// This is used to accept changes from DiffCalculator
    #[instrument(skip(self, f))]
    pub(crate) fn drain_by_entity_index(
        &mut self,
        pos: usize,
        len: usize,
        mut f: Option<&mut dyn FnMut(RichtextStateChunk)>,
    ) -> DrainInfo {
        let result = {
            assert!(
                pos + len <= self.len_entity(),
                "pos: {}, len: {}, self.len(): {}",
                pos,
                len,
                self.len_entity(),
            );

            let range = pos..pos + len;
            let cached = if self.event_positions_are_entities() {
                self.try_get_cached_cursor(pos, PosType::Entity)
                    .filter(|c| c.offset < self.tree.get_elem(c.leaf).unwrap().rle_len())
            } else {
                None
            };
            self.clear_cache();
            let (start, start_event_index) = if let Some(cursor) = cached {
                (
                    Some(generic_btree::QueryResult {
                        cursor,
                        found: true,
                    }),
                    pos,
                )
            } else {
                let (q, finder) = self
                    .tree
                    .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&range.start);
                (q, finder.event_index)
            };
            let start_cursor = start.unwrap().cursor();
            let elem = self.tree.get_elem(start_cursor.leaf).unwrap();

            let mut drained_starts: SmallVec<[Arc<StyleOp>; 2]> = SmallVec::new();
            let mut drained_ends: SmallVec<[Arc<StyleOp>; 2]> = SmallVec::new();
            let end_event_index = if elem.rle_len() >= start_cursor.offset + len {
                // drop in place
                let mut event_len = 0;
                let text_leaf = matches!(elem, RichtextStateChunk::Text(_));
                let (leaf_survived, _) =
                    self.tree.update_leaf(start_cursor.leaf, |elem| match elem {
                        RichtextStateChunk::Text(text) => {
                            if let Some(f) = f {
                                let span =
                                    text.slice(start_cursor.offset..start_cursor.offset + len);
                                f(RichtextStateChunk::Text(span));
                            }
                            let (next, event_len_) =
                                text.delete_by_entity_index(start_cursor.offset, len);
                            event_len = event_len_;
                            (true, next.map(RichtextStateChunk::Text), None)
                        }
                        RichtextStateChunk::Style { style, anchor_type } => {
                            match anchor_type {
                                AnchorType::Start => drained_starts.push(style.clone()),
                                AnchorType::End => drained_ends.push(style.clone()),
                            }
                            if let Some(f) = f {
                                let v = std::mem::replace(
                                    elem,
                                    RichtextStateChunk::Text(TextChunk::new_empty()),
                                );
                                f(v);
                            } else {
                                *elem = RichtextStateChunk::Text(TextChunk::new_empty());
                            }
                            (true, None, None)
                        }
                    });

                // A partial deletion leaves the same text leaf at the same
                // prefix. A whole-leaf deletion or anchor removal stays cold.
                if text_leaf && leaf_survived {
                    let event_pos_type = if cfg!(feature = "wasm") {
                        PosType::Utf16
                    } else {
                        PosType::Unicode
                    };
                    self.record_cache(
                        start_cursor.leaf,
                        start_event_index,
                        event_pos_type,
                        start_cursor.offset,
                        Some(pos),
                    );
                    self.check_cache();
                }

                start_event_index + event_len
            } else {
                let (end, end_f) = self
                    .tree
                    .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&range.end);
                for iter in generic_btree::iter::Drain::new(&mut self.tree, start, end) {
                    if let RichtextStateChunk::Style { style, anchor_type } = &iter {
                        match anchor_type {
                            AnchorType::Start => drained_starts.push(style.clone()),
                            AnchorType::End => drained_ends.push(style.clone()),
                        }
                    }
                    if let Some(f) = f.as_mut() {
                        f(iter)
                    }
                }
                end_f.event_index
            };

            let affected_range = self.style_ranges.as_mut().and_then(|s| {
                s.apply_drain(pos..pos + len, &drained_starts, &drained_ends, &self.tree)
            });

            DrainInfo {
                start_event_index,
                end_event_index,
                affected_style_range: affected_range.map(|entity_range| {
                    (
                        entity_range.clone(),
                        self.entity_index_to_event_index(entity_range.start)
                            ..self.entity_index_to_event_index(entity_range.end),
                    )
                }),
            }
        };
        result
    }

    fn convert_pos(&self, index: usize, from: PosType, to: PosType) -> usize {
        if self.tree.is_empty() {
            return 0;
        }
        let Some(cursor) = self.query_cursor(index, from) else {
            return 0;
        };
        self.check_cache();
        self.get_index_from_cursor(cursor, to).unwrap()
    }

    pub fn entity_index_to_event_index(&self, index: usize) -> usize {
        if index == 0 {
            // the tree maybe empty
            return 0;
        }
        self.convert_pos(index, PosType::Entity, PosType::Event)
    }

    pub fn index_to_event_index(&self, index: usize, pos_type: PosType) -> usize {
        if pos_type == PosType::Event {
            return if self.tree.is_empty() { 0 } else { index };
        }
        self.convert_pos(index, pos_type, PosType::Event)
    }

    pub fn event_index_to_unicode_index(&self, index: usize) -> usize {
        if !cfg!(feature = "wasm") {
            return index;
        }
        self.convert_pos(index, PosType::Event, PosType::Unicode)
    }

    /// Convert an event-index position into the index of `pos_type`.
    ///
    /// This runs in O(log n) by querying the tree once and reading the prefix
    /// caches from the resulting cursor, instead of materializing the whole
    /// prefix string.
    pub fn event_index_to_index(&self, event_index: usize, pos_type: PosType) -> usize {
        self.convert_pos(event_index, PosType::Event, pos_type)
    }

    #[allow(unused)]
    pub(crate) fn check(&self) {
        if !cfg!(any(debug_assertions, test)) {
            return;
        }

        self.tree.check();
        self.check_consistency_between_content_and_style_ranges();
        self.check_style_anchors_appear_in_pairs();
    }

    pub(crate) fn mark_with_entity_index(&mut self, range: Range<usize>, style: Arc<StyleOp>) {
        self.check_cache();
        self.clear_cache();
        if self.tree.is_empty() {
            panic!("Cannot mark an empty tree");
        }

        let (_, end_leaf) =
            self.insert_style_anchor_at_entity_index(range.end, style.clone(), AnchorType::End);
        self.insert_style_anchor_at_entity_index(range.start, style.clone(), AnchorType::Start);
        // end_entity_index + 2, because
        // 1. We inserted a start anchor before end_entity_index, so we need to +1
        // 2. We need to include the end anchor in the range, so we need to +1
        self.ensure_style_ranges_mut()
            .annotate(range.start..range.end + 2, style, end_leaf, None);
        self.check_cache();
    }

    pub fn iter(&self) -> impl Iterator<Item = RichtextSpan> + '_ {
        let cursors = self
            .tree
            .start_cursor()
            .zip(self.tree.end_cursor())
            .map(|(s, e)| s..e);
        let mut cached_style: Option<(&Styles, StyleMeta)> = None;
        self.iter_range_by_cursors(cursors, 0..self.len_entity())
            .filter_map(move |item| match item.chunk {
                RichtextStateChunk::Text(t) => {
                    let text = if item.chunk_offset == 0 && item.entity_len == t.rle_len() {
                        t.bytes().clone().into()
                    } else {
                        t.slice(item.chunk_offset..item.chunk_offset + item.entity_len)
                            .bytes()
                            .clone()
                            .into()
                    };
                    let attributes = resolve_style_meta(&mut cached_style, item.styles).clone();
                    Some(RichtextSpan { text, attributes })
                }
                RichtextStateChunk::Style { .. } => None,
            })
    }

    pub(crate) fn undo_style_overrides(
        &self,
        in_step: impl Fn(&StyleOp) -> bool,
        may_revert: impl Fn(&StyleOp) -> bool,
        diff_styled: &[Range<usize>],
        has_step_ops: bool,
    ) -> Option<UndoStyleOverrides> {
        let style_ranges = self.style_ranges.as_ref()?;
        if !style_ranges.has_style() {
            return None;
        }
        let len = self.len_entity();
        let in_step: &dyn Fn(&StyleOp) -> bool = &in_step;

        let merge_ranges = |mut ranges: Vec<Range<usize>>| -> Vec<Range<usize>> {
            ranges.retain(|r| r.start < r.end);
            loro_common::compact_sort::sort_unstable_by_key(&mut ranges, |w| w.start);
            let mut merged: Vec<Range<usize>> = Vec::new();
            for w in ranges {
                match merged.last_mut() {
                    Some(last) if w.start <= last.end => last.end = last.end.max(w.end),
                    _ => merged.push(w),
                }
            }
            merged
        };

        let mut diff_windows: Vec<Range<usize>> = Vec::with_capacity(diff_styled.len());
        for r in diff_styled {
            let lo = self.event_index_to_index(r.start, PosType::Entity);
            let hi = self
                .event_index_to_index(r.end, PosType::Entity)
                .max(lo + 1);
            diff_windows.push(lo.min(len)..hi.min(len));
        }
        let diff_merged = merge_ranges(diff_windows);

        let mut visit_windows = diff_merged.clone();
        if has_step_ops {
            let step_ranges = style_ranges.active_ranges_matching(in_step, &self.tree);
            for r in step_ranges {
                visit_windows.push(r.start.min(len)..r.end.min(len));
            }
        }
        let visit_merged = merge_ranges(visit_windows);

        let mut decide = Decider::new(self, in_step, &may_revert);
        let mut done = 0usize;
        for w in &visit_merged {
            if w.end <= done {
                continue;
            }
            let start_pos = w.start.max(done);
            style_ranges.walk_forward_from(start_pos, |range, styles| {
                if range.start >= w.end {
                    return false;
                }
                if range.end > done {
                    let r = range.start.max(done)..range.end.min(len);
                    done = r.end;
                    if !styles.is_empty() && !r.is_empty() {
                        let check_others = diff_merged
                            .iter()
                            .any(|d| d.start < r.end && r.start < d.end);
                        decide.range(r, styles, check_others);
                    }
                }
                true
            });
        }
        let ans = decide.finish();
        if cfg!(debug_assertions) {
            let mut full_decide = Decider::new(self, in_step, &may_revert);
            for (range, styles) in style_ranges.iter() {
                let r = range.start.min(len)..range.end.min(len);
                let check_others = diff_merged
                    .iter()
                    .any(|d| d.start < r.end && r.start < d.end);
                full_decide.range(r, styles, check_others);
            }
            debug_assert_eq!(
                ans,
                full_decide.finish(),
                "the windows missed a style range"
            );
        }
        ans
    }

    #[inline]
    pub fn iter_chunk(&self) -> impl Iterator<Item = &RichtextStateChunk> {
        self.tree.iter()
    }

    pub(crate) fn text_spans(&self) -> (String, Vec<usize>) {
        let mut text = String::with_capacity(self.len_utf8());
        let mut ends = Vec::new();
        for span in self.iter_chunk() {
            if let RichtextStateChunk::Text(t) = span {
                text.push_str(t.as_str());
                ends.push(text.len());
            }
        }
        (text, ends)
    }

    fn collect_coalesced_spans<T>(
        &self,
        skip_empty: bool,
        mut append_to_last: impl FnMut(&mut T, &str),
        mut make_item: impl FnMut(&str, &StyleMeta) -> T,
    ) -> Vec<T> {
        let mut out: Vec<T> = Vec::new();
        let mut last_meta: Option<StyleMeta> = None;
        for span in self.iter() {
            let text = span.text.as_str();
            if skip_empty && text.is_empty() {
                continue;
            }
            if last_meta
                .as_ref()
                .is_some_and(|m| m.same_effective_values(&span.attributes))
            {
                if let Some(last) = out.last_mut() {
                    append_to_last(last, text);
                    continue;
                }
            }
            out.push(make_item(text, &span.attributes));
            last_meta = Some(span.attributes);
        }
        out
    }

    pub fn get_richtext_value(&self) -> LoroValue {
        self.check_cache();
        let ans = self.collect_coalesced_spans(
            false,
            |last: &mut LoroValue, text| {
                last.as_map_mut()
                    .unwrap()
                    .make_mut()
                    .get_mut("insert")
                    .unwrap()
                    .as_string_mut()
                    .unwrap()
                    .make_mut()
                    .push_str(text);
            },
            |text, attrs| {
                let attributes: LoroValue = attrs.to_value();
                let mut value = FxHashMap::default();
                value.insert("insert".into(), LoroValue::String(text.into()));
                if !attributes.as_map().unwrap().is_empty() {
                    value.insert("attributes".into(), attributes);
                }
                LoroValue::Map(value.into())
            },
        );
        LoroValue::List(ans.into())
    }

    pub(crate) fn to_text_delta(&self) -> Vec<crate::handler::TextDelta> {
        // Compare effective styles here; incremental diffs must keep null removals.
        self.collect_coalesced_spans(
            true,
            |last, text| {
                if let crate::handler::TextDelta::Insert { insert, .. } = last {
                    insert.push_str(text);
                }
            },
            |text, attrs| crate::handler::TextDelta::Insert {
                insert: text.to_string(),
                attributes: attrs.to_option_map_without_null_value(),
            },
        )
    }

    #[cfg(test)]
    #[allow(unused)]
    pub(crate) fn debug(&self) {
        dbg!(&self.tree);
        dbg!(&self.style_ranges);
    }

    #[inline(always)]
    pub fn len_unicode(&self) -> usize {
        self.tree.root_cache().unicode_len as usize
    }

    #[inline(always)]
    pub fn len_utf16(&self) -> usize {
        self.tree.root_cache().utf16_len as usize
    }

    #[inline(always)]
    pub fn len_utf8(&self) -> usize {
        self.tree.root_cache().bytes as usize
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.tree.root_cache().entity_len == 0
    }

    #[inline(always)]
    pub fn len_entity(&self) -> usize {
        self.tree.root_cache().entity_len as usize
    }

    #[inline(always)]
    pub(crate) fn content_node_len(&self) -> usize {
        self.tree.node_len()
    }

    pub fn diagnose(&self) {
        println!(
            "rope_nodes: {}, style_nodes: {}, text_len: {}",
            self.tree.node_len(),
            self.style_ranges
                .as_ref()
                .map(|x| x.node_len())
                .unwrap_or(0),
            self.tree.root_cache().bytes
        );
    }

    /// Check if the content and style ranges are consistent.
    ///
    /// Panic if inconsistent.
    pub(crate) fn check_consistency_between_content_and_style_ranges(&self) {
        #[cfg(debug_assertions)]
        match &self.style_ranges {
            Some(s) => s.verify_against_tree(&self.tree),
            None => StyleRangeMap::assert_tree_has_no_styles(&self.tree),
        }
    }

    /// Every end anchor must follow its start anchor. A start anchor may lack its end.
    pub(crate) fn check_style_anchors_appear_in_pairs(&self) {
        if !cfg!(any(debug_assertions, test)) {
            return;
        }

        let mut start_ops: FxHashSet<&Arc<StyleOp>> = Default::default();
        for item in self.iter_chunk() {
            match item {
                RichtextStateChunk::Text(_) => {}
                RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                    AnchorType::Start => {
                        start_ops.insert(style);
                    }
                    AnchorType::End => {
                        assert!(start_ops.remove(style), "End anchor without start anchor");
                    }
                },
            }
        }
        // A start anchor without its end is allowed: a version can hold a mark's
        // `StyleStart` op but not its `StyleEnd` op (loro-dev/loro#1165).
        let _ = start_ops;
    }

    /// Lockstep two-pointer walk over content chunks (`cursors`) and covering style
    /// spans (`entity_range`), without allocating a boxed iterator.
    fn iter_range_by_cursors(
        &self,
        cursors: Option<Range<Cursor>>,
        entity_range: Range<usize>,
    ) -> impl Iterator<Item = RangeSlice<'_>> + '_ {
        let non_empty = !entity_range.is_empty();
        let mut content_iter = cursors
            .filter(|_| non_empty)
            .map(|r| self.tree.iter_range(r))
            .into_iter()
            .flatten();
        let mut style_iter = self
            .style_ranges
            .as_ref()
            .filter(|_| non_empty)
            .map(|x| x.iter_range(entity_range))
            .into_iter()
            .flatten();

        let mut cur_style: &Styles = &EMPTY_STYLES;
        let mut style_left_len = 0usize;
        let mut chunk = None;
        let mut offset = 0usize;
        let mut chunk_left_len = 0usize;

        std::iter::from_fn(move || {
            while chunk_left_len == 0 {
                chunk = content_iter.next();
                let c = chunk.as_ref()?;
                let len = c.elem.rle_len();
                offset = c.start.unwrap_or(0);
                let end = c.end.map(|v| v.min(len)).unwrap_or(len);
                chunk_left_len = end.saturating_sub(offset);
            }

            while style_left_len == 0 {
                if let Some(x) = style_iter.next() {
                    let s = x.start.unwrap_or(0);
                    let e = x.end.map(|v| v.min(x.elem.len)).unwrap_or(x.elem.len);
                    style_left_len = e.saturating_sub(s);
                    cur_style = &x.elem.styles;
                } else {
                    style_left_len = usize::MAX;
                    cur_style = &EMPTY_STYLES;
                }
            }

            let iter_len = chunk_left_len.min(style_left_len);
            let chunk_offset = offset;
            chunk_left_len -= iter_len;
            offset += iter_len;
            style_left_len -= iter_len;

            Some(RangeSlice {
                chunk: chunk.as_ref()?.elem,
                styles: cur_style,
                chunk_offset,
                entity_len: iter_len,
            })
        })
    }

    /// Iter style ranges in the given range in entity index
    pub(crate) fn iter_range(
        &self,
        range: impl RangeBounds<usize>,
    ) -> impl Iterator<Item = IterRangeItem<'_>> + '_ {
        self.check_cache();
        let start = match range.start_bound() {
            Bound::Included(x) => *x,
            Bound::Excluded(x) => x + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(x) => x + 1,
            Bound::Excluded(x) => *x,
            Bound::Unbounded => self.len_entity(),
        };
        assert!(end > start);
        assert!(end <= self.len_entity());

        let start_cursor = self.tree.query::<EntityQuery>(&start).unwrap().cursor;
        let end_cursor = self.tree.query::<EntityQuery>(&end).unwrap().cursor;
        self.iter_range_by_cursors(Some(start_cursor..end_cursor), start..end)
            .map(|item| IterRangeItem {
                chunk: item.chunk,
                styles: item.styles,
                entity_len: item.entity_len,
                event_len: item
                    .chunk
                    .entity_range_to_event_range(
                        item.chunk_offset..item.chunk_offset + item.entity_len,
                    )
                    .len(),
            })
    }

    /// The chunks covering entities `start..start + len`, sliced at both ends.
    /// Costs `O(log n + k)` for `k` chunks. Used by the import undo log
    /// (`state/undo_log.rs`) to keep what a diff deletes.
    pub(crate) fn chunks_in_entity_range(
        &self,
        start: usize,
        len: usize,
    ) -> Vec<RichtextStateChunk> {
        if len == 0 {
            return Vec::new();
        }
        assert!(start + len <= self.len_entity());
        let from = self.tree.query::<EntityQuery>(&start).unwrap();
        let to = self.tree.query::<EntityQuery>(&(start + len)).unwrap();
        let mut ans = Vec::new();
        for item in self.tree.iter_range(from.cursor..to.cursor) {
            let chunk_len = item.elem.rle_len();
            let a = item.start.unwrap_or(0);
            let b = item.end.map(|v| v.min(chunk_len)).unwrap_or(chunk_len);
            if b <= a {
                continue;
            }
            if a == 0 && b == chunk_len {
                ans.push(item.elem.clone());
            } else {
                ans.push(item.elem.slice(a..b));
            }
        }
        debug_assert_eq!(ans.iter().map(|c| c.rle_len()).sum::<usize>(), len);
        ans
    }

    pub(crate) fn get_stable_position_at_event_index(
        &self,
        pos: usize,
        kind: PosType,
    ) -> Option<ID> {
        self.check_cache();
        if pos >= self.len(kind) {
            return None;
        }

        assert!(
            matches!(kind, PosType::Event | PosType::Unicode),
            "stable text positions use event or Unicode indices"
        );
        let cursor = self.query_cursor(pos, kind)?;

        // A WASM event index is a UTF-16 offset. The tree query rounds an
        // offset inside a surrogate pair down to the scalar's start, so
        // compare it back to reject non-boundaries before selecting an ID.
        if self.get_index_from_cursor(cursor, kind)? != pos {
            return None;
        }

        let range_len = if kind == PosType::Event && cfg!(feature = "wasm") {
            self.get_char_by_event_index(pos).ok()?.len_utf16()
        } else {
            1
        };
        let v = &self.get_text_entity_ranges(pos, range_len, kind).unwrap();
        let a = v.first()?;
        Some(a.id_start)
    }

    pub(crate) fn len_event(&self) -> usize {
        self.check_cache();
        if cfg!(feature = "wasm") {
            self.len_utf16()
        } else {
            self.len_unicode()
        }
    }

    pub(crate) fn len(&self, pos_type: PosType) -> usize {
        self.check_cache();
        match pos_type {
            PosType::Unicode => self.len_unicode(),
            PosType::Utf16 => self.len_utf16(),
            PosType::Entity => self.len_entity(),
            PosType::Event => self.len_event(),
            PosType::Bytes => self.len_utf8(),
        }
    }

    /// If an offset splits a Unicode scalar, return its bounds in the caller's
    /// units. Callers check out-of-bounds positions separately.
    fn split_code_point(&self, pos: usize, pos_type: PosType) -> Option<Range<usize>> {
        if !matches!(
            resolve_event_pos_type(pos_type),
            PosType::Bytes | PosType::Utf16
        ) {
            return None;
        }
        let len = self.len(pos_type);
        if pos == 0 || pos >= len || len == self.len_unicode() {
            return None;
        }
        // ByteQuery and Utf16Query round down to the scalar start. The cursor
        // offset counts scalars within this text chunk, so the next boundary
        // of a split scalar is always in the same chunk.
        let mut cursor = self.query_cursor(pos, pos_type).unwrap();
        let start = tree_index_from_cursor(&self.tree, cursor, pos_type);
        if start == pos {
            return None;
        }
        cursor.offset += 1;
        Some(start..tree_index_from_cursor(&self.tree, cursor, pos_type))
    }

    pub(crate) fn validate_boundary(&self, pos: usize, pos_type: PosType) -> LoroResult<()> {
        if self.split_code_point(pos, pos_type).is_none() {
            return Ok(());
        }
        Err(match resolve_event_pos_type(pos_type) {
            PosType::Bytes => LoroError::UTF8InUnicodeCodePoint { pos },
            PosType::Utf16 => LoroError::UTF16InUnicodeCodePoint { pos },
            _ => unreachable!(),
        })
    }

    /// Style ranges cover whole scalars, including partial selections (#1370).
    pub(crate) fn align_mark_range(&self, range: Range<usize>, pos_type: PosType) -> Range<usize> {
        let start = self
            .split_code_point(range.start, pos_type)
            .map_or(range.start, |r| r.start);
        let end = self
            .split_code_point(range.end, pos_type)
            .map_or(range.end, |r| r.end);
        start..end
    }
}

fn resolve_event_pos_type(pos_type: PosType) -> PosType {
    if pos_type == PosType::Event {
        if cfg!(feature = "wasm") {
            PosType::Utf16
        } else {
            PosType::Unicode
        }
    } else {
        pos_type
    }
}

fn entity_offset_to_pos_type_offset(
    pos_type: PosType,
    elem: &RichtextStateChunk,
    offset: usize,
) -> usize {
    if pos_type == PosType::Entity {
        return offset;
    }
    let RichtextStateChunk::Text(t) = elem else {
        return 0;
    };
    match resolve_event_pos_type(pos_type) {
        PosType::Bytes => t.unicode_offset_to_utf8(offset).unwrap(),
        PosType::Unicode => offset,
        PosType::Utf16 => t.unicode_offset_to_utf16(offset).unwrap(),
        PosType::Entity | PosType::Event => unreachable!(),
    }
}

fn pos_type_offset_to_entity_offset(
    pos_type: PosType,
    elem: &RichtextStateChunk,
    offset: usize,
) -> Option<usize> {
    if pos_type == PosType::Entity {
        return (offset <= elem.rle_len()).then_some(offset);
    }
    let RichtextStateChunk::Text(t) = elem else {
        return (offset == 0).then_some(0);
    };
    match resolve_event_pos_type(pos_type) {
        PosType::Bytes => t.utf8_offset_to_unicode(offset).ok(),
        PosType::Utf16 => t.utf16_offset_to_unicode(offset).ok(),
        PosType::Unicode => (offset < t.unicode_len() as usize).then_some(offset),
        PosType::Entity | PosType::Event => unreachable!(),
    }
}

pub(crate) struct DrainInfo {
    pub start_event_index: usize,
    pub end_event_index: usize,
    // entity range, event range
    pub affected_style_range: Option<(Range<usize>, Range<usize>)>,
}

struct RangeSlice<'a> {
    chunk: &'a RichtextStateChunk,
    styles: &'a Styles,
    chunk_offset: usize,
    entity_len: usize,
}

fn resolve_style_meta<'c, 's>(
    cached: &'c mut Option<(&'s Styles, StyleMeta)>,
    styles: &'s Styles,
) -> &'c StyleMeta {
    if !cached
        .as_ref()
        .is_some_and(|(p, _)| std::ptr::eq(*p, styles))
    {
        *cached = Some((
            styles,
            if styles.is_empty() {
                StyleMeta::default()
            } else {
                StyleMeta::from(styles)
            },
        ));
    }
    &cached.as_ref().unwrap().1
}

pub(crate) struct IterRangeItem<'a> {
    pub(crate) chunk: &'a RichtextStateChunk,
    pub(crate) styles: &'a Styles,
    pub(crate) entity_len: usize,
    pub(crate) event_len: usize,
}

#[cfg(test)]
mod insert_pos_cache_test;

#[cfg(test)]
mod test {
    use append_only_bytes::AppendOnlyBytes;
    use serde_json::json;

    use crate::{container::richtext::TextStyleInfoFlag, ToJson};

    use super::*;

    #[test]
    fn chunk_offsets_match_rust_string_boundaries() {
        let mixed = "aé文😀".repeat(129);
        for s in ["", "Loro", "é中文", "😀aé中𝄞x😀", &mixed] {
            let chunk = TextChunk::new(BytesSlice::from_bytes(s.as_bytes()), IdFull::new(2, 4, 8));
            let mut byte = 0;
            let mut unit = 0;
            for (i, c) in s.chars().enumerate() {
                let event = if cfg!(feature = "wasm") { unit } else { i };
                assert_eq!(chunk.entity_range_to_event_range(i..i), event..event);
                assert_eq!(chunk.unicode_slice(i, i), Ok(""));
                assert_eq!(chunk.char_at(i), Some(c));
                assert_eq!(chunk.unicode_offset_to_utf8(i), Some(byte));
                assert_eq!(chunk.unicode_offset_to_utf16(i), Some(unit));
                assert_eq!(chunk.utf8_offset_to_unicode(byte), Ok(i));
                assert_eq!(chunk.utf16_offset_to_unicode(unit), Ok(i));
                for j in 1..c.len_utf8() {
                    assert_eq!(chunk.utf8_offset_to_unicode(byte + j), Err(i));
                }
                if c.len_utf16() == 2 {
                    assert_eq!(chunk.utf16_offset_to_unicode(unit + 1), Err(i));
                }
                byte += c.len_utf8();
                unit += c.len_utf16();
            }
            let len = s.chars().count();
            assert_eq!(chunk.char_at(len), None);
            assert_eq!(chunk.unicode_offset_to_utf8(len), Some(byte));
            assert_eq!(chunk.unicode_offset_to_utf16(len), Some(unit));
            assert_eq!(chunk.utf8_offset_to_unicode(byte), Ok(len));
            assert_eq!(chunk.utf16_offset_to_unicode(unit), Ok(len));
        }
    }

    #[test]
    fn slicing_and_deleting_keep_chunk_lengths_and_ids() {
        let s = "😀aé中𝄞x😀";
        let id = IdFull::new(7, 11, 19);
        let chunk = TextChunk::new(BytesSlice::from_bytes(s.as_bytes()), id);
        let mut boundaries: Vec<_> = s.char_indices().map(|(byte, _)| byte).collect();
        boundaries.push(s.len());
        let check = |part: &TextChunk, expected: &str, offset: usize| {
            assert_eq!(part.as_str(), expected);
            assert_eq!(part.unicode_len() as usize, expected.chars().count());
            assert_eq!(part.utf16_len() as usize, expected.encode_utf16().count());
            assert_eq!(part.id_full(), id.inc(offset as i32));
        };
        for (start, &lo) in boundaries.iter().enumerate() {
            let mut left = chunk.clone();
            let right = left.split(start);
            check(&left, &s[..lo], 0);
            check(&right, &s[lo..], start);
            for (end, &hi) in boundaries.iter().enumerate().skip(start + 1) {
                let removed = &s[lo..hi];
                check(&chunk.slice(start..end), removed, start);
                assert_eq!(chunk.unicode_slice(start, end), Ok(removed));
                let mut left = chunk.clone();
                let (right, event_len) = left.delete_by_entity_index(start, end - start);
                let expected_len = if cfg!(feature = "wasm") {
                    removed.encode_utf16().count()
                } else {
                    end - start
                };
                assert_eq!(event_len, expected_len);
                if lo == 0 && hi < s.len() {
                    check(&left, &s[hi..], end);
                } else {
                    check(&left, &s[..lo], 0);
                }
                if lo > 0 && hi < s.len() {
                    check(&right.unwrap(), &s[hi..], end);
                } else {
                    assert!(right.is_none());
                }
            }
        }
    }

    #[derive(Debug, Default, Clone)]
    struct SimpleWrapper {
        state: RichtextState,
        bytes: AppendOnlyBytes,
    }

    impl SimpleWrapper {
        fn insert(&mut self, pos: usize, text: &str) {
            let start = self.bytes.len();
            self.bytes.push_str(text);
            {
                let state = &mut self.state;
                let text = self.bytes.slice(start..);
                let (entity_index, _) = state
                    .get_entity_index_for_text_insert(pos, PosType::Unicode)
                    .unwrap();
                state.insert_at_entity_index(entity_index, text, IdFull::new(0, 0, 0));
            };
        }

        fn delete(&mut self, pos: usize, len: usize) {
            let ranges = self
                .state
                .get_text_entity_ranges(pos, len, PosType::Unicode)
                .unwrap();
            for range in ranges.into_iter().rev() {
                self.state.drain_by_entity_index(
                    range.entity_start,
                    range.entity_end - range.entity_start,
                    None,
                );
            }
        }

        fn mark(&mut self, range: Range<usize>, style: Arc<StyleOp>) {
            let (start, _) = self
                .state
                .get_entity_index_for_text_insert(range.start, PosType::Unicode)
                .unwrap();
            let (end, _) = self
                .state
                .get_entity_index_for_text_insert(range.end, PosType::Unicode)
                .unwrap();
            self.state.mark_with_entity_index(start..end, style);
        }
    }

    fn bold(n: isize) -> Arc<StyleOp> {
        Arc::new(StyleOp::new_for_test(
            n,
            "bold",
            true.into(),
            TextStyleInfoFlag::BOLD,
        ))
    }

    fn comment(n: isize) -> Arc<StyleOp> {
        Arc::new(StyleOp::new_for_test(
            n,
            &format!("comment:{}", n),
            "comment".into(),
            TextStyleInfoFlag::COMMENT,
        ))
    }

    fn unbold(n: isize) -> Arc<StyleOp> {
        Arc::new(StyleOp::new_for_test(
            n,
            "bold",
            LoroValue::Null,
            TextStyleInfoFlag::BOLD.to_delete(),
        ))
    }

    fn link(n: isize) -> Arc<StyleOp> {
        Arc::new(StyleOp::new_for_test(
            n,
            "link",
            true.into(),
            TextStyleInfoFlag::LINK,
        ))
    }

    #[test]
    fn test() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, bold(0));
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": " World!"
                }
            ])
        );
        wrapper.mark(2..7, link(1));
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "He",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": "llo",
                    "attributes": {
                        "bold": true,
                        "link": true
                    }
                },
                {
                    "insert": " W",
                    "attributes": {
                        "link": true
                    }
                },
                {
                    "insert": "orld!"
                }

            ])
        );
    }

    #[test]
    fn delete_text() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        assert_eq!(wrapper.state.len_unicode(), 12);
        assert_eq!(wrapper.state.len_entity(), 12);
        wrapper.delete(0, 5);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": " World!"
                }
            ])
        );

        assert_eq!(wrapper.state.len_unicode(), 7);
        assert_eq!(wrapper.state.len_entity(), 7);
        wrapper.delete(1, 1);

        assert_eq!(wrapper.state.len_unicode(), 6);
        assert_eq!(wrapper.state.len_entity(), 6);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": " orld!"
                }
            ])
        );

        wrapper.delete(5, 1);
        assert_eq!(wrapper.state.len_unicode(), 5);
        assert_eq!(wrapper.state.len_entity(), 5);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": " orld"
                }
            ])
        );

        wrapper.delete(0, 5);
        assert_eq!(wrapper.state.len_unicode(), 0);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([])
        );
    }

    #[test]
    #[ignore]
    fn insert_cache_hit() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "H");
        wrapper.insert(1, "H");
        dbg!(&wrapper);
        wrapper.insert(2, "e");
        dbg!(&wrapper);
        wrapper.insert(3, "k");
        wrapper.state.diagnose();
    }

    #[test]
    fn bold_should_expand() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, bold(0));
        wrapper.insert(5, " Test");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello Test",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": " World!"
                }
            ])
        );
    }

    #[test]
    fn link_should_not_expand() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, link(0));
        wrapper.insert(5, " Test");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello",
                    "attributes": {
                        "link": true
                    }
                },
                {
                    "insert": " Test World!"
                },
            ])
        );
    }

    #[test]
    fn continuous_text_insert_should_be_merged() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello");
        wrapper.insert(5, " World!");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello World!"
                },
            ])
        );
    }

    #[test]
    fn continuous_text_insert_should_be_merged_and_have_bold() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello");
        wrapper.mark(0..5, bold(0));
        wrapper.insert(5, " World!");
        dbg!(&wrapper.state);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello World!",
                    "attributes": {
                        "bold": true
                    }
                },
            ])
        );
    }

    #[test]
    fn continuous_text_insert_should_not_be_merged_when_prev_is_link() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello");
        wrapper.mark(0..5, link(0));
        wrapper.insert(5, " World!");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello",
                    "attributes": {
                        "link": true
                    }
                },
                {

                    "insert": " World!",
                }
            ])
        );
    }

    #[test]
    fn delete_bold() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..12, bold(0));
        wrapper.mark(5..12, unbold(1));
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": " World!"
                }
            ])
        );
        wrapper.insert(5, "A");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "HelloA",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": " World!",
                }
            ])
        );

        wrapper.insert(0, "A");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "A",
                },
                {
                    "insert": "HelloA",
                    "attributes": {
                        "bold": true
                    }
                },
                {
                    "insert": " World!",
                }
            ])
        );
    }

    #[test]
    fn bold_and_link_at_the_same_place() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello");
        wrapper.mark(0..5, link(0));
        wrapper.mark(0..5, bold(1));
        wrapper.insert(5, "A");
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "Hello",
                    "attributes": {
                        "bold": true,
                        "link": true
                    }
                },
                {
                    "insert": "A",
                    "attributes": {
                        "bold": true,
                    }
                },
            ])
        );
    }

    #[test]
    fn test_comments() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, comment(0));
        wrapper.mark(1..6, comment(1));
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([
                {
                    "insert": "H",
                    "attributes": {
                        "comment:0": "comment",
                    },
                },
                {
                    "insert": "ello",
                    "attributes": {
                        "comment:0": "comment",
                        "comment:1": "comment",
                    },
                },

                {
                    "insert": " ",
                    "attributes": {
                        "comment:1": "comment",
                    },
                },
                {
                    "insert": "World!",
                }
            ])
        );
    }

    #[test]
    fn remove_style_anchors_should_also_delete_style() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, bold(0));
        let mut count = 0;
        wrapper.state.drain_by_entity_index(
            0,
            7,
            Some(&mut |span| {
                if matches!(span, RichtextStateChunk::Style { .. }) {
                    count += 1;
                }
            }),
        );

        assert_eq!(count, 2);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([{
                "insert": " World!"
            }])
        );
    }

    #[test]
    fn remove_start_anchor_should_remove_style() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(0..5, bold(0));
        wrapper.state.drain_by_entity_index(6, 1, None);
        wrapper.state.drain_by_entity_index(0, 1, None);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([{
                "insert": "Hello World!"
            }])
        );
    }

    #[test]
    fn remove_start_anchor_in_the_middle_should_remove_style() {
        let mut wrapper = SimpleWrapper::default();
        wrapper.insert(0, "Hello World!");
        wrapper.mark(2..5, bold(0));
        wrapper.state.drain_by_entity_index(6, 1, None);
        wrapper.state.drain_by_entity_index(1, 2, None);
        assert_eq!(
            wrapper.state.get_richtext_value().to_json_value(),
            json!([{
                "insert": "Hllo World!"
            }])
        );
    }
}
