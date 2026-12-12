use std::{
    fmt::Debug,
    marker::PhantomData,
    ops::{Deref, Index},
};

use num::FromPrimitive;
use smallvec::{Array, SmallVec};

use crate::{rle_trait::HasIndex, HasLength, Mergable, Sliceable};

/// RleVec<T> is a vector that can be compressed using run-length encoding.
pub struct RleVec<A: Array> {
    _p: PhantomData<fn() -> A::Item>,
    vec: SmallVec<A>,
}

impl<A: Array> RleVec<A> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.vec.is_empty()
    }

    #[inline]
    pub fn new() -> Self {
        RleVec {
            vec: SmallVec::new(),
            _p: PhantomData,
        }
    }

    #[inline]
    pub fn with_capacity(size: usize) -> Self {
        RleVec {
            vec: SmallVec::with_capacity(size),
            _p: PhantomData,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.vec.capacity()
    }

    /// this is the length of merged elements
    pub fn len(&self) -> usize {
        self.vec.len()
    }

    pub fn reverse(&mut self) {
        self.vec.reverse()
    }

    pub fn clear(&mut self) {
        self.vec.clear()
    }

    #[inline(always)]
    pub fn vec(&self) -> &SmallVec<A> {
        &self.vec
    }

    #[inline(always)]
    pub fn vec_mut(&mut self) -> &mut SmallVec<A> {
        &mut self.vec
    }

    #[inline(always)]
    pub fn iter(&self) -> std::slice::Iter<'_, A::Item> {
        self.vec.iter()
    }

    #[inline(always)]
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, A::Item> {
        self.vec.iter_mut()
    }
}

impl<A: Array> IntoIterator for RleVec<A> {
    type Item = A::Item;
    type IntoIter = smallvec::IntoIter<A>;

    fn into_iter(self) -> Self::IntoIter {
        self.vec.into_iter()
    }
}

impl<A: Array> Clone for RleVec<A>
where
    A::Item: Clone,
{
    fn clone(&self) -> Self {
        Self {
            vec: self.vec.clone(),
            _p: PhantomData,
        }
    }
}

impl<A: Array> Debug for RleVec<A>
where
    A::Item: Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RleVec").field("vec", &self.vec).finish()
    }
}

impl<A: Array> Index<usize> for RleVec<A> {
    type Output = A::Item;

    fn index(&self, index: usize) -> &Self::Output {
        &self.vec[index]
    }
}

impl<A: Array> PartialEq for RleVec<A>
where
    A::Item: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.vec == other.vec
    }
}

impl<A: Array> Eq for RleVec<A> where A::Item: Eq + PartialEq {}

impl<A: Array> RleVec<A>
where
    A::Item: Mergable + HasLength,
{
    /// push a new element to the end of the array. It may be merged with last element.
    ///
    /// Return whether merged
    pub fn push(&mut self, value: A::Item) -> bool {
        if let Some(last) = self.vec.last_mut() {
            if last.is_mergable(&value, &()) {
                last.merge(&value, &());
                return true;
            }
        }

        self.vec.push(value);
        false
    }
}

impl<A: Array> RleVec<A>
where
    A::Item: Mergable + HasLength + HasIndex,
{
    /// return end - start
    pub fn span(&self) -> <A::Item as HasIndex>::Int {
        match (self.vec.first(), self.vec.last()) {
            (Some(first), Some(last)) => last.get_end_index() - first.get_start_index(),
            _ => <<A::Item as HasIndex>::Int as FromPrimitive>::from_usize(0).unwrap(),
        }
    }

    #[inline]
    pub fn end(&self) -> <A::Item as HasIndex>::Int {
        self.vec
            .last()
            .map(|x| x.get_end_index())
            .unwrap_or_else(|| {
                <<A::Item as HasIndex>::Int as FromPrimitive>::from_usize(0).unwrap()
            })
    }

    pub fn search_atom_index(&self, index: <<A as Array>::Item as HasIndex>::Int) -> usize {
        let mut start = 0;
        let mut end = self.vec.len() - 1;
        while start < end {
            let mid = (start + end) / 2;
            match self[mid].get_start_index().cmp(&index) {
                std::cmp::Ordering::Equal => {
                    start = mid;
                    break;
                }
                std::cmp::Ordering::Less => start = mid + 1,
                std::cmp::Ordering::Greater => end = mid,
            }
        }

        if index < self[start].get_start_index() {
            start -= 1;
        }
        start
    }

    pub fn atom_len(&self) -> <A::Item as HasIndex>::Int {
        self.span()
    }
}

impl<A: Array> From<Vec<A::Item>> for RleVec<A>
where
    A::Item: Mergable + HasLength,
{
    fn from(vec: Vec<A::Item>) -> Self {
        let mut ans: RleVec<A> = RleVec::with_capacity(vec.len());
        for v in vec {
            ans.push(v);
        }
        ans.vec.shrink_to_fit();
        ans
    }
}

impl<A: Array> From<&[A::Item]> for RleVec<A>
where
    A::Item: Mergable + HasLength + Clone,
{
    fn from(value: &[A::Item]) -> Self {
        let mut ans: RleVec<A> = RleVec::with_capacity(value.len());
        for v in value.iter() {
            ans.push(v.clone());
        }
        ans.vec.shrink_to_fit();
        ans
    }
}

impl<A: Array> From<SmallVec<A>> for RleVec<A> {
    fn from(value: SmallVec<A>) -> Self {
        RleVec {
            vec: value,
            _p: PhantomData,
        }
    }
}

impl<A: Array> From<RleVec<A>> for SmallVec<A> {
    fn from(value: RleVec<A>) -> Self {
        value.vec
    }
}

impl<A: Array> Default for RleVec<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Array> FromIterator<A::Item> for RleVec<A>
where
    A::Item: Mergable + HasLength,
{
    fn from_iter<I: IntoIterator<Item = A::Item>>(iter: I) -> Self {
        let mut vec = RleVec::new();
        for item in iter {
            vec.push(item);
        }
        vec
    }
}

impl<A: Array> Mergable for RleVec<A>
where
    A::Item: Clone + Mergable + HasLength + Sliceable,
{
    fn is_mergable(&self, other: &Self, _: &()) -> bool {
        self.vec.len() + other.vec.len() < self.capacity()
    }

    fn merge(&mut self, other: &Self, _: &()) {
        for item in other.vec.iter() {
            self.push(item.clone());
        }
    }
}

impl<A: Array> Sliceable for RleVec<A>
where
    A::Item: Mergable + HasLength + Sliceable,
{
    fn slice(&self, start: usize, end: usize) -> Self {
        if start >= end {
            return Self::new();
        }

        let mut ans = SmallVec::new();
        let mut index = 0;
        for item in self.vec.iter() {
            if index >= end {
                break;
            }

            let len = item.atom_len();
            if start < index + len {
                ans.push(item.slice(start.saturating_sub(index), (end - index).min(len)))
            }

            index += len;
        }

        Self {
            vec: ans,
            _p: PhantomData,
        }
    }
}

impl<A: Array> Deref for RleVec<A> {
    type Target = [A::Item];

    fn deref(&self) -> &Self::Target {
        &self.vec
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::ops::Range;

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn slice() {
        let mut a: RleVec<[Range<usize>; 4]> = RleVec::new();
        a.push(0..5);
        a.push(5..8);
        a.push(10..13);
        assert_eq!(&*a.slice(0, 5), &vec![0..5]);
        assert_eq!(&*a.slice(5, 10), &vec![5..8, 10..12]);
        assert_eq!(&*a.slice(5, 5), &vec![]);
        assert_eq!(*a.last().unwrap(), 10..13);
    }
}
