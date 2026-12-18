use crate::LoroValue;
use crate::{
    change::{Change, Lamport, Timestamp},
    container::{idx::ContainerIdx, ContainerID},
    estimated_size::EstimatedSize,
    id::{Counter, PeerID, ID},
    oplog::BlockChangeRef,
    span::{HasCounter, HasId, HasLamport},
};
use either::Either;
use enum_as_inner::EnumAsInner;
use loro_common::{CompactIdLp, ContainerType, CounterSpan, IdFull, IdLp};
use rle::{HasIndex, HasLength, Mergable, Sliceable};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, sync::Arc};

mod content;
#[doc(hidden)]
pub use crate::container::{list::list_op::ListOp, tree::tree_op::TreeOp};
pub use content::*;

/// Operation is a unit of change.
///
/// A Op may have multiple atomic operations, since Op can be merged.
#[derive(Debug, Clone)]
pub struct Op {
    pub(crate) counter: Counter,
    pub(crate) container: ContainerIdx,
    pub(crate) content: InnerContent,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Op>() <= 40);

impl EstimatedSize for Op {
    fn estimate_storage_size(&self) -> usize {
        // TODO: use benchmark to get the optimal estimated size for each container type
        self.content
            .estimate_storage_size(self.container.get_type())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteOp<'a> {
    pub counter: Counter,
    pub container: ContainerID,
    pub content: RawOpContent<'a>,
}

/// This is used to propagate messages between inner module.
/// It's a temporary struct, and will be converted to Op when it's persisted.
#[derive(Debug, Clone)]
pub struct RawOp<'a> {
    pub id: ID,
    pub lamport: Lamport,
    pub container: ContainerIdx,
    pub content: RawOpContent<'a>,
}

impl RawOp<'_> {
    pub(crate) fn id_full(&self) -> loro_common::IdFull {
        IdFull::new(self.id.peer, self.id.counter, self.lamport)
    }

    pub(crate) fn idlp(&self) -> loro_common::IdLp {
        IdLp::new(self.id.peer, self.lamport)
    }
}

/// RichOp includes lamport and timestamp info, which is used for conflict resolution.
#[derive(Debug, Clone)]
pub struct RichOp<'a> {
    op: Cow<'a, Op>,
    pub peer: PeerID,
    lamport: Lamport,
    pub timestamp: Timestamp,
    pub start: usize,
    pub end: usize,
}

impl Op {
    /// Retain just this insert when a replay window or a snapshot suffix
    /// outlives its decoded block. Even one value can be a slice of a larger insert.
    pub(crate) fn detach_insert_payload(&mut self) {
        use crate::container::list::list_op::InnerListOp;
        match &mut self.content {
            InnerContent::List(InnerListOp::InsertText { slice, .. }) => {
                *slice = append_only_bytes::BytesSlice::from_bytes(slice.as_bytes());
            }
            InnerContent::List(InnerListOp::Insert { slice, .. }) => {
                slice.detach();
            }
            _ => {}
        }
    }

    /// See [`InnerContent::payload_heap_bytes`].
    pub(crate) fn payload_heap_bytes(&self) -> usize {
        self.content.payload_heap_bytes()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn new(id: ID, content: InnerContent, container: ContainerIdx) -> Self {
        Op {
            counter: id.counter,
            content,
            container,
        }
    }

    /// If the estimated storage size of the content is greater than the given size,
    /// return the length of the content that makes the estimated storage size equal to the given size.
    /// Otherwise, return None.
    pub(crate) fn check_whether_slice_content_to_fit_in_size(&self, size: usize) -> Option<usize> {
        if self.estimate_storage_size() <= size {
            return None;
        }

        match &self.content {
            InnerContent::List(l) => match l {
                crate::container::list::list_op::InnerListOp::Insert { .. } => {
                    if matches!(self.container.get_type(), ContainerType::Text) {
                        Some(size.min(self.atom_len()))
                    } else {
                        Some((size / 4).min(self.atom_len()))
                    }
                }
                crate::container::list::list_op::InnerListOp::InsertText { .. } => {
                    Some(size.min(self.atom_len()))
                }
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    }
}

impl Mergable for Op {
    fn is_mergable(&self, other: &Self, cfg: &()) -> bool {
        self.counter + self.content_len() as Counter == other.counter
            && self.container == other.container
            && self.content.is_mergable(&other.content, cfg)
    }

    fn merge(&mut self, other: &Self, cfg: &()) {
        self.content.merge(&other.content, cfg)
    }
}

impl HasLength for Op {
    fn content_len(&self) -> usize {
        self.content.content_len()
    }
}

impl Sliceable for Op {
    fn slice(&self, from: usize, to: usize) -> Self {
        assert!(to > from, "{to} should be greater than {from}");
        assert!(to <= self.atom_len());
        let content: InnerContent = self.content.slice(from, to);
        Op {
            counter: (self.counter + from as Counter),
            content,
            container: self.container,
        }
    }
}

impl Mergable for RemoteOp<'_> {
    fn is_mergable(&self, _other: &Self, _cfg: &()) -> bool {
        // don't merge remote op, because it's already merged.
        false
    }

    fn merge(&mut self, _other: &Self, _: &()) {
        unreachable!()
    }
}

impl HasLength for RemoteOp<'_> {
    fn content_len(&self) -> usize {
        self.content.atom_len()
    }
}

impl HasIndex for Op {
    type Int = Counter;

    fn get_start_index(&self) -> Self::Int {
        self.counter
    }
}

impl HasIndex for RemoteOp<'_> {
    type Int = Counter;

    fn get_start_index(&self) -> Self::Int {
        self.counter
    }
}

impl HasCounter for Op {
    fn ctr_start(&self) -> Counter {
        self.counter
    }
}

impl HasCounter for RemoteOp<'_> {
    fn ctr_start(&self) -> Counter {
        self.counter
    }
}

impl HasId for RichOp<'_> {
    fn id_start(&self) -> ID {
        ID {
            peer: self.peer,
            counter: self.op.counter + self.start as Counter,
        }
    }
}

impl HasLength for RichOp<'_> {
    fn content_len(&self) -> usize {
        self.end - self.start
    }
}

impl HasLamport for RichOp<'_> {
    fn lamport(&self) -> Lamport {
        self.lamport + self.start as Lamport
    }
}

impl<'a> RichOp<'a> {
    pub fn new_by_change(change: &Change<Op>, op: &'a Op) -> Self {
        let diff = op.counter - change.id.counter;
        RichOp {
            op: Cow::Borrowed(op),
            peer: change.id.peer,
            lamport: change.lamport + diff as Lamport,
            timestamp: change.timestamp,
            start: 0,
            end: op.atom_len(),
        }
    }

    pub(crate) fn new_iter_by_cnt_range(
        change: BlockChangeRef,
        span: CounterSpan,
    ) -> RichOpBlockIter {
        // Start at the first op that reaches into `span`.
        let op_index = change
            .ops
            .vec()
            .partition_point(|op| op.counter + op.atom_len() as Counter <= span.start);
        RichOpBlockIter {
            change,
            span,
            op_index,
        }
    }

    pub fn op(&self) -> Cow<'_, Op> {
        if self.start == 0 && self.end == self.op.content_len() {
            self.op.clone()
        } else {
            Cow::Owned(self.op.slice(self.start, self.end))
        }
    }

    pub fn raw_op(&self) -> &Op {
        &self.op
    }

    pub fn client_id(&self) -> u64 {
        self.peer
    }

    pub fn container(&self) -> ContainerIdx {
        self.op.container
    }

    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn counter(&self) -> Counter {
        self.op.counter + self.start as Counter
    }

    pub(crate) fn id(&self) -> ID {
        ID {
            peer: self.peer,
            counter: self.op.counter + self.start as Counter,
        }
    }

    pub(crate) fn id_full(&self) -> IdFull {
        IdFull::new(
            self.peer,
            self.op.counter + self.start as Counter,
            self.lamport + self.start as Lamport,
        )
    }

    pub fn idlp(&self) -> IdLp {
        IdLp {
            lamport: self.lamport + self.start as Lamport,
            peer: self.peer,
        }
    }
}

pub(crate) struct RichOpBlockIter {
    change: BlockChangeRef,
    span: CounterSpan,
    op_index: usize,
}

impl Iterator for RichOpBlockIter {
    type Item = RichOp<'static>;

    fn next(&mut self) -> Option<Self::Item> {
        // Clone only the ops that are returned: cloning a list insert clones its
        // values' handle.
        let (op, op_slice_start, op_slice_end) = loop {
            let op = self.change.ops.get(self.op_index)?;
            self.op_index += 1;
            let op_slice_start = (self.span.start - op.counter).clamp(0, op.atom_len() as i32);
            let op_slice_end = (self.span.end - op.counter).clamp(0, op.atom_len() as i32);
            if op_slice_start != op_slice_end {
                break (op.clone(), op_slice_start, op_slice_end);
            }
        };
        let op_offset_in_change = op.counter - self.change.id.counter;

        Some(RichOp {
            op: Cow::Owned(op),
            peer: self.change.id.peer,
            lamport: self.change.lamport + op_offset_in_change as Lamport,
            timestamp: self.change.timestamp,
            start: op_slice_start as usize,
            end: op_slice_end as usize,
        })
    }
}

// Note: It will be encoded into binary format, so the order of its fields should not be changed.
#[derive(PartialEq, Debug, EnumAsInner, Clone, Serialize, Deserialize)]
pub enum ListSlice<'a> {
    RawData(Cow<'a, [LoroValue]>),
    RawStr {
        str: Cow<'a, str>,
        unicode_len: usize,
    },
}

impl<'a> ListSlice<'a> {
    pub fn from_borrowed_str(str: &'a str) -> Self {
        Self::RawStr {
            str: Cow::Borrowed(str),
            unicode_len: str.chars().count(),
        }
    }
}

/// The values of a list insert op.
///
/// The op owns them. They used to be a range in the doc-wide values arena,
/// which never frees, so every parse of a change block appended its values to it
/// again (`context/text-arena-growth.md`).
#[derive(Clone)]
pub struct ValueSlice(Repr);

#[derive(Clone)]
enum Repr {
    /// A single value, as most local inserts have. It needs no allocation.
    One(LoroValue),
    Shared {
        values: Arc<Vec<LoroValue>>,
        start: u32,
        end: u32,
    },
}

impl ValueSlice {
    #[cfg(test)]
    pub(crate) fn backing_len(&self) -> usize {
        match &self.0 {
            Repr::One(_) => 1,
            Repr::Shared { values, .. } => values.len(),
        }
    }

    pub fn new(mut values: Vec<LoroValue>) -> Self {
        if values.len() == 1 {
            return Self::one(values.pop().unwrap());
        }

        let end = u32::try_from(values.len()).expect("too many values in one list op");
        Self(Repr::Shared {
            values: Arc::new(values),
            start: 0,
            end,
        })
    }

    pub(crate) fn one(value: LoroValue) -> Self {
        Self(Repr::One(value))
    }

    /// A slice of `buffer` that is not filled yet. See
    /// `DecodedBlockBuffers::push_values`.
    pub(crate) fn pending(buffer: &Arc<Vec<LoroValue>>, range: std::ops::Range<usize>) -> Self {
        let end = u32::try_from(range.end).expect("too many values in one change block");
        Self(Repr::Shared {
            values: buffer.clone(),
            start: range.start as u32,
            end,
        })
    }

    /// Detach from a shared block buffer if this slice subsets it or shares ownership.
    pub(crate) fn detach(&mut self) {
        if let Repr::Shared { values, .. } = &self.0 {
            if values.len() != self.len() || Arc::strong_count(values) > 1 {
                *self = Self::new(self.as_slice().to_vec());
            }
        }
    }

    /// Points this slice at `to` if it points at `from`.
    pub(crate) fn replace_buffer(&mut self, from: &Arc<Vec<LoroValue>>, to: &Arc<Vec<LoroValue>>) {
        if let Repr::Shared { values, .. } = &mut self.0 {
            if Arc::ptr_eq(values, from) {
                *values = to.clone();
            }
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[LoroValue] {
        match &self.0 {
            Repr::One(value) => std::slice::from_ref(value),
            Repr::Shared { values, start, end } => &values[*start as usize..*end as usize],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::One(_) => 1,
            Repr::Shared { start, end, .. } => (end - start) as usize,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `other` follows this slice in the same buffer.
    pub(crate) fn is_followed_by(&self, other: &Self) -> bool {
        matches!(
            (&self.0, &other.0),
            (
                Repr::Shared { values, end, .. },
                Repr::Shared { values: other_values, start, .. },
            ) if Arc::ptr_eq(values, other_values) && end == start
        )
    }

    /// Extends this slice by `other` if it follows this slice in the same buffer.
    pub(crate) fn extend_if_adjacent(&mut self, other: &Self) -> bool {
        if !self.is_followed_by(other) {
            return false;
        }
        if let (Repr::Shared { end, .. }, Repr::Shared { end: other_end, .. }) =
            (&mut self.0, &other.0)
        {
            *end = *other_end;
        }
        true
    }

    /// Whether this slice ends its buffer and is the buffer's only owner.
    fn can_append(&self) -> bool {
        match &self.0 {
            Repr::One(_) => false,
            Repr::Shared { values, end, .. } => {
                *end as usize == values.len()
                    && Arc::strong_count(values) == 1
                    && Arc::weak_count(values) == 0
            }
        }
    }
}

impl PartialEq for ValueSlice {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for ValueSlice {}

impl std::fmt::Debug for ValueSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            // A slice from `DecodedBlockBuffers::push_values` before `finish`:
            // its values are not decoded yet. Decoding formats ops in errors
            // (`check_positions`), so this must not read them.
            Repr::Shared { values, start, end } if *end as usize > values.len() => f
                .debug_struct("ValueSlice")
                .field("pending", &(*start..*end))
                .finish(),
            _ => f.debug_tuple("ValueSlice").field(&self.as_slice()).finish(),
        }
    }
}

impl HasLength for ValueSlice {
    fn content_len(&self) -> usize {
        self.len()
    }
}

impl Sliceable for ValueSlice {
    fn slice(&self, from: usize, to: usize) -> Self {
        assert!(from <= to && to <= self.len());
        match &self.0 {
            Repr::One(_) if from == 0 && to == 1 => self.clone(),
            Repr::One(_) => Self::new(Vec::new()),
            Repr::Shared { values, start, .. } => Self(Repr::Shared {
                values: values.clone(),
                start: start + from as u32,
                end: start + to as u32,
            }),
        }
    }
}

impl Mergable for ValueSlice {
    fn merge(&mut self, other: &Self, _: &()) {
        if self.extend_if_adjacent(other) {
            return;
        }

        if self.can_append() {
            let Repr::Shared { values, end, .. } = &mut self.0 else {
                unreachable!()
            };
            let values = Arc::get_mut(values).unwrap();
            values.extend_from_slice(other.as_slice());
            *end = u32::try_from(values.len()).expect("too many values in one list op");
            return;
        }

        // Copy only this slice, not the whole shared buffer. The merged slice
        // owns its buffer, so later merges append to it.
        let mut values = Vec::with_capacity((self.len() + other.len()).max(4));
        values.extend_from_slice(self.as_slice());
        values.extend_from_slice(other.as_slice());
        *self = Self::new(values);
    }

    /// Mergeable when the merge never copies this slice's shared buffer:
    /// `other` follows it in one buffer (nothing is copied), this slice owns
    /// the end of its buffer (`other` is appended to it), or this slice is a
    /// single value (it and `other` are copied into a new buffer, which later
    /// merges append to). Each value is copied once per op it is merged into.
    fn is_mergable(&self, other: &Self, _conf: &()) -> bool
    where
        Self: Sized,
    {
        self.is_followed_by(other) || self.can_append() || matches!(self.0, Repr::One(_))
    }
}

impl ListSlice<'_> {
    pub fn to_static(&self) -> ListSlice<'static> {
        match self {
            ListSlice::RawData(x) => ListSlice::RawData(Cow::Owned(x.to_vec())),
            ListSlice::RawStr { str, unicode_len } => ListSlice::RawStr {
                str: Cow::Owned(str.to_string()),
                unicode_len: *unicode_len,
            },
        }
    }
}

impl HasLength for ListSlice<'_> {
    fn content_len(&self) -> usize {
        match self {
            ListSlice::RawStr { unicode_len, .. } => *unicode_len,
            ListSlice::RawData(x) => x.len(),
        }
    }
}

impl Sliceable for ListSlice<'_> {
    fn slice(&self, from: usize, to: usize) -> Self {
        match self {
            ListSlice::RawStr {
                str,
                unicode_len: _,
            } => {
                let ans = str.chars().skip(from).take(to - from).collect::<String>();
                ListSlice::RawStr {
                    str: Cow::Owned(ans),
                    unicode_len: to - from,
                }
            }
            ListSlice::RawData(x) => match x {
                Cow::Borrowed(x) => ListSlice::RawData(Cow::Borrowed(&x[from..to])),
                Cow::Owned(x) => ListSlice::RawData(Cow::Owned(x[from..to].into())),
            },
        }
    }
}

impl Mergable for ListSlice<'_> {
    fn is_mergable(&self, _other: &Self, _: &()) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct SliceWithId {
    pub values: Either<ValueSlice, LoroValue>,
    /// This field is no-none when diff calculating movable list that need to handle_unknown
    pub elem_id: Option<CompactIdLp>,
    pub id: IdFull,
}

impl SliceWithId {
    pub fn len(&self) -> usize {
        match &self.values {
            Either::Left(r) => r.atom_len(),
            Either::Right(_) => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Thin wrapper allowing `SliceWithId` to live inside a B-tree `DeltaRope`
/// for O(N log N) list diff composition.
#[derive(Debug, Clone, Default)]
pub(crate) struct ListRawSlice(pub(crate) Option<SliceWithId>);

impl generic_btree::rle::HasLength for ListRawSlice {
    fn rle_len(&self) -> usize {
        self.0.as_ref().map_or(0, SliceWithId::len)
    }
}

impl generic_btree::rle::Sliceable for ListRawSlice {
    fn _slice(&self, range: std::ops::Range<usize>) -> Self {
        if range.start >= range.end {
            return Self(None);
        }
        let Some(s) = &self.0 else {
            return Self(None);
        };
        if range.start == 0 && range.end == s.len() {
            return Self(Some(s.clone()));
        }
        match &s.values {
            Either::Left(v) => Self(Some(SliceWithId {
                values: Either::Left(v.slice(range.start, range.end)),
                id: s.id.inc(range.start as Counter),
                elem_id: s.elem_id,
            })),
            Either::Right(_) => {
                debug_assert_eq!(range, 0..1);
                Self(Some(s.clone()))
            }
        }
    }
}

impl generic_btree::rle::Mergeable for ListRawSlice {
    fn can_merge(&self, rhs: &Self) -> bool {
        match (&self.0, &rhs.0) {
            (None, _) | (_, None) => true,
            (Some(l), Some(r)) => {
                l.id.peer == r.id.peer
                    && l.id.counter + l.len() as Counter == r.id.counter
                    && l.id.lamport + l.len() as Lamport == r.id.lamport
                    && matches!((&l.values, &r.values), (Either::Left(lv), Either::Left(rv)) if lv.is_followed_by(rv))
            }
        }
    }

    fn merge_right(&mut self, rhs: &Self) {
        match (&mut self.0, &rhs.0) {
            (_, None) => {}
            (None, Some(r)) => self.0 = Some(r.clone()),
            (Some(l), Some(r)) => {
                let (Either::Left(lv), Either::Left(rv)) = (&mut l.values, &r.values) else {
                    unreachable!()
                };
                let ok = lv.extend_if_adjacent(rv);
                debug_assert!(ok);
            }
        }
    }

    fn merge_left(&mut self, left: &Self) {
        let mut combined = left.clone();
        combined.merge_right(self);
        *self = combined;
    }
}

impl generic_btree::rle::TryInsert for ListRawSlice {
    fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self> {
        if self.0.is_none() {
            *self = elem;
            Ok(())
        } else if elem.0.is_none() {
            Ok(())
        } else {
            Err(elem)
        }
    }
}

impl loro_delta::delta_trait::DeltaValue for ListRawSlice {}

#[cfg(test)]
mod test {
    use crate::LoroValue;

    use super::ListSlice;

    #[test]
    fn fix_fields_order() {
        let list_slice = vec![
            ListSlice::RawData(vec![LoroValue::Bool(true)].into()),
            ListSlice::RawStr {
                str: "".into(),
                unicode_len: 0,
            },
        ];
        let list_slice_buf = vec![2, 0, 1, 1, 1, 1, 0, 0];
        assert_eq!(
            &postcard::to_allocvec(&list_slice).unwrap(),
            &list_slice_buf
        );
        assert_eq!(
            postcard::from_bytes::<Vec<ListSlice>>(&list_slice_buf).unwrap(),
            list_slice
        );
    }
}
