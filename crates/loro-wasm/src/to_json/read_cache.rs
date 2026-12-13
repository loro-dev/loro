//! Adaptive JSON materialization cache for hot snapshots.
//! The private graph contains one *shallow* value per reachable container.
//! A container edge is a reference, never a copy of the target. Cold values
//! survive only if the KV store can name every resource changed since
//! the previous read. Both previous and current mutable overrides are
//! refreshed when their write stamp changes. User JS receives a fresh deep copy of the resolved graph.

use super::{
    js_fallback::{JsValueSink, SnapshotSource},
    walker::{walk_snapshot_container, walk_snapshot_doc_roots, ContainerData},
};
use crate::JsResult;
use loro_internal::{
    loro_common::{ContainerID, ContainerType, Counter, InternalString, PeerID},
    FxHashMap, LoroDoc, SnapshotReader,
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
// A link retains only a shallow template and the locations of mutable
// children. Primitive strings may be shared. Never share mutable values
// with a caller. Both traversals are iterative for arbitrarily deep data.
export function setLink(link, value) {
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
  const result = copy(start);
  while (depth) {
    const frame = stack[depth-1], edge = frame.edge;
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
    fn materialize(root: &JsValue, mark: bool) -> JsResult<JsValue>;
    fn takeMark(link: &JsValue) -> bool;
}

#[derive(Default)]
pub(crate) struct ReadCache {
    enabled: Cell<Option<bool>>,
    large_read: Cell<bool>,
    generation: Cell<usize>,
    data: Cell<Option<Box<Cache>>>,
}

// A first read visits the whole snapshot. Subsequent reads usually look
// up only the children of the few changed parents. Keep the original
// links sorted, grouped by writer and kind. No cloned JS handles, root
// names, sparse hash slots or 64-bit peer IDs per frozen entry.
#[derive(Default)]
struct Links {
    len: usize,
    roots: FxHashMap<ContainerID, JsValue>,
    normal: FxHashMap<(PeerID, ContainerType), Group>,
}

#[derive(Default)]
struct Group {
    frozen: Box<[(Counter, JsValue)]>,
    recent: FxHashMap<Counter, JsValue>,
}

impl Links {
    fn get(&self, id: &ContainerID) -> Option<&JsValue> {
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

    fn insert(&mut self, id: &ContainerID, link: JsValue) {
        debug_assert!(self.get(id).is_none());
        match id {
            ContainerID::Normal {
                peer,
                counter,
                container_type,
            } => {
                self.normal
                    .entry((*peer, *container_type))
                    .or_default()
                    .recent
                    .insert(*counter, link);
            }
            ContainerID::Root { .. } => {
                self.roots.insert(id.clone(), link);
            }
        }
        self.len += 1;
    }

    /// Marking piggybacks on the JS copy. Remove unreachable templates
    /// and merge the recent slots without decoding a growing document again.
    fn compact(&mut self, marked: bool) {
        if marked {
            self.roots.retain(|_, link| takeMark(link));
        }
        let mut len = self.roots.len();
        self.normal.retain(|_, group| {
            let mut entries = std::mem::take(&mut group.frozen).into_vec();
            if marked {
                entries.retain(|(_, link)| takeMark(link));
                group.recent.retain(|_, link| takeMark(link));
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

struct Cache {
    epoch: loro_internal::kv_store::ReadRevision,
    links: Links,
    overrides: FxHashMap<ContainerID, (Arc<()>, bool)>,
    last_size: usize,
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
        self.large_read.set(containers >= 128);
    }

    fn use_cache(&self) -> bool {
        if let Some(enabled) = self.enabled.get() {
            return enabled;
        }
        if !self.large_read.get() {
            return false;
        }
        // Avoid scanning all live documents on a read. Reserve headroom
        // for an incoming update and for the next materialization.
        let live = loro_internal::memory::tracked_allocated_heap_bytes();
        let limit = loro_internal::global_memory_budget()
            .effective_high_watermark()
            .unwrap_or(u64::MAX)
            .min(64 * 1024 * 1024);
        if live >= limit {
            self.clear();
            return false;
        }
        true
    }

    pub(crate) fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.large_read.set(false);
        self.data.take();
    }
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.set(Some(enabled));
        if !enabled {
            self.clear()
        }
    }
    pub(crate) fn read(
        &self,
        doc: &LoroDoc,
        container: Option<&ContainerID>,
    ) -> JsResult<Option<JsValue>> {
        if !self.use_cache() {
            return Ok(None);
        }
        let generation = self.generation.get();
        let saved = self.data.take();
        let (reader, epoch, roots) = {
            let mut state = doc.app_state().lock();
            // An unlinked override can become visible through an edited
            // parent. Only skip slots for which a private link already exists.
            let reader = match &saved {
                Some(cache) => state.incremental_snapshot_reader(&cache.epoch, &|id, stamp| {
                    cache
                        .overrides
                        .get(id)
                        .is_some_and(|(old, _)| Arc::ptr_eq(old, stamp))
                        && cache.links.get(id).is_some()
                })?,
                None => state.snapshot_reader(true)?,
            };
            let Some(reader) = reader else {
                return Ok(None);
            };
            let Some(epoch) = reader.epoch() else {
                return Ok(None);
            };
            let mut roots = if container.is_none() {
                state.visible_root_containers()?
            } else {
                Vec::new()
            };
            loro_internal::loro_common::compact_sort::sort_by(&mut roots, |a, b| {
                a.0.as_str().cmp(b.0.as_str())
            });
            let roots = roots
                .into_iter()
                .map(|(name, _, id, _)| (name, id))
                .collect();
            (reader, epoch, roots)
        };
        // A checkpoint flushes dirty containers into KV. Refresh exactly
        // those keys, even if the wrappers have since been evicted.
        let changes = saved
            .as_ref()
            .and_then(|x| epoch.changes_since(&x.epoch))
            .and_then(|keys| {
                keys.iter()
                    .map(|k| ContainerID::try_from_bytes(k).ok())
                    .collect::<Option<Vec<_>>>()
            });
        let (mut cache, changed) = match (saved, changes) {
            (Some(mut cache), Some(keys)) => {
                cache.epoch = epoch.into_cursor();
                (cache, keys)
            }
            _ => (
                Box::new(Cache {
                    epoch: epoch.into_cursor(),
                    links: Links::default(),
                    overrides: FxHashMap::default(),
                    last_size: 0,
                    reads: 0,
                }),
                vec![],
            ),
        };
        let result = cache.render(&reader, roots, container, changed)?;
        if self.generation.get() == generation && self.use_cache() {
            self.data.set(Some(cache));
        }
        Ok(Some(result))
    }
}

pub(super) struct CellWalk<'a> {
    reader: &'a SnapshotReader,
    slots: &'a mut Links,
    pending: &'a mut Vec<ContainerID>,
    first: bool,
    deep: bool,
}

impl CellWalk<'_> {
    pub(super) fn visit(
        &mut self,
        id: ContainerID,
        sink: &mut JsValueSink,
    ) -> JsResult<ContainerData<'static>> {
        if self.first {
            self.first = false;
            return super::js_fallback::read_snapshot(self.reader, id, self.deep, sink);
        }
        let link = if let Some(link) = self.slots.get(&id) {
            link.clone()
        } else {
            let link = newLink();
            self.slots.insert(&id, link.clone());
            self.pending.push(id);
            link
        };
        sink.attach(link)?;
        Ok(ContainerData::Emitted)
    }
}

impl Cache {
    fn render(
        &mut self,
        reader: &SnapshotReader,
        roots: Vec<(InternalString, ContainerID)>,
        container: Option<&ContainerID>,
        changed: Vec<ContainerID>,
    ) -> JsResult<JsValue> {
        // Dirty wrappers can live for many edits. Rebuild only those whose
        // state was borrowed mutably, replaced, or returned to cold storage.
        let mut pending = changed;
        for (id, stamp) in reader.stamped_overrides() {
            match self.overrides.get_mut(id) {
                Some((prev, seen)) => {
                    if !Arc::ptr_eq(prev, stamp) {
                        *prev = stamp.clone();
                        pending.push(id.clone());
                    }
                    *seen = true;
                }
                None => {
                    self.overrides.insert(id.clone(), (stamp.clone(), true));
                    pending.push(id.clone());
                }
            }
        }
        self.overrides.retain(|id, (_, seen)| {
            if !std::mem::take(seen) {
                pending.push(id.clone());
                return false;
            }
            true
        });
        let mut seen = loro_internal::FxHashSet::default();
        pending.retain(|id| self.links.get(id).is_some() && seen.insert(id.clone()));
        let mut sink = JsValueSink::private();
        let root = {
            let mut src = SnapshotSource::Cells(CellWalk {
                reader,
                slots: &mut self.links,
                pending: &mut pending,
                first: false,
                deep: container.is_some(),
            });
            if let Some(id) = container {
                // Container toJSON preserves deep-value map order. Never share
                // these templates with a document reader (different key order).
                walk_snapshot_container(&mut src, &mut sink, Cow::Borrowed(id))?;
            } else {
                let refs = roots
                    .into_iter()
                    .map(|(name, id)| (name, Cow::Owned(id)))
                    .collect();
                walk_snapshot_doc_roots(&mut src, &mut sink, refs)?;
            }
            std::mem::take(&mut sink.root)
        };
        while let Some(id) = pending.pop() {
            let mut src = SnapshotSource::Cells(CellWalk {
                reader,
                slots: &mut self.links,
                pending: &mut pending,
                first: true,
                deep: container.is_some(),
            });
            walk_snapshot_container(&mut src, &mut sink, Cow::Borrowed(&id))?;
            setLink(self.links.get(&id).unwrap(), std::mem::take(&mut sink.root))?;
        }
        self.reads += 1;
        let mark = self.reads == 64
            || (self.last_size > 0
                && self.links.len.saturating_sub(self.last_size)
                    > (self.last_size / 4).clamp(512, 8192));
        let result = materialize(&root, mark)?;
        if self.last_size == 0 || mark {
            self.links.compact(mark);
            self.last_size = self.links.len;
            self.reads = 0;
        }
        Ok(result)
    }
}
