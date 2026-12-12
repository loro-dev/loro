use std::ops::Range;

use rle::Sliceable;

use crate::op::ValueSlice;

use super::tracker_texts::{IndexedSliceTable, SlicePiece};

impl SlicePiece for ValueSlice {
    fn slice_sub(&self, _piece_len: usize, from: usize, to: usize) -> Self {
        self.slice(from, to)
    }

    fn try_merge_adjacent(&mut self, next: &Self) -> bool {
        self.extend_if_adjacent(next)
    }

    fn estimated_piece_bytes(&self) -> usize {
        self.as_slice()
            .iter()
            .map(|v| v.estimated_heap_bytes())
            .sum()
    }
}

/// The values of the insert ops applied to a list tracker.
pub(super) type TrackerValues = IndexedSliceTable<ValueSlice>;

impl TrackerValues {
    /// Records `values` and returns their range.
    pub fn push(&mut self, values: ValueSlice) -> Range<u32> {
        let len =
            u32::try_from(values.len()).expect("list tracker values exceed the u32 index space");
        let range = self.reserve_range(len, "list tracker values exceed the u32 index space");
        if range.start < range.end {
            if !self
                .slices
                .last_mut()
                .is_some_and(|last| last.extend_if_adjacent(&values))
            {
                self.starts.push(range.start);
                self.slices.push(values);
            }
            self.len = range.end;
        }
        range
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::LoroValue;

    #[test]
    fn slices_across_ops() {
        let mut values = TrackerValues::default();
        let a = ValueSlice::new(vec![LoroValue::I64(1), LoroValue::I64(2)]);
        let b = ValueSlice::new((3..8).map(LoroValue::I64).collect());
        assert_eq!(values.push(a), 0..2);
        assert_eq!(values.push(b), 2..7);

        let mut got = Vec::new();
        values.for_each_slice(1..5, |offset, s| got.push((offset, s.as_slice().to_vec())));
        assert_eq!(
            got,
            vec![
                (0, vec![LoroValue::I64(2)]),
                (1, (3..6).map(LoroValue::I64).collect())
            ]
        );
    }
}
