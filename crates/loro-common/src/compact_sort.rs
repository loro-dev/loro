#![forbid(unsafe_code)]
//! Compact sorting helpers that avoid monomorphizing `core::slice::sort`'s
//! drift-sort/pattern-defeating-quicksort machinery across dozens of types on
//! `wasm32`, while delegating straight to std's slice sorts on native targets.

use std::cmp::Ordering;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) trait SortTarget {
    fn cmp(&mut self, i: usize, j: usize) -> Ordering;
    fn swap(&mut self, i: usize, j: usize);
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) struct SliceTarget<'a, T, F> {
    pub(crate) slice: &'a mut [T],
    pub(crate) cmp: F,
}

impl<T, F: FnMut(&T, &T) -> Ordering> SortTarget for SliceTarget<'_, T, F> {
    #[inline]
    fn cmp(&mut self, i: usize, j: usize) -> Ordering {
        (self.cmp)(&self.slice[i], &self.slice[j])
    }

    #[inline]
    fn swap(&mut self, i: usize, j: usize) {
        self.slice.swap(i, j);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) struct PairedTarget<'a, K, T> {
    pub(crate) keys: &'a mut [K],
    pub(crate) aux: &'a mut [T],
}

impl<K: Ord, T> SortTarget for PairedTarget<'_, K, T> {
    #[inline]
    fn cmp(&mut self, i: usize, j: usize) -> Ordering {
        self.keys[i].cmp(&self.keys[j])
    }

    #[inline]
    fn swap(&mut self, i: usize, j: usize) {
        self.keys.swap(i, j);
        self.aux.swap(i, j);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
fn insertion_sort(len: usize, target: &mut dyn SortTarget) {
    for i in 1..len {
        let mut j = i;
        while j > 0 {
            if target.cmp(j - 1, j) != Ordering::Greater {
                break;
            }
            target.swap(j - 1, j);
            j -= 1;
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
fn sift_down(mut root: usize, end: usize, target: &mut dyn SortTarget) {
    while let Some(left) = root.checked_mul(2).and_then(|x| x.checked_add(1)) {
        if left >= end {
            break;
        }
        let mut largest = root;
        if target.cmp(largest, left) == Ordering::Less {
            largest = left;
        }
        let right = left + 1;
        if right < end && target.cmp(largest, right) == Ordering::Less {
            largest = right;
        }
        if largest == root {
            break;
        }
        target.swap(root, largest);
        root = largest;
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
fn is_sorted(len: usize, target: &mut dyn SortTarget) -> bool {
    for i in 1..len {
        if target.cmp(i - 1, i) == Ordering::Greater {
            return false;
        }
    }
    true
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
pub(crate) fn heapsort(len: usize, target: &mut dyn SortTarget) {
    if len <= 1 {
        return;
    }
    if len <= 16 {
        insertion_sort(len, target);
        return;
    }
    if is_sorted(len, target) {
        return;
    }
    for start in (0..len / 2).rev() {
        sift_down(start, len, target);
    }
    for end in (1..len).rev() {
        target.swap(0, end);
        sift_down(0, end, target);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
pub(crate) fn mergesort_indices(len: usize, target: &mut dyn SortTarget) {
    if len <= 1 {
        return;
    }
    if len <= 16 {
        insertion_sort(len, target);
        return;
    }
    if is_sorted(len, target) {
        return;
    }

    const RUN: usize = 16;
    let mut idx: Vec<usize> = (0..len).collect();
    let mut tmp: Vec<usize> = vec![0; len];
    let mut chunk_start = 0usize;
    while chunk_start < len {
        let chunk_end = chunk_start.saturating_add(RUN).min(len);
        for i in (chunk_start + 1)..chunk_end {
            let mut j = i;
            while j > chunk_start {
                if target.cmp(idx[j - 1], idx[j]) != Ordering::Greater {
                    break;
                }
                idx.swap(j - 1, j);
                j -= 1;
            }
        }
        chunk_start = chunk_end;
    }

    let mut width = RUN;
    while width < len {
        let mut start = 0usize;
        while start < len {
            let mid = start.saturating_add(width).min(len);
            let end = mid.saturating_add(width).min(len);
            // Skip merging when adjacent runs are already ordered, preserving stability.
            if mid < end && target.cmp(idx[mid - 1], idx[mid]) == Ordering::Greater {
                let mut l = start;
                let mut r = mid;
                let mut k = start;
                while l < mid && r < end {
                    // Take left on Equal to preserve stability.
                    if target.cmp(idx[l], idx[r]) != Ordering::Greater {
                        tmp[k] = idx[l];
                        l += 1;
                    } else {
                        tmp[k] = idx[r];
                        r += 1;
                    }
                    k += 1;
                }
                while l < mid {
                    tmp[k] = idx[l];
                    l += 1;
                    k += 1;
                }
                while r < end {
                    tmp[k] = idx[r];
                    r += 1;
                    k += 1;
                }
                idx[start..end].copy_from_slice(&tmp[start..end]);
            }
            start = start.saturating_add(width.saturating_mul(2));
        }
        width = width.saturating_mul(2);
    }

    // Reuse `tmp` as visited flags (0 = unvisited, 1 = finalized) to apply `idx` in place.
    tmp.fill(0);
    for start in 0..len {
        if tmp[start] != 0 || idx[start] == start {
            tmp[start] = 1;
            continue;
        }
        let mut cur = start;
        loop {
            tmp[cur] = 1;
            let next = idx[cur];
            if next == start {
                break;
            }
            target.swap(cur, next);
            cur = next;
        }
    }
}

#[inline]
pub fn sort<T: Ord>(slice: &mut [T]) {
    sort_by(slice, Ord::cmp);
}

#[inline]
pub fn sort_by<T, F>(slice: &mut [T], compare: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    if core::mem::size_of::<T>() == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut compare = compare;
        slice.sort_by(&mut compare);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let len = slice.len();
        let mut target = SliceTarget {
            slice,
            cmp: compare,
        };
        mergesort_indices(len, &mut target);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(unused_mut))]
#[inline]
pub fn sort_by_key<T, K: Ord, F>(slice: &mut [T], mut f: F)
where
    F: FnMut(&T) -> K,
{
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_by_key(f);
    #[cfg(target_arch = "wasm32")]
    sort_by(slice, |a, b| f(a).cmp(&f(b)));
}

#[inline]
pub fn sort_by_cached_key<T, K: Ord, F>(slice: &mut [T], f: F)
where
    F: FnMut(&T) -> K,
{
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_by_cached_key(f);
    #[cfg(target_arch = "wasm32")]
    {
        let len = slice.len();
        let mut keys: Vec<K> = slice.iter().map(f).collect();
        let mut target = PairedTarget {
            keys: &mut keys,
            aux: slice,
        };
        mergesort_indices(len, &mut target);
    }
}

#[inline]
pub fn sort_unstable<T: Ord>(slice: &mut [T]) {
    sort_unstable_by(slice, Ord::cmp);
}

#[inline]
pub fn sort_unstable_by<T, F>(slice: &mut [T], compare: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    if core::mem::size_of::<T>() == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut compare = compare;
        slice.sort_unstable_by(&mut compare);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let len = slice.len();
        let mut target = SliceTarget {
            slice,
            cmp: compare,
        };
        heapsort(len, &mut target);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(unused_mut))]
#[inline]
pub fn sort_unstable_by_key<T, K: Ord, F>(slice: &mut [T], mut f: F)
where
    F: FnMut(&T) -> K,
{
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_unstable_by_key(f);
    #[cfg(target_arch = "wasm32")]
    sort_unstable_by(slice, |a, b| f(a).cmp(&f(b)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_heapsort<T: Ord>(slice: &mut [T]) {
        let len = slice.len();
        let mut target = SliceTarget {
            slice,
            cmp: Ord::cmp,
        };
        heapsort(len, &mut target);
    }

    fn run_mergesort<T, F: FnMut(&T, &T) -> Ordering>(slice: &mut [T], cmp: F) {
        let len = slice.len();
        let mut target = SliceTarget { slice, cmp };
        mergesort_indices(len, &mut target);
    }

    fn run_cached_key<T, K: Ord, F: FnMut(&T) -> K>(slice: &mut [T], f: F) {
        let len = slice.len();
        let mut keys: Vec<K> = slice.iter().map(f).collect();
        let mut target = PairedTarget {
            keys: &mut keys,
            aux: slice,
        };
        mergesort_indices(len, &mut target);
    }

    #[test]
    fn compact_sort_edge_and_large_cases() {
        for len in [0usize, 1, 2, 15, 16, 17, 18, 100, 1000] {
            let pattern: Vec<i32> = (0..len as i32).map(|i| ((i * 73 + 19) % 41) - 20).collect();

            // Unstable heapsort against std
            for input in [
                pattern.clone(),
                (0..len as i32).collect(),
                (0..len as i32).rev().collect(),
                vec![7; len],
            ] {
                let mut got = input.clone();
                let mut expected = input;
                run_heapsort(&mut got);
                expected.sort_unstable();
                assert_eq!(got, expected, "heapsort mismatch at len={len}");
            }

            // Stable mergesort with (key, original_index) pairs
            let pairs: Vec<(i32, usize)> = pattern
                .iter()
                .copied()
                .enumerate()
                .map(|(idx, k)| (k, idx))
                .collect();
            let mut got_pairs = pairs.clone();
            let mut expected_pairs = pairs;
            run_mergesort(&mut got_pairs, |a, b| a.0.cmp(&b.0));
            expected_pairs.sort_by_key(|a| a.0);
            assert_eq!(
                got_pairs, expected_pairs,
                "mergesort stability mismatch at len={len}"
            );
        }
    }

    #[test]
    fn compact_sort_cached_key_logic_is_stable_and_calls_once() {
        for len in [0usize, 5, 16, 17, 64] {
            let mut slice: Vec<(i32, usize)> =
                (0..len).map(|i| (((i * 11 + 3) % 7) as i32, i)).collect();
            let mut calls = 0usize;
            run_cached_key(&mut slice, |(k, _)| {
                calls += 1;
                *k
            });
            assert_eq!(calls, len);
            let mut expected: Vec<(i32, usize)> =
                (0..len).map(|i| (((i * 11 + 3) % 7) as i32, i)).collect();
            expected.sort_by_key(|(k, _)| *k);
            assert_eq!(slice, expected);
        }
    }

    #[test]
    fn compact_sort_handles_zst_elements_and_keys() {
        for len in [0usize, 1, 5, 16, 17, 33] {
            let mut zst_heap = vec![(); len];
            run_heapsort(&mut zst_heap);
            assert_eq!(zst_heap.len(), len);

            let mut zst_merge = vec![(); len];
            run_mergesort(&mut zst_merge, Ord::cmp);
            assert_eq!(zst_merge.len(), len);

            let mut nums: Vec<usize> = (0..len).rev().collect();
            run_cached_key(&mut nums, |_| ());
            assert_eq!(nums, (0..len).rev().collect::<Vec<_>>());
        }
    }

    #[test]
    fn miri_compact_sort_non_copy_and_panic_safety() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use std::sync::Arc;

        #[derive(Clone)]
        struct DropItem {
            key: i32,
            seq: usize,
            val: Box<i32>,
            drops: Arc<AtomicUsize>,
        }
        impl PartialEq for DropItem {
            fn eq(&self, other: &Self) -> bool {
                self.key == other.key && self.seq == other.seq && self.val == other.val
            }
        }
        impl Eq for DropItem {}
        impl Drop for DropItem {
            fn drop(&mut self) {
                self.drops.fetch_add(1, AtomicOrdering::Relaxed);
            }
        }
        impl Ord for DropItem {
            fn cmp(&self, other: &Self) -> Ordering {
                self.key.cmp(&other.key)
            }
        }
        impl PartialOrd for DropItem {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        // 1. Non-Copy Drop elements across insertion, heap, merge, and cached_key paths.
        for len in [0usize, 1, 2, 15, 16, 17, 18, 40] {
            let drops = Arc::new(AtomicUsize::new(0));
            {
                let mut v1: Vec<DropItem> = (0..len)
                    .map(|i| DropItem {
                        key: ((i * 37 + 5) % 13) as i32,
                        seq: i,
                        val: Box::new(i as i32),
                        drops: drops.clone(),
                    })
                    .collect();
                let mut v2 = v1.clone();
                let mut v3 = v1.clone();
                let mut expected: Vec<(i32, usize)> = v1.iter().map(|x| (x.key, x.seq)).collect();
                expected.sort_by_key(|x| x.0);

                run_heapsort(&mut v1);
                let mut keys_only: Vec<i32> = v1.iter().map(|x| x.key).collect();
                let mut exp_keys: Vec<i32> = expected.iter().map(|x| x.0).collect();
                exp_keys.sort();
                keys_only.sort();
                assert_eq!(keys_only, exp_keys);

                run_mergesort(&mut v2, |a, b| a.key.cmp(&b.key));
                assert_eq!(
                    v2.iter().map(|x| (x.key, x.seq)).collect::<Vec<_>>(),
                    expected
                );

                run_cached_key(&mut v3, |x| Box::new(x.key));
                assert_eq!(
                    v3.iter().map(|x| (x.key, x.seq)).collect::<Vec<_>>(),
                    expected
                );
            }
            assert_eq!(drops.load(AtomicOrdering::Relaxed), len * 3);
        }

        // 2. Comparator panics mid-sort must never leak or double-drop elements.
        for len in [8usize, 32] {
            let drops = Arc::new(AtomicUsize::new(0));
            {
                let mut items: Vec<DropItem> = (0..len)
                    .map(|i| DropItem {
                        key: (len - i) as i32,
                        seq: i,
                        val: Box::new(i as i32),
                        drops: drops.clone(),
                    })
                    .collect();
                let mut calls = 0usize;
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_mergesort(&mut items, |a, b| {
                        calls += 1;
                        if calls == 7 {
                            panic!("boom in mergesort cmp");
                        }
                        a.key.cmp(&b.key)
                    });
                }));
                assert!(res.is_err());
                // All original items must remain intact once!
                let mut vals: Vec<i32> = items.iter().map(|x| *x.val).collect();
                vals.sort();
                assert_eq!(vals, (0..len as i32).collect::<Vec<_>>());
            }
            assert_eq!(drops.load(AtomicOrdering::Relaxed), len);
        }
    }

    #[test]
    fn miri_compact_sort_non_transitive_cmp_and_overaligned() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        #[repr(align(128))]
        struct Align128(i32, Box<i32>);
        impl Ord for Align128 {
            fn cmp(&self, other: &Self) -> Ordering {
                self.0.cmp(&other.0)
            }
        }
        impl PartialOrd for Align128 {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        #[repr(align(64))]
        struct Align64Zst;

        let mut z = vec![Align64Zst, Align64Zst, Align64Zst];
        run_mergesort(&mut z, |_, _| Ordering::Greater);
        assert_eq!(z.len(), 3);

        let mut a1: Vec<Align128> = (0..25).rev().map(|i| Align128(i, Box::new(i))).collect();
        run_heapsort(&mut a1);
        assert!(a1.windows(2).all(|w| w[0].0 <= w[1].0));
        for item in &a1 {
            assert_eq!((item as *const Align128 as usize) % 128, 0);
        }

        // Non-transitive comparator must conserve all elements and never OOB.
        let mut a2: Vec<usize> = (0..32).collect();
        let mut tick = 0usize;
        run_mergesort(&mut a2, |x, y| {
            tick += 1;
            if tick % 3 == 0 {
                y.cmp(x)
            } else {
                x.cmp(y)
            }
        });
        a2.sort();
        assert_eq!(a2, (0..32).collect::<Vec<_>>());
    }
}
