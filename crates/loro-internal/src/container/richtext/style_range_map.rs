//! This maps a `Range<usize>` of entity indices to the winning style per key
//! (Level A) while keeping an O(M) active style registry (Level B) for loser
//! recovery, boundary intersections, and undo queries.

use std::{
    ops::{Deref, DerefMut, Range, RangeBounds},
    sync::Arc,
};

use generic_btree::{
    rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
    BTree, ElemSlice, LeafIndex, LengthFinder,
};
use loro_common::{FxHashMap, FxHashSet, OrderedMap, PeerID, ID};
use once_cell::sync::Lazy;

use crate::{change::Lamport, delta::StyleMeta};

use super::{
    richtext_state::{impl_additive_btree, RichtextStateChunk},
    AnchorType, StyleKey, StyleOp,
};

const INITIAL_TREE_LEN: usize = usize::MAX / 4;

/// Narrow read-only view of the content B-tree needed by [`StyleRangeMap`].
///
/// Coordinates must match the `StyleRangeMap`'s entity indices at the moment of
/// each call (pre-insert for `insert_with_resolver`, post-drain for `apply_drain`).
pub(super) trait EntityTree {
    fn leaf_at_entity(&self, pos: usize) -> Option<LeafIndex>;
    fn entity_index_of_leaf(&self, leaf: LeafIndex) -> usize;
    fn visit_start_anchors_in_range(
        &self,
        range: Range<usize>,
        key: &StyleKey,
        f: &mut dyn FnMut(&StyleOp),
    );
    fn for_each_chunk(&self, f: &mut dyn FnMut(LeafIndex, &RichtextStateChunk));
}

/// Total-order priority of a [`StyleOp`], matching `StyleOp::cmp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct StylePriority {
    lamport: Lamport,
    peer: PeerID,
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

/// Superset of the active styles of one key that cover an element beneath its
/// winner. Entries may be removed already or cover only a part of the element.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Beneath {
    Few(Vec<StylePriority>),
    Many,
}

impl Beneath {
    const MAX: usize = 8;

    fn add(&mut self, prio: StylePriority) {
        if let Self::Few(few) = self {
            if few.contains(&prio) {
                return;
            }
            if few.len() == Self::MAX {
                *self = Self::Many;
            } else {
                few.push(prio);
            }
        }
    }

    fn absorb(&mut self, other: &Self) {
        match other {
            Self::Few(few) => few.iter().for_each(|prio| self.add(*prio)),
            Self::Many => *self = Self::Many,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DetachedGroupId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartAnchor {
    Leaf(LeafIndex),
    /// Transiently used mid-`apply_diff` after a style's Start anchor has been
    /// drained and before its matching End anchor is drained.
    Detached(DetachedGroupId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveStyle {
    op: Arc<StyleOp>,
    start: StartAnchor,
    end_leaf: LeafIndex,
}

#[derive(Clone, Copy, Debug)]
struct DetachedGroup {
    pos: usize,
    remaining: usize,
}

/// Tracks active styles whose Start anchor was drained before their End anchor
/// during a multi-step `apply_diff`. Maintains `total == sum(group.remaining)`
/// and automatically clears `groups` once `total` returns to zero.
#[derive(Clone, Debug, Default)]
struct DetachedStarts {
    groups: Vec<DetachedGroup>,
    total: usize,
}

impl DetachedStarts {
    #[inline]
    fn is_empty(&self) -> bool {
        self.total == 0
    }

    #[inline]
    fn pos(&self, gid: DetachedGroupId) -> usize {
        self.groups[gid.0].pos
    }

    fn alloc_group(&mut self, pos: usize) -> DetachedGroupId {
        let gid = DetachedGroupId(self.groups.len());
        self.groups.push(DetachedGroup { pos, remaining: 0 });
        gid
    }

    fn add_member(&mut self, gid: DetachedGroupId) {
        self.groups[gid.0].remaining += 1;
        self.total += 1;
    }

    fn release_member(&mut self, gid: DetachedGroupId) -> usize {
        let pos = self.groups[gid.0].pos;
        self.groups[gid.0].remaining -= 1;
        self.total -= 1;
        if self.total == 0 {
            self.groups.clear();
        }
        pos
    }

    fn shift_for_insert(&mut self, pos: usize, len: usize) {
        if self.total == 0 {
            return;
        }
        for group in self.groups.iter_mut() {
            if group.remaining > 0 && group.pos >= pos {
                group.pos += len;
            }
        }
    }

    fn adjust_for_delete(&mut self, del_start: usize, del_end: usize) {
        if self.total == 0 {
            return;
        }
        let del_len = del_end - del_start;
        for group in self.groups.iter_mut() {
            if group.remaining > 0 && group.pos > del_start {
                if group.pos >= del_end {
                    group.pos -= del_len;
                } else {
                    group.pos = del_start;
                }
            }
        }
    }

    fn clear(&mut self) {
        self.groups.clear();
        self.total = 0;
    }
}

struct ContentSweep {
    elems: Vec<Elem>,
    total_len: usize,
    active_by_key: FxHashMap<StyleKey, OrderedMap<StylePriority, ActiveStyle>>,
    active_count: usize,
    unclosed_starts: FxHashMap<ID, LeafIndex>,
}

fn sweep_content_tree(tree: &impl EntityTree, is_unclosed: impl Fn(ID) -> bool) -> ContentSweep {
    let mut active_sets: FxHashMap<StyleKey, Vec<(StylePriority, Arc<StyleOp>)>> =
        FxHashMap::default();
    let mut cur_styles = Styles::default();
    let mut elems: Vec<Elem> = Vec::new();
    let mut total_len: usize = 0;
    let mut active_by_key: FxHashMap<StyleKey, OrderedMap<StylePriority, ActiveStyle>> =
        FxHashMap::default();
    let mut active_count: usize = 0;
    let mut start_leaves: FxHashMap<ID, LeafIndex> = FxHashMap::default();
    let mut unclosed_starts: FxHashMap<ID, LeafIndex> = FxHashMap::default();

    #[inline]
    fn push_run(elems: &mut Vec<Elem>, len: usize, styles: &Styles) {
        if len == 0 {
            return;
        }
        if let Some(last) = elems.last_mut() {
            if last.styles == *styles {
                last.len += len;
                last.styles.absorb_beneath(styles);
                return;
            }
        }
        elems.push(Elem {
            styles: styles.clone(),
            len,
        });
    }

    tree.for_each_chunk(&mut |leaf, chunk| match chunk {
        RichtextStateChunk::Text(t) => {
            let len = t.rle_len();
            push_run(&mut elems, len, &cur_styles);
            total_len += len;
        }
        RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
            AnchorType::Start => {
                let id = style.id();
                if is_unclosed(id) {
                    unclosed_starts.insert(id, leaf);
                    push_run(&mut elems, 1, &cur_styles);
                } else {
                    start_leaves.insert(id, leaf);
                    let key = style.get_style_key();
                    let prio = StylePriority::from(style.as_ref());
                    let set = active_sets.entry(key.clone()).or_default();
                    match set.binary_search_by_key(&prio, |(p, _)| *p) {
                        Ok(pos) => set[pos].1 = style.clone(),
                        Err(pos) => set.insert(pos, (prio, style.clone())),
                    }
                    match cur_styles.get_mut(&key) {
                        Some(existing) => {
                            existing.cover(style);
                        }
                        None => {
                            cur_styles.insert(key, StyleValue::new(style.clone()));
                        }
                    }
                    push_run(&mut elems, 1, &cur_styles);
                }
                total_len += 1;
            }
            AnchorType::End => {
                // End anchor is still covered by its own style.
                push_run(&mut elems, 1, &cur_styles);
                total_len += 1;

                let id = style.id();
                let start_leaf = start_leaves
                    .remove(&id)
                    .expect("End anchor without Start anchor");
                let key = style.get_style_key();
                let prio = StylePriority::from(style.as_ref());
                let prev = active_by_key.entry(key.clone()).or_default().insert(
                    prio,
                    ActiveStyle {
                        op: style.clone(),
                        start: StartAnchor::Leaf(start_leaf),
                        end_leaf: leaf,
                    },
                );
                if prev.is_none() {
                    active_count += 1;
                }
                if let Some(set) = active_sets.get_mut(&key) {
                    if let Ok(pos) = set.binary_search_by_key(&prio, |(p, _)| *p) {
                        set.remove(pos);
                    }
                    if let Some((_, new_winner)) = set.last() {
                        let mut value = StyleValue::new(new_winner.clone());
                        for (prio, _) in set.iter().rev().skip(1).take(Beneath::MAX + 1) {
                            value.beneath.add(*prio);
                        }
                        cur_styles.insert(key, value);
                    } else {
                        cur_styles.remove(&key);
                        active_sets.remove(&key);
                    }
                }
            }
        },
    });

    ContentSweep {
        elems,
        total_len,
        active_by_key,
        active_count,
        unclosed_starts,
    }
}

/// Maps entity ranges to the winning [`StyleOp`] per [`StyleKey`].
///
/// The tree is initialized with `usize::MAX / 4` length and stores only the
/// single winning [`StyleOp`] per key in each leaf, with a bounded list of those
/// beneath it (Level A), merging adjacent leaves with identical winning maps so
/// repeated marks stay O(log M) time and O(M) memory, while `active_by_key`
/// (Level B) tracks all closed styles.
#[derive(Debug, Clone)]
pub(super) struct StyleRangeMap {
    tree: BTree<RangeNumMapTrait>,
    active_by_key: FxHashMap<StyleKey, OrderedMap<StylePriority, ActiveStyle>>,
    active_count: usize,
    unclosed_starts: FxHashMap<ID, LeafIndex>,
    detached: DetachedStarts,
}

#[derive(Debug, Clone)]
struct RangeNumMapTrait;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Styles {
    pub(crate) styles: FxHashMap<StyleKey, StyleValue>,
}

impl Styles {
    fn absorb_beneath(&mut self, other: &Self) {
        for (key, value) in self.styles.iter_mut() {
            if let Some(other) = other.styles.get(key) {
                value.beneath.absorb(&other.beneath);
            }
        }
    }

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
    /// Not part of `==`.
    beneath: Beneath,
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
        Self {
            winner,
            beneath: Beneath::Few(Vec::new()),
        }
    }

    fn cover(&mut self, style: &Arc<StyleOp>) {
        let lower = if style.as_ref() > self.winner.as_ref() {
            std::mem::replace(&mut self.winner, style.clone())
        } else {
            style.clone()
        };
        self.beneath.add(StylePriority::from(lower.as_ref()));
    }

    fn may_cover(&self, prio: StylePriority) -> bool {
        StylePriority::from(self.winner.as_ref()) == prio
            || match &self.beneath {
                Beneath::Few(few) => few.contains(&prio),
                Beneath::Many => true,
            }
    }

    fn shared(&self, other: &Self) -> Beneath {
        let (few, from, with) = match (&self.beneath, &other.beneath) {
            (Beneath::Few(few), _) => (few, self, other),
            (_, Beneath::Few(few)) => (few, other, self),
            _ => return Beneath::Many,
        };
        let mut shared = Beneath::Few(Vec::new());
        std::iter::once(StylePriority::from(from.winner.as_ref()))
            .chain(few.iter().copied())
            .filter(|prio| with.may_cover(*prio))
            .for_each(|prio| shared.add(prio));
        shared
    }

    /// Styles that may cover this element, latest first, or `None` for `Many`.
    fn candidates<'a>(
        &self,
        active: &'a OrderedMap<StylePriority, ActiveStyle>,
    ) -> Option<Vec<&'a ActiveStyle>> {
        let Beneath::Few(few) = &self.beneath else {
            return None;
        };
        let mut prios = few.clone();
        prios.push(StylePriority::from(self.winner.as_ref()));
        loro_common::compact_sort::sort_unstable_by(&mut prios, |a, b| b.cmp(a));
        prios.dedup();
        Some(prios.iter().filter_map(|prio| active.get(prio)).collect())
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

fn in_order(
    mut patches: Vec<(Range<usize>, Option<Arc<StyleOp>>)>,
) -> Vec<(Range<usize>, Option<Arc<StyleOp>>)> {
    loro_common::compact_sort::sort_unstable_by_key(&mut patches, |(r, _)| r.start);
    patches.dedup_by(|next, prev| {
        let joined = prev.0.end == next.0.start && prev.1 == next.1;
        if joined {
            prev.0.end = next.0.end;
        }
        joined
    });
    patches
}

type YieldStyle<'a> = Option<&'a mut dyn FnMut(&Styles, usize)>;

impl StyleRangeMap {
    fn empty_tree() -> BTree<RangeNumMapTrait> {
        let mut tree = BTree::new();
        tree.push(Elem {
            styles: Default::default(),
            len: INITIAL_TREE_LEN,
        });
        tree
    }

    pub fn new() -> Self {
        Self {
            tree: Self::empty_tree(),
            active_by_key: FxHashMap::default(),
            active_count: 0,
            unclosed_starts: FxHashMap::default(),
            detached: DetachedStarts::default(),
        }
    }

    fn reset_to_empty(&mut self) {
        self.tree = Self::empty_tree();
        self.active_by_key.clear();
        self.active_count = 0;
        self.detached.clear();
    }

    /// Build a `StyleRangeMap` in a single O((T + M) log M) sweep over `tree`
    /// (used by snapshot loading).
    pub(super) fn from_content_tree(
        tree: &impl EntityTree,
        unclosed_start_ids: &FxHashSet<ID>,
    ) -> Self {
        let mut sweep = sweep_content_tree(tree, |id| unclosed_start_ids.contains(&id));
        let tail_len = INITIAL_TREE_LEN.saturating_sub(sweep.total_len);
        if tail_len > 0 {
            if let Some(last) = sweep.elems.last_mut().filter(|e| e.styles.is_empty()) {
                last.len += tail_len;
            } else {
                sweep.elems.push(Elem {
                    styles: Styles::default(),
                    len: tail_len,
                });
            }
        }
        let range_tree: BTree<RangeNumMapTrait> = sweep.elems.into_iter().collect();
        Self {
            tree: range_tree,
            active_by_key: sweep.active_by_key,
            active_count: sweep.active_count,
            unclosed_starts: sweep.unclosed_starts,
            detached: DetachedStarts::default(),
        }
    }

    /// Verify Level A, Level B, `unclosed_starts`, and `detached` invariants
    /// against an independent sweep of `tree`.
    #[cfg(debug_assertions)]
    pub(super) fn verify_against_tree(&self, tree: &impl EntityTree) {
        assert!(
            self.detached.is_empty() && self.detached.groups.is_empty(),
            "detached starts leaked outside apply_diff: {:?}",
            self.detached
        );

        let mut closed: FxHashSet<ID> = FxHashSet::default();
        tree.for_each_chunk(&mut |_, chunk| {
            if let RichtextStateChunk::Style {
                style,
                anchor_type: AnchorType::End,
            } = chunk
            {
                closed.insert(style.id());
            }
        });

        let expected = sweep_content_tree(tree, |id| !closed.contains(&id));
        assert_eq!(
            self.active_count, expected.active_count,
            "active_count mismatch"
        );
        assert_eq!(
            self.unclosed_starts, expected.unclosed_starts,
            "unclosed_starts mismatch"
        );
        assert_eq!(
            self.active_by_key, expected.active_by_key,
            "active_by_key mismatch"
        );

        let mut expected_runs: Vec<(Range<usize>, Styles)> = Vec::new();
        let mut idx = 0usize;
        for elem in expected.elems {
            let len = elem.len;
            if len > 0 && !elem.styles.is_empty() {
                let r = idx..idx + len;
                if let Some((last_r, last_s)) = expected_runs.last_mut() {
                    if last_r.end == r.start && *last_s == elem.styles {
                        last_r.end = r.end;
                        idx += len;
                        continue;
                    }
                }
                expected_runs.push((r, elem.styles));
            }
            idx += len;
        }

        let mut actual_runs: Vec<(Range<usize>, Styles)> = Vec::new();
        for (r, styles) in self.iter() {
            if let Some((last_r, last_s)) = actual_runs.last_mut() {
                if last_r.end == r.start && last_s == styles {
                    last_r.end = r.end;
                    continue;
                }
            }
            actual_runs.push((r, styles.clone()));
        }
        assert_eq!(
            actual_runs, expected_runs,
            "StyleRangeMap winning ranges mismatch"
        );

        #[cfg(test)]
        for (range, styles) in self.iter() {
            for (key, value) in styles.iter() {
                for (prio, active) in &self.active_by_key[key] {
                    let span = self.active_span(active, tree);
                    assert!(
                        value.may_cover(*prio)
                            || span.end <= range.start
                            || range.end <= span.start,
                        "{prio:?} covers {range:?} and is not kept beneath {value:?}"
                    );
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn assert_tree_has_no_styles(tree: &impl EntityTree) {
        tree.for_each_chunk(&mut |_, chunk| {
            assert!(
                !matches!(chunk, RichtextStateChunk::Style { .. }),
                "content tree contains style anchor without StyleRangeMap"
            );
        });
    }

    #[inline]
    pub(super) fn node_len(&self) -> usize {
        self.tree.node_len()
    }

    #[inline]
    pub(super) fn has_style_anchors(&self) -> bool {
        self.active_count > 0 || !self.unclosed_starts.is_empty()
    }

    #[inline]
    pub(super) fn record_start_anchor(&mut self, style: &StyleOp, leaf: LeafIndex) {
        self.unclosed_starts.insert(style.id(), leaf);
    }

    #[inline]
    pub(super) fn unclosed_start_leaf(&self, id: ID) -> Option<LeafIndex> {
        self.unclosed_starts.get(&id).copied()
    }

    #[inline]
    fn active_start_pos(&self, active: &ActiveStyle, tree: &impl EntityTree) -> usize {
        match active.start {
            StartAnchor::Leaf(leaf) => tree.entity_index_of_leaf(leaf),
            StartAnchor::Detached(gid) => self.detached.pos(gid),
        }
    }

    pub(super) fn annotate(
        &mut self,
        range: Range<usize>,
        style: Arc<StyleOp>,
        end_leaf: LeafIndex,
        mut yield_style: YieldStyle,
    ) {
        let key = style.get_style_key();
        let id = style.id();
        let start_leaf = self.unclosed_starts.remove(&id);
        debug_assert!(
            start_leaf.is_some(),
            "StyleRangeMap::annotate called without matching unclosed start anchor for {id:?}"
        );
        if let Some(start_leaf) = start_leaf {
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

        let range = range.unwrap();
        let active = self.active_by_key.get(&key);
        self.tree
            .update_and_merge(range.start.cursor..range.end.cursor, &mut |x| {
                match x.styles.get_mut(&key) {
                    Some(existing) => {
                        if let (Beneath::Few(few), Some(active)) = (&mut existing.beneath, active) {
                            if few.len() == Beneath::MAX {
                                few.retain(|prio| active.contains_key(prio));
                            }
                        }
                        existing.cover(&style);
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
        if !self.has_style() {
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
        if range.is_empty() || !self.has_style() {
            return false;
        }
        let mut found = false;
        self.walk_forward_from(range.start, |elem_range, styles| {
            if elem_range.end > range.start && styles.contains_key(key) {
                found = true;
                return false;
            }
            elem_range.end < range.end
        });
        found
    }

    /// Whether every position in the range already resolves `key` to `value`.
    pub(crate) fn range_has_key_value(
        &self,
        range: Range<usize>,
        key: &str,
        value: &loro_common::LoroValue,
    ) -> bool {
        if range.is_empty() || !self.has_style() {
            return false;
        }
        let mut all_match = true;
        self.walk_forward_from(range.start, |elem_range, styles| {
            if elem_range.end > range.start && !styles.has_key_value(key, value) {
                all_match = false;
                return false;
            }
            elem_range.end < range.end
        });
        all_match
    }

    fn find_highest_covering_below(
        &self,
        key: &StyleKey,
        upper_exclusive: StylePriority,
        shared: &Beneath,
        pos: usize,
        tree: &impl EntityTree,
    ) -> Option<Arc<StyleOp>> {
        let map = self.active_by_key.get(key)?;
        let covers = |active: &&ActiveStyle| {
            self.active_start_pos(active, tree) < pos
                && tree.entity_index_of_leaf(active.end_leaf) >= pos
        };
        let found = match shared {
            Beneath::Few(few) => few
                .iter()
                .filter(|prio| **prio < upper_exclusive)
                .filter_map(|prio| map.get(prio))
                .filter(covers)
                .max_by_key(|active| StylePriority::from(active.op.as_ref())),
            Beneath::Many => map
                .range(..upper_exclusive)
                .rev()
                .map(|(_, a)| a)
                .find(covers),
        };
        found.map(|active| active.op.clone())
    }

    fn compute_insert_styles(
        &self,
        pos: usize,
        left_styles: &Styles,
        right_styles: &Styles,
        tree: &impl EntityTree,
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
            let shared = val_a.shared(val_b);
            let (w_l, w_r) = if swapped {
                (&val_b.winner, &val_a.winner)
            } else {
                (&val_a.winner, &val_b.winner)
            };
            if Arc::ptr_eq(w_l, w_r) || w_l.as_ref() == w_r.as_ref() {
                let mut value = StyleValue::new(w_l.clone());
                value.beneath = shared;
                out.insert(key.clone(), value);
                continue;
            }
            let (smaller, covers) = if w_l.as_ref() > w_r.as_ref() {
                // w_l does not cover `pos`. Check whether w_r covers `pos - 1`.
                let covers = self
                    .active_by_key
                    .get(key)
                    .and_then(|m| m.get(&StylePriority::from(w_r.as_ref())))
                    .is_some_and(|active| match active.start {
                        StartAnchor::Leaf(start_leaf) => {
                            *right_leaf_cache.get_or_insert_with(|| tree.leaf_at_entity(pos))
                                != Some(start_leaf)
                        }
                        StartAnchor::Detached(gid) => self.detached.pos(gid) < pos,
                    });
                (w_r, covers)
            } else {
                // w_r > w_l: w_r does not cover `pos - 1`. Check whether w_l covers `pos`.
                let covers = self
                    .active_by_key
                    .get(key)
                    .and_then(|m| m.get(&StylePriority::from(w_l.as_ref())))
                    .is_some_and(|active| {
                        *left_leaf_cache.get_or_insert_with(|| tree.leaf_at_entity(pos - 1))
                            != Some(active.end_leaf)
                    });
                (w_l, covers)
            };
            let winner = if covers {
                Some(smaller.clone())
            } else {
                self.find_highest_covering_below(
                    key,
                    StylePriority::from(smaller.as_ref()),
                    &shared,
                    pos,
                    tree,
                )
            };
            if let Some(style_op) = winner {
                let mut value = StyleValue::new(style_op);
                value.beneath = shared;
                out.insert(key.clone(), value);
            }
        }
        Styles { styles: out }
    }

    fn grow_leaf_len(&mut self, leaf: LeafIndex, len: usize) -> &Styles {
        self.tree.update_leaf(leaf, |x| {
            x.len += len;
            (true, None, None)
        });
        &self.tree.get_elem(leaf).unwrap().styles
    }

    fn remove_active(&mut self, key: &StyleKey, prio: StylePriority) -> Option<ActiveStyle> {
        let map = self.active_by_key.get_mut(key)?;
        let active = map.remove(&prio)?;
        self.active_count -= 1;
        if map.is_empty() {
            self.active_by_key.remove(key);
        }
        Some(active)
    }

    /// Insert entities at `pos` with length `len`, computing the intersection
    /// of the covering style sets at `pos - 1` and `pos`.
    pub(super) fn insert_with_resolver(
        &mut self,
        pos: usize,
        len: usize,
        tree: &impl EntityTree,
    ) -> &Styles {
        if !self.has_style() {
            return &EMPTY_STYLES;
        }

        if pos == 0 {
            self.detached.shift_for_insert(0, len);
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
            self.detached.shift_for_insert(pos, len);
            return self.grow_leaf_len(left.leaf, len);
        }

        let styles = {
            let left_styles = &self.tree.get_elem(left.leaf).unwrap().styles;
            let right_styles = &self.tree.get_elem(right.leaf).unwrap().styles;
            self.compute_insert_styles(pos, left_styles, right_styles, tree)
        };
        self.detached.shift_for_insert(pos, len);

        if styles == self.tree.get_elem(left.leaf).unwrap().styles {
            return self.grow_leaf_len(left.leaf, len);
        }
        if styles == self.tree.get_elem(right.leaf).unwrap().styles {
            return self.grow_leaf_len(right.leaf, len);
        }

        let (target, _) = self.tree.insert_by_path(right, Elem { len, styles });
        &self.tree.get_elem(target.leaf).unwrap().styles
    }

    /// Return the intersection of style sets beside `index`.
    pub(super) fn get_styles_for_insert_with_resolver(
        &self,
        index: usize,
        tree: &impl EntityTree,
    ) -> StyleMeta {
        if index == 0 || !self.has_style() {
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
            let styles = self.compute_insert_styles(index, left_styles, right_styles, tree);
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

    /// Visit the elements from the one at entity index `pos` forward, each with
    /// its entity range, while `f` returns true.
    pub(crate) fn walk_forward_from(
        &self,
        pos: usize,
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
            start += elem.len;
            match self.tree.next_elem(cursor) {
                Some(c) => cursor = c,
                None => return,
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
        tree: &impl EntityTree,
    ) {
        let mut next_uncovered = Vec::new();
        for active in iter {
            if uncovered.is_empty() {
                break;
            }
            let lo = uncovered.first().unwrap().start;
            let hi = uncovered.last().unwrap().end;
            let s_start = self.active_start_pos(active, tree);
            if s_start >= hi {
                continue;
            }
            let s_end_excl = tree.entity_index_of_leaf(active.end_leaf) + 1;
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
        tree: &impl EntityTree,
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
        let mut patches: Vec<(Range<usize>, Option<Arc<StyleOp>>)> = Vec::new();
        let mut cur_pos = range.start;
        for slice in self.iter_range(range.clone()) {
            let seg_len = slice.end.unwrap_or(slice.elem.len) - slice.start.unwrap_or(0);
            if seg_len == 0 {
                continue;
            }
            let seg_end = cur_pos + seg_len;
            let removed = slice
                .elem
                .styles
                .get(key)
                .filter(|v| removed_prios.contains(&StylePriority::from(v.winner.as_ref())));
            if let Some(candidates) = removed.and_then(|v| v.candidates(&self.active_by_key[key])) {
                let segment = cur_pos..seg_end;
                let mut gaps = vec![segment];
                self.fill_gaps_from_iter(&mut gaps, &mut patches, candidates.into_iter(), tree);
                patches.extend(gaps.into_iter().map(|gap| (gap, None)));
            } else if removed.is_some() {
                match uncovered.last_mut() {
                    Some(last) if last.end == cur_pos => last.end = seg_end,
                    _ => uncovered.push(cur_pos..seg_end),
                }
            }
            cur_pos = seg_end;
        }

        if uncovered.is_empty() && patches.is_empty() {
            return;
        }

        let gap_lo = uncovered.first().map_or(0, |gap| gap.start);
        let gap_hi = uncovered.last().map_or(0, |gap| gap.end);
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

        if let Some(surviving) = self
            .active_by_key
            .get(key)
            .filter(|_| !uncovered.is_empty())
        {
            if !left_has_key && self.detached.is_empty() && (gap_hi - gap_lo) < surviving.len() {
                let mut candidates = Vec::new();
                tree.visit_start_anchors_in_range(gap_lo..gap_hi, key, &mut |op| {
                    candidates.push(StylePriority::from(op));
                });
                loro_common::compact_sort::sort_unstable_by(&mut candidates, |a, b| b.cmp(a));
                self.fill_gaps_from_iter(
                    &mut uncovered,
                    &mut patches,
                    candidates.iter().filter_map(|p| surviving.get(p)),
                    tree,
                );
            } else {
                self.fill_gaps_from_iter(
                    &mut uncovered,
                    &mut patches,
                    surviving.values().rev(),
                    tree,
                );
            }
        }
        for gap in uncovered {
            patches.push((gap, None));
        }
        for (patch_range, new_winner) in in_order(patches) {
            let r = self.tree.range::<LengthFinder>(patch_range).unwrap();
            self.tree
                .update_and_merge(r.start.cursor..r.end.cursor, &mut |elem| {
                    match &new_winner {
                        Some(w) => {
                            if let Some(value) = elem.styles.get_mut(key) {
                                value.winner = w.clone();
                            }
                        }
                        None => {
                            elem.styles.remove(key);
                        }
                    }
                    None
                });
        }
    }

    fn delete(&mut self, range: Range<usize>) {
        if !self.has_style() || range.is_empty() {
            return;
        }
        self.detached.adjust_for_delete(range.start, range.end);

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

    /// Delete `range` from Level A and reconcile all style anchors drained from
    /// that range against Level B in one atomic step.
    ///
    /// Must be called **after** the content B-tree has drained `range`, so both
    /// trees share exact post-drain entity coordinates.
    pub(super) fn apply_drain(
        &mut self,
        range: Range<usize>,
        drained_starts: &[Arc<StyleOp>],
        drained_ends: &[Arc<StyleOp>],
        tree: &impl EntityTree,
    ) -> Option<Range<usize>> {
        let pos = range.start;
        self.delete(range);
        if drained_starts.is_empty() && drained_ends.is_empty() {
            return None;
        }

        let mut both_drained: FxHashSet<ID> = FxHashSet::default();
        if !drained_starts.is_empty() && !drained_ends.is_empty() {
            for op in drained_ends {
                both_drained.insert(op.id());
            }
        }

        let mut newly_detached_gid: Option<DetachedGroupId> = None;
        for op in drained_starts {
            let id = op.id();
            let key = op.get_style_key();
            let prio = StylePriority::from(op.as_ref());
            if both_drained.contains(&id) {
                self.remove_active(&key, prio);
                continue;
            }
            if let Some(active) = self
                .active_by_key
                .get_mut(&key)
                .and_then(|m| m.get_mut(&prio))
            {
                let gid = *newly_detached_gid.get_or_insert_with(|| self.detached.alloc_group(pos));
                active.start = StartAnchor::Detached(gid);
                self.detached.add_member(gid);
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
            let Some(active) = self.remove_active(&key, prio) else {
                // Already removed via `both_drained`.
                continue;
            };

            let start_pos = match active.start {
                StartAnchor::Leaf(start_leaf) => {
                    // End anchor removed while Start survives (loro-dev/loro#1165).
                    self.unclosed_starts.insert(id, start_leaf);
                    tree.entity_index_of_leaf(start_leaf)
                }
                StartAnchor::Detached(gid) => self.detached.release_member(gid),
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

        if self.active_count == 0 {
            self.reset_to_empty();
            return if any_end_affecting_before_pos {
                Some(overall_min_start..pos)
            } else {
                None
            };
        }

        for (key, (min_start, removed_prios)) in removed_by_key {
            self.recompute_key_after_removal(&key, min_start..pos, &removed_prios, tree);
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
        tree: &impl EntityTree,
    ) -> Vec<(Range<usize>, Option<Arc<StyleOp>>)> {
        if range.is_empty() {
            return Vec::new();
        }
        let mut uncovered: Vec<Range<usize>> = Vec::new();
        let mut patches = Vec::new();
        let Some(map) = self.active_by_key.get(key) else {
            return vec![(range, None)];
        };
        let mut cur_pos = range.start;
        for slice in self.iter_range(range) {
            let seg_len = slice.end.unwrap_or(slice.elem.len) - slice.start.unwrap_or(0);
            if seg_len == 0 {
                continue;
            }
            let segment = cur_pos..cur_pos + seg_len;
            cur_pos = segment.end;
            let candidates = match slice.elem.styles.get(key) {
                Some(value) => value.candidates(map),
                None => Some(Vec::new()),
            };
            if let Some(candidates) = candidates {
                let mut gaps = vec![segment];
                self.fill_gaps_from_iter(
                    &mut gaps,
                    &mut patches,
                    candidates.into_iter().filter(|a| !exclude(&a.op)),
                    tree,
                );
                patches.extend(gaps.into_iter().map(|gap| (gap, None)));
            } else {
                match uncovered.last_mut() {
                    Some(last) if last.end == segment.start => last.end = segment.end,
                    _ => uncovered.push(segment),
                }
            }
        }
        if !uncovered.is_empty() {
            self.fill_gaps_from_iter(
                &mut uncovered,
                &mut patches,
                map.values().rev().filter(|a| !exclude(&a.op)),
                tree,
            );
        }
        for gap in uncovered {
            patches.push((gap, None));
        }
        in_order(patches)
    }

    /// Entity ranges `[start, end + 1)` of all active styles matching `pred`.
    pub(super) fn active_ranges_matching(
        &self,
        pred: &dyn Fn(&StyleOp) -> bool,
        tree: &impl EntityTree,
    ) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        for map in self.active_by_key.values() {
            for active in map.values() {
                if pred(&active.op) {
                    let start = self.active_start_pos(active, tree);
                    let end = tree.entity_index_of_leaf(active.end_leaf) + 1;
                    if start < end {
                        out.push(start..end);
                    }
                }
            }
        }
        out
    }

    fn active_span(&self, active: &ActiveStyle, tree: &impl EntityTree) -> Range<usize> {
        let start = self.active_start_pos(active, tree);
        let end = tree.entity_index_of_leaf(active.end_leaf) + 1;
        start..end
    }

    /// Active entity range `[start, end + 1)` and expand flags for the style op
    /// identified by `(key, op_id)`, if it is still active.
    pub(super) fn active_style_span(
        &self,
        key: &StyleKey,
        op_id: loro_common::IdLp,
        tree: &impl EntityTree,
    ) -> Option<(Range<usize>, crate::container::richtext::TextStyleInfoFlag)> {
        let prio = StylePriority {
            lamport: op_id.lamport,
            peer: op_id.peer,
        };
        let active = self.active_by_key.get(key)?.get(&prio)?;
        Some((self.active_span(active, tree), active.op.info))
    }

    /// Whether any active style op of `peer` for `key` with lamport in
    /// `[first_lamport, last_lamport]` has an entity anchor span overlapping
    /// `target_span`. Because CRDT anchor order is monotonic, two disjoint
    /// spans can never share any future concurrent insert.
    pub(super) fn has_active_style_overlapping(
        &self,
        key: &StyleKey,
        peer: PeerID,
        first_lamport: Lamport,
        last_lamport: Lamport,
        target_span: Range<usize>,
        tree: &impl EntityTree,
    ) -> bool {
        if target_span.is_empty() || first_lamport > last_lamport {
            return false;
        }
        let Some(map) = self.active_by_key.get(key) else {
            return false;
        };
        let lo = StylePriority {
            lamport: first_lamport,
            peer,
        };
        let hi = StylePriority {
            lamport: last_lamport,
            peer,
        };
        for (_, active) in map.range(lo..=hi) {
            if active.op.peer != peer {
                continue;
            }
            let span = self.active_span(active, tree);
            if span.start < target_span.end && target_span.start < span.end {
                return true;
            }
        }
        false
    }

    #[inline]
    pub(crate) fn has_style(&self) -> bool {
        self.active_count > 0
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
        self.len += rhs.len;
        self.styles.absorb_beneath(&rhs.styles);
    }

    fn merge_left(&mut self, left: &Self) {
        self.len += left.len;
        self.styles.absorb_beneath(&left.styles);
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
            self.styles.absorb_beneath(&elem.styles);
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

impl_additive_btree!(
    RangeNumMapTrait,
    elem: Elem,
    cache: isize,
    get_elem_cache: |elem| elem.len as isize,
    use_length_finder: |cache| *cache as usize,
);

#[cfg(test)]
mod test {
    use append_only_bytes::BytesSlice;
    use loro_common::{IdFull, PeerID};

    use crate::{
        change::Lamport,
        container::richtext::{RichtextState, TextStyleInfoFlag},
        cursor::PosType,
    };

    use super::*;

    fn new_style(n: i32, key: &str, value: bool) -> Arc<StyleOp> {
        Arc::new(StyleOp {
            lamport: n as Lamport,
            peer: n as PeerID,
            cnt: n,
            key: key.into(),
            info: TextStyleInfoFlag::default(),
            value: loro_common::LoroValue::Bool(value),
        })
    }

    #[test]
    fn test_basic_insert_and_delete_with_real_tree() {
        let mut state = RichtextState::default();
        state.insert_at_entity_index(
            0,
            BytesSlice::from_bytes(b"0123456789"),
            IdFull::new(1, 0, 0),
        );
        state.mark_with_entity_index(1..8, new_style(1, "bold", true));
        state.check_consistency_between_content_and_style_ranges();

        // Insert before start anchor (entity 0) shifts mark right by 1.
        state.insert_at_entity_index(0, BytesSlice::from_bytes(b"a"), IdFull::new(1, 10, 10));
        state.check_consistency_between_content_and_style_ranges();

        // Insert after end anchor stays unstyled.
        state.insert_at_entity_index(12, BytesSlice::from_bytes(b"b"), IdFull::new(1, 11, 11));
        state.check_consistency_between_content_and_style_ranges();

        // Insert inside mark inherits style.
        state.insert_at_entity_index(5, BytesSlice::from_bytes(b"c"), IdFull::new(1, 12, 12));
        state.check_consistency_between_content_and_style_ranges();

        // Delete spans inside and across anchors.
        state.drain_by_entity_index(0, 2, None);
        state.check_consistency_between_content_and_style_ranges();
        state.drain_by_entity_index(2, 2, None);
        state.check_consistency_between_content_and_style_ranges();
        state.drain_by_entity_index(6, 2, None);
        state.check_consistency_between_content_and_style_ranges();
    }

    #[test]
    fn insert_between_deeply_nested_styles_finds_the_highest_shared_one() {
        for depth in [2, Beneath::MAX, Beneath::MAX + 1, 3 * Beneath::MAX] {
            let mut state = RichtextState::default();
            state.insert_at_entity_index(0, BytesSlice::from_bytes(b"ab"), IdFull::new(1, 0, 0));
            for n in 1..=depth as i32 {
                let len = state.len_entity();
                state.mark_with_entity_index(0..len, new_style(10 * n, "bold", n % 2 == 0));
            }
            // Two later styles, one on each side of the insertion.
            let a = state.len_entity() / 2 - 1;
            state.mark_with_entity_index(a..a + 1, new_style(1_000, "bold", true));
            let b = a + 3;
            state.mark_with_entity_index(b..b + 1, new_style(2_000, "bold", true));

            state.insert_at_entity_index(b, BytesSlice::from_bytes(b"x"), IdFull::new(3, 0, 0));
            state.check_consistency_between_content_and_style_ranges();
            let (_, styles) =
                state.get_entity_range_and_text_styles_at_range(1..2, PosType::Unicode);
            let styles = styles.unwrap();
            let winner = styles[&StyleKey::Key("bold".into())].winner();
            assert_eq!(winner.lamport, 10 * depth as u32, "depth {depth}");
        }
    }

    #[test]
    fn randomized_marks_inserts_deletes_and_detached_drains_match_oracle() {
        use loro_common::LoroValue;

        struct Rng(u64);
        impl Rng {
            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn gen_range(&mut self, upper: usize) -> usize {
                (self.next_u64() as usize) % upper
            }
        }

        let mut rng = Rng(0x5EED_CAFE_1234_5678);
        let mut state = RichtextState::default();
        let keys = ["bold", "italic", "color"];
        let mut next_cnt: i32 = 1;
        let mut peer_lamport = [0u32; 4];

        for step in 0..320 {
            let len = state.len_entity();
            let op = if len < 6 { 0 } else { rng.gen_range(10) };
            match op {
                0..=3 => {
                    // Insert text at any entity boundary (including adjacent to style anchors).
                    let pos = rng.gen_range(len + 1);
                    let text_len = 1 + rng.gen_range(6);
                    let s: String = (0..text_len)
                        .map(|_| (b'a' + (rng.gen_range(26) as u8)) as char)
                        .collect();
                    let cnt = next_cnt;
                    next_cnt += text_len as i32 + 1;
                    state.insert_at_entity_index(
                        pos,
                        BytesSlice::from_bytes(s.as_bytes()),
                        IdFull::new(1, cnt, cnt as u32),
                    );
                }
                4..=6 => {
                    // Overlapping mark / unmark across keys, equal-lamport tie-breaks across
                    // distinct peers, and Null. Each peer's lamport is strictly monotonic.
                    let a = rng.gen_range(len);
                    let b = rng.gen_range(len) + 1;
                    let (start, end) = if a < b { (a, b) } else { (b - 1, a + 1) };
                    let key = keys[rng.gen_range(keys.len())];
                    let peer_idx = rng.gen_range(peer_lamport.len());
                    let peer = (1 + peer_idx) as PeerID;
                    // Occasionally catch up to another peer's lamport to test peer tie-breaking.
                    let max_lp = *peer_lamport.iter().max().unwrap();
                    let lamport = if peer_lamport[peer_idx] < max_lp && rng.gen_range(2) == 0 {
                        max_lp
                    } else {
                        peer_lamport[peer_idx] + 2
                    };
                    peer_lamport[peer_idx] = lamport;
                    let cnt = next_cnt;
                    next_cnt += 2;
                    let value = match rng.gen_range(4) {
                        0 => LoroValue::Bool(true),
                        1 => LoroValue::Bool(false),
                        2 => LoroValue::String("red".into()),
                        _ => LoroValue::Null,
                    };
                    let style = Arc::new(StyleOp {
                        lamport,
                        peer,
                        cnt,
                        key: key.into(),
                        info: TextStyleInfoFlag::default(),
                        value,
                    });
                    state.mark_with_entity_index(start..end, style);
                }
                7..=8 => {
                    // Drain a range; if any Start anchors were drained without their matching
                    // End, finish draining their End anchors (mirroring an atomic apply_diff)
                    // after an optional intervening text edit to exercise DetachedStarts shifting.
                    let start = rng.gen_range(len);
                    let max_del = (len - start).clamp(1, 8);
                    let del_len = 1 + rng.gen_range(max_del);
                    let mut orphan_starts: FxHashSet<ID> = FxHashSet::default();
                    let mut closed_ids: FxHashSet<ID> = FxHashSet::default();
                    state.drain_by_entity_index(
                        start,
                        del_len,
                        Some(&mut |chunk| match chunk {
                            RichtextStateChunk::Style {
                                style,
                                anchor_type: AnchorType::Start,
                            } => {
                                orphan_starts.insert(style.id());
                            }
                            RichtextStateChunk::Style {
                                style,
                                anchor_type: AnchorType::End,
                            } => {
                                closed_ids.insert(style.id());
                            }
                            _ => {}
                        }),
                    );
                    orphan_starts.retain(|id| !closed_ids.contains(id));

                    if !orphan_starts.is_empty() {
                        // Exercise DetachedStarts position adjustment on insert before closing.
                        let cur_len = state.len_entity();
                        let ins_pos = rng.gen_range(cur_len + 1);
                        let cnt = next_cnt;
                        next_cnt += 2;
                        state.insert_at_entity_index(
                            ins_pos,
                            BytesSlice::from_bytes(b"Z"),
                            IdFull::new(9, cnt, cnt as u32),
                        );

                        // Drain the matching End anchors so detached starts are released.
                        for id in orphan_starts {
                            let mut pos = 0usize;
                            let mut end_pos = None;
                            for chunk in state.iter_chunk() {
                                if let RichtextStateChunk::Style {
                                    style,
                                    anchor_type: AnchorType::End,
                                } = chunk
                                {
                                    if style.id() == id {
                                        end_pos = Some(pos);
                                        break;
                                    }
                                }
                                pos += chunk.rle_len();
                            }
                            if let Some(ep) = end_pos {
                                state.drain_by_entity_index(ep, 1, None);
                            }
                        }
                    }
                }
                _ => {
                    // Drain an End anchor only (leaving Start in `unclosed_starts`), then verify.
                    let mut pos = 0usize;
                    let mut end_pos = None;
                    for chunk in state.iter_chunk() {
                        if matches!(
                            chunk,
                            RichtextStateChunk::Style {
                                anchor_type: AnchorType::End,
                                ..
                            }
                        ) {
                            end_pos = Some(pos);
                            break;
                        }
                        pos += chunk.rle_len();
                    }
                    if let Some(ep) = end_pos {
                        state.drain_by_entity_index(ep, 1, None);
                    }
                }
            }

            // Checks Level A, Level B (`active_by_key`, `active_count`), `unclosed_starts`,
            // and `detached` against an independent full-tree sweep.
            state.check_consistency_between_content_and_style_ranges();

            // Periodically verify `undo_style_overrides` (which runs its own debug assertion
            // comparing windowed vs full-walk style resolution).
            if step % 16 == 0 && state.len_entity() > 0 {
                let target_peer = (1 + rng.gen_range(4)) as PeerID;
                let _ = state.undo_style_overrides(
                    |op| op.peer == target_peer,
                    |op| op.peer == target_peer,
                    &[],
                    true,
                );
            }
        }
    }

    #[test]
    fn range_contains_key_excludes_adjacent_left_span() {
        use crate::container::richtext::{RichtextState, TextStyleInfoFlag};
        use append_only_bytes::BytesSlice;
        use loro_common::{IdFull, LoroValue};

        let mut state = RichtextState::default();
        state.insert_at_entity_index(0, BytesSlice::from_bytes(b"abcde"), IdFull::new(1, 0, 0));
        let style = Arc::new(StyleOp {
            lamport: 10,
            peer: 1,
            cnt: 10,
            key: "bold".into(),
            info: TextStyleInfoFlag::default(),
            value: LoroValue::Bool(true),
        });
        state.mark_with_entity_index(0..3, style);
        let bold = StyleKey::Key("bold".into());
        // Start anchor is at entity 0, "abc" at [1, 4), End anchor at 4, "de" at [5, 7).
        assert!(state.range_has_style_key(1..2, &bold));
        assert!(state.range_has_style_key(3..6, &bold));
        assert!(!state.range_has_style_key(5..7, &bold));
    }
}
