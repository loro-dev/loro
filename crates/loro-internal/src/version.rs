mod frontiers;
pub use frontiers::Frontiers;

use crate::{
    id::{Counter, ID},
    oplog::AppDag,
    span::{CounterSpan, IdSpan},
    LoroError, PeerID,
};
use loro_common::{HasCounter, HasCounterSpan, IdSpanVector};
#[cfg(test)]
use loro_common::{HasIdSpan, HasLamportSpan, IdFull};
use loro_common::FxHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
#[cfg(test)]
use std::ops::ControlFlow;
use std::{
    cmp::Ordering,
    ops::{Deref, DerefMut},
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
        let mut map = $crate::FxHashMap::default();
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
        vv_a.iter_between(vv_b).all(|span| {
            self.contains_id_span(IdSpan::new(
                span.peer,
                span.counter.start.saturating_sub(1),
                span.counter.end,
            ))
        })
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

#[cfg(any(test, all(target_arch = "wasm32", feature = "compact-map")))]
mod persistent_vv {
    use super::{Counter, PeerID};
    use std::iter::FusedIterator;
    use std::sync::Arc;

    // SplitMix64 bijective mixer: distinct `PeerID`s always produce distinct 64-bit hashes,
    // so 13 levels of 5-bit branching (`shift = 0..=60`) always separate any two keys.
    #[inline]
    const fn vv_hash(mut x: u64) -> u64 {
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x
    }

    #[inline]
    const fn slot_bit_and_idx(bitmap: u32, hash: u64, shift: u32) -> (u32, usize) {
        let chunk = ((hash >> shift) & 0x1f) as u32;
        let bit = 1u32 << chunk;
        let idx = (bitmap & (bit - 1)).count_ones() as usize;
        (bit, idx)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum HamtEntry {
        Leaf(PeerID, Counter),
        Branch(Arc<HamtNode>),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct HamtNode {
        bitmap: u32,
        entries: Vec<HamtEntry>,
    }

    #[derive(Debug, Clone, Default)]
    pub(crate) struct PersistentVvMap {
        root: Option<Arc<HamtNode>>,
        len: usize,
    }

    #[derive(Debug)]
    pub struct PersistentVvIter<'a> {
        stack: [(&'a [HamtEntry], usize); 14],
        depth: usize,
        remaining: usize,
    }

    impl<'a> Iterator for PersistentVvIter<'a> {
        type Item = (&'a PeerID, &'a Counter);

        #[inline]
        fn next(&mut self) -> Option<Self::Item> {
            while self.depth > 0 {
                let top = &mut self.stack[self.depth - 1];
                if top.1 >= top.0.len() {
                    self.depth -= 1;
                    continue;
                }
                let entry = &top.0[top.1];
                top.1 += 1;
                match entry {
                    HamtEntry::Leaf(k, v) => {
                        self.remaining -= 1;
                        return Some((k, v));
                    }
                    HamtEntry::Branch(child) => {
                        self.stack[self.depth] = (&child.entries, 0);
                        self.depth += 1;
                    }
                }
            }
            None
        }

        #[inline]
        fn size_hint(&self) -> (usize, Option<usize>) {
            (self.remaining, Some(self.remaining))
        }
    }

    impl ExactSizeIterator for PersistentVvIter<'_> {}
    impl FusedIterator for PersistentVvIter<'_> {}

    fn split_leaves(k1: PeerID, v1: Counter, k2: PeerID, v2: Counter, shift: u32) -> HamtNode {
        debug_assert!(k1 != k2 && shift <= 60);
        let h1 = vv_hash(k1);
        let h2 = vv_hash(k2);
        let c1 = ((h1 >> shift) & 0x1f) as u32;
        let c2 = ((h2 >> shift) & 0x1f) as u32;
        if c1 == c2 {
            let child = split_leaves(k1, v1, k2, v2, shift + 5);
            HamtNode {
                bitmap: 1u32 << c1,
                entries: vec![HamtEntry::Branch(Arc::new(child))],
            }
        } else {
            let bitmap = (1u32 << c1) | (1u32 << c2);
            let entries = if c1 < c2 {
                vec![HamtEntry::Leaf(k1, v1), HamtEntry::Leaf(k2, v2)]
            } else {
                vec![HamtEntry::Leaf(k2, v2), HamtEntry::Leaf(k1, v1)]
            };
            HamtNode { bitmap, entries }
        }
    }

    fn get_mut_rec<'a>(
        node: &'a mut HamtNode,
        key: &PeerID,
        hash: u64,
        shift: u32,
    ) -> &'a mut Counter {
        let (_, idx) = slot_bit_and_idx(node.bitmap, hash, shift);
        match &mut node.entries[idx] {
            HamtEntry::Leaf(k, v) => {
                debug_assert_eq!(k, key);
                v
            }
            HamtEntry::Branch(child) => get_mut_rec(Arc::make_mut(child), key, hash, shift + 5),
        }
    }

    fn insert_rec(
        node: &mut HamtNode,
        key: PeerID,
        val: Counter,
        hash: u64,
        shift: u32,
    ) -> Option<Counter> {
        let (bit, idx) = slot_bit_and_idx(node.bitmap, hash, shift);
        if node.bitmap & bit == 0 {
            node.bitmap |= bit;
            node.entries.insert(idx, HamtEntry::Leaf(key, val));
            return None;
        }
        match &mut node.entries[idx] {
            HamtEntry::Branch(child) => insert_rec(Arc::make_mut(child), key, val, hash, shift + 5),
            HamtEntry::Leaf(k, v) => {
                if *k == key {
                    Some(std::mem::replace(v, val))
                } else {
                    let branch = split_leaves(*k, *v, key, val, shift + 5);
                    node.entries[idx] = HamtEntry::Branch(Arc::new(branch));
                    None
                }
            }
        }
    }

    fn remove_rec(
        node: &mut HamtNode,
        key: &PeerID,
        hash: u64,
        shift: u32,
    ) -> Option<(PeerID, Counter)> {
        let (_, idx) = slot_bit_and_idx(node.bitmap, hash, shift);
        match &mut node.entries[idx] {
            HamtEntry::Leaf(k, _) => {
                debug_assert_eq!(k, key);
                let chunk = ((hash >> shift) & 0x1f) as u32;
                node.bitmap &= !(1u32 << chunk);
                node.entries.remove(idx);
            }
            HamtEntry::Branch(child) => {
                if let Some((ck, cv)) = remove_rec(Arc::make_mut(child), key, hash, shift + 5) {
                    node.entries[idx] = HamtEntry::Leaf(ck, cv);
                }
            }
        }
        if node.entries.len() == 1 {
            if let HamtEntry::Leaf(k, v) = node.entries[0] {
                return Some((k, v));
            }
        }
        None
    }

    impl PersistentVvMap {
        #[cfg(test)]
        #[inline]
        pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
            match (&self.root, &other.root) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
        }

        #[inline]
        pub(crate) fn contains_key(&self, key: &PeerID) -> bool {
            self.get(key).is_some()
        }

        #[cfg(test)]
        pub(crate) fn shared_top_branches(&self, other: &Self) -> usize {
            match (&self.root, &other.root) {
                (Some(a), Some(b)) => a
                    .entries
                    .iter()
                    .zip(b.entries.iter())
                    .filter(|(ea, eb)| match (ea, eb) {
                        (HamtEntry::Branch(ca), HamtEntry::Branch(cb)) => Arc::ptr_eq(ca, cb),
                        _ => false,
                    })
                    .count(),
                _ => 0,
            }
        }

        #[inline]
        pub(crate) fn len(&self) -> usize {
            self.len
        }

        #[inline]
        pub(crate) fn is_empty(&self) -> bool {
            self.len == 0
        }

        #[inline]
        pub(crate) fn get(&self, key: &PeerID) -> Option<&Counter> {
            let mut node = self.root.as_deref()?;
            let hash = vv_hash(*key);
            let mut shift = 0u32;
            loop {
                let (bit, idx) = slot_bit_and_idx(node.bitmap, hash, shift);
                if node.bitmap & bit == 0 {
                    return None;
                }
                match &node.entries[idx] {
                    HamtEntry::Leaf(k, v) => return (k == key).then_some(v),
                    HamtEntry::Branch(child) => {
                        node = child;
                        shift += 5;
                    }
                }
            }
        }

        pub(crate) fn get_mut(&mut self, key: &PeerID) -> Option<&mut Counter> {
            self.get(key)?;
            let root = Arc::make_mut(self.root.as_mut()?);
            Some(get_mut_rec(root, key, vv_hash(*key), 0))
        }

        pub(crate) fn insert(&mut self, key: PeerID, val: Counter) -> Option<Counter> {
            let hash = vv_hash(key);
            let Some(root) = self.root.as_mut() else {
                let bit = 1u32 << ((hash & 0x1f) as u32);
                self.root = Some(Arc::new(HamtNode {
                    bitmap: bit,
                    entries: vec![HamtEntry::Leaf(key, val)],
                }));
                self.len = 1;
                return None;
            };
            let prev = insert_rec(Arc::make_mut(root), key, val, hash, 0);
            if prev.is_none() {
                self.len += 1;
            }
            prev
        }

        pub(crate) fn remove(&mut self, key: &PeerID) -> Option<Counter> {
            let prev = *self.get(key)?;
            self.len -= 1;
            if self.len == 0 {
                self.root = None;
                return Some(prev);
            }
            let root = self.root.as_mut().unwrap();
            remove_rec(Arc::make_mut(root), key, vv_hash(*key), 0);
            Some(prev)
        }

        #[inline]
        pub(crate) fn iter(&self) -> PersistentVvIter<'_> {
            let mut stack = [(&[][..], 0); 14];
            let depth = if let Some(root) = self.root.as_deref() {
                stack[0] = (&root.entries, 0);
                1
            } else {
                0
            };
            PersistentVvIter {
                stack,
                depth,
                remaining: self.len,
            }
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "compact-map"))]
type ImVvHeapMap = persistent_vv::PersistentVvMap;

#[cfg(not(all(target_arch = "wasm32", feature = "compact-map")))]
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
    #[cfg(all(target_arch = "wasm32", feature = "compact-map"))]
    Heap(persistent_vv::PersistentVvIter<'a>),
    #[cfg(not(all(target_arch = "wasm32", feature = "compact-map")))]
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

    #[inline]
    pub fn merge_vv(&mut self, other: &VersionVector) {
        self.extend_to_include_vv(other.0.iter());
    }
}

macro_rules! impl_vv_shared_methods {
    ($ty:ty, $includes_vis:vis) => {
        impl $ty {
            /// `get` before `insert` avoids copy-on-write path cloning on
            /// `ImVersionVector` when the counter is already covered.
            #[inline]
            fn extend_peer(&mut self, peer: PeerID, end: Counter) -> bool {
                let end = normalize_vv_counter(end);
                if end == 0 {
                    return false;
                }
                match self.get(&peer).copied() {
                    Some(existing) => {
                        let normalized = normalize_vv_counter(existing);
                        let target = normalized.max(end);
                        if target != existing {
                            self.insert(peer, target);
                        }
                        normalized < end
                    }
                    None => {
                        self.insert(peer, end);
                        true
                    }
                }
            }

            /// Set the inclusive ending point; `id` will be included by `self`.
            #[inline]
            pub fn set_last(&mut self, id: ID) {
                let end = last_id_to_vv_end(id);
                if end == 0 {
                    self.remove(&id.peer);
                } else {
                    self.insert(id.peer, end);
                }
            }

            #[inline]
            pub fn extend_to_include_last_id(&mut self, id: ID) {
                self.extend_peer(id.peer, last_id_to_vv_end(id));
            }

            #[inline]
            pub fn extend_to_include_vv<'a>(
                &mut self,
                vv: impl Iterator<Item = (&'a PeerID, &'a Counter)>,
            ) {
                for (&peer, &counter) in vv {
                    self.extend_peer(peer, counter);
                }
            }

            #[inline]
            pub fn merge(&mut self, other: &Self) {
                self.extend_to_include_vv(other.iter());
            }

            #[inline]
            $includes_vis fn includes_id(&self, id: ID) -> bool {
                if self.is_empty() || id.counter < 0 {
                    return false;
                }
                self.get(&id.peer)
                    .is_some_and(|&end| normalize_vv_counter(end) > id.counter)
            }
        }
    };
}

impl_vv_shared_methods!(VersionVector, pub);
impl_vv_shared_methods!(ImVersionVector, pub(crate));

trait VvRead {
    type Iter<'a>: Iterator<Item = (&'a PeerID, &'a Counter)>
    where
        Self: 'a;

    fn vv_get(&self, peer: &PeerID) -> Option<&Counter>;
    fn vv_contains(&self, peer: &PeerID) -> bool;
    fn vv_iter(&self) -> Self::Iter<'_>;
}

impl VvRead for VersionVector {
    type Iter<'a> = loro_common::HashMapIter<'a, PeerID, Counter>;
    #[inline]
    fn vv_get(&self, peer: &PeerID) -> Option<&Counter> {
        self.0.get(peer)
    }
    #[inline]
    fn vv_contains(&self, peer: &PeerID) -> bool {
        self.0.contains_key(peer)
    }
    #[inline]
    fn vv_iter(&self) -> Self::Iter<'_> {
        self.0.iter()
    }
}

impl VvRead for ImVersionVector {
    type Iter<'a> = ImVersionVectorIter<'a>;
    #[inline]
    fn vv_get(&self, peer: &PeerID) -> Option<&Counter> {
        self.get(peer)
    }
    #[inline]
    fn vv_contains(&self, peer: &PeerID) -> bool {
        self.contains_key(peer)
    }
    #[inline]
    fn vv_iter(&self) -> Self::Iter<'_> {
        self.iter()
    }
}

fn vv_eq<T: VvRead>(a: &T, b: &T) -> bool {
    a.vv_iter().all(|(client, counter)| {
        normalize_vv_counter(*b.vv_get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
    }) && b.vv_iter().all(|(client, counter)| {
        normalize_vv_counter(*a.vv_get(client).unwrap_or(&0)) == normalize_vv_counter(*counter)
    })
}

fn vv_partial_cmp<T: VvRead>(a: &T, b: &T) -> Option<Ordering> {
    let mut self_greater = true;
    let mut other_greater = true;
    let mut eq = true;
    for (client_id, other_end) in b.vv_iter() {
        let other_end = normalize_vv_counter(*other_end);
        if let Some(self_end) = a.vv_get(client_id) {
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

    for (client_id, self_end) in a.vv_iter() {
        if !b.vv_contains(client_id) && normalize_vv_counter(*self_end) > 0 {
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

impl PartialEq for VersionVector {
    fn eq(&self, other: &Self) -> bool {
        vv_eq(self, other)
    }
}

impl Eq for VersionVector {}

impl PartialEq for ImVersionVector {
    fn eq(&self, other: &Self) -> bool {
        vv_eq(self, other)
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
        vv_partial_cmp(self, other)
    }
}

impl PartialOrd for ImVersionVector {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        vv_partial_cmp(self, other)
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

    fn sub_iter_by<'a, R: VvRead>(&'a self, rhs: &'a R) -> impl Iterator<Item = IdSpan> + 'a {
        self.iter().filter_map(move |(peer, &counter)| {
            let counter = normalize_vv_counter(counter);
            let rhs_counter = rhs.vv_get(peer).map_or(0, |&c| normalize_vv_counter(c));
            (counter > rhs_counter).then_some(IdSpan {
                peer: *peer,
                counter: CounterSpan {
                    start: rhs_counter,
                    end: counter,
                },
            })
        })
    }

    /// Returns the spans that are in `self` but not in `rhs`
    pub fn sub_iter<'a>(&'a self, rhs: &'a Self) -> impl Iterator<Item = IdSpan> + 'a {
        self.sub_iter_by(rhs)
    }

    /// Returns the spans that are in `self` but not in `rhs`
    pub fn sub_iter_im<'a>(
        &'a self,
        rhs: &'a ImVersionVector,
    ) -> impl Iterator<Item = IdSpan> + 'a {
        self.sub_iter_by(rhs)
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
        self.extend_peer(id.peer, new_end)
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

    #[inline]
    pub fn includes_vv(&self, other: &VersionVector) -> bool {
        other.iter().all(|(peer, &other_end)| {
            let other_end = normalize_vv_counter(other_end);
            other_end == 0
                || normalize_vv_counter(self.get(peer).copied().unwrap_or(0)) >= other_end
        })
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

    #[inline]
    pub fn extend_to_include_end_id(&mut self, id: ID) {
        self.extend_peer(id.peer, id.counter);
    }

    pub fn extend_to_include(&mut self, span: IdSpan) {
        let end = normalize_vv_counter(span.counter.norm_end());
        if end == 0 {
            if self.0.get(&span.peer).is_some_and(|counter| *counter < 0) {
                self.0.remove(&span.peer);
            }
            return;
        }
        self.extend_peer(span.peer, end);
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

    #[inline]
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).unwrap()
    }

    #[inline]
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
    use crate::dag::{AncestorCoverWalker, CoverTargets, Dag};
    use loro_common::{HasId, Lamport};

    // Keep only the ids of ops that are concurrent to each other.
    if last_ids.len() <= 1 {
        return Ok(last_ids.clone());
    }

    let deduped = filter_duplicated_peer_id(last_ids);
    let mut candidates = Vec::with_capacity(deduped.len());
    let mut targets = CoverTargets::new();
    for id in deduped {
        let Some(node) = dag.try_get(id)? else {
            return Err(loro_common::LoroError::FrontiersNotFound(id));
        };
        let lamport = node.lamport + (id.counter - node.cnt) as Lamport;
        targets.insert(id, lamport);
        candidates.push((id, lamport, node));
    }

    // Visit each ancestor node at most once across all kept heads, resolving
    // cached version vectors early via `AppDag::expand_cover_node`.
    loro_common::compact_sort::sort_by_key(&mut candidates, |(_, lamport, _)| *lamport);
    let mut walker = AncestorCoverWalker::new(targets);
    let mut frontiers = Vec::with_capacity(candidates.len());
    for (id, lamport, node) in candidates.into_iter().rev() {
        walker.walk_down_to(lamport, |node, targets, push| {
            dag.expand_cover_node(node, targets, push)
        })?;
        if walker.targets.take(id) {
            frontiers.push(id);
            walker.push(node.id_start(), id.counter, node.lamport, node);
        }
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
        Self(map)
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

    #[test]
    fn persistent_vv_map_parity_collisions_and_structural_sharing() {
        use super::persistent_vv::PersistentVvMap;
        use rand::{rngs::StdRng, Rng, SeedableRng};

        let mut map = PersistentVvMap::default();
        let mut model: FxHashMap<PeerID, Counter> = FxHashMap::default();
        assert!(map.is_empty());
        assert_eq!(map.len(), 0);
        assert!(map.get_mut(&123).is_none());
        assert!(map.remove(&123).is_none());

        // Populate 1,024 peers so multiple HAMT levels exist and share structure on clone+update.
        for peer in 0..1024u64 {
            let val = peer as Counter * 3 + 1;
            assert_eq!(map.insert(peer, val), model.insert(peer, val));
        }
        assert_eq!(map.len(), 1024);
        assert!(!map.is_empty());

        let base = map.clone();
        assert!(base.ptr_eq(&map));

        // Misses on a shared clone must not detach root.
        assert!(map.get_mut(&99_999_999).is_none());
        assert!(map.remove(&99_999_999).is_none());
        assert!(base.ptr_eq(&map));

        // Updating one peer clones only one root-to-leaf path (31 of 32 top-level branches stay shared).
        assert_eq!(map.insert(42, 777), model.insert(42, 777));
        assert!(!base.ptr_eq(&map));
        assert_eq!(base.shared_top_branches(&map), 31);
        assert_eq!(*base.get(&42).unwrap(), 42 * 3 + 1);
        assert_eq!(*map.get(&42).unwrap(), 777);

        if let Some(v) = map.get_mut(&42) {
            *v = 888;
        }
        model.insert(42, 888);
        assert_eq!(*map.get(&42).unwrap(), 888);

        // Randomized ops (inserts, overwrites, get_mut, removes) across deep prefix keys and 64-bit ids.
        let mut rng = StdRng::seed_from_u64(0x5eed_c0de_2026);
        let pool: Vec<PeerID> = (0..1800)
            .map(|i| {
                if i < 200 {
                    (i as u64) << 59
                } else {
                    rng.gen::<u64>()
                }
            })
            .collect();

        for step in 0..5000 {
            let key = pool[rng.gen_range(0..pool.len())];
            match rng.gen_range(0..4) {
                0 => {
                    let val = rng.gen_range(0..100_000);
                    assert_eq!(map.insert(key, val), model.insert(key, val));
                }
                1 => {
                    let old_model = model.get(&key).copied();
                    assert_eq!(map.get(&key).copied(), old_model);
                    assert_eq!(map.contains_key(&key), model.contains_key(&key));
                }
                2 => {
                    let new_val = step;
                    let m_mut = map.get_mut(&key);
                    let ref_mut = model.get_mut(&key);
                    assert_eq!(m_mut.as_deref().copied(), ref_mut.as_deref().copied());
                    if let (Some(a), Some(b)) = (m_mut, ref_mut) {
                        *a = new_val;
                        *b = new_val;
                    }
                }
                _ => {
                    assert_eq!(map.remove(&key), model.remove(&key));
                }
            }
            if step % 250 == 0 {
                let mut got: Vec<(PeerID, Counter)> = map.iter().map(|(&k, &v)| (k, v)).collect();
                let mut expected: Vec<(PeerID, Counter)> =
                    model.iter().map(|(&k, &v)| (k, v)).collect();
                got.sort_unstable();
                expected.sort_unstable();
                assert_eq!(got, expected);
                assert_eq!(map.len(), model.len());
            }
        }

        // Drain everything via remove and verify empty state and branch collapse.
        let keys: Vec<PeerID> = model.keys().copied().collect();
        for k in keys {
            assert_eq!(map.remove(&k), model.remove(&k));
        }
        assert!(map.is_empty());
        assert_eq!(map.len(), 0);
        assert_eq!(map.iter().count(), 0);
        assert!(map.ptr_eq(&PersistentVvMap::default()));
    }
}
