use std::{
    io::Write,
    ops::RangeBounds,
    sync::{Arc, Weak},
};

use super::{ApplyLocalOpReturn, ContainerState, DiffApplyContext, FastStateSnapshot};
use crate::{
    configure::Configure,
    container::{idx::ContainerIdx, list::list_op::ListOp, ContainerID},
    event::{Diff, Index, InternalDiff, ListDiff},
    handler::ValueOrHandler,
    op::{ListSlice, Op, RawOp, RawOpContent},
    LoroDocInner, LoroValue,
};

use generic_btree::{iter, BTree, Cursor, LeafIndex, LengthFinder, UseLengthFinder};
use loro_common::{IdFull, LoroResult, ID};
use loro_delta::array_vec::ArrayVec;
use loro_common::FxHashMap;
use smallvec::SmallVec;

const TINY_LIST_MAX: usize = 4;

#[derive(Debug, Clone)]
pub struct ListState {
    idx: ContainerIdx,
    list: ListEntries,
}

#[derive(Debug, Clone)]
pub(crate) struct Elem {
    pub v: LoroValue,
    pub id: IdFull,
}

crate::state::impl_unit_btree_elem!(Elem);

struct ListImpl;
crate::state::impl_additive_btree_trait!(ListImpl, elem = Elem, cache = isize, elem_cache = |_e| 1);

impl UseLengthFinder<ListImpl> for ListImpl {
    fn get_len(cache: &isize) -> usize {
        *cache as usize
    }
}

#[derive(Debug, Clone)]
enum ListEntries {
    Tiny {
        entries: SmallVec<[Elem; 1]>,
        child_container_to_index: Option<Box<FxHashMap<ContainerID, usize>>>,
    },
    Tree {
        tree: BTree<ListImpl>,
        child_container_to_index: Option<Box<FxHashMap<ContainerID, LeafIndex>>>,
    },
}

impl ListEntries {
    fn new_tiny() -> Self {
        Self::Tiny {
            entries: SmallVec::new(),
            child_container_to_index: None,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Tiny { entries, .. } => entries.is_empty(),
            Self::Tree { tree, .. } => tree.is_empty(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Tiny { entries, .. } => entries.len(),
            Self::Tree { tree, .. } => *tree.root_cache() as usize,
        }
    }

    fn iter(&self) -> Box<dyn Iterator<Item = &Elem> + '_> {
        match self {
            Self::Tiny { entries, .. } => Box::new(entries.iter()),
            Self::Tree { tree, .. } => Box::new(tree.iter()),
        }
    }
}

impl ListState {
    pub fn new(idx: ContainerIdx) -> Self {
        Self {
            idx,
            list: ListEntries::new_tiny(),
        }
    }

    fn rebuild_tiny_child_index(&mut self) {
        let ListEntries::Tiny {
            entries,
            child_container_to_index,
        } = &mut self.list
        else {
            return;
        };

        if let Some(map) = child_container_to_index.as_mut() {
            map.clear();
        }
        for (index, elem) in entries.iter().enumerate() {
            if let LoroValue::Container(id) = &elem.v {
                child_container_to_index
                    .get_or_insert_with(Default::default)
                    .insert(id.clone(), index);
            }
        }
        if child_container_to_index
            .as_ref()
            .is_some_and(|map| map.is_empty())
        {
            *child_container_to_index = None;
        }
    }

    fn upgrade_to_tree(&mut self) {
        let ListEntries::Tiny { entries, .. } =
            std::mem::replace(&mut self.list, ListEntries::new_tiny())
        else {
            return;
        };

        let mut tree = BTree::new();
        let mut child_container_to_index: Option<Box<FxHashMap<ContainerID, LeafIndex>>> = None;
        for elem in entries {
            let container = elem.v.as_container().cloned();
            let leaf = tree.push(elem);
            if let Some(container) = container {
                child_container_to_index
                    .get_or_insert_with(Default::default)
                    .insert(container, leaf.leaf);
            }
        }

        self.list = ListEntries::Tree {
            tree,
            child_container_to_index,
        };
    }

    fn downgrade_tree_if_tiny(&mut self) {
        let ListEntries::Tree { tree, .. } = &self.list else {
            return;
        };

        if *tree.root_cache() as usize > TINY_LIST_MAX {
            return;
        }

        let entries = tree.iter().cloned().collect();
        self.list = ListEntries::Tiny {
            entries,
            child_container_to_index: None,
        };
        self.rebuild_tiny_child_index();
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        fn value_extra_bytes(elem: &Elem) -> usize {
            elem.v
                .estimated_heap_bytes()
                .saturating_sub(std::mem::size_of::<LoroValue>())
        }
        fn child_index_bytes<V>(map: &Option<Box<FxHashMap<ContainerID, V>>>) -> usize {
            map.as_ref().map_or(0, |map| {
                std::mem::size_of::<FxHashMap<ContainerID, V>>()
                    + map.capacity()
                        * (std::mem::size_of::<ContainerID>() + std::mem::size_of::<V>() + 8)
            })
        }

        let entries_bytes = match &self.list {
            ListEntries::Tiny {
                entries,
                child_container_to_index,
            } => {
                entries.capacity() * std::mem::size_of::<Elem>()
                    + entries.iter().map(value_extra_bytes).sum::<usize>()
                    + child_index_bytes(child_container_to_index)
            }
            ListEntries::Tree {
                tree,
                child_container_to_index,
            } => {
                tree.iter()
                    .map(|elem| std::mem::size_of::<Elem>() + 16 + value_extra_bytes(elem))
                    .sum::<usize>()
                    + child_index_bytes(child_container_to_index)
            }
        };
        std::mem::size_of::<Self>().saturating_add(entries_bytes)
    }

    pub(crate) fn has_child_containers(&self) -> bool {
        match &self.list {
            ListEntries::Tiny {
                child_container_to_index,
                ..
            } => child_container_to_index
                .as_ref()
                .is_some_and(|m| !m.is_empty()),
            ListEntries::Tree {
                child_container_to_index,
                ..
            } => child_container_to_index
                .as_ref()
                .is_some_and(|m| !m.is_empty()),
        }
    }

    pub fn contains_child_container(&self, id: &ContainerID) -> bool {
        match &self.list {
            ListEntries::Tiny {
                entries,
                child_container_to_index,
            } => child_container_to_index
                .as_ref()
                .and_then(|map| map.get(id))
                .is_some_and(|index| {
                    entries
                        .get(*index)
                        .is_some_and(|elem| elem.v.as_container() == Some(id))
                }),
            ListEntries::Tree {
                tree,
                child_container_to_index,
            } => child_container_to_index
                .as_ref()
                .and_then(|map| map.get(id))
                .is_some_and(|leaf| tree.get_elem(*leaf).is_some()),
        }
    }

    pub fn get_child_container_index(&self, id: &ContainerID) -> Option<usize> {
        let (leaf, list) = match &self.list {
            ListEntries::Tiny {
                entries,
                child_container_to_index,
            } => {
                let index = *child_container_to_index.as_ref()?.get(id)?;
                entries.get(index)?;
                return Some(index);
            }
            ListEntries::Tree {
                tree,
                child_container_to_index,
            } => (*child_container_to_index.as_ref()?.get(id)?, tree),
        };

        list.get_elem(leaf)?;
        let mut index = 0;
        list.visit_previous_caches(Cursor { leaf, offset: 0 }, |cache| match cache {
            generic_btree::PreviousCache::NodeCache(cache) => {
                index += *cache;
            }
            generic_btree::PreviousCache::PrevSiblingElem(..) => {
                index += 1;
            }
            generic_btree::PreviousCache::ThisElemAndOffset { .. } => {}
        });

        Some(index as usize)
    }

    fn insert_inner(&mut self, index: Option<usize>, value: LoroValue, id: IdFull) {
        if let Some(index) = index {
            if index > self.len() {
                panic!("Index {index} out of range. The length is {}", self.len());
            }
        }

        if let ListEntries::Tiny { entries, .. } = &mut self.list {
            if entries.len() < TINY_LIST_MAX {
                let elem = Elem { v: value, id };
                match index {
                    Some(index) => entries.insert(index, elem),
                    None => entries.push(elem),
                }
                self.rebuild_tiny_child_index();
                return;
            }

            self.upgrade_to_tree();
        }

        let ListEntries::Tree {
            tree,
            child_container_to_index,
        } = &mut self.list
        else {
            unreachable!()
        };
        let container = value.as_container().cloned();
        let elem = Elem { v: value, id };
        let leaf = match index {
            Some(index) => {
                let (leaf, data) = tree.insert::<LengthFinder>(&index, elem);
                assert!(data.arr.is_empty());
                leaf
            }
            None => tree.push(elem),
        };

        if let Some(container) = container {
            child_container_to_index
                .get_or_insert_with(Default::default)
                .insert(container, leaf.leaf);
        }
    }

    pub fn insert(&mut self, index: usize, value: LoroValue, id: IdFull) {
        self.insert_inner(Some(index), value, id);
    }

    pub fn push(&mut self, value: LoroValue, id: IdFull) {
        self.insert_inner(None, value, id);
    }

    pub fn delete(&mut self, index: usize) -> LoroValue {
        if let ListEntries::Tiny { entries, .. } = &mut self.list {
            let elem = entries.remove(index);
            self.rebuild_tiny_child_index();
            return elem.v;
        }

        let ListEntries::Tree {
            tree,
            child_container_to_index,
        } = &mut self.list
        else {
            unreachable!()
        };
        let leaf = tree.query::<LengthFinder>(&index);
        let leaf = tree.remove_leaf(leaf.unwrap().cursor).unwrap();
        if leaf.v.is_container() {
            if let Some(map) = child_container_to_index.as_mut() {
                map.remove(leaf.v.as_container().unwrap());
                if map.is_empty() {
                    *child_container_to_index = None;
                }
            }
        }
        self.downgrade_tree_if_tiny();
        leaf.v
    }

    pub fn delete_range(
        &mut self,
        range: impl RangeBounds<usize>,
        mut notify_deletion: Option<&mut Vec<ContainerID>>,
    ) {
        let start: usize = match range.start_bound() {
            std::ops::Bound::Included(x) => *x,
            std::ops::Bound::Excluded(x) => *x + 1,
            std::ops::Bound::Unbounded => 0,
        };
        let end: usize = match range.end_bound() {
            std::ops::Bound::Included(x) => *x + 1,
            std::ops::Bound::Excluded(x) => *x,
            std::ops::Bound::Unbounded => self.len(),
        };

        if let ListEntries::Tiny { entries, .. } = &mut self.list {
            for elem in entries.drain(start..end) {
                if let LoroValue::Container(c) = elem.v {
                    if let Some(notify_deletion) = &mut notify_deletion {
                        notify_deletion.push(c);
                    }
                }
            }
            self.rebuild_tiny_child_index();
            return;
        }

        if end - start == 1 {
            if let LoroValue::Container(c) = self.delete(start) {
                if let Some(notify_deletion) = &mut notify_deletion {
                    notify_deletion.push(c);
                }
            }
            return;
        }

        let ListEntries::Tree {
            tree,
            child_container_to_index,
        } = &mut self.list
        else {
            unreachable!()
        };
        let q = start..end;
        let start1 = tree.query::<LengthFinder>(&q.start);
        let end1 = tree.query::<LengthFinder>(&q.end);
        for v in iter::Drain::new(tree, start1, end1) {
            if v.v.is_container() {
                if let Some(map) = child_container_to_index.as_mut() {
                    map.remove(v.v.as_container().unwrap());
                }
                if let Some(notify_deletion) = &mut notify_deletion {
                    notify_deletion.push(v.v.into_container().unwrap());
                }
            }
        }
        if child_container_to_index
            .as_ref()
            .is_some_and(|map| map.is_empty())
        {
            *child_container_to_index = None;
        }
        self.downgrade_tree_if_tiny();
    }

    // PERF: use &[LoroValue]
    // PERF: batch
    pub fn insert_batch(&mut self, index: usize, values: Vec<LoroValue>, start_id: IdFull) {
        let mut id = start_id;
        for (i, value) in values.into_iter().enumerate() {
            self.insert(index + i, value, id);
            id = id.inc(1);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &LoroValue> {
        self.iter_with_id().map(|x| &x.v)
    }

    #[allow(unused)]
    pub(crate) fn iter_with_id(&self) -> Box<dyn Iterator<Item = &Elem> + '_> {
        self.list.iter()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    fn to_vec(&self) -> Vec<LoroValue> {
        let mut ans = Vec::with_capacity(self.len());
        for value in self.list.iter() {
            ans.push(value.v.clone());
        }
        ans
    }

    fn get_elem(&self, index: usize) -> Option<&Elem> {
        match &self.list {
            ListEntries::Tiny { entries, .. } => entries.get(index),
            ListEntries::Tree { tree, .. } => {
                let result = tree.query::<LengthFinder>(&index)?;
                result.found.then(|| result.elem(tree).unwrap())
            }
        }
    }

    pub fn get(&self, index: usize) -> Option<&LoroValue> {
        self.get_elem(index).map(|elem| &elem.v)
    }

    pub fn get_id_at(&self, index: usize) -> Option<IdFull> {
        self.get_elem(index).map(|elem| elem.id)
    }

    #[cfg(test)]
    pub(crate) fn check(&self) {
        for value in self.iter() {
            if let LoroValue::Container(c) = value {
                self.get_child_index(c).unwrap();
            }
        }
    }

    pub fn get_index_of_id(&self, id: ID) -> Option<usize> {
        for (i, elem) in self.iter_with_id().enumerate() {
            if elem.id.id() == id {
                return Some(i);
            }
        }
        None
    }

    fn apply_diff_inner(
        &mut self,
        diff: InternalDiff,
        mut out: Option<(&mut ListDiff, &Arc<LoroDocInner>)>,
    ) {
        let InternalDiff::ListRaw(delta) = diff else {
            unreachable!()
        };
        let mut index = 0;
        for span in delta.iter() {
            match span {
                loro_delta::DeltaItem::Retain { len, .. } => {
                    index += len;
                    if let Some((ans, _)) = &mut out {
                        ans.push_retain(*len, Default::default());
                    }
                }
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if let Some(value) = &value.0 {
                        let mut arr = Vec::new();
                        match &value.values {
                            either::Either::Left(values) => {
                                arr.extend_from_slice(values.as_slice())
                            }
                            either::Either::Right(v) => arr.push(v.clone()),
                        }
                        if let Some((ans, doc)) = &mut out {
                            let doc = *doc;
                            for arr in ArrayVec::from_many(
                                arr.iter()
                                    .map(|v| ValueOrHandler::from_value(v.clone(), doc)),
                            ) {
                                ans.push_insert(arr, Default::default());
                            }
                        }
                        let len = arr.len();
                        self.insert_batch(index, arr, value.id);
                        index += len;
                    }
                    if *delete > 0 {
                        self.delete_range(index..index + delete, None);
                        if let Some((ans, _)) = &mut out {
                            ans.push_delete(*delete);
                        }
                    }
                }
            }
        }
    }
}

impl ContainerState for ListState {
    fn container_idx(&self) -> ContainerIdx {
        self.idx
    }

    fn is_state_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn apply_diff_and_convert(
        &mut self,
        diff: InternalDiff,
        DiffApplyContext { doc, .. }: DiffApplyContext,
    ) -> Diff {
        let mut ans: ListDiff = ListDiff::default();
        let doc = doc.upgrade().unwrap();
        self.apply_diff_inner(diff, Some((&mut ans, &doc)));
        Diff::List(ans)
    }

    fn validate_diff(&self, diff: &InternalDiff) -> LoroResult<()> {
        let InternalDiff::ListRaw(delta) = diff else {
            unreachable!()
        };
        use crate::state::snapshot_codec::{
            validate_sequence_delta_bounds, SequenceBoundsKind, SequenceOp,
        };
        validate_sequence_delta_bounds(
            SequenceBoundsKind::List,
            self.len(),
            delta.iter().map(|span| match span {
                loro_delta::DeltaItem::Retain { len, .. } => SequenceOp::Retain(*len),
                loro_delta::DeltaItem::Replace { value, delete, .. } => SequenceOp::Replace {
                    insert: value.0.as_ref().map_or(0, |v| v.len()),
                    delete: *delete,
                },
            }),
        )
    }

    fn undo_record(&mut self, diff: &InternalDiff) -> super::undo_log::StateUndo {
        use super::undo_log::ListUndoStep;
        let InternalDiff::ListRaw(delta) = diff else {
            unreachable!()
        };
        let mut steps = Vec::new();
        // `index` is in the list as the diff has changed it so far; `index +
        // deleted - inserted` is the same position in the list before the diff.
        let (mut index, mut inserted, mut deleted) = (0usize, 0usize, 0usize);
        for span in delta.iter() {
            match span {
                loro_delta::DeltaItem::Retain { len, .. } => index += len,
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if let Some(value) = &value.0 {
                        let len = value.len();
                        steps.push(ListUndoStep::Inserted { index, len });
                        index += len;
                        inserted += len;
                    }
                    if *delete > 0 {
                        let old = index + deleted - inserted;
                        let elems = (old..old + delete)
                            .map(|i| {
                                (
                                    self.get(i).expect("validated list delete").clone(),
                                    self.get_id_at(i).expect("validated list delete"),
                                )
                            })
                            .collect();
                        steps.push(ListUndoStep::Deleted { index, elems });
                        deleted += delete;
                    }
                }
            }
        }
        super::undo_log::StateUndo::List(steps)
    }

    fn apply_undo(&mut self, undo: super::undo_log::StateUndo) {
        use super::undo_log::ListUndoStep;
        let super::undo_log::StateUndo::List(steps) = undo else {
            unreachable!()
        };
        for step in steps.into_iter().rev() {
            match step {
                ListUndoStep::Inserted { index, len } => {
                    self.delete_range(index..index + len, None)
                }
                ListUndoStep::Deleted { index, elems } => {
                    for (i, (value, id)) in elems.into_iter().enumerate() {
                        self.insert(index + i, value, id);
                    }
                }
            }
        }
    }

    fn apply_diff(&mut self, diff: InternalDiff, _: DiffApplyContext) -> LoroResult<()> {
        self.apply_diff_inner(diff, None);
        Ok(())
    }

    fn apply_local_op(&mut self, op: &RawOp, _: &Op) -> LoroResult<ApplyLocalOpReturn> {
        let mut ans: ApplyLocalOpReturn = Default::default();
        match &op.content {
            RawOpContent::List(list) => match list {
                ListOp::Insert { slice, pos } => match slice {
                    ListSlice::RawData(list) => match list {
                        std::borrow::Cow::Borrowed(list) => {
                            self.insert_batch(*pos, list.to_vec(), op.id_full());
                        }
                        std::borrow::Cow::Owned(list) => {
                            self.insert_batch(*pos, list.clone(), op.id_full());
                        }
                    },
                    _ => unreachable!(),
                },
                ListOp::Delete(del) => {
                    self.delete_range(del.span.to_urange(), Some(&mut ans.deleted_containers));
                }
                ListOp::Move { .. } => {
                    unreachable!()
                }
                ListOp::StyleStart { .. } => unreachable!(),
                ListOp::StyleEnd { .. } => unreachable!(),
                ListOp::Set { .. } => {
                    unreachable!()
                }
            },
            _ => unreachable!(),
        }
        Ok(ans)
    }

    #[doc = " Convert a state to a diff that when apply this diff on a empty state,"]
    #[doc = " the state will be the same as this state."]
    fn to_diff(&mut self, doc: &Weak<LoroDocInner>) -> Diff {
        let doc = &doc.upgrade().unwrap();
        Diff::List(ListDiff::from_many(
            self.to_vec()
                .into_iter()
                .map(|v| ValueOrHandler::from_value(v, doc)),
        ))
    }

    fn get_value(&mut self) -> LoroValue {
        let ans = self.to_vec();
        LoroValue::List(ans.into())
    }

    fn get_child_index(&self, id: &ContainerID) -> Option<Index> {
        self.get_child_container_index(id).map(Index::Seq)
    }

    fn contains_child(&self, id: &ContainerID) -> bool {
        self.contains_child_container(id)
    }

    fn get_child_containers(&self) -> Vec<ContainerID> {
        let mut ans = Vec::new();
        for elem in self.iter_with_id() {
            if elem.v.is_container() {
                ans.push(elem.v.as_container().unwrap().clone());
            }
        }
        ans
    }

    fn fork(&self, _config: &Configure) -> Self {
        self.clone()
    }
}

mod snapshot {
    use loro_common::PeerID;
    use serde_columnar::columnar;

    use crate::{
        encoding::value_register::ValueRegister,
        state::{
            snapshot_codec::{
                decode_peer_table, state_decode_error, write_peer_table, ColumnarIdFull,
            },
            ContainerCreationContext,
        },
    };

    use super::*;

    #[columnar(ser, de)]
    struct EncodedListIds {
        #[columnar(class = "vec")]
        ids: Vec<ColumnarIdFull>,
    }

    impl FastStateSnapshot for ListState {
        /// Encodes the ListState snapshot in a compact binary format:
        /// 1. Encodes the list values using postcard serialization
        /// 2. Encodes a table of unique peer IDs
        /// 3. For each element, encodes its ID as:
        ///    - Index of the peer ID in the table (LEB128)
        ///    - Counter (LEB128)
        ///    - Lamport timestamp (LEB128)
        fn encode_snapshot_fast<W: Write>(&mut self, mut w: W) {
            let value = self.get_value().into_list().unwrap();
            crate::state::value_decode::encode_list(&value, &mut w).unwrap();
            let mut peers: ValueRegister<PeerID> = ValueRegister::new();
            let mut ids = Vec::with_capacity(self.len());
            for elem in self.iter_with_id() {
                ids.push(ColumnarIdFull::encode(elem.id, &mut peers));
            }

            write_peer_table(peers.vec(), &mut w);
            let id_bytes = serde_columnar::to_vec(&EncodedListIds { ids })
                .unwrap_or_else(|_| crate::encoding::columnar_encode_failed());
            loro_common::write_all_infallible(&mut w, &id_bytes);
        }
        fn decode_value(bytes: &[u8]) -> LoroResult<(LoroValue, &[u8])> {
            crate::state::value_decode::decode_collection(bytes, false)
        }

        fn decode_snapshot_fast(
            idx: ContainerIdx,
            (v, mut bytes): (LoroValue, &[u8]),
            _ctx: ContainerCreationContext,
        ) -> LoroResult<Self>
        where
            Self: Sized,
        {
            const CTX: &str = "Decode list state failed";
            let peers = decode_peer_table(&mut bytes, CTX)?;

            let EncodedListIds { ids } = serde_columnar::from_bytes(bytes)
                .map_err(|err| state_decode_error(format!("{CTX}: invalid id table: {err}")))?;

            let list = v.as_list().unwrap();
            if ids.len() != list.len() {
                return Err(state_decode_error(format!(
                    "{CTX}: id/value length mismatch"
                )));
            }

            let mut ans = Self::new(idx);
            for (i, id) in ids.into_iter().enumerate() {
                ans.insert(i, list[i].clone(), id.decode(&peers, CTX)?);
            }

            Ok(ans)
        }
    }

    #[cfg(test)]
    mod tests {
        use loro_common::LoroValue;

        use crate::{container::idx::ContainerIdx, state::ContainerCreationContext};

        use super::*;

        #[test]
        fn list_fast_snapshot_rejects_negative_counter() {
            let mut bytes = Vec::new();
            postcard::to_io(&vec![LoroValue::I64(1)], &mut bytes).unwrap();
            leb128::write::unsigned(&mut bytes, 1).unwrap();
            bytes.extend_from_slice(&1_u64.to_le_bytes());
            bytes.extend_from_slice(
                &serde_columnar::to_vec(&EncodedListIds {
                    ids: vec![ColumnarIdFull {
                        peer_idx: 0,
                        counter: -1,
                        lamport_sub_counter: 1,
                    }],
                })
                .unwrap(),
            );

            let idx = ContainerIdx::from_index_and_type(0, loro_common::ContainerType::List);
            let (value, state_bytes) = ListState::decode_value(&bytes).unwrap();
            assert!(ListState::decode_snapshot_fast(
                idx,
                (value, state_bytes),
                ContainerCreationContext {
                    configure: &Default::default(),
                    peer: 0,
                },
            )
            .is_err());
        }
    }
}

#[cfg(test)]
mod test {
    use itertools::Itertools;
    use loro_common::{Counter, Lamport};

    use crate::state::ContainerCreationContext;

    use super::*;

    #[test]
    fn test() {
        let mut list = ListState::new(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::List,
        ));
        fn id(name: &str) -> ContainerID {
            ContainerID::new_root(name, crate::ContainerType::List)
        }
        list.insert(0, LoroValue::Container(id("abc")), IdFull::new(0, 0, 0));
        list.insert(0, LoroValue::Container(id("x")), IdFull::new(0, 0, 0));
        assert_eq!(list.get_child_container_index(&id("x")), Some(0));
        assert_eq!(list.get_child_container_index(&id("abc")), Some(1));
        list.insert(1, LoroValue::Bool(false), IdFull::new(0, 0, 0));
        assert_eq!(list.get_child_container_index(&id("x")), Some(0));
        assert_eq!(list.get_child_container_index(&id("abc")), Some(2));
    }

    #[test]
    fn test_list_fast_snapshot() {
        let mut list = ListState::new(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::List,
        ));
        let mut w = Vec::new();
        list.encode_snapshot_fast(&mut w);
        println!("Empty: {}", w.len());

        list.insert(0, LoroValue::I64(0), IdFull::new(0, 0, 0));
        list.insert(1, LoroValue::I64(2), IdFull::new(1, 1, 1));
        list.insert(2, LoroValue::I64(4), IdFull::new(1, 2, 2));
        let mut w = Vec::new();
        list.encode_snapshot_fast(&mut w);
        assert!(w.len() <= 39, "w.len() = {}", w.len());
        let (v, left) = ListState::decode_value(&w).unwrap();
        let mut new_list = ListState::decode_snapshot_fast(
            ContainerIdx::from_index_and_type(0, loro_common::ContainerType::List),
            (v.clone(), left),
            ContainerCreationContext {
                configure: &Default::default(),
                peer: 0,
            },
        )
        .unwrap();
        new_list.check();
        assert_eq!(
            new_list.get_value(),
            vec![LoroValue::I64(0), LoroValue::I64(2), LoroValue::I64(4)].into()
        );
        assert_eq!(new_list.get_value(), v);
        let v = new_list.list.iter().collect_vec();
        assert_eq!(v[0].id.peer, 0);
        assert_eq!(v[0].id.counter, 0 as Counter);
        assert_eq!(v[0].id.lamport, 0 as Lamport);

        assert_eq!(v[1].id.peer, 1);
        assert_eq!(v[1].id.counter, 1 as Counter);
        assert_eq!(v[1].id.lamport, 1 as Lamport);

        assert_eq!(v[2].id.peer, 1);
        assert_eq!(v[2].id.counter, 2 as Counter);
        assert_eq!(v[2].id.lamport, 2 as Lamport);
    }

    #[test]
    fn list_fast_snapshot_rejects_corrupt_state_metadata() {
        let idx = ContainerIdx::from_index_and_type(0, loro_common::ContainerType::List);
        let ctx = ContainerCreationContext {
            configure: &Default::default(),
            peer: 0,
        };

        let value = LoroValue::from(vec![LoroValue::I64(1)]);
        assert!(ListState::decode_snapshot_fast(idx, (value.clone(), &[1]), ctx).is_err());

        let mut empty = ListState::new(idx);
        let mut bytes = Vec::new();
        empty.encode_snapshot_fast(&mut bytes);
        let (_, state_bytes) = ListState::decode_value(&bytes).unwrap();
        assert!(ListState::decode_snapshot_fast(idx, (value, state_bytes), ctx).is_err());
    }

    #[test]
    fn lazy_child_container_index_skips_scalar_lists() {
        let mut list = ListState::new(ContainerIdx::from_index_and_type(
            0,
            loro_common::ContainerType::List,
        ));
        for i in 0..TINY_LIST_MAX + 8 {
            list.push(LoroValue::I64(i as i64), IdFull::new(1, i as i32, i as u32));
            let has_index = match &list.list {
                ListEntries::Tiny {
                    child_container_to_index,
                    ..
                } => child_container_to_index.is_some(),
                ListEntries::Tree {
                    child_container_to_index,
                    ..
                } => child_container_to_index.is_some(),
            };
            assert!(!has_index, "scalar lists must not allocate child index");
        }

        let child = ContainerID::new_root("sub", crate::ContainerType::Map);
        let insert_idx = list.len();
        list.insert(
            insert_idx,
            LoroValue::Container(child.clone()),
            IdFull::new(1, 100, 100),
        );
        assert!(list.contains_child_container(&child));
        assert_eq!(list.get_child_container_index(&child), Some(insert_idx));
        list.delete(insert_idx);
        assert!(!list.contains_child_container(&child));
        if let ListEntries::Tree {
            child_container_to_index,
            ..
        } = &list.list
        {
            assert!(child_container_to_index.is_none());
        }
    }
}
