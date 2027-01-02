mod str_arena;
use self::str_arena::StrArena;
pub(crate) use self::str_arena::StrArenaCheckpoint;
use crate::sync::{Mutex, MutexGuard, RwLock, RwLockWriteGuard};
use crate::{
    change::Lamport,
    container::{
        idx::ContainerIdx,
        list::list_op::{InnerListOp, ListOp},
        ContainerID,
    },
    id::Counter,
    op::{InnerContent, ListSlice, Op, RawOp, RawOpContent, ValueSlice},
    VersionVector,
};
use append_only_bytes::BytesSlice;
use loro_common::FxHashMap;
use loro_common::{PeerID, ID};
use std::fmt;
use std::{num::NonZeroU32, ops::RangeBounds, sync::Arc};

pub(crate) struct LoadAllFlag;
type ParentResolver = dyn Fn(ContainerID) -> Option<ContainerID> + Send + Sync + 'static;
/// Loads the change holding the op with the given ID, if the op log has it. Parsing a change
/// registers the parent link of every container its ops create, and a normal container's ID is
/// the ID of the op that created it. It answers [`CreatorOp::Corrupt`] if the op log has the
/// change but cannot parse it. See `context/arena-parent-links.md`.
type CreatorResolver = dyn Fn(&SharedArena, ID) -> CreatorOp + Send + Sync + 'static;

/// What the op log's history knows about an op ID, answered by the [`CreatorResolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreatorOp {
    /// The change holding the op is parsed, so the parent of every container the op creates
    /// is registered.
    Loaded,
    /// The history has no op with this ID: it was not received or committed yet, or it is
    /// before the shallow root.
    Absent,
    /// A change block holds the op but cannot be decoded or parsed, so nothing is known about
    /// the containers it creates. The op log records the block and reports it from the next
    /// fallible entry point (import, export, checkout); the lookup itself answers like
    /// `Absent` instead of panicking under the state lock.
    Corrupt,
}

/// Maximum number of top-level roots scanned linearly before building the hash
/// index (`top_level_roots_by_name`). Most documents have only a handful of roots,
/// so deferring the map avoids per-doc hash-table overhead on small documents while
/// keeping O(1) lookup for wide-root documents.
const TOP_LEVEL_ROOT_INDEX_THRESHOLD: usize = 16;

#[derive(Clone)]
enum TopLevelRootSlots {
    One(ContainerIdx),
    Many(Box<[ContainerIdx]>),
}

impl TopLevelRootSlots {
    fn push(&mut self, idx: ContainerIdx) {
        match self {
            Self::One(first) => {
                *self = Self::Many(vec![*first, idx].into_boxed_slice());
            }
            Self::Many(list) => {
                let mut next = Vec::with_capacity(list.len() + 1);
                next.extend_from_slice(list);
                next.push(idx);
                *list = next.into_boxed_slice();
            }
        }
    }

    fn to_smallvec(&self) -> smallvec::SmallVec<[ContainerIdx; 1]> {
        match self {
            Self::One(idx) => smallvec::smallvec![*idx],
            Self::Many(list) => smallvec::SmallVec::from_slice(list),
        }
    }
}

#[derive(Default)]
struct ArenaContainers {
    container_idx_to_id: Vec<ContainerID>,
    /// Cached container depth. `None` means unknown or waiting on an unknown parent depth.
    /// Use `get_depth()` for authoritative reads; direct access is only a cache fast path.
    depth: Vec<Option<NonZeroU32>>,
    container_id_to_idx: FxHashMap<ContainerID, ContainerIdx>,
    /// The parent of each container.
    parents: FxHashMap<ContainerIdx, Option<ContainerIdx>>,
    /// The links in `parents` that come from a tree `Move` because no op creates the child
    /// (`link_uncreated_meta`). No resolver finds them again, so a rollback restores them.
    uncreated_meta_parents: Arc<FxHashMap<ContainerIdx, ContainerIdx>>,
    /// All retention roots: top-level user roots **and** mergeable cids. Used by
    /// alive-container / shallow-snapshot retention walks that must see both.
    root_c_idx: Vec<ContainerIdx>,
    /// Subset of `root_c_idx` containing only top-level (non-mergeable) roots. This is the
    /// list user-facing APIs enumerate (`preferred_root_containers`, `get_value`,
    /// `get_deep_value`, jsonpath, ...). Keeping it pre-filtered means those paths do
    /// not pay a per-mergeable `is_mergeable()` parse on every call.
    top_level_root_c_idx: Vec<ContainerIdx>,
    /// Index of `top_level_root_c_idx` keyed by root container name, preserving
    /// registration order so `preferred_root_container_idx_by_key` runs in O(1)
    /// once a document exceeds `TOP_LEVEL_ROOT_INDEX_THRESHOLD` top-level roots.
    top_level_roots_by_name: FxHashMap<loro_common::InternalString, TopLevelRootSlots>,
    /// Optional resolver used when querying parent for a container that has not been registered yet.
    /// If set, `get_parent` will try this resolver to lazily fetch and register the parent.
    ///
    /// Locking: the resolver may read the state KV store. Code that loads from KV must snapshot
    /// KV data and release the KV lock before taking the arena lock.
    parent_resolver: Option<Arc<ParentResolver>>,
    /// Set by the op log. Used after `parent_resolver` when a container's parent is still
    /// unknown, e.g. the meta of a tree node that was never alive in a document loaded from a
    /// snapshot, whose change blocks are parsed lazily.
    ///
    /// Locking: it takes the change store's locks and parses changes, which registers
    /// containers in this arena, so it must be called without holding the arena lock. It runs
    /// without the op log lock; see `ChangeStore::creator_resolver`.
    creator_resolver: Option<Arc<CreatorResolver>>,
}

/// String arena paired with its `op_tail_oversized` flag inside one `Arc`, so
/// forked arenas sharing a `StrArena` share the exact same flag and every
/// rollback/shrink keeps it in sync.
#[derive(Default)]
struct SharedStrArena {
    arena: Mutex<StrArena>,
    /// Set whenever `StrArena::alloc_op` pushes `op_tail` to or past
    /// `OP_TAIL_BYTES`, so `finish_txn_storage` only locks `arena` when needed.
    op_tail_oversized: std::sync::atomic::AtomicBool,
}

impl SharedStrArena {
    #[inline]
    fn lock(&self) -> crate::sync::MutexGuard<'_, StrArena> {
        self.arena.lock()
    }

    #[inline]
    fn note_op_tail_oversized(&self) {
        self.op_tail_oversized
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    fn clear_op_tail_oversized(&self) {
        self.op_tail_oversized
            .store(false, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    fn take_op_tail_oversized(&self) -> bool {
        self.op_tail_oversized
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }
}

#[derive(Default)]
struct InnerSharedArena {
    // Container metadata is a single consistency domain. Keep it under one
    // mutex so container id/index/parent/depth updates cannot acquire locks in
    // inconsistent orders.
    containers: RwLock<ArenaContainers>,
    str: Arc<SharedStrArena>,
    /// The owning document's statistics flag; see [`crate::loro::DocStatsDirty`].
    /// The arena changes without the document's locks (handlers register
    /// containers, the creator resolver parses changes), so its writers mark it.
    stats_dirty: std::sync::OnceLock<Arc<crate::loro::DocStatsDirty>>,
}

impl fmt::Debug for InnerSharedArena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InnerSharedArena")
            .field("containers", &"<Mutex<_>>")
            .field("str", &"<Arc<Mutex<_>>>")
            .finish()
    }
}

/// This is shared between [OpLog] and [AppState].
///
#[derive(Debug, Clone)]
pub struct SharedArena {
    inner: Arc<InnerSharedArena>,
}

pub(crate) struct SharedArenaRollback {
    container_len: usize,
    parent_len: usize,
    uncreated_meta_parents: Arc<FxHashMap<ContainerIdx, ContainerIdx>>,
    str: StrArenaCheckpoint,
}

/// How far the arena reached when something that refers into it was built, e.g. a parsed
/// change block: it can only refer to containers and text allocated before.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ArenaExtent {
    containers: usize,
    str_bytes: usize,
}

impl SharedArenaRollback {
    /// Whether rolling back to this checkpoint keeps everything within `extent`.
    pub(crate) fn keeps(&self, extent: ArenaExtent) -> bool {
        extent.containers <= self.container_len && extent.str_bytes <= self.str.bytes_len()
    }
}

#[derive(Debug)]
pub struct StrAllocResult {
    /// unicode start
    pub start: usize,
    /// unicode end
    pub end: usize,
}

#[derive(Clone, Copy)]
enum ParentStep {
    Depth(NonZeroU32),
    Root,
    Parent(ContainerIdx),
    Unknown,
}

impl ArenaContainers {
    /// Add a freshly-registered cid to the retention-root tracking vectors.
    ///
    /// Centralizes the `root_c_idx ⊇ top_level_root_c_idx` invariant: `root_c_idx` is the set of
    /// retention roots (top-level user roots **and** mergeable cids) that seed the alive-walk for
    /// shallow snapshot; `top_level_root_c_idx` is the user-visible subset enumerated by
    /// `preferred_root_containers` etc. Every push to either vector should go through this method,
    /// so the invariant is maintained by construction rather than by remembering to push to two
    /// vectors at every call site.
    fn insert_top_level_root_by_name(
        map: &mut FxHashMap<loro_common::InternalString, TopLevelRootSlots>,
        name: loro_common::InternalString,
        idx: ContainerIdx,
    ) {
        map.entry(name)
            .and_modify(|slots| slots.push(idx))
            .or_insert(TopLevelRootSlots::One(idx));
    }

    fn push_root(&mut self, idx: ContainerIdx, root_name: Option<&loro_common::InternalString>) {
        self.root_c_idx.push(idx);
        if let Some(name) = root_name {
            self.top_level_root_c_idx.push(idx);
            if !self.top_level_roots_by_name.is_empty() {
                Self::insert_top_level_root_by_name(
                    &mut self.top_level_roots_by_name,
                    name.clone(),
                    idx,
                );
            } else if self.top_level_root_c_idx.len() > TOP_LEVEL_ROOT_INDEX_THRESHOLD {
                let mut by_name = FxHashMap::with_capacity_and_hasher(
                    self.top_level_root_c_idx.len(),
                    Default::default(),
                );
                for &root_idx in &self.top_level_root_c_idx {
                    if let ContainerID::Root { name, .. } =
                        &self.container_idx_to_id[root_idx.to_index() as usize]
                    {
                        Self::insert_top_level_root_by_name(&mut by_name, name.clone(), root_idx);
                    }
                }
                self.top_level_roots_by_name = by_name;
            }
        }
    }

    fn register_container(&mut self, id: &ContainerID) -> ContainerIdx {
        if let Some(&idx) = self.container_id_to_idx.get(id) {
            return idx;
        }

        // A mergeable Root's ID encodes its parent, which may be another unregistered mergeable
        // Root, once per key of the path. Untrusted updates can carry thousands of keys, so walk
        // the chain with a loop instead of recursing. Registration order (child first) and
        // link order (topmost parent first) are unchanged.
        let (idx, mut parent_id) = self.register_one(id);
        let mut links = Vec::new();
        let mut child = idx;
        while let Some(pid) = parent_id.take() {
            let parent = if let Some(&p) = self.container_id_to_idx.get(&pid) {
                p
            } else {
                let (p, grandparent) = self.register_one(&pid);
                parent_id = grandparent;
                p
            };
            links.push((child, parent));
            child = parent;
        }
        for (child, parent) in links.into_iter().rev() {
            self.set_parent(child, Some(parent));
        }
        idx
    }

    /// Register `id`, which must be new, without linking it. Returns the parent a mergeable
    /// Root's ID encodes; the caller registers it and links the two.
    fn register_one(&mut self, id: &ContainerID) -> (ContainerIdx, Option<ContainerID>) {
        let idx = self.container_idx_to_id.len();
        self.container_idx_to_id.push(id.clone());
        let idx = ContainerIdx::from_index_and_type(idx as u32, id.container_type());
        self.container_id_to_idx.insert(id.clone(), idx);
        // Resolve the cid's kind once. `is_mergeable` is non-trivial for mergeable names,
        // so we avoid calling it twice on the same id.
        let mergeable_parts = if id.is_root() {
            id.parse_mergeable()
        } else {
            None
        };
        match (id, mergeable_parts) {
            (ContainerID::Root { name, .. }, None) => {
                self.push_root(idx, Some(name));
                self.parents.insert(idx, None);
                self.depth.push(NonZeroU32::new(1));
                (idx, None)
            }
            (ContainerID::Root { .. }, Some((parent_id, _key, _kind))) => {
                // Mergeable Roots are retention roots AND logical children. Push to `root_c_idx`
                // so shallow snapshot's `retain_keys` does not GC the loser of a concurrent-kind
                // conflict (whose state is reachable only by its deterministic cid, not through
                // the parent marker); the caller then sets the parent for path/event resolution.
                // They are deliberately absent from `top_level_root_c_idx` so user-facing root
                // enumeration does not have to filter them out.
                self.push_root(idx, None);
                self.depth.push(None);
                (idx, Some(parent_id))
            }
            (ContainerID::Normal { .. }, _) => {
                self.depth.push(None);
                (idx, None)
            }
        }
    }

    fn set_parent(&mut self, child: ContainerIdx, parent: Option<ContainerIdx>) {
        if !self.uncreated_meta_parents.is_empty() {
            self.unlink_uncreated_metas_in_conflict(child, parent);
        }
        self.parents.insert(child, parent);

        match parent {
            Some(p) => {
                // Keep parent linking side-effect free. Calling `get_depth()` here may invoke the
                // lazy parent resolver, which can acquire the state KV lock. Import/load paths may
                // be assembling parent edges from KV snapshots, so resolving depth here would make
                // arena -> KV and KV -> arena lock orders coexist.
                if let Some(d) = self.depth[p.to_index() as usize] {
                    self.depth[child.to_index() as usize] = Some(
                        d.checked_add(1)
                            .expect("InternalError: container depth overflows u32"),
                    );
                } else {
                    self.depth[child.to_index() as usize] = None;
                }
            }
            None => {
                self.depth[child.to_index() as usize] = NonZeroU32::new(1);
            }
        }
    }

    /// Link the metadata of a tree node that no op creates to the tree a `Move` puts the node
    /// into, unless `tree` is inside that metadata.
    fn link_uncreated_meta(&mut self, meta: ContainerIdx, tree: ContainerIdx) {
        let mut ancestor = Some(tree);
        while let Some(c) = ancestor {
            if c == meta {
                return;
            }
            ancestor = self.parents.get(&c).copied().flatten();
        }
        self.set_parent(meta, Some(tree));
        Arc::make_mut(&mut self.uncreated_meta_parents).insert(meta, tree);
    }

    /// The link of a container that an op creates wins over `uncreated_meta_parents`: drop the
    /// one of `child`, and the one that would close a cycle with `child -> parent`.
    fn unlink_uncreated_metas_in_conflict(
        &mut self,
        child: ContainerIdx,
        parent: Option<ContainerIdx>,
    ) {
        if self.parents.get(&child) == Some(&parent) {
            return;
        }
        let relinked = self.uncreated_meta_parents.contains_key(&child);
        if relinked {
            Arc::make_mut(&mut self.uncreated_meta_parents).remove(&child);
            self.depth.fill(None);
        }
        // A parent with a depth reaches a root, so it is not below `child`.
        let mut ancestor = parent.filter(|p| self.depth[p.to_index() as usize].is_none());
        let mut uncreated = None;
        while let Some(c) = ancestor {
            if c == child {
                if let Some(meta) = uncreated {
                    Arc::make_mut(&mut self.uncreated_meta_parents).remove(&meta);
                    self.parents.remove(&meta);
                    self.depth.fill(None);
                }
                return;
            }
            if self.uncreated_meta_parents.contains_key(&c) {
                uncreated = Some(c);
            }
            ancestor = self.parents.get(&c).copied().flatten();
        }
    }

    fn depth_step(&self, c: ContainerIdx, steps: usize, target: ContainerIdx) -> ParentStep {
        if let Some(d) = self.depth[c.to_index() as usize] {
            return ParentStep::Depth(d);
        }
        // A chain longer than the arena means the parent links form a cycle.
        assert!(
            steps <= self.container_idx_to_id.len(),
            "InternalError: the parent links of {:?} form a cycle",
            self.container_id(target)
        );
        match self.parents.get(&c).copied() {
            Some(Some(p)) => ParentStep::Parent(p),
            Some(None) => ParentStep::Root,
            None => {
                let id = &self.container_idx_to_id[c.to_index() as usize];
                if id.is_root() && !id.is_mergeable() {
                    ParentStep::Root
                } else {
                    ParentStep::Unknown
                }
            }
        }
    }

    /// Iterative: container chains come from untrusted updates and can be arbitrarily deep.
    fn get_depth(&mut self, target: ContainerIdx) -> Option<NonZeroU32> {
        // Containers on the way up whose depth is unknown, `target` first.
        let mut chain = Vec::new();
        let mut c = target;
        let mut depth = loop {
            match self.depth_step(c, chain.len() + 1, target) {
                ParentStep::Depth(d) => break d,
                ParentStep::Root => {
                    let d = NonZeroU32::MIN;
                    self.depth[c.to_index() as usize] = Some(d);
                    break d;
                }
                ParentStep::Parent(p) => {
                    chain.push(c);
                    c = p;
                }
                ParentStep::Unknown => return None,
            }
        };
        while let Some(c) = chain.pop() {
            depth = depth
                .checked_add(1)
                .expect("InternalError: container depth overflows u32");
            self.depth[c.to_index() as usize] = Some(depth);
        }
        Some(depth)
    }

    fn container_id(&self, idx: ContainerIdx) -> Option<ContainerID> {
        self.container_idx_to_id
            .get(idx.to_index() as usize)
            .cloned()
    }
}

pub(crate) struct ArenaGuards<'a> {
    containers: RwLockWriteGuard<'a, ArenaContainers>,
}

impl ArenaGuards<'_> {
    pub fn register_container(&mut self, id: &ContainerID) -> ContainerIdx {
        self.containers.register_container(id)
    }
}

impl SharedArena {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(InnerSharedArena::default()),
        }
    }

    pub fn fork(&self) -> Self {
        Self {
            inner: Arc::new(InnerSharedArena {
                containers: RwLock::new({
                    let containers = self.inner.containers.read();
                    ArenaContainers {
                        container_idx_to_id: containers.container_idx_to_id.clone(),
                        depth: containers.depth.clone(),
                        container_id_to_idx: containers.container_id_to_idx.clone(),
                        parents: containers.parents.clone(),
                        uncreated_meta_parents: containers.uncreated_meta_parents.clone(),
                        root_c_idx: containers.root_c_idx.clone(),
                        top_level_root_c_idx: containers.top_level_root_c_idx.clone(),
                        top_level_roots_by_name: containers.top_level_roots_by_name.clone(),
                        // Both resolvers read the source document's stores.
                        parent_resolver: None,
                        creator_resolver: None,
                    }
                }),
                str: self.inner.str.clone(),
                stats_dirty: std::sync::OnceLock::new(),
            }),
        }
    }

    /// See [`ArenaExtent`].
    pub(crate) fn extent(&self) -> ArenaExtent {
        ArenaExtent {
            containers: self.inner.containers.read().container_idx_to_id.len(),
            str_bytes: self.inner.str.lock().bytes_len(),
        }
    }

    pub(crate) fn set_stats_dirty(&self, dirty: Arc<crate::loro::DocStatsDirty>) {
        let _ = self.inner.stats_dirty.set(dirty);
    }

    /// Marks the owning document's statistics stale. Called while holding the lock
    /// whose data changed, so a statistics read under that lock either sees the
    /// change or runs after this mark.
    #[inline]
    pub(crate) fn mark_stats_dirty(&self) {
        if let Some(dirty) = self.inner.stats_dirty.get() {
            dirty.mark();
        }
    }

    fn containers_write(&self) -> crate::sync::RwLockWriteGuard<'_, ArenaContainers> {
        let guard = self.inner.containers.write();
        self.mark_stats_dirty();
        guard
    }

    fn str_write(&self) -> crate::sync::MutexGuard<'_, StrArena> {
        let guard = self.inner.str.lock();
        self.mark_stats_dirty();
        guard
    }

    pub(crate) fn checkpoint_for_rollback(&self) -> SharedArenaRollback {
        let containers = self.inner.containers.read();
        let container_len = containers.container_idx_to_id.len();
        let parent_len = containers.parents.len();
        let uncreated_meta_parents = containers.uncreated_meta_parents.clone();
        drop(containers);
        let str = self.inner.str.lock().checkpoint();
        SharedArenaRollback {
            container_len,
            parent_len,
            uncreated_meta_parents,
            str,
        }
    }

    /// Call it through the op log's change store (`ChangeStore::rollback_arena` and friends),
    /// which does it under the lock the creator resolver parses under and drops the parsed
    /// changes that may refer to what this removes. See `context/arena-parent-links.md`.
    ///
    /// Container indices are never freed: a container registered since the checkpoint keeps
    /// its index. `DocState` (store entries, caches) and handlers on other threads may hold
    /// it, and a new container that reused it would inherit their state (loro-dev/loro#1164).
    /// What the failed import may have told the arena about those containers is dropped: the
    /// parent links of normal containers registered since the checkpoint, and links to them.
    /// If history moved, `kept_vv` also excludes links created between old indices
    /// when a pending change applied and was then rolled back.
    /// The resolvers find the links again from the kept history or the state. They do not find
    /// `uncreated_meta_parents`, so those are reset to the checkpoint. Roots keep their
    /// links, which their IDs determine. Text is truncated; only parsed changes refer to it. See `context/failed-import-arena-indices.md`.
    pub(crate) fn rollback(
        &self,
        checkpoint: SharedArenaRollback,
        kept_vv: Option<&VersionVector>,
    ) {
        {
            let mut guard = self.containers_write();
            let containers = &mut *guard;
            let container_len = checkpoint.container_len;
            let uncreated_changed = !Arc::ptr_eq(
                &containers.uncreated_meta_parents,
                &checkpoint.uncreated_meta_parents,
            );
            if uncreated_changed {
                for meta in containers.uncreated_meta_parents.keys() {
                    containers.parents.remove(meta);
                }
                containers.uncreated_meta_parents = checkpoint.uncreated_meta_parents;
            }
            if uncreated_changed
                || containers.container_idx_to_id.len() > container_len
                || (kept_vv.is_some() && containers.parents.len() > checkpoint.parent_len)
            {
                let ids = &containers.container_idx_to_id;
                containers.parents.retain(|child, parent| {
                    let index = child.to_index() as usize;
                    let ContainerID::Normal { peer, counter, .. } = ids[index] else {
                        return true;
                    };
                    index < container_len
                        && parent.is_none_or(|p| (p.to_index() as usize) < container_len)
                        && kept_vv.is_none_or(|vv| vv.includes_id(ID::new(peer, counter)))
                });
                for (&meta, &tree) in containers.uncreated_meta_parents.iter() {
                    containers.parents.insert(meta, Some(tree));
                }
                // A cached depth may have been computed through a dropped link, also for the
                // descendants of a container registered before the checkpoint. Roots and
                // links that are kept give the same depth again.
                containers.depth.fill(None);
            }
        }

        self.inner.str.clear_op_tail_oversized();
        self.str_write().rollback(checkpoint.str);
    }

    pub(crate) fn str_checkpoint(&self) -> StrArenaCheckpoint {
        self.inner.str.lock().checkpoint()
    }

    pub(crate) fn rollback_str(&self, checkpoint: StrArenaCheckpoint) {
        self.inner.str.clear_op_tail_oversized();
        self.str_write().rollback(checkpoint);
    }

    pub(crate) fn with_guards(&self, f: impl FnOnce(&mut ArenaGuards)) {
        let mut guards = self.get_arena_guards();
        f(&mut guards);
    }

    fn get_arena_guards(&self) -> ArenaGuards<'_> {
        ArenaGuards {
            containers: self.containers_write(),
        }
    }

    pub fn register_container(&self, id: &ContainerID) -> ContainerIdx {
        let mut guard = self.inner.containers.write();
        let before = guard.container_idx_to_id.len();
        let idx = guard.register_container(id);
        if guard.container_idx_to_id.len() != before {
            self.mark_stats_dirty();
        }
        idx
    }

    /// Resolve every id in one lock. A read lock is enough when they are already
    /// registered. A miss takes one write lock for the whole slice, which also
    /// marks document stats dirty once.
    ///
    /// Indices of containers registered by a later failed import are kept.
    /// Call this only after the block header and container ids have decoded.
    pub fn register_containers(
        &self,
        ids: &[ContainerID],
    ) -> smallvec::SmallVec<[ContainerIdx; 16]> {
        let mut idxs = smallvec::SmallVec::with_capacity(ids.len());
        {
            let guard = self.inner.containers.read();
            let mut all_hit = true;
            for id in ids {
                if let Some(idx) = guard.container_id_to_idx.get(id).copied() {
                    idxs.push(idx);
                } else {
                    all_hit = false;
                    break;
                }
            }
            if all_hit {
                return idxs;
            }
        }
        idxs.clear();
        let mut guard = self.inner.containers.write();
        let before = guard.container_idx_to_id.len();
        for id in ids {
            idxs.push(guard.register_container(id));
        }
        if guard.container_idx_to_id.len() != before {
            self.mark_stats_dirty();
        }
        idxs
    }

    pub fn get_container_id(&self, idx: ContainerIdx) -> Option<ContainerID> {
        self.inner.containers.read().container_id(idx)
    }

    /// Fast map from `ContainerID` to `ContainerIdx` for containers already registered
    /// in the arena.
    ///
    /// Important: This is not an existence check. Absence here does not imply that a
    /// container does not exist, since registration can be lazy and containers may
    /// be persisted only in the state KV store until first use.
    ///
    /// For existence-aware lookup that consults persisted state and performs lazy
    /// registration, prefer `DocState::resolve_idx`.
    pub fn id_to_idx(&self, id: &ContainerID) -> Option<ContainerIdx> {
        self.inner
            .containers
            .read()
            .container_id_to_idx
            .get(id)
            .copied()
    }

    #[inline]
    pub fn idx_to_id(&self, id: ContainerIdx) -> Option<ContainerID> {
        self.get_container_id(id)
    }

    #[inline]
    pub fn with_idx_to_id<R>(&self, f: impl FnOnce(&Vec<ContainerID>) -> R) -> R {
        let containers = self.inner.containers.read();
        f(&containers.container_idx_to_id)
    }

    pub fn alloc_str(&self, str: &str) -> StrAllocResult {
        let mut text_lock = self.str_write();
        _alloc_str(&mut text_lock, str)
    }

    /// return slice and unicode index
    pub fn alloc_str_with_slice(&self, str: &str) -> (BytesSlice, StrAllocResult) {
        let mut text_lock = self.str_write();
        _alloc_str_with_slice(&mut text_lock, str)
    }

    /// Bytes held by the string arena; it only ever grows.
    #[cfg(test)]
    pub(crate) fn str_len_bytes(&self) -> usize {
        self.inner.str.lock().len_bytes()
    }

    #[inline]
    pub fn utf16_len(&self) -> usize {
        self.inner.str.lock().len_utf16()
    }

    #[inline]
    pub fn set_parent(&self, child: ContainerIdx, parent: Option<ContainerIdx>) {
        self.containers_write().set_parent(child, parent);
    }

    /// See `ArenaContainers::link_uncreated_meta`. `meta` must have no parent.
    pub(crate) fn link_uncreated_meta(&self, meta: ContainerIdx, tree: ContainerIdx) {
        self.containers_write().link_uncreated_meta(meta, tree);
    }

    /// Forget the parent links of the normal containers whose creating op is `peer`'s op at
    /// `start_counter` or later, after such ops were discarded (a rolled back local
    /// transaction). The next op at that id may create the container under another parent,
    /// and until then the container has no parent, so it reads as deleted without being
    /// cached as deleted. The registrations stay: other code may hold their indices. The
    /// caller removes their state. See `context/apply-diff-atomicity.md`.
    pub(crate) fn forget_parents_of_discarded_ops(&self, peer: PeerID, start_counter: Counter) {
        let mut containers = self.containers_write();
        let discarded: Vec<ContainerIdx> = containers
            .container_idx_to_id
            .iter()
            .enumerate()
            .filter(|(_, id)| {
                matches!(id, ContainerID::Normal { peer: p, counter, .. }
                    if *p == peer && *counter >= start_counter)
            })
            .map(|(i, id)| ContainerIdx::from_index_and_type(i as u32, id.container_type()))
            .filter(|idx| !containers.uncreated_meta_parents.contains_key(idx))
            .collect();
        if !discarded.is_empty() {
            for idx in discarded {
                containers.parents.remove(&idx);
            }
            // Clear all cached depths (including mergeable descendants whose
            // own ContainerID is Root) so no stale depth survives reuse.
            containers.depth.fill(None);
        }
    }

    /// The parent of `child`, or `None` for a top-level root.
    ///
    /// Also `None` for a normal container that no op in the history creates (an ID from the
    /// user that is not a container, an op not received yet, or a container that is not in
    /// the state of a shallow document and whose creating op was trimmed). A creator block
    /// that cannot be parsed also returns `None` and records the error. Fallible callers
    /// such as import preflight must check `OpLog::check_history_parsable` after resolving.
    pub fn get_parent(&self, child: ContainerIdx) -> Option<ContainerIdx> {
        match self.resolve_parent(child) {
            Some(parent) => parent,
            None => {
                assert!(
                    self.inner.containers.read().creator_resolver.is_some(),
                    "InternalError: Parent is not registered"
                );
                None
            }
        }
    }

    /// Finds and registers `child`'s parent edge: the registered edge, else the state KV
    /// (`parent_resolver`), else the change that created it (`creator_resolver`).
    ///
    /// Returns `Some(parent)` when the edge is known (`parent` is `None` for a top-level root)
    /// and `None` when no source knows the container.
    fn resolve_parent(&self, child: ContainerIdx) -> Option<Option<ContainerIdx>> {
        let (child_id, resolver, creator_resolver) = {
            let containers = self.inner.containers.read();
            let child_id = containers.container_id(child).unwrap();
            if child_id.is_root() && !child_id.is_mergeable() {
                // TODO: PERF: we can speed this up by use a special bit in ContainerIdx to indicate
                // whether the target is a root container
                return Some(None);
            }

            // Try fast path first
            if let Some(p) = containers.parents.get(&child).copied() {
                return Some(p);
            }

            // Fallback: try to resolve parent lazily via the resolvers if provided.
            (
                child_id,
                containers.parent_resolver.clone(),
                containers.creator_resolver.clone(),
            )
        };
        if let Some(resolver) = resolver {
            if let Some(parent_id) = resolver(child_id.clone()) {
                let parent_idx = self.register_container(&parent_id);
                self.set_parent(child, Some(parent_idx));
                return Some(Some(parent_idx));
            }
        }

        if let (Some(resolver), ContainerID::Normal { peer, counter, .. }) =
            (creator_resolver, &child_id)
        {
            return match resolver(self, ID::new(*peer, *counter)) {
                // Registered unless the op does not create this container.
                CreatorOp::Loaded => self.get_registered_parent(child),
                CreatorOp::Absent | CreatorOp::Corrupt => None,
            };
        }

        None
    }

    /// The index of a normal container that is not registered yet but that an op in the
    /// history creates. Loading that op's change registers the container and its parent.
    pub(crate) fn find_created_container(&self, id: &ContainerID) -> Option<ContainerIdx> {
        if let Some(idx) = self.id_to_idx(id) {
            return Some(idx);
        }
        let ContainerID::Normal { peer, counter, .. } = id else {
            return None;
        };
        let resolver = self.inner.containers.read().creator_resolver.clone()?;
        match resolver(self, ID::new(*peer, *counter)) {
            CreatorOp::Loaded => self.id_to_idx(id),
            CreatorOp::Absent | CreatorOp::Corrupt => None,
        }
    }

    /// Return the parent edge already stored in the arena without invoking the lazy resolver.
    ///
    /// The outer `Option` distinguishes an unregistered edge from a registered root edge.
    pub(crate) fn get_registered_parent(
        &self,
        child: ContainerIdx,
    ) -> Option<Option<ContainerIdx>> {
        self.inner.containers.read().parents.get(&child).copied()
    }

    /// Call `f` on each ancestor of `container`, including `container` itself.
    ///
    /// f(ContainerIdx, is_first)
    pub fn with_ancestors(&self, container: ContainerIdx, mut f: impl FnMut(ContainerIdx, bool)) {
        let mut container = Some(container);
        let mut is_first = true;
        while let Some(c) = container {
            f(c, is_first);
            is_first = false;
            container = self.get_parent(c)
        }
    }

    #[inline]
    pub fn slice_by_unicode(&self, range: impl RangeBounds<usize>) -> BytesSlice {
        self.inner.str.lock().slice_by_unicode(range)
    }

    pub fn convert_single_op(
        &self,
        container: &ContainerID,
        peer: PeerID,
        counter: Counter,
        lamport: Lamport,
        content: RawOpContent,
    ) -> Op {
        let container = self.register_container(container);
        self.inner_convert_op(content, peer, counter, lamport, container)
    }

    pub fn can_import_snapshot(&self) -> bool {
        self.inner.str.lock().is_empty()
    }

    fn inner_convert_op(
        &self,
        content: RawOpContent<'_>,
        _peer: PeerID,
        counter: i32,
        _lamport: Lamport,
        container: ContainerIdx,
    ) -> Op {
        let content = match content {
            RawOpContent::Map(map) => InnerContent::Map(Arc::new(map)),
            RawOpContent::List(list) => InnerContent::List(match list {
                ListOp::Insert { slice, pos } => {
                    let pos = pos.min(u32::MAX as usize) as u32;
                    match slice {
                        ListSlice::RawData(values) => InnerListOp::Insert {
                            slice: ValueSlice::new(values.into_owned()),
                            pos,
                        },
                        ListSlice::RawStr { str, unicode_len } => {
                            let (slice, _) = self.alloc_str_with_slice(&str);
                            InnerListOp::InsertText {
                                slice,
                                unicode_len: unicode_len as u32,
                                pos,
                            }
                        }
                    }
                }
                ListOp::Delete(span) => InnerListOp::Delete(span.into()),
                ListOp::StyleStart {
                    start,
                    end,
                    info,
                    key,
                    value,
                } => InnerListOp::new_style_start(start, end, key, value, info),
                ListOp::StyleEnd => InnerListOp::StyleEnd,
                ListOp::Move { from, to, elem_id } => InnerListOp::Move { from, to, elem_id },
                ListOp::Set { elem_id, value } => InnerListOp::new_set(elem_id, value),
            }),
            RawOpContent::Tree(tree) => InnerContent::Tree(tree),
            #[cfg(feature = "counter")]
            RawOpContent::Counter(c) => {
                InnerContent::Future(crate::op::FutureInnerContent::Counter(c))
            }
            RawOpContent::Unknown { prop, value } => {
                InnerContent::Future(crate::op::FutureInnerContent::Unknown {
                    prop,
                    value: Box::new(value),
                })
            }
        };
        Op {
            counter,
            container,
            content,
        }
    }

    #[inline]
    pub(crate) fn convert_txn_op(&self, op: &RawOp, start_counter: Counter) -> Op {
        // A transaction only needs an owning slice. Keep these writes out
        // of the permanently indexed strings used by legacy decoders.
        if let RawOpContent::List(ListOp::Insert {
            slice: ListSlice::RawStr { str, unicode_len },
            pos,
        }) = &op.content
        {
            let (slice, oversized) = self
                .str_write()
                .alloc_op(str, ID::new(op.id.peer, start_counter));
            if oversized {
                self.inner.str.note_op_tail_oversized();
            }
            return Op {
                counter: op.id.counter,
                container: op.container,
                content: InnerContent::List(InnerListOp::InsertText {
                    slice,
                    unicode_len: *unicode_len as u32,
                    pos: (*pos).min(u32::MAX as usize) as u32,
                }),
            };
        }
        self.convert_raw_op(op)
    }

    pub(crate) fn finish_txn_storage(&self) {
        if self.inner.str.take_op_tail_oversized() {
            self.str_write().finish_large_transaction();
        }
    }

    #[inline]
    pub fn convert_raw_op(&self, op: &RawOp) -> Op {
        self.inner_convert_op(
            op.content.clone(),
            op.id.peer,
            op.id.counter,
            op.lamport,
            op.container,
        )
    }

    #[inline]
    pub fn export_containers(&self) -> Vec<ContainerID> {
        self.inner.containers.read().container_idx_to_id.clone()
    }

    pub fn export_parents(&self) -> Vec<Option<ContainerIdx>> {
        let containers = self.inner.containers.read();
        containers
            .container_idx_to_id
            .iter()
            .enumerate()
            .map(|(x, id)| {
                let idx = ContainerIdx::from_index_and_type(x as u32, id.container_type());
                let parent_idx = containers.parents.get(&idx)?;
                *parent_idx
            })
            .collect()
    }

    /// Returns all the possible root containers of the docs
    ///
    /// We need to load all the cached kv in DocState before we can ensure all root contains are covered.
    /// So we need the flag type here.
    ///
    /// This includes mergeable cids (which are also retention roots). Callers that only want
    /// user-visible top-level roots should use [`Self::top_level_root_containers`].
    #[inline]
    pub(crate) fn root_containers(&self, _f: LoadAllFlag) -> Vec<ContainerIdx> {
        self.inner.containers.read().root_c_idx.clone()
    }

    #[inline]
    pub(crate) fn is_top_level_root(&self, idx: ContainerIdx) -> bool {
        let containers = self.inner.containers.read();
        matches!(
            containers.container_idx_to_id.get(idx.to_index() as usize),
            Some(ContainerID::Root { .. })
        ) && containers.parents.get(&idx) == Some(&None)
    }

    /// Returns only the user-visible top-level root containers (excludes mergeable cids).
    ///
    /// Used by `preferred_root_containers`, `get_value` / `get_deep_value`, jsonpath, etc. —
    /// any path that enumerates the doc's top-level roots. Pre-filtering at registration time
    /// keeps these calls O(top_level_roots) instead of O(top_level_roots + mergeable_cids).
    #[inline]
    pub(crate) fn top_level_root_containers(&self, _f: LoadAllFlag) -> Vec<ContainerIdx> {
        self.inner.containers.read().top_level_root_c_idx.clone()
    }

    #[inline]
    pub(crate) fn top_level_root_containers_by_name(
        &self,
        name: &loro_common::InternalString,
        _f: LoadAllFlag,
    ) -> smallvec::SmallVec<[ContainerIdx; 1]> {
        let containers = self.inner.containers.read();
        if !containers.top_level_roots_by_name.is_empty() {
            return containers
                .top_level_roots_by_name
                .get(name)
                .map(TopLevelRootSlots::to_smallvec)
                .unwrap_or_default();
        }
        let mut out = smallvec::SmallVec::new();
        for &idx in &containers.top_level_root_c_idx {
            if let ContainerID::Root { name: cid_name, .. } =
                &containers.container_idx_to_id[idx.to_index() as usize]
            {
                if cid_name == name {
                    out.push(idx);
                }
            }
        }
        out
    }

    /// Only a chain already linked all the way to a root has a cached depth.
    pub(crate) fn cached_depth(&self, container: ContainerIdx) -> Option<NonZeroU32> {
        self.inner.containers.read().depth[container.to_index() as usize]
    }

    pub(crate) fn get_depth(&self, container: ContainerIdx) -> Option<NonZeroU32> {
        if let Some(d) = self.cached_depth(container) {
            return Some(d);
        }

        // `ArenaContainers::get_depth` runs under the arena lock, where resolvers
        // cannot run, so resolve any missing parent links first.
        let mut c = container;
        let mut steps = 0usize;
        loop {
            steps += 1;
            let step = self.inner.containers.read().depth_step(c, steps, container);
            match step {
                ParentStep::Depth(_) | ParentStep::Root => break,
                ParentStep::Parent(p) => c = p,
                ParentStep::Unknown => match self.resolve_parent(c) {
                    Some(Some(p)) => c = p,
                    Some(None) => break,
                    None => return None,
                },
            }
        }
        self.containers_write().get_depth(container)
    }
}

fn _alloc_str_with_slice(
    text_lock: &mut MutexGuard<'_, StrArena>,
    str: &str,
) -> (BytesSlice, StrAllocResult) {
    let start = text_lock.len_bytes();
    let ans = _alloc_str(text_lock, str);
    (text_lock.slice_bytes(start..), ans)
}

fn _alloc_str(text_lock: &mut MutexGuard<'_, StrArena>, str: &str) -> StrAllocResult {
    let start = text_lock.len_unicode();
    text_lock.alloc(str);
    StrAllocResult {
        start,
        end: text_lock.len_unicode(),
    }
}

impl SharedArena {
    /// Register or clear a resolver to lazily determine a container's parent when missing.
    ///
    /// The resolver receives the child ID and returns its parent ID, if known.
    /// The arena registers and links that parent. A miss falls back to the
    /// creator resolver for normal containers.
    pub fn set_parent_resolver<F>(&self, resolver: Option<F>)
    where
        F: Fn(ContainerID) -> Option<ContainerID> + Send + Sync + 'static,
    {
        self.containers_write().parent_resolver =
            resolver.map(|f| Arc::new(f) as Arc<ParentResolver>);
    }

    /// Register the op log's [`CreatorResolver`]. See `creator_resolver` in `ArenaContainers`.
    pub(crate) fn set_creator_resolver<F>(&self, resolver: F)
    where
        F: Fn(&SharedArena, ID) -> CreatorOp + Send + Sync + 'static,
    {
        self.containers_write().creator_resolver = Some(Arc::new(resolver));
    }

    pub(crate) fn estimated_memory_bytes(&self) -> usize {
        let c = self.inner.containers.read();
        let container_bytes = c
            .container_idx_to_id
            .capacity()
            .saturating_mul(std::mem::size_of::<ContainerID>())
            .saturating_add(
                c.depth
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Option<NonZeroU32>>()),
            )
            .saturating_add(c.container_id_to_idx.capacity().saturating_mul(
                std::mem::size_of::<ContainerID>() + std::mem::size_of::<ContainerIdx>() + 8,
            ))
            .saturating_add(
                c.parents
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ContainerIdx>() * 2 + 8),
            )
            .saturating_add(
                c.uncreated_meta_parents
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ContainerIdx>() * 2 + 8),
            )
            .saturating_add(
                c.root_c_idx
                    .capacity()
                    .saturating_add(c.top_level_root_c_idx.capacity())
                    .saturating_mul(std::mem::size_of::<ContainerIdx>()),
            )
            .saturating_add(c.top_level_roots_by_name.capacity().saturating_mul(
                std::mem::size_of::<loro_common::InternalString>()
                    + std::mem::size_of::<TopLevelRootSlots>()
                    + 8,
            ));
        drop(c);
        let str_bytes = self.inner.str.lock().storage_bytes();
        container_bytes.saturating_add(str_bytes)
    }

    pub(crate) fn shrink_spare_capacity(&self) {
        {
            let mut c = self.containers_write();
            c.container_idx_to_id.shrink_to_fit();
            c.depth.shrink_to_fit();
            c.container_id_to_idx.shrink_to_fit();
            c.parents.shrink_to_fit();
            c.root_c_idx.shrink_to_fit();
            c.top_level_root_c_idx.shrink_to_fit();
            c.top_level_roots_by_name.shrink_to_fit();
        }
        self.inner.str.clear_op_tail_oversized();
        self.str_write().shrink_spare_capacity();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro_common::ContainerType;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    /// When a non-mergeable child is registered, then later asks for its depth and the parent
    /// resolver yields a mergeable cid, the mergeable parent must be registered through the
    /// retention-root path (push to `root_c_idx`, recursively link its own parent) — exactly the
    /// same way the main `register_container` path would handle a freshly-encountered mergeable
    /// cid. Without this, shallow snapshot's alive-walk would silently GC the mergeable parent's
    /// state.
    #[test]
    fn get_depth_resolver_registers_mergeable_parent_as_retention_root() {
        let arena = SharedArena::new();

        let top_root = ContainerID::new_root("state", ContainerType::Map);
        let mergeable_parent = ContainerID::new_mergeable(&top_root, "profile", ContainerType::Map);
        let child = ContainerID::new_normal(loro_common::ID::new(1, 0), ContainerType::List);

        let mergeable_parent_for_resolver = mergeable_parent.clone();
        let child_for_resolver = child.clone();
        arena.set_parent_resolver(Some(move |q: ContainerID| {
            if q == child_for_resolver {
                Some(mergeable_parent_for_resolver.clone())
            } else {
                None
            }
        }));

        let child_idx = arena.register_container(&child);
        let _ = arena.get_depth(child_idx);

        let flag = LoadAllFlag;
        let mergeable_idx = arena
            .id_to_idx(&mergeable_parent)
            .expect("resolver should have registered the mergeable parent");
        assert!(
            arena.root_containers(flag).contains(&mergeable_idx),
            "mergeable parent discovered via resolver must be a retention root"
        );

        let flag = LoadAllFlag;
        assert!(
            !arena
                .top_level_root_containers(flag)
                .contains(&mergeable_idx),
            "mergeable parent must not appear in user-facing top-level enumeration"
        );

        let flag = LoadAllFlag;
        let top_root_idx = arena
            .id_to_idx(&top_root)
            .expect("mergeable parent's own grandparent must also be registered");
        assert!(
            arena
                .top_level_root_containers(flag)
                .contains(&top_root_idx),
            "the mergeable parent's grandparent (a top-level root) must be in the top-level list"
        );
    }

    /// The creator resolver parses changes, which registers containers in the arena, so
    /// `get_parent` and `get_depth` must call it without holding the arena lock.
    #[test]
    fn creator_resolver_runs_outside_the_arena_lock() {
        let arena = SharedArena::new();
        let root = ContainerID::new_root("tree", ContainerType::Tree);
        let meta = ContainerID::new_normal(ID::new(1, 3), ContainerType::Map);
        let meta_for_resolver = meta.clone();
        arena.set_creator_resolver(move |arena: &SharedArena, id: ID| {
            assert_eq!(id, ID::new(1, 3));
            // What parsing the change does: register the container and its parent.
            let parent = arena.register_container(&root);
            let child = arena.register_container(&meta_for_resolver);
            arena.set_parent(child, Some(parent));
            CreatorOp::Loaded
        });

        let meta_idx = arena.register_container(&meta);
        assert_eq!(arena.get_depth(meta_idx).map(|d| d.get()), Some(2));
        let root_idx = arena.id_to_idx(&ContainerID::new_root("tree", ContainerType::Tree));
        assert_eq!(arena.get_parent(meta_idx), root_idx);
    }

    #[test]
    fn a_container_that_no_op_creates_has_no_parent() {
        for answer in [CreatorOp::Loaded, CreatorOp::Absent, CreatorOp::Corrupt] {
            // `Loaded`: the op exists but creates something else.
            let arena = SharedArena::new();
            arena.set_creator_resolver(move |_: &SharedArena, _: ID| answer);
            let id = ContainerID::new_normal(ID::new(1, 3), ContainerType::Map);
            let idx = arena.register_container(&id);
            assert_eq!(arena.get_parent(idx), None);
            assert_eq!(arena.get_depth(idx), None);
            let missing = ContainerID::new_normal(ID::new(1, 4), ContainerType::Text);
            assert_eq!(arena.find_created_container(&missing), None);
        }
    }

    #[test]
    #[should_panic(expected = "form a cycle")]
    fn a_parent_cycle_fails_fast() {
        let arena = SharedArena::new();
        let a =
            arena.register_container(&ContainerID::new_normal(ID::new(1, 0), ContainerType::Map));
        let b =
            arena.register_container(&ContainerID::new_normal(ID::new(1, 1), ContainerType::Map));
        arena.set_parent(a, Some(b));
        arena.set_parent(b, Some(a));
        arena.get_depth(a);
    }

    /// Without an op log to ask, an unknown parent is still an internal error.
    #[test]
    #[should_panic(expected = "Parent is not registered")]
    fn unknown_parent_without_a_creator_resolver_panics() {
        let arena = SharedArena::new();
        let idx =
            arena.register_container(&ContainerID::new_normal(ID::new(1, 3), ContainerType::Map));
        arena.get_parent(idx);
    }

    #[test]
    fn set_parent_does_not_resolve_missing_parent_depth() {
        let arena = SharedArena::new();
        let parent = ContainerID::new_normal(loro_common::ID::new(1, 0), ContainerType::Map);
        let child = ContainerID::new_mergeable(&parent, "field", ContainerType::Text);
        let resolver_called = Arc::new(AtomicBool::new(false));
        let called = resolver_called.clone();
        arena.set_parent_resolver(Some(move |_| {
            called.store(true, Ordering::SeqCst);
            None
        }));

        arena.register_container(&child);

        assert!(
            !resolver_called.load(Ordering::SeqCst),
            "registering a mergeable child must not invoke the lazy parent resolver"
        );
    }
}
