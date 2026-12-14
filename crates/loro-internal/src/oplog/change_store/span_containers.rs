use loro_common::{FxHashMap, FxHashSet, HasCounterSpan, HasId, IdSpan, LoroResult, PeerID, ID};

use super::{visit_cold_span_blocks_locked, ChangeStore};
use crate::{
    container::idx::ContainerIdx,
    kv_store::{ReadCursor, ReadRevision},
};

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
    pub(super) spans: FxHashMap<PeerID, (IdSpan, Box<[ContainerIdx]>)>,
    pub(super) entries: usize,
}

impl SpanContainers {
    fn refresh(&mut self, revision: &ReadRevision) -> bool {
        let Some(changes) = revision.changes_since(&self.cursor) else {
            return false;
        };
        if changes.is_empty() {
            return true;
        }
        for key in changes {
            if key.len() != 12 {
                continue;
            } // metadata, not a history block
            let id = ID::from_bytes(key);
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

    pub(super) fn estimated_bytes(&self) -> usize {
        self.entries * std::mem::size_of::<ContainerIdx>()
            + std::mem::size_of_val(self)
            + self.spans.capacity()
                * (std::mem::size_of::<(PeerID, IdSpan, Box<[ContainerIdx]>)>() + 1)
    }
}

impl ChangeStore {
    /// Project the persisted prefix of a forward span to touched containers.
    /// Return the unpersisted suffix for the normal iterator. That iterator
    /// pins every parsed block until its consumer exits. Here only the
    /// projection survives, even when a single op holds a large value.
    /// Validate the whole overlapping block, including partial first/last
    /// changes. Any backend without revision tracking keeps the normal path.
    pub(crate) fn collect_cold_span(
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
            } else if let Some((old, cached)) = index.spans.get(&span.peer) {
                if *old == span {
                    out.extend(cached.iter().copied());
                    return Ok(suffix);
                }
                if old.counter.start == first.counter && old.counter.end < split {
                    first.counter = old.counter.end;
                    ids.extend(cached.iter().copied());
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
            true,
            |id, block, _| {
                block
                    .with_parsed_changes(&self.arena, |changes| {
                        for c in changes {
                            if c.ctr_end() <= first.counter || c.id.counter >= span.counter.end {
                                continue;
                            }
                            crate::oplog::OpLog::add_change_containers(
                                c, remainder, &mut ids, &mut last,
                            );
                        }
                    })
                    .map_err(|e| self.record_parse_err(id, &e))
            },
        )?;
        out.extend(ids.iter().copied());
        let cursor = revision.cursor();
        let index = inner.scans.get_or_insert_with(|| {
            Box::new(SpanContainers {
                cursor,
                spans: FxHashMap::default(),
                entries: 0,
            })
        });
        index.remove(span.peer);
        if index.spans.len() < 1024 && index.entries + ids.len() <= 128 * 1024 {
            index.entries += ids.len();
            index
                .spans
                .insert(span.peer, (span, ids.into_iter().collect()));
        }
        Ok(suffix)
    }
}
