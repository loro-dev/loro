//! Compact sorting helpers that avoid monomorphizing `core::slice::sort`'s
//! drift-sort/pattern-defeating-quicksort machinery across dozens of types on
//! `wasm32`, while delegating straight to std's slice sorts on native targets.

use core::ptr;
use std::cmp::Ordering;

#[inline(always)]
unsafe fn swap_bytes(base: *mut u8, elem_size: usize, i: usize, j: usize) {
    if elem_size == 0 || i == j {
        return;
    }
    // SAFETY: Caller guarantees `i < len`, `j < len`, `i != j`, and `base` points to a
    // contiguous initialized array of `len` elements of size `elem_size` bytes.
    unsafe {
        ptr::swap_nonoverlapping(base.add(i * elem_size), base.add(j * elem_size), elem_size);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
unsafe fn insertion_sort_raw(
    base: *mut u8,
    len: usize,
    elem_size: usize,
    aux_base: *mut u8,
    aux_size: usize,
    cmp: &mut dyn FnMut(*const u8, *const u8) -> Ordering,
) {
    for i in 1..len {
        let mut j = i;
        while j > 0 {
            // SAFETY: `j - 1 < j < len` and `base` spans `len * elem_size` bytes; no
            // mutable reference exists to `base` while `cmp` inspects shared elements.
            let ord = unsafe { cmp(base.add((j - 1) * elem_size), base.add(j * elem_size)) };
            if ord != Ordering::Greater {
                break;
            }
            // SAFETY: Both `j - 1` and `j` are in `0..len` and distinct; if `aux_base` is
            // non-null it spans `len * aux_size` distinct initialized elements.
            unsafe {
                swap_bytes(base, elem_size, j - 1, j);
                if !aux_base.is_null() {
                    swap_bytes(aux_base, aux_size, j - 1, j);
                }
            }
            j -= 1;
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
unsafe fn sift_down_raw(
    mut root: usize,
    end: usize,
    base: *mut u8,
    elem_size: usize,
    cmp: &mut dyn FnMut(*const u8, *const u8) -> Ordering,
) {
    while let Some(left) = root.checked_mul(2).and_then(|x| x.checked_add(1)) {
        if left >= end {
            break;
        }
        let mut largest = root;
        // SAFETY: `largest < end` and `left < end`, indexing initialized elements in `base`.
        if unsafe { cmp(base.add(largest * elem_size), base.add(left * elem_size)) }
            == Ordering::Less
        {
            largest = left;
        }
        let right = left + 1;
        // SAFETY: `largest < end` and `right < end` when `right < end`.
        if right < end
            && unsafe { cmp(base.add(largest * elem_size), base.add(right * elem_size)) }
                == Ordering::Less
        {
            largest = right;
        }
        if largest == root {
            break;
        }
        // SAFETY: `root < end`, `largest < end`, and `largest != root`.
        unsafe { swap_bytes(base, elem_size, root, largest) };
        root = largest;
    }
}

/// # Safety
/// `base` must point to a valid allocation holding `len` contiguous initialized elements of size
/// `elem_size` bytes, and `cmp` must only read its `*const u8` arguments inside that slice.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
unsafe fn is_sorted_raw(
    base: *const u8,
    len: usize,
    elem_size: usize,
    cmp: &mut dyn FnMut(*const u8, *const u8) -> Ordering,
) -> bool {
    for i in 1..len {
        // SAFETY: `i - 1 < i < len` and `base` spans `len * elem_size` bytes.
        if unsafe { cmp(base.add((i - 1) * elem_size), base.add(i * elem_size)) }
            == Ordering::Greater
        {
            return false;
        }
    }
    true
}

/// # Safety
/// `base` must point to a valid, writable allocation holding `len` contiguous initialized
/// elements of size `elem_size` bytes (`len * elem_size` addressable), and `cmp` must treat
/// each `*const u8` argument as an immutable pointer to an element in that slice.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
pub(crate) unsafe fn heapsort_raw(
    base: *mut u8,
    len: usize,
    elem_size: usize,
    cmp: &mut dyn FnMut(*const u8, *const u8) -> Ordering,
) {
    if elem_size == 0 || len <= 1 {
        return;
    }
    if len <= 16 {
        // SAFETY: Caller guarantees `base` spans `len * elem_size` bytes; `aux_base` is null.
        unsafe { insertion_sort_raw(base, len, elem_size, ptr::null_mut(), 0, cmp) };
        return;
    }
    // SAFETY: Caller guarantees `base` spans `len * elem_size` bytes.
    if unsafe { is_sorted_raw(base, len, elem_size, cmp) } {
        return;
    }
    for start in (0..len / 2).rev() {
        // SAFETY: `start < len / 2 < len`.
        unsafe { sift_down_raw(start, len, base, elem_size, cmp) };
    }
    for end in (1..len).rev() {
        // SAFETY: `0 != end` since `end >= 1`, and both are `< len`.
        unsafe {
            swap_bytes(base, elem_size, 0, end);
            sift_down_raw(0, end, base, elem_size, cmp);
        }
    }
}

/// # Safety
/// `base` must point to a valid, writable allocation holding `len` contiguous initialized
/// elements of size `elem_size` bytes; if `aux_base` is non-null it must similarly point to
/// `len` non-overlapping elements of size `aux_size` bytes swapped in lockstep with `base`.
/// `cmp` must only read its `*const u8` element arguments inside `base`.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
#[inline(never)]
pub(crate) unsafe fn mergesort_indices_raw(
    base: *mut u8,
    len: usize,
    elem_size: usize,
    aux_base: *mut u8,
    aux_size: usize,
    cmp: &mut dyn FnMut(*const u8, *const u8) -> Ordering,
) {
    if len <= 1 {
        return;
    }
    if len <= 16 {
        // SAFETY: Caller guarantees `base` (and non-null `aux_base`) span `len` elements.
        unsafe { insertion_sort_raw(base, len, elem_size, aux_base, aux_size, cmp) };
        return;
    }
    // SAFETY: Caller guarantees `base` spans `len * elem_size` bytes.
    if unsafe { is_sorted_raw(base, len, elem_size, cmp) } {
        return;
    }

    const RUN: usize = 16;
    let mut idx: Vec<usize> = (0..len).collect();
    let mut tmp: Vec<usize> = vec![0; len];
    let mut chunk_start = 0usize;
    while chunk_start < len {
        let chunk_end = (chunk_start + RUN).min(len);
        for i in (chunk_start + 1)..chunk_end {
            let mut j = i;
            while j > chunk_start {
                // SAFETY: `idx[j - 1]` and `idx[j]` are valid indices in `0..len`.
                let ord = unsafe {
                    cmp(
                        base.add(idx[j - 1] * elem_size),
                        base.add(idx[j] * elem_size),
                    )
                };
                if ord != Ordering::Greater {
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
            let mid = (start + width).min(len);
            let end = (mid + width).min(len);
            // Skip merging when adjacent runs are already ordered, preserving stability.
            // SAFETY: `idx[mid - 1]` and `idx[mid]` are valid indices in `0..len` when `mid < end`.
            if mid < end
                && unsafe {
                    cmp(
                        base.add(idx[mid - 1] * elem_size),
                        base.add(idx[mid] * elem_size),
                    )
                } == Ordering::Greater
            {
                let mut l = start;
                let mut r = mid;
                let mut k = start;
                while l < mid && r < end {
                    // Take left on Equal to preserve stability.
                    // SAFETY: `idx[l]` and `idx[r]` are valid indices in `0..len`.
                    let ord =
                        unsafe { cmp(base.add(idx[l] * elem_size), base.add(idx[r] * elem_size)) };
                    if ord != Ordering::Greater {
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
        width *= 2;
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
            // SAFETY: `cur != next` and both are distinct valid indices `< len` in `base`
            // (and non-null `aux_base`).
            unsafe {
                swap_bytes(base, elem_size, cur, next);
                if !aux_base.is_null() {
                    swap_bytes(aux_base, aux_size, cur, next);
                }
            }
            cur = next;
        }
    }
}

#[inline]
pub fn sort<T: Ord>(slice: &mut [T]) {
    sort_by(slice, Ord::cmp);
}

#[inline]
pub fn sort_by<T, F>(slice: &mut [T], mut compare: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    if core::mem::size_of::<T>() == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_by(&mut compare);
    #[cfg(target_arch = "wasm32")]
    {
        let len = slice.len();
        let base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: `base` owns mutable provenance over `len` initialized `T` elements; `cmp`
        // only dereferences shared `&T` references within `0..len` when no swaps are active.
        unsafe {
            mergesort_indices_raw(
                base,
                len,
                core::mem::size_of::<T>(),
                ptr::null_mut(),
                0,
                &mut |a, b| compare(&*a.cast::<T>(), &*b.cast::<T>()),
            );
        }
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
        let keys_base = keys.as_mut_ptr().cast::<u8>();
        let aux_base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: `keys_base` and `aux_base` point to disjoint initialized arrays of length
        // `len`; `cmp` only reads `&K` elements inside `keys_base`.
        unsafe {
            mergesort_indices_raw(
                keys_base,
                len,
                core::mem::size_of::<K>(),
                aux_base,
                core::mem::size_of::<T>(),
                &mut |a, b| (*a.cast::<K>()).cmp(&*b.cast::<K>()),
            );
        }
    }
}

#[inline]
pub fn sort_unstable<T: Ord>(slice: &mut [T]) {
    sort_unstable_by(slice, Ord::cmp);
}

#[inline]
pub fn sort_unstable_by<T, F>(slice: &mut [T], mut compare: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    if core::mem::size_of::<T>() == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    slice.sort_unstable_by(&mut compare);
    #[cfg(target_arch = "wasm32")]
    {
        let len = slice.len();
        let base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: `base` owns mutable provenance over `len` initialized `T` elements; `cmp`
        // only reads shared `&T` references within `0..len` between swaps.
        unsafe {
            heapsort_raw(base, len, core::mem::size_of::<T>(), &mut |a, b| {
                compare(&*a.cast::<T>(), &*b.cast::<T>())
            });
        }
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
        let base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: Test slice owns `len` initialized `T` elements.
        unsafe {
            heapsort_raw(base, len, core::mem::size_of::<T>(), &mut |a, b| {
                (&*a.cast::<T>()).cmp(&*b.cast::<T>())
            });
        }
    }

    fn run_mergesort<T, F: FnMut(&T, &T) -> Ordering>(slice: &mut [T], mut cmp: F) {
        let len = slice.len();
        let base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: Test slice owns `len` initialized `T` elements.
        unsafe {
            mergesort_indices_raw(
                base,
                len,
                core::mem::size_of::<T>(),
                ptr::null_mut(),
                0,
                &mut |a, b| cmp(&*a.cast::<T>(), &*b.cast::<T>()),
            );
        }
    }

    fn run_cached_key<T, K: Ord, F: FnMut(&T) -> K>(slice: &mut [T], f: F) {
        let len = slice.len();
        let mut keys: Vec<K> = slice.iter().map(f).collect();
        let keys_base = keys.as_mut_ptr().cast::<u8>();
        let aux_base = slice.as_mut_ptr().cast::<u8>();
        // SAFETY: Disjoint `keys` and `slice` arrays of length `len`.
        unsafe {
            mergesort_indices_raw(
                keys_base,
                len,
                core::mem::size_of::<K>(),
                aux_base,
                core::mem::size_of::<T>(),
                &mut |a, b| (&*a.cast::<K>()).cmp(&*b.cast::<K>()),
            );
        }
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
}
