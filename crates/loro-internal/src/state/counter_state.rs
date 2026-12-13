use std::sync::Weak;

use loro_common::{LoroResult, LoroValue};

use crate::{
    configure::Configure,
    container::idx::ContainerIdx,
    counter_sum::CounterSum,
    event::{Diff, InternalDiff},
    op::{Op, RawOp, RawOpContent},
    LoroDocInner,
};

use super::{ApplyLocalOpReturn, ContainerState, DiffApplyContext};

#[derive(Debug, Clone)]
pub struct CounterState {
    idx: ContainerIdx,
    value: CounterSum,
}

impl CounterState {
    pub(crate) fn value(&self) -> &CounterSum {
        &self.value
    }

    /// For rolling back local ops (`DocState::finish_local_rollback`).
    pub(crate) fn set_value(&mut self, value: CounterSum) {
        self.value = value;
    }
}

impl CounterState {
    pub(crate) fn new(idx: ContainerIdx) -> Self {
        Self {
            idx,
            value: CounterSum::default(),
        }
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.value.heap_bytes()
    }
}

impl ContainerState for CounterState {
    fn container_idx(&self) -> ContainerIdx {
        self.idx
    }

    fn is_state_empty(&self) -> bool {
        false
    }

    fn apply_diff_and_convert(&mut self, diff: InternalDiff, _ctx: DiffApplyContext) -> Diff {
        if let InternalDiff::Counter(diff) = diff {
            let event = Diff::Counter(diff.clone());
            self.value.merge(diff);
            event
        } else {
            unreachable!()
        }
    }

    fn apply_diff(&mut self, diff: InternalDiff, _ctx: DiffApplyContext) -> LoroResult<()> {
        let InternalDiff::Counter(delta) = diff else {
            unreachable!()
        };
        self.value.merge(delta);
        Ok(())
    }

    fn undo_record(&mut self, _diff: &InternalDiff) -> super::undo_log::StateUndo {
        super::undo_log::StateUndo::Counter(self.value.clone())
    }

    fn apply_undo(&mut self, undo: super::undo_log::StateUndo) {
        let super::undo_log::StateUndo::Counter(value) = undo else {
            unreachable!()
        };
        self.value = value;
    }

    fn apply_local_op(&mut self, raw_op: &RawOp, _op: &Op) -> LoroResult<ApplyLocalOpReturn> {
        if let RawOpContent::Counter(diff) = raw_op.content {
            self.value.add(diff, false);
            Ok(Default::default())
        } else {
            unreachable!()
        }
    }

    #[doc = " Convert a state to a diff, such that an empty state will be transformed into the same as this state when it\'s applied."]
    fn to_diff(&mut self, _doc: &Weak<LoroDocInner>) -> Diff {
        Diff::Counter(self.value.clone())
    }

    fn get_value(&mut self) -> LoroValue {
        LoroValue::Double(self.value.value())
    }

    fn fork(&self, _config: &Configure) -> Self {
        self.clone()
    }
}

mod snapshot {
    use crate::state::FastStateSnapshot;

    use super::*;

    impl FastStateSnapshot for CounterState {
        fn encode_snapshot_fast<W: std::io::Write>(&mut self, w: W) {
            self.value.encode(w);
        }

        fn decode_value(bytes: &[u8]) -> LoroResult<(LoroValue, &[u8])> {
            // Builds without the counter feature can re-export an untouched counter as header only.
            if bytes.is_empty() {
                return Ok((LoroValue::Double(0.0), bytes));
            }

            if bytes.len() < 8 {
                return Err(loro_common::LoroError::DecodeError(
                    "Decode counter value failed".to_string().into_boxed_str(),
                ));
            }

            let value = f64::from_le_bytes(bytes[..8].try_into().unwrap());
            if bytes.len() > 8 {
                CounterSum::decode(value, &bytes[8..])?;
            }
            Ok((LoroValue::Double(value), &bytes[8..]))
        }

        fn decode_snapshot_fast(
            idx: ContainerIdx,
            v: (LoroValue, &[u8]),
            _ctx: crate::state::ContainerCreationContext,
        ) -> LoroResult<Self>
        where
            Self: Sized,
        {
            Ok(CounterState {
                idx,
                value: CounterSum::decode(*v.0.as_double().unwrap(), v.1)?,
            })
        }
    }
}
