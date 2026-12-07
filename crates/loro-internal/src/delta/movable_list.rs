use loro_common::{CompactIdLp, IdFull, IdLp, LoroValue};
use loro_common::FxHashMap;
use smallvec::SmallVec;

#[derive(Clone, Debug)]
pub(crate) enum MovableListDeltaItem {
    Retain(usize),
    Insert(SmallVec<[IdFull; 1]>),
    Delete(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct MovableListInnerDelta {
    pub list: Vec<MovableListDeltaItem>,
    pub elements: FxHashMap<CompactIdLp, ElementDelta>,
}

impl MovableListInnerDelta {
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty() && self.elements.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct ElementDelta {
    /// This must be Some if it's in checkout mode (not fast-forward mode)
    pub pos: Option<IdLp>,
    pub value: LoroValue,
    pub value_updated: bool,
    /// This must be Some if it's in checkout mode (not fast-forward mode)
    pub value_id: Option<IdLp>,
}

impl ElementDelta {
    pub fn placeholder() -> Self {
        Self {
            pos: None,
            value: LoroValue::Null,
            value_updated: false,
            value_id: None,
        }
    }
}
