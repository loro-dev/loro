use std::{ops::Range, sync::Arc};

use append_only_bytes::BytesSlice;
use enum_as_inner::EnumAsInner;
use loro_common::{ContainerType, HasId, IdLp, LoroError, LoroResult, LoroValue, ID};
use rle::{HasLength, Mergable, Sliceable};
use serde::{Deserialize, Serialize};

use crate::{
    container::richtext::richtext_state::unicode_to_utf8_index,
    container::richtext::tracker::UNKNOWN_SPAN_LEN,
    container::richtext::TextStyleInfoFlag,
    op::{ListSlice, ValueSlice},
    InternalString,
};

/// `len` and `pos` is measured in unicode char for text.
// Note: It will be encoded into binary format, so the order of its fields should not be changed.
#[derive(EnumAsInner, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ListOp<'a> {
    Insert {
        slice: ListSlice<'a>,
        pos: usize,
    },
    Delete(DeleteSpanWithId),
    Move {
        from: u32,
        to: u32,
        elem_id: IdLp,
    },
    Set {
        elem_id: IdLp,
        value: LoroValue,
    },
    /// StyleStart and StyleEnd must be paired because the end of a style must take an OpID position.
    StyleStart {
        start: u32,
        end: u32,
        key: InternalString,
        info: TextStyleInfoFlag,
        value: LoroValue,
    },
    StyleEnd,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetListOp {
    pub elem_id: IdLp,
    pub value: LoroValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StyleOp {
    pub start: u32,
    pub end: u32,
    pub key: InternalString,
    pub value: LoroValue,
    pub info: TextStyleInfoFlag,
}

impl StyleOp {
    pub(crate) fn has_replayable_range(&self) -> bool {
        // Older writers (#1370) could round a partial UTF-8/UTF-16 selection
        // to the gap *after* a character. Only accept that shape with the
        // flags emitted by those writers. Keep both anchors in place because
        // later edits count them, even though they enclose no text.
        self.start < self.end
            || (self.start == self.end
                && self.start > 0
                && self.info == TextStyleInfoFlag::new(self.info.expand_type()))
    }
}

/// Implements common accessors and RLE traits (`HasLength`, `HasId`, `Mergable`,
/// `Sliceable`) for delete-span types paired with a leftmost target `id_start: ID`.
macro_rules! impl_delete_span_with_id {
    ($ty:ty, to_span: |$s:ident| $to_span:expr, from_parts: |$id:ident, $sp:ident| $from_parts:expr $(,)?) => {
        impl $ty {
            #[inline]
            fn to_delete_span(self) -> DeleteSpan {
                let $s = self;
                $to_span
            }
            #[inline]
            pub fn start(&self) -> isize {
                self.to_delete_span().start()
            }
            #[inline]
            pub fn end(&self) -> isize {
                self.to_delete_span().end()
            }
            #[inline]
            pub fn last(&self) -> isize {
                self.to_delete_span().last()
            }
            #[inline]
            pub fn is_reversed(&self) -> bool {
                self.to_delete_span().is_reversed()
            }
        }

        impl HasLength for $ty {
            fn content_len(&self) -> usize {
                self.to_delete_span().content_len()
            }
        }

        impl HasId for $ty {
            fn id_start(&self) -> ID {
                self.id_start
            }
        }

        impl Mergable for $ty {
            fn is_mergable(&self, rhs: &Self, _conf: &()) -> bool {
                self.to_delete_span().is_mergable_with_id(
                    self.id_start,
                    rhs.to_delete_span(),
                    rhs.id_start,
                )
            }

            fn merge(&mut self, rhs: &Self, _conf: &()) {
                let ($id, $sp) = self.to_delete_span().merge_with_id(
                    self.id_start,
                    rhs.to_delete_span(),
                    rhs.id_start,
                );
                *self = $from_parts;
            }
        }

        impl Sliceable for $ty {
            fn slice(&self, from: usize, to: usize) -> Self {
                let ($id, $sp) = self.to_delete_span().slice_with_id(self.id_start, from, to);
                $from_parts
            }
        }
    };
}

/// Compact in-memory delete span stored inside [`InnerListOp::Delete`].
/// Out-of-`i32` positions are clamped while preserving sign so validation rejects
/// values exceeding [`UNKNOWN_SPAN_LEN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactDeleteSpan {
    pub id_start: ID,
    pub pos: i32,
    pub signed_len: i32,
}

#[inline]
fn clamp_isize_to_i32(v: isize) -> i32 {
    v.clamp(i32::MIN as isize, i32::MAX as isize) as i32
}

impl CompactDeleteSpan {
    pub fn new(id_start: ID, pos: isize, signed_len: isize) -> Self {
        debug_assert!(signed_len != 0);
        Self {
            id_start,
            pos: clamp_isize_to_i32(pos),
            signed_len: clamp_isize_to_i32(signed_len),
        }
    }

    #[inline]
    pub fn span(self) -> DeleteSpan {
        DeleteSpan {
            pos: self.pos as isize,
            signed_len: self.signed_len as isize,
        }
    }
}

impl_delete_span_with_id!(
    CompactDeleteSpan,
    to_span: |s| s.span(),
    from_parts: |id, span| Self::new(id, span.pos, span.signed_len),
);

impl From<DeleteSpanWithId> for CompactDeleteSpan {
    fn from(v: DeleteSpanWithId) -> Self {
        Self::new(v.id_start, v.span.pos, v.span.signed_len)
    }
}

impl From<CompactDeleteSpan> for DeleteSpanWithId {
    fn from(v: CompactDeleteSpan) -> Self {
        DeleteSpanWithId {
            id_start: v.id_start,
            span: v.span(),
        }
    }
}

#[derive(EnumAsInner, Debug, Clone)]
pub enum InnerListOp {
    // TODO: this is only used for list now? We should rename it to InsertList
    Insert {
        slice: ValueSlice,
        pos: u32,
    },
    // Note: len may not equal to slice.len() because for text len is unicode len while the slice
    // is utf8 bytes.
    InsertText {
        slice: BytesSlice,
        unicode_len: u32,
        pos: u32,
    },
    Delete(CompactDeleteSpan),
    Move {
        from: u32,
        /// Element id
        elem_id: IdLp,
        to: u32,
    },
    Set(Arc<SetListOp>),
    /// StyleStart and StyleEnd must be paired.
    /// The next op of StyleStart must be StyleEnd.
    StyleStart(Arc<StyleOp>),
    StyleEnd,
}

impl ListOp<'_> {
    pub fn new_del(id_start: ID, pos: usize, len: usize) -> Self {
        assert!(len != 0);
        Self::Delete(DeleteSpanWithId::new(id_start, pos as isize, len as isize))
    }
}

impl InnerListOp {
    /// Reject positions that no real sequence can reach.
    ///
    /// Diff calculation replays ops on a tracker whose unreplayed history is one
    /// placeholder span of [`UNKNOWN_SPAN_LEN`] items, and positions past it panic
    /// inside the tracker. Positions are op-index based (deleted items included), so
    /// a valid document stays many orders of magnitude below this. Smaller
    /// out-of-bounds positions are rejected later by state validation.
    pub(crate) fn check_positions(&self) -> LoroResult<()> {
        const MAX_POS: i64 = UNKNOWN_SPAN_LEN as i64 - 1;
        let in_range = |pos: i64| (0..=MAX_POS).contains(&pos);
        let ok = match self {
            InnerListOp::Insert { pos, .. } => in_range(*pos as i64),
            InnerListOp::InsertText { pos, .. } => in_range(*pos as i64),
            InnerListOp::Delete(span) => {
                let pos = span.pos as i64;
                let signed_len = span.signed_len as i64;
                if signed_len > 0 {
                    pos.checked_add(signed_len - 1)
                        .is_some_and(|last| in_range(pos) && in_range(last))
                } else if signed_len < 0 {
                    pos.checked_add(1)
                        .and_then(|p| p.checked_add(signed_len))
                        .is_some_and(|start| in_range(start) && in_range(pos))
                } else {
                    false
                }
            }
            InnerListOp::Move { from, to, .. } => in_range(*from as i64) && in_range(*to as i64),
            InnerListOp::StyleStart(style) => {
                style.has_replayable_range()
                    && in_range(style.start as i64)
                    && in_range(style.end as i64)
            }
            InnerListOp::Set(_) | InnerListOp::StyleEnd => true,
        };
        if ok {
            Ok(())
        } else {
            Err(LoroError::DecodeError(
                format!("Sequence op position is out of range: {self:?}").into_boxed_str(),
            ))
        }
    }

    pub fn new_del(id: ID, pos: usize, len: isize) -> Self {
        assert!(len != 0);
        Self::Delete(CompactDeleteSpan::new(
            id,
            pos.min(i32::MAX as usize) as isize,
            len,
        ))
    }

    pub fn new_set(elem_id: IdLp, value: LoroValue) -> Self {
        Self::Set(Arc::new(SetListOp { elem_id, value }))
    }

    pub fn new_style_start(
        start: u32,
        end: u32,
        key: InternalString,
        value: LoroValue,
        info: TextStyleInfoFlag,
    ) -> Self {
        Self::StyleStart(Arc::new(StyleOp {
            start,
            end,
            key,
            value,
            info,
        }))
    }

    pub(crate) fn estimate_storage_size(&self, container_type: ContainerType) -> usize {
        match self {
            InnerListOp::Insert { slice, .. } => match container_type {
                ContainerType::MovableList | ContainerType::List => 4 * slice.atom_len(),
                ContainerType::Text => slice.atom_len(),
                _ => unreachable!(),
            },
            InnerListOp::InsertText { slice, .. } => slice.len(),
            InnerListOp::Delete(..) => 8,
            InnerListOp::Move { .. } => 8,
            InnerListOp::Set { .. } => 7,
            InnerListOp::StyleStart { .. } => 10,
            InnerListOp::StyleEnd => 1,
        }
    }
}

impl HasLength for DeleteSpan {
    fn content_len(&self) -> usize {
        self.signed_len.unsigned_abs()
    }
}

/// Delete span that the initial id is `id_start`.
///
/// This span may be reversed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSpanWithId {
    /// This is the target id with the smallest counter no matter whether the span is reversed.
    /// So it's always the id of the leftmost element of the target span.
    pub id_start: ID,
    /// The deleted position span
    pub span: DeleteSpan,
}

impl DeleteSpanWithId {
    pub fn new(id_start: ID, pos: isize, len: isize) -> Self {
        debug_assert!(len != 0);
        Self {
            id_start,
            span: DeleteSpan {
                pos,
                signed_len: len,
            },
        }
    }
}

impl_delete_span_with_id!(
    DeleteSpanWithId,
    to_span: |s| s.span,
    from_parts: |id_start, span| Self { id_start, span },
);

/// `len` can be negative so that we can merge text deletions efficiently.
/// It looks like [crate::span::CounterSpan], but how should they merge ([Mergable] impl) and slice ([Sliceable] impl) are very different
///
/// len cannot be zero;
///
/// pos: 5, len: -3 eq a range of (2, 5]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
// Note: It will be encoded into binary format, so the order of its fields should not be changed.
pub struct DeleteSpan {
    pub pos: isize,
    pub signed_len: isize,
}

impl DeleteSpan {
    pub fn new(pos: isize, len: isize) -> Self {
        debug_assert!(len != 0);
        Self {
            pos,
            signed_len: len,
        }
    }

    #[inline(always)]
    pub fn start(&self) -> isize {
        if self.signed_len > 0 {
            self.pos
        } else {
            self.pos + 1 + self.signed_len
        }
    }

    #[inline(always)]
    pub fn last(&self) -> isize {
        if self.signed_len > 0 {
            self.pos + self.signed_len - 1
        } else {
            self.pos
        }
    }

    #[inline(always)]
    pub fn end(&self) -> isize {
        if self.signed_len > 0 {
            self.pos + self.signed_len
        } else {
            self.pos + 1
        }
    }

    #[inline(always)]
    pub fn to_range(self) -> Range<isize> {
        self.start()..self.end()
    }

    #[inline(always)]
    pub fn to_urange(self) -> Range<usize> {
        self.start() as usize..self.end() as usize
    }

    #[inline(always)]
    pub fn bidirectional(&self) -> bool {
        self.signed_len.abs() == 1
    }

    #[inline(always)]
    pub fn is_reversed(&self) -> bool {
        self.signed_len < 0
    }

    #[inline(always)]
    pub fn direction(&self) -> isize {
        if self.signed_len > 0 {
            1
        } else {
            -1
        }
    }

    #[inline(always)]
    pub fn next_pos(&self) -> isize {
        if self.signed_len > 0 {
            self.start()
        } else {
            self.start() - 1
        }
    }

    #[inline(always)]
    pub fn prev_pos(&self) -> isize {
        if self.signed_len > 0 {
            self.pos
        } else {
            self.end()
        }
    }

    pub fn len(&self) -> usize {
        self.signed_len.unsigned_abs()
    }

    /// Two spans with target IDs are mergeable when their positions merge and their
    /// target IDs are contiguous in the merge direction (reversed when deleting backward).
    fn is_mergable_with_id(self, id_start: ID, rhs: Self, rhs_id_start: ID) -> bool {
        if !self.is_mergable(&rhs, &()) {
            return false;
        }
        let forward = match (self.bidirectional(), rhs.bidirectional()) {
            (true, true) => self.pos == rhs.pos,
            (true, false) => rhs.signed_len > 0,
            (false, _) => self.signed_len > 0,
        };
        if forward {
            id_start.inc(self.content_len() as i32) == rhs_id_start
        } else {
            id_start == rhs_id_start.inc(rhs.content_len() as i32)
        }
    }

    fn merge_with_id(mut self, id_start: ID, rhs: Self, rhs_id_start: ID) -> (ID, Self) {
        self.merge(&rhs, &());
        (
            ID::new(id_start.peer, id_start.counter.min(rhs_id_start.counter)),
            self,
        )
    }

    fn slice_with_id(self, id_start: ID, from: usize, to: usize) -> (ID, Self) {
        // When reversed, `id_start` is the leftmost target element so slicing `[from, to)`
        // advances it by `len - to`.
        let shift = if self.signed_len > 0 {
            from
        } else {
            self.content_len() - to
        };
        (id_start.inc(shift as i32), self.slice(from, to))
    }
}

impl Mergable for DeleteSpan {
    fn is_mergable(&self, other: &Self, _conf: &()) -> bool
    where
        Self: Sized,
    {
        // merge continuous deletions:
        // note that the previous deletions will affect the position of the later deletions
        match (self.bidirectional(), other.bidirectional()) {
            (true, true) => self.pos == other.pos || self.pos == other.pos + 1,
            (true, false) => self.pos == other.prev_pos(),
            (false, true) => self.next_pos() == other.pos,
            (false, false) => self.next_pos() == other.pos && self.direction() == other.direction(),
        }
    }

    fn merge(&mut self, other: &Self, _conf: &())
    where
        Self: Sized,
    {
        match (self.bidirectional(), other.bidirectional()) {
            (true, true) => {
                if self.pos == other.pos {
                    self.signed_len = 2;
                } else if self.pos == other.pos + 1 {
                    self.signed_len = -2;
                } else {
                    unreachable!()
                }
            }
            (true, false) => {
                assert!(self.pos == other.prev_pos());
                self.signed_len = other.signed_len + other.direction();
            }
            (false, true) => {
                assert!(self.next_pos() == other.pos);
                self.signed_len += self.direction();
            }
            (false, false) => {
                assert!(self.next_pos() == other.pos && self.direction() == other.direction());
                self.signed_len += other.signed_len;
            }
        }
    }
}

impl Sliceable for DeleteSpan {
    fn slice(&self, from: usize, to: usize) -> Self {
        if self.signed_len > 0 {
            Self::new(self.pos, to as isize - from as isize)
        } else {
            Self::new(self.pos - from as isize, from as isize - to as isize)
        }
    }
}

impl Mergable for ListOp<'_> {
    fn is_mergable(&self, _other: &Self, _conf: &()) -> bool
    where
        Self: Sized,
    {
        match self {
            ListOp::Insert { pos, slice } => match _other {
                ListOp::Insert {
                    pos: other_pos,
                    slice: other_slice,
                } => pos + slice.content_len() == *other_pos && slice.is_mergable(other_slice, &()),
                _ => false,
            },
            &ListOp::Delete(span) => match _other {
                ListOp::Delete(other_span) => span.is_mergable(other_span, &()),
                _ => false,
            },
            ListOp::StyleStart { .. }
            | ListOp::StyleEnd { .. }
            | ListOp::Move { .. }
            | ListOp::Set { .. } => false,
        }
    }

    fn merge(&mut self, _other: &Self, _conf: &())
    where
        Self: Sized,
    {
        match self {
            ListOp::Insert { slice, .. } => match _other {
                ListOp::Insert {
                    slice: other_slice, ..
                } => {
                    slice.merge(other_slice, &());
                }
                _ => unreachable!(),
            },
            ListOp::Delete(span) => match _other {
                ListOp::Delete(other_span) => span.merge(other_span, &()),
                _ => unreachable!(),
            },
            ListOp::StyleStart { .. }
            | ListOp::StyleEnd { .. }
            | ListOp::Move { .. }
            | ListOp::Set { .. } => {
                unreachable!()
            }
        }
    }
}

impl HasLength for ListOp<'_> {
    fn content_len(&self) -> usize {
        match self {
            ListOp::Insert { slice, .. } => slice.content_len(),
            ListOp::Delete(span) => span.atom_len(),
            ListOp::StyleStart { .. }
            | ListOp::StyleEnd { .. }
            | ListOp::Move { .. }
            | ListOp::Set { .. } => 1,
        }
    }
}

impl Sliceable for ListOp<'_> {
    fn slice(&self, from: usize, to: usize) -> Self {
        match self {
            ListOp::Insert { slice, pos } => ListOp::Insert {
                slice: slice.slice(from, to),
                pos: *pos + from,
            },
            ListOp::Delete(span) => ListOp::Delete(span.slice(from, to)),
            a @ (ListOp::StyleStart { .. }
            | ListOp::StyleEnd { .. }
            | ListOp::Move { .. }
            | ListOp::Set { .. }) => a.clone(),
        }
    }
}

impl Mergable for InnerListOp {
    fn is_mergable(&self, other: &Self, _conf: &()) -> bool
    where
        Self: Sized,
    {
        match (self, other) {
            (
                InnerListOp::Insert { pos, slice, .. },
                InnerListOp::Insert {
                    pos: other_pos,
                    slice: other_slice,
                    ..
                },
            ) => {
                (*pos as usize) + slice.content_len() == (*other_pos as usize)
                    && slice.is_mergable(other_slice, &())
            }
            (InnerListOp::Delete(span), InnerListOp::Delete(other_span)) => {
                span.is_mergable(other_span, &())
            }
            (
                InnerListOp::InsertText {
                    slice,
                    pos,
                    unicode_len: len,
                },
                InnerListOp::InsertText {
                    slice: other_slice,
                    pos: other_pos,
                    unicode_len: _,
                },
            ) => pos + len == *other_pos && slice.can_merge(other_slice),
            _ => false,
        }
    }

    fn merge(&mut self, other: &Self, _conf: &())
    where
        Self: Sized,
    {
        match (self, other) {
            (
                InnerListOp::Insert { slice, .. },
                InnerListOp::Insert {
                    slice: other_slice, ..
                },
            ) => {
                slice.merge(other_slice, &());
            }
            (InnerListOp::Delete(span), InnerListOp::Delete(other_span)) => {
                span.merge(other_span, &())
            }
            (
                InnerListOp::InsertText {
                    slice,
                    unicode_len: len,
                    ..
                },
                InnerListOp::InsertText {
                    slice: other_slice,
                    unicode_len: other_len,
                    ..
                },
            ) => {
                slice.merge(other_slice, &());
                *len += *other_len;
            }
            _ => unreachable!(),
        }
    }
}

impl HasLength for InnerListOp {
    fn content_len(&self) -> usize {
        match self {
            InnerListOp::Insert { slice, .. } => slice.content_len(),
            InnerListOp::InsertText {
                unicode_len: len, ..
            } => *len as usize,
            InnerListOp::Delete(span) => span.atom_len(),
            InnerListOp::StyleStart { .. }
            | InnerListOp::StyleEnd
            | InnerListOp::Move { .. }
            | InnerListOp::Set { .. } => 1,
        }
    }
}

impl Sliceable for InnerListOp {
    fn slice(&self, from: usize, to: usize) -> Self {
        match self {
            InnerListOp::Insert { slice, pos } => InnerListOp::Insert {
                slice: slice.slice(from, to),
                pos: pos + from as u32,
            },
            InnerListOp::InsertText {
                slice,
                unicode_len,
                pos,
            } => InnerListOp::InsertText {
                slice: {
                    // SAFETY: we know it's a valid utf8 string
                    let s = unsafe { std::str::from_utf8_unchecked(slice) };
                    let total_unicode_len = *unicode_len as usize;
                    let total_bytes_len = slice.len();
                    let (from_byte, to_byte) = if total_bytes_len == total_unicode_len {
                        // ASCII fast path: unicode index equals byte offset.
                        (from, to)
                    } else {
                        let from_byte = if from == 0 {
                            0
                        } else {
                            unicode_to_utf8_index(s, from).expect("unicode index should be valid")
                        };
                        let to_byte = if to == total_unicode_len {
                            total_bytes_len
                        } else {
                            unicode_to_utf8_index(s, to).expect("unicode index should be valid")
                        };
                        (from_byte, to_byte)
                    };

                    slice.slice(from_byte, to_byte)
                },
                unicode_len: (to - from) as u32,
                pos: *pos + from as u32,
            },
            InnerListOp::Delete(span) => InnerListOp::Delete(span.slice(from, to)),
            InnerListOp::StyleStart { .. }
            | InnerListOp::StyleEnd
            | InnerListOp::Move { .. }
            | InnerListOp::Set { .. } => {
                assert!(from == 0 && to == 1);
                self.clone()
            }
        }
    }
}

#[cfg(test)]
mod test {
    use append_only_bytes::BytesSlice;
    use loro_common::ID;
    use rle::{HasLength as _, Mergable, Sliceable};
    use std::time::Instant;

    use crate::{container::list::list_op::DeleteSpanWithId, op::ListSlice};

    use super::{DeleteSpan, InnerListOp, ListOp, TextStyleInfoFlag};

    #[test]
    fn legacy_empty_mark_requires_a_positive_position_and_writer_flags() {
        let check = |start, end, info| {
            InnerListOp::new_style_start(
                start,
                end,
                "bold".into(),
                true.into(),
                TextStyleInfoFlag::from_byte(info),
            )
            .check_positions()
        };
        for flags in 0..=u8::MAX {
            // Alive, with any combination of expand-before and expand-after.
            let emitted = matches!(flags, 0x80 | 0x82 | 0x84 | 0x86);
            assert_eq!(check(1, 1, flags).is_ok(), emitted);
            assert!(check(0, 0, flags).is_err());
            assert!(check(2, 1, flags).is_err());
            assert!(check(u32::MAX, u32::MAX, flags).is_err());
            assert!(check(0, 1, flags).is_ok());
        }
    }

    #[test]
    fn fix_fields_order() {
        let list_op = vec![
            ListOp::Insert {
                pos: 0,
                slice: ListSlice::from_borrowed_str(""),
            },
            ListOp::Delete(DeleteSpanWithId::new(ID::new(0, 0), 0, 3)),
        ];
        let actual = postcard::to_allocvec(&list_op).unwrap();
        let list_op_buf = vec![2, 0, 1, 0, 0, 0, 1, 0, 0, 0, 6];
        assert_eq!(&actual, &list_op_buf);
        assert_eq!(
            postcard::from_bytes::<Vec<ListOp>>(&list_op_buf).unwrap(),
            list_op
        );

        let delete_span = DeleteSpan {
            pos: 0,
            signed_len: 3,
        };
        let delete_span_buf = vec![0, 6];
        assert_eq!(
            postcard::from_bytes::<DeleteSpan>(&delete_span_buf).unwrap(),
            delete_span
        );
    }

    #[test]
    fn test_del_span_merge_slice() {
        let a = DeleteSpan::new(0, 100);
        let mut b = a.slice(0, 1);
        let c = a.slice(1, 100);
        b.merge(&c, &());
        assert_eq!(b, a);

        // reverse
        let a = DeleteSpan::new(99, -100);
        let mut b = a.slice(0, 1);
        let c = a.slice(1, 100);
        b.merge(&c, &());
        assert_eq!(b, a);

        // merge bidirectional
        let mut a = DeleteSpan::new(1, -1);
        let b = DeleteSpan::new(1, -1);
        assert!(a.is_mergable(&b, &()));
        a.merge(&b, &());
        assert_eq!(a, DeleteSpan::new(1, 2));

        let mut a = DeleteSpan::new(1, -1);
        let b = DeleteSpan::new(0, -1);
        assert_eq!(b.to_range(), 0..1);
        assert!(a.is_mergable(&b, &()));
        a.merge(&b, &());
        assert_eq!(a, DeleteSpan::new(1, -2));

        // not merging
        let a = DeleteSpan::new(4, 1);
        let b = DeleteSpan::new(5, 2);
        assert!(!a.is_mergable(&b, &()));

        // next/prev span
        let a = DeleteSpan::new(6, -2);
        assert_eq!(a.next_pos(), 4);
        assert_eq!(a.prev_pos(), 7);
        let a = DeleteSpan::new(6, 2);
        assert_eq!(a.next_pos(), 6);
        assert_eq!(a.prev_pos(), 6);
        assert!(a.slice(0, 1).is_mergable(&a.slice(1, 2), &()));

        // neg merge
        let mut a = DeleteSpan::new(1, 1);
        let b = DeleteSpan::new(0, 1);
        a.merge(&b, &());
        assert_eq!(a, DeleteSpan::new(1, -2));
        assert_eq!(a.slice(0, 1), DeleteSpan::new(1, -1));
        assert_eq!(a.slice(1, 2), DeleteSpan::new(0, -1));
        assert_eq!(a.slice(0, 1).to_range(), 1..2);
        assert_eq!(a.slice(1, 2).to_range(), 0..1);
    }

    #[test]
    fn mergeable() {
        let a = DeleteSpan::new(14852, 1);
        let mut a_with_id = DeleteSpanWithId {
            id_start: ID::new(0, 9),
            span: a,
        };
        let b = DeleteSpan::new(14851, 1);
        let b_with_id = DeleteSpanWithId {
            id_start: ID::new(0, 8),
            span: b,
        };
        assert!(a_with_id.is_mergable(&b_with_id, &()));
        a_with_id.merge(&b_with_id, &());
        assert!(a_with_id.span.signed_len == -2);
    }

    #[test]
    #[ignore]
    fn perf_insert_text_slice_split_suffix() {
        // Run with:
        // cargo test -p loro-internal perf_insert_text_slice_split_suffix -- --ignored --nocapture
        const TEXT_LEN: usize = 2 * 1024 * 1024;
        const CHUNK_UNICODE_LEN: usize = 4096;

        let text = "a".repeat(TEXT_LEN);
        let slice = BytesSlice::from_bytes(text.as_bytes());
        let mut op = InnerListOp::InsertText {
            slice,
            unicode_len: TEXT_LEN as u32,
            pos: 0,
        };

        let start = Instant::now();
        let mut total = 0usize;
        while op.content_len() > CHUNK_UNICODE_LEN {
            let end = CHUNK_UNICODE_LEN.min(op.content_len());
            let _prefix = op.slice(0, end);
            op = op.slice(end, op.content_len());
            total += end;
        }
        total += op.content_len();
        let elapsed = start.elapsed();
        assert_eq!(total, TEXT_LEN);
        println!(
            "perf_insert_text_slice_split_suffix: text_len={}, chunk_unicode_len={}, elapsed={:?}",
            TEXT_LEN, CHUNK_UNICODE_LEN, elapsed
        );
    }
}
