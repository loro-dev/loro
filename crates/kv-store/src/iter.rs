use std::fmt::Debug;

use bytes::Bytes;

/// When you need peek next key and value and next back key and value, use this trait.
pub trait KvIterator: Debug + DoubleEndedIterator<Item = (Bytes, Bytes)> {
    fn peek_next_key(&self) -> Option<Bytes>;
    fn peek_next_value(&self) -> Option<Bytes>;
    fn next_(&mut self);
    fn has_next(&self) -> bool;
    fn peek_next_back_key(&self) -> Option<Bytes>;
    fn peek_next_back_value(&self) -> Option<Bytes>;
    fn next_back_(&mut self);
    fn has_next_back(&self) -> bool;
}

/// Merge multiple iterators into one.
///
/// The iterators are merged in the order they are provided.
/// If two iterators have the same key, the value from the iterator with the smallest index is used.
///
/// Note: This implementation is not optimized for lots of iterators.
/// You should only use this when you have a small number of iterators.
#[derive(Debug)]
pub struct MergeIterator<T: KvIterator> {
    iters: Vec<T>,
}

impl<T: KvIterator> MergeIterator<T> {
    pub fn new(iters: Vec<T>) -> Self {
        Self { iters }
    }

    fn step<const BACK: bool>(&mut self) -> Option<(Bytes, Bytes)> {
        let preferred = if BACK {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Less
        };
        let mut best_key = None;
        let mut best_index = None;
        let mut has_to_remove = false;
        for (i, iter) in self.iters.iter_mut().enumerate() {
            let key = if BACK {
                iter.peek_next_back_key()
            } else {
                iter.peek_next_key()
            };
            if let Some(key) = key {
                match &best_key {
                    Some(cur) => match key.cmp(cur) {
                        ord if ord == preferred => {
                            best_key = Some(key);
                            best_index = Some(i);
                        }
                        std::cmp::Ordering::Equal => {
                            if BACK {
                                iter.next_back();
                            } else {
                                iter.next();
                            }
                        }
                        _ => {}
                    },
                    None => {
                        best_key = Some(key);
                        best_index = Some(i);
                    }
                }
            } else {
                has_to_remove = true;
            }
        }

        let ans = best_index.and_then(|idx| {
            if BACK {
                self.iters[idx].next_back()
            } else {
                self.iters[idx].next()
            }
        });
        if has_to_remove {
            self.iters.retain(|x| {
                if BACK {
                    x.has_next_back()
                } else {
                    x.has_next()
                }
            });
        }
        ans
    }
}

impl<T: KvIterator> Iterator for MergeIterator<T> {
    type Item = (Bytes, Bytes);

    fn next(&mut self) -> Option<Self::Item> {
        self.step::<false>()
    }
}

impl<T: KvIterator> DoubleEndedIterator for MergeIterator<T> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.step::<true>()
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use super::*;
    use crate::{compress::CompressionType, sstable};
    use bytes::Bytes;
    #[test]
    fn test_merge_iterator() {
        let a = Bytes::from("a");
        let b = Bytes::from("b");
        let c = Bytes::from("c");
        let d = Bytes::from("d");

        let mut sstable1 = sstable::SsTableBuilder::new(10, CompressionType::LZ4, true);
        sstable1.add(a.clone(), a.clone());
        sstable1.add(c.clone(), c.clone());
        let sstable1 = sstable1.build();
        let iter1 = sstable::SsTableIter::new_scan(&sstable1, Bound::Unbounded, Bound::Unbounded);

        let mut sstable2 = sstable::SsTableBuilder::new(10, CompressionType::LZ4, true);
        sstable2.add(b.clone(), b.clone());
        sstable2.add(d.clone(), d.clone());
        let sstable2 = sstable2.build();
        let iter2 = sstable::SsTableIter::new_scan(&sstable2, Bound::Unbounded, Bound::Unbounded);

        let merged_iter = MergeIterator::new(vec![iter1.clone(), iter2.clone()]);
        let ans = merged_iter.collect::<Vec<_>>();
        assert_eq!(
            ans,
            vec![
                (a.clone(), a.clone()),
                (b.clone(), b.clone()),
                (c.clone(), c.clone()),
                (d.clone(), d.clone())
            ]
        );

        let merged_iter = MergeIterator::new(vec![iter1.clone(), iter2.clone()]);
        let ans2 = merged_iter.rev().collect::<Vec<_>>();
        assert_eq!(ans2, ans.iter().rev().cloned().collect::<Vec<_>>());
    }

    #[test]
    fn same_key() {
        let a = Bytes::from("a");
        let a2 = Bytes::from("a2");
        let c = Bytes::from("c");
        let d = Bytes::from("d");

        let mut sstable1 = sstable::SsTableBuilder::new(10, CompressionType::LZ4, true);
        sstable1.add(a.clone(), a.clone());
        sstable1.add(c.clone(), c.clone());
        let sstable1 = sstable1.build();
        let iter1 = sstable::SsTableIter::new_scan(&sstable1, Bound::Unbounded, Bound::Unbounded);

        let mut sstable2 = sstable::SsTableBuilder::new(10, CompressionType::LZ4, true);
        sstable2.add(a.clone(), a2.clone());
        sstable2.add(d.clone(), d.clone());
        let sstable2 = sstable2.build();
        let iter2 = sstable::SsTableIter::new_scan(&sstable2, Bound::Unbounded, Bound::Unbounded);

        let merged_iter = MergeIterator::new(vec![iter1.clone(), iter2.clone()]);
        let ans = merged_iter.collect::<Vec<_>>();
        assert_eq!(
            ans,
            vec![
                (a.clone(), a.clone()),
                (c.clone(), c.clone()),
                (d.clone(), d.clone())
            ]
        );
    }
}
