use generic_btree::rle::{HasLength, Sliceable as _};
use loro_common::{FxHashMap, FxHashSet};
use loro_common::{InternalString, LoroResult, LoroValue, ID};
use loro_delta::{DeltaRope, DeltaRopeBuilder};
use smallvec::SmallVec;
use std::sync::{Arc, Weak};

use crate::{
    container::{
        idx::ContainerIdx,
        list::list_op,
        richtext::{
            richtext_state::{DrainInfo, IterRangeItem, RichtextStateChunk},
            AnchorType, RichtextState as InnerState, StyleOp,
        },
    },
    delta::{StyleMeta, StyleMetaItem},
    event::{Diff, InternalDiff, TextDiff},
    op::{Op, RawOp},
    utils::string_slice::StringSlice,
    LoroDocInner,
};

use super::{ApplyLocalOpReturn, ContainerState, DiffApplyContext};

#[cfg(test)]
thread_local! {
    static SNAPSHOT_SCALAR_SCAN_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn snapshot_scalar_count(s: &str) -> usize {
    #[cfg(test)]
    SNAPSHOT_SCALAR_SCAN_BYTES.with(|count| count.set(count.get() + s.len()));
    s.chars().count()
}

use crate::container::richtext::packed::PackedText;
use crate::container::richtext::richtext_state::{EntityRanges, PosType};

/// Style operations materialize the regular rich-text tree. Keep exact
/// operation IDs and all position units across this transition.
#[derive(Debug, Clone)]
enum TextStorage {
    Loader(RichtextStateLoader),
    Packed(Box<PackedText>),
    Rich(InnerState),
}

impl TextStorage {
    fn get_mut(&mut self) -> &mut InnerState {
        let dst = match self {
            Self::Rich(d) => return d,
            Self::Loader(s) => InnerState::from(std::mem::take(s)),
            Self::Packed(p) => InnerState::from_chunks(p.chunks()),
        };
        *self = Self::Rich(dst);
        let Self::Rich(dst) = self else {
            unreachable!()
        };
        dst
    }
}
#[derive(Debug, Clone)]
pub struct RichtextState {
    idx: ContainerIdx,
    state: TextStorage,
    /// This is used to indicate whether the richtext state is changed, so the downstream has an easy way to cache
    /// NOTE: We need to ensure the invariance that the version id is always increased when the richtext state is changed
    version_id: usize,
}

struct Pos {
    entity_index: usize,
    event_index: usize,
}

impl RichtextState {
    #[inline]
    pub fn new(idx: ContainerIdx) -> Self {
        Self {
            idx,
            state: TextStorage::Loader(Default::default()),
            version_id: 0,
        }
    }

    #[inline]
    fn update_version(&mut self) {
        self.version_id = self.version_id.wrapping_add(1);
    }

    /// Get the version id of the richtext
    ///
    /// This can be used to detect whether the richtext is changed
    #[inline]
    pub fn get_version_id(&self) -> usize {
        self.version_id
    }

    #[inline(always)]
    pub(crate) fn is_loaded(&self) -> bool {
        !matches!(self.state, TextStorage::Loader(_))
    }

    /// Get the text content of the richtext
    ///
    /// This uses `mut` because we may need to build the state from snapshot
    #[inline]
    pub fn to_string_mut(&mut self) -> String {
        match &self.state {
            TextStorage::Loader(loader) => loader.to_plain_string(),
            TextStorage::Packed(p) => p.plain_string(),
            TextStorage::Rich(d) => d.to_string(),
        }
    }

    #[allow(unused)]
    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        match &self.state {
            TextStorage::Loader(s) => s.elements.is_empty(),
            TextStorage::Rich(d) => d.is_empty(),
            TextStorage::Packed(p) => p.len(PosType::Entity) == 0,
        }
    }

    pub(crate) fn iter_raw(&self, callback: &mut dyn FnMut(&RichtextStateChunk)) {
        match &self.state {
            TextStorage::Loader(s) => s.elements.iter().for_each(callback),
            TextStorage::Rich(s) => s.iter_chunk().for_each(callback),
            TextStorage::Packed(p) => {
                for c in p.chunks() {
                    callback(&c);
                }
            }
        }
    }

    fn find_style_start_pos(&mut self, style: &Arc<StyleOp>) -> Pos {
        if let Some((entity_index, event_index)) = self
            .state
            .get_mut()
            .unclosed_start_entity_and_event_index(style.id())
        {
            return Pos {
                entity_index,
                event_index,
            };
        }
        let mut pos = Pos {
            entity_index: 0,
            event_index: 0,
        };

        for c in self.state.get_mut().iter_chunk() {
            match c {
                RichtextStateChunk::Style {
                    style: s,
                    anchor_type: AnchorType::Start,
                } if style == s => {
                    break;
                }
                RichtextStateChunk::Text(t) => {
                    pos.entity_index += t.unicode_len() as usize;
                    pos.event_index += t.event_len() as usize;
                }
                RichtextStateChunk::Style { .. } => {
                    pos.entity_index += 1;
                }
            }
        }
        pos
    }

    fn get_style_start(
        &mut self,
        style_starts: &mut FxHashMap<Arc<StyleOp>, Pos>,
        style: &Arc<StyleOp>,
    ) -> Pos {
        self.update_version();
        match style_starts.remove(style) {
            Some(x) => x,
            None => self.find_style_start_pos(style),
        }
    }

    pub fn get_index_of_id(&self, id: ID) -> Option<usize> {
        let mut iter = match &self.state {
            TextStorage::Packed(p) => return p.id_position(id, false),
            TextStorage::Loader(s) => either::Either::Left(s.elements.iter()),
            TextStorage::Rich(s) => either::Either::Right(s.iter_chunk()),
        };
        let mut index = 0;
        for elem in &mut iter {
            let span = elem.get_id_span();
            if span.contains(id) {
                return Some(index + (id.counter - span.counter.start) as usize);
            }

            index += elem.rle_len();
        }

        None
    }

    pub fn get_text_index_of_id(&self, id: ID, use_event_index: bool) -> Option<usize> {
        let mut iter = match &self.state {
            TextStorage::Packed(p) => return p.id_position(id, use_event_index),
            TextStorage::Loader(s) => either::Either::Left(s.elements.iter()),
            TextStorage::Rich(s) => either::Either::Right(s.iter_chunk()),
        };
        let mut index = 0;
        for elem in &mut iter {
            let span = elem.get_id_span();
            if span.contains(id) {
                match elem {
                    RichtextStateChunk::Text(t) => {
                        if use_event_index {
                            let event_offset = t.convert_unicode_offset_to_event_offset(
                                (id.counter - span.counter.start) as usize,
                            );
                            return Some(index + event_offset);
                        } else {
                            return Some(index + (id.counter - span.counter.start) as usize);
                        }
                    }
                    RichtextStateChunk::Style { .. } => {
                        return Some(index);
                    }
                }
            }

            index += match elem {
                RichtextStateChunk::Text(t) => {
                    if use_event_index {
                        t.event_len() as usize
                    } else {
                        t.unicode_len() as usize
                    }
                }
                RichtextStateChunk::Style { .. } => 0,
            };
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use crate::{container::richtext::StyleKey, cursor::PosType, handler::HandlerTrait, LoroDoc};

    #[test]
    fn has_style_key_in_entity_range_basic() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "abcdef", PosType::Unicode).unwrap();
        text.mark(1, 3, "bold", true.into(), PosType::Unicode)
            .unwrap();

        let bold_key = StyleKey::Key("bold".into());
        let has_style = text
            .with_state(|state| {
                let st = state.as_richtext_state_mut().unwrap().inner_mut();
                let (entity_range, _) =
                    st.get_entity_range_and_text_styles_at_range(1..3, PosType::Unicode);
                Ok(st.range_has_style_key(entity_range, &bold_key))
            })
            .unwrap();
        assert!(has_style);

        let missing = text
            .with_state(|state| {
                let st = state.as_richtext_state_mut().unwrap().inner_mut();
                let (entity_range, _) =
                    st.get_entity_range_and_text_styles_at_range(4..5, PosType::Unicode);
                Ok(st.range_has_style_key(entity_range, &bold_key))
            })
            .unwrap();
        assert!(!missing);
    }

    #[test]
    fn has_style_key_in_entity_range_spans_elements() {
        let loro = LoroDoc::new_auto_commit();
        let text = loro.get_text("text");
        text.insert(0, "abcdefgh", PosType::Unicode).unwrap();
        text.mark(0, 2, "bold", true.into(), PosType::Unicode)
            .unwrap();
        text.mark(3, 5, "bold", true.into(), PosType::Unicode)
            .unwrap();

        let bold_key = StyleKey::Key("bold".into());

        let has_style_across_segments = text
            .with_state(|state| {
                let st = state.as_richtext_state_mut().unwrap().inner_mut();
                let (entity_range, _) =
                    st.get_entity_range_and_text_styles_at_range(0..5, PosType::Unicode);
                Ok(st.range_has_style_key(entity_range, &bold_key))
            })
            .unwrap();
        assert!(has_style_across_segments);

        let gap_has_style = text
            .with_state(|state| {
                let st = state.as_richtext_state_mut().unwrap().inner_mut();
                let (entity_range, _) =
                    st.get_entity_range_and_text_styles_at_range(6..7, PosType::Unicode);
                Ok(st.range_has_style_key(entity_range, &bold_key))
            })
            .unwrap();
        assert!(!gap_has_style);
    }

    #[test]
    fn unclosed_style_start_survives_choppy_plain_text_apply_diff() {
        use std::sync::{Arc, Weak};

        use append_only_bytes::BytesSlice;
        use loro_common::{ContainerType, IdFull, LoroValue};
        use loro_delta::DeltaRope;

        use crate::{
            container::{
                idx::ContainerIdx,
                richtext::{
                    richtext_state::RichtextStateChunk, AnchorType, StyleOp, TextStyleInfoFlag,
                },
            },
            diff_calc::DiffMode,
            event::InternalDiff,
            handler::TextDelta,
            state::{ContainerState, DiffApplyContext, RichtextState},
        };

        let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
        let mut state = RichtextState::new(idx);
        let doc = Weak::new();
        let ctx = || DiffApplyContext {
            mode: DiffMode::Checkout,
            doc: &doc,
        };

        let style = Arc::new(StyleOp {
            lamport: 0,
            peer: 1,
            cnt: 0,
            key: "bold".into(),
            value: LoroValue::Bool(true),
            info: TextStyleInfoFlag::default(),
        });

        // Seed state with one unclosed `StyleStart` followed by 128 distinct text leaves
        // (non-contiguous counters keep leaves unmerged so `content_node_len()` is large
        // enough to satisfy `should_fast_apply`'s cost model).
        let mut seed: DeltaRope<RichtextStateChunk, ()> = DeltaRope::new();
        seed.push_insert(
            RichtextStateChunk::Style {
                style: style.clone(),
                anchor_type: AnchorType::Start,
            },
            (),
        );
        for i in 0..128i32 {
            seed.push_insert(
                RichtextStateChunk::new_text(
                    BytesSlice::from_bytes(b"abcd"),
                    IdFull::new(2, i * 10, (i * 10) as u32),
                ),
                (),
            );
        }
        state
            .apply_diff(InternalDiff::RichtextRaw(seed), ctx())
            .unwrap();
        assert!(state.has_styles());
        assert!(state.inner_mut().content_node_len() >= 64);

        // Apply a choppy plain-text delta (512 edit actions, avg span 1) that would trigger
        // `should_fast_apply` if it only checked `has_style()` instead of `has_style_anchors()`.
        let mut choppy: DeltaRope<RichtextStateChunk, ()> = DeltaRope::new();
        choppy.push_retain(1, ());
        for i in 0..512i32 {
            choppy.push_retain(1, ());
            choppy.push_insert(
                RichtextStateChunk::new_text(
                    BytesSlice::from_bytes(b"x"),
                    IdFull::new(3, i * 2, (i * 2) as u32),
                ),
                (),
            );
        }
        state
            .apply_diff(InternalDiff::RichtextRaw(choppy), ctx())
            .unwrap();
        state
            .inner_mut()
            .check_consistency_between_content_and_style_ranges();

        // Now close the style anchor at the end; `unclosed_starts` must still hold its leaf.
        let end_entity = state.len_entity();
        let mut close: DeltaRope<RichtextStateChunk, ()> = DeltaRope::new();
        close.push_retain(end_entity, ());
        close.push_insert(
            RichtextStateChunk::Style {
                style,
                anchor_type: AnchorType::End,
            },
            (),
        );
        state
            .apply_diff(InternalDiff::RichtextRaw(close), ctx())
            .unwrap();
        state
            .inner_mut()
            .check_consistency_between_content_and_style_ranges();

        let delta = state.inner_mut().to_text_delta();
        assert_eq!(delta.len(), 1);
        match &delta[0] {
            TextDelta::Insert { insert, attributes } => {
                assert_eq!(insert.len(), 128 * 4 + 512);
                let attrs = attributes.as_ref().expect("closed style must apply");
                assert_eq!(attrs.get("bold"), Some(&LoroValue::Bool(true)));
            }
            other => panic!("unexpected delta: {other:?}"),
        }
    }
}

impl RichtextState {
    fn try_apply_packed(
        &mut self,
        richtext: &DeltaRope<RichtextStateChunk, ()>,
        mut out: Option<&mut TextDiff>,
    ) -> bool {
        let Some(p) = self.try_packed() else {
            return false;
        };
        // Do not change text until all insertions can use the compact tree.
        if !richtext.iter().all(|item| match item {
            loro_delta::DeltaItem::Retain { .. } => true,
            loro_delta::DeltaItem::Replace { value, .. } => match value {
                RichtextStateChunk::Text(t) => t.unicode_len() == 0 || p.register(t.id_full()),
                _ => false,
            },
        }) {
            return false;
        }

        let (mut at, mut event) = (0, 0);
        for e in richtext.iter() {
            match e {
                loro_delta::DeltaItem::Retain { len, .. } => at += len,
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    let RichtextStateChunk::Text(t) = value else {
                        unreachable!()
                    };
                    let n = t.unicode_len() as usize;
                    if let Some(ans) = out.as_deref_mut() {
                        if n == 0 && *delete == 0 {
                            continue;
                        }
                        let start = p.entity_index_to_event_index(at);
                        if start > event {
                            ans.push_retain(start - event, Default::default());
                        }
                        if *delete != 0 {
                            ans.push_delete(p.entity_index_to_event_index(at + delete) - start);
                        }
                        if n > 0 {
                            ans.push_insert(
                                StringSlice::from(t.bytes().clone()),
                                Default::default(),
                            );
                        }
                        event = start + t.event_len() as usize;
                    }
                    if *delete != 0 {
                        p.delete(at, *delete);
                    }
                    if n > 0 {
                        assert!(p.insert(at, t.as_str(), n, t.id_full()));
                        at += n;
                    }
                }
            }
        }
        true
    }

    fn apply_delta_incremental(
        &mut self,
        richtext: &DeltaRope<RichtextStateChunk, ()>,
        mut event_out: Option<&mut TextDiff>,
    ) {
        let mut style_delta: TextDiff = TextDiff::new();
        let mut style_starts: FxHashMap<Arc<StyleOp>, Pos> = FxHashMap::default();
        let mut entity_index = 0;
        let mut event_index = 0;
        for span in richtext.iter() {
            match span {
                loro_delta::DeltaItem::Retain { len, .. } => {
                    entity_index += len;
                }
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if *delete > 0 {
                        if let Some(ans) = event_out.as_deref_mut() {
                            let mut deleted_style_keys: FxHashSet<InternalString> =
                                FxHashSet::default();
                            let DrainInfo {
                                start_event_index: start,
                                end_event_index: end,
                                affected_style_range,
                            } = self.state.get_mut().drain_by_entity_index(
                                entity_index,
                                *delete,
                                Some(&mut |c| {
                                    if let RichtextStateChunk::Style { style, .. } = c {
                                        deleted_style_keys.insert(style.key.clone());
                                    }
                                }),
                            );

                            if start > event_index {
                                ans.push_retain(start - event_index, Default::default());
                                event_index = start;
                            }

                            if let Some((entity_range, event_range)) = affected_style_range {
                                let mut delta: TextDiff = DeltaRopeBuilder::new()
                                    .retain(event_range.start, Default::default())
                                    .build();
                                let mut entity_len_sum = 0;
                                let expected_sum = entity_range.len();

                                for IterRangeItem {
                                    event_len,
                                    chunk,
                                    styles,
                                    entity_len,
                                    ..
                                } in self.state.get_mut().iter_range(entity_range)
                                {
                                    entity_len_sum += entity_len;
                                    if matches!(chunk, RichtextStateChunk::Text(_)) {
                                        let mut style_meta: StyleMeta = styles.into();
                                        for key in deleted_style_keys.iter() {
                                            if !style_meta.contains_key(key) {
                                                style_meta.insert(
                                                    key.clone(),
                                                    StyleMetaItem {
                                                        lamport: 0,
                                                        peer: 0,
                                                        value: LoroValue::Null,
                                                    },
                                                )
                                            }
                                        }
                                        delta.push_retain(
                                            event_len,
                                            style_meta.to_option_map().unwrap_or_default().into(),
                                        );
                                    }
                                }

                                debug_assert_eq!(entity_len_sum, expected_sum);
                                delta.chop();
                                style_delta.compose(&delta);
                            }

                            ans.push_delete(end - start);
                        } else {
                            self.state
                                .get_mut()
                                .drain_by_entity_index(entity_index, *delete, None);
                        }
                    }

                    if value.rle_len() > 0 {
                        match value {
                            RichtextStateChunk::Text(s) => {
                                let (pos, styles) = self
                                    .state
                                    .get_mut()
                                    .insert_text_at_entity_index(entity_index, s.clone());
                                if let Some(ans) = event_out.as_deref_mut() {
                                    let insert_styles =
                                        StyleMeta::from(styles).to_option_map().unwrap_or_default();
                                    if pos > event_index {
                                        ans.push_retain(pos - event_index, Default::default());
                                    }
                                    event_index = pos + s.event_len() as usize;
                                    ans.push_insert(
                                        StringSlice::from(s.bytes().clone()),
                                        insert_styles.into(),
                                    );
                                }
                            }
                            RichtextStateChunk::Style { anchor_type, style } => {
                                let (new_event_index, anchor_leaf) =
                                    self.state.get_mut().insert_style_anchor_at_entity_index(
                                        entity_index,
                                        style.clone(),
                                        *anchor_type,
                                    );

                                if let Some(ans) = event_out.as_deref_mut() {
                                    if new_event_index > event_index {
                                        ans.push_retain(
                                            new_event_index - event_index,
                                            Default::default(),
                                        );
                                        // inserting style anchor will not affect event_index's positions
                                        event_index = new_event_index;
                                    }
                                }

                                match anchor_type {
                                    AnchorType::Start => {
                                        style_starts.insert(
                                            style.clone(),
                                            Pos {
                                                entity_index,
                                                event_index: new_event_index,
                                            },
                                        );
                                    }
                                    AnchorType::End => {
                                        // get the pair of style anchor. now we can annotate the range
                                        let Pos {
                                            entity_index: start_entity_index,
                                            event_index: start_event_index,
                                        } = self.get_style_start(&mut style_starts, style);
                                        // we need to + 1 because we also need to annotate the end anchor
                                        let range = start_entity_index..entity_index + 1;
                                        if event_out.is_some() {
                                            let mut delta: TextDiff = DeltaRopeBuilder::new()
                                                .retain(start_event_index, Default::default())
                                                .build();
                                            let event = self
                                                .state
                                                .get_mut()
                                                .annotate_style_range_with_event(
                                                    range,
                                                    style.clone(),
                                                    anchor_leaf,
                                                );
                                            for (s, l) in event {
                                                delta.push_retain(
                                                    l,
                                                    s.to_option_map().unwrap_or_default().into(),
                                                );
                                            }
                                            delta.chop();
                                            // Compose in anchor order with the removals: an
                                            // annotation snapshots the range's styles, so a
                                            // style removed after it must win.
                                            style_delta.compose(&delta);
                                        } else {
                                            self.state.get_mut().annotate_style_range(
                                                range,
                                                style.clone(),
                                                anchor_leaf,
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        entity_index += value.rle_len();
                    }
                }
            }
        }

        if let Some(ans) = event_out {
            ans.compose(&style_delta);
        }
    }
}

impl ContainerState for RichtextState {
    fn container_idx(&self) -> ContainerIdx {
        self.idx
    }

    fn is_state_empty(&self) -> bool {
        self.is_empty()
    }

    fn apply_diff_and_convert(&mut self, diff: InternalDiff, _ctx: DiffApplyContext) -> Diff {
        self.update_version();
        let InternalDiff::RichtextRaw(richtext) = diff else {
            unreachable!()
        };

        let mut ans: TextDiff = TextDiff::new();
        if self.try_apply_packed(&richtext, Some(&mut ans)) {
            return Diff::Text(ans);
        }
        self.apply_delta_incremental(&richtext, Some(&mut ans));
        Diff::Text(ans)
    }

    fn validate_diff(&self, diff: &InternalDiff) -> LoroResult<()> {
        let InternalDiff::RichtextRaw(delta) = diff else {
            unreachable!()
        };

        // Text items are addressed by entity index (style anchors included).
        use crate::state::snapshot_codec::{
            validate_sequence_delta_bounds, SequenceBoundsKind, SequenceOp,
        };
        let initial_len = self.len_entity();
        validate_sequence_delta_bounds(
            SequenceBoundsKind::Text,
            initial_len,
            delta.iter().map(|span| match span {
                loro_delta::DeltaItem::Retain { len, .. } => SequenceOp::Retain(*len),
                loro_delta::DeltaItem::Replace { value, delete, .. } => SequenceOp::Replace {
                    insert: value.rle_len(),
                    delete: *delete,
                },
            }),
        )
    }

    fn undo_record(&mut self, diff: &InternalDiff) -> super::undo_log::StateUndo {
        use super::undo_log::RichtextUndoStep;
        let InternalDiff::RichtextRaw(delta) = diff else {
            unreachable!()
        };
        let mut steps = Vec::new();
        // Entity indexes, as in `apply_diff`: each `Replace` deletes, then
        // inserts, at `index`; `index + deleted - inserted` is the same
        // position before the diff.
        let (mut index, mut inserted, mut deleted) = (0usize, 0usize, 0usize);
        for span in delta.iter() {
            match span {
                loro_delta::DeltaItem::Retain { len, .. } => index += len,
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if *delete > 0 {
                        let old = index + deleted - inserted;
                        let chunks = match &self.state {
                            TextStorage::Packed(p) => p.chunks_in_entity_range(old, *delete),
                            _ => self.state.get_mut().chunks_in_entity_range(old, *delete),
                        };
                        steps.push(RichtextUndoStep::Deleted { index, chunks });
                        deleted += delete;
                    }
                    let len = value.rle_len();
                    if len > 0 {
                        steps.push(RichtextUndoStep::Inserted { index, len });
                        index += len;
                        inserted += len;
                    }
                }
            }
        }
        super::undo_log::StateUndo::Richtext(steps)
    }

    fn apply_undo(&mut self, undo: super::undo_log::StateUndo) {
        use super::undo_log::RichtextUndoStep;
        let super::undo_log::StateUndo::Richtext(steps) = undo else {
            unreachable!()
        };
        // Reinserting goes through `apply_diff`, which restores the style
        // ranges of reinserted anchors as an import would.
        let doc = Weak::new();
        for step in steps.into_iter().rev() {
            let mut delta: DeltaRope<RichtextStateChunk, ()> = DeltaRope::new();
            let index = match &step {
                RichtextUndoStep::Inserted { index, .. }
                | RichtextUndoStep::Deleted { index, .. } => *index,
            };
            if index > 0 {
                delta.push_retain(index, ());
            }
            match step {
                RichtextUndoStep::Inserted { len, .. } => {
                    delta.push_delete(len);
                }
                RichtextUndoStep::Deleted { chunks, .. } => {
                    for chunk in chunks {
                        delta.push_insert(chunk, ());
                    }
                }
            }
            self.apply_diff(
                InternalDiff::RichtextRaw(delta),
                DiffApplyContext {
                    mode: crate::diff_calc::DiffMode::Checkout,
                    doc: &doc,
                },
            )
            .expect("undoing a rich text diff cannot be rejected");
        }
    }

    fn apply_diff(&mut self, diff: InternalDiff, _ctx: DiffApplyContext) -> LoroResult<()> {
        self.update_version();
        let InternalDiff::RichtextRaw(richtext) = diff else {
            unreachable!()
        };

        if let TextStorage::Loader(loader) = &mut self.state {
            if loader.keep_appends_lazy() && loader.try_apply_append_delta(&richtext) {
                return Ok(());
            }
        }
        if self.try_apply_packed(&richtext, None) {
            return Ok(());
        }

        // Fast path for plain-text deltas (no style anchors / style ranges).
        //
        // Rebuilding avoids repeated BTree queries and mutations when the delta is very "choppy"
        // (many small edit spans), but it allocates and clones chunks, so it can be slower for
        // small deltas. Use a cheap cost model to enable it only when it's likely beneficial.
        let should_fast_apply = {
            #[inline]
            fn ilog2_ceil(x: usize) -> usize {
                debug_assert!(x > 0);
                (usize::BITS - (x - 1).leading_zeros()) as usize
            }

            let state = self.state.get_mut();
            if state.has_style_anchors() {
                false
            } else {
                // `edit_actions` approximates how many BTree mutations the incremental path will do:
                // each Replace with delete>0 becomes a drain, and each Replace with value>0 becomes an insert.
                let mut edit_actions: usize = 0;
                let mut is_plain_text_delta = true;
                for span in richtext.iter() {
                    match span {
                        loro_delta::DeltaItem::Retain { .. } => {}
                        loro_delta::DeltaItem::Replace { value, delete, .. } => {
                            if *delete > 0 {
                                edit_actions += 1;
                            }
                            if value.rle_len() > 0 {
                                if !matches!(value, RichtextStateChunk::Text(_)) {
                                    is_plain_text_delta = false;
                                    break;
                                }
                                edit_actions += 1;
                            }
                        }
                    }
                }

                if !is_plain_text_delta || edit_actions == 0 {
                    false
                } else {
                    let content_nodes = state.content_node_len().max(1);
                    let log_n = ilog2_ceil(content_nodes + 1).max(1);
                    let incremental_score = edit_actions.saturating_mul(log_n);
                    let rebuild_score = content_nodes.saturating_add(edit_actions);

                    let old_len = richtext.old_len().max(1);
                    let avg_action_span = old_len / edit_actions;
                    // A very rough proxy for "choppiness": many edit actions with small average span.
                    // The thresholds are intentionally conservative to avoid rebuilding for small or
                    // localized deltas.
                    let is_choppy = edit_actions >= 256 && avg_action_span <= 32;

                    is_choppy && incremental_score >= rebuild_score.saturating_mul(4)
                }
            }
        };

        if should_fast_apply {
            let new_state = {
                let state = self.state.get_mut();
                let mut chunks: Vec<RichtextStateChunk> = Vec::new();

                let mut src_iter = state.iter_chunk();
                let mut cur = src_iter.next();
                let mut cur_offset: usize = 0;

                {
                    let mut advance_src = |mut left: usize,
                                           mut keep: Option<&mut Vec<RichtextStateChunk>>,
                                           msg: &str| {
                        while left > 0 {
                            let chunk = cur.expect(msg);
                            let chunk_len = chunk.rle_len();
                            if chunk_len == 0 {
                                cur = src_iter.next();
                                cur_offset = 0;
                                continue;
                            }
                            let available = chunk_len - cur_offset;
                            let take = left.min(available);
                            if let Some(out) = keep.as_deref_mut() {
                                if take == chunk_len && cur_offset == 0 {
                                    out.push(chunk.clone());
                                } else {
                                    out.push(chunk.slice(cur_offset..cur_offset + take));
                                }
                            }
                            left -= take;
                            cur_offset += take;
                            if cur_offset == chunk_len {
                                cur = src_iter.next();
                                cur_offset = 0;
                            }
                        }
                    };

                    for span in richtext.iter() {
                        match span {
                            loro_delta::DeltaItem::Retain { len, .. } => {
                                advance_src(
                                    *len,
                                    Some(&mut chunks),
                                    "Delta retain exceeds source length",
                                );
                            }
                            loro_delta::DeltaItem::Replace { value, delete, .. } => {
                                advance_src(*delete, None, "Delta delete exceeds source length");
                                if value.rle_len() > 0 {
                                    chunks.push(value.clone());
                                }
                            }
                        }
                    }
                }

                if let Some(chunk) = cur {
                    let chunk_len = chunk.rle_len();
                    if cur_offset < chunk_len {
                        if cur_offset == 0 {
                            chunks.push(chunk.clone());
                        } else {
                            chunks.push(chunk.slice(cur_offset..chunk_len));
                        }
                    }
                }
                for chunk in src_iter {
                    chunks.push(chunk.clone());
                }

                InnerState::from_chunks(chunks.into_iter())
            };

            *self.state.get_mut() = new_state;
            return Ok(());
        }

        self.apply_delta_incremental(&richtext, None);
        Ok(())
    }

    fn apply_local_op(&mut self, r_op: &RawOp, op: &Op) -> LoroResult<ApplyLocalOpReturn> {
        self.update_version();
        match &op.content {
            crate::op::InnerContent::List(l) => match l {
                list_op::InnerListOp::Insert { slice: _, pos: _ } => {
                    unreachable!()
                }
                list_op::InnerListOp::InsertText {
                    slice,
                    unicode_len,
                    pos,
                    ..
                } => {
                    if let TextStorage::Loader(loader) = &mut self.state {
                        if loader.keep_appends_lazy()
                            && !loader.has_style_anchors()
                            && *pos as usize == loader.entity_index
                        {
                            let chunk =
                                RichtextStateChunk::try_new(slice.clone(), r_op.id_full()).unwrap();
                            loader.push(chunk);
                            return Ok(ApplyLocalOpReturn::default());
                        }
                    }
                    if let Some(p) = self.try_packed() {
                        if p.insert(
                            *pos as usize,
                            std::str::from_utf8(slice).unwrap(),
                            *unicode_len as usize,
                            r_op.id_full(),
                        ) {
                            return Ok(Default::default());
                        }
                    }
                    self.state.get_mut().insert_at_entity_index(
                        *pos as usize,
                        slice.clone(),
                        r_op.id_full(),
                    );
                }
                list_op::InnerListOp::Delete(del) => {
                    if let Some(p) = self.try_packed() {
                        p.delete(del.start() as usize, rle::HasLength::atom_len(&del));
                        return Ok(Default::default());
                    }
                    self.state.get_mut().drain_by_entity_index(
                        del.start() as usize,
                        rle::HasLength::atom_len(&del),
                        None,
                    );
                }
                list_op::InnerListOp::StyleStart(style) => {
                    // Behavior here is a little different from apply_diff.
                    //
                    // When apply_diff, we only do the mark when we have included both
                    // StyleStart and StyleEnd.
                    //
                    // When applying local op, we can do the mark when we have StyleStart.
                    // We can assume StyleStart and StyleEnd are always appear in a pair
                    // for apply_local_op. (Because for local behavior, when we mark,
                    // we always create a pair of style ops.)
                    self.state.get_mut().mark_with_entity_index(
                        style.start as usize..style.end as usize,
                        Arc::new(StyleOp {
                            lamport: r_op.lamport,
                            peer: r_op.id.peer,
                            cnt: r_op.id.counter,
                            key: style.key.clone(),
                            value: style.value.clone(),
                            info: style.info,
                        }),
                    );
                }
                list_op::InnerListOp::Set { .. } => {}
                list_op::InnerListOp::StyleEnd => {}
                list_op::InnerListOp::Move { .. } => unreachable!(),
            },
            _ => unreachable!(),
        }

        // self.check_consistency_between_content_and_style_ranges();
        Ok(Default::default())
    }

    fn to_diff(&mut self, _doc: &Weak<LoroDocInner>) -> Diff {
        let mut delta = TextDiff::new();
        if let Some(p) = self.try_packed() {
            if !p.is_empty() {
                delta.push_insert(StringSlice::from(p.plain_string()), Default::default());
            }
            return Diff::Text(delta);
        }
        for span in self.state.get_mut().iter() {
            delta.push_insert(
                span.text,
                span.attributes.to_option_map().unwrap_or_default().into(),
            );
        }

        Diff::Text(delta)
    }

    // value is a list
    fn get_value(&mut self) -> LoroValue {
        match &self.state {
            TextStorage::Loader(loader) => loader.to_plain_string().into(),
            TextStorage::Packed(p) => p.plain_string().into(),
            TextStorage::Rich(_) => self.state.get_mut().to_string().into(),
        }
    }

    fn fork(&self, _config: &crate::configure::Configure) -> Self {
        Self {
            idx: self.idx,
            state: self.state.clone(),
            version_id: 0,
        }
    }
}

impl RichtextState {
    #[inline(always)]
    pub fn len_entity(&self) -> usize {
        match &self.state {
            TextStorage::Loader(s) => s.entity_index,
            TextStorage::Rich(d) => d.len_entity(),
            TextStorage::Packed(p) => p.len(PosType::Entity),
        }
    }

    #[inline]
    pub fn len_event(&mut self) -> usize {
        self.len(PosType::Event)
    }

    #[inline]
    pub fn len_unicode(&mut self) -> usize {
        self.len(PosType::Unicode)
    }

    #[inline]
    pub fn get_richtext_value(&mut self) -> LoroValue {
        if let Some(p) = self.try_packed() {
            return p.get_richtext_value();
        }
        self.state.get_mut().get_richtext_value()
    }

    #[inline]
    pub(crate) fn has_styles(&self) -> bool {
        match &self.state {
            TextStorage::Loader(s) => s.has_style_anchors(),
            TextStorage::Rich(d) => d.has_style_anchors(),
            TextStorage::Packed(_) => false,
        }
    }

    #[inline]
    pub(crate) fn is_empty_lazy_loader(&self) -> bool {
        matches!(&self.state, TextStorage::Loader(s) if s.elements.is_empty())
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        let inner = match &self.state {
            TextStorage::Loader(loader) => {
                let text_bytes: usize = loader
                    .elements
                    .iter()
                    .map(|c| match c {
                        RichtextStateChunk::Text(t) => {
                            t.as_str().len() + std::mem::size_of::<RichtextStateChunk>()
                        }
                        RichtextStateChunk::Style { .. } => {
                            std::mem::size_of::<RichtextStateChunk>() + 64
                        }
                    })
                    .sum();
                let anchor_bytes =
                    loader.unclosed_starts.capacity() * (std::mem::size_of::<ID>() + 8);
                std::mem::size_of::<RichtextStateLoader>()
                    .saturating_add(text_bytes)
                    .saturating_add(anchor_bytes)
            }
            TextStorage::Rich(inner) => inner.estimated_heap_bytes(),
            TextStorage::Packed(p) => p.estimated_bytes(),
        };
        std::mem::size_of::<Self>().saturating_add(inner)
    }

    pub(crate) fn reclaim_auxiliary_caches(&mut self) {
        if let TextStorage::Rich(inner) = &mut self.state {
            inner.reclaim_auxiliary_caches();
        }
    }

    #[inline]
    fn try_packed(&mut self) -> Option<&mut PackedText> {
        if let TextStorage::Loader(loader) = &mut self.state {
            if !loader.has_style_anchors() {
                let mut p = crate::container::richtext::packed::PackedBuilder::default();
                for x in &loader.elements {
                    let RichtextStateChunk::Text(t) = x else {
                        unreachable!()
                    };
                    if !p.push(t.as_str(), t.unicode_len() as usize, t.id_full()) {
                        // Source table exhausted (>65,535 distinct sources): promote to
                        // `Rich` once so future calls don't repeat this O(N) scan.
                        let rich = InnerState::from(std::mem::take(loader));
                        self.state = TextStorage::Rich(rich);
                        return None;
                    }
                }
                self.state = TextStorage::Packed(Box::new(p.finish()));
            }
        }
        match &mut self.state {
            TextStorage::Packed(p) => Some(p),
            _ => None,
        }
    }

    pub(crate) fn encoded_capacity(&self) -> usize {
        match &self.state {
            TextStorage::Packed(p) => p.encoded_capacity(),
            _ => 0,
        }
    }

    #[inline]
    pub(crate) fn len(&mut self, ty: PosType) -> usize {
        if let Some(p) = self.try_packed() {
            return p.len(ty);
        }
        self.state.get_mut().len(ty)
    }

    pub(crate) fn validate_boundary(&mut self, pos: usize, ty: PosType) -> LoroResult<()> {
        if let Some(p) = self.try_packed() {
            return p.validate_boundary(pos, ty);
        }
        self.state.get_mut().validate_boundary(pos, ty)
    }

    pub(crate) fn text_spans(&mut self) -> (String, Vec<usize>) {
        if let Some(p) = self.try_packed() {
            return p.text_spans();
        }
        self.state.get_mut().text_spans()
    }

    pub(crate) fn index_to_event_index(&mut self, pos: usize, ty: PosType) -> usize {
        if let Some(p) = self.try_packed() {
            return p.index_to_event_index(pos, ty);
        }
        self.state.get_mut().index_to_event_index(pos, ty)
    }

    pub(crate) fn event_index_to_index(&mut self, pos: usize, ty: PosType) -> usize {
        if let Some(p) = self.try_packed() {
            return p.event_index_to_index(pos, ty);
        }
        self.state.get_mut().event_index_to_index(pos, ty)
    }

    pub(crate) fn event_index_to_unicode_index(&mut self, pos: usize) -> usize {
        if let Some(p) = self.try_packed() {
            return p.event_index_to_unicode_index(pos);
        }
        self.state.get_mut().event_index_to_unicode_index(pos)
    }

    pub(crate) fn entity_index_to_event_index(&mut self, pos: usize) -> usize {
        if let Some(p) = self.try_packed() {
            return p.entity_index_to_event_index(pos);
        }
        self.state.get_mut().entity_index_to_event_index(pos)
    }

    pub(crate) fn get_char_by_event_index(&mut self, pos: usize) -> Result<char, ()> {
        if let Some(p) = self.try_packed() {
            return p.get_char_by_event_index(pos);
        }
        self.state.get_mut().get_char_by_event_index(pos)
    }

    pub(crate) fn get_text_slice_by_event_index(
        &mut self,
        start: usize,
        len: usize,
    ) -> LoroResult<String> {
        if let Some(p) = self.try_packed() {
            return p.get_text_slice_by_event_index(start, len);
        }
        self.state
            .get_mut()
            .get_text_slice_by_event_index(start, len)
    }

    pub(crate) fn slice_delta(
        &mut self,
        start: usize,
        end: usize,
        ty: PosType,
    ) -> LoroResult<Vec<(String, StyleMeta)>> {
        if let Some(p) = self.try_packed() {
            return p.slice_delta(start, end, ty);
        }
        self.state.get_mut().slice_delta(start, end, ty)
    }

    pub(crate) fn get_stable_position_at_event_index(
        &mut self,
        index: usize,
        ty: PosType,
    ) -> Option<ID> {
        if let Some(p) = self.try_packed() {
            return p.get_stable_position_at_event_index(index, ty);
        }
        self.state
            .get_mut()
            .get_stable_position_at_event_index(index, ty)
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_text_delta(&mut self) -> Vec<crate::handler::TextDelta> {
        if let Some(p) = self.try_packed() {
            return p.to_text_delta();
        }
        self.state.get_mut().to_text_delta()
    }

    /// Resolve entity/event coordinates and active styles for a local text insert
    /// without materializing `Packed` storage on unstyled inserts.
    pub(crate) fn prepare_insert(
        &mut self,
        pos: usize,
        pos_type: PosType,
        has_attr: bool,
    ) -> LoroResult<(usize, usize, StyleMeta)> {
        if !has_attr {
            if let Some(p) = self.try_packed() {
                let n = p.len(pos_type);
                if pos > n {
                    return Err(loro_common::LoroError::OutOfBound {
                        pos,
                        len: n,
                        info: format!("Position: {pos}, Len: {n}").into_boxed_str(),
                    });
                }
                let (entity, event) = p
                    .edit_position(pos, pos_type)
                    .ok_or_else(|| text_boundary_error(pos, pos_type))?;
                return Ok((entity, event, StyleMeta::default()));
            }
        }
        let rt = self.state.get_mut();
        if pos_type != PosType::Entity {
            let len = rt.len(pos_type);
            if pos > len {
                return Err(loro_common::LoroError::OutOfBound {
                    pos,
                    len,
                    info: format!("Position: {pos}, Len: {len}").into_boxed_str(),
                });
            }
        }
        rt.validate_boundary(pos, pos_type)?;
        let is_event = pos_type == PosType::Event
            || (cfg!(feature = "wasm") && pos_type == PosType::Utf16)
            || (!cfg!(feature = "wasm") && pos_type == PosType::Unicode);
        if !has_attr && !rt.has_style_anchors() && is_event {
            if rt.len_event() == rt.len_unicode() {
                return Ok((pos, pos, StyleMeta::default()));
            }
            let (entity_index, _) = rt
                .get_entity_index_for_text_insert(pos, pos_type)
                .map_err(|_| loro_common::LoroError::UTF16InUnicodeCodePoint { pos })?;
            return Ok((entity_index, pos, StyleMeta::default()));
        }
        let (entity_index, cursor) = rt
            .get_entity_index_for_text_insert(pos, pos_type)
            .map_err(|_| text_boundary_error(pos, pos_type))?;
        let event_index = if let Some(cursor) = cursor {
            if pos_type == PosType::Event {
                debug_assert_eq!(rt.cursor_to_event_index_cached(cursor), pos);
                pos
            } else {
                rt.cursor_to_event_index_cached(cursor)
            }
        } else {
            assert_eq!(entity_index, 0);
            0
        };
        let styles = rt.get_styles_at_entity_index_for_insert(entity_index);
        Ok((entity_index, event_index, styles))
    }

    /// Resolve event span and entity deletion ranges for a local text delete
    /// without materializing `Packed` storage.
    pub(crate) fn prepare_delete(
        &mut self,
        pos: usize,
        len: usize,
        pos_type: PosType,
        pre_validated: bool,
    ) -> LoroResult<(usize, usize, EntityRanges)> {
        if let Some(p) = self.try_packed() {
            let text_len = p.len(pos_type);
            let end = pos
                .checked_add(len)
                .filter(|&e| e <= text_len)
                .ok_or_else(|| loro_common::LoroError::OutOfBound {
                    pos: pos.saturating_add(len),
                    len: text_len,
                    info: format!("Position: {}, Len: {}", pos.saturating_add(len), text_len)
                        .into_boxed_str(),
                })?;
            let (a, start_event) = p
                .edit_position(pos, pos_type)
                .ok_or_else(|| text_boundary_error(pos, pos_type))?;
            let (b, end_event) = p
                .edit_position(end, pos_type)
                .ok_or_else(|| text_boundary_error(end, pos_type))?;
            return Ok((start_event, end_event - start_event, p.delete_ranges(a, b)));
        }
        let rt = self.state.get_mut();
        let text_len = rt.len(pos_type);
        let end = pos
            .checked_add(len)
            .filter(|&e| e <= text_len)
            .ok_or_else(|| loro_common::LoroError::OutOfBound {
                pos: pos.saturating_add(len),
                len: text_len,
                info: format!("Position: {}, Len: {}", pos.saturating_add(len), text_len)
                    .into_boxed_str(),
            })?;
        if !pre_validated {
            rt.validate_boundary(pos, pos_type)?;
            rt.validate_boundary(end, pos_type)?;
        }
        let is_event = pos_type == PosType::Event
            || (cfg!(feature = "wasm") && pos_type == PosType::Utf16)
            || (!cfg!(feature = "wasm") && pos_type == PosType::Unicode);
        let (event_pos, event_len) = if is_event {
            (pos, len)
        } else {
            let event_pos = rt.index_to_event_index(pos, pos_type);
            let event_end = rt.index_to_event_index(end, pos_type);
            (event_pos, event_end - event_pos)
        };
        let ranges = rt.text_ranges_for_delete(event_pos, event_len)?;
        Ok((event_pos, event_len, ranges))
    }

    pub(crate) fn inner_mut(&mut self) -> &mut InnerState {
        self.state.get_mut()
    }
}

fn text_boundary_error(pos: usize, pos_type: PosType) -> loro_common::LoroError {
    match pos_type {
        PosType::Bytes => loro_common::LoroError::UTF8InUnicodeCodePoint { pos },
        _ => loro_common::LoroError::UTF16InUnicodeCodePoint { pos },
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct RichtextStateLoader {
    unclosed_starts: FxHashSet<ID>,
    elements: SmallVec<[RichtextStateChunk; 1]>,
    has_closed_styles: bool,
    entity_index: usize,
}

impl From<RichtextStateLoader> for InnerState {
    fn from(value: RichtextStateLoader) -> Self {
        value.into_state()
    }
}

impl RichtextStateLoader {
    // A fresh, append-only field already shares its bytes with the log.
    // Avoid allocating a B-tree and an ID table for a handful of chunks.
    #[inline]
    fn keep_appends_lazy(&self) -> bool {
        self.elements.len() < 16
    }

    #[inline]
    fn has_style_anchors(&self) -> bool {
        self.has_closed_styles || !self.unclosed_starts.is_empty()
    }

    pub fn push(&mut self, elem: RichtextStateChunk) {
        if let RichtextStateChunk::Style { style, anchor_type } = &elem {
            if *anchor_type == AnchorType::Start {
                self.unclosed_starts.insert(style.id());
            } else {
                assert!(
                    self.unclosed_starts.remove(&style.id()),
                    "Style start not found"
                );
                self.has_closed_styles = true;
            }
        }

        self.entity_index += elem.rle_len();
        self.elements.push(elem);
    }

    pub fn into_state(self) -> InnerState {
        let state = InnerState::from_chunks_with_styles(
            self.elements.into_iter(),
            self.has_closed_styles,
            &self.unclosed_starts,
        );

        if cfg!(debug_assertions) {
            state.check();
        }

        state
    }

    fn to_plain_string(&self) -> String {
        let len = self
            .elements
            .iter()
            .map(|elem| match elem {
                RichtextStateChunk::Text(text) => text.bytes().len(),
                RichtextStateChunk::Style { .. } => 0,
            })
            .sum();
        let mut text = String::with_capacity(len);
        for elem in &self.elements {
            if let RichtextStateChunk::Text(chunk) = elem {
                text.push_str(chunk.as_str());
            }
        }
        text
    }

    fn try_apply_append_delta(&mut self, delta: &DeltaRope<RichtextStateChunk, ()>) -> bool {
        // Style anchors/ranges need InnerState's range maintenance.
        if self.has_style_anchors() {
            return false;
        }

        let old_len = self.entity_index;
        let mut current_len = self.entity_index;
        let mut entity_index = 0;
        let mut appended = Vec::new();
        for span in delta.iter() {
            match span {
                loro_delta::DeltaItem::Retain { len, .. } => {
                    entity_index += len;
                    if entity_index > old_len {
                        return false;
                    }
                }
                loro_delta::DeltaItem::Replace { value, delete, .. } => {
                    if *delete > 0 {
                        return false;
                    }

                    let insert_len = value.rle_len();
                    if insert_len == 0 {
                        continue;
                    }

                    if !matches!(value, RichtextStateChunk::Text(_)) {
                        return false;
                    }

                    if entity_index != current_len {
                        return false;
                    }

                    appended.push(value.clone());
                    entity_index += insert_len;
                    current_len += insert_len;
                }
            }
        }

        if appended.is_empty() {
            return false;
        }

        for elem in appended {
            self.push(elem);
        }
        true
    }
}

pub(crate) use snapshot::redact_dead_style_values;

mod snapshot {
    use loro_common::{FxHashMap, FxHashSet};
    use loro_common::{InternalString, LoroResult, LoroValue, PeerID, ID};
    use serde_columnar::columnar;
    use std::sync::Arc;

    use crate::{
        container::richtext::{
            self, richtext_state::RichtextStateChunk, StyleOp, TextStyleInfoFlag,
        },
        encoding::value_register::ValueRegister,
        state::{
            snapshot_codec::{
                decode_id_full, decode_peer_from_table, decode_peer_table, encode_id_full,
                state_decode_error, write_peer_table,
            },
            ContainerCreationContext, ContainerState, FastStateSnapshot,
        },
    };

    use super::{RichtextState, RichtextStateLoader, TextStorage};

    #[columnar(vec, ser, de, iterable)]
    #[derive(Debug, Clone)]
    struct EncodedTextSpan {
        #[columnar(strategy = "DeltaRle")]
        peer_idx: usize,
        #[columnar(strategy = "DeltaRle")]
        counter: i32,
        #[columnar(strategy = "DeltaRle")]
        lamport_sub_counter: i32,
        /// positive for text
        /// 0 for mark start
        /// -1 for mark end
        #[columnar(strategy = "DeltaRle")]
        len: i32,
    }

    #[columnar(vec, ser, de, iterable)]
    #[derive(Debug, Clone)]
    struct EncodedMark {
        key_idx: usize,
        value: LoroValue,
        info: u8,
    }

    #[columnar(ser, de)]
    struct EncodedText {
        #[columnar(class = "vec", iter = "EncodedTextSpan")]
        spans: Vec<EncodedTextSpan>,
        keys: Vec<InternalString>,
        marks: Vec<EncodedMark>,
    }

    fn take_postcard<'a, T: serde::Deserialize<'a>>(
        bytes: &mut &'a [u8],
        ctx: &str,
    ) -> LoroResult<T> {
        let (value, rest) = postcard::take_from_bytes(bytes)
            .map_err(|err| state_decode_error(format!("{ctx}: {err}")))?;
        *bytes = rest;
        Ok(value)
    }

    fn validate_text_span_bounds(
        id: loro_common::IdFull,
        len: i32,
        remaining: usize,
        ctx: &str,
    ) -> LoroResult<usize> {
        // A later split may encode the final scalar as a new span. Both its
        // counter and Lamport value must fit the signed delta columns accepted
        // by `decode_id_full`.
        if len <= 0
            || len as usize > remaining
            || id.counter.checked_add(len).is_none()
            || (id.lamport as i32).checked_add(len - 1).is_none()
        {
            return Err(state_decode_error(format!(
                "{ctx}: invalid text span length"
            )));
        }
        Ok(len as usize)
    }

    impl EncodedText {
        // The columnar derives encode the outer struct and each mark as
        // three-element postcard sequences. Only the nested value field needs
        // a dedicated codec; spans still use the existing columnar strategies.
        fn decode(mut bytes: &[u8]) -> LoroResult<Self> {
            const CTX: &str = "Decode richtext fields failed";
            if take_postcard::<usize>(&mut bytes, CTX)? != 3 {
                return Err(state_decode_error(
                    "Decode richtext fields failed: invalid field count",
                ));
            }
            let spans: serde_columnar::ColumnarVec<'_, EncodedTextSpan, Vec<EncodedTextSpan>> =
                take_postcard(&mut bytes, CTX)?;
            let keys = take_postcard(&mut bytes, CTX)?;
            let count = take_postcard::<usize>(&mut bytes, CTX)?;
            let mut marks = Vec::new();
            for _ in 0..count {
                if take_postcard::<usize>(&mut bytes, "Decode richtext mark failed")? != 3 {
                    return Err(state_decode_error(
                        "Decode richtext mark failed: invalid field count",
                    ));
                }
                let key_idx = take_postcard(&mut bytes, CTX)?;
                let (value, rest) = crate::state::value_decode::decode_value(bytes)?;
                bytes = rest;
                let info = take_postcard(&mut bytes, CTX)?;
                marks.push(EncodedMark {
                    key_idx,
                    value,
                    info,
                });
            }
            if !bytes.is_empty() {
                return Err(state_decode_error(
                    "Decode richtext fields failed: trailing bytes",
                ));
            }
            Ok(Self {
                spans: spans.into_vec(),
                keys,
                marks,
            })
        }

        fn encode(&self) -> Vec<u8> {
            let mut bytes = Vec::new();
            postcard::to_io(&3usize, &mut bytes).unwrap();
            postcard::to_io(&serde_columnar::ColumnarVec::new(&self.spans), &mut bytes).unwrap();
            postcard::to_io(&self.keys, &mut bytes).unwrap();
            postcard::to_io(&self.marks.len(), &mut bytes).unwrap();
            for mark in &self.marks {
                postcard::to_io(&3usize, &mut bytes).unwrap();
                postcard::to_io(&mark.key_idx, &mut bytes).unwrap();
                crate::state::value_decode::encode_value(&mark.value, &mut bytes).unwrap();
                postcard::to_io(&mark.info, &mut bytes).unwrap();
            }
            bytes
        }
    }

    /// Nulls out the values of style-anchor pairs that no longer enclose any text
    /// ("dead" pairs) in an encoded richtext state payload (the bytes produced by
    /// `RichtextState::encode_snapshot_fast`).
    ///
    /// Shallow-snapshot export uses this: history before the shallow root is
    /// trimmed, so a dead pair's value would otherwise ship in the export even
    /// though no read API can reach it. See
    /// `context/shallow-snapshot-style-redaction.md` for the invariants:
    ///
    /// - Anchors themselves must be preserved: op positions are entity indexes
    ///   that count each anchor, so removing them would corrupt replay.
    /// - Pairs whose style expands on both sides are kept intact: an empty
    ///   both-expand pair still captures future inserts, so its value is live.
    /// - When `only_pairs` is `Some`, only pairs whose `StyleStart` id is in the
    ///   set are touched (used to keep an exported latest state consistent with
    ///   the redacted shallow-root state).
    ///
    /// Returns `None` when nothing changed, otherwise the rewritten payload and
    /// the `StyleStart` ids of the redacted pairs.
    pub(crate) fn redact_dead_style_values(
        payload: &[u8],
        only_pairs: Option<&FxHashSet<ID>>,
    ) -> LoroResult<Option<(Vec<u8>, Vec<ID>)>> {
        const CTX: &str = "Redact dead style values failed";
        // Borrow the text prefix without copying it; only the columnar tail is
        // ever rewritten.
        let (_text, mut rest) = postcard::take_from_bytes::<&str>(payload)
            .map_err(|_| state_decode_error(format!("{CTX}: invalid text value")))?;
        let peers = decode_peer_table(&mut rest, CTX)?;
        let prefix_len = payload.len() - rest.len();
        let encoded = EncodedText::decode(rest)
            .map_err(|err| state_decode_error(format!("{CTX}: invalid spans: {err}")))?;
        if encoded.marks.is_empty() {
            return Ok(None);
        }

        let EncodedText {
            spans,
            keys,
            mut marks,
        } = encoded;
        // Open pairs keyed by the id the matching `StyleEnd` span will carry
        // (`encode_snapshot_fast` writes the end span with start.counter + 1).
        // The value records the pair's mark index, its start counter, and how
        // many text spans had been seen when it opened: if that count is
        // unchanged when the pair closes, no text lies between the anchors.
        let mut open: FxHashMap<(usize, i32), (usize, i32, usize)> = FxHashMap::default();
        let mut start_count = 0usize;
        let mut text_spans_seen = 0usize;
        let mut redacted = Vec::new();
        for span in &spans {
            match span.len {
                0 => {
                    let mark_idx = start_count;
                    start_count += 1;
                    if mark_idx >= marks.len() {
                        return Err(state_decode_error(format!("{CTX}: missing style mark")));
                    }
                    let end_counter = span
                        .counter
                        .checked_add(1)
                        .ok_or_else(|| state_decode_error(format!("{CTX}: counter overflow")))?;
                    if open
                        .insert(
                            (span.peer_idx, end_counter),
                            (mark_idx, span.counter, text_spans_seen),
                        )
                        .is_some()
                    {
                        return Err(state_decode_error(format!("{CTX}: duplicated style start")));
                    }
                }
                -1 => {
                    let Some((mark_idx, start_counter, text_spans_at_open)) =
                        open.remove(&(span.peer_idx, span.counter))
                    else {
                        return Err(state_decode_error(format!("{CTX}: unmatched style end")));
                    };
                    if text_spans_at_open != text_spans_seen {
                        // Text lies between the anchors; the pair is alive.
                        continue;
                    }
                    let mark = &mut marks[mark_idx];
                    let info = TextStyleInfoFlag::from_byte(mark.info);
                    if info.expand_before() && info.expand_after() {
                        // An empty both-expand pair still styles future inserts.
                        continue;
                    }
                    if mark.value.is_null() {
                        continue;
                    }
                    let peer = decode_peer_from_table(&peers, span.peer_idx, CTX)?;
                    let id = ID::new(peer, start_counter);
                    if only_pairs.is_some_and(|allow| !allow.contains(&id)) {
                        continue;
                    }
                    mark.value = LoroValue::Null;
                    redacted.push(id);
                }
                len if len > 0 => text_spans_seen += 1,
                _ => {
                    return Err(state_decode_error(format!(
                        "{CTX}: invalid text span length"
                    )));
                }
            }
        }

        // Pairs still open are a version that holds a mark's `StyleStart` but not its
        // `StyleEnd` (loro-dev/loro#1165). They style nothing yet, but the end may
        // still arrive, so leave their values alone.
        if start_count != marks.len() {
            return Err(state_decode_error(format!("{CTX}: unused style mark")));
        }
        if redacted.is_empty() {
            return Ok(None);
        }

        let mut out = Vec::with_capacity(payload.len());
        out.extend_from_slice(&payload[..prefix_len]);
        out.extend_from_slice(&EncodedText { spans, keys, marks }.encode());
        Ok(Some((out, redacted)))
    }

    // Read all four columns in lockstep. With no marks, every row consumes
    // at least one scalar from the already decoded value. No row vector or
    // second copy of the whole string is needed.
    fn decode_plain(
        bytes: &[u8],
        text: &str,
        peers: &[PeerID],
    ) -> LoroResult<Option<super::PackedText>> {
        const CTX: &str = "Decode richtext state failed";
        let mut rest = bytes;
        if take_postcard::<usize>(&mut rest, CTX)? != 3
            || take_postcard::<usize>(&mut rest, CTX)? != 4
        {
            return Err(state_decode_error(format!("{CTX}: invalid column count")));
        }
        use serde_columnar::DeltaRleDecoder;
        let mut who = DeltaRleDecoder::<usize>::new(take_postcard(&mut rest, CTX)?);
        let mut counters = DeltaRleDecoder::<i32>::new(take_postcard(&mut rest, CTX)?);
        let mut biases = DeltaRleDecoder::<i32>::new(take_postcard(&mut rest, CTX)?);
        let mut lengths = DeltaRleDecoder::<i32>::new(take_postcard(&mut rest, CTX)?);
        if rest != [0, 0] {
            return Ok(None);
        }

        let mut packed = crate::container::richtext::packed::PackedBuilder::default();
        let mut left = text;
        let mut remaining = super::snapshot_scalar_count(text);
        loop {
            match (
                who.next().transpose()?,
                counters.next().transpose()?,
                biases.next().transpose()?,
                lengths.next().transpose()?,
            ) {
                (Some(peer), Some(ctr), Some(bias), Some(len)) => {
                    let id = decode_id_full(peers, peer, ctr, bias, CTX)?;
                    let n = validate_text_span_bounds(id, len, remaining, CTX)?;
                    let (chunk, next) =
                        crate::container::richtext::packed::split_at_chars(left, remaining, n);
                    if !packed.push(chunk, n, id) {
                        return Ok(None);
                    }
                    left = next;
                    remaining -= n;
                }
                (None, None, None, None) => break,
                _ => return Err(state_decode_error(format!("{CTX}: column lengths differ"))),
            }
        }
        if !left.is_empty() {
            return Err(state_decode_error(format!(
                "{CTX}: text value not fully covered"
            )));
        }
        Ok(Some(packed.finish()))
    }

    impl FastStateSnapshot for RichtextState {
        /// Encodes the RichtextState into a compact binary format for fast snapshot storage and retrieval.
        ///
        /// The encoding format consists of:
        /// 1. The full text content as a string, encoded using postcard serialization.
        /// 2. A series of EncodedTextSpan structs representing text chunks and style markers:
        ///    - peer_idx: Index of the peer ID in a value register (delta-RLE encoded)
        ///    - counter: Operation counter (delta-RLE encoded)
        ///    - lamport_sub_counter: Lamport timestamp - counter (delta-RLE encoded)
        ///    - len: Length of text chunk or marker type (-1 for end, 0 for start, positive for text)
        /// 3. A list of unique style keys as InternalString.
        /// 4. A series of EncodedMark structs for style information:
        ///    - key_idx: Index of the style key in the keys list
        ///    - value: The style value
        ///    - info: Additional style information as a byte
        fn encode_snapshot_fast<W: std::io::prelude::Write>(&mut self, mut w: W) {
            if let TextStorage::Packed(p) = &self.state {
                // Postcard string = number of UTF-8 bytes followed by its content.
                let len = p.len(crate::cursor::PosType::Bytes);
                postcard::to_io(&len, &mut w).unwrap();
                for part in p.pages() {
                    loro_common::write_all_infallible(&mut w, part.as_bytes())
                }

                let mut peers = ValueRegister::new();
                let mut cols: [serde_columnar::DeltaRleEncoder; 4] = Default::default();
                for (id, n) in p.spans() {
                    let (peer, counter, bias) = encode_id_full(id, &mut peers);
                    cols[0].append(peer).unwrap();
                    cols[1].append(counter).unwrap();
                    cols[2].append(bias).unwrap();
                    cols[3].append(n as i32).unwrap();
                }
                write_peer_table(peers.vec(), &mut w);
                // Same layout as EncodedText::encode: three fields, four DeltaRle columns.
                postcard::to_io(&3usize, &mut w).unwrap();
                postcard::to_io(&4usize, &mut w).unwrap();
                for col in cols {
                    let bytes = col.finish().unwrap();
                    postcard::to_io(&bytes.len(), &mut w).unwrap();
                    loro_common::write_all_infallible(&mut w, &bytes);
                }
                postcard::to_io(&0usize, &mut w).unwrap();
                postcard::to_io(&0usize, &mut w).unwrap();
                return;
            }
            let value = self.get_value().into_string().unwrap();
            postcard::to_io(&*value, &mut w).unwrap();
            let mut spans = Vec::new();
            let mut marks = Vec::new();

            let mut peers: ValueRegister<PeerID> = ValueRegister::new();
            let mut keys: ValueRegister<InternalString> = ValueRegister::new();

            self.iter_raw(&mut |chunk| match chunk {
                RichtextStateChunk::Text(t) => {
                    assert!(t.unicode_len() > 0);
                    let (peer_idx, counter, lamport_sub_counter) =
                        encode_id_full(t.id_full(), &mut peers);
                    spans.push(EncodedTextSpan {
                        peer_idx,
                        counter,
                        lamport_sub_counter,
                        len: t.unicode_len(),
                    })
                }
                RichtextStateChunk::Style { style, anchor_type } => match anchor_type {
                    richtext::AnchorType::Start => {
                        let (peer_idx, counter, lamport_sub_counter) =
                            encode_id_full(style.id_full(), &mut peers);
                        spans.push(EncodedTextSpan {
                            peer_idx,
                            counter,
                            lamport_sub_counter,
                            len: 0,
                        });
                        marks.push(EncodedMark {
                            key_idx: keys.register(&style.key),
                            value: style.value.clone(),
                            info: style.info.to_byte(),
                        })
                    }
                    richtext::AnchorType::End => {
                        let (peer_idx, counter, lamport_sub_counter) =
                            encode_id_full(style.id_full(), &mut peers);
                        spans.push(EncodedTextSpan {
                            peer_idx,
                            counter: counter + 1,
                            lamport_sub_counter,
                            len: -1,
                        })
                    }
                },
            });

            write_peer_table(peers.vec(), &mut w);

            let bytes = EncodedText {
                spans,
                keys: keys.unwrap_vec(),
                marks,
            }
            .encode();
            loro_common::write_all_infallible(&mut w, &bytes);
        }

        fn decode_value(bytes: &[u8]) -> loro_common::LoroResult<(loro_common::LoroValue, &[u8])> {
            let (value, bytes) = postcard::take_from_bytes(bytes).map_err(|_| {
                loro_common::LoroError::DecodeError(
                    "Decode list value failed".to_string().into_boxed_str(),
                )
            })?;
            let s: String = value;
            Ok((LoroValue::String(s.into()), bytes))
        }

        fn decode_snapshot_fast(
            idx: crate::container::idx::ContainerIdx,
            (string, mut bytes): (loro_common::LoroValue, &[u8]),
            _ctx: ContainerCreationContext,
        ) -> loro_common::LoroResult<Self>
        where
            Self: Sized,
        {
            const CTX: &str = "Decode richtext state failed";
            let err = |msg: &str| state_decode_error(format!("{CTX}: {msg}"));
            let mut text = RichtextState::new(idx);
            let mut loader = RichtextStateLoader::default();
            let peers = decode_peer_table(&mut bytes, CTX)?;

            let string = string
                .into_string()
                .map_err(|_| err("value is not a string"))?;
            if let Some(p) = decode_plain(bytes, &string, &peers)? {
                text.state = TextStorage::Packed(Box::new(p));
                text.version_id = 1;
                return Ok(text);
            }
            let mut bytes_buf = append_only_bytes::AppendOnlyBytes::new();
            bytes_buf.push_str(&string);
            let bytes_slice = bytes_buf.slice(..);
            let mut byte_offset = 0usize;
            let iters = EncodedText::decode(bytes)
                .map_err(|e| state_decode_error(format!("{CTX}: invalid spans: {e}")))?;
            let keys = iters.keys;
            let span_iter = iters.spans.into_iter();
            let mut mark_iter = iters.marks.into_iter();
            let mut id_to_style = FxHashMap::default();
            let mut remaining_scalars = super::snapshot_scalar_count(&string);
            for span in span_iter {
                let EncodedTextSpan {
                    peer_idx,
                    counter,
                    lamport_sub_counter,
                    len,
                } = span;
                let id_full = decode_id_full(&peers, peer_idx, counter, lamport_sub_counter, CTX)?;
                let chunk = match len {
                    0 => {
                        // Style Start
                        let EncodedMark {
                            key_idx,
                            value,
                            info,
                        } = mark_iter.next().ok_or_else(|| err("missing style mark"))?;
                        let key = keys
                            .get(key_idx)
                            .ok_or_else(|| err("style key index out of range"))?;
                        let style_op = Arc::new(StyleOp {
                            lamport: id_full.lamport,
                            peer: id_full.peer,
                            cnt: id_full.counter,
                            key: key.clone(),
                            value,
                            info: TextStyleInfoFlag::from_byte(info),
                        });
                        id_to_style.insert(id_full.id(), style_op.clone());
                        RichtextStateChunk::new_style(style_op, richtext::AnchorType::Start)
                    }
                    -1 => {
                        // Style End
                        let style = id_to_style
                            .remove(&id_full.id().inc(-1))
                            .ok_or_else(|| err("unmatched style end"))?;
                        RichtextStateChunk::new_style(style, richtext::AnchorType::End)
                    }
                    len => {
                        let n = validate_text_span_bounds(id_full, len, remaining_scalars, CTX)?;
                        let rest = &string[byte_offset..];
                        let (part, _) = crate::container::richtext::packed::split_at_chars(
                            rest,
                            remaining_scalars,
                            n,
                        );
                        remaining_scalars -= n;
                        let rel_end = part.len();
                        let new = bytes_slice.slice_clone(byte_offset..byte_offset + rel_end);
                        byte_offset += rel_end;
                        RichtextStateChunk::new_text(new, id_full)
                    }
                };

                loader.push(chunk);
            }
            if byte_offset != string.len() {
                return Err(err("text value not fully covered"));
            }
            if mark_iter.next().is_some() {
                return Err(err("unused style mark"));
            }
            // A `StyleStart` without its `StyleEnd` is valid: a version can include the
            // start op but not the end op (their counters are consecutive), and
            // `checkout` keeps the lone start anchor the same way. The style applies
            // to nothing until the end anchor arrives (loro-dev/loro#1165).
            text.state = TextStorage::Loader(loader);
            // NOTE: We need to ensure the invariance that the version id is always increased when the richtext state is changed
            // This is used to avoid the version_id to be the same as the previous zero version
            text.version_id = 1;
            Ok(text)
        }
    }

    #[cfg(test)]
    mod tests {
        use loro_common::{ContainerType, LoroValue};

        use crate::container::idx::ContainerIdx;

        use super::*;

        #[test]
        fn iterative_mark_codec_matches_the_original_columnar_bytes() {
            let encoded = EncodedText {
                spans: vec![span(0, 0), span(2, 5), span(1, -1)],
                keys: vec!["hl".into(), "x".into()],
                marks: vec![
                    mark(LoroValue::Null, richtext::ExpandType::After),
                    mark(
                        LoroValue::List(
                            vec![
                                LoroValue::Binary(vec![0, 255].into()),
                                LoroValue::Map(vec![("a".into(), 42.into())].into()),
                            ]
                            .into(),
                        ),
                        richtext::ExpandType::Before,
                    ),
                ],
            };
            let old = serde_columnar::to_vec(&encoded).unwrap();
            assert_eq!(encoded.encode(), old);
            let decoded = EncodedText::decode(&old).unwrap();
            assert_eq!(decoded.encode(), old);
            assert_eq!(decoded.marks[1].value, encoded.marks[1].value);
            for len in 0..old.len() {
                assert!(EncodedText::decode(&old[..len]).is_err());
            }
        }

        #[test]
        fn plain_pages_match_columnar_snapshots_and_reject_damaged_rows() {
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
            let text = "中🦊a".repeat(700);
            let columns = EncodedText {
                spans: vec![span(100, 2000), span(12, 100)],
                marks: vec![],
                keys: vec![],
            };
            let original = columns.encode();
            let packed = decode_plain(&original, &text, &[PEER]).unwrap().unwrap();
            assert_eq!(packed.plain_string(), text);
            let mut rt = RichtextState::new(idx);
            rt.state = TextStorage::Packed(Box::new(packed));
            let mut buf = Vec::new();
            rt.encode_snapshot_fast(&mut buf);
            let (value, mut rest) = RichtextState::decode_value(&buf).unwrap();
            assert_eq!(value.as_string().unwrap().as_str(), text);
            assert_eq!(decode_peer_table(&mut rest, "test").unwrap(), [PEER]);
            assert_eq!(rest, original);

            // A malformed unmarked payload must not skip validation on the
            // streaming path. An unrecognized suffix uses the full decoder.
            for i in 0..original.len() {
                let short = &original[..i];
                assert!(match decode_plain(short, &text, &[PEER]) {
                    Ok(None) => EncodedText::decode(short).is_err(),
                    Err(_) => true,
                    Ok(Some(_)) => false,
                });
            }
            for spans in [
                vec![span(0, 2101)],
                vec![span(5, 2099)],
                vec![span(-1, 2100)],
                vec![span(i32::MAX, 2100)],
                vec![EncodedTextSpan {
                    lamport_sub_counter: i32::MAX,
                    ..span(0, 2100)
                }],
                vec![span(8, 0)],
                vec![span(2, -1)],
            ] {
                let data = EncodedText {
                    spans,
                    marks: vec![],
                    keys: vec![],
                }
                .encode();
                assert!(decode_plain(&data, &text, &[PEER]).is_err());
            }
            assert!(decode_plain(&original, &text, &[]).is_err());
        }

        #[test]
        fn richtext_fast_snapshot_rejects_corrupt_state_metadata() {
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };

            assert!(RichtextState::decode_snapshot_fast(
                idx,
                (LoroValue::String("a".into()), &[1]),
                ctx,
            )
            .is_err());

            let mut text = RichtextState::new(idx);
            let mut bytes = Vec::new();
            text.encode_snapshot_fast(&mut bytes);
            let (_, state_bytes) = RichtextState::decode_value(&bytes).unwrap();
            assert!(RichtextState::decode_snapshot_fast(
                idx,
                (LoroValue::String("a".into()), state_bytes),
                ctx,
            )
            .is_err());
        }

        #[test]
        fn fragmented_unicode_snapshot_counts_scalars_once() {
            let text = "aé𝄞".repeat(1024);
            let spans = (0..3072).map(|i| span(i * 2, 1)).collect();
            let bytes = payload(&text, spans, vec![]);
            let (value, rest) = RichtextState::decode_value(&bytes).unwrap();
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
            let configure = Default::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };
            super::super::SNAPSHOT_SCALAR_SCAN_BYTES.with(|count| count.set(0));
            let mut state = RichtextState::decode_snapshot_fast(idx, (value, rest), ctx).unwrap();
            assert_eq!(state.get_value().into_string().unwrap().to_string(), text);
            let scanned = super::super::SNAPSHOT_SCALAR_SCAN_BYTES.with(|count| count.get());
            assert_eq!(
                scanned,
                text.len(),
                "scalar validation must scan the value only once"
            );
        }

        const PEER: PeerID = 7;

        fn payload(text: &str, spans: Vec<EncodedTextSpan>, marks: Vec<EncodedMark>) -> Vec<u8> {
            let mut out = Vec::new();
            postcard::to_io(text, &mut out).unwrap();
            leb128::write::unsigned(&mut out, 1).unwrap();
            out.extend_from_slice(&PEER.to_le_bytes());
            out.extend_from_slice(
                &serde_columnar::to_vec(&EncodedText {
                    spans,
                    keys: vec!["hl".into(), "x".into()],
                    marks,
                })
                .unwrap(),
            );
            out
        }

        fn span(counter: i32, len: i32) -> EncodedTextSpan {
            EncodedTextSpan {
                peer_idx: 0,
                counter,
                lamport_sub_counter: 0,
                len,
            }
        }

        fn mark(value: LoroValue, expand: richtext::ExpandType) -> EncodedMark {
            EncodedMark {
                key_idx: 0,
                value,
                info: TextStyleInfoFlag::new(expand).to_byte(),
            }
        }

        fn decoded_mark_values(payload: &[u8]) -> Vec<LoroValue> {
            let (_, mut rest) = postcard::take_from_bytes::<&str>(payload).unwrap();
            decode_peer_table(&mut rest, "test").unwrap();
            serde_columnar::from_bytes::<EncodedText>(rest)
                .unwrap()
                .marks
                .into_iter()
                .map(|m| m.value)
                .collect()
        }

        /// "a" [S] [E] "d" — a dead pair between two text chunks.
        fn dead_pair_payload(expand: richtext::ExpandType) -> Vec<u8> {
            payload(
                "ad",
                vec![span(0, 1), span(10, 0), span(11, -1), span(1, 1)],
                vec![mark(LoroValue::String("SECRET".into()), expand)],
            )
        }

        #[test]
        fn redacts_dead_pair_and_is_idempotent() {
            let p = dead_pair_payload(richtext::ExpandType::After);
            let (new_payload, ids) = redact_dead_style_values(&p, None).unwrap().unwrap();
            assert_eq!(ids, vec![ID::new(PEER, 10)]);
            assert_eq!(decoded_mark_values(&new_payload), vec![LoroValue::Null]);

            // The redacted payload still decodes into a valid state.
            let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
            let configure = crate::configure::Configure::default();
            let ctx = ContainerCreationContext {
                configure: &configure,
                peer: 0,
            };
            let (value, rest) = RichtextState::decode_value(&new_payload).unwrap();
            let mut state = RichtextState::decode_snapshot_fast(idx, (value, rest), ctx).unwrap();
            assert_eq!(state.get_value().into_string().unwrap().to_string(), "ad");

            // Idempotent: a second pass reports nothing to do.
            assert!(redact_dead_style_values(&new_payload, None)
                .unwrap()
                .is_none());
        }

        #[test]
        fn keeps_alive_and_both_expand_pairs() {
            // Text between the anchors: alive, untouched.
            let alive = payload(
                "a",
                vec![span(10, 0), span(0, 1), span(11, -1)],
                vec![mark(
                    LoroValue::String("SECRET".into()),
                    richtext::ExpandType::After,
                )],
            );
            assert!(redact_dead_style_values(&alive, None).unwrap().is_none());

            // Dead but both-expand: still styles future inserts, untouched.
            let both = dead_pair_payload(richtext::ExpandType::Both);
            assert!(redact_dead_style_values(&both, None).unwrap().is_none());
        }

        #[test]
        fn respects_only_pairs_whitelist() {
            let p = dead_pair_payload(richtext::ExpandType::None);
            let mut allow = FxHashSet::default();
            allow.insert(ID::new(PEER, 999));
            assert!(redact_dead_style_values(&p, Some(&allow))
                .unwrap()
                .is_none());

            allow.insert(ID::new(PEER, 10));
            let (_, ids) = redact_dead_style_values(&p, Some(&allow)).unwrap().unwrap();
            assert_eq!(ids, vec![ID::new(PEER, 10)]);
        }

        #[test]
        fn handles_interleaved_pairs() {
            // "ab" [S1 "a"..] [S2] [E1] [E2]: pair 1 encloses text via its start
            // before "b"? Layout: [S1] "b" [S2] [E1] [E2] over text "ab" with a
            // leading "a": S1 opens before "b" so it is alive; S2 opens after all
            // text and closes empty, so it is dead.
            let p = payload(
                "ab",
                vec![
                    span(0, 1),   // "a"
                    span(10, 0),  // S1
                    span(1, 1),   // "b"
                    span(20, 0),  // S2
                    span(11, -1), // E1
                    span(21, -1), // E2
                ],
                vec![
                    mark(
                        LoroValue::String("ALIVE".into()),
                        richtext::ExpandType::After,
                    ),
                    mark(
                        LoroValue::String("DEAD".into()),
                        richtext::ExpandType::After,
                    ),
                ],
            );
            let (new_payload, ids) = redact_dead_style_values(&p, None).unwrap().unwrap();
            assert_eq!(ids, vec![ID::new(PEER, 20)]);
            assert_eq!(
                decoded_mark_values(&new_payload),
                vec![LoroValue::String("ALIVE".into()), LoroValue::Null]
            );
        }

        #[test]
        fn rejects_malformed_span_structures() {
            // Start without a matching end is valid (loro-dev/loro#1165): a version can
            // hold a mark's StyleStart but not its StyleEnd. It is left untouched.
            let unclosed = payload(
                "",
                vec![span(10, 0)],
                vec![mark(LoroValue::Bool(true), richtext::ExpandType::After)],
            );
            assert!(redact_dead_style_values(&unclosed, None).unwrap().is_none());

            // End without a start. (An empty mark list short-circuits before
            // validation, so give it one mark to reach the scan.)
            let unmatched = payload(
                "",
                vec![span(11, -1)],
                vec![mark(LoroValue::Bool(true), richtext::ExpandType::After)],
            );
            assert!(redact_dead_style_values(&unmatched, None).is_err());

            // More starts than marks.
            let missing_mark = payload(
                "",
                vec![span(10, 0), span(11, -1), span(20, 0), span(21, -1)],
                vec![mark(LoroValue::Bool(true), richtext::ExpandType::After)],
            );
            assert!(redact_dead_style_values(&missing_mark, None).is_err());
        }

        #[test]
        fn skips_payload_without_marks() {
            let p = payload("ab", vec![span(0, 2)], vec![]);
            assert!(redact_dead_style_values(&p, None).unwrap().is_none());
        }
    }
}
