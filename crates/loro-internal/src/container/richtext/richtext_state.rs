use append_only_bytes::BytesSlice;
use generic_btree::{
    rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
    BTree, BTreeTrait, Cursor, LeafIndex,
};
use loro_common::{
    Counter, IdFull, IdLp, IdSpan, InternalString, LoroError, LoroResult, LoroValue, ID,
};
use query::{ByteQuery, ByteQueryT};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{ser::SerializeStruct, Serialize};
use smallvec::SmallVec;
use std::{
    collections::BTreeMap,
    fmt::{Display, Formatter},
    ops::{Bound, RangeBounds},
};
use std::{
    ops::{Add, AddAssign, Range, Sub},
    str::Utf8Error,
    sync::Arc,
};
use tracing::instrument;

use crate::{
    container::richtext::style_range_map::EMPTY_STYLES,
    delta::{DeltaValue, StyleMeta},
    utils::query_by_len::{EntityIndexQueryWithEventIndex, IndexQueryWithEntityIndex, QueryByLen},
};

use self::query::{
    EntityQuery, EntityQueryT, EventIndexQuery, EventIndexQueryT, UnicodeQuery, UnicodeQueryT,
    Utf16Query, Utf16QueryT,
};

use super::{
    style_range_map::{
        ActiveStyle, Elem as StyleRangeElem, StartAnchor, StylePriority, StyleRangeMap, StyleValue,
        Styles,
    },
    AnchorType, RichtextSpan, StyleKey, StyleOp,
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
                    &|leaf| tree_entity_index_of_leaf(&self.text.tree, leaf),
                );
                if patches.len() == 1 && patches[0].0 == range {
                    let restored = patches[0].1.as_ref();
                    self.push_mark(StyleMark {
                        start: ev.start,
                        end: ev.end,
                        key: key.clone(),
                        value: restored.map_or(LoroValue::Null, |op| op.value.clone()),
                        restored: restored.map(|op| op.idlp()),
                    });
                } else {
                    for (sub_range, restored) in patches {
                        let sub_start = self.text.entity_index_to_event_index(sub_range.start);
                        let sub_end = self.text.entity_index_to_event_index(sub_range.end);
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
        self.ans
            .marks
            .sort_by(|a, b| (a.start, &a.key).cmp(&(b.start, &b.key)));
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

impl DeltaValue for RichtextStateChunk {
    fn value_extend(&mut self, other: Self) -> Result<(), Self> {
        Err(other)
    }

    fn take(&mut self, length: usize) -> Self {
        let mut right = self.split(length);
        std::mem::swap(self, &mut right);
        right
    }

    fn length(&self) -> usize {
        self.rle_len()
    }
}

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

    pub fn from_style(style: Arc<StyleOp>, anchor_type: AnchorType) -> Self {
        Self::Style { style, anchor_type }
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
    fn get_len(&self, pos_type: PosType) -> i32 {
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
    fn add_assign(&mut self, rhs: Self) {
        self.unicode_len += rhs.unicode_len;
        self.bytes += rhs.bytes;
        self.utf16_len += rhs.utf16_len;
        self.entity_len += rhs.entity_len;
    }
}

impl Add for PosCache {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self {
            bytes: self.bytes + rhs.bytes,
            unicode_len: self.unicode_len + rhs.unicode_len,
            utf16_len: self.utf16_len + rhs.utf16_len,
            entity_len: self.entity_len + rhs.entity_len,
        }
    }
}

impl Sub for PosCache {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        Self {
            bytes: self.bytes - rhs.bytes,
            unicode_len: self.unicode_len - rhs.unicode_len,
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

pub(crate) struct RichtextTreeTrait;

#[derive(Debug)]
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

impl BTreeTrait for RichtextTreeTrait {
    type Elem = RichtextStateChunk;

    type Cache = PosCache;

    type CacheDiff = PosCache;

    fn calc_cache_internal(
        cache: &mut Self::Cache,
        caches: &[generic_btree::Child<Self>],
    ) -> Self::CacheDiff {
        let mut new_cache = PosCache::default();
        for child in caches {
            new_cache += child.cache;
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
    fn get_elem_cache(elem: &Self::Elem) -> Self::Cache {
        match elem {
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
        }
    }

    #[inline(always)]
    fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff {
        *cache
    }

    #[inline(always)]
    fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff {
        PosCache {
            bytes: cache_lhs.bytes - cache_rhs.bytes,
            unicode_len: cache_lhs.unicode_len - cache_rhs.unicode_len,
            utf16_len: cache_lhs.utf16_len - cache_rhs.utf16_len,
            entity_len: cache_lhs.entity_len - cache_rhs.entity_len,
        }
    }
}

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

    pub(super) struct UnicodeQueryT;
    pub(super) type UnicodeQuery = IndexQuery<UnicodeQueryT, RichtextTreeTrait>;

    impl QueryByLen<RichtextTreeTrait> for UnicodeQueryT {
        fn get_cache_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.unicode_len as usize
        }

        fn get_elem_len(elem: &<RichtextTreeTrait as BTreeTrait>::Elem) -> usize {
            match elem {
                RichtextStateChunk::Text(s) => s.rle_len(),
                RichtextStateChunk::Style { .. } => 0,
            }
        }

        fn get_offset_and_found(
            left: usize,
            elem: &<RichtextTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            match elem {
                RichtextStateChunk::Text(s) => {
                    if s.rle_len() >= left {
                        return (left, true);
                    }

                    (left, false)
                }
                RichtextStateChunk::Style { .. } => (1, false),
            }
        }

        fn get_cache_entity_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.entity_len as usize
        }
    }

    pub(crate) struct Utf16QueryT;
    pub(crate) type Utf16Query = IndexQuery<Utf16QueryT, RichtextTreeTrait>;

    impl QueryByLen<RichtextTreeTrait> for Utf16QueryT {
        fn get_cache_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.utf16_len as usize
        }

        fn get_elem_len(elem: &<RichtextTreeTrait as BTreeTrait>::Elem) -> usize {
            match elem {
                RichtextStateChunk::Text(s) => s.utf16_len() as usize,
                RichtextStateChunk::Style { .. } => 0,
            }
        }

        fn get_offset_and_found(
            left: usize,
            elem: &<RichtextTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            match elem {
                RichtextStateChunk::Text(s) => {
                    if left == 0 {
                        return (0, true);
                    }

                    // Allow left to not at the correct utf16 boundary. If so fallback to the last position.
                    // TODO: if we remove the use of query(pos-1), we won't need this fallback behavior
                    // WARNING: Unable to report error!!!
                    let offset = s.utf16_offset_to_unicode(left).unwrap_or_else(|e| e);
                    (offset, true)
                }
                RichtextStateChunk::Style { .. } => (1, false),
            }
        }

        fn get_cache_entity_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.entity_len as usize
        }
    }

    pub(super) struct EntityQueryT;
    pub(super) type EntityQuery = IndexQuery<EntityQueryT, RichtextTreeTrait>;

    impl QueryByLen<RichtextTreeTrait> for EntityQueryT {
        fn get_cache_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.entity_len as usize
        }

        fn get_elem_len(elem: &<RichtextTreeTrait as BTreeTrait>::Elem) -> usize {
            match elem {
                RichtextStateChunk::Text(s) => s.rle_len(),
                RichtextStateChunk::Style { .. } => 1,
            }
        }

        fn get_offset_and_found(
            left: usize,
            elem: &<RichtextTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            match elem {
                RichtextStateChunk::Text(s) => {
                    if s.rle_len() >= left {
                        return (left, true);
                    }

                    (left, false)
                }
                RichtextStateChunk::Style { .. } => {
                    if left == 0 {
                        return (0, true);
                    }

                    (left, false)
                }
            }
        }

        fn get_cache_entity_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.entity_len as usize
        }
    }

    pub(super) struct ByteQueryT;
    pub(super) type ByteQuery = IndexQuery<ByteQueryT, RichtextTreeTrait>;
    impl QueryByLen<RichtextTreeTrait> for ByteQueryT {
        fn get_cache_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.bytes as usize
        }
        fn get_elem_len(elem: &<RichtextTreeTrait as BTreeTrait>::Elem) -> usize {
            match elem {
                RichtextStateChunk::Text(s) => s.utf8_len() as usize,
                RichtextStateChunk::Style { .. } => 0,
            }
        }

        fn get_offset_and_found(
            left: usize,
            elem: &<RichtextTreeTrait as BTreeTrait>::Elem,
        ) -> (usize, bool) {
            match elem {
                RichtextStateChunk::Text(s) => {
                    if left == 0 {
                        return (0, true);
                    }

                    // Allow left to not at the correct utf16 boundary. If so fallback to the last position.
                    // TODO: if we remove the use of query(pos-1), we won't need this fallback behavior
                    // WARNING: Unable to report error!!!
                    let offset = s.utf8_offset_to_unicode(left).unwrap_or_else(|e| e);
                    (offset, true)
                }
                RichtextStateChunk::Style { .. } => (1, false),
            }
        }

        fn get_cache_entity_len(cache: &<RichtextTreeTrait as BTreeTrait>::Cache) -> usize {
            cache.entity_len as usize
        }
    }
}

/// Whether new text inserted right in front of this anchor stays in front of
/// it: the start of an unmark (case 1 of `find_best_insert_pos`), or an anchor
/// that prefers inserts before it (case 2).
fn insert_stays_before_anchor(style: &StyleOp, anchor_type: AnchorType) -> bool {
    (anchor_type == AnchorType::Start && (style.value.is_null() || style.value.is_false()))
        || style.info.prefer_insert_before(anchor_type)
}

fn tree_leaf_at_entity(tree: &BTree<RichtextTreeTrait>, pos: usize) -> Option<LeafIndex> {
    let q = tree.query::<EntityQuery>(&pos)?;
    tree.prefer_right(q.cursor).map(|c| c.leaf)
}

fn tree_entity_index_of_leaf(tree: &BTree<RichtextTreeTrait>, leaf: LeafIndex) -> usize {
    let mut index = 0;
    tree.visit_previous_caches(Cursor { leaf, offset: 0 }, |cache| match cache {
        generic_btree::PreviousCache::NodeCache(c) => {
            index += c.entity_len as usize;
        }
        generic_btree::PreviousCache::PrevSiblingElem(c) => {
            index += c.rle_len();
        }
        generic_btree::PreviousCache::ThisElemAndOffset { offset, .. } => {
            index += offset;
        }
    });
    index
}

fn tree_scan_start_anchors_in_range(
    tree: &BTree<RichtextTreeTrait>,
    range: Range<usize>,
    key: &StyleKey,
    out: &mut Vec<StylePriority>,
) {
    if range.is_empty() || tree.is_empty() {
        return;
    }
    let Some(start) = tree.query::<EntityQuery>(&range.start) else {
        return;
    };
    let Some(end) = tree.query::<EntityQuery>(&range.end) else {
        return;
    };
    for span in tree.iter_range(start.cursor..end.cursor) {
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
                out.push(StylePriority::from(style.as_ref()));
            }
        }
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
        unclosed_start_ids: &FxHashMap<ID, usize>,
    ) -> Self {
        let tree: BTree<RichtextTreeTrait> = chunks.collect();
        if !has_closed_styles && unclosed_start_ids.is_empty() {
            return Self {
                tree,
                style_ranges: None,
                cached_cursor: None,
            };
        }

        let mut active_sets: FxHashMap<StyleKey, BTreeMap<StylePriority, Arc<StyleOp>>> =
            FxHashMap::default();
        let mut cur_styles = Styles::default();
        let mut elems: Vec<StyleRangeElem> = Vec::new();
        let mut total_len: usize = 0;
        let mut active_by_key: FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>> =
            FxHashMap::default();
        let mut active_count: usize = 0;
        let mut start_leaves: FxHashMap<ID, LeafIndex> = FxHashMap::default();
        let mut unclosed_starts: FxHashMap<ID, LeafIndex> = FxHashMap::default();

        #[inline]
        fn push_run(elems: &mut Vec<StyleRangeElem>, len: usize, styles: &Styles) {
            if len == 0 {
                return;
            }
            if let Some(last) = elems.last_mut() {
                if last.styles == *styles {
                    last.len += len;
                    return;
                }
            }
            elems.push(StyleRangeElem {
                styles: styles.clone(),
                len,
            });
        }

        let mut cursor = tree.first_leaf().map(|leaf| Cursor { leaf, offset: 0 });
        while let Some(c) = cursor {
            let chunk = tree.get_elem(c.leaf).unwrap();
            match chunk {
                RichtextStateChunk::Text(t) => {
                    let len = t.rle_len();
                    push_run(&mut elems, len, &cur_styles);
                    total_len += len;
                }
                RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                    AnchorType::Start => {
                        let id = style.id();
                        if unclosed_start_ids.contains_key(&id) {
                            unclosed_starts.insert(id, c.leaf);
                            push_run(&mut elems, 1, &cur_styles);
                        } else {
                            start_leaves.insert(id, c.leaf);
                            let key = style.get_style_key();
                            let prio = StylePriority::from(style.as_ref());
                            let set = active_sets.entry(key.clone()).or_default();
                            set.insert(prio, style.clone());
                            match cur_styles.get_mut(&key) {
                                Some(existing) => {
                                    if style.as_ref() > existing.winner().as_ref() {
                                        *existing = StyleValue::new(style.clone());
                                    }
                                }
                                None => {
                                    cur_styles.insert(key, StyleValue::new(style.clone()));
                                }
                            }
                            push_run(&mut elems, 1, &cur_styles);
                        }
                        total_len += 1;
                    }
                    AnchorType::End => {
                        // End anchor is still covered by its own style.
                        push_run(&mut elems, 1, &cur_styles);
                        total_len += 1;

                        let id = style.id();
                        let start_leaf = start_leaves
                            .remove(&id)
                            .expect("Style start not found during bulk load");
                        let key = style.get_style_key();
                        let prio = StylePriority::from(style.as_ref());
                        let prev = active_by_key.entry(key.clone()).or_default().insert(
                            prio,
                            ActiveStyle {
                                op: style.clone(),
                                start: StartAnchor::Leaf(start_leaf),
                                end_leaf: c.leaf,
                            },
                        );
                        if prev.is_none() {
                            active_count += 1;
                        }
                        if let Some(set) = active_sets.get_mut(&key) {
                            set.remove(&prio);
                            if let Some((_, new_winner)) = set.last_key_value() {
                                cur_styles.insert(key, StyleValue::new(new_winner.clone()));
                            } else {
                                cur_styles.remove(&key);
                                active_sets.remove(&key);
                            }
                        }
                    }
                },
            }
            cursor = tree.next_elem(c);
        }

        let style_ranges = StyleRangeMap::from_bulk_parts(
            elems,
            total_len,
            active_by_key,
            active_count,
            unclosed_starts,
        );

        Self {
            tree,
            style_ranges: Some(Box::new(style_ranges)),
            cached_cursor: None,
        }
    }

    pub(crate) fn unclosed_start_entity_and_event_index(&self, id: ID) -> Option<(usize, usize)> {
        let leaf = self.style_ranges.as_ref()?.unclosed_start_leaf(id)?;
        let cursor = Cursor { leaf, offset: 0 };
        let entity_index = self.get_index_from_cursor(cursor, PosType::Entity)?;
        let event_index = self.get_index_from_cursor(cursor, PosType::Event)?;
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

    pub(crate) fn range_has_style_key(&mut self, range: Range<usize>, key: &StyleKey) -> bool {
        self.check_cache();
        let result = match self.style_ranges.as_ref() {
            Some(s) => s.range_contains_key(range, key),
            None => false,
        };
        self.check_cache();
        result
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
        let result = match self.style_ranges.as_ref() {
            Some(s) => s.range_has_key_value(range, key, value),
            None => false,
        };
        self.check_cache();
        result
    }

    /// Return the entity range and text styles at the given range.
    /// If in the target range the leaves are not in the same span, the returned styles would be None
    pub(crate) fn get_entity_range_and_text_styles_at_range(
        &mut self,
        range: Range<usize>,
        pos_type: PosType,
    ) -> (Range<usize>, Option<&Styles>) {
        self.check_cache();
        let result = {
            if self.tree.is_empty() {
                return (0..0, None);
            }

            let (start, _) = self
                .get_entity_index_for_text_insert(range.start, pos_type)
                .unwrap();
            let (end, _) = self
                .get_entity_index_for_text_insert(range.end, pos_type)
                .unwrap();
            if self.has_styles() {
                (
                    start..end,
                    self.style_ranges
                        .as_ref()
                        .unwrap()
                        .get_styles_of_range(start..end),
                )
            } else {
                (start..end, None)
            }
        };
        self.check_cache();
        result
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
        let result = {
            if !self.has_styles() {
                return Default::default();
            }

            let tree = &self.tree;
            self.style_ranges
                .as_ref()
                .unwrap()
                .get_styles_for_insert_with_resolver(
                    entity_index,
                    |pos| tree_leaf_at_entity(tree, pos),
                    |leaf| tree_entity_index_of_leaf(tree, leaf),
                )
        };
        self.check_cache();
        result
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
                let tree = &self.tree;
                style_ranges.insert_with_resolver(
                    entity_index,
                    elem.rle_len(),
                    |pos| tree_leaf_at_entity(tree, pos),
                    |leaf| tree_entity_index_of_leaf(tree, leaf),
                );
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

    /// This is used to accept changes from DiffCalculator.
    ///
    /// Return (event_index, styles)
    pub(crate) fn insert_elem_at_entity_index(
        &mut self,
        entity_index: usize,
        elem: RichtextStateChunk,
    ) -> (usize, &Styles) {
        self.clear_cache();
        let result = {
            debug_assert!(
                entity_index <= self.len_entity(),
                "entity_index={} len={} self={:#?}",
                entity_index,
                self.len_entity(),
                &self
            );

            let (c, f) = self
                .tree
                .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&entity_index);
            let cursor = c.map(|x| x.cursor);
            let event_index = f.event_index;
            self.clear_cache();

            let style_anchor_info = match &elem {
                RichtextStateChunk::Style { style, anchor_type } => {
                    Some((style.clone(), *anchor_type))
                }
                RichtextStateChunk::Text(_) => None,
            };
            let elem_len = elem.rle_len();

            if let Some((style, anchor_type)) = style_anchor_info {
                if let Some(style_ranges) = self.style_ranges.as_mut() {
                    let tree = &self.tree;
                    style_ranges.insert_with_resolver(
                        entity_index,
                        elem_len,
                        |pos| tree_leaf_at_entity(tree, pos),
                        |leaf| tree_entity_index_of_leaf(tree, leaf),
                    );
                }
                let inserted_cursor = match cursor {
                    Some(cursor) => self.tree.insert_by_path(cursor, elem).0,
                    None => self.tree.push(elem),
                };
                debug_assert!(matches!(
                    self.tree.get_elem(inserted_cursor.leaf),
                    Some(RichtextStateChunk::Style { .. })
                ));
                let style_ranges = self.ensure_style_ranges_mut();
                match anchor_type {
                    AnchorType::Start => {
                        style_ranges.record_start_anchor(&style, inserted_cursor.leaf);
                    }
                    AnchorType::End => {
                        style_ranges.record_end_anchor(&style, inserted_cursor.leaf);
                    }
                }
                let ev = if cursor.is_some() { event_index } else { 0 };
                (ev, &*EMPTY_STYLES)
            } else {
                let styles_tree = &self.tree;
                let style_ranges = &mut self.style_ranges;
                let has_cursor = cursor.is_some();
                match cursor {
                    Some(cursor) => {
                        let styles = style_ranges
                            .as_mut()
                            .map(|x| {
                                x.insert_with_resolver(
                                    entity_index,
                                    elem_len,
                                    |pos| tree_leaf_at_entity(styles_tree, pos),
                                    |leaf| tree_entity_index_of_leaf(styles_tree, leaf),
                                )
                            })
                            .unwrap_or(&EMPTY_STYLES);
                        let _ = styles;
                        self.tree.insert_by_path(cursor, elem);
                    }
                    None => {
                        if let Some(x) = style_ranges.as_mut() {
                            x.insert_with_resolver(
                                entity_index,
                                elem_len,
                                |pos| tree_leaf_at_entity(styles_tree, pos),
                                |leaf| tree_entity_index_of_leaf(styles_tree, leaf),
                            );
                        }
                        self.tree.push(elem);
                    }
                }
                let styles = if let Some(x) = self.style_ranges.as_ref().filter(|x| x.has_style()) {
                    x.get_styles_of_range(entity_index..entity_index + elem_len)
                        .unwrap_or(&EMPTY_STYLES)
                } else {
                    &EMPTY_STYLES
                };
                (if has_cursor { event_index } else { 0 }, styles)
            }
        };
        result
    }

    /// Convert cursor position to event index:
    ///
    /// - If feature="wasm", index is utf16 index,
    /// - If feature!="wasm", index is unicode index,
    pub(crate) fn cursor_to_event_index(&self, cursor: Cursor) -> usize {
        self.check_cache();
        let result = self.get_index_from_cursor(cursor, PosType::Event).unwrap();
        self.check_cache();
        result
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

    pub(crate) fn cursor_to_unicode_index(&self, cursor: Cursor) -> usize {
        self.check_cache();
        let result = self
            .get_index_from_cursor(cursor, PosType::Unicode)
            .unwrap();
        self.check_cache();
        result
    }

    /// This method only updates `style_ranges`.
    /// When this method is called, the style start anchor and the style end anchor should already have been inserted.
    pub(crate) fn annotate_style_range(&mut self, range: Range<usize>, style: Arc<StyleOp>) {
        self.check_cache();
        self.clear_cache();
        self.ensure_style_ranges_mut().annotate(range, style, None);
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
    ) -> impl Iterator<Item = (StyleMeta, usize)> + '_ {
        self.check_cache();
        self.clear_cache();
        let mut ranges_in_entity_index: Vec<(StyleMeta, Range<usize>)> = Vec::new();
        let mut start = range.start;
        let end = range.end;
        self.ensure_style_ranges_mut().annotate(
            range,
            style,
            Some(&mut |s, len| {
                let range = start..start + len;
                start += len;
                ranges_in_entity_index.push((s.into(), range));
            }),
        );

        assert_eq!(ranges_in_entity_index.last().unwrap().1.end, end);
        let mut converter = ContinuousIndexConverter::new(self);
        let result = ranges_in_entity_index
            .into_iter()
            .filter_map(move |(meta, range)| {
                let start = converter.convert_entity_index_to_event_index(range.start);
                let end = converter.convert_entity_index_to_event_index(range.end);
                if end == start {
                    return None;
                }

                Some((meta, end - start))
            });
        self.check_cache();
        result
    }

    /// init style ranges if not initialized
    fn ensure_style_ranges_mut(&mut self) -> &mut StyleRangeMap {
        self.clear_cache();
        let result = {
            if self.style_ranges.is_none() {
                self.style_ranges = Some(Box::default());
            }

            self.style_ranges.as_mut().unwrap()
        };
        result
    }

    pub(crate) fn get_char_by_event_index(&self, pos: usize) -> Result<char, ()> {
        self.check_cache();
        let result = {
            let cursor = self.tree.query::<EventIndexQuery>(&pos).unwrap().cursor;
            let Some(RichtextStateChunk::Text(text)) = self.tree.get_elem(cursor.leaf) else {
                return Err(());
            };
            // Every query returns a scalar offset within the leaf, including UTF-16 queries.
            text.char_at(cursor.offset).ok_or(())
        };
        self.check_cache();
        result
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

    fn get_entity_index_from_path(&self, right: generic_btree::Cursor) -> usize {
        self.get_index_from_cursor(right, PosType::Entity).unwrap()
    }

    pub fn get_index_from_cursor(
        &self,
        cursor: generic_btree::Cursor,
        pos_type: PosType,
    ) -> Option<usize> {
        let mut index = 0;
        self.tree
            .visit_previous_caches(cursor, |cache| match cache {
                generic_btree::PreviousCache::NodeCache(c) => {
                    index += c.get_len(pos_type) as usize;
                }
                generic_btree::PreviousCache::PrevSiblingElem(c) => {
                    index += c.len_with(pos_type);
                }
                generic_btree::PreviousCache::ThisElemAndOffset { elem, offset } => {
                    if offset != 0 {
                        index += entity_offset_to_pos_type_offset(pos_type, elem, offset)
                    }
                }
            });

        Some(index)
    }

    pub(crate) fn get_text_entity_ranges(
        &self,
        pos: usize,
        len: usize,
        pos_type: PosType,
    ) -> LoroResult<EntityRanges> {
        self.check_cache();
        let result = {
            if self.tree.is_empty() {
                return Ok(EntityRanges::new());
            }

            if len == 0 {
                return Ok(EntityRanges::new());
            }

            if pos + len > self.len(pos_type) {
                return Ok(EntityRanges::new());
            }

            let mut ans: EntityRanges = SmallVec::new();
            let (start, end) = match pos_type {
                PosType::Bytes => (
                    self.tree.query::<ByteQuery>(&pos).unwrap().cursor,
                    self.tree
                        .query::<query::EndQuery<ByteQueryT>>(&(pos + len))
                        .unwrap()
                        .cursor,
                ),
                PosType::Unicode => (
                    self.tree.query::<UnicodeQuery>(&pos).unwrap().cursor,
                    self.tree
                        .query::<query::EndQuery<UnicodeQueryT>>(&(pos + len))
                        .unwrap()
                        .cursor,
                ),
                PosType::Utf16 => (
                    self.tree.query::<Utf16Query>(&pos).unwrap().cursor,
                    self.tree
                        .query::<query::EndQuery<Utf16QueryT>>(&(pos + len))
                        .unwrap()
                        .cursor,
                ),
                PosType::Entity => (
                    self.tree.query::<EntityQuery>(&pos).unwrap().cursor,
                    self.tree.query::<EntityQuery>(&(pos + len)).unwrap().cursor,
                ),
                PosType::Event => (
                    self.tree.query::<EventIndexQuery>(&pos).unwrap().cursor,
                    self.tree
                        .query::<query::EndQuery<EventIndexQueryT>>(&(pos + len))
                        .unwrap()
                        .cursor,
                ),
            };

            // TODO: assert end cursor is valid
            let mut entity_index = self.get_entity_index_from_path(start);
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

            Ok(ans)
        };
        self.check_cache();
        result
    }

    pub(crate) fn get_text_slice_by_event_index(
        &self,
        pos: usize,
        len: usize,
    ) -> LoroResult<String> {
        self.check_cache();
        let result = {
            if self.tree.is_empty() {
                return Ok(String::new());
            }

            if len == 0 {
                return Ok(String::new());
            }

            if pos + len > self.len_event() {
                return Err(LoroError::OutOfBound {
                    pos: pos + len,
                    len: self.len_event(),
                    info: format!("Position: {}:{}", file!(), line!()).into_boxed_str(),
                });
            }

            let mut ans = String::new();
            let (start, end) = (
                self.tree.query::<EventIndexQuery>(&pos).unwrap().cursor,
                self.tree
                    .query::<query::EndQuery<EventIndexQueryT>>(&(pos + len))
                    .unwrap()
                    .cursor,
            );

            for span in self.tree.iter_range(start..end) {
                let start = span.start.unwrap_or(0);
                let end = span.end.unwrap_or(span.elem.rle_len());
                if end == 0 {
                    break;
                }

                if let RichtextStateChunk::Text(s) = span.elem {
                    match s.unicode_slice(start, end) {
                        Ok(x) => ans.push_str(x),
                        Err(()) => {
                            return Err(LoroError::UTF16InUnicodeCodePoint { pos: pos + len })
                        }
                    }
                }
            }

            Ok(ans)
        };
        self.check_cache();
        result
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
        let result = {
            // 1. Convert start/end pos to cursors
            let (start_query, end_query) = match pos_type {
                PosType::Event => (
                    self.tree.query::<EventIndexQuery>(&start_index),
                    self.tree
                        .query::<query::EndQuery<EventIndexQueryT>>(&end_index),
                ),
                PosType::Bytes => (
                    self.tree.query::<ByteQuery>(&start_index),
                    self.tree.query::<query::EndQuery<ByteQueryT>>(&end_index),
                ),
                PosType::Unicode => (
                    self.tree.query::<UnicodeQuery>(&start_index),
                    self.tree
                        .query::<query::EndQuery<UnicodeQueryT>>(&end_index),
                ),
                PosType::Utf16 => (
                    self.tree.query::<Utf16Query>(&start_index),
                    self.tree.query::<query::EndQuery<Utf16QueryT>>(&end_index),
                ),
                PosType::Entity => (
                    self.tree.query::<EntityQuery>(&start_index),
                    self.tree.query::<EntityQuery>(&end_index),
                ),
            };

            let start_cursor = start_query
                .ok_or(LoroError::OutOfBound {
                    pos: start_index,
                    len: self.len(pos_type),
                    info: "".into(),
                })?
                .cursor;
            let end_cursor = end_query
                .ok_or(LoroError::OutOfBound {
                    pos: end_index,
                    len: self.len(pos_type),
                    info: "".into(),
                })?
                .cursor;

            // 2. Get start entity index
            let mut current_entity_index = self
                .get_index_from_cursor(start_cursor, PosType::Entity)
                .unwrap();
            // We need end entity index for style iterator
            let end_entity_index = self
                .get_index_from_cursor(end_cursor, PosType::Entity)
                .unwrap();

            // 3. Setup style iterator
            let mut style_range_iter: Box<dyn Iterator<Item = (Range<usize>, &Styles)>> =
                match &self.style_ranges {
                    Some(s) => {
                        let mut idx = current_entity_index;
                        Box::new(s.iter_range(current_entity_index..end_entity_index).map(
                            move |elem_slice| {
                                let len = elem_slice.end.unwrap_or(elem_slice.elem.len)
                                    - elem_slice.start.unwrap_or(0);
                                let range = idx..idx + len;
                                idx += len;
                                (range, &elem_slice.elem.styles)
                            },
                        ))
                    }
                    None => Box::new(Some((0..usize::MAX / 2, &*EMPTY_STYLES)).into_iter()),
                };

            let mut cur_style_range = style_range_iter.next();
            let mut cur_styles: Option<StyleMeta> = None;

            let mut ans: Vec<(String, StyleMeta)> = Vec::new();

            // 4. Iterate tree range
            for span in self.tree.iter_range(start_cursor..end_cursor) {
                match &span.elem {
                    RichtextStateChunk::Text(t) => {
                        let chunk_len =
                            span.end.unwrap_or(span.elem.rle_len()) - span.start.unwrap_or(0); // length in rle_len (unicode_len)
                        let mut processed_len = 0;

                        while processed_len < chunk_len {
                            while let Some((inner_cur_range, _)) = cur_style_range.as_ref() {
                                if current_entity_index >= inner_cur_range.end {
                                    cur_style_range = style_range_iter.next();
                                    cur_styles = None;
                                } else {
                                    break;
                                }
                            }

                            if cur_style_range.is_none() {
                                cur_styles = Some(StyleMeta::default());
                                cur_style_range =
                                    Some((current_entity_index..usize::MAX, &*EMPTY_STYLES));
                            }

                            let (inner_cur_range, inner_styles) = cur_style_range.as_ref().unwrap();
                            let styles =
                                cur_styles.get_or_insert_with(|| StyleMeta::from(*inner_styles));

                            let remaining_text = chunk_len - processed_len;
                            let remaining_style = inner_cur_range.end - current_entity_index;
                            let take_len = remaining_text.min(remaining_style);

                            let slice_start = span.start.unwrap_or(0) + processed_len;
                            let slice_end = slice_start + take_len;

                            let text_content =
                                t.unicode_slice(slice_start, slice_end).map_err(|_| {
                                    LoroError::OutOfBound {
                                        pos: slice_end,
                                        len: t.unicode_len() as usize,
                                        info: "Slice delta out of bound".into(),
                                    }
                                })?;

                            if let Some(last) = ans.last_mut() {
                                if &last.1 == styles {
                                    last.0.push_str(text_content);
                                    processed_len += take_len;
                                    current_entity_index += take_len;
                                    continue;
                                }
                            }

                            ans.push((text_content.to_string(), styles.clone()));

                            processed_len += take_len;
                            current_entity_index += take_len;
                        }
                    }
                    RichtextStateChunk::Style { .. } => {
                        current_entity_index += 1;
                    }
                }
            }

            Ok(ans)
        };
        self.check_cache();
        result
    }

    // PERF: can be splitted into two methods. One is without cursor_to_event_index
    // PERF: can be speed up a lot by detecting whether the range is in a single leaf first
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
                &self.len_entity(),
            );

            self.clear_cache();
            // PERF: may use cache to speed up
            let range = pos..pos + len;
            let (start, start_f) = self
                .tree
                .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&range.start);
            let start_cursor = start.unwrap().cursor();
            let elem = self.tree.get_elem(start_cursor.leaf).unwrap();

            if elem.rle_len() >= start_cursor.offset + len {
                // drop in place
                let mut event_len = 0;
                let mut drained_style: Option<(Arc<StyleOp>, AnchorType)> = None;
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
                            drained_style = Some((style.clone(), *anchor_type));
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

                let mut affected_range = None;
                if let Some(s) = self.style_ranges.as_mut() {
                    s.delete(pos..pos + len);
                    if let Some((style, anchor_type)) = drained_style {
                        let tree = &self.tree;
                        let single = [style];
                        affected_range = match anchor_type {
                            AnchorType::Start => s.apply_drained_anchors(
                                pos,
                                &single,
                                &[],
                                |leaf| tree_entity_index_of_leaf(tree, leaf),
                                |r, k, out| tree_scan_start_anchors_in_range(tree, r, k, out),
                            ),
                            AnchorType::End => s.apply_drained_anchors(
                                pos,
                                &[],
                                &single,
                                |leaf| tree_entity_index_of_leaf(tree, leaf),
                                |r, k, out| tree_scan_start_anchors_in_range(tree, r, k, out),
                            ),
                        };
                    }
                }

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
                        start_f.event_index,
                        event_pos_type,
                        start_cursor.offset,
                        Some(pos),
                    );
                    self.check_cache();
                }

                DrainInfo {
                    start_event_index: start_f.event_index,
                    end_event_index: (start_f.event_index + event_len),
                    affected_style_range: affected_range.map(|entity_range| {
                        (
                            entity_range.clone(),
                            self.entity_index_to_event_index(entity_range.start)
                                ..self.entity_index_to_event_index(entity_range.end),
                        )
                    }),
                }
            } else {
                let (end, end_f) = self
                    .tree
                    .query_with_finder_return::<EntityIndexQueryWithEventIndex>(&range.end);
                let mut drained_starts: Vec<Arc<StyleOp>> = Vec::new();
                let mut drained_ends: Vec<Arc<StyleOp>> = Vec::new();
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

                let mut affected_range = None;
                if let Some(s) = self.style_ranges.as_mut() {
                    s.delete(pos..pos + len);
                    if !drained_starts.is_empty() || !drained_ends.is_empty() {
                        let tree = &self.tree;
                        affected_range = s.apply_drained_anchors(
                            pos,
                            &drained_starts,
                            &drained_ends,
                            |leaf| tree_entity_index_of_leaf(tree, leaf),
                            |r, k, out| tree_scan_start_anchors_in_range(tree, r, k, out),
                        );
                    }
                }

                DrainInfo {
                    start_event_index: start_f.event_index,
                    end_event_index: end_f.event_index,
                    affected_style_range: affected_range.map(|entity_range| {
                        (
                            entity_range.clone(),
                            self.entity_index_to_event_index(entity_range.start)
                                ..self.entity_index_to_event_index(entity_range.end),
                        )
                    }),
                }
            }
        };
        result
    }

    pub fn entity_index_to_event_index(&self, index: usize) -> usize {
        if index == 0 {
            // the tree maybe empty
            return 0;
        }
        let cursor = self.tree.query::<EntityQuery>(&index).unwrap();
        self.cursor_to_event_index(cursor.cursor)
    }

    pub fn index_to_event_index(&self, index: usize, pos_type: PosType) -> usize {
        if self.tree.is_empty() {
            return 0;
        }

        let cursor = match pos_type {
            PosType::Entity => self.tree.query::<EntityQuery>(&index).unwrap(),
            PosType::Utf16 => self.tree.query::<Utf16Query>(&index).unwrap(),
            PosType::Bytes => self.tree.query::<ByteQuery>(&index).unwrap(),
            PosType::Event => return index,
            PosType::Unicode => self.tree.query::<UnicodeQuery>(&index).unwrap(),
        };

        self.cursor_to_event_index(cursor.cursor)
    }

    pub fn event_index_to_unicode_index(&self, index: usize) -> usize {
        if !cfg!(feature = "wasm") {
            return index;
        }

        let Some(cursor) = self.tree.query::<EventIndexQuery>(&index) else {
            return 0;
        };

        self.cursor_to_unicode_index(cursor.cursor)
    }

    /// Convert an event-index position into the index of `pos_type`.
    ///
    /// This runs in O(log n) by querying the tree once and reading the prefix
    /// caches from the resulting cursor, instead of materializing the whole
    /// prefix string.
    pub fn event_index_to_index(&self, event_index: usize, pos_type: PosType) -> usize {
        if self.tree.is_empty() {
            return 0;
        }

        let cursor = self.tree.query::<EventIndexQuery>(&event_index).unwrap();
        self.get_index_from_cursor(cursor.cursor, pos_type).unwrap()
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

        self.insert_elem_at_entity_index(
            range.end,
            RichtextStateChunk::from_style(style.clone(), AnchorType::End),
        );
        self.insert_elem_at_entity_index(
            range.start,
            RichtextStateChunk::from_style(style.clone(), AnchorType::Start),
        );
        // end_entity_index + 2, because
        // 1. We inserted a start anchor before end_entity_index, so we need to +1
        // 2. We need to include the end anchor in the range, so we need to +1
        self.ensure_style_ranges_mut()
            .annotate(range.start..range.end + 2, style, None);
        self.check_cache();
    }

    pub fn iter(&self) -> impl Iterator<Item = RichtextSpan> + '_ {
        let mut entity_index = 0;
        let mut style_range_iter: Box<dyn Iterator<Item = (Range<usize>, &Styles)>> =
            match &self.style_ranges {
                Some(s) => Box::new(s.iter()),
                None => Box::new(Some((0..usize::MAX / 2, &*EMPTY_STYLES)).into_iter()),
            };
        let mut cur_style_range = style_range_iter.next();
        let mut cur_styles: Option<StyleMeta> = None;

        self.tree.iter().filter_map(move |x| match x {
            RichtextStateChunk::Text(s) => {
                let mut styles = Default::default();
                while let Some((inner_cur_range, inner_styles)) = cur_style_range.as_ref() {
                    if entity_index < inner_cur_range.start {
                        break;
                    }

                    if entity_index < inner_cur_range.end {
                        styles = cur_styles
                            .get_or_insert_with(|| StyleMeta::from(*inner_styles))
                            .clone();
                        break;
                    } else {
                        cur_style_range = style_range_iter.next();
                        cur_styles = None;
                    }
                }

                entity_index += s.rle_len();
                Some(RichtextSpan {
                    text: s.bytes().clone().into(),
                    attributes: styles,
                })
            }
            RichtextStateChunk::Style { .. } => {
                entity_index += 1;
                None
            }
        })
    }

    pub(crate) fn undo_style_overrides(
        &self,
        in_step: impl Fn(&StyleOp) -> bool,
        may_revert: impl Fn(&StyleOp) -> bool,
        diff_styled: &[Range<usize>],
        step_ops: usize,
    ) -> Option<UndoStyleOverrides> {
        let style_ranges = self.style_ranges.as_ref()?;
        if !style_ranges.has_style() {
            return None;
        }
        let len = self.len_entity();
        let in_step: &dyn Fn(&StyleOp) -> bool = &in_step;

        let merge_ranges = |mut ranges: Vec<Range<usize>>| -> Vec<Range<usize>> {
            ranges.retain(|r| r.start < r.end);
            ranges.sort_unstable_by_key(|w| w.start);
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
        if step_ops > 0 {
            let step_ranges = style_ranges.active_ranges_matching(in_step, &|leaf| {
                tree_entity_index_of_leaf(&self.tree, leaf)
            });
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
            style_ranges.walk_from(start_pos, true, |range, styles| {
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

    pub fn get_richtext_value(&self) -> LoroValue {
        self.check_cache();
        let result = {
            let mut ans: Vec<LoroValue> = Vec::new();
            let mut last_meta: Option<StyleMeta> = None;
            for span in self.iter() {
                if let Some(last) = last_meta.as_ref() {
                    if span.attributes.same_effective_values(last) {
                        let hash_map = ans.last_mut().unwrap().as_map_mut().unwrap();
                        let s = hash_map
                            .make_mut()
                            .get_mut("insert")
                            .unwrap()
                            .as_string_mut()
                            .unwrap();
                        s.make_mut().push_str(span.text.as_str());
                        continue;
                    }
                }

                let attributes: LoroValue = span.attributes.to_value();
                let mut value = FxHashMap::default();
                value.insert(
                    "insert".into(),
                    LoroValue::String(span.text.as_str().into()),
                );

                if !attributes.as_map().unwrap().is_empty() {
                    value.insert("attributes".into(), attributes);
                }

                ans.push(LoroValue::Map(value.into()));
                last_meta = Some(span.attributes);
            }

            LoroValue::List(ans.into())
        };
        self.check_cache();
        result
    }

    #[allow(unused)]
    pub fn to_vec(&self) -> Vec<RichtextSpan> {
        self.iter().collect()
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
                .map(|x| x.tree.node_len())
                .unwrap_or(0),
            self.tree.root_cache().bytes
        );
    }

    /// Check if the content and style ranges are consistent.
    ///
    /// Panic if inconsistent.
    pub(crate) fn check_consistency_between_content_and_style_ranges(&self) {
        if !cfg!(debug_assertions) {
            return;
        }

        // A start anchor whose end is not in the state (a version that holds a
        // mark's `StyleStart` but not its `StyleEnd`, loro-dev/loro#1165) styles
        // nothing, so it has no style range.
        let closed: FxHashSet<&Arc<StyleOp>> = self
            .iter_chunk()
            .filter_map(|c| match c {
                RichtextStateChunk::Style {
                    style,
                    anchor_type: AnchorType::End,
                } => Some(style),
                _ => None,
            })
            .collect();

        // Sweep the content tree to compute expected active styles (Level B)
        // and expected winning style ranges (Level A).
        let mut expected_active: FxHashMap<ID, (LeafIndex, LeafIndex, Arc<StyleOp>)> =
            FxHashMap::default();
        let mut expected_unclosed: FxHashMap<ID, LeafIndex> = FxHashMap::default();
        let mut start_leaves: FxHashMap<ID, LeafIndex> = FxHashMap::default();
        let mut active_sets: FxHashMap<StyleKey, BTreeMap<StylePriority, Arc<StyleOp>>> =
            FxHashMap::default();
        let mut cur_styles = Styles::default();
        let mut expected_runs: Vec<(Range<usize>, Styles)> = Vec::new();
        let mut entity_idx = 0usize;

        let mut push_expected = |len: usize, styles: &Styles| {
            if len == 0 || styles.is_empty() {
                entity_idx += len;
                return;
            }
            let r = entity_idx..entity_idx + len;
            entity_idx += len;
            if let Some((last_r, last_s)) = expected_runs.last_mut() {
                if last_r.end == r.start && last_s == styles {
                    last_r.end = r.end;
                    return;
                }
            }
            expected_runs.push((r, styles.clone()));
        };

        let mut cursor = self
            .tree
            .first_leaf()
            .map(|leaf| Cursor { leaf, offset: 0 });
        while let Some(c) = cursor {
            let chunk = self.tree.get_elem(c.leaf).unwrap();
            match chunk {
                RichtextStateChunk::Text(t) => {
                    push_expected(t.rle_len(), &cur_styles);
                }
                RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                    AnchorType::Start => {
                        if closed.contains(style) {
                            start_leaves.insert(style.id(), c.leaf);
                            let key = style.get_style_key();
                            let prio = StylePriority::from(style.as_ref());
                            active_sets
                                .entry(key.clone())
                                .or_default()
                                .insert(prio, style.clone());
                            match cur_styles.get_mut(&key) {
                                Some(existing) => {
                                    if style.as_ref() > existing.winner().as_ref() {
                                        *existing = StyleValue::new(style.clone());
                                    }
                                }
                                None => {
                                    cur_styles.insert(key, StyleValue::new(style.clone()));
                                }
                            }
                        } else {
                            expected_unclosed.insert(style.id(), c.leaf);
                        }
                        push_expected(1, &cur_styles);
                    }
                    AnchorType::End => {
                        push_expected(1, &cur_styles);
                        let start_leaf = start_leaves
                            .remove(&style.id())
                            .expect("End anchor without Start anchor");
                        expected_active.insert(style.id(), (start_leaf, c.leaf, style.clone()));
                        let key = style.get_style_key();
                        let prio = StylePriority::from(style.as_ref());
                        if let Some(set) = active_sets.get_mut(&key) {
                            set.remove(&prio);
                            if let Some((_, w)) = set.last_key_value() {
                                cur_styles.insert(key, StyleValue::new(w.clone()));
                            } else {
                                cur_styles.remove(&key);
                                active_sets.remove(&key);
                            }
                        }
                    }
                },
            }
            cursor = self.tree.next_elem(c);
        }

        if let Some(s) = &self.style_ranges {
            assert_eq!(
                s.active_count(),
                expected_active.len(),
                "active_count mismatch"
            );
            assert_eq!(
                s.unclosed_starts(),
                &expected_unclosed,
                "unclosed_starts mismatch"
            );
            for (key, map) in s.active_by_key() {
                for (prio, active) in map {
                    assert_eq!(*prio, StylePriority::from(active.op.as_ref()));
                    assert_eq!(*key, active.op.get_style_key());
                    let (exp_start, exp_end, exp_op) = expected_active
                        .remove(&active.op.id())
                        .expect("unexpected active style in StyleRangeMap");
                    assert_eq!(active.start, StartAnchor::Leaf(exp_start));
                    assert_eq!(active.end_leaf, exp_end);
                    assert_eq!(active.op, exp_op);
                }
            }
            assert!(
                expected_active.is_empty(),
                "missing active styles in StyleRangeMap"
            );

            let mut actual_runs: Vec<(Range<usize>, Styles)> = Vec::new();
            for (r, styles) in s.iter() {
                if let Some((last_r, last_s)) = actual_runs.last_mut() {
                    if last_r.end == r.start && last_s == styles {
                        last_r.end = r.end;
                        continue;
                    }
                }
                actual_runs.push((r, styles.clone()));
            }
            assert_eq!(
                actual_runs, expected_runs,
                "StyleRangeMap winning ranges mismatch"
            );
        } else {
            assert!(expected_active.is_empty());
            assert!(expected_unclosed.is_empty());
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

    /// Iter style ranges in the given range in entity index
    pub(crate) fn iter_range(
        &self,
        range: impl RangeBounds<usize>,
    ) -> impl Iterator<Item = IterRangeItem<'_>> + '_ {
        self.check_cache();
        let result = {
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

            let mut style_iter = self
                .style_ranges
                .as_ref()
                .map(|x| x.iter_range(range))
                .into_iter()
                .flatten();

            let start = self.tree.query::<EntityQuery>(&start).unwrap();
            let end = self.tree.query::<EntityQuery>(&end).unwrap();
            let mut content_iter = self.tree.iter_range(start.cursor..end.cursor);
            let mut style_left_len = usize::MAX;
            let mut cur_style = style_iter
                .next()
                .map(|x| {
                    style_left_len = x.elem.len - x.start.unwrap_or(0);
                    &x.elem.styles
                })
                .unwrap_or(&*EMPTY_STYLES);
            let mut chunk = content_iter.next();
            let mut offset = 0;
            let mut chunk_left_len = chunk
                .as_ref()
                .map(|x| {
                    let len = x.elem.rle_len();
                    offset = x.start.unwrap_or(0);
                    x.end.map(|v| v.min(len)).unwrap_or(len) - offset
                })
                .unwrap_or(0);
            std::iter::from_fn(move || {
                if chunk_left_len == 0 {
                    chunk = content_iter.next();
                    chunk_left_len = chunk
                        .as_ref()
                        .map(|x| {
                            let len = x.elem.rle_len();
                            x.end.map(|v| v.min(len)).unwrap_or(len)
                        })
                        .unwrap_or(0);
                    offset = 0;
                }

                let iter_chunk = chunk.as_ref()?;

                let styles = cur_style;
                let iter_len;
                let event_range;
                if chunk_left_len >= style_left_len {
                    iter_len = style_left_len;
                    event_range = iter_chunk
                        .elem
                        .entity_range_to_event_range(offset..offset + iter_len);
                    chunk_left_len -= style_left_len;
                    offset += style_left_len;
                    style_left_len = 0;
                } else {
                    iter_len = chunk_left_len;
                    event_range = iter_chunk
                        .elem
                        .entity_range_to_event_range(offset..offset + iter_len);
                    style_left_len -= chunk_left_len;
                    chunk_left_len = 0;
                }

                if style_left_len == 0 {
                    cur_style = style_iter
                        .next()
                        .map(|x| {
                            style_left_len = x.elem.len;
                            &x.elem.styles
                        })
                        .unwrap_or(&*EMPTY_STYLES);
                }

                Some(IterRangeItem {
                    chunk: iter_chunk.elem,
                    styles,
                    entity_len: iter_len,
                    event_len: event_range.len(),
                })
            })
        };
        self.check_cache();
        result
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
        let result = {
            if pos >= self.len(kind) {
                return None;
            }

            let cursor = match kind {
                PosType::Event => self.tree.query::<EventIndexQuery>(&pos)?,
                PosType::Unicode => self.tree.query::<UnicodeQuery>(&pos)?,
                _ => unreachable!("stable text positions use event or Unicode indices"),
            };

            // A WASM event index is a UTF-16 offset. The tree query rounds an
            // offset inside a surrogate pair down to the scalar's start, so
            // compare it back to reject non-boundaries before selecting an ID.
            if self.get_index_from_cursor(cursor.cursor, kind)? != pos {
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
        };
        self.check_cache();
        result
    }

    pub(crate) fn len_event(&self) -> usize {
        self.check_cache();
        let result = {
            if cfg!(feature = "wasm") {
                self.len_utf16()
            } else {
                self.len_unicode()
            }
        };
        self.check_cache();
        result
    }

    pub(crate) fn len(&self, pos_type: PosType) -> usize {
        self.check_cache();
        let result = {
            match pos_type {
                PosType::Unicode => self.len_unicode(),
                PosType::Utf16 => self.len_utf16(),
                PosType::Entity => self.len_entity(),
                PosType::Event => self.len_event(),
                PosType::Bytes => self.len_utf8(),
            }
        };
        self.check_cache();
        result
    }
}

fn entity_offset_to_pos_type_offset(
    pos_type: PosType,
    elem: &RichtextStateChunk,
    offset: usize,
) -> usize {
    match pos_type {
        PosType::Bytes => match elem {
            RichtextStateChunk::Text(t) => t.unicode_offset_to_utf8(offset).unwrap(),
            RichtextStateChunk::Style { .. } => 0,
        },
        PosType::Unicode => match elem {
            RichtextStateChunk::Text(_) => offset,
            RichtextStateChunk::Style { .. } => 0,
        },
        PosType::Utf16 => match elem {
            RichtextStateChunk::Text(t) => t.unicode_offset_to_utf16(offset).unwrap(),
            RichtextStateChunk::Style { .. } => 0,
        },
        PosType::Entity => offset,
        PosType::Event => match elem {
            RichtextStateChunk::Text(t) => {
                if cfg!(feature = "wasm") {
                    t.unicode_offset_to_utf16(offset).unwrap()
                } else {
                    offset
                }
            }
            RichtextStateChunk::Style { .. } => 0,
        },
    }
}

fn pos_type_offset_to_entity_offset(
    pos_type: PosType,
    elem: &RichtextStateChunk,
    offset: usize,
) -> Option<usize> {
    match pos_type {
        PosType::Bytes => match elem {
            RichtextStateChunk::Text(t) => t.utf8_offset_to_unicode(offset).ok(),
            RichtextStateChunk::Style { .. } => {
                if offset > 0 {
                    None
                } else {
                    Some(0)
                }
            }
        },
        PosType::Unicode => Some(offset),
        PosType::Utf16 => match elem {
            RichtextStateChunk::Text(t) => t.utf16_offset_to_unicode(offset).ok(),
            RichtextStateChunk::Style { .. } => {
                if offset > 0 {
                    None
                } else {
                    Some(0)
                }
            }
        },
        PosType::Entity => {
            if offset > elem.rle_len() {
                None
            } else {
                Some(offset)
            }
        }
        PosType::Event => match elem {
            RichtextStateChunk::Text(t) => {
                if cfg!(feature = "wasm") {
                    t.utf16_offset_to_unicode(offset).ok()
                } else if offset < t.unicode_len() as usize {
                    Some(offset)
                } else {
                    None
                }
            }
            RichtextStateChunk::Style { .. } => {
                if offset > 0 {
                    None
                } else {
                    Some(0)
                }
            }
        },
    }
}

pub(crate) struct DrainInfo {
    pub start_event_index: usize,
    pub end_event_index: usize,
    // entity range, event range
    pub affected_style_range: Option<(Range<usize>, Range<usize>)>,
}

pub(crate) struct IterRangeItem<'a> {
    pub(crate) chunk: &'a RichtextStateChunk,
    pub(crate) styles: &'a Styles,
    pub(crate) entity_len: usize,
    pub(crate) event_len: usize,
}

use converter::ContinuousIndexConverter;
mod converter {
    use generic_btree::{rle::HasLength, Cursor};

    use super::{query::EntityQuery, RichtextState};

    /// Convert entity index into event index.
    /// It assumes the entity_index are in ascending order
    pub(super) struct ContinuousIndexConverter<'a> {
        state: &'a RichtextState,
        last_entity_index_cache: Option<ConverterCache>,
    }

    struct ConverterCache {
        entity_index: usize,
        cursor: Cursor,
        event_index: usize,
        cursor_elem_len: usize,
    }

    impl<'a> ContinuousIndexConverter<'a> {
        pub fn new(state: &'a RichtextState) -> Self {
            Self {
                state,
                last_entity_index_cache: None,
            }
        }

        pub fn convert_entity_index_to_event_index(&mut self, entity_index: usize) -> usize {
            self.state.check_cache();
            let result = {
                if let Some(last) = self.last_entity_index_cache.as_ref() {
                    if last.entity_index == entity_index {
                        return last.event_index;
                    }

                    assert!(entity_index > last.entity_index);
                    if last.cursor.offset + entity_index - last.entity_index < last.cursor_elem_len
                    {
                        // in the same cursor
                        return self.state.cursor_to_event_index(Cursor {
                            leaf: last.cursor.leaf,
                            offset: last.cursor.offset + entity_index - last.entity_index,
                        });
                    }
                }

                let cursor = self
                    .state
                    .tree
                    .query::<EntityQuery>(&entity_index)
                    .unwrap()
                    .cursor;
                let ans = self.state.cursor_to_event_index(cursor);
                let len = self.state.tree.get_elem(cursor.leaf).unwrap().rle_len();
                self.last_entity_index_cache = Some(ConverterCache {
                    entity_index,
                    cursor,
                    event_index: ans,
                    cursor_elem_len: len,
                });
                ans
            };
            self.state.check_cache();
            result
        }
    }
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
