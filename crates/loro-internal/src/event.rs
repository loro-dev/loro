use enum_as_inner::EnumAsInner;
use itertools::Itertools;
use loro_common::FxHashMap;
use loro_delta::{array_vec::ArrayVec, delta_trait::DeltaAttr, DeltaItem, DeltaRope};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::{
    container::richtext::richtext_state::RichtextStateChunk,
    delta::{MapDelta, MovableListInnerDelta, ResolvedMapDelta, TreeDelta, TreeDiff},
    diff_calc::DiffMode,
    handler::ValueOrHandler,
    op::ListRawSlice,
    utils::string_slice::StringSlice,
    InternalString,
};

use std::{borrow::Cow, hash::Hash};

use loro_common::{ContainerID, LoroValue, TreeID};

use crate::{container::idx::ContainerIdx, version::Frontiers};

#[derive(Debug, Clone)]
pub struct ContainerDiff {
    pub id: ContainerID,
    pub path: Vec<(ContainerID, Index)>,
    pub(crate) idx: ContainerIdx,
    pub is_unknown: bool,
    pub diff: Diff,
    /// Hidden by a movable-list removal. A move may revive this original,
    /// but the fresh child created by undo starts at the removal.
    pub(crate) original_only: bool,
    /// Set when `diff` is a full-state revival of a container that kept its id and state.
    pub(crate) kept: Option<KeptChange>,
}

impl ContainerDiff {
    /// The container's actual change in this event, which differs from `diff` when `diff` is
    /// a full-state revival of a container that kept its state. `None` means unchanged.
    pub(crate) fn change(&self) -> Option<&Diff> {
        match &self.kept {
            None => Some(&self.diff),
            Some(KeptChange::Unchanged) => None,
            Some(KeptChange::Changed(d)) => Some(d),
        }
    }
}

/// Events and [`crate::undo::DiffBatch`]es describe a container that becomes visible with its
/// full state, which is what a consumer that never saw it needs. A re-activated mergeable child
/// (and every container it holds) keeps its id and its hidden state, so its actual change is
/// recorded next to the full state. Undo, revert and the undo manager's transforms use it.
/// See context/mergeable-containers.md.
#[derive(Debug, Clone)]
pub(crate) enum KeptChange {
    Unchanged,
    Changed(Diff),
}

impl KeptChange {
    pub(crate) fn from_diff(diff: Diff) -> Self {
        if diff.is_empty() {
            KeptChange::Unchanged
        } else {
            KeptChange::Changed(diff)
        }
    }

    /// `self` followed by `next`.
    pub(crate) fn then(self, next: KeptChange) -> Self {
        match (self, next) {
            (KeptChange::Unchanged, x) | (x, KeptChange::Unchanged) => x,
            (KeptChange::Changed(a), KeptChange::Changed(b)) => {
                KeptChange::Changed(a.compose(b).unwrap())
            }
        }
    }
}

/// The kind of the event trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventTriggerKind {
    /// The event is triggered by a local transaction.
    Local,
    /// The event is triggered by importing
    Import,
    /// The event is triggered by checkout
    Checkout,
}

impl std::fmt::Display for EventTriggerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EventTriggerKind::Local => write!(f, "local"),
            EventTriggerKind::Import => write!(f, "import"),
            EventTriggerKind::Checkout => write!(f, "checkout"),
        }
    }
}

impl EventTriggerKind {
    #[inline]
    pub fn is_local(&self) -> bool {
        matches!(self, EventTriggerKind::Local)
    }

    #[inline]
    pub fn is_import(&self) -> bool {
        matches!(self, EventTriggerKind::Import)
    }

    #[inline]
    pub fn is_checkout(&self) -> bool {
        matches!(self, EventTriggerKind::Checkout)
    }
}

#[derive(Debug, Clone)]
pub struct DiffEvent<'a> {
    /// The receiver of the event.
    pub current_target: Option<ContainerID>,
    /// A list of events that should be received by the current target.
    pub events: &'a [&'a ContainerDiff],
    pub event_meta: &'a DocDiff,
}

impl DocDiff {
    pub(crate) fn changes_for_undo(&self) -> impl Iterator<Item = &ContainerDiff> + Clone {
        self.diff.iter().chain(&self.hidden_changes)
    }
}

/// It's the exposed event type.
/// It's exposed to the user. The user can use this to apply the diff to their local state.
///
/// [DocDiff] may include the diff that calculated from several transactions and imports.
/// They all should have the same origin and local flag.
#[derive(Debug, Clone)]
pub struct DocDiff {
    pub from: Frontiers,
    /// The state's version right before the first change of this event.
    /// `from` is the version after the previous event; the two differ when
    /// the state moved in between without an event (a move that changed
    /// nothing visible, a checkout nobody recorded).
    pub(crate) state_from: Frontiers,
    pub to: Frontiers,
    pub origin: InternalString,
    pub by: EventTriggerKind,
    pub diff: Vec<ContainerDiff>,
    /// Changes below a hidden container, without a public event path. An undo
    /// may make the container visible again without recreating its contents.
    pub(crate) hidden_changes: Vec<ContainerDiff>,
    /// The inverse of the local commits in this event, when an undo manager
    /// asked for it and they are contiguous. See [`crate::undo::LocalInverse`].
    pub(crate) local_inverse: Option<std::sync::Arc<crate::undo::LocalInverse>>,
    /// Set if an undo/redo made this change or it is a reply to one, see `undo::reply`.
    pub(crate) undone_by: Option<crate::undo::reply::UndoneBy>,
    /// This event's place in the order the undo managers get events.
    pub(crate) undo_turn: crate::undo::delivery::Turn<crate::undo::delivery::UndoOrder>,
    /// This event's place in the order the public subscribers get events.
    pub(crate) public_turn: crate::undo::delivery::Turn<crate::undo::delivery::PublicOrder>,
    /// For a checkout: the next op id of the document's peer.
    pub(crate) next_id: Option<loro_common::ID>,
}

#[derive(Debug, Clone)]
pub(crate) struct InternalContainerDiff {
    pub(crate) idx: ContainerIdx,
    /// Indicates whether this event was generated by a container that has been resurrected during a checkout operation.
    pub(crate) bring_back: bool,
    pub(crate) diff: DiffVariant,
    /// This mode decides how should we apply the diff.
    pub(crate) diff_mode: DiffMode,
    /// See [`ContainerDiff::kept`].
    pub(crate) kept: Option<KeptChange>,
}

#[derive(Default, Debug, Clone, EnumAsInner)]
pub(crate) enum DiffVariant {
    #[default]
    None,
    Internal(InternalDiff),
    External(Diff),
}

/// It's used for transmitting and recording the diff internally.
///
/// It can be convert into a [DocDiff].
// Internally, we need to batch the diff then calculate the event. Because
// we need to sort the diff by containers' created time, to make sure the
// the path to each container is up-to-date.
#[derive(Debug, Clone)]
pub(crate) struct InternalDocDiff<'a> {
    pub(crate) origin: InternalString,
    pub(crate) by: EventTriggerKind,
    /// The values inside this array is in random order
    pub(crate) diff: Cow<'a, [InternalContainerDiff]>,
    pub(crate) new_version: Cow<'a, Frontiers>,
    /// For a local commit with an undo manager attached: its inverse.
    pub(crate) local_inverse: Option<std::sync::Arc<crate::undo::LocalInverse>>,
    /// Set if an undo/redo made this change or it is a reply to one, see `undo::reply`.
    pub(crate) undone_by: Option<crate::undo::reply::UndoneBy>,
}

impl InternalDocDiff<'_> {
    pub fn into_owned(self) -> InternalDocDiff<'static> {
        InternalDocDiff {
            origin: self.origin,
            by: self.by,
            diff: Cow::Owned((*self.diff).to_owned()),
            new_version: Cow::Owned((*self.new_version).to_owned()),
            local_inverse: self.local_inverse,
            undone_by: self.undone_by,
        }
    }

    pub fn can_merge(&self, other: &Self) -> bool {
        self.by == other.by
    }
}

pub type Path = SmallVec<[Index; 4]>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, enum_as_inner::EnumAsInner)]
pub enum Index {
    Key(InternalString),
    Seq(usize),
    Node(TreeID),
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Key(arg0) => write!(f, "Index::Key(\"{}\")", arg0),
            Self::Seq(arg0) => write!(f, "Index::Seq({})", arg0),
            Self::Node(arg0) => write!(f, "Index::Node({})", arg0),
        }
    }
}

impl std::fmt::Display for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Index::Key(key) => write!(f, "{}", key),
            Index::Seq(s) => write!(f, "{}", s),
            Index::Node(id) => write!(f, "{}@{}", id.peer, id.counter),
        }
    }
}

impl From<usize> for Index {
    fn from(s: usize) -> Self {
        Index::Seq(s)
    }
}

impl TryFrom<&str> for Index {
    type Error = &'static str;
    fn try_from(s: &str) -> Result<Self, &'static str> {
        if s.is_empty() {
            return Ok(Index::Key(InternalString::default()));
        }

        let c = s.chars().next().unwrap();
        if c.is_ascii_digit() {
            if let Ok(seq) = s.parse::<usize>() {
                Ok(Index::Seq(seq))
            } else if let Ok(id) = s.try_into() {
                Ok(Index::Node(id))
            } else {
                Ok(Index::Key(InternalString::from(s)))
            }
        } else {
            Ok(Index::Key(InternalString::from(s)))
        }
    }
}

impl DiffVariant {
    pub fn compose(self, other: Self) -> Result<Self, Self> {
        match (self, other) {
            (DiffVariant::Internal(a), DiffVariant::Internal(b)) => {
                Ok(DiffVariant::Internal(a.compose(b)?))
            }
            (DiffVariant::External(a), DiffVariant::External(b)) => {
                Ok(DiffVariant::External(a.compose(b)?))
            }
            (a, _) => Err(a),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            DiffVariant::Internal(diff) => diff.is_empty(),
            DiffVariant::External(diff) => diff.is_empty(),
            DiffVariant::None => true,
        }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, EnumAsInner)]
pub(crate) enum InternalDiff {
    ListRaw(DeltaRope<ListRawSlice, ()>),
    /// This always uses entity indexes.
    RichtextRaw(DeltaRope<RichtextStateChunk, ()>),
    Map(MapDelta),
    Tree(TreeDelta),
    MovableList(MovableListInnerDelta),
    #[cfg(feature = "counter")]
    Counter(CounterSum),
    Unknown,
}

impl From<InternalDiff> for DiffVariant {
    fn from(diff: InternalDiff) -> Self {
        DiffVariant::Internal(diff)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ListDeltaMeta {
    /// Whether the content of the insert is moved from
    /// a deletion in the same delta and **the value is not changed**.
    ///
    /// If true, this op must be a move op under the hood.
    /// But an insert created by a move op doesn't necessarily
    /// have this flag, because the insert content may not
    /// be moved from a deletion in the same delta.
    pub from_move: bool,
}

impl DeltaAttr for ListDeltaMeta {
    fn compose(&mut self, other: &Self) {
        self.from_move = self.from_move || other.from_move;
    }

    fn attr_is_empty(&self) -> bool {
        !self.from_move
    }
}

pub type ListDiffInsertItem = ArrayVec<ValueOrHandler, 8>;
pub type ListDiffItem = DeltaItem<ListDiffInsertItem, ListDeltaMeta>;
pub type ListDiff = DeltaRope<ListDiffInsertItem, ListDeltaMeta>;

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMeta(pub FxHashMap<String, LoroValue>);

impl From<TextMeta> for FxHashMap<String, LoroValue> {
    fn from(value: TextMeta) -> Self {
        value.0
    }
}

impl From<FxHashMap<String, LoroValue>> for TextMeta {
    fn from(value: FxHashMap<String, LoroValue>) -> Self {
        TextMeta(value)
    }
}

pub type TextDiffItem = DeltaItem<StringSlice, TextMeta>;
pub type TextDiff = DeltaRope<StringSlice, TextMeta>;

impl DeltaAttr for TextMeta {
    fn compose(&mut self, other: &Self) {
        for (key, value) in other.0.iter() {
            self.0.insert(key.clone(), value.clone());
        }
    }

    fn attr_is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(feature = "counter")]
pub use crate::counter_sum::CounterSum;

/// Diff is the diff between two versions of a container.
/// It's used to describe the change of a container and the events.
///
/// # Internal
///
/// Text index variants:
///
/// - When `wasm` is enabled, it should use utf16 indexes.
/// - When `wasm` is disabled, it should use unicode indexes.
#[non_exhaustive]
#[derive(Debug, Clone, EnumAsInner)]
pub enum Diff {
    List(ListDiff),
    /// - When feature `wasm` is enabled, it should use utf16 indexes.
    /// - When feature `wasm` is disabled, it should use unicode indexes.
    Text(TextDiff),
    Map(ResolvedMapDelta),
    Tree(TreeDiff),
    #[cfg(feature = "counter")]
    Counter(CounterSum),
    Unknown,
}

impl From<Diff> for DiffVariant {
    fn from(diff: Diff) -> Self {
        DiffVariant::External(diff)
    }
}

impl InternalDiff {
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            InternalDiff::ListRaw(s) => s.is_empty(),
            InternalDiff::RichtextRaw(t) => t.is_empty(),
            InternalDiff::Map(m) => m.updated.is_empty(),
            InternalDiff::Tree(t) => t.is_empty(),
            InternalDiff::MovableList(t) => t.is_empty(),
            // 0 is empty. A smaller nonzero delta such as 1e-17 is a real increment.
            #[cfg(feature = "counter")]
            InternalDiff::Counter(c) => c.is_zero(),
            InternalDiff::Unknown => true,
        }
    }

    pub(crate) fn compose(self, diff: InternalDiff) -> Result<Self, Self> {
        // PERF: avoid clone
        match (self, diff) {
            (InternalDiff::ListRaw(mut a), InternalDiff::ListRaw(b)) => {
                a.compose(&b);
                Ok(InternalDiff::ListRaw(a))
            }
            (InternalDiff::RichtextRaw(mut a), InternalDiff::RichtextRaw(b)) => {
                a.compose(&b);
                Ok(InternalDiff::RichtextRaw(a))
            }
            (InternalDiff::Map(a), InternalDiff::Map(b)) => Ok(InternalDiff::Map(a.compose(b))),
            #[cfg(feature = "counter")]
            (InternalDiff::Counter(mut a), InternalDiff::Counter(b)) => {
                a.merge(b);
                Ok(InternalDiff::Counter(a))
            }
            (InternalDiff::Tree(a), InternalDiff::Tree(b)) => Ok(InternalDiff::Tree(a.compose(b))),
            (a, _) => Err(a),
        }
    }
}

impl Diff {
    pub fn compose_ref(&mut self, diff: &Diff) {
        match (self, diff) {
            (Diff::List(a), Diff::List(b)) => {
                a.compose(b);
            }
            (Diff::Text(a), Diff::Text(b)) => {
                a.compose(b);
            }
            (Diff::Map(a), Diff::Map(b)) => {
                // Move the accumulator out instead of cloning it, so composing
                // a long run of fragments stays linear rather than O(n^2).
                *a = std::mem::take(a).compose(b.clone());
            }
            (Diff::Tree(a), Diff::Tree(b)) => {
                *a = std::mem::take(a).compose(b.clone());
            }
            #[cfg(feature = "counter")]
            (Diff::Counter(a), Diff::Counter(b)) => a.merge(b.clone()),
            // Unknown containers have no diff content
            (Diff::Unknown, Diff::Unknown) => {}
            (_, _) => unreachable!(),
        }
    }

    pub fn compose(self, diff: Diff) -> Result<Self, Self> {
        // PERF: avoid clone
        match (self, diff) {
            (Diff::List(mut a), Diff::List(b)) => {
                a.compose(&b);
                Ok(Diff::List(a))
            }
            (Diff::Text(mut a), Diff::Text(b)) => {
                a.compose(&b);
                Ok(Diff::Text(a))
            }
            (Diff::Map(a), Diff::Map(b)) => Ok(Diff::Map(a.compose(b))),

            (Diff::Tree(a), Diff::Tree(b)) => Ok(Diff::Tree(a.compose(b))),
            #[cfg(feature = "counter")]
            (Diff::Counter(mut a), Diff::Counter(b)) => {
                a.merge(b);
                Ok(Diff::Counter(a))
            }
            (a, _) => Err(a),
        }
    }

    // Transform this diff based on the other diff
    pub fn transform(&mut self, other: &Self, left_prior: bool) {
        match (self, other) {
            (Diff::List(a), Diff::List(b)) => a.transform_(b, left_prior),
            (Diff::Text(a), Diff::Text(b)) => a.transform_(b, left_prior),
            (Diff::Map(a), Diff::Map(b)) => a.transform(b, left_prior),
            (Diff::Tree(a), Diff::Tree(b)) => a.transform(b, left_prior),
            #[cfg(feature = "counter")]
            (Diff::Counter(_a), Diff::Counter(_b)) => {
                // Counter operations commute; no transformation is needed.
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Diff::List(s) => s.is_empty(),
            Diff::Text(t) => t.is_empty(),
            Diff::Map(m) => m.updated.is_empty(),
            Diff::Tree(t) => t.diff.is_empty(),
            // Same rule as `InternalDiff`: only an exact 0 is an empty counter diff.
            #[cfg(feature = "counter")]
            Diff::Counter(c) => c.is_zero(),
            Diff::Unknown => true,
        }
    }

    /// Transform the cursor based on this diff
    pub(crate) fn transform_cursor(&self, pos: usize, left_prior: bool) -> usize {
        match self {
            Diff::List(list) => list.transform_pos(pos, left_prior),
            Diff::Text(text) => text.transform_pos(pos, left_prior),
            _ => pos,
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        fn value_or_handler_bytes(vh: &ValueOrHandler) -> usize {
            match vh {
                ValueOrHandler::Value(v) => v.estimated_heap_bytes(),
                ValueOrHandler::Handler(h) => container_id_estimated_bytes(&h.id()),
            }
        }

        match self {
            Diff::List(list) => {
                let mut total = list.node_len() * std::mem::size_of::<ListDiffItem>();
                for item in list.iter() {
                    if let DeltaItem::Replace { value, .. } = item {
                        for vh in value.iter() {
                            total = total.saturating_add(value_or_handler_bytes(vh));
                        }
                    }
                }
                total
            }
            Diff::Text(text) => {
                let mut total = text.node_len() * std::mem::size_of::<TextDiffItem>();
                for item in text.iter() {
                    if let DeltaItem::Replace { value, attr, .. } = item {
                        total = total.saturating_add(value.len_bytes());
                        if !attr.0.is_empty() {
                            total = total.saturating_add(
                                attr.0.capacity()
                                    * (std::mem::size_of::<String>()
                                        + std::mem::size_of::<LoroValue>()
                                        + 8),
                            );
                            for (k, v) in attr.0.iter() {
                                total = total.saturating_add(k.capacity()).saturating_add(
                                    v.estimated_heap_bytes()
                                        .saturating_sub(std::mem::size_of::<LoroValue>()),
                                );
                            }
                        }
                    }
                }
                total
            }
            Diff::Map(map) => {
                let mut total = map.updated.capacity()
                    * (std::mem::size_of::<InternalString>()
                        + std::mem::size_of::<crate::delta::ResolvedMapValue>()
                        + 8);
                for mv in map.updated.values() {
                    if let Some(vh) = &mv.value {
                        total = total.saturating_add(
                            value_or_handler_bytes(vh)
                                .saturating_sub(std::mem::size_of::<LoroValue>()),
                        );
                    }
                }
                total
            }
            Diff::Tree(tree) => {
                tree.diff.capacity() * std::mem::size_of::<crate::delta::TreeDiffItem>()
            }
            #[cfg(feature = "counter")]
            Diff::Counter(sum) => sum.heap_bytes(),
            Diff::Unknown => 0,
        }
    }
}

#[inline]
pub(crate) fn container_id_estimated_bytes(id: &ContainerID) -> usize {
    match id {
        ContainerID::Root { name, .. } => {
            std::mem::size_of::<ContainerID>().saturating_add(name.len())
        }
        ContainerID::Normal { .. } => std::mem::size_of::<ContainerID>(),
    }
}

pub fn str_to_path(s: &str) -> Option<Vec<Index>> {
    s.split('/').map(|x| x.try_into()).try_collect().ok()
}

pub fn path_to_str(path: &[Index]) -> String {
    path.iter().map(|x| x.to_string()).join("/")
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use itertools::Itertools;
    use loro_common::LoroValue;

    use crate::{cursor::PosType, ApplyDiff, LoroDoc};

    #[test]
    fn test_text_event() {
        let loro = LoroDoc::new();
        let _g = loro.subscribe_root(Arc::new(|event| {
            let mut value = LoroValue::String(Default::default());
            value.apply_diff(&event.events.iter().map(|x| x.diff.clone()).collect_vec());
            assert_eq!(value, "h223ello".into());
        }));
        let mut txn = loro.txn().unwrap();
        let text = loro.get_text("id");
        text.insert_with_txn(&mut txn, 0, "hello", PosType::Unicode)
            .unwrap();
        text.insert_with_txn(&mut txn, 1, "223", PosType::Unicode)
            .unwrap();
        txn.commit().unwrap();
    }
}
