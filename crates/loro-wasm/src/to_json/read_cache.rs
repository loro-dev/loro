//! Adaptive JSON materialization cache for hot snapshots.
//! The private graph contains one *shallow* value per reachable container.
//! A container edge is a [`PrivateLink`], never a copy of the target. Cold values
//! survive only if the KV store can name every resource changed since the
//! previous read (tracked via a lightweight [`ReadCursor`]). Both previous and
//! current mutable overrides are refreshed when their write stamp changes. User
//! JS receives a fresh deep copy of the resolved graph.

use super::{
    js_fallback::{JsValueSink, SnapshotRoots, SnapshotSource},
    walker::{walk_snapshot_container, ContainerData},
};
use crate::JsResult;
use loro_internal::{
    kv_store::ReadCursor,
    loro_common::{ContainerID, ContainerType, Counter, PeerID},
    FxHashMap, LoroDoc, SnapshotRead, SnapshotReader,
};
use std::{borrow::Cow, cell::Cell, sync::Arc};
use wasm_bindgen::prelude::*;

#[wasm_bindgen(inline_js = "
const put = Object.defineProperty, isArray = Array.isArray, keys = Object.keys;
const U8 = Uint8Array, A = Array, noProto = Object.setPrototypeOf;
const slice = Function.prototype.call.bind(A.prototype.slice);
class Link { value = null; kind = 0; first = null; visiting = false; live = false; }
export function takeMark(link) {
  const live = link.live;
  link.live = false;
  return live;
}
export function newLink() { return new Link(); }

export function privateArray(n) {
  // Private templates are not instances of a user-supplied array species.
  // A null prototype also keeps inherited setters out of the work stack.
  return noProto(new A(n), null);
}
export function hiddenWrite(target, key, value) {
  put(target, key, {__proto__:null, value, enumerable:true, writable:true, configurable:true});
}
export function hiddenIndex(target, index, value) {
  put(target, index, {__proto__:null, value, enumerable:true, writable:true, configurable:true});
}
// A link retains only a shallow template and the locations of mutable
// children. Primitive strings may be shared. Never share mutable values
// with a caller. Both traversals are iterative for arbitrarily deep data.
export function setLink(link, value) {
  if (value instanceof Link) throw new Error('nested Link passed to setLink');
  let pending, depth = 0;
  link.value = value;
  for (;;) {
    link.first = null;
    const x = link.value;
    if (x === null || typeof x !== 'object') {
      link.kind = 0;
    } else if (x instanceof U8) {
      link.kind = 1;
    } else {
      const array = isArray(x), own = array ? null : keys(x);
      link.kind = array ? 2 : 3;
      for (let i = (array ? x.length : own.length) - 1; i >= 0; i--) {
        const key = array ? i : own[i];
        let child = x[key];
        if (child === null || typeof child !== 'object') continue;
        if (!(child instanceof Link)) {
          const nested = new Link();
          nested.value = child;
          (pending ??= privateArray(0))[depth++] = nested;
          child = nested;
        }
        link.first = {key, child, next: link.first};
        x[key] = null;
      }
    }
    if (!depth) break;
    link = pending[--depth];
  }
}
// Slicing a null-prototype array takes the generic path in JS engines.
// Literal slots are own data properties even if the caller has installed
// setters on Array.prototype. Keep slice for longer arrays and deep lists.
function copyArray(x) {
  switch (x.length) {
    case 0: return [];
    case 1: return [x[0]];
    case 2: return [x[0], x[1]];
    case 3: return [x[0], x[1], x[2]];
    case 4: return [x[0], x[1], x[2], x[3]];
    default: return slice(x);
  }
}
export function materialize(root, mark) {
  // A single-container read starts directly at its private link.
  const start = root instanceof Link ? root : new Link();
  if (start === root) {
    if (mark) start.live = true;
  } else {
    setLink(start, root);
  }
  const stack = privateArray(0);
  let depth = 0;
  function copy(cell) {
    if (cell.kind === 0) return cell.value;
    if (cell.kind === 1) return new U8(cell.value);
    // Keep the common leaf copy free of stack work. The separate spread
    // sites also let JS engines specialize for different object shapes.
    if (!cell.first) return cell.kind === 2 ? copyArray(cell.value) : {...cell.value};
    if (cell.visiting) throw new Error('cyclic Loro container value');
    cell.visiting = true;
    const out = cell.kind === 2 ? copyArray(cell.value) : {...cell.value};
    const frame = stack[depth] ??= {cell:null, out:null, edge:null};
    frame.out = out;
    frame.cell = cell;
    frame.edge = cell.first;
    depth++;
    return out;
  }
  try {
    const result = copy(start);
    while (depth) {
      const frame = stack[depth - 1], edge = frame.edge;
      if (edge) {
        frame.edge = edge.next;
        if (mark) edge.child.live = true;
        // All keys are own, writable data properties, including __proto__.
        frame.out[edge.key] = edge.child.kind === 0 ? edge.child.value : copy(edge.child);
      } else {
        frame.cell.visiting = false;
        depth--;
      }
    }
    return result;
  } finally {
    while (depth) stack[--depth].cell.visiting = false;
  }
}
")]
extern "C" {
    pub(super) fn privateArray(n: u32) -> JsValue;
    fn newLink() -> JsValue;
    #[wasm_bindgen(catch)]
    fn setLink(link: &JsValue, value: JsValue) -> JsResult<()>;
    #[wasm_bindgen(catch)]
    pub(super) fn hiddenWrite(target: &JsValue, key: &JsValue, value: &JsValue) -> JsResult<()>;
    #[wasm_bindgen(catch)]
    pub(super) fn hiddenIndex(target: &JsValue, index: u32, value: &JsValue) -> JsResult<()>;
    #[wasm_bindgen(catch)]
    fn materialize(root: &JsValue, mark: bool) -> JsResult<JsValue>;
    fn takeMark(link: &JsValue) -> bool;
}

/// Opaque handle to a private JS `Link` template cell.
///
/// Wrapping `JsValue` prevents private graph links from accidentally escaping
/// into user-visible JS values without passing through `materialize`.
#[derive(Clone)]
struct PrivateLink(JsValue);

impl PrivateLink {
    fn new() -> Self {
        Self(newLink())
    }

    #[inline]
    fn as_js(&self) -> &JsValue {
        &self.0
    }

    #[inline]
    fn into_js(self) -> JsValue {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachePolicy {
    Auto { qualified: bool },
    ForcedOn,
    ForcedOff,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self::Auto { qualified: false }
    }
}

pub(super) enum CacheReadOutcome {
    /// Satisfied from the private template cache (or its captured lazy walk).
    Hit(JsValue),
    /// Cache did not produce a value. `try_lazy` is `false` when the document
    /// was already confirmed below the snapshot-reader threshold so the caller
    /// can skip `try_lazy` and go directly to the budgeted JSON string path.
    Miss { try_lazy: bool },
}

#[derive(Default)]
pub(crate) struct ReadCache {
    policy: Cell<CachePolicy>,
    generation: Cell<usize>,
    data: Cell<Option<Box<Cache>>>,
}

/// RAII checkout guard for [`ReadCache`].
///
/// Bumping `generation` on checkout ensures that if a reentrant read or
/// `clear()` runs while an outer read is in flight, the outer read's `commit`
/// sees a mismatched generation and drops its stale cache rather than
/// clobbering the fresher inner cache.
struct CacheLease<'a> {
    owner: &'a ReadCache,
    generation: usize,
    saved: Option<Box<Cache>>,
}

impl<'a> CacheLease<'a> {
    fn checkout(owner: &'a ReadCache) -> Self {
        let generation = owner.generation.get().wrapping_add(1);
        owner.generation.set(generation);
        Self {
            owner,
            generation,
            saved: owner.data.take(),
        }
    }

    #[inline]
    fn is_current(&self) -> bool {
        self.owner.generation.get() == self.generation
    }

    fn commit(self, cache: Box<Cache>) {
        if self.is_current() && self.owner.is_cache_eligible() {
            self.owner.data.set(Some(cache));
        }
    }
}

// A first read visits the whole snapshot. Subsequent reads usually look
// up only the children of the few changed parents. Keep the original
// links sorted, grouped by writer and kind. No cloned JS handles, root
// names, sparse hash slots or 64-bit peer IDs per frozen entry.
struct Links<V = PrivateLink> {
    len: usize,
    roots: FxHashMap<ContainerID, V>,
    normal: FxHashMap<(PeerID, ContainerType), Group<V>>,
}

impl<V> Default for Links<V> {
    fn default() -> Self {
        Self {
            len: 0,
            roots: FxHashMap::default(),
            normal: FxHashMap::default(),
        }
    }
}

struct Group<V> {
    frozen: Box<[(Counter, V)]>,
    recent: FxHashMap<Counter, V>,
}

impl<V> Default for Group<V> {
    fn default() -> Self {
        Self {
            frozen: Box::new([]),
            recent: FxHashMap::default(),
        }
    }
}

impl<V> Links<V> {
    fn contains(&self, id: &ContainerID) -> bool {
        self.get(id).is_some()
    }

    fn get(&self, id: &ContainerID) -> Option<&V> {
        match id {
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => {
                let group = self.normal.get(&(*peer, *container_type))?;
                if let Some(value) = group.recent.get(counter) {
                    return Some(value);
                }
                let pos = group.frozen.binary_search_by_key(counter, |p| p.0).ok()?;
                Some(&group.frozen[pos].1)
            }
            ContainerID::Root { .. } => self.roots.get(id),
        }
    }

    fn get_or_insert_with(&mut self, id: &ContainerID, make: impl FnOnce() -> V) -> (&V, bool) {
        match id {
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => {
                let group = self.normal.entry((*peer, *container_type)).or_default();
                if let Ok(pos) = group.frozen.binary_search_by_key(counter, |p| p.0) {
                    return (&group.frozen[pos].1, false);
                }
                let mut inserted = false;
                let value = group.recent.entry(*counter).or_insert_with(|| {
                    inserted = true;
                    make()
                });
                if inserted {
                    self.len += 1;
                }
                (value, inserted)
            }
            ContainerID::Root { .. } => {
                let mut inserted = false;
                let value = self.roots.entry(id.clone()).or_insert_with(|| {
                    inserted = true;
                    make()
                });
                if inserted {
                    self.len += 1;
                }
                (value, inserted)
            }
        }
    }

    #[cfg(test)]
    fn insert(&mut self, id: &ContainerID, link: V) {
        let (_, inserted) = self.get_or_insert_with(id, || link);
        debug_assert!(inserted);
    }

    fn compact_with(&mut self, marked: bool, mut is_live: impl FnMut(&V) -> bool) {
        if marked {
            self.roots.retain(|_, link| is_live(link));
        }
        let mut len = self.roots.len();
        self.normal.retain(|_, group| {
            // Fast path: nothing to sweep and `recent` hasn't reached the freeze threshold.
            if !marked && group.recent.len() < 64 {
                let count = group.frozen.len() + group.recent.len();
                len += count;
                return count != 0;
            }
            let mut entries = std::mem::take(&mut group.frozen).into_vec();
            if marked {
                entries.retain(|(_, link)| is_live(link));
                group.recent.retain(|_, link| is_live(link));
            }
            if group.recent.len() >= 64 {
                entries.extend(std::mem::take(&mut group.recent));
                loro_internal::loro_common::compact_sort::sort_by(&mut entries, |a, b| {
                    a.0.cmp(&b.0)
                });
            }
            let count = entries.len() + group.recent.len();
            group.frozen = entries.into_boxed_slice();
            len += count;
            count != 0
        });
        self.len = len;
    }
}

impl Links<PrivateLink> {
    /// Marking piggybacks on the JS copy. Remove unreachable templates
    /// and merge the recent slots without decoding a growing document again.
    fn compact(&mut self, marked: bool) {
        self.compact_with(marked, |link| takeMark(link.as_js()));
    }
}

struct Cache {
    epoch: ReadCursor,
    links: Links<PrivateLink>,
    overrides: FxHashMap<ContainerID, Arc<()>>,
    last_compacted_size: Option<usize>,
    reads: u8,
}

// A new JS handle must not retain or mutate another handle's templates.
impl Clone for ReadCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl ReadCache {
    // Measure work already done on the first read. A large document may
    // have tiny views, or just one large string. Neither merits a graph.
    pub(super) fn observe(&self, containers: usize) {
        if matches!(self.policy.get(), CachePolicy::Auto { .. }) {
            self.policy.set(CachePolicy::Auto {
                qualified: containers >= super::READ_CACHE_MIN_CONTAINERS,
            });
        }
    }

    /// Pure eligibility check (no state mutation): returns whether the policy
    /// allows caching and live heap stays below the cache headroom ceiling.
    fn is_cache_eligible(&self) -> bool {
        match self.policy.get() {
            CachePolicy::ForcedOn => return true,
            CachePolicy::ForcedOff => return false,
            CachePolicy::Auto { qualified: false } => return false,
            CachePolicy::Auto { qualified: true } => {}
        }
        // Avoid scanning all live documents on a read. Reserve headroom
        // for an incoming update and for the next materialization.
        let live = loro_internal::memory::tracked_allocated_heap_bytes();
        let limit = loro_internal::global_memory_budget()
            .effective_high_watermark()
            .unwrap_or(u64::MAX)
            .min(64 * 1024 * 1024);
        live < limit
    }

    pub(crate) fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if matches!(self.policy.get(), CachePolicy::Auto { .. }) {
            self.policy.set(CachePolicy::Auto { qualified: false });
        }
        self.data.take();
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        if enabled {
            self.policy.set(CachePolicy::ForcedOn);
        } else {
            self.policy.set(CachePolicy::ForcedOff);
            self.clear();
        }
    }

    pub(super) fn read(
        &self,
        doc: &LoroDoc,
        container: Option<&ContainerID>,
    ) -> JsResult<CacheReadOutcome> {
        if !self.is_cache_eligible() {
            if matches!(self.policy.get(), CachePolicy::Auto { qualified: true }) {
                // Memory headroom exceeded: drop any cached templates once here
                // rather than mutating inside `is_cache_eligible()`.
                self.clear();
            }
            return Ok(CacheReadOutcome::Miss { try_lazy: true });
        }
        let mut lease = CacheLease::checkout(self);
        // An unlinked override can become visible through an edited parent.
        // Only skip slots for which a private link already exists. Note that
        // `contains` only inspects Rust maps and never calls JS under the
        // `DocState` lock.
        let captured = match lease.saved.as_ref() {
            Some(cache) => SnapshotRoots::capture(
                doc,
                container,
                SnapshotRead::Incremental {
                    previous: &cache.epoch,
                    already_rendered: &|id, stamp| {
                        cache
                            .overrides
                            .get(id)
                            .is_some_and(|old| Arc::ptr_eq(old, stamp))
                            && cache.links.contains(id)
                    },
                },
            ),
            None => SnapshotRoots::capture(doc, container, SnapshotRead::Cached),
        };
        let Some((reader, roots)) = captured? else {
            return Ok(CacheReadOutcome::Miss { try_lazy: false });
        };
        let Some(epoch) = reader.epoch() else {
            // Backend lacks read epochs; reuse the captured `(reader, roots)`
            // directly instead of leaking them back to `mod.rs`.
            let (value, visited) = super::js_fallback::walk_lazy_captured(&reader, roots)?;
            self.observe(visited);
            return Ok(CacheReadOutcome::Hit(value));
        };
        // A checkpoint flushes dirty containers into KV. Refresh exactly
        // those keys, even if the wrappers have since been evicted.
        let changes = lease
            .saved
            .as_ref()
            .and_then(|x| epoch.changes_since_cursor(&x.epoch))
            .and_then(|keys| {
                keys.iter()
                    .map(|k| ContainerID::try_from_bytes(k).ok())
                    .collect::<Option<Vec<_>>>()
            });
        let cursor = epoch.cursor();
        let (mut cache, changed) = match (lease.saved.take(), changes) {
            (Some(mut cache), Some(keys)) => {
                cache.epoch = cursor;
                (cache, keys)
            }
            _ => (
                Box::new(Cache {
                    epoch: cursor,
                    links: Links::default(),
                    overrides: FxHashMap::default(),
                    last_compacted_size: None,
                    reads: 0,
                }),
                vec![],
            ),
        };
        let result = cache.render(&reader, roots, changed)?;
        lease.commit(cache);
        Ok(CacheReadOutcome::Hit(result))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalkStep {
    ExpandRoot,
    LinkChild,
}

pub(super) struct CellWalk<'a> {
    reader: &'a SnapshotReader,
    slots: &'a mut Links<PrivateLink>,
    pending: &'a mut Vec<(ContainerID, PrivateLink)>,
    step: WalkStep,
    deep: bool,
}

impl<'a> CellWalk<'a> {
    pub(super) fn visit(
        &mut self,
        id: ContainerID,
        sink: &mut JsValueSink,
    ) -> JsResult<ContainerData<'a>> {
        if self.step == WalkStep::ExpandRoot {
            self.step = WalkStep::LinkChild;
            return super::js_fallback::read_snapshot(self.reader, id, self.deep, sink);
        }
        let (link, inserted) = self.slots.get_or_insert_with(&id, PrivateLink::new);
        let link = link.clone();
        if inserted {
            self.pending.push((id, link.clone()));
        }
        sink.attach(link.into_js())?;
        Ok(ContainerData::Emitted)
    }
}

impl Cache {
    fn render(
        &mut self,
        reader: &SnapshotReader,
        roots: SnapshotRoots<'_>,
        changed: Vec<ContainerID>,
    ) -> JsResult<JsValue> {
        // Dirty wrappers can live for many edits. Rebuild only those whose
        // state was borrowed mutably, replaced, or returned to cold storage.
        let mut dirty_ids = changed;
        let mut next_overrides = FxHashMap::default();
        for (id, stamp) in reader.stamped_overrides() {
            let unchanged = self
                .overrides
                .remove(id)
                .is_some_and(|prev| Arc::ptr_eq(&prev, stamp));
            if !unchanged {
                dirty_ids.push(id.clone());
            }
            next_overrides.insert(id.clone(), stamp.clone());
        }
        // Any previously overridden container no longer in the dirty overlay
        // returned to cold KV (or was evicted/flushed) and must be refreshed.
        dirty_ids.extend(self.overrides.drain().map(|(id, _)| id));
        self.overrides = next_overrides;
        let mut seen = loro_internal::FxHashSet::default();
        let mut pending: Vec<(ContainerID, PrivateLink)> = dirty_ids
            .into_iter()
            .filter_map(|id| {
                let link = self.links.get(&id)?;
                seen.insert(id.clone()).then(|| (id, link.clone()))
            })
            .collect();
        let mut sink = JsValueSink::private();
        let deep = roots.deep();
        let root = {
            let mut src = SnapshotSource::Cells(CellWalk {
                reader,
                slots: &mut self.links,
                pending: &mut pending,
                step: WalkStep::LinkChild,
                deep,
            });
            roots.walk(&mut src, &mut sink)?;
            sink.take_root()
        };
        while let Some((id, link)) = pending.pop() {
            let mut src = SnapshotSource::Cells(CellWalk {
                reader,
                slots: &mut self.links,
                pending: &mut pending,
                step: WalkStep::ExpandRoot,
                deep,
            });
            walk_snapshot_container(&mut src, &mut sink, Cow::Borrowed(&id))?;
            setLink(link.as_js(), sink.take_root())?;
        }
        self.materialize_and_sweep(&root)
    }

    /// Materialize the JS view and immediately sweep any marked links so the
    /// two-phase `materialize(_, mark)` -> `links.compact(mark)` contract can
    /// never be split or called out of order.
    fn materialize_and_sweep(&mut self, root: &JsValue) -> JsResult<JsValue> {
        self.reads = self.reads.saturating_add(1);
        let mark = self.reads >= 64
            || self.last_compacted_size.is_some_and(|last| {
                self.links.len.saturating_sub(last) > (last / 4).clamp(512, 8192)
            });
        let result = materialize(root, mark)?;
        if self.last_compacted_size.is_none() || mark {
            self.links.compact(mark);
            self.last_compacted_size = Some(self.links.len);
            self.reads = 0;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_freezes_at_64_sorts_and_sweeps_unreachable_entries() {
        use loro_internal::ID;
        let mut links: Links<u32> = Links::default();
        let root = ContainerID::new_root("r", ContainerType::Map);
        links.insert(&root, 999);
        for c in (0..70).rev() {
            let id = ContainerID::new_normal(ID::new(1, c), ContainerType::Map);
            links.insert(&id, c as u32);
        }
        assert_eq!(links.len, 71);
        // Unmarked compact freezes the 70-entry group into sorted binary-search storage.
        links.compact_with(false, |_| true);
        let group = &links.normal[&(1, ContainerType::Map)];
        assert!(group.recent.is_empty());
        assert_eq!(group.frozen.len(), 70);
        for c in 0..70 {
            let id = ContainerID::new_normal(ID::new(1, c), ContainerType::Map);
            assert_eq!(links.get(&id), Some(&(c as u32)));
        }
        // Short-circuit path leaves frozen untouched when < 64 recent entries.
        let extra = ContainerID::new_normal(ID::new(1, 100), ContainerType::Map);
        links.insert(&extra, 100);
        let frozen_ptr = links.normal[&(1, ContainerType::Map)].frozen.as_ptr();
        links.compact_with(false, |_| true);
        assert_eq!(
            links.normal[&(1, ContainerType::Map)].frozen.as_ptr(),
            frozen_ptr
        );
        // Mark-sweep retains only even values and drops root.
        links.compact_with(true, |&v| v % 2 == 0);
        assert!(!links.contains(&root));
        assert!(links.contains(&extra));
        assert_eq!(links.len, 36);
    }

    #[test]
    fn cache_policy_and_reentrant_lease_prevent_stale_clobber() {
        let rc = ReadCache::default();
        assert!(!rc.is_cache_eligible());
        rc.observe(crate::to_json::READ_CACHE_MIN_CONTAINERS - 1);
        assert!(!rc.is_cache_eligible());
        rc.observe(crate::to_json::READ_CACHE_MIN_CONTAINERS);
        assert!(rc.is_cache_eligible());
        rc.clear();
        assert!(!rc.is_cache_eligible());

        rc.set_enabled(true);
        assert!(rc.is_cache_eligible());
        // ForcedOn survives clear().
        rc.clear();
        assert!(rc.is_cache_eligible());
        rc.set_enabled(false);
        assert!(!rc.is_cache_eligible());
        // ForcedOff ignores observe().
        rc.observe(1000);
        assert!(!rc.is_cache_eligible());

        // Reentrant checkout invalidates outer lease so outer cannot clobber inner.
        rc.set_enabled(true);
        let outer = CacheLease::checkout(&rc);
        assert!(outer.is_current());
        let inner = CacheLease::checkout(&rc);
        assert!(!outer.is_current());
        assert!(inner.is_current());
        rc.clear();
        assert!(!inner.is_current());
    }
}
