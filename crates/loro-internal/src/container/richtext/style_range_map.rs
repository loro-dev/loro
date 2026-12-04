//! This maps a `Range<usize>` of entity indices to the winning style per key
//! (Level A) while keeping an O(M) active style registry (Level B) for loser
//! recovery, boundary intersections, and undo queries.

use std::{
    collections::BTreeMap,
    ops::{Deref, DerefMut, Range, RangeBounds},
    sync::Arc,
};

use generic_btree::{
    rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
    BTree, BTreeTrait, ElemSlice, LeafIndex, LengthFinder, UseLengthFinder,
};
use loro_common::{PeerID, ID};
use once_cell::sync::Lazy;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{change::Lamport, delta::StyleMeta};

use super::{StyleKey, StyleOp};

const INITIAL_TREE_LEN: usize = usize::MAX / 4;

/// Total-order priority of a [`StyleOp`], matching `StyleOp::cmp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct StylePriority {
    pub(super) lamport: Lamport,
    pub(super) peer: PeerID,
}

impl From<&StyleOp> for StylePriority {
    #[inline(always)]
    fn from(op: &StyleOp) -> Self {
        Self {
            lamport: op.lamport,
            peer: op.peer,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StartAnchor {
    Leaf(LeafIndex),
    /// Transiently used mid-`apply_diff` after a style's Start anchor has been
    /// drained and before its matching End anchor is drained.
    Detached(usize),
}

#[derive(Clone, Debug)]
pub(super) struct ActiveStyle {
    pub(super) op: Arc<StyleOp>,
    pub(super) start: StartAnchor,
    pub(super) end_leaf: LeafIndex,
}

#[derive(Clone, Copy, Debug)]
struct DetachedGroup {
    pos: usize,
    remaining: usize,
}

/// Maps entity ranges to the winning [`StyleOp`] per [`StyleKey`].
///
/// The tree is initialized with `usize::MAX / 4` length and stores only the
/// single winning [`StyleOp`] per key in each leaf, merging adjacent leaves
/// with identical winning maps so repeated marks stay O(log M) time and O(M)
/// memory.
#[derive(Debug, Clone)]
pub(super) struct StyleRangeMap {
    pub(super) tree: BTree<RangeNumMapTrait>,
    has_style: bool,
    active_by_key: FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>>,
    active_count: usize,
    unclosed_starts: FxHashMap<ID, LeafIndex>,
    pending_ends: FxHashMap<ID, LeafIndex>,
    detached_groups: Vec<DetachedGroup>,
    total_detached: usize,
}

#[derive(Debug, Clone)]
pub(super) struct RangeNumMapTrait;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Styles {
    pub(crate) styles: FxHashMap<StyleKey, StyleValue>,
}

impl Styles {
    pub(crate) fn has_key_value(&self, key: &str, value: &loro_common::LoroValue) -> bool {
        match self.get(&StyleKey::Key(key.into())) {
            Some(v) => &v.winner.value == value,
            None => false,
        }
    }
}

impl Deref for Styles {
    type Target = FxHashMap<StyleKey, StyleValue>;

    fn deref(&self) -> &Self::Target {
        &self.styles
    }
}

impl DerefMut for Styles {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.styles
    }
}

pub(super) static EMPTY_STYLES: Lazy<Styles> = Lazy::new(Default::default);

#[derive(Debug, Clone)]
pub(crate) struct Elem {
    pub(crate) styles: Styles,
    pub(crate) len: usize,
}

#[derive(Clone, Debug, Eq)]
pub(crate) struct StyleValue {
    winner: Arc<StyleOp>,
}

impl PartialEq for StyleValue {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.winner, &other.winner) || self.winner == other.winner
    }
}

impl StyleValue {
    #[inline]
    pub fn new(winner: Arc<StyleOp>) -> Self {
        Self { winner }
    }

    #[inline]
    pub fn get(&self) -> Option<&Arc<StyleOp>> {
        Some(&self.winner)
    }

    #[inline]
    pub(crate) fn winner(&self) -> &Arc<StyleOp> {
        &self.winner
    }
}

impl Default for StyleRangeMap {
    fn default() -> Self {
        Self::new()
    }
}

type YieldStyle<'a> = Option<&'a mut dyn FnMut(&Styles, usize)>;

impl StyleRangeMap {
    pub fn new() -> Self {
        let mut tree = BTree::new();
        tree.push(Elem {
            styles: Default::default(),
            len: INITIAL_TREE_LEN,
        });

        Self {
            tree,
            has_style: false,
            active_by_key: FxHashMap::default(),
            active_count: 0,
            unclosed_starts: FxHashMap::default(),
            pending_ends: FxHashMap::default(),
            detached_groups: Vec::new(),
            total_detached: 0,
        }
    }

    fn reset_to_empty(&mut self) {
        let mut tree = BTree::new();
        tree.push(Elem {
            styles: Default::default(),
            len: INITIAL_TREE_LEN,
        });
        self.tree = tree;
        self.has_style = false;
        self.active_by_key.clear();
        self.active_count = 0;
        self.detached_groups.clear();
        self.total_detached = 0;
    }

    /// Build a `StyleRangeMap` in a single pass from pre-merged winner runs and
    /// active style metadata (used by snapshot loading).
    pub(super) fn from_bulk_parts(
        mut elems: Vec<Elem>,
        total_len: usize,
        active_by_key: FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>>,
        active_count: usize,
        unclosed_starts: FxHashMap<ID, LeafIndex>,
    ) -> Self {
        let tail_len = INITIAL_TREE_LEN.saturating_sub(total_len);
        if tail_len > 0 {
            if let Some(last) = elems.last_mut().filter(|e| e.styles.is_empty()) {
                last.len += tail_len;
            } else {
                elems.push(Elem {
                    styles: Styles::default(),
                    len: tail_len,
                });
            }
        }
        let tree: BTree<RangeNumMapTrait> = elems.into_iter().collect();
        Self {
            tree,
            has_style: active_count > 0,
            active_by_key,
            active_count,
            unclosed_starts,
            pending_ends: FxHashMap::default(),
            detached_groups: Vec::new(),
            total_detached: 0,
        }
    }

    #[inline]
    pub(super) fn record_start_anchor(&mut self, style: &StyleOp, leaf: LeafIndex) {
        self.unclosed_starts.insert(style.id(), leaf);
    }

    #[inline]
    pub(super) fn record_end_anchor(&mut self, style: &StyleOp, leaf: LeafIndex) {
        self.pending_ends.insert(style.id(), leaf);
    }

    #[inline]
    pub(super) fn unclosed_start_leaf(&self, id: ID) -> Option<LeafIndex> {
        self.unclosed_starts.get(&id).copied()
    }

    #[inline]
    pub(super) fn active_by_key(
        &self,
    ) -> &FxHashMap<StyleKey, BTreeMap<StylePriority, ActiveStyle>> {
        &self.active_by_key
    }

    #[inline]
    pub(super) fn active_count(&self) -> usize {
        self.active_count
    }

    #[inline]
    pub(super) fn unclosed_starts(&self) -> &FxHashMap<ID, LeafIndex> {
        &self.unclosed_starts
    }

    #[inline]
    pub(super) fn active_start_pos(
        &self,
        active: &ActiveStyle,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) -> usize {
        match active.start {
            StartAnchor::Leaf(leaf) => leaf_to_entity(leaf),
            StartAnchor::Detached(gid) => self.detached_groups[gid].pos,
        }
    }

    pub fn annotate(
        &mut self,
        range: Range<usize>,
        style: Arc<StyleOp>,
        mut yield_style: YieldStyle,
    ) {
        let key = style.get_style_key();
        let id = style.id();
        if let (Some(start_leaf), Some(end_leaf)) = (
            self.unclosed_starts.remove(&id),
            self.pending_ends.remove(&id),
        ) {
            let map = self.active_by_key.entry(key.clone()).or_default();
            let prev = map.insert(
                StylePriority::from(style.as_ref()),
                ActiveStyle {
                    op: style.clone(),
                    start: StartAnchor::Leaf(start_leaf),
                    end_leaf,
                },
            );
            if prev.is_none() {
                self.active_count += 1;
            }
        }

        if range.is_empty() {
            return;
        }

        let range = self.tree.range::<LengthFinder>(range);
        if range.is_none() {
            unreachable!();
        }

        self.has_style = true;
        let range = range.unwrap();
        self.tree
            .update_and_merge(range.start.cursor..range.end.cursor, &mut |x| {
                match x.styles.get_mut(&key) {
                    Some(existing) => {
                        if style.as_ref() > existing.winner.as_ref() {
                            existing.winner = style.clone();
                        }
                    }
                    None => {
                        x.styles.insert(key.clone(), StyleValue::new(style.clone()));
                    }
                }

                if let Some(y) = yield_style.as_mut() {
                    y(&x.styles, x.len);
                }
                None
            });
    }

    /// Get the styles of the range. If the range is not in the same leaf, return None.
    pub(crate) fn get_styles_of_range(&self, range: Range<usize>) -> Option<&Styles> {
        if !self.has_style {
            return None;
        }

        let right = self
            .tree
            .query::<LengthFinder>(&(range.end - 1))
            .unwrap()
            .cursor;
        let left = self
            .tree
            .query::<LengthFinder>(&range.start)
            .unwrap()
            .cursor;
        if left.leaf == right.leaf {
            Some(&self.tree.get_elem(left.leaf).unwrap().styles)
        } else {
            None
        }
    }

    pub(crate) fn range_contains_key(&self, range: Range<usize>, key: &StyleKey) -> bool {
        if range.is_empty() || !self.has_style {
            return false;
        }

        let mut query = self.tree.query::<LengthFinder>(&range.start).unwrap();
        let mut pos = range.start;
        loop {
            let elem = self.tree.get_elem(query.cursor.leaf).unwrap();
            if elem.styles.contains_key(key) {
                return true;
            }

            let remaining_in_elem = elem.len - query.cursor.offset;
            let next_pos = pos + remaining_in_elem;
            if next_pos >= range.end {
                break;
            }

            match self.tree.next_elem(query.cursor) {
                Some(next_cursor) => {
                    pos = next_pos;
                    query.cursor = next_cursor;
                }
                None => break,
            }
        }

        false
    }

    /// Whether every position in the range already resolves `key` to `value`.
    pub(crate) fn range_has_key_value(
        &self,
        range: Range<usize>,
        key: &str,
        value: &loro_common::LoroValue,
    ) -> bool {
        if range.is_empty() || !self.has_style {
            return false;
        }

        let mut query = self.tree.query::<LengthFinder>(&range.start).unwrap();
        let mut pos = range.start;
        loop {
            let elem = self.tree.get_elem(query.cursor.leaf).unwrap();
            let remaining_in_elem = elem.len - query.cursor.offset;
            if remaining_in_elem > 0 && !elem.styles.has_key_value(key, value) {
                return false;
            }

            let next_pos = pos + remaining_in_elem;
            if next_pos >= range.end {
                break;
            }

            match self.tree.next_elem(query.cursor) {
                Some(next_cursor) => {
                    pos = next_pos;
                    query.cursor = next_cursor;
                }
                None => break,
            }
        }

        true
    }

    fn shift_detached_groups_for_insert(&mut self, pos: usize, len: usize) {
        if self.total_detached == 0 {
            return;
        }
        for group in self.detached_groups.iter_mut() {
            if group.remaining > 0 && group.pos >= pos {
                group.pos += len;
            }
        }
    }

    fn adjust_detached_groups_for_delete(&mut self, del_start: usize, del_end: usize) {
        if self.total_detached == 0 {
            return;
        }
        let del_len = del_end - del_start;
        for group in self.detached_groups.iter_mut() {
            if group.remaining > 0 && group.pos > del_start {
                if group.pos >= del_end {
                    group.pos -= del_len;
                } else {
                    group.pos = del_start;
                }
            }
        }
    }

    fn find_highest_covering_below(
        &self,
        key: &StyleKey,
        upper_exclusive: StylePriority,
        pos: usize,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) -> Option<Arc<StyleOp>> {
        let map = self.active_by_key.get(key)?;
        for (_, active) in map.range(..upper_exclusive).rev() {
            let start = self.active_start_pos(active, leaf_to_entity);
            if start >= pos {
                continue;
            }
            let end = leaf_to_entity(active.end_leaf);
            if end >= pos {
                return Some(active.op.clone());
            }
        }
        None
    }

    fn compute_insert_styles(
        &self,
        pos: usize,
        left_styles: &Styles,
        right_styles: &Styles,
        leaf_at: &mut impl FnMut(usize) -> Option<LeafIndex>,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) -> Styles {
        if left_styles.is_empty() || right_styles.is_empty() {
            return Styles::default();
        }
        let (smaller, larger, swapped) = if left_styles.len() <= right_styles.len() {
            (left_styles, right_styles, false)
        } else {
            (right_styles, left_styles, true)
        };
        let mut out = FxHashMap::default();
        let mut left_leaf_cache: Option<Option<LeafIndex>> = None;
        let mut right_leaf_cache: Option<Option<LeafIndex>> = None;
        for (key, val_a) in smaller.iter() {
            let Some(val_b) = larger.get(key) else {
                continue;
            };
            let (w_l, w_r) = if swapped {
                (&val_b.winner, &val_a.winner)
            } else {
                (&val_a.winner, &val_b.winner)
            };
            if Arc::ptr_eq(w_l, w_r) || w_l.as_ref() == w_r.as_ref() {
                out.insert(key.clone(), StyleValue::new(w_l.clone()));
                continue;
            }
            if w_l.as_ref() > w_r.as_ref() {
                // w_l does not cover `pos`. Check whether w_r covers `pos - 1`.
                let covers_left = match self
                    .active_by_key
                    .get(key)
                    .and_then(|m| m.get(&StylePriority::from(w_r.as_ref())))
                {
                    Some(active) => match active.start {
                        StartAnchor::Leaf(start_leaf) => {
                            let r_leaf = *right_leaf_cache.get_or_insert_with(|| leaf_at(pos));
                            r_leaf != Some(start_leaf)
                        }
                        StartAnchor::Detached(gid) => self.detached_groups[gid].pos < pos,
                    },
                    None => false,
                };
                if covers_left {
                    out.insert(key.clone(), StyleValue::new(w_r.clone()));
                } else if let Some(buried) = self.find_highest_covering_below(
                    key,
                    StylePriority::from(w_r.as_ref()),
                    pos,
                    leaf_to_entity,
                ) {
                    out.insert(key.clone(), StyleValue::new(buried));
                }
            } else {
                // w_r > w_l: w_r does not cover `pos - 1`. Check whether w_l covers `pos`.
                let covers_right = match self
                    .active_by_key
                    .get(key)
                    .and_then(|m| m.get(&StylePriority::from(w_l.as_ref())))
                {
                    Some(active) => {
                        let l_leaf = *left_leaf_cache.get_or_insert_with(|| leaf_at(pos - 1));
                        l_leaf != Some(active.end_leaf)
                    }
                    None => false,
                };
                if covers_right {
                    out.insert(key.clone(), StyleValue::new(w_l.clone()));
                } else if let Some(buried) = self.find_highest_covering_below(
                    key,
                    StylePriority::from(w_l.as_ref()),
                    pos,
                    leaf_to_entity,
                ) {
                    out.insert(key.clone(), StyleValue::new(buried));
                }
            }
        }
        Styles { styles: out }
    }

    /// Insert entities at `pos` with length `len`, computing the intersection
    /// of the covering style sets at `pos - 1` and `pos`.
    pub(super) fn insert_with_resolver(
        &mut self,
        pos: usize,
        len: usize,
        mut leaf_at: impl FnMut(usize) -> Option<LeafIndex>,
        leaf_to_entity: impl Fn(LeafIndex) -> usize,
    ) -> &Styles {
        if !self.has_style {
            return &EMPTY_STYLES;
        }

        if pos == 0 {
            self.shift_detached_groups_for_insert(0, len);
            self.tree.prepend(Elem {
                len,
                styles: Default::default(),
            });
            return &EMPTY_STYLES;
        }

        if pos as isize == *self.tree.root_cache() {
            self.tree.push(Elem {
                len,
                styles: Default::default(),
            });
            return &EMPTY_STYLES;
        }

        let left = self.tree.query::<LengthFinder>(&(pos - 1)).unwrap().cursor;
        let right = self.tree.shift_path_by_one_offset(left).unwrap();
        if left.leaf == right.leaf {
            self.shift_detached_groups_for_insert(pos, len);
            self.tree.update_leaf(left.leaf, |x| {
                x.len += len;
                (true, None, None)
            });
            return &self.tree.get_elem(left.leaf).unwrap().styles;
        }

        let styles = {
            let left_styles = &self.tree.get_elem(left.leaf).unwrap().styles;
            let right_styles = &self.tree.get_elem(right.leaf).unwrap().styles;
            self.compute_insert_styles(
                pos,
                left_styles,
                right_styles,
                &mut leaf_at,
                &leaf_to_entity,
            )
        };
        self.shift_detached_groups_for_insert(pos, len);

        if styles == self.tree.get_elem(left.leaf).unwrap().styles {
            self.tree.update_leaf(left.leaf, |x| {
                x.len += len;
                (true, None, None)
            });
            return &self.tree.get_elem(left.leaf).unwrap().styles;
        }
        if styles == self.tree.get_elem(right.leaf).unwrap().styles {
            self.tree.update_leaf(right.leaf, |x| {
                x.len += len;
                (true, None, None)
            });
            return &self.tree.get_elem(right.leaf).unwrap().styles;
        }

        let (target, _) = self.tree.insert_by_path(right, Elem { len, styles });
        &self.tree.get_elem(target.leaf).unwrap().styles
    }

    #[cfg(test)]
    pub fn insert(&mut self, pos: usize, len: usize) -> &Styles {
        self.insert_with_resolver(pos, len, |_| None, |_| 0)
    }

    /// Return the intersection of style sets beside `index`.
    pub(super) fn get_styles_for_insert_with_resolver(
        &self,
        index: usize,
        mut leaf_at: impl FnMut(usize) -> Option<LeafIndex>,
        leaf_to_entity: impl Fn(LeafIndex) -> usize,
    ) -> StyleMeta {
        if index == 0 || !self.has_style {
            return StyleMeta::default();
        }

        let left = self
            .tree
            .query::<LengthFinder>(&(index - 1))
            .unwrap()
            .cursor;
        let right = self.tree.shift_path_by_one_offset(left).unwrap();
        if left.leaf == right.leaf {
            let styles = &self.tree.get_elem(left.leaf).unwrap().styles;
            styles.into()
        } else {
            let left_styles = &self.tree.get_elem(left.leaf).unwrap().styles;
            let right_styles = &self.tree.get_elem(right.leaf).unwrap().styles;
            let styles = self.compute_insert_styles(
                index,
                left_styles,
                right_styles,
                &mut leaf_at,
                &leaf_to_entity,
            );
            StyleMeta::from(&styles)
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (Range<usize>, &Styles)> + '_ {
        let mut index = 0;
        self.tree.iter().filter_map(move |elem| {
            let len = elem.len;
            let value = &elem.styles;
            let range = index..index + len;
            index += len;
            if elem.styles.is_empty() {
                return None;
            }

            Some((range, value))
        })
    }

    /// Visit the elements from the one at entity index `pos`, forward or
    /// backward, each with its entity range, while `f` returns true.
    pub(crate) fn walk_from(
        &self,
        pos: usize,
        forward: bool,
        mut f: impl FnMut(Range<usize>, &Styles) -> bool,
    ) {
        let Some(q) = self.tree.query::<LengthFinder>(&pos) else {
            return;
        };
        let mut cursor = q.cursor;
        let mut start = pos - cursor.offset;
        loop {
            let elem = self.tree.get_elem(cursor.leaf).unwrap();
            if !f(start..start + elem.len, &elem.styles) {
                return;
            }
            if forward {
                start += elem.len;
                match self.tree.next_elem(cursor) {
                    Some(c) => cursor = c,
                    None => return,
                }
            } else {
                match self.tree.prev_elem(cursor) {
                    Some(c) => {
                        cursor = c;
                        start -= self.tree.get_elem(c.leaf).unwrap().len;
                    }
                    None => return,
                }
            }
        }
    }

    pub(crate) fn iter_range(
        &self,
        range: impl RangeBounds<usize>,
    ) -> impl Iterator<Item = ElemSlice<'_, Elem>> + '_ {
        let start = match range.start_bound() {
            std::ops::Bound::Included(x) => *x,
            std::ops::Bound::Excluded(x) => *x + 1,
            std::ops::Bound::Unbounded => 0,
        };

        let end = match range.end_bound() {
            std::ops::Bound::Included(x) => *x + 1,
            std::ops::Bound::Excluded(x) => *x,
            std::ops::Bound::Unbounded => usize::MAX,
        };

        let start = self.tree.query::<LengthFinder>(&start).unwrap();
        let end = self.tree.query::<LengthFinder>(&end).unwrap();
        self.tree.iter_range(start.cursor..end.cursor)
    }

    fn fill_gaps_from_iter<'a>(
        &self,
        uncovered: &mut Vec<Range<usize>>,
        patches: &mut Vec<(Range<usize>, Option<Arc<StyleOp>>)>,
        iter: impl Iterator<Item = &'a ActiveStyle>,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) {
        let mut next_uncovered = Vec::new();
        for active in iter {
            if uncovered.is_empty() {
                break;
            }
            let lo = uncovered.first().unwrap().start;
            let hi = uncovered.last().unwrap().end;
            let s_start = self.active_start_pos(active, leaf_to_entity);
            if s_start >= hi {
                continue;
            }
            let s_end_excl = leaf_to_entity(active.end_leaf) + 1;
            if s_end_excl <= lo {
                continue;
            }
            next_uncovered.clear();
            for gap in uncovered.iter() {
                if s_end_excl <= gap.start || s_start >= gap.end {
                    next_uncovered.push(gap.clone());
                } else {
                    if gap.start < s_start {
                        next_uncovered.push(gap.start..s_start);
                    }
                    let ov_start = gap.start.max(s_start);
                    let ov_end = gap.end.min(s_end_excl);
                    if ov_start < ov_end {
                        patches.push((ov_start..ov_end, Some(active.op.clone())));
                    }
                    if s_end_excl < gap.end {
                        next_uncovered.push(s_end_excl..gap.end);
                    }
                }
            }
            std::mem::swap(uncovered, &mut next_uncovered);
        }
    }

    fn recompute_key_after_removal(
        &mut self,
        key: &StyleKey,
        range: Range<usize>,
        removed_prios: &FxHashSet<StylePriority>,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
        scan_start_anchors_in_range: &impl Fn(Range<usize>, &StyleKey, &mut Vec<StylePriority>),
    ) {
        if range.is_empty() {
            return;
        }

        if !self.active_by_key.contains_key(key) {
            let r = self.tree.range::<LengthFinder>(range).unwrap();
            self.tree
                .update_and_merge(r.start.cursor..r.end.cursor, &mut |elem| {
                    elem.styles.remove(key);
                    None
                });
            return;
        }

        // Collect sub-ranges inside `range` whose current winner was removed.
        let mut uncovered: Vec<Range<usize>> = Vec::new();
        let mut cur_pos = range.start;
        for slice in self.iter_range(range.clone()) {
            let seg_len = slice.end.unwrap_or(slice.elem.len) - slice.start.unwrap_or(0);
            if seg_len == 0 {
                continue;
            }
            let seg_end = cur_pos + seg_len;
            let winner_removed =
                slice.elem.styles.get(key).is_some_and(|v| {
                    removed_prios.contains(&StylePriority::from(v.winner.as_ref()))
                });
            if winner_removed {
                match uncovered.last_mut() {
                    Some(last) if last.end == cur_pos => last.end = seg_end,
                    _ => uncovered.push(cur_pos..seg_end),
                }
            }
            cur_pos = seg_end;
        }

        if uncovered.is_empty() {
            return;
        }

        let gap_lo = uncovered.first().unwrap().start;
        let gap_hi = uncovered.last().unwrap().end;
        let left_has_key = gap_lo > 0
            && self
                .tree
                .query::<LengthFinder>(&(gap_lo - 1))
                .is_some_and(|q| {
                    self.tree
                        .get_elem(q.cursor.leaf)
                        .unwrap()
                        .styles
                        .contains_key(key)
                });

        let mut patches: Vec<(Range<usize>, Option<Arc<StyleOp>>)> = Vec::new();
        if let Some(surviving) = self.active_by_key.get(key) {
            if !left_has_key && self.total_detached == 0 && (gap_hi - gap_lo) < surviving.len() {
                let mut candidates = Vec::new();
                scan_start_anchors_in_range(gap_lo..gap_hi, key, &mut candidates);
                candidates.sort_unstable_by(|a, b| b.cmp(a));
                self.fill_gaps_from_iter(
                    &mut uncovered,
                    &mut patches,
                    candidates.iter().filter_map(|p| surviving.get(p)),
                    leaf_to_entity,
                );
            } else {
                self.fill_gaps_from_iter(
                    &mut uncovered,
                    &mut patches,
                    surviving.values().rev(),
                    leaf_to_entity,
                );
            }
        }
        for gap in uncovered {
            patches.push((gap, None));
        }
        patches.sort_unstable_by_key(|(r, _)| r.start);

        for (patch_range, new_winner) in patches {
            let r = self.tree.range::<LengthFinder>(patch_range).unwrap();
            self.tree
                .update_and_merge(r.start.cursor..r.end.cursor, &mut |elem| {
                    match &new_winner {
                        Some(w) => {
                            elem.styles.insert(key.clone(), StyleValue::new(w.clone()));
                        }
                        None => {
                            elem.styles.remove(key);
                        }
                    }
                    None
                });
        }
    }

    /// Process all style anchors drained from `pos..pos+len` in a batch.
    ///
    /// Must be called **after** `self.delete(pos..pos+len)` and after the
    /// content B-tree has drained `pos..pos+len`, so both trees share exact
    /// post-drain entity coordinates.
    pub(super) fn apply_drained_anchors(
        &mut self,
        pos: usize,
        drained_starts: &[Arc<StyleOp>],
        drained_ends: &[Arc<StyleOp>],
        leaf_to_entity: impl Fn(LeafIndex) -> usize,
        scan_start_anchors_in_range: impl Fn(Range<usize>, &StyleKey, &mut Vec<StylePriority>),
    ) -> Option<Range<usize>> {
        let mut both_drained: FxHashSet<ID> = FxHashSet::default();
        if !drained_starts.is_empty() && !drained_ends.is_empty() {
            for op in drained_ends {
                both_drained.insert(op.id());
            }
        }

        let mut newly_detached_gid: Option<usize> = None;
        for op in drained_starts {
            let id = op.id();
            if both_drained.contains(&id) {
                let key = op.get_style_key();
                let prio = StylePriority::from(op.as_ref());
                if let Some(map) = self.active_by_key.get_mut(&key) {
                    if map.remove(&prio).is_some() {
                        self.active_count -= 1;
                        if map.is_empty() {
                            self.active_by_key.remove(&key);
                        }
                    }
                }
                continue;
            }
            let key = op.get_style_key();
            let prio = StylePriority::from(op.as_ref());
            if let Some(active) = self
                .active_by_key
                .get_mut(&key)
                .and_then(|m| m.get_mut(&prio))
            {
                let gid = *newly_detached_gid.get_or_insert_with(|| {
                    let idx = self.detached_groups.len();
                    self.detached_groups
                        .push(DetachedGroup { pos, remaining: 0 });
                    idx
                });
                active.start = StartAnchor::Detached(gid);
                self.detached_groups[gid].remaining += 1;
                self.total_detached += 1;
            } else {
                self.unclosed_starts.remove(&id);
            }
        }

        if drained_ends.is_empty() {
            return None;
        }

        let mut removed_by_key: FxHashMap<StyleKey, (usize, FxHashSet<StylePriority>)> =
            FxHashMap::default();
        let mut overall_min_start = usize::MAX;
        let mut any_end_affecting_before_pos = false;

        for op in drained_ends {
            let id = op.id();
            let key = op.get_style_key();
            let prio = StylePriority::from(op.as_ref());
            let Some(active) = self
                .active_by_key
                .get_mut(&key)
                .and_then(|m| m.remove(&prio))
            else {
                // Already removed via `both_drained`.
                continue;
            };
            self.active_count -= 1;
            if self.active_by_key.get(&key).is_some_and(|m| m.is_empty()) {
                self.active_by_key.remove(&key);
            }

            let start_pos = match active.start {
                StartAnchor::Leaf(start_leaf) => {
                    // End anchor removed while Start survives (loro-dev/loro#1165).
                    self.unclosed_starts.insert(id, start_leaf);
                    leaf_to_entity(start_leaf)
                }
                StartAnchor::Detached(gid) => {
                    let p = self.detached_groups[gid].pos;
                    self.detached_groups[gid].remaining -= 1;
                    self.total_detached -= 1;
                    p
                }
            };

            if start_pos < pos {
                any_end_affecting_before_pos = true;
                overall_min_start = overall_min_start.min(start_pos);
                let entry = removed_by_key
                    .entry(key)
                    .or_insert_with(|| (usize::MAX, FxHashSet::default()));
                entry.0 = entry.0.min(start_pos);
                entry.1.insert(prio);
            }
        }

        if self.total_detached == 0 && !self.detached_groups.is_empty() {
            self.detached_groups.clear();
        }

        if self.active_count == 0 {
            self.reset_to_empty();
            return if any_end_affecting_before_pos {
                Some(overall_min_start..pos)
            } else {
                None
            };
        }

        for (key, (min_start, removed_prios)) in removed_by_key {
            self.recompute_key_after_removal(
                &key,
                min_start..pos,
                &removed_prios,
                &leaf_to_entity,
                &scan_start_anchors_in_range,
            );
        }

        if any_end_affecting_before_pos {
            Some(overall_min_start..pos)
        } else {
            None
        }
    }

    /// Split `range` into sorted disjoint sub-ranges giving the latest covering
    /// active op of `key` not matching `exclude` (or `None` when none covers).
    pub(super) fn latest_covering_without(
        &self,
        key: &StyleKey,
        range: Range<usize>,
        exclude: &dyn Fn(&StyleOp) -> bool,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) -> Vec<(Range<usize>, Option<Arc<StyleOp>>)> {
        if range.is_empty() {
            return Vec::new();
        }
        let mut uncovered = vec![range];
        let mut patches = Vec::new();
        if let Some(map) = self.active_by_key.get(key) {
            self.fill_gaps_from_iter(
                &mut uncovered,
                &mut patches,
                map.values().rev().filter(|a| !exclude(&a.op)),
                leaf_to_entity,
            );
        }
        for gap in uncovered {
            patches.push((gap, None));
        }
        patches.sort_unstable_by_key(|(r, _)| r.start);
        patches
    }

    /// Entity ranges `[start, end + 1)` of all active styles matching `pred`.
    pub(super) fn active_ranges_matching(
        &self,
        pred: &dyn Fn(&StyleOp) -> bool,
        leaf_to_entity: &impl Fn(LeafIndex) -> usize,
    ) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        for map in self.active_by_key.values() {
            for active in map.values() {
                if pred(&active.op) {
                    let start = self.active_start_pos(active, leaf_to_entity);
                    let end = leaf_to_entity(active.end_leaf) + 1;
                    if start < end {
                        out.push(start..end);
                    }
                }
            }
        }
        out
    }

    pub fn delete(&mut self, range: Range<usize>) {
        if !self.has_style || range.is_empty() {
            return;
        }
        self.adjust_detached_groups_for_delete(range.start, range.end);

        let start = self.tree.query::<LengthFinder>(&range.start).unwrap();
        let end = self.tree.query::<LengthFinder>(&range.end).unwrap();
        if start.cursor.leaf == end.cursor.leaf {
            let (survived, _) = self.tree.update_leaf(start.cursor.leaf, |x| {
                x.len -= range.len();
                (true, None, None)
            });
            if !survived {
                if let Some(q) = self.tree.query::<LengthFinder>(&range.start) {
                    self.tree.merge_with_prev_if_possible(q.cursor.leaf);
                }
            }
            return;
        }

        self.tree.drain(start..end);
        if let Some(q) = self.tree.query::<LengthFinder>(&range.start) {
            self.tree.merge_with_prev_if_possible(q.cursor.leaf);
        }
    }

    pub(crate) fn has_style(&self) -> bool {
        self.has_style
    }
}

impl UseLengthFinder<RangeNumMapTrait> for RangeNumMapTrait {
    fn get_len(cache: &isize) -> usize {
        *cache as usize
    }
}

impl HasLength for Elem {
    fn rle_len(&self) -> usize {
        self.len
    }
}

impl Mergeable for Elem {
    fn can_merge(&self, rhs: &Self) -> bool {
        self.styles == rhs.styles || rhs.len == 0
    }

    fn merge_right(&mut self, rhs: &Self) {
        self.len += rhs.len
    }

    fn merge_left(&mut self, left: &Self) {
        self.len += left.len;
    }
}

impl Sliceable for Elem {
    fn _slice(&self, range: std::ops::Range<usize>) -> Self {
        let len = range.len();
        Elem {
            styles: self.styles.clone(),
            len,
        }
    }
}

impl TryInsert for Elem {
    fn try_insert(&mut self, _pos: usize, elem: Self) -> Result<(), Self>
    where
        Self: Sized,
    {
        if self.styles == elem.styles {
            self.len += elem.len;
            Ok(())
        } else {
            Err(elem)
        }
    }
}

impl CanRemove for Elem {
    fn can_remove(&self) -> bool {
        self.len == 0
    }
}

impl BTreeTrait for RangeNumMapTrait {
    type Elem = Elem;
    type Cache = isize;
    type CacheDiff = isize;
    const USE_DIFF: bool = true;

    fn calc_cache_internal(
        cache: &mut Self::Cache,
        caches: &[generic_btree::Child<Self>],
    ) -> isize {
        let new_cache = caches.iter().map(|c| c.cache).sum();
        let diff = new_cache - *cache;
        *cache = new_cache;
        diff
    }

    fn merge_cache_diff(diff1: &mut Self::CacheDiff, diff2: &Self::CacheDiff) {
        *diff1 += diff2;
    }

    fn apply_cache_diff(cache: &mut Self::Cache, diff: &Self::CacheDiff) {
        *cache += diff;
    }

    fn get_elem_cache(elem: &Self::Elem) -> Self::Cache {
        elem.len as isize
    }

    fn new_cache_to_diff(cache: &Self::Cache) -> Self::CacheDiff {
        *cache
    }

    fn sub_cache(cache_lhs: &Self::Cache, cache_rhs: &Self::Cache) -> Self::CacheDiff {
        *cache_lhs - *cache_rhs
    }
}

#[cfg(test)]
mod test {
    use loro_common::PeerID;

    use crate::{change::Lamport, container::richtext::TextStyleInfoFlag};

    use super::*;

    fn new_style(n: i32) -> Arc<StyleOp> {
        Arc::new(StyleOp {
            lamport: n as Lamport,
            peer: n as PeerID,
            cnt: n,
            key: n.to_string().into(),
            info: TextStyleInfoFlag::default(),
            value: loro_common::LoroValue::Bool(true),
        })
    }

    #[test]
    fn test_basic_insert() {
        let mut map = StyleRangeMap::default();
        map.annotate(1..10, new_style(1), None);
        {
            map.insert(0, 1);
            assert_eq!(map.iter().count(), 1);
            for (range, map) in map.iter() {
                assert_eq!(range, 2..11);
                assert_eq!(map.len(), 1);
            }
        }
        {
            map.insert(11, 1);
            assert_eq!(map.iter().count(), 1);
            for (range, map) in map.iter() {
                assert_eq!(range, 2..11);
                assert_eq!(map.len(), 1);
            }
        }
        {
            map.insert(10, 1);
            assert_eq!(map.iter().count(), 1);
            for (range, map) in map.iter() {
                assert_eq!(range, 2..12);
                assert_eq!(map.len(), 1);
            }
        }
    }

    #[test]
    fn delete_style() {
        let mut map = StyleRangeMap::default();
        map.annotate(1..10, new_style(1), None);
        {
            map.delete(0..2);
            assert_eq!(map.iter().count(), 1);
            for (range, map) in map.iter() {
                assert_eq!(range, 0..8);
                assert_eq!(map.len(), 1);
            }
        }
        {
            map.delete(2..4);
            for (range, map) in map.iter() {
                assert_eq!(range, 0..6);
                assert_eq!(map.len(), 1);
            }
            assert_eq!(map.iter().count(), 1);
        }
        {
            map.delete(6..8);
            assert_eq!(map.iter().count(), 1);
            for (range, map) in map.iter() {
                assert_eq!(range, 0..6);
                assert_eq!(map.len(), 1);
            }
        }
    }
}
