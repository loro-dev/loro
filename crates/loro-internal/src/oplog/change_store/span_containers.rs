use loro_common::{
    Counter, FxHashMap, FxHashSet, HasCounterSpan, HasId, IdSpan, LoroResult, PeerID,
};

use super::{decode_block_key, visit_cold_span_blocks_locked, ChangeStore};
use crate::{
    change::Change,
    container::idx::ContainerIdx,
    kv_store::{ReadCursor, ReadRevision},
};

const MAX_CACHED_PEERS: usize = 1024;
const MAX_CACHED_ENTRIES: usize = 128 * 1024;

/// A concurrent import only needs the container ids touched by the old span.
/// Avoid keeping its decoded changes alive after the scan. Cache only complete
/// scans of persisted spans while the covered block keys remain unchanged.
/// Keep just the latest projection per peer so a forward extension can reuse
/// an already scanned prefix after an append-only flush.
///
/// Stores a lightweight [`ReadCursor`] (generation + log position) rather than
/// a cloned [`ReadRevision`] so holding this cache never pins the KV store's
/// recent-key changelog `Arc`.
#[derive(Debug, Clone)]
pub(super) struct SpanContainers {
    cursor: ReadCursor,
    spans: FxHashMap<PeerID, (IdSpan, Box<[ContainerIdx]>)>,
    entries: usize,
}

enum CachedSpanLookup<'a> {
    Exact(&'a [ContainerIdx]),
    Prefix {
        next_counter: Counter,
        ids: &'a [ContainerIdx],
    },
    Miss,
}

impl SpanContainers {
    fn new(cursor: ReadCursor) -> Self {
        Self {
            cursor,
            spans: FxHashMap::default(),
            entries: 0,
        }
    }

    fn refresh(&mut self, revision: &ReadRevision) -> bool {
        let Some(changes) = revision.changes_since_cursor(&self.cursor) else {
            return false;
        };
        if changes.is_empty() {
            return true;
        }
        for key in changes {
            let Some(id) = decode_block_key(key) else {
                continue;
            };
            // The first intersecting block can start BEFORE the span.
            if self
                .spans
                .get(&id.peer)
                .is_some_and(|(span, _)| id.counter < span.counter.end)
            {
                self.remove(id.peer);
            }
        }
        self.cursor = revision.cursor();
        !self.spans.is_empty()
    }

    fn remove(&mut self, peer: PeerID) {
        if let Some((_, ids)) = self.spans.remove(&peer) {
            self.entries -= ids.len();
        }
    }

    fn lookup(&self, span: IdSpan) -> CachedSpanLookup<'_> {
        let Some((old, cached)) = self.spans.get(&span.peer) else {
            return CachedSpanLookup::Miss;
        };
        if *old == span {
            CachedSpanLookup::Exact(cached)
        } else if old.counter.start == span.counter.start && old.counter.end < span.counter.end {
            CachedSpanLookup::Prefix {
                next_counter: old.counter.end,
                ids: cached,
            }
        } else {
            CachedSpanLookup::Miss
        }
    }

    fn insert(&mut self, span: IdSpan, ids: FxHashSet<ContainerIdx>) {
        self.remove(span.peer);
        if self.spans.len() < MAX_CACHED_PEERS && self.entries + ids.len() <= MAX_CACHED_ENTRIES {
            self.entries += ids.len();
            self.spans
                .insert(span.peer, (span, ids.into_iter().collect()));
        }
    }

    #[cfg(test)]
    pub(super) fn span_count(&self) -> usize {
        self.spans.len()
    }

    #[cfg(test)]
    pub(super) fn entry_count(&self) -> usize {
        self.entries
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        self.entries * std::mem::size_of::<ContainerIdx>()
            + std::mem::size_of_val(self)
            + self.spans.capacity()
                * (std::mem::size_of::<(PeerID, IdSpan, Box<[ContainerIdx]>)>() + 1)
    }
}

fn add_change_containers(
    change: &Change,
    span: IdSpan,
    containers: &mut FxHashSet<ContainerIdx>,
    last_container: &mut Option<ContainerIdx>,
) {
    let start_counter = span.counter.min().max(change.id.counter);
    let end_counter = span.counter.norm_end();
    let start = change
        .ops
        .binary_search_by(|op| op.ctr_last().cmp(&start_counter))
        .unwrap_or_else(|e| e);
    for op in &change.ops.vec()[start..] {
        if op.counter >= end_counter {
            break;
        }
        if *last_container != Some(op.container) {
            containers.insert(op.container);
            *last_container = Some(op.container);
        }
    }
}

impl ChangeStore {
    /// Collect all containers touched by ops inside `span`.
    /// When `stream_cold` is true, persisted prefixes are projected without
    /// pinning cold blocks in `mem_parsed_kv` (and cached per peer while the
    /// covered KV keys remain untouched); any unpersisted suffix falls back to
    /// the resident iterator.
    pub(crate) fn collect_span_containers(
        &self,
        span: IdSpan,
        stream_cold: bool,
        out: &mut FxHashSet<ContainerIdx>,
        last_container: &mut Option<ContainerIdx>,
    ) -> LoroResult<()> {
        let span = if stream_cold {
            let suffix = self.collect_cold_span(span, out)?;
            if suffix.counter.start == suffix.counter.end {
                return Ok(());
            }
            suffix
        } else {
            span
        };
        for change in self.try_iter_changes(span)? {
            add_change_containers(&change, span, out, last_container);
        }
        Ok(())
    }

    /// Project the persisted prefix of a forward span to touched containers.
    /// Return the unpersisted suffix for the normal iterator.
    pub(super) fn collect_cold_span(
        &self,
        span: IdSpan,
        out: &mut FxHashSet<ContainerIdx>,
    ) -> LoroResult<IdSpan> {
        if span.counter.start < 0 || span.counter.start >= span.counter.end {
            return Ok(span);
        }
        let mut kv = self.external_kv.lock();
        let mut inner = self.inner.lock();
        if inner.retired || !inner.start_vv.is_empty() {
            return Ok(span);
        }
        let persisted = self
            .external_vv
            .lock()
            .get(&span.peer)
            .copied()
            .unwrap_or(0);
        let split = span.counter.end.min(persisted);
        if split <= span.counter.start {
            return Ok(span);
        }
        let Some(revision) = kv.read_epoch() else {
            return Ok(span);
        };
        let suffix = IdSpan::new(span.peer, split, span.counter.end);
        let span = IdSpan::new(span.peer, span.counter.start, split);
        let mut first = span.id_start();
        let mut ids = FxHashSet::default();
        if let Some(index) = inner.scans.as_mut() {
            if !index.refresh(&revision) {
                inner.scans = None;
            } else {
                match index.lookup(span) {
                    CachedSpanLookup::Exact(cached) => {
                        out.extend(cached.iter().copied());
                        return Ok(suffix);
                    }
                    CachedSpanLookup::Prefix {
                        next_counter,
                        ids: cached,
                    } => {
                        first.counter = next_counter;
                        ids.extend(cached.iter().copied());
                    }
                    CachedSpanLookup::Miss => {}
                }
            }
        }
        let remainder = IdSpan::new(first.peer, first.counter, split);
        let mut last = None;
        visit_cold_span_blocks_locked(
            &**kv,
            &inner,
            &self.parse_failures,
            remainder,
            |id, block, _| {
                block
                    .with_parsed_changes(&self.arena, |changes| {
                        for c in changes {
                            if c.ctr_end() <= first.counter || c.id.counter >= span.counter.end {
                                continue;
                            }
                            add_change_containers(c, remainder, &mut ids, &mut last);
                        }
                    })
                    .map_err(|e| self.record_parse_err(id, &e))
            },
        )?;
        out.extend(ids.iter().copied());
        let cursor = revision.cursor();
        inner
            .scans
            .get_or_insert_with(|| Box::new(SpanContainers::new(cursor)))
            .insert(span, ids);
        Ok(suffix)
    }
}
