use loro_common::{ContainerID, ID};

use crate::{container::idx::ContainerIdx, event::InternalDiff, OpLog};

use super::{DiffCalcVersionInfo, DiffCalculatorTrait, DiffMode};

#[derive(Debug)]
pub(crate) struct CounterDiffCalculator {
    ops: Vec<(ID, f64)>,
    sorted: bool,
}

impl CounterDiffCalculator {
    pub(crate) fn new(_idx: ContainerIdx) -> Self {
        Self {
            ops: Vec::new(),
            sorted: true,
        }
    }

    fn ensure_sorted(&mut self) {
        if self.sorted {
            return;
        }
        loro_common::compact_sort::sort_by_key(&mut self.ops, |(id, _)| *id);
        let mut write = 0usize;
        for read in 0..self.ops.len() {
            let item = self.ops[read];
            if write > 0 && self.ops[write - 1].0 == item.0 {
                self.ops[write - 1].1 = item.1;
            } else {
                self.ops[write] = item;
                write += 1;
            }
        }
        self.ops.truncate(write);
        self.sorted = true;
    }
}

impl DiffCalculatorTrait for CounterDiffCalculator {
    fn start_tracking(&mut self, _oplog: &OpLog, _vv: &crate::VersionVector, _mode: DiffMode) {}

    fn apply_change(
        &mut self,
        _oplog: &OpLog,
        op: crate::op::RichOp,
        _vv: Option<&crate::VersionVector>,
    ) {
        let id = op.id();
        self.ops.push((
            id,
            *op.op().content.as_future().unwrap().as_counter().unwrap(),
        ));
        self.sorted = false;
    }

    fn finish_this_round(&mut self) {}

    fn calculate_diff(
        &mut self,
        _idx: ContainerIdx,
        _oplog: &OpLog,
        info: DiffCalcVersionInfo,
        _on_new_container: impl FnMut(&ContainerID),
    ) -> (InternalDiff, DiffMode) {
        self.ensure_sorted();
        let mut diff = 0.;
        let (b, a) = info.from_vv.diff_iter(info.to_vv);

        for sub in b {
            let start = self.ops.partition_point(|(id, _)| *id < sub.norm_id_start());
            let end = self.ops.partition_point(|(id, _)| *id < sub.norm_id_end());
            for (_, c) in &self.ops[start..end] {
                diff -= c;
            }
        }
        for sub in a {
            let start = self.ops.partition_point(|(id, _)| *id < sub.norm_id_start());
            let end = self.ops.partition_point(|(id, _)| *id < sub.norm_id_end());
            for (_, c) in &self.ops[start..end] {
                diff += c;
            }
        }

        (InternalDiff::Counter(diff), DiffMode::Linear)
    }
}

impl CounterDiffCalculator {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.ops.capacity() * std::mem::size_of::<(ID, f64)>())
    }
}
