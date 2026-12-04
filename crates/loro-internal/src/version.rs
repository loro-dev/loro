mod frontiers;
pub use frontiers::Frontiers;

use crate::{
    id::{Counter, ID},
    oplog::AppDag,
    span::{CounterSpan, IdSpan},
    LoroError, PeerID,
};
use loro_common::{HasCounter, HasCounterSpan, HasIdSpan, HasLamportSpan, IdFull, IdSpanVector};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    ops::{ControlFlow, Deref, DerefMut},
};

/// [VersionVector](https://en.wikipedia.org/wiki/Version_vector)
/// is a map from [PeerID] to [Counter]. Its a right-open interval.
///
/// i.e. a [VersionVector] of `{A: 1, B: 2}` means that A has 1 atomic op and B has 2 atomic ops,
/// thus ID of `{client: A, counter: 1}` is out of the range.
//
// NOTE: though normally it doesn't make sense to have an entry with counter = 0, but it can be 0 in certain cases.
// Like, when using start_vv and end_vv to mark the version range, start_vv may have an entry with counter = 0.
#[repr(transparent)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionVector(FxHashMap<PeerID, Counter>);

#[repr(transparent)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionRange(pub(crate) FxHashMap<PeerID, (Counter, Counter)>);

#[macro_export]
macro_rules! version_range {
    ($($peer:expr => ($start:expr, $end:expr)),* $(,)?) => {{
        let mut map = ::rustc_hash::FxHashMap::default();
        $(
            map.insert($peer, ($start, $end));
        )*
        $crate::version::VersionRange::from_map(map)
    }};
}

impl VersionRange {
    pub fn new() -> Self {
        Self(Default::default())
    }

    pub fn from_map(map: FxHashMap<PeerID, (Counter, Counter)>) -> Self {
        Self(map)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PeerID, &(Counter, Counter))> + '_ {
        self.0.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&PeerID, &mut (Counter, Counter))> + '_ {
        self.0.iter_mut()
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    pub fn get(&self, peer: &PeerID) -> Option<&(Counter, Counter)> {
        self.0.get(peer)
    }

    pub fn insert(&mut self, peer: PeerID, start: Counter, end: Counter) {
        self.0.insert(peer, (start, end));
    }

    pub fn from_vv(vv: &VersionVector) -> Self {
        let mut ans = Self::new();
        for (peer, counter) in vv.iter() {
            let counter = normalize_vv_counter(*counter);
            if counter > 0 {
                ans.insert(*peer, 0, counter);
            }
        }
        ans
    }

    pub fn contains_ops_between(&self, vv_a: &VersionVector, vv_b: &VersionVector) -> bool {
        for span in vv_a.sub_iter(vv_b) {
            if !self.contains_id_span(IdSpan::new(
                span.peer,
                span.counter.start.saturating_sub(1),
                span.counter.end,
            )) {
                return false;
            }
        }

        for span in vv_b.sub_iter(vv_a) {
            if !self.contains_id_span(IdSpan::new(
                span.peer,
                span.counter.start.saturating_sub(1),
                span.counter.end,
            )) {
                return false;
            }
        }

        true
    }

    pub fn has_overlap_with(&self, mut span: IdSpan) -> bool {
        span.normalize_();
        if let Some((start, end)) = self.get(&span.peer) {
            start < &span.counter.end && end > &span.counter.start
        } else {
            false
        }
    }

    pub fn contains_id(&self, id: ID) -> bool {
        if let Some((start, end)) = self.get(&id.peer) {
            start <= &id.counter && end > &id.counter
        } else {
            false
        }
    }

    pub fn contains_id_span(&self, mut span: IdSpan) -> bool {
        span.normalize_();
        if let Some((start, end)) = self.get(&span.peer) {
            start <= &span.counter.start && end >= &span.counter.end
        } else {
            false
        }
    }

    pub fn extends_to_include_id_span(&mut self, mut span: IdSpan) {
        span.normalize_();
        if let Some((start, end)) = self.0.get_mut(&span.peer) {
            *start = (*start).min(span.counter.start);
            *end = (*end).max(span.counter.end);
        } else {
            self.insert(span.peer, span.counter.start, span.counter.end);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn inner(&self) -> &FxHashMap<PeerID, (Counter, Counter)> {
        &self.0
    }
}

/// Immutable version vector
///
/// It has O(1) clone time and O(logN) insert/delete/lookup time.
///
/// It's more memory efficient than [VersionVector] when the version vector
/// can be created from cloning and modifying other similar version vectors.
const IM_VV_INLINE_CAP: usize = 4;

type ImVvHeapMap = imbl::GenericHashMap<
    PeerID,
    Counter,
    rustc_hash::FxBuildHasher,
    imbl::shared_ptr::DefaultSharedPtr,
>;

#[derive(Debug, Clone)]
enum ImVersionVectorInner {
    Inline(SmallVec<[(PeerID, Counter); IM_VV_INLINE_CAP]>),
    Heap(ImVvHeapMap),
}

impl Default for ImVersionVectorInner {
    fn default() -> Self {
        Self::Inline(SmallVec::new())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ImVersionVector(ImVersionVectorInner);

pub enum ImVersionVectorIter<'a> {
    Inline(std::slice::Iter<'a, (PeerID, Counter)>),
    Heap(imbl::hashmap::Iter<'a, PeerID, Counter, imbl::shared_ptr::DefaultSharedPtr>),
}

impl std::fmt::Debug for ImVersionVectorIter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImVersionVectorIter").finish()
    }
}

impl<'a> Iterator for ImVersionVectorIter<'a> {
    type Item = (&'a PeerID, &'a Counter);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline(iter) => iter.next().map(|(k, v)| (k, v)),
            Self::Heap(iter) => iter.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Inline(iter) => iter.size_hint(),
            Self::Heap(iter) => iter.size_hint(),
        }
    }
}

impl ExactSizeIterator for ImVersionVectorIter<'_> {}
impl std::iter::FusedIterator for ImVersionVectorIter<'_> {}

impl Serialize for ImVersionVector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.len()))?;
        for (k, v) in self.iter() {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ImVersionVector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ImVvVisitor;
        impl<'de> serde::de::Visitor<'de> for ImVvVisitor {
            type Value = ImVersionVector;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a version vector map")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut vv = ImVersionVector::new();
                while let Some((k, v)) = access.next_entry::<PeerID, Counter>()? {
                    vv.insert(k, v);
                }
                Ok(vv)
            }
        }
        deserializer.deserialize_map(ImVvVisitor)
    }
}

impl FromIterator<(PeerID, Counter)> for ImVersionVector {
    fn from_iter<T: IntoIterator<Item = (PeerID, Counter)>>(iter: T) -> Self {
        let mut vv = Self::new();
        for (k, v) in iter {
            vv.insert(k, v);
        }
        vv
    }
}

#[inline]
fn normalize_vv_counter(counter: Counter) -> Counter {
    counter.max(0)
}

#[inline]
fn last_id_to_vv_end(id: ID) -> Counter {
    id.counter.saturating_add(1).max(0)
}

impl ImVersionVector {
    pub fn new() -> Self {
        Self(Default::default())
    }

    #[cfg(test)]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (ImVersionVectorInner::Heap(a), ImVersionVectorInner::Heap(b)) => a.ptr_eq(b),
            _ => false,
        }
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        match &self.0 {
            ImVersionVectorInner::Inline(_) => 0,
            ImVersionVectorInner::Heap(m) => m.len().saturating_mul(
                std::mem::size_of::<PeerID>() + std::mem::size_of::<Counter>() + 16,
            ),
        }
    }

    pub fn clear(&mut self) {
        self.0 = ImVersionVectorInner::Inline(SmallVec::new());
    }

    pub fn get(&self, key: &PeerID) -> Option<&Counter> {
        match &self.0 {
            ImVersionVectorInner::Inline(entries) => {
                entries.iter().find(|(p, _)| p == key).map(|(_, c)| c)
            }
            ImVersionVectorInner::Heap(map) => map.get(key),
        }
    }

    pub fn get_mut(&mut self, key: &PeerID) -> Option<&mut Counter> {
        match &mut self.0 {
            ImVersionVectorInner::Inline(entries) => {
                entries.iter_mut().find(|(p, _)| p == key).map(|(_, c)| c)
            }
            ImVersionVectorInner::Heap(map) => map.get_mut(key),
        }
    }

    pub fn insert(&mut self, k: PeerID, v: Counter) {
        if self.get(&k).copied() == Some(v) {
            return;
        }
        match &mut self.0 {
            ImVersionVectorInner::Inline(entries) => {
                if let Some((_, existing)) = entries.iter_mut().find(|(p, _)| *p == k) {
                    *existing = v;
                    return;
                }
                if entries.len() < IM_VV_INLINE_CAP {
                    entries.push((k, v));
                    return;
                }
                let mut heap = ImVvHeapMap::default();
                for (ek, ev) in entries.drain(..) {
                    heap.insert(ek, ev);
                }
                heap.insert(k, v);
                self.0 = ImVersionVectorInner::Heap(heap);
            }
            ImVersionVectorInner::Heap(map) => {
                map.insert(k, v);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            ImVersionVectorInner::Inline(entries) => entries.is_empty(),
            ImVersionVectorInner::Heap(map) => map.is_empty(),
        }
    }

    pub fn iter(&self) -> ImVersionVectorIter<'_> {
        match &self.0 {
            ImVersionVectorInner::Inline(entries) => ImVersionVectorIter::Inline(entries.iter()),
            ImVersionVectorInner::Heap(map) => ImVersionVectorIter::Heap(map.iter()),
        }
    }

    pub fn remove(&mut self, k: &PeerID) -> Option<Counter> {
        match &mut self.0 {
            ImVersionVectorInner::Inline(entries) => {
                let pos = entries.iter().position(|(p, _)| p == k)?;
                Some(entries.swap_remove(pos).1)
            }
            ImVersionVectorInner::Heap(map) => map.remove(k),
        }
    }

    pub fn len(&self) -> usize {
        match &self.0 {
            ImVersionVectorInner::Inline(entries) => entries.len(),
            ImVersionVectorInner::Heap(map) => map.len(),
        }
    }

    pub fn contains_key(&self, k: &PeerID) -> bool {
        match &self.0 {
            ImVersionVectorInner::Inline(entries) => entries.iter().any(|(p, _)| p == k),
            ImVersionVectorInner::Heap(map) => map.contains_key(k),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).unwrap()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, LoroError> {
        let vv = VersionVector::decode(bytes)?;
        Ok(Self::from_vv(&vv))
    }

    pub fn to_vv(&self) -> VersionVector {
        VersionVector(self.iter().map(|(&k, &v)| (k, v)).collect())
    }

    pub fn from_vv(vv: &VersionVector) -> Self {
        vv.0.iter().map(|(&k, &v)| (k, v)).collect()
    }

    pub fn extend_to_include_vv<'a>(
        &mut self,
        vv: impl Iterator<Item = (&'a PeerID, &'a Counter)>,
    ) {
        for (&client_id, &counter) in vv {
            let counter = normalize_vv_counter(counter);
            if counter == 0 {
                continue;
            }

            // `get_mut` would copy the path to the entry even when nothing changes, and every
            // DAG node keeps one of these maps.
            if self.get(&client_id).is_none_or(|my| *my < counter) {
                self.insert(client_id, counter);
            }
        }
    }

    #[inline]
    pub fn merge(&mut self, other: &Self) {
        self.extend_to_include_vv(other.iter());
    }

    #[inline]
    pub fn merge_vv(&mut self, other: &VersionVector) {
        self.extend_to_include_vv(other.0.iter());
    }

    #[inline]
    pub fn set_last(&mut self, id: ID) {
        let end = last_id_to_vv_end(id);
        if end == 0 {
            self.remove(&id.peer);
        } else {
            self.insert(id.peer, end);
        }
    }

    pub fn extend_to_include_last_id(&mut self, id: ID) {
        let end = last_id_to_vv_end(id);
        if end == 0 {
            return;
        }

        if let Some(&counter) = self.get(&id.peer) {
            let normalized = normalize_vv_counter(counter);
            let target = normalized.max(end);
            if target != counter {
                self.insert(id.peer, target);
            }
        } else {
            self.insert(id.peer, end);
        }
    }

    pub(crate) fn includes_id(&self, x: ID) -> bool {
        if self.is_empty() || x.counter < 0 {
            return false;
        }

        normalize_vv_counter(self.get(&x.peer).copied().unwrap_or(0)) > x.counter
    }
}

impl PartialEq for VersionVector {
    fn eq(&self, other: &Self) -> bool {
        self.iter().all(|(client, counter)| {
            normalize_vv_counter(*other.get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
        }) && other.iter().all(|(client, counter)| {
            normalize_vv_counter(*self.get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
        })
    }
}

impl Eq for VersionVector {}

impl PartialEq for ImVersionVector {
    fn eq(&self, other: &Self) -> bool {
        self.iter().all(|(client, counter)| {
            normalize_vv_counter(*other.get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
        }) && other.iter().all(|(client, counter)| {
            normalize_vv_counter(*self.get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
        })
    }
}

impl Eq for ImVersionVector {}

impl Deref for VersionVector {
    type Target = FxHashMap<PeerID, Counter>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct VersionVectorDiff {
    /// The spans that the `left` side needs to retreat to reach the `right` side
    ///
    /// these spans are included in the left, but not in the right
    pub retreat: IdSpanVector,
    /// The spans that the `left` side needs to forward to reach the `right` side
    ///
    /// these spans are included in the right, but not in the left
    pub forward: IdSpanVector,
}

impl VersionVectorDiff {
    #[inline]
    pub fn merge_left(&mut self, span: IdSpan) {
        merge(&mut self.retreat, span);
    }

    #[inline]
    pub fn merge_right(&mut self, span: IdSpan) {
        merge(&mut self.forward, span);
    }

    #[inline]
    pub fn subtract_start_left(&mut self, span: IdSpan) {
        subtract_start(&mut self.retreat, span);
    }

    #[inline]
    pub fn subtract_start_right(&mut self, span: IdSpan) {
        subtract_start(&mut self.forward, span);
    }

    pub fn get_id_spans_left(&self) -> impl Iterator<Item = IdSpan> + '_ {
        self.retreat.iter().map(|(peer, span)| IdSpan {
            peer: *peer,
            counter: *span,
        })
    }

    pub fn get_id_spans_right(&self) -> impl Iterator<Item = IdSpan> + '_ {
        self.forward.iter().map(|(peer, span)| IdSpan {
            peer: *peer,
            counter: *span,
        })
    }
}

fn subtract_start(m: &mut FxHashMap<PeerID, CounterSpan>, target: IdSpan) {
    if let Some(span) = m.get_mut(&target.peer) {
        if span.start < target.counter.end {
            span.start = target.counter.end;
        }
    }
}

fn merge(m: &mut FxHashMap<PeerID, CounterSpan>, mut target: IdSpan) {
    target.normalize_();
    if let Some(span) = m.get_mut(&target.peer) {
        span.start = span.start.min(target.counter.start);
        span.end = span.end.max(target.counter.end);
    } else {
        m.insert(target.peer, target.counter);
    }
}

impl PartialOrd for VersionVector {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        let mut self_greater = true;
        let mut other_greater = true;
        let mut eq = true;
        for (client_id, other_end) in other.iter() {
            let other_end = normalize_vv_counter(*other_end);
            if let Some(self_end) = self.get(client_id) {
                let self_end = normalize_vv_counter(*self_end);
                if self_end < other_end {
                    self_greater = false;
                    eq = false;
                }
                if self_end > other_end {
                    other_greater = false;
                    eq = false;
                }
            } else if other_end > 0 {
                self_greater = false;
                eq = false;
            }
        }

        for (client_id, self_end) in self.iter() {
            if other.contains_key(client_id) {
                continue;
            } else if normalize_vv_counter(*self_end) > 0 {
                other_greater = false;
                eq = false;
            }
        }

        if eq {
            Some(Ordering::Equal)
        } else if self_greater {
            Some(Ordering::Greater)
        } else if other_greater {
            Some(Ordering::Less)
        } else {
            None
        }
    }
}

impl PartialOrd for ImVersionVector {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        let mut self_greater = true;
        let mut other_greater = true;
        let mut eq = true;
        for (client_id, other_end) in other.iter() {
            let other_end = normalize_vv_counter(*other_end);
            if let Some(self_end) = self.get(client_id) {
                let self_end = normalize_vv_counter(*self_end);
                if self_end < other_end {
                    self_greater = false;
                    eq = false;
                }
                if self_end > other_end {
                    other_greater = false;
                    eq = false;
                }
            } else if other_end > 0 {
                self_greater = false;
                eq = false;
            }
        }

        for (client_id, self_end) in self.iter() {
            if other.contains_key(client_id) {
                continue;
            } else if normalize_vv_counter(*self_end) > 0 {
                other_greater = false;
                eq = false;
            }
        }

        if eq {
            Some(Ordering::Equal)
        } else if self_greater {
            Some(Ordering::Greater)
        } else if other_greater {
            Some(Ordering::Less)
        } else {
            None
        }
    }
}

impl DerefMut for VersionVector {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl VersionVector {
    pub fn diff(&self, rhs: &Self) -> VersionVectorDiff {
        let mut ans: VersionVectorDiff = Default::default();
        for (client_id, &counter) in self.iter() {
            let counter = normalize_vv_counter(counter);
            if let Some(&rhs_counter) = rhs.get(client_id) {
                let rhs_counter = normalize_vv_counter(rhs_counter);
                match counter.cmp(&rhs_counter) {
                    Ordering::Less => {
                        ans.forward.insert(
                            *client_id,
                            CounterSpan {
                                start: counter,
                                end: rhs_counter,
                            },
                        );
                    }
                    Ordering::Greater => {
                        ans.retreat.insert(
                            *client_id,
                            CounterSpan {
                                start: rhs_counter,
                                end: counter,
                            },
                        );
                    }
                    Ordering::Equal => {}
                }
            } else if counter > 0 {
                ans.retreat.insert(
                    *client_id,
                    CounterSpan {
                        start: 0,
                        end: counter,
                    },
                );
            }
        }
        for (client_id, &rhs_counter) in rhs.iter() {
            let rhs_counter = normalize_vv_counter(rhs_counter);
            if rhs_counter > 0 && !self.contains_key(client_id) {
                ans.forward.insert(
                    *client_id,
                    CounterSpan {
                        start: 0,
                        end: rhs_counter,
                    },
                );
            }
        }

        ans
    }

    /// Returns two iterators that cover the differences between two version vectors.
    ///
    /// - The first iterator contains the spans that are in `self` but not in `rhs`
    /// - The second iterator contains the spans that are in `rhs` but not in `self`
    pub fn diff_iter<'a>(
        &'a self,
        rhs: &'a Self,
    ) -> (
        impl Iterator<Item = IdSpan> + 'a,
        impl Iterator<Item = IdSpan> + 'a,
    ) {
        (self.sub_iter(rhs), rhs.sub_iter(self))
    }

    /// Returns the spans that are in `self` but not in `rhs`
    pub fn sub_iter<'a>(&'a self, rhs: &'a Self) -> impl Iterator<Item = IdSpan> + 'a {
        self.iter().filter_map(move |(peer, &counter)| {
            let counter = normalize_vv_counter(counter);
            if let Some(&rhs_counter) = rhs.get(peer) {
                let rhs_counter = normalize_vv_counter(rhs_counter);
                if counter > rhs_counter {
                    Some(IdSpan {
                        peer: *peer,
                        counter: CounterSpan {
                            start: rhs_counter,
                            end: counter,
                        },
                    })
                } else {
                    None
                }
            } else if counter > 0 {
                Some(IdSpan {
                    peer: *peer,
                    counter: CounterSpan {
                        start: 0,
                        end: counter,
                    },
                })
            } else {
                None
            }
        })
    }

    /// Returns the spans that are in `self` but not in `rhs`
    pub fn sub_iter_im<'a>(
        &'a self,
        rhs: &'a ImVersionVector,
    ) -> impl Iterator<Item = IdSpan> + 'a {
        self.iter().filter_map(move |(peer, &counter)| {
            let counter = normalize_vv_counter(counter);
            if let Some(&rhs_counter) = rhs.get(peer) {
                let rhs_counter = normalize_vv_counter(rhs_counter);
                if counter > rhs_counter {
                    Some(IdSpan {
                        peer: *peer,
                        counter: CounterSpan {
                            start: rhs_counter,
                            end: counter,
                        },
                    })
                } else {
                    None
                }
            } else if counter > 0 {
                Some(IdSpan {
                    peer: *peer,
                    counter: CounterSpan {
                        start: 0,
                        end: counter,
                    },
                })
            } else {
                None
            }
        })
    }

    /// Iter all span from a -> b and b -> a
    pub fn iter_between<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = IdSpan> + 'a {
        // PERF: can be optimized a little
        self.sub_iter(other).chain(other.sub_iter(self))
    }

    pub fn sub_vec(&self, rhs: &Self) -> IdSpanVector {
        self.sub_iter(rhs).map(|x| (x.peer, x.counter)).collect()
    }

    pub fn distance_between(&self, other: &Self) -> usize {
        let mut ans = 0usize;
        for (client_id, &counter) in self.iter() {
            let counter = counter.max(0) as i64;
            if let Some(&other_counter) = other.get(client_id) {
                let other_counter = other_counter.max(0) as i64;
                ans += counter.abs_diff(other_counter) as usize;
            } else {
                ans += counter as usize;
            }
        }

        for (client_id, &counter) in other.iter() {
            if !self.contains_key(client_id) {
                ans += counter.max(0) as usize;
            }
        }

        ans
    }

    pub fn to_spans(&self) -> IdSpanVector {
        self.iter()
            .filter_map(|(client_id, &counter)| {
                let counter = normalize_vv_counter(counter);
                (counter > 0).then_some((
                    *client_id,
                    CounterSpan {
                        start: 0,
                        end: counter,
                    },
                ))
            })
            .collect()
    }

    #[inline]
    pub fn get_frontiers(&self) -> Frontiers {
        self.iter()
            .filter_map(|(client_id, &counter)| {
                if counter > 0 {
                    Some(ID {
                        peer: *client_id,
                        counter: counter - 1,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    #[inline]
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// set the inclusive ending point. target id will be included by self
    #[inline]
    pub fn set_last(&mut self, id: ID) {
        let end = last_id_to_vv_end(id);
        if end == 0 {
            self.0.remove(&id.peer);
        } else {
            self.0.insert(id.peer, end);
        }
    }

    #[inline]
    pub fn get_last(&self, client_id: PeerID) -> Option<Counter> {
        self.0.get(&client_id).and_then(|&x| {
            let x = normalize_vv_counter(x);
            if x == 0 {
                None
            } else {
                Some(x - 1)
            }
        })
    }

    /// set the exclusive ending point. target id will NOT be included by self
    #[inline]
    pub fn set_end(&mut self, id: ID) {
        if id.counter <= 0 {
            self.0.remove(&id.peer);
        } else {
            self.0.insert(id.peer, id.counter);
        }
    }

    /// Update the end counter of the given client if the end is greater.
    /// Return whether updated
    #[inline]
    pub fn try_update_last(&mut self, id: ID) -> bool {
        let new_end = last_id_to_vv_end(id);
        if new_end == 0 {
            if self.0.get(&id.peer).is_some_and(|counter| *counter < 0) {
                self.0.remove(&id.peer);
            }
            return false;
        }

        if let Some(end) = self.0.get_mut(&id.peer) {
            *end = normalize_vv_counter(*end);
            if *end < new_end {
                *end = new_end;
                true
            } else {
                false
            }
        } else {
            self.0.insert(id.peer, new_end);
            true
        }
    }

    pub fn get_missing_span(&self, target: &Self) -> Vec<IdSpan> {
        let mut ans = vec![];
        for (client_id, other_end) in target.iter() {
            let other_end = normalize_vv_counter(*other_end);
            if other_end == 0 {
                continue;
            }

            let my_end = self
                .get(client_id)
                .map(|counter| normalize_vv_counter(*counter))
                .unwrap_or(0);
            if my_end < other_end {
                ans.push(IdSpan::new(*client_id, my_end, other_end));
            }
        }

        ans
    }

    pub fn merge(&mut self, other: &Self) {
        for (&client_id, &other_end) in other.iter() {
            let other_end = normalize_vv_counter(other_end);
            if other_end == 0 {
                continue;
            }

            if let Some(my_end) = self.get_mut(&client_id) {
                *my_end = normalize_vv_counter(*my_end);
                if *my_end < other_end {
                    *my_end = other_end;
                }
            } else {
                self.0.insert(client_id, other_end);
            }
        }
    }

    #[inline]
    pub fn includes_vv(&self, other: &VersionVector) -> bool {
        other.iter().all(|(peer, &other_end)| {
            let other_end = normalize_vv_counter(other_end);
            other_end == 0
                || normalize_vv_counter(self.get(peer).copied().unwrap_or(0)) >= other_end
        })
    }

    pub fn includes_id(&self, id: ID) -> bool {
        if id.counter < 0 {
            return false;
        }

        if let Some(end) = self.get(&id.peer) {
            if normalize_vv_counter(*end) > id.counter {
                return true;
            }
        }
        false
    }

    pub fn intersect_span(&self, target: IdSpan) -> Option<CounterSpan> {
        if let Some(&end) = self.get(&target.peer) {
            let end = normalize_vv_counter(end);
            let count_start = target.ctr_start().max(0);
            let count_end = target.ctr_end().max(0);
            if end > count_start && count_end > count_start {
                return Some(CounterSpan {
                    start: count_start,
                    end: end.min(count_end),
                });
            }
        }

        None
    }

    pub fn extend_to_include_vv<'a>(
        &mut self,
        vv: impl Iterator<Item = (&'a PeerID, &'a Counter)>,
    ) {
        for (&client_id, &counter) in vv {
            let counter = normalize_vv_counter(counter);
            if counter == 0 {
                continue;
            }

            if let Some(my_counter) = self.get_mut(&client_id) {
                *my_counter = normalize_vv_counter(*my_counter);
                if *my_counter < counter {
                    *my_counter = counter;
                }
            } else {
                self.0.insert(client_id, counter);
            }
        }
    }

    pub fn extend_to_include_last_id(&mut self, id: ID) {
        let end = last_id_to_vv_end(id);
        if end == 0 {
            return;
        }

        if let Some(counter) = self.get_mut(&id.peer) {
            *counter = normalize_vv_counter(*counter);
            if *counter < end {
                *counter = end;
            }
        } else {
            self.0.insert(id.peer, end);
        }
    }

    pub fn extend_to_include_end_id(&mut self, id: ID) {
        let end = normalize_vv_counter(id.counter);
        if end == 0 {
            return;
        }

        if let Some(counter) = self.get_mut(&id.peer) {
            *counter = normalize_vv_counter(*counter);
            if *counter < end {
                *counter = end;
            }
        } else {
            self.0.insert(id.peer, end);
        }
    }

    pub fn extend_to_include(&mut self, span: IdSpan) {
        let end = normalize_vv_counter(span.counter.norm_end());
        if end == 0 {
            if self.0.get(&span.peer).is_some_and(|counter| *counter < 0) {
                self.0.remove(&span.peer);
            }
            return;
        }

        if let Some(counter) = self.get_mut(&span.peer) {
            *counter = normalize_vv_counter(*counter);
            if *counter < end {
                *counter = end;
            }
        } else {
            self.insert(span.peer, end);
        }
    }

    pub fn shrink_to_exclude(&mut self, span: IdSpan) {
        let start = normalize_vv_counter(span.counter.min());
        let end = normalize_vv_counter(span.counter.norm_end());
        if end <= start {
            return;
        }

        if start == 0 {
            self.remove(&span.peer);
            return;
        }

        if let Some(counter) = self.get_mut(&span.peer) {
            *counter = normalize_vv_counter(*counter);
            if *counter > start {
                *counter = start;
            }
            if *counter == 0 {
                self.remove(&span.peer);
            }
        }
    }

    pub fn forward(&mut self, spans: &IdSpanVector) {
        for span in spans.iter() {
            self.extend_to_include(IdSpan {
                peer: *span.0,
                counter: *span.1,
            });
        }
    }

    pub fn retreat(&mut self, spans: &IdSpanVector) {
        for span in spans.iter() {
            self.shrink_to_exclude(IdSpan {
                peer: *span.0,
                counter: *span.1,
            });
        }
    }

    pub fn intersection(&self, other: &VersionVector) -> VersionVector {
        let mut ans = VersionVector::new();
        for (client_id, &counter) in self.iter() {
            let counter = normalize_vv_counter(counter);
            if let Some(&other_counter) = other.get(client_id) {
                let other_counter = normalize_vv_counter(other_counter);
                if counter < other_counter {
                    if counter != 0 {
                        ans.insert(*client_id, counter);
                    }
                } else if other_counter != 0 {
                    ans.insert(*client_id, other_counter);
                }
            }
        }
        ans
    }

    /// In-place [`Self::intersection`]: keeps, per peer, the smaller of the
    /// two (normalized) counters, dropping peers that end at zero.
    pub(crate) fn intersect_with(&mut self, other: &VersionVector) {
        self.retain(|peer, counter| {
            let other_counter = other
                .get(peer)
                .copied()
                .map(normalize_vv_counter)
                .unwrap_or(0);
            *counter = normalize_vv_counter(*counter).min(other_counter);
            *counter > 0
        });
    }

    #[inline(always)]
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).unwrap()
    }

    #[inline(always)]
    pub fn decode(bytes: &[u8]) -> Result<Self, LoroError> {
        postcard::from_bytes(bytes).map_err(|_| LoroError::DecodeVersionVectorError)
    }

    pub fn to_im_vv(&self) -> ImVersionVector {
        self.0.iter().map(|(&k, &v)| (k, v)).collect()
    }

    pub fn from_im_vv(im_vv: &ImVersionVector) -> Self {
        VersionVector(im_vv.iter().map(|(&k, &v)| (k, v)).collect())
    }
}

/// Use minimal set of ids to represent the frontiers
#[tracing::instrument(skip(dag))]
pub fn shrink_frontiers(last_ids: &Frontiers, dag: &AppDag) -> Result<Frontiers, ID> {
    try_shrink_frontiers(last_ids, dag).map_err(|err| match err {
        loro_common::LoroError::FrontiersNotFound(id) => id,
        err => panic!("{err}"),
    })
}

pub(crate) fn try_shrink_frontiers(
    last_ids: &Frontiers,
    dag: &AppDag,
) -> loro_common::LoroResult<Frontiers> {
    // it only keep the ids of ops that are concurrent to each other

    if last_ids.len() <= 1 {
        return Ok(last_ids.clone());
    }

    let mut last_ids = {
        let ids = filter_duplicated_peer_id(last_ids);
        if last_ids.len() == 1 {
            let mut frontiers = Frontiers::default();
            frontiers.push(last_ids.as_single().unwrap());
            return Ok(frontiers);
        }

        let mut last_ids = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(lamport) = dag.try_get_lamport(&id)? else {
                return Err(loro_common::LoroError::FrontiersNotFound(id));
            };
            last_ids.push(IdFull::new(id.peer, id.counter, lamport))
        }

        last_ids
    };

    // Visit each retained head's ancestry once and mark all candidate IDs
    // encountered, instead of repeating the same walk for every candidate.
    let mut remaining: FxHashMap<PeerID, Counter> =
        last_ids.iter().map(|id| (id.peer, id.counter)).collect();
    let mut frontiers = Vec::new();
    last_ids.sort_by_key(|id| id.lamport);
    let mut oldest_remaining = 0;
    for id in last_ids.iter().rev() {
        if remaining.remove(&id.peer).is_none() {
            continue;
        }
        frontiers.push(id.id());
        if remaining.is_empty() {
            break;
        }
        dag.try_travel_ancestors(id.id(), &mut |node| {
            // Preserve the old early exit when all remaining candidates are
            // newer than the ancestry we are visiting. The cursor advances
            // only once per candidate over the whole reduction.
            while oldest_remaining < last_ids.len()
                && !remaining.contains_key(&last_ids[oldest_remaining].peer)
            {
                oldest_remaining += 1;
            }
            if oldest_remaining == last_ids.len()
                || node.lamport_last() < last_ids[oldest_remaining].lamport
            {
                return ControlFlow::Break(());
            }
            if let Some(&counter) = remaining.get(&node.peer) {
                if node.contains_id(ID::new(node.peer, counter)) {
                    remaining.remove(&node.peer);
                }
            }
            if remaining.is_empty() {
                return ControlFlow::Break(());
            }
            if let Some(vv) = node.vv.get() {
                // The version at the start of `node`, cached by an earlier
                // query, answers for all of its ancestors (its own ops are
                // `node.peer`'s, checked above), so resolve every remaining
                // candidate against it instead of walking further down.
                // Without this the walk runs to the oldest candidate's
                // lamport: O(history) per import on a doc with many peers.
                remaining.retain(|&peer, &mut counter| !vv.includes_id(ID::new(peer, counter)));
                if remaining.is_empty() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(false)
                }
            } else {
                ControlFlow::Continue(true)
            }
        })?;
    }

    Ok(frontiers.into())
}

#[cfg(test)]
fn shrink_frontiers_reference(last_ids: &Frontiers, dag: &AppDag) -> Result<Frontiers, ID> {
    // it only keep the ids of ops that are concurrent to each other

    if last_ids.len() <= 1 {
        return Ok(last_ids.clone());
    }

    let mut last_ids = {
        let ids = filter_duplicated_peer_id(last_ids);
        if last_ids.len() == 1 {
            let mut frontiers = Frontiers::default();
            frontiers.push(last_ids.as_single().unwrap());
            return Ok(frontiers);
        }

        let mut last_ids = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(lamport) = dag.get_lamport(&id) else {
                return Err(id);
            };
            last_ids.push(IdFull::new(id.peer, id.counter, lamport))
        }

        last_ids
    };

    let mut frontiers = Vec::new();
    // Iterate from the greatest lamport to the smallest
    last_ids.sort_by_key(|x| x.lamport);
    for id in last_ids.iter().rev() {
        let mut should_insert = true;
        let mut len = 0;
        // travel backward because they have more similar lamport
        for f_id in frontiers.iter().rev() {
            dag.try_travel_ancestors(*f_id, &mut |x| {
                len += 1;
                if x.contains_id(id.id()) {
                    should_insert = false;
                    ControlFlow::Break(())
                } else if x.lamport_last() < id.lamport {
                    // Already travel to a node with smaller lamport, no need to continue, we are sure two ops are concurrent now
                    ControlFlow::Break(())
                } else {
                    // The reference deliberately ignores cached version
                    // vectors so it stays independent of that shortcut.
                    ControlFlow::Continue(true)
                }
            })
            .unwrap();
        }

        if should_insert {
            frontiers.push(id.id());
        }
    }

    Ok(frontiers.into())
}

fn filter_duplicated_peer_id(last_ids: &Frontiers) -> Vec<ID> {
    let mut peer_max_counters = FxHashMap::default();
    for id in last_ids.iter() {
        let counter = peer_max_counters.entry(id.peer).or_insert(id.counter);
        if id.counter > *counter {
            *counter = id.counter;
        }
    }

    peer_max_counters
        .into_iter()
        .map(|(peer, counter)| ID::new(peer, counter))
        .collect()
}

impl Default for VersionVector {
    fn default() -> Self {
        Self::new()
    }
}

impl From<FxHashMap<PeerID, Counter>> for VersionVector {
    fn from(map: FxHashMap<PeerID, Counter>) -> Self {
        let mut im_map = FxHashMap::default();
        for (client_id, counter) in map {
            im_map.insert(client_id, counter);
        }
        Self(im_map)
    }
}

impl From<Vec<ID>> for VersionVector {
    fn from(vec: Vec<ID>) -> Self {
        let mut vv = VersionVector::new();
        for id in vec {
            vv.set_last(id);
        }

        vv
    }
}

impl FromIterator<ID> for VersionVector {
    fn from_iter<T: IntoIterator<Item = ID>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let mut vv = VersionVector(FxHashMap::with_capacity_and_hasher(
            iter.size_hint().0,
            Default::default(),
        ));
        for id in iter {
            vv.set_last(id);
        }

        vv
    }
}

impl FromIterator<(PeerID, Counter)> for VersionVector {
    fn from_iter<T: IntoIterator<Item = (PeerID, Counter)>>(iter: T) -> Self {
        VersionVector(FxHashMap::from_iter(iter))
    }
}

// Note: It will be encoded into binary format, so the order of its fields should not be changed.

pub fn are_frontiers_eq(a: &[ID], b: &[ID]) -> bool {
    if a.len() != b.len() {
        return false;
    }

    let mut a: SmallVec<[ID; 10]> = a.into();
    let mut b: SmallVec<[ID; 10]> = b.into();

    a.sort();
    b.sort();

    a == b
}

#[cfg(test)]
mod tests {
    #![allow(clippy::neg_cmp_op_on_partial_ord)]
    use super::*;
    /// Spec D6/D7 and L5: remove ancestors, retain every concurrent maximum,
    /// and keep the maintained current frontier equivalent to the history.
    #[test]
    fn frontier_contract_with_tied_heads_and_same_peer_prefixes() {
        use crate::{loro::ExportMode, LoroDoc};
        let a = LoroDoc::new_auto_commit();
        a.set_peer_id(1).unwrap();
        a.get_text("t").insert_unicode(0, "abc").unwrap();
        a.commit_then_renew();
        let historical = a.oplog_vv();
        let b = a.fork();
        b.set_peer_id(2).unwrap();
        a.get_text("t").insert_unicode(3, "de").unwrap();
        a.commit_then_renew();
        b.get_text("t").insert_unicode(3, "fg").unwrap();
        b.commit_then_renew();
        a.import(&b.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        let cold = LoroDoc::new_auto_commit();
        cold.import(&a.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        for doc in [&a, &cold] {
            let oplog = doc.oplog().lock();
            let dag = &oplog.dag;
            // Include an interior op, redundant same-peer candidates, and
            // equal-lamport concurrent tips. Expected heads are explicit,
            // rather than another implementation of the shrink algorithm.
            let candidates: Frontiers = vec![
                ID::new(1, 0),
                ID::new(1, 2),
                ID::new(1, 4),
                ID::new(2, 0),
                ID::new(2, 1),
            ]
            .into();
            let expected: Frontiers = vec![ID::new(1, 4), ID::new(2, 1)].into();
            assert_eq!(shrink_frontiers(&candidates, dag).unwrap(), expected);
            assert_eq!(dag.try_vv_to_frontiers(dag.vv()).unwrap(), expected);
            assert_eq!(dag.frontiers_to_vv(&expected).unwrap(), *dag.vv());
            assert_eq!(
                dag.try_vv_to_frontiers(&historical).unwrap(),
                Frontiers::from(ID::new(1, 2))
            );
            assert!(dag
                .try_vv_to_frontiers(&VersionVector::default())
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn frontier_walk_matches_reference_on_branched_history() {
        use crate::{loro::ExportMode, LoroDoc};
        let docs: Vec<_> = (1..=5)
            .map(|peer| {
                let doc = LoroDoc::new_auto_commit();
                doc.set_peer_id(peer).unwrap();
                doc
            })
            .collect();
        let merged = LoroDoc::new_auto_commit();
        for step in 0..80 {
            let i = step % docs.len();
            docs[i].get_text("text").insert_unicode(0, "abc").unwrap();
            docs[i].commit_then_renew();
            let update = docs[i].export(ExportMode::all_updates()).unwrap();
            merged.import(&update).unwrap();
            if step % 3 != 0 {
                docs[(i + 1) % docs.len()].import(&update).unwrap();
            }
        }
        let cold = LoroDoc::new_auto_commit();
        cold.import(&merged.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        let oplog = cold.oplog().lock();
        let dag = &oplog.dag;
        let mut random = 42u64;
        let peers: Vec<_> = dag.vv().iter().map(|(&p, &c)| (p, c)).collect();
        for _ in 0..1000 {
            // Warm one node's cached version vector per round, so the walk
            // runs against cold, partially warm and mostly warm caches.
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let (peer, count) = peers[(random >> 33) as usize % peers.len()];
            let id = ID::new(peer, (random % count as u64) as Counter);
            let node = crate::dag::Dag::get(dag, id).unwrap();
            dag.ensure_vv_for(&node);
            let mut ids = Frontiers::default();
            for (&peer, &count) in dag.vv().iter() {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                if !random.is_multiple_of(4) {
                    ids.push(ID::new(peer, (random % count as u64) as i32));
                }
            }
            assert_eq!(
                shrink_frontiers(&ids, dag),
                shrink_frontiers_reference(&ids, dag)
            );
        }
        let invalid: Frontiers = vec![ID::new(1, 0), ID::new(999, 0)].into();
        assert_eq!(shrink_frontiers(&invalid, dag), Err(ID::new(999, 0)));
    }

    mod cmp {
        use super::*;
        #[test]
        fn test() {
            let a: VersionVector = vec![ID::new(1, 1), ID::new(2, 2)].into();
            let b: VersionVector = vec![ID::new(1, 1), ID::new(2, 2)].into();
            assert_eq!(a.partial_cmp(&b), Some(Ordering::Equal));
            assert!(a == b);

            let a: VersionVector = vec![ID::new(1, 2), ID::new(2, 1)].into();
            let b: VersionVector = vec![ID::new(1, 1), ID::new(2, 2)].into();
            assert_eq!(a.partial_cmp(&b), None);

            assert!(!(a > b));
            assert!(!(b > a));
            assert!(!(b == a));

            let a: VersionVector = vec![ID::new(1, 2), ID::new(2, 3)].into();
            let b: VersionVector = vec![ID::new(1, 1), ID::new(2, 2)].into();
            assert_eq!(a.partial_cmp(&b), Some(Ordering::Greater));
            assert!(a > b);
            assert!(a >= b);

            let a: VersionVector = vec![ID::new(1, 0), ID::new(2, 2)].into();
            let b: VersionVector = vec![ID::new(1, 1), ID::new(2, 2)].into();
            assert_eq!(a.partial_cmp(&b), Some(Ordering::Less));
            assert!(a < b);
            assert!(a <= b);
        }
    }

    #[test]
    fn im() {
        let mut a = VersionVector::new();
        a.set_last(ID::new(1, 1));
        a.set_last(ID::new(2, 1));
        let mut b = a.clone();
        b.merge(&vec![ID::new(1, 2), ID::new(2, 2)].into());
        assert!(a != b);
        assert_eq!(a.get(&1), Some(&2));
        assert_eq!(a.get(&2), Some(&2));
        assert_eq!(b.get(&1), Some(&3));
        assert_eq!(b.get(&2), Some(&3));
    }

    #[test]
    fn test_encode_decode_im_version_vector() {
        let vv = VersionVector::from_iter([(1, 1), (2, 2), (3, 3)]);
        let im_vv = vv.to_im_vv();
        let decoded_vv = VersionVector::from_im_vv(&im_vv);
        assert_eq!(vv, decoded_vv);
    }

    #[test]
    fn test_version_vector_encoding_decoding() {
        let mut vv = VersionVector::new();
        vv.insert(1, 10);
        vv.insert(2, 20);
        vv.insert(3, 30);

        // Encode VersionVector
        let encoded = vv.encode();

        // Decode to ImVersionVector
        let decoded_im_vv = ImVersionVector::decode(&encoded).unwrap();

        // Convert VersionVector to ImVersionVector for comparison
        let im_vv = vv.to_im_vv();

        // Compare the original ImVersionVector with the decoded one
        assert_eq!(im_vv, decoded_im_vv);

        // Convert back to VersionVector and compare
        let decoded_vv = VersionVector::from_im_vv(&decoded_im_vv);
        assert_eq!(vv, decoded_vv);
    }
}

#[cfg(test)]
mod im_version_vector_merge_tests {
    use super::*;

    fn many_peers() -> ImVersionVector {
        let mut vv = ImVersionVector::new();
        for peer in 0..64 {
            vv.insert(peer, 10);
        }
        vv
    }

    #[test]
    fn merging_a_covered_vv_keeps_the_map_shared() {
        let original = many_peers();
        let mut merged = original.clone();

        merged.extend_to_include_vv(original.iter());

        assert!(merged.ptr_eq(&original));
    }

    #[test]
    fn hybrid_inline_heap_roundtrips_zero_through_eight_peers() {
        for count in 0..=8u64 {
            let mut im_vv = ImVersionVector::new();
            let mut vv = VersionVector::new();
            for p in 1..=count {
                let cnt = (p as Counter) * 7;
                im_vv.insert(p, cnt);
                vv.insert(p, cnt);
            }
            assert_eq!(im_vv.len(), count as usize);
            assert_eq!(im_vv.is_empty(), count == 0);
            if count <= 4 {
                assert_eq!(im_vv.estimated_heap_bytes(), 0);
            } else {
                assert!(im_vv.estimated_heap_bytes() > 0);
            }
            assert_eq!(im_vv.to_vv(), vv);
            assert_eq!(vv.to_im_vv(), im_vv);

            let encoded_im = im_vv.encode();
            let encoded_vv = vv.encode();
            assert_eq!(ImVersionVector::decode(&encoded_im).unwrap(), im_vv);
            assert_eq!(ImVersionVector::decode(&encoded_vv).unwrap(), im_vv);
            assert_eq!(
                postcard::from_bytes::<ImVersionVector>(&encoded_vv).unwrap(),
                im_vv
            );
            assert_eq!(
                postcard::from_bytes::<VersionVector>(&encoded_im).unwrap(),
                vv
            );
        }
    }

    #[test]
    fn merging_raises_lower_counters_only() {
        let mut vv = ImVersionVector::new();
        vv.insert(1, 5);
        vv.insert(2, 5);
        vv.insert(3, -1);
        let mut other = ImVersionVector::new();
        other.insert(1, 3);
        other.insert(2, 8);
        other.insert(3, 2);
        other.insert(4, 1);
        other.insert(5, 0);

        vv.extend_to_include_vv(other.iter());

        let mut merged: Vec<_> = vv.iter().map(|(&p, &c)| (p, c)).collect();
        merged.sort();
        assert_eq!(merged, vec![(1, 5), (2, 8), (3, 2), (4, 1)]);
    }
}
