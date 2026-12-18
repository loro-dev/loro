//! A text-only B-tree. Small ID runs share a leaf and its UTF-8 buffer.
//! Positions and IDs remain exact even after unrelated insertions split a run.

use super::richtext_state::{
    impl_additive_btree, unicode_to_utf8_index, EntityRangeInfo, EntityRanges, PosCache, PosType,
    RichtextStateChunk,
};
use crate::utils::utf16::split_at_chars;
use generic_btree::{
    rle::{CanRemove, HasLength, Mergeable, Sliceable, TryInsert},
    BTree, Cursor, LeafIndex, LengthFinder,
};
use loro_common::{FxHashMap, FxHashSet, IdFull, PeerID, ID};
use std::ops::Range;

const MAX_CHARS: usize = 1024;
const MAX_RUNS: usize = 96;
const STEP: usize = MAX_CHARS / 2;

// Page stores `chars`, `utf16`, and byte offsets in `u16`. A page can hold at
// most `MAX_CHARS + STEP` scalars before splitting, each at most 4 UTF-8 bytes.
const _: () = assert!((MAX_CHARS + STEP) * 4 <= u16::MAX as usize);

// All operations in one contiguous sequence have the same peer and the
// same difference between Lamport timestamp and counter. Intern that pair
// once. A page split can then retain exact operation IDs in eight bytes per
// run. A document with more than 2^16 distinct pairs uses the rich tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    counter: i32,
    source: u16,
    len: u16,
}

impl Run {
    fn part(self, offset: usize, len: usize) -> Run {
        Run {
            counter: self.counter + offset as i32,
            source: self.source,
            len: len as u16,
        }
    }
    fn contiguous(self, rhs: Self) -> bool {
        self.source == rhs.source && self.counter + self.len as i32 == rhs.counter
    }
}
type Source = (PeerID, u32);

#[derive(Debug, Default, Clone)]
struct Sources {
    last: Option<(Source, u16)>,
    sources: Vec<Source>,
    index: FxHashMap<Source, u16>,
}

impl Sources {
    const MAX_SOURCES: usize = (u16::MAX as usize) + 1;

    fn len(&self) -> usize {
        self.sources.len()
    }

    fn peer(&self, source: u16) -> PeerID {
        self.sources[source as usize].0
    }

    fn estimated_bytes(&self) -> usize {
        self.index.capacity() * 32 + self.sources.capacity() * std::mem::size_of::<Source>()
    }

    fn get(&mut self, id: IdFull) -> Option<u16> {
        let key = (id.peer, id.lamport.wrapping_sub(id.counter as u32));
        if let Some((k, i)) = self.last {
            if k == key {
                return Some(i);
            }
        }
        let i = if let Some(i) = self.index.get(&key) {
            *i
        } else {
            let i = u16::try_from(self.sources.len()).ok()?;
            self.sources.push(key);
            self.index.insert(key, i);
            i
        };
        self.last = Some((key, i));
        Some(i)
    }
    fn id(&self, run: Run) -> IdFull {
        let (peer, bias) = self.sources[run.source as usize];
        IdFull::new(peer, run.counter, bias.wrapping_add(run.counter as u32))
    }

    fn can_fit(&self, ids: impl Iterator<Item = IdFull>) -> bool {
        let remaining = Self::MAX_SOURCES - self.sources.len();
        let mut extra = FxHashSet::default();
        for id in ids {
            let key = (id.peer, id.lamport.wrapping_sub(id.counter as u32));
            if !self.index.contains_key(&key) && extra.insert(key) && extra.len() > remaining {
                return false;
            }
        }
        true
    }

    fn compact(&mut self, tree: &mut BTree<PageTree>) {
        if tree.is_empty() {
            *self = Self::default();
            return;
        }
        if self.sources.len() <= 64 {
            return;
        }
        let mut remap: Vec<Option<u16>> = vec![None; self.sources.len()];
        let mut new_sources = Self::default();
        for page in tree.iter() {
            for run in &page.runs {
                let old_idx = run.source as usize;
                if remap[old_idx].is_none() {
                    let key = self.sources[old_idx];
                    let new_idx = new_sources.sources.len() as u16;
                    new_sources.sources.push(key);
                    new_sources.index.insert(key, new_idx);
                    remap[old_idx] = Some(new_idx);
                }
            }
        }
        if new_sources.sources.len() == self.sources.len() {
            return;
        }
        let mut cursor = tree.first_leaf().map(|leaf| Cursor { leaf, offset: 0 });
        while let Some(c) = cursor {
            let next = tree.next_elem(c);
            if let Some(page) = tree.get_elem_mut(c.leaf) {
                for run in &mut page.runs {
                    run.source = remap[run.source as usize]
                        .expect("every live run source must be present in remap");
                }
            }
            cursor = next;
        }
        *self = new_sources;
    }
}

struct RunSlice<'a> {
    page: &'a Page,
    id_full: IdFull,
    entity_start: usize,
    chars: usize,
    byte_range: Range<usize>,
}

#[derive(Debug, Clone, Default)]
struct Page {
    text: String,
    runs: Vec<Run>,
    chars: u16,
    utf16: u16,
    // Cursor after the last insertion or at the beginning of the last
    // deletion. Keep all three offsets so a UTF-16 edit can reuse this
    // boundary for both the op ID and the UTF-8 string mutation.
    cursor: PageOffset,
}

#[derive(Debug, Default, Clone, Copy)]
struct PageOffset {
    chars: u16,
    utf16: u16,
    bytes: u16,
}

impl PageOffset {
    #[inline]
    fn units(self, unit: PosType) -> usize {
        (match unit {
            PosType::Bytes => self.bytes,
            PosType::Utf16 => self.utf16,
            PosType::Event if cfg!(feature = "wasm") => self.utf16,
            _ => self.chars,
        }) as usize
    }
    fn cache(self) -> PosCache {
        PosCache {
            bytes: self.bytes as i32,
            entity_len: self.chars as i32,
            unicode_len: self.chars as i32,
            utf16_len: self.utf16 as i32,
        }
    }
}

fn count_utf16(text: &str, chars: usize) -> usize {
    if text.len() == chars {
        chars
    } else {
        text.encode_utf16().count()
    }
}

impl Page {
    // Read coordinates round down inside a scalar. Mutations additionally
    // require that units(unit) equals the original position.
    fn locate(&self, pos: usize, unit: PosType) -> PageOffset {
        if self.text.len() == self.rle_len() {
            return PageOffset {
                chars: pos as u16,
                utf16: pos as u16,
                bytes: pos as u16,
            };
        }
        let end = PageOffset {
            chars: self.chars,
            utf16: self.utf16,
            bytes: self.text.len() as u16,
        };
        let len = end.units(unit);
        debug_assert!(pos <= len);
        if pos == len {
            return end;
        }
        let mut here = self.cursor;
        debug_assert!(
            self.text.is_char_boundary(here.bytes as usize)
                && here.chars <= self.chars
                && here.utf16 <= self.utf16
        );
        let at = here.units(unit);
        if at == pos {
            return here;
        }
        if at.abs_diff(pos) > pos.min(len - pos) {
            here = if pos < len - pos {
                PageOffset::default()
            } else {
                end
            };
        }
        if here.units(unit) > pos {
            for c in self.text[..here.bytes as usize].chars().rev() {
                here.chars -= 1;
                here.bytes -= c.len_utf8() as u16;
                here.utf16 -= c.len_utf16() as u16;
                if here.units(unit) <= pos {
                    break;
                }
            }
        } else {
            for c in self.text[here.bytes as usize..].chars() {
                let next = PageOffset {
                    chars: here.chars + 1,
                    bytes: here.bytes + c.len_utf8() as u16,
                    utf16: here.utf16 + c.len_utf16() as u16,
                };
                if next.units(unit) > pos {
                    break;
                }
                here = next;
            }
        }
        here
    }

    fn byte(&self, p: usize) -> usize {
        self.locate(p, PosType::Entity).bytes as usize
    }
    // A point on a boundary belongs to the run on the right.
    fn at(&self, p: usize) -> (usize, usize) {
        let mut offset = p;
        if p >= self.chars as usize {
            assert_eq!(self.chars as usize, p);
            return (self.runs.len(), 0);
        }
        if p > self.chars as usize / 2 {
            let mut back = self.chars as usize - p;
            for (i, r) in self.runs.iter().enumerate().rev() {
                if back <= r.len as usize {
                    return (i, r.len as usize - back);
                }
                back -= r.len as usize;
            }
        } else {
            for (i, r) in self.runs.iter().enumerate() {
                if offset < r.len as usize {
                    return (i, offset);
                }
                offset -= r.len as usize;
            }
        }
        unreachable!()
    }

    // A split usually leaves both halves nearly full. The next single
    // insertion should not double both arrays in every visited page.
    fn prepare_runs(&mut self) {
        let n = self.runs.len();
        if n >= 12 && n == self.runs.capacity() {
            self.runs.reserve_exact(n / 8 + 2)
        }
    }

    fn boundary(&mut self, pos: usize) -> usize {
        let (i, offset) = self.at(pos);
        if offset == 0 {
            return i;
        }
        let r = self.runs[i];
        self.runs[i].len = offset as u16;
        self.prepare_runs();
        self.runs
            .insert(i + 1, r.part(offset, r.len as usize - offset));
        i + 1
    }

    fn insert(&mut self, p: usize, s: &str, r: Run) {
        let at = self.locate(p, PosType::Entity);
        let i = self.boundary(p);
        let can_left = i > 0 && self.runs[i - 1].contiguous(r);
        let can_right = i < self.runs.len() && r.contiguous(self.runs[i]);
        if can_left {
            self.runs[i - 1].len += r.len;
            if can_right {
                let n = self.runs.remove(i).len;
                self.runs[i - 1].len += n;
            }
        } else if can_right {
            self.runs[i].counter = r.counter;
            self.runs[i].len += r.len;
        } else {
            self.prepare_runs();
            self.runs.insert(i, r);
        }
        if self.text.len() >= 128 && self.text.len() + s.len() > self.text.capacity() {
            self.text
                .reserve_exact(s.len() + (self.text.len() / 8).min(128));
        }
        let utf16 = count_utf16(s, r.len as usize) as u16;
        self.text.insert_str(at.bytes as usize, s);
        self.cursor = PageOffset {
            chars: at.chars + r.len,
            utf16: at.utf16 + utf16,
            bytes: at.bytes + s.len() as u16,
        };
        self.utf16 += utf16;
        self.chars += r.len;
    }

    fn delete(&mut self, p: usize, n: usize) {
        let from = self.locate(p, PosType::Entity);
        let to = self.locate(p + n, PosType::Entity);
        let left = self.boundary(p);
        let right = self.boundary(p + n);
        self.runs.drain(left..right);
        if left > 0 && left < self.runs.len() && self.runs[left - 1].contiguous(self.runs[left]) {
            let right = self.runs.remove(left);
            self.runs[left - 1].len += right.len;
        }
        self.text
            .replace_range(from.bytes as usize..to.bytes as usize, "");
        self.cursor = from;
        self.chars -= n as u16;
        if self.chars > 0
            && self.text.capacity() > 256
            && self.text.capacity() > 2 * self.text.len()
        {
            self.text.shrink_to_fit();
        }
        if self.chars > 0 && self.runs.capacity() > 24 && self.runs.capacity() > 2 * self.runs.len()
        {
            self.runs.shrink_to_fit();
        }
        self.utf16 -= to.utf16 - from.utf16;
    }
    fn split(&mut self) -> Option<Page> {
        if self.chars as usize <= MAX_CHARS && self.runs.len() <= MAX_RUNS {
            return None;
        }
        let mid = if self.runs.len() > MAX_RUNS {
            self.runs[..self.runs.len() / 2]
                .iter()
                .map(|r| r.len as usize)
                .sum()
        } else {
            self.rle_len() / 2
        };
        let split = self.boundary(mid);
        let at = self.locate(mid, PosType::Entity);
        let text = self.text.split_off(at.bytes as usize);
        let chars = self.chars - mid as u16;
        let utf16 = self.utf16 - at.utf16;
        self.cursor = at;
        self.chars -= chars;
        self.utf16 -= utf16;
        let runs = self.runs.split_off(split);
        self.text.shrink_to_fit();
        self.runs.shrink_to_fit();
        Some(Page {
            text,
            runs,
            chars,
            utf16,
            cursor: PageOffset::default(),
        })
    }
}

impl HasLength for Page {
    fn rle_len(&self) -> usize {
        self.chars as usize
    }
}
impl CanRemove for Page {
    fn can_remove(&self) -> bool {
        self.chars == 0
    }
}
impl TryInsert for Page {
    fn try_insert(&mut self, _: usize, elem: Self) -> Result<(), Self> {
        Err(elem)
    }
}
impl Mergeable for Page {
    fn can_merge(&self, _: &Self) -> bool {
        false
    }
    fn merge_left(&mut self, _: &Self) {
        unreachable!()
    }
    fn merge_right(&mut self, _: &Self) {
        unreachable!()
    }
}
impl Sliceable for Page {
    fn _slice(&self, range: Range<usize>) -> Self {
        let mut copy = self.clone();
        if range.end < copy.rle_len() {
            copy.delete(range.end, copy.rle_len() - range.end)
        }
        if range.start > 0 {
            copy.delete(0, range.start)
        }
        copy
    }
}
#[derive(Debug)]
struct PageTree;
impl_additive_btree!(
    PageTree, elem:Page,cache:PosCache,
    get_elem_cache:|e| PosCache{
        bytes:e.text.len() as i32,unicode_len:e.chars as i32,
        utf16_len:e.utf16 as i32,entity_len:e.chars as i32,
    },
    use_length_finder:|c| c.entity_len as usize,
);
#[derive(Debug, Clone, Default)]
pub(crate) struct PackedText {
    tree: BTree<PageTree>,
    sources: Sources,
    cache: Option<(LeafIndex, usize)>,
}

impl PackedText {
    pub fn len(&self, ty: PosType) -> usize {
        self.tree.root_cache().get_len(ty) as usize
    }
    /// Return the scalar offset for the op and the event offset for
    /// subscribers. The caller has already checked the bounds in `unit`.
    #[inline]
    pub fn edit_position(&self, p: usize, unit: PosType) -> Option<(usize, usize)> {
        let cache = self.tree.root_cache();
        let n = cache.get_len(unit);
        if n == cache.entity_len && n == cache.event_len() {
            return Some((p, p));
        }
        if p == n as usize {
            return Some((cache.entity_len as usize, cache.event_len() as usize));
        }
        let (at, ok) = self.position(p, unit);
        ok.then_some((at.entity_len as usize, at.event_len() as usize))
    }
    fn find(&self, pos: usize, end_ok: bool) -> Cursor {
        if let Some((leaf, base)) = self.cache {
            if base <= pos {
                let offset = pos - base;
                let n = self.tree.get_elem(leaf).unwrap().rle_len();
                if offset < n || (end_ok && offset == n) {
                    return Cursor { leaf, offset };
                }
            }
        }
        self.tree.query::<LengthFinder>(&pos).unwrap().cursor
    }
    /// Apply a plain-text delta atomically. Returns `false` without mutating
    /// `self` if the delta contains any style anchor or would overflow the
    /// `u16` source table, so the caller can promote to `Rich` cleanly.
    pub(crate) fn try_apply_delta(
        &mut self,
        richtext: &loro_delta::DeltaRope<RichtextStateChunk, ()>,
        mut out: Option<&mut crate::event::TextDiff>,
    ) -> bool {
        let mut non_empty_text = 0usize;
        for item in richtext.iter() {
            match item {
                loro_delta::DeltaItem::Retain { .. } => {}
                loro_delta::DeltaItem::Replace { value, .. } => match value {
                    RichtextStateChunk::Text(t) => {
                        if t.unicode_len() > 0 {
                            non_empty_text += 1;
                        }
                    }
                    _ => return false,
                },
            }
        }
        let text_ids = || {
            richtext.iter().filter_map(|item| match item {
                loro_delta::DeltaItem::Replace {
                    value: RichtextStateChunk::Text(t),
                    ..
                } if t.unicode_len() > 0 => Some(t.id_full()),
                _ => None,
            })
        };
        if self.sources.len().saturating_add(non_empty_text) > Sources::MAX_SOURCES
            && !self.sources.can_fit(text_ids())
        {
            self.compact_sources();
            if !self.sources.can_fit(text_ids()) {
                return false;
            }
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
                        let start = self.entity_index_to_event_index(at);
                        if start > event {
                            ans.push_retain(start - event, Default::default());
                        }
                        if *delete != 0 {
                            ans.push_delete(self.entity_index_to_event_index(at + delete) - start);
                        }
                        if n > 0 {
                            ans.push_insert(
                                crate::utils::string_slice::StringSlice::from(t.bytes().clone()),
                                Default::default(),
                            );
                        }
                        event = start + t.event_len() as usize;
                    }
                    if *delete != 0 {
                        self.delete(at, *delete);
                    }
                    if n > 0 {
                        assert!(self.insert(at, t.as_str(), n, t.id_full()));
                        at += n;
                    }
                }
            }
        }
        true
    }

    pub fn insert(&mut self, mut pos: usize, mut s: &str, mut n: usize, id: IdFull) -> bool {
        assert!(pos <= self.len(PosType::Entity));
        let source = match self.sources.get(id) {
            Some(source) => source,
            None => {
                self.compact_sources();
                let Some(source) = self.sources.get(id) else {
                    return false;
                };
                source
            }
        };
        let mut counter = id.counter;
        while n > 0 {
            let take = n.min(STEP);
            let (part, rest) = split_at_chars(s, n, take);
            let run = Run {
                counter,
                source,
                len: take as u16,
            };
            if self.tree.is_empty() {
                let mut p = Page::default();
                p.insert(0, part, run);
                let c = self.tree.push(p);
                self.cache = Some((c.leaf, 0))
            } else {
                let c = self.find(pos, true);
                self.cache = Some((c.leaf, pos - c.offset));
                self.tree.update_leaf(c.leaf, |p| {
                    p.insert(c.offset, part, run);
                    (true, p.split(), None)
                });
            }
            pos += take;
            s = rest;
            n -= take;
            counter += take as i32;
        }
        debug_assert!(s.is_empty());
        true
    }
    pub fn delete(&mut self, pos: usize, mut len: usize) {
        assert!(pos + len <= self.len(PosType::Entity));
        while len > 0 {
            let c = self.find(pos, false);
            let (live, _) = self.tree.update_leaf(c.leaf, |p| {
                let n = len.min(p.rle_len() - c.offset);
                p.delete(c.offset, n);
                len -= n;
                (true, None, None)
            });
            self.cache = live.then_some((c.leaf, pos - c.offset));
        }
        if self.tree.is_empty() {
            self.sources = Sources::default();
        }
    }

    pub(crate) fn compact_sources(&mut self) {
        self.sources.compact(&mut self.tree);
    }
    /// Walk runs covering entity range `[from, to)` in page order, maintaining
    /// a running byte/utf16 offset per page so non-ASCII pages stay O(page_bytes).
    /// Returns the `(leaf, base_entity_offset)` of the first visited leaf.
    fn for_each_run_in_range(
        &self,
        from: usize,
        to: usize,
        mut visit: impl FnMut(RunSlice<'_>),
    ) -> Option<(LeafIndex, usize)> {
        let mut first_leaf = None;
        let mut at = from;
        while at < to {
            let c = self.find(at, false);
            if first_leaf.is_none() {
                first_leaf = Some((c.leaf, at - c.offset));
            }
            let page = self.tree.get_elem(c.leaf).unwrap();
            let (i, mut off) = page.at(c.offset);
            let ascii = page.text.len() == page.chars as usize;
            let mut byte_pos = if ascii { c.offset } else { page.byte(c.offset) };
            for &r in &page.runs[i..] {
                let take = (to - at).min(r.len as usize - off);
                let byte_end = if ascii {
                    byte_pos + take
                } else {
                    byte_pos + unicode_to_utf8_index(&page.text[byte_pos..], take).unwrap()
                };
                visit(RunSlice {
                    page,
                    id_full: self.sources.id(r).inc(off as i32),
                    entity_start: at,
                    chars: take,
                    byte_range: byte_pos..byte_end,
                });
                at += take;
                if at == to {
                    return first_leaf;
                }
                off = 0;
                byte_pos = byte_end;
            }
        }
        first_leaf
    }

    pub fn delete_ranges(&mut self, from: usize, to: usize) -> EntityRanges {
        let mut out = EntityRanges::new();
        let first_leaf = self.for_each_run_in_range(from, to, |run| {
            let event_len = if cfg!(feature = "wasm") && run.page.chars != run.page.utf16 {
                count_utf16(&run.page.text[run.byte_range.clone()], run.chars)
            } else {
                run.chars
            };
            let id = run.id_full.id();
            match out.last_mut() {
                Some(x) if x.id_start.inc(x.entity_len() as i32) == id => {
                    x.entity_end += run.chars;
                    x.event_len += event_len;
                }
                _ => out.push(EntityRangeInfo {
                    id_start: id,
                    entity_start: run.entity_start,
                    entity_end: run.entity_start + run.chars,
                    event_len,
                }),
            }
        });
        if first_leaf.is_some() {
            self.cache = first_leaf;
        }
        out
    }

    pub fn id_position(&self, id: ID, event: bool) -> Option<usize> {
        let mut index = 0;
        for page in self.tree.iter() {
            let mut offset = 0;
            for &r in &page.runs {
                if self.sources.peer(r.source) == id.peer
                    && id.counter >= r.counter
                    && id.counter < r.counter + r.len as i32
                {
                    offset += (id.counter - r.counter) as usize;
                    return Some(
                        index
                            + if event && cfg!(feature = "wasm") && page.chars != page.utf16 {
                                page.locate(offset, PosType::Entity).utf16 as usize
                            } else {
                                offset
                            },
                    );
                }
                offset += r.len as usize
            }
            index += if event && cfg!(feature = "wasm") {
                page.utf16 as usize
            } else {
                page.chars as usize
            }
        }
        None
    }
    pub fn encoded_capacity(&self) -> usize {
        let runs = self.tree.iter().map(|p| p.runs.len()).sum::<usize>();
        self.len(PosType::Bytes)
            .saturating_add(runs.saturating_mul(4))
    }
    pub fn pages(&self) -> impl Iterator<Item = &str> + '_ {
        self.tree.iter().map(|p| p.text.as_str())
    }
    pub fn text_spans(&self) -> (String, Vec<usize>) {
        // A page can contain many unrelated edits. Preserve the run boundaries
        // visible to a callback that stops early, even across page splits.
        let text = self.plain_string();
        let ascii = text.len() == self.len(PosType::Entity);
        let mut chars = text.chars();
        let mut end = 0;
        let ends = self
            .spans()
            .map(|(_, n)| {
                if ascii {
                    end += n;
                } else {
                    chars.nth(n - 1).expect("nonempty run inside the text");
                    end = text.len() - chars.as_str().len();
                }
                end
            })
            .collect();
        (text, ends)
    }
    pub fn plain_string(&self) -> String {
        let mut out = String::with_capacity(self.len(PosType::Bytes));
        for p in self.tree.iter() {
            out.push_str(&p.text)
        }
        out
    }
    pub fn spans(&self) -> impl Iterator<Item = (IdFull, usize)> + '_ {
        let mut it = self.tree.iter().flat_map(|p| p.runs.iter()).peekable();
        std::iter::from_fn(move || {
            let r = *it.next()?;
            let mut n = r.len as usize;
            while let Some(next) = it.peek() {
                if next.source != r.source || next.counter != r.counter + n as i32 {
                    break;
                }
                n += next.len as usize;
                it.next();
            }
            Some((self.sources.id(r), n))
        })
    }
    pub fn chunks(&self) -> impl Iterator<Item = RichtextStateChunk> + '_ {
        self.tree.iter().flat_map(move |p| {
            let page = append_only_bytes::BytesSlice::from_bytes(p.text.as_bytes());
            let mut end = 0;
            p.runs.iter().map(move |r| {
                let start = end;
                end += if p.chars as usize == p.text.len() {
                    r.len as usize
                } else {
                    unicode_to_utf8_index(&p.text[start..], r.len as usize).unwrap()
                };
                RichtextStateChunk::new_text(page.slice_clone(start..end), self.sources.id(*r))
            })
        })
    }
    pub fn chunks_in_entity_range(&self, start: usize, n: usize) -> Vec<RichtextStateChunk> {
        if n == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.for_each_run_in_range(start, start + n, |run| {
            out.push(RichtextStateChunk::new_text(
                append_only_bytes::BytesSlice::from_bytes(
                    &run.page.text.as_bytes()[run.byte_range],
                ),
                run.id_full,
            ));
        });
        out
    }
    pub fn estimated_bytes(&self) -> usize {
        let pages = self
            .tree
            .iter()
            .map(|p| {
                std::mem::size_of::<Page>()
                    + 64
                    + p.text.capacity()
                    + p.runs.capacity() * std::mem::size_of::<Run>()
            })
            .sum::<usize>();
        pages + self.sources.estimated_bytes()
    }
}

/// Assemble one page at a time when loading text in document order.
#[derive(Default)]
pub(crate) struct PackedBuilder {
    state: PackedText,
    page: Page,
}

impl PackedBuilder {
    fn flush(&mut self) {
        if self.page.chars > 0 {
            let mut page = std::mem::take(&mut self.page);
            page.text.shrink_to_fit();
            page.runs.shrink_to_fit();
            self.state.tree.push(page);
        }
    }
    pub fn push(&mut self, mut s: &str, mut n: usize, id: IdFull) -> bool {
        let Some(source) = self.state.sources.get(id) else {
            return false;
        };
        let mut counter = id.counter;
        while n > 0 {
            if self.page.runs.len() == MAX_RUNS || self.page.rle_len() == MAX_CHARS {
                self.flush()
            }
            let take = n.min(MAX_CHARS - self.page.rle_len());
            let (part, rest) = split_at_chars(s, n, take);
            self.page.insert(
                self.page.rle_len(),
                part,
                Run {
                    counter,
                    source,
                    len: take as u16,
                },
            );
            s = rest;
            n -= take;
            counter += take as i32;
        }
        true
    }
    pub fn finish(mut self) -> PackedText {
        self.flush();
        self.state
    }
}
// Sum all coordinates on the way to a page, then scan at most one page.
// Read queries round a partial code point down. Edit validation requires exact.
struct Locate {
    prefix: PosCache,
    left: usize,
    unit: PosType,
}
impl generic_btree::Query<PageTree> for Locate {
    type QueryArg = (usize, PosType);
    fn init(&(left, unit): &Self::QueryArg) -> Self {
        Self {
            prefix: PosCache::default(),
            left,
            unit,
        }
    }
    fn find_node(
        &mut self,
        _: &Self::QueryArg,
        children: &[generic_btree::Child<PageTree>],
    ) -> generic_btree::FindResult {
        for (i, c) in children.iter().enumerate() {
            let n = c.cache().get_len(self.unit) as usize;
            if self.left < n {
                return generic_btree::FindResult::new_found(i, self.left);
            }
            self.left -= n;
            self.prefix += *c.cache();
        }
        unreachable!("query inside document")
    }
    fn confirm_elem(&mut self, _: &Self::QueryArg, p: &Page) -> (usize, bool) {
        let here = p.locate(self.left, self.unit);
        self.prefix += here.cache();
        (here.chars as usize, here.units(self.unit) == self.left)
    }
}

impl PackedText {
    fn position(&self, index: usize, unit: PosType) -> (PosCache, bool) {
        let len = self.len(unit);
        if index >= len {
            return (*self.tree.root_cache(), index == len);
        }
        if index == 0 {
            return (Default::default(), true);
        }
        let (q, path) = self.tree.query_with_finder_return::<Locate>(&(index, unit));
        (path.prefix, q.unwrap().found)
    }
    fn convert(&self, index: usize, src: PosType, target: PosType) -> usize {
        let from = self.len(src);
        if index >= from {
            return self.len(target);
        }
        if from == self.len(PosType::Unicode) && self.len(target) == from {
            return index;
        }
        self.position(index, src).0.get_len(target) as usize
    }
    pub(crate) fn len_event(&self) -> usize {
        self.len(PosType::Event)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }
    pub(crate) fn event_index_to_index(&self, i: usize, t: PosType) -> usize {
        self.convert(i, PosType::Event, t)
    }
    pub(crate) fn index_to_event_index(&self, i: usize, t: PosType) -> usize {
        if t == PosType::Event {
            return i;
        }
        self.convert(i, t, PosType::Event)
    }
    pub(crate) fn event_index_to_unicode_index(&self, i: usize) -> usize {
        self.convert(i, PosType::Event, PosType::Unicode)
    }
    pub(crate) fn entity_index_to_event_index(&self, i: usize) -> usize {
        self.convert(i, PosType::Entity, PosType::Event)
    }
    pub(crate) fn validate_boundary(&self, pos: usize, t: PosType) -> loro_common::LoroResult<()> {
        let n = self.len(t);
        if pos >= n || n == self.len(PosType::Entity) || self.position(pos, t).1 {
            return Ok(());
        }
        Err(t.boundary_error(pos))
    }
    pub(crate) fn get_stable_position_at_event_index(&self, i: usize, t: PosType) -> Option<ID> {
        if i >= self.len(t) {
            return None;
        }
        let (q, _) = self.tree.query_with_finder_return::<Locate>(&(i, t));
        let q = q.filter(|q| q.found)?;
        let p = self.tree.get_elem(q.cursor.leaf)?;
        let (k, off) = p.at(q.cursor.offset);
        Some(self.sources.id(p.runs[k]).id().inc(off as i32))
    }
    pub(crate) fn get_char_by_event_index(&self, i: usize) -> Result<char, ()> {
        if i >= self.len_event() {
            return Err(());
        }
        let c = self.find(self.event_index_to_unicode_index(i), false);
        let p = self.tree.get_elem(c.leaf).unwrap();
        p.text[p.byte(c.offset)..].chars().next().ok_or(())
    }
    fn range_string(&self, a: usize, b: usize, t: PosType) -> String {
        let from = self.position(a, t).0;
        let to = self.position(b, t).0;
        if from.entity_len >= to.entity_len {
            return String::new();
        }
        let mut out = String::with_capacity((to.bytes - from.bytes) as usize);
        let start = self.find(from.entity_len as usize, false);
        let end = self.find(to.entity_len as usize, true);
        for span in self.tree.iter_range(start..end) {
            let p = span.elem;
            let a = p.byte(span.start.unwrap_or(0));
            let b = p.byte(span.end.unwrap_or(p.rle_len()));
            out.push_str(&p.text[a..b])
        }
        out
    }
    pub(crate) fn get_text_slice_by_event_index(
        &self,
        i: usize,
        n: usize,
    ) -> loro_common::LoroResult<String> {
        Ok(self.range_string(i, i + n, PosType::Event))
    }
    pub(crate) fn slice_delta(
        &self,
        a: usize,
        b: usize,
        t: PosType,
    ) -> loro_common::LoroResult<Vec<(String, crate::delta::StyleMeta)>> {
        if b < a {
            return Err(loro_common::LoroError::EndIndexLessThanStartIndex { start: a, end: b });
        }
        if a == b {
            return Ok(Vec::new());
        }
        let len = self.len(t);
        if b > len {
            return Err(loro_common::LoroError::OutOfBound {
                pos: b,
                len,
                info: format!("Position: {b}, Len: {len}").into_boxed_str(),
            });
        }
        self.validate_boundary(a, t)?;
        self.validate_boundary(b, t)?;
        Ok(vec![(self.range_string(a, b, t), Default::default())])
    }
    pub(crate) fn to_text_delta(&self) -> Vec<crate::handler::TextDelta> {
        if self.is_empty() {
            return Vec::new();
        }
        vec![crate::handler::TextDelta::Insert {
            insert: self.plain_string(),
            attributes: None,
        }]
    }
    pub(crate) fn get_richtext_value(&self) -> loro_common::LoroValue {
        if self.is_empty() {
            return Vec::<loro_common::LoroValue>::new().into();
        }
        let mut x = FxHashMap::default();
        x.insert(
            String::from("insert"),
            loro_common::LoroValue::from(self.plain_string()),
        );
        vec![loro_common::LoroValue::Map(x.into())].into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify(p: &PackedText, expected: &[(char, IdFull)]) {
        p.tree.check();
        let s: String = expected.iter().map(|&(c, _)| c).collect();
        assert_eq!(p.plain_string(), s);
        assert_eq!(p.len(PosType::Bytes), s.len());
        assert_eq!(p.len(PosType::Unicode), expected.len());
        assert_eq!(p.len(PosType::Utf16), s.encode_utf16().count());
        let ids = p
            .spans()
            .flat_map(|(id, n)| (0..n).map(move |j| id.inc(j as i32)));
        assert!(ids.eq(expected.iter().map(|&(_, id)| id)));
        for page in p.tree.iter() {
            assert_eq!(page.text.chars().count(), page.rle_len());
            assert_eq!(page.text.encode_utf16().count(), page.utf16 as usize);
            assert!(page.text.is_char_boundary(page.cursor.bytes as usize));
            assert_eq!(
                page.text[..page.cursor.bytes as usize].chars().count(),
                page.cursor.chars as usize
            );
            assert_eq!(
                page.text[..page.cursor.bytes as usize]
                    .encode_utf16()
                    .count(),
                page.cursor.utf16 as usize
            );
            assert_eq!(
                page.runs.iter().map(|r| r.len as usize).sum::<usize>(),
                page.rle_len()
            );
        }
        let mut bytes = 0;
        let mut units = 0;
        for (i, &(ch, id)) in expected.iter().enumerate() {
            if i % 277 == 0 || i + 1 == expected.len() {
                assert_eq!(p.convert(i, PosType::Unicode, PosType::Utf16), units);
                assert_eq!(p.convert(units, PosType::Utf16, PosType::Bytes), bytes);
                assert_eq!(p.convert(bytes, PosType::Bytes, PosType::Unicode), i);
                assert_eq!(
                    p.get_stable_position_at_event_index(i, PosType::Entity),
                    Some(id.id())
                );
                assert_eq!(p.id_position(id.id(), false), Some(i));
                assert_eq!(
                    p.range_string(i, (i + 1).min(expected.len()), PosType::Unicode),
                    ch.to_string()
                );
                if ch.len_utf8() > 1 {
                    assert!(p.validate_boundary(bytes + 1, PosType::Bytes).is_err())
                }
                if ch.len_utf16() > 1 {
                    assert!(p.validate_boundary(units + 1, PosType::Utf16).is_err())
                }
            }
            bytes += ch.len_utf8();
            units += ch.len_utf16();
        }
    }

    #[test]
    fn editing_boundaries_survive_cursor_moves_in_both_directions() {
        let mut page = Page::default();
        let mut counter = 0;
        for (at, s) in [(0, "字🦊é0🙌"), (2, "x😃y"), (1, "你好"), (10, "a")] {
            let len = s.chars().count() as u16;
            page.insert(
                at,
                s,
                Run {
                    counter,
                    source: 0,
                    len,
                },
            );
            counter += i32::from(len);
            let mut units = 0;
            for (i, (byte, c)) in page.text.char_indices().enumerate() {
                let expected = PageOffset {
                    bytes: byte as u16,
                    chars: i as u16,
                    utf16: units,
                }
                .cache();
                for j in 0..c.len_utf8() {
                    assert_eq!(page.locate(byte + j, PosType::Bytes).cache(), expected);
                }
                for j in 0..c.len_utf16() {
                    assert_eq!(
                        page.locate(units as usize + j, PosType::Utf16).cache(),
                        expected
                    );
                }
                assert_eq!(page.locate(i, PosType::Entity).cache(), expected);
                units += c.len_utf16() as u16;
            }
        }
        page.delete(2, 3);
        assert_eq!(page.text, "字你😃yé0🙌a");
        assert_eq!(page.cursor.chars, 2);
        assert_eq!(page.cursor.bytes, 6);
        assert_eq!(page.cursor.utf16, 2);
    }

    #[test]
    fn pages_keep_ids_and_all_position_units_after_splits_and_drains() {
        let mut tree = PackedText::default();
        let mut expected = Vec::new();
        let mut seed = 132871u32;
        let mut rand = |n: usize| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed as usize % n
        };
        let mut counters = [0; 3];
        let mut time = 0;
        for step in 0..1200 {
            let pos = rand(expected.len() + 1);
            if step % 4 == 3 && pos < expected.len() {
                let end = (pos + 1 + rand(28)).min(expected.len());
                let ranges = tree.delete_ranges(pos, end);
                let ids = ranges
                    .iter()
                    .flat_map(|r| (0..r.entity_len()).map(move |i| r.id_start.inc(i as i32)));
                assert!(ids.eq(expected[pos..end]
                    .iter()
                    .map(|(_, id): &(char, IdFull)| id.id())));
                tree.delete(pos, end - pos);
                expected.drain(pos..end);
            } else {
                let writer = rand(3);
                let id = IdFull::new(1 + writer as u64, counters[writer], time);
                let s = if step == 0 {
                    "🦊中a".repeat(MAX_CHARS)
                } else {
                    ["a", "bc", "文🦊", "é", "🇨🇳", "ab\u{301}"][rand(6)].into()
                };
                let n = s.chars().count();
                assert!(tree.insert(pos, &s, n, id));
                expected.splice(
                    pos..pos,
                    s.chars().enumerate().map(|(i, c)| (c, id.inc(i as i32))),
                );
                counters[writer] += n as i32;
                time += n as u32;
            }
            if step % 100 == 0 {
                verify(&tree, &expected)
            }
        }
        verify(&tree, &expected);
        tree.delete(0, expected.len());
        verify(&tree, &[]);
        assert!(tree.insert(0, "🦊", 1, IdFull::new(17, 0, 0)));
        assert_eq!(tree.get_char_by_event_index(0), Ok('🦊'));
    }

    #[test]
    fn compact_sources_reclaims_dead_entries_after_real_deletes() {
        let mut tree = PackedText::default();
        for i in 0..80u64 {
            assert!(tree.insert(i as usize, "a", 1, IdFull::new(i + 1, 0, 0)));
        }
        assert_eq!(tree.sources.len(), 80);

        tree.delete(0, 78);
        assert_eq!(tree.sources.len(), 80);
        tree.compact_sources();
        assert_eq!(tree.sources.len(), 2);
        verify(
            &tree,
            &[('a', IdFull::new(79, 0, 0)), ('a', IdFull::new(80, 0, 0))],
        );

        tree.delete(0, 2);
        assert_eq!(tree.sources.len(), 0);
        let next = IdFull::new(999, 0, 0);
        assert!(tree.insert(0, "y", 1, next));
        verify(&tree, &[('y', next)]);
    }

    #[cfg(not(miri))]
    #[test]
    fn source_exhaustion_compacts_dead_sources_and_handles_full_live_table() {
        use append_only_bytes::BytesSlice;
        use loro_delta::{DeltaItem, DeltaRope};

        let mut tree = PackedText::default();
        for i in 0..Sources::MAX_SOURCES as u64 {
            assert!(tree.insert(i as usize, "a", 1, IdFull::new(i + 1, 0, 0)));
        }
        let len_before = tree.len(PosType::Entity);
        assert_eq!(len_before, Sources::MAX_SOURCES);
        assert_eq!(tree.sources.len(), Sources::MAX_SOURCES);

        // When all 65,536 source slots are live, both insert and try_apply_delta fail without mutating.
        assert!(!tree.insert(0, "z", 1, IdFull::new(u64::MAX, 0, 0)));
        assert_eq!(tree.len(PosType::Entity), len_before);

        let mut full_delta = DeltaRope::new();
        full_delta.push(DeltaItem::Replace {
            value: RichtextStateChunk::new_text(
                BytesSlice::from_bytes(b"z"),
                IdFull::new(u64::MAX, 0, 0),
            ),
            attr: (),
            delete: 0,
        });
        assert!(!tree.try_apply_delta(&full_delta, None));
        assert_eq!(tree.len(PosType::Entity), len_before);

        // Deleting a live run frees its slot on the next overflow via `insert`.
        tree.delete(0, 1);
        assert!(tree.insert(0, "x", 1, IdFull::new(u64::MAX - 1, 0, 0)));
        assert_eq!(tree.len(PosType::Entity), len_before);
        assert_eq!(tree.sources.len(), Sources::MAX_SOURCES);

        // Deleting another run lets `try_apply_delta` compact dead sources and succeed.
        tree.delete(1, 1);
        let mut delta = DeltaRope::new();
        delta.push(DeltaItem::Replace {
            value: RichtextStateChunk::new_text(
                BytesSlice::from_bytes(b"b"),
                IdFull::new(u64::MAX - 2, 0, 0),
            ),
            attr: (),
            delete: 0,
        });
        assert!(tree.try_apply_delta(&delta, None));
        assert_eq!(tree.len(PosType::Entity), len_before);
        assert_eq!(tree.sources.len(), Sources::MAX_SOURCES);

        // Clearing the tree resets `sources` completely.
        tree.delete(0, len_before);
        assert_eq!(tree.sources.len(), 0);
    }

    #[cfg(not(miri))]
    #[test]
    fn source_compaction_preserves_last_source_index_across_multiple_runs() {
        let mut tree = PackedText::default();
        // Fill all 65,536 source slots with alternating peers so source index u16::MAX
        // (65535) belongs to peer 2.
        for i in 0..Sources::MAX_SOURCES {
            let peer = if i % 2 == 0 { 1 } else { 2 };
            let id = IdFull::new(peer, i as i32, (i as u32) * 2);
            assert!(tree.insert(i, "a", 1, id));
        }
        assert_eq!(tree.sources.len(), Sources::MAX_SOURCES);
        // Append 2048 more characters from the exact same source (index u16::MAX) so it
        // spans multiple leaves/runs.
        let last_idx = Sources::MAX_SOURCES - 1;
        let last_base = IdFull::new(2, last_idx as i32, (last_idx as u32) * 2);
        let tail = "b".repeat(2048);
        assert!(tree.insert(
            Sources::MAX_SOURCES,
            &tail,
            2048,
            IdFull::new(2, last_base.counter + 1, last_base.lamport + 1),
        ));
        assert_eq!(tree.sources.len(), Sources::MAX_SOURCES);

        // Trigger compaction via a brand-new 3rd peer on a full table: must fail cleanly
        // without corrupting any run's source index (especially source 65535).
        assert!(!tree.insert(0, "x", 1, IdFull::new(3, 0, 0)));

        let verify_tail_author = |tree: &PackedText| {
            let mut checked = 0usize;
            for chunk in tree.chunks() {
                if let RichtextStateChunk::Text(t) = chunk {
                    let b_count = t.bytes().iter().filter(|&&b| b == b'b').count();
                    if b_count > 0 {
                        let id = t.id_full();
                        assert_eq!(
                            id.peer, 2,
                            "source u16::MAX run was corrupted to peer {}",
                            id.peer
                        );
                        checked += b_count;
                    }
                }
            }
            assert_eq!(checked, 2048);
        };
        verify_tail_author(&tree);

        // Also delete an earlier source so compaction actually rewrites all runs and
        // remaps source u16::MAX across multiple leaves.
        tree.delete(0, 1);
        assert!(tree.insert(0, "x", 1, IdFull::new(3, 0, 0)));
        verify_tail_author(&tree);
    }
}
