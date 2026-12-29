use bytes::Bytes;
use loro_common::FxHashSet;
use rle::HasLength;

use loro_common::{ContainerID, ContainerType, IdSpan, LoroEncodeError, LoroError, ID};

use crate::{
    container::{idx::ContainerIdx, list::list_op::InnerListOp},
    dag::DagUtils,
    encoding::export_fast_updates_in_range,
    encoding::fast_snapshot::Snapshot,
    state::{
        container_store::{ContainerWrapper, PrunedRootState, FRONTIERS_KEY},
        redact_dead_style_values, DocState,
    },
    utils::kv_wrapper::KvWrapper,
    version::{Frontiers, VersionVector},
    LoroDoc,
};

#[cfg(test)]
const MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE: usize = 16;
#[cfg(not(test))]
const MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE: usize = 256;

/// Minimum number of retained ops (root..latest) for the forward-replay fast
/// path to be worth it. Below this, the old checkout path is used: at F ==
/// latest it is trivial (no history to walk back), and on the 66k-container /
/// 720k-op fixture the paths tie at ~8k retained ops while the checkout path
/// peaks at ~4x less memory; forward replay only wins decisively past ~64k
/// (1.25-3.6x at 79k, 10-14x at 393k). Note this fixture has tiny
/// per-container histories; docs with long text histories penalize the
/// checkout path more, shifting the real crossover lower.
#[cfg(test)]
const MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE: usize = 16;
#[cfg(not(test))]
const MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE: usize = 65536;

/// The fast path re-encodes and replays ALL pre-root history into a temporary
/// doc, so its cost scales with the prefix, not the tail. Cap the prefix/tail
/// ratio: on the fixture the fast path wins at ratio 9 and loses at ratio 19,
/// and an unrelated huge prefix (e.g. millions of same-key Map overwrites
/// before the root) must not be replayed just because the tail is large.
const MAX_PRE_ROOT_TO_RETAINED_OPS_RATIO: usize = 16;

/// Absolute cap on pre-root ops for the forward-replay path. Replaying ~1M ops
/// costs roughly 0.5-1s and several hundred MiB of peak memory; beyond that
/// the checkout path is safer (its work is bounded by the tail), especially
/// on wasm32.
const MAX_PRE_ROOT_OPS_FOR_FORWARD_REPLAY: usize = 1_000_000;

/// Cap on the pre-root prefix's decoded byte size, estimated by walking op
/// payloads by reference BEFORE any value is copied (see
/// `estimate_ops_content_bytes`). Op counts miss value sizes: a Map write is
/// one atom regardless of how large its Binary/String value is, so a
/// byte-heavy but low-op prefix would bypass the op-count gates. Checking only
/// the encoded blob afterwards would be too late —
/// `export_fast_updates_in_range` slice-copies values into a fresh store while
/// building it, which is exactly the allocation this cap exists to prevent.
#[cfg(test)]
const MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY: usize = 1 << 20;
#[cfg(not(test))]
const MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY: usize = 32 << 20;

/// Estimate the decoded byte size of everything in `spans` — op payloads
/// (recursing into nested `LoroValue::List`/`Map`), style values, and commit
/// messages — following arena slices by reference and never copying values.
/// The walk is cap-aware: every counting step takes a remaining budget and
/// bails as soon as it is exceeded, so a rejected prefix costs one bounded
/// walk instead of a full copy.
fn estimate_ops_content_bytes(oplog: &crate::OpLog, spans: &[IdSpan], cap: usize) -> usize {
    let mut total = 0usize;
    'outer: for span in spans {
        let mut span = *span;
        span.normalize_();
        if span.counter.end <= 0 {
            continue;
        }

        span.counter.start = span.counter.start.max(0);
        span.counter.end = span.counter.end.max(0);
        if span.counter.start >= span.counter.end {
            continue;
        }

        for change in oplog.iter_changes(span) {
            let start =
                ((span.counter.start - change.id.counter).max(0) as usize).min(change.atom_len());
            let end =
                ((span.counter.end - change.id.counter).max(0) as usize).min(change.atom_len());
            if start == end {
                continue;
            }

            if let Some(msg) = change.commit_msg.as_ref() {
                total = total.saturating_add(msg.len());
                if total > cap {
                    break 'outer;
                }
            }

            for op in crate::op::RichOp::new_iter_by_cnt_range(change, span.counter) {
                let budget = cap.saturating_add(1).saturating_sub(total);
                total = total.saturating_add(rich_op_content_bytes(oplog, &op, budget));
                if total > cap {
                    break 'outer;
                }
            }
        }
    }
    total
}

/// Byte size of an op's variable-length fields plus a small flat per-op
/// overhead: everything the block encoder copies (payload values, map and
/// style keys, fractional indexes, root container names, unknown-future
/// bytes). Arena slices are measured by reference; nothing is copied.
/// `cap` is the threshold at which counting may stop early (iterative on nested
/// values via [`crate::op::InnerContent::payload_heap_bytes_capped`]).
fn rich_op_content_bytes(oplog: &crate::OpLog, op: &crate::op::RichOp, cap: usize) -> usize {
    const PER_OP_OVERHEAD: usize = 16;
    // Root container names are variable-length and copied into the encoded
    // block's container arena.
    let container_name_len = match oplog.arena.get_container_id(op.raw_op().container) {
        Some(ContainerID::Root { name, .. }) => name.len(),
        _ => 0,
    };
    // Text inserts and tree fractional indexes are not counted by
    // `payload_heap_bytes_capped` (they point into the string arena / fixed
    // tree-op allocation), but the block encoder copies them.
    let extra = match &op.raw_op().content {
        crate::op::InnerContent::List(InnerListOp::InsertText { slice, .. }) => slice.len(),
        crate::op::InnerContent::Tree(tree_op) => match tree_op.as_ref() {
            crate::container::tree::tree_op::TreeOp::Create { position, .. }
            | crate::container::tree::tree_op::TreeOp::Move { position, .. } => {
                position.as_bytes().len()
            }
            crate::container::tree::tree_op::TreeOp::Delete { .. } => 0,
        },
        _ => 0,
    };
    let fixed = PER_OP_OVERHEAD
        .saturating_add(container_name_len)
        .saturating_add(extra);
    if fixed >= cap {
        return fixed;
    }
    fixed.saturating_add(op.raw_op().content.payload_heap_bytes_capped(cap - fixed))
}

/// Whether the forward-replay path may be used for the given prefix/tail
/// shape. The caller still has to require a non-shallow doc whose state is at
/// the latest version. Extracted as a pure predicate so the gate can be
/// tested directly.
fn forward_replay_gate(ops_num: usize, pre_root_ops: usize, pre_root_bytes: usize) -> bool {
    ops_num >= MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE
        && pre_root_ops <= MAX_PRE_ROOT_OPS_FOR_FORWARD_REPLAY
        && pre_root_ops <= MAX_PRE_ROOT_TO_RETAINED_OPS_RATIO * ops_num
        && pre_root_bytes <= MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY
}

/// How a shallow export at a doc's own shallow root treats the cached root state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CachedShallowRoot {
    /// Drop containers the retention walk does not reach (every export).
    Prune,
    /// Reuse the cached root as-is (`LoroDoc::fork`).
    Verbatim,
}

fn resolve_shallow_start(
    oplog: &crate::OpLog,
    frontiers: &Frontiers,
    retained_to: &Frontiers,
    context: &str,
    allow_multi_head_clamp: bool,
) -> Result<(Frontiers, VersionVector, VersionVector), LoroEncodeError> {
    let start_from = calc_shallow_doc_start(oplog, frontiers, retained_to, allow_multi_head_clamp)?;
    resolve_shallow_start_vvs(oplog, start_from, context)
}

fn resolve_shallow_start_vvs(
    oplog: &crate::OpLog,
    start_from: Frontiers,
    context: &str,
) -> Result<(Frontiers, VersionVector, VersionVector), LoroEncodeError> {
    // `root_vv` is the version of the state at the shallow root; `start_vv`
    // additionally excludes the frontier ops themselves because the retained
    // history must include them.
    let root_vv = frontiers_to_vv_for_export(oplog, &start_from, context)?;
    let mut start_vv = root_vv.clone();
    for id in start_from.iter() {
        // we need to include the ops in start_from, this can make things easier
        start_vv.insert(id.peer, id.counter);
    }

    loro_common::debug!(
        "start version vv={:?} frontiers={:?}",
        &start_vv,
        &start_from,
    );
    Ok((start_from, root_vv, start_vv))
}

fn capture_alive_state(
    state: &mut DocState,
) -> Result<(KvWrapper, FxHashSet<Vec<u8>>), LoroEncodeError> {
    let alive_containers = state.ensure_all_alive_containers()?;
    if has_unknown_container(alive_containers.iter().copied()) {
        return Err(LoroEncodeError::UnknownContainer);
    }
    let alive_c_bytes = alive_indices_to_bytes(state, &alive_containers);
    state.store.flush();
    Ok((state.store.get_kv_clone(), alive_c_bytes))
}

fn build_state_overlay_kv(
    state: &mut DocState,
    root_vv: &VersionVector,
    shallow_root_state_kv: &KvWrapper,
    alive_c_bytes: &mut FxHashSet<Vec<u8>>,
) -> Result<KvWrapper, LoroEncodeError> {
    state.ensure_all_alive_containers()?;
    state.store.flush();
    retain_created_after_root(state, root_vv, alive_c_bytes);
    Ok(state
        .store
        .kv()
        .diff_retained(shallow_root_state_kv, alive_c_bytes))
}

fn export_shallow_by_checkout(
    doc: &LoroDoc,
    oplog_bytes: Bytes,
    start_from: &Frontiers,
    target_frontiers: &Frontiers,
    root_vv: &VersionVector,
    include_overlay: bool,
) -> Result<Snapshot, LoroEncodeError> {
    doc.debug_assert_checkouts_hidden();
    doc._checkout_without_emitting(start_from, false, false)
        .map_err(LoroEncodeError::from)?;
    let (shallow_root_state_kv, mut alive_c_bytes) = {
        let mut state = doc.app_state().lock();
        capture_alive_state(&mut state)?
    };
    let latest_state_kv = if include_overlay {
        doc._checkout_without_emitting(target_frontiers, false, false)
            .map_err(LoroEncodeError::from)?;
        let mut state = doc.app_state().lock();
        Some(build_state_overlay_kv(
            &mut state,
            root_vv,
            &shallow_root_state_kv,
            &mut alive_c_bytes,
        )?)
    } else {
        None
    };
    encode_shallow_sections(
        oplog_bytes,
        start_from,
        shallow_root_state_kv,
        latest_state_kv,
        alive_c_bytes,
    )
}

pub(crate) fn export_shallow_snapshot_inner(
    doc: &LoroDoc,
    start_from: &Frontiers,
    cached_root: CachedShallowRoot,
) -> Result<(Snapshot, Frontiers), LoroEncodeError> {
    let oplog = doc.oplog().lock();
    // Only in-process `LoroDoc::fork()` (`CachedShallowRoot::Verbatim`) may
    // retain an already-imported multi-head shallow root; all external exports
    // must remain single-head or empty in Phase 1.
    let allow_multi_head_clamp = cached_root == CachedShallowRoot::Verbatim;
    let (start_from, root_vv, start_vv) = resolve_shallow_start(
        &oplog,
        start_from,
        oplog.frontiers(),
        "export_shallow_snapshot",
        allow_multi_head_clamp,
    )?;

    #[cfg(debug_assertions)]
    {
        use crate::dag::Dag;
        if !allow_multi_head_clamp {
            assert!(start_from.len() <= 1);
        }
        if start_from.len() == 1 {
            let id = start_from.as_single().unwrap();
            let node = oplog.dag.try_get(id)?.unwrap();
            if id.counter == node.cnt {
                let vv = oplog.dag().try_frontiers_to_vv(&node.deps)?.unwrap();
                assert_eq!(vv, start_vv);
            } else {
                let vv = oplog
                    .dag()
                    .try_frontiers_to_vv(&Frontiers::from(id.inc(-1)))?
                    .unwrap();
                assert_eq!(vv, start_vv);
            }
        } else if start_from.len() > 1 {
            for id in start_from.iter() {
                assert_eq!(start_vv.get(&id.peer).copied().unwrap_or(0), id.counter);
            }
        }
    }

    let latest_frontiers = oplog.frontiers().clone();
    let state_frontiers = doc.state_frontiers();
    let oplog_bytes = oplog.export_change_store_from(&start_vv, &start_from);
    let latest_vv = oplog.vv();
    let ops_num: usize = latest_vv.sub_iter(&start_vv).map(|x| x.atom_len()).sum();
    let include_overlay = ops_num > MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE;
    // Pre-encode the pre-root history for the forward-replay path below while
    // the oplog lock is held. Calling `LoroDoc::export` there instead would
    // re-enter `with_barrier` and violate the txn lock order. Shallow docs are
    // excluded: their pre-root history is trimmed, so forward replay from
    // empty cannot reconstruct the root state. Small retained ranges are
    // excluded too: the checkout path is then cheap and peaks at far less
    // memory (see MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE). The prefix itself
    // is bounded absolutely and relative to the tail, because this path pays
    // for replaying all of it while the checkout path only walks the tail.
    let pre_root_ops: usize = root_vv
        .values()
        .map(|counter| (*counter).max(0) as usize)
        .sum();
    // Cheap op-count legs first (even the estimate walks the prefix's ops, so
    // it must not run for the small-tail cases the checkout path handles
    // best). The byte leg runs BEFORE encoding: the estimate follows arena
    // slices by reference, while export_fast_updates_in_range would
    // slice-copy every value into a fresh store — the very allocation the cap
    // exists to prevent.
    let pre_root_updates = (state_frontiers == latest_frontiers
        && oplog.shallow_since_vv().is_empty()
        && forward_replay_gate(ops_num, pre_root_ops, 0))
    .then(|| {
        let spans: Vec<IdSpan> = root_vv
            .iter()
            .filter(|(_, counter)| **counter > 0)
            .map(|(peer, counter)| IdSpan::new(*peer, 0, *counter))
            .collect();
        if estimate_ops_content_bytes(&oplog, &spans, MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY)
            > MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY
        {
            return None;
        }

        Some(export_fast_updates_in_range(&oplog, &spans))
    })
    .flatten();
    if &start_from == oplog.shallow_since_frontiers() && state_frontiers == latest_frontiers {
        let mut state = doc.app_state().lock();
        if let Some(shallow_root) = state.store.shallow_root_store().cloned() {
            let (mut shallow_root_state_bytes, shallow_root_kv) =
                state.store.shallow_root_state_for_export().unwrap();
            // The cached root may come from an older exporter that kept
            // containers deleted before the root, so filter it with the same
            // retention rule the other paths use instead of trusting its key
            // set. The root never changes, so the result is computed once.
            // A root the walk cannot judge (an inconsistent parent header, or
            // a state that does not decode) is kept verbatim, as exporters
            // before #1123 did: nothing referenced is dropped, and the export
            // still succeeds. A fork always copies the root verbatim: it
            // publishes nothing.
            if cached_root == CachedShallowRoot::Prune {
                let pruned = shallow_root.pruned_root.get_or_init(|| {
                    match prune_cached_root(
                        &shallow_root_state_bytes,
                        &shallow_root_kv,
                        &shallow_root.shallow_root_frontiers,
                        &root_vv,
                    ) {
                        Ok(pruned) => pruned,
                        Err(err) => {
                            tracing::warn!(
                                ?err,
                                "cached shallow root cannot be checked; exporting it verbatim"
                            );
                            None
                        }
                    }
                });
                if let Some(pruned) = pruned {
                    for key in &pruned.removed {
                        shallow_root_kv.remove(key);
                    }
                    shallow_root_state_bytes = pruned.state_bytes.clone();
                }
            }

            // Ops since the root are few enough to replay on import; otherwise
            // also ship the encoded latest state as an overlay.
            let overlay_kv = if include_overlay {
                let mut alive_c_bytes = shallow_root_kv.keys();
                if has_unknown_container_key(alive_c_bytes.iter()) {
                    return Err(LoroEncodeError::UnknownContainer);
                }
                Some(build_state_overlay_kv(
                    &mut state,
                    &root_vv,
                    &shallow_root_kv,
                    &mut alive_c_bytes,
                )?)
            } else {
                None
            };

            // The stored shallow-root bytes may predate dead-style redaction
            // (e.g. imported from an older export), so re-run it before reuse.
            let redacted = redact_export_states(&shallow_root_kv, overlay_kv.as_ref())?;
            // The cloned root kv has no FRONTIERS_KEY (InnerStore::decode
            // strips it on import); restore it before export.
            shallow_root_kv.insert(FRONTIERS_KEY, start_from.encode().into());

            return Ok((
                Snapshot::from_stores(
                    oplog_bytes,
                    overlay_kv.as_ref(),
                    Some((
                        &shallow_root_kv,
                        (!redacted).then_some(shallow_root_state_bytes),
                    )),
                )?,
                start_from,
            ));
        }
    }
    drop(oplog);
    let mut pre_root_updates = pre_root_updates;
    let mut checkout = None;
    let result = (|| -> Result<Snapshot, LoroEncodeError> {
        if let Some(pre_root_updates) = pre_root_updates.take() {
            // The live state is already at the latest version: build the root
            // state by replaying pre-root history forward into a temporary doc
            // instead of checking the live doc out backwards. A reverse
            // checkout (latest -> root) makes the diff calculators rebuild a
            // full CRDT tracker from empty for every list-like container
            // touched in the range (the `should_rebuild` path in
            // `RichtextDiffCalculator::calculate_diff`), which costs orders of
            // magnitude more than forward replay when the doc has many small
            // containers. Forward replay also leaves the live doc untouched,
            // so no state restore is needed.
            let (shallow_root_state_kv, mut alive_c_bytes) = {
                let root_doc = LoroDoc::new();
                root_doc
                    .import(&pre_root_updates)
                    .map_err(LoroEncodeError::from)?;
                drop(pre_root_updates);
                let mut root_state = root_doc.app_state().lock();
                // The replay doc does not share the live doc's deleted-root set;
                // without it a root container deleted before the root would be
                // re-encoded as an empty entry instead of being dropped at flush.
                // (`InnerStore::flush` only drops the entry when the value is
                // still empty, so roots deleted *after* the root keep their
                // at-root content even with the set mirrored.)
                *root_state.config.deleted_root_containers.lock() =
                    doc.config().deleted_root_containers.lock().clone();
                // Top-level root containers exist on the live doc once they are
                // accessed, even when they have no ops; the replay doc cannot
                // know about those. Mirror only the live store's top-level root
                // entries so the exported root state ships the same empty roots
                // the checkout path would. Mergeable containers are excluded:
                // any mergeable child that existed at the root is already
                // present from `pre_root_updates` (or reached via its parent's
                // marker during `capture_alive_state`), whereas a mergeable
                // child created after the root under a post-root parent has no
                // known parent in `root_doc` and would panic in
                // `ContainerWrapper::new`. `existing_top_level_roots` is a
                // root-only key scan — a full `load_all` here would defeat
                // lazily imported docs.
                {
                    let mut live_state = doc.app_state().lock();
                    for idx in live_state.existing_top_level_roots() {
                        let cid = live_state.arena.get_container_id(idx).unwrap();
                        root_state.store.ensure_container(&cid);
                    }
                }
                capture_alive_state(&mut root_state)?
            };

            let latest_state_kv = if include_overlay {
                let mut state = doc.app_state().lock();
                Some(build_state_overlay_kv(
                    &mut state,
                    &root_vv,
                    &shallow_root_state_kv,
                    &mut alive_c_bytes,
                )?)
            } else {
                None
            };
            return encode_shallow_sections(
                oplog_bytes,
                &start_from,
                shallow_root_state_kv,
                latest_state_kv,
                alive_c_bytes,
            );
        }

        checkout = Some(TemporaryCheckout::new(doc));
        export_shallow_by_checkout(
            doc,
            oplog_bytes,
            &start_from,
            &latest_frontiers,
            &root_vv,
            include_overlay,
        )
    })();

    let restore_result = checkout.map_or(Ok(()), TemporaryCheckout::restore);
    let snapshot = result?;
    restore_result?;
    Ok((snapshot, start_from))
}

/// Adds every stored container created after the root (plus every non-normal
/// container) to `alive_c_bytes`.
///
/// `alive_c_bytes` starts as the root state's retention set
/// (`DocState::ensure_all_alive_containers`), so a container created at or
/// before the root survives only if that walk reached it. Map/list children
/// deleted before the root are dropped: a retained op cannot re-attach them.
/// Tree node metas are not dropped even when the node is deleted, because a
/// retained op can revive the node; the retention walk includes them.
fn retain_created_after_root(
    state: &mut DocState,
    root_vv: &VersionVector,
    alive_c_bytes: &mut FxHashSet<Vec<u8>>,
) {
    for cid in state.store.iter_all_container_ids() {
        if let ContainerID::Normal { peer, counter, .. } = cid {
            if !root_vv.includes_id(ID::new(peer, counter)) {
                alive_c_bytes.insert(cid.to_bytes());
            }
        } else {
            alive_c_bytes.insert(cid.to_bytes());
        }
    }
}

/// Filters a cached shallow root state with the retention walk, returning the
/// pruned state, or `None` when nothing has to be removed.
///
/// Runs on a scratch doc so the live doc's arena and store are untouched. The
/// cheap `DocState::unreached_stored_containers` filter settles the common
/// case: every stored container is reached, counting placeholders for
/// containers created after the root as reached. Otherwise the full walk
/// (`ensure_all_alive_containers`) also runs; its `Err` on an inconsistent root
/// is returned rather than dropping containers that are still referenced (the
/// caller then exports the root verbatim), and only keys that both leave
/// unreached are removed.
fn prune_cached_root(
    root_state_bytes: &Bytes,
    root_kv: &KvWrapper,
    root_frontiers: &Frontiers,
    root_vv: &VersionVector,
) -> Result<Option<PrunedRootState>, LoroEncodeError> {
    let root_doc = LoroDoc::new();
    let mut root_state = root_doc.app_state().lock();
    root_state
        .store
        .decode(root_state_bytes.clone())
        .map_err(LoroEncodeError::from)?;
    let candidates = root_state.unreached_stored_containers(root_vv)?;
    if candidates.is_empty() {
        #[cfg(debug_assertions)]
        debug_check_nothing_to_prune(root_state_bytes, root_kv, root_vv);
        return Ok(None);
    }

    // Remove only what both the filter and the full walk leave unreached: the
    // walk rejects forged headers the filter cannot judge, and the filter
    // protects entries the walk cannot see (post-root placeholders, children of
    // unknown-type containers).
    let alive = root_state.ensure_all_alive_containers()?;
    let retained = alive_indices_to_bytes(&root_state, &alive);
    let removed: Vec<Bytes> = candidates
        .into_iter()
        .filter(|key| !retained.contains(&key[..]))
        .collect();
    if removed.is_empty() {
        return Ok(None);
    }

    for key in &removed {
        root_kv.remove(key);
    }
    root_kv.insert(FRONTIERS_KEY, root_frontiers.encode().into());
    let state_bytes = root_kv.export();
    root_kv.remove(FRONTIERS_KEY);
    Ok(Some(PrunedRootState {
        state_bytes,
        removed,
    }))
}

/// When the filter finds no candidate, the full walk must not drop anything
/// either, except post-root placeholders. Only checked when no unknown-type
/// container is stored: the filter keeps their subtrees, which the walk cannot
/// see.
#[cfg(debug_assertions)]
fn debug_check_nothing_to_prune(
    root_state_bytes: &Bytes,
    root_kv: &KvWrapper,
    root_vv: &VersionVector,
) {
    let keys = root_kv.scan_keys(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
    if keys
        .iter()
        .any(|key| ContainerID::from_bytes(key).is_unknown())
    {
        return;
    }
    let check_doc = LoroDoc::new();
    let mut check_state = check_doc.app_state().lock();
    check_state.store.decode(root_state_bytes.clone()).unwrap();
    let Ok(alive) = check_state.ensure_all_alive_containers() else {
        return;
    };
    let retained = alive_indices_to_bytes(&check_state, &alive);
    for key in keys {
        if retained.contains(&key[..]) {
            continue;
        }
        let ContainerID::Normal { peer, counter, .. } = ContainerID::from_bytes(&key) else {
            continue;
        };
        assert!(
            !root_vv.includes_id(ID::new(peer, counter)),
            "cached-root retention filter missed an unretained container"
        );
    }
}

fn encode_shallow_sections(
    oplog_bytes: Bytes,
    start_from: &Frontiers,
    shallow_root_state_kv: KvWrapper,
    latest_state_kv: Option<KvWrapper>,
    alive_c_bytes: FxHashSet<Vec<u8>>,
) -> Result<Snapshot, LoroEncodeError> {
    shallow_root_state_kv.retain_keys(&alive_c_bytes);
    redact_export_states(&shallow_root_state_kv, latest_state_kv.as_ref())?;
    shallow_root_state_kv.insert(FRONTIERS_KEY, start_from.encode().into());
    Snapshot::from_stores(
        oplog_bytes,
        latest_state_kv.as_ref(),
        Some((&shallow_root_state_kv, None)),
    )
}

fn has_unknown_container(mut idxs: impl Iterator<Item = ContainerIdx>) -> bool {
    idxs.any(|idx| matches!(idx.get_type(), ContainerType::Unknown(_)))
}

fn has_unknown_container_key<'a>(mut keys: impl Iterator<Item = &'a Vec<u8>>) -> bool {
    keys.any(|key| ContainerID::from_bytes(key).is_unknown())
}

/// Applies dead-style redaction to the states being exported.
///
/// The root state is fully redacted; the optional overlay (the encoded
/// latest/target state shipped alongside it) only redacts the pairs the root
/// redacted. Pairs that die *after* the root must keep their values so
/// checkouts into the retained range still render them — this function is the
/// single place that protocol lives.
///
/// Returns whether the root KV changed. Call before the KVs are exported and
/// after `remove_same`, so byte-identical entries still dedup (a deduped entry
/// resolves to the redacted root version on import).
fn redact_export_states(
    root: &KvWrapper,
    overlay: Option<&KvWrapper>,
) -> Result<bool, LoroEncodeError> {
    match redact_dead_text_styles(root, None)? {
        None => Ok(false),
        Some(redacted) => {
            if let Some(overlay) = overlay {
                redact_dead_text_styles(overlay, Some(&redacted))?;
            }
            Ok(true)
        }
    }
}

/// Nulls the values of rich-text style pairs that are dead in this state (no
/// text between the anchors). In a document whose history is trimmed at this
/// state such a pair can never style anything again, but its value would
/// otherwise ship in the export even though no read API can reach it. See
/// `context/shallow-snapshot-style-redaction.md`.
///
/// Containers are keyed by `ContainerID` bytes whose first byte is the
/// container type, so the scan stays within the two Text key ranges and blocks
/// holding other containers are passed through in their compressed form.
///
/// Returns the ids of the redacted `StyleStart` ops, or `None` when the KV was
/// left untouched.
fn redact_dead_text_styles(
    kv: &KvWrapper,
    only_pairs: Option<&FxHashSet<ID>>,
) -> Result<Option<FxHashSet<ID>>, LoroEncodeError> {
    const ROOT_MARK: u8 = 0b1000_0000;
    let text_kind = ContainerType::Text.to_u8();
    debug_assert_eq!(text_kind & ROOT_MARK, 0);
    let mut redacted: FxHashSet<ID> = FxHashSet::default();
    let mut changed = false;
    for first_key_byte in [text_kind, text_kind | ROOT_MARK] {
        for (key, value) in kv.scan_range_entries(&[first_key_byte], &[first_key_byte + 1]) {
            if value.is_empty() {
                continue;
            }
            let offset = ContainerWrapper::payload_offset(&value).map_err(LoroEncodeError::from)?;
            if let Some((payload, ids)) = redact_dead_style_values(&value[offset..], only_pairs)
                .map_err(LoroEncodeError::from)?
            {
                let mut new_value = Vec::with_capacity(offset + payload.len());
                new_value.extend_from_slice(&value[..offset]);
                new_value.extend_from_slice(&payload);
                kv.insert(&key, new_value.into());
                redacted.extend(ids);
                changed = true;
            }
        }
    }
    Ok(changed.then_some(redacted))
}

pub(crate) fn export_state_only_snapshot_inner(
    doc: &LoroDoc,
    target_frontiers: &Frontiers,
) -> Result<(Snapshot, Frontiers), LoroEncodeError> {
    export_state_only_snapshot_with_clamp(doc, target_frontiers, false)
}

/// Internal in-process state-only snapshot at the document's existing shallow
/// root, used only by `LoroDoc::check_state_diff_calc_consistency_slow` (never
/// serialized to external bytes).
pub(crate) fn export_state_only_snapshot_at_shallow_root_for_check(
    doc: &LoroDoc,
    shallow_root: &Frontiers,
) -> Result<Snapshot, LoroEncodeError> {
    export_state_only_snapshot_with_clamp(doc, shallow_root, true).map(|(s, _)| s)
}

fn export_state_only_snapshot_with_clamp(
    doc: &LoroDoc,
    target_frontiers: &Frontiers,
    allow_multi_head_clamp: bool,
) -> Result<(Snapshot, Frontiers), LoroEncodeError> {
    let oplog = doc.oplog().lock();
    let (start_from, root_vv, start_vv) = resolve_shallow_start(
        &oplog,
        target_frontiers,
        target_frontiers,
        "export_state_only_snapshot",
        allow_multi_head_clamp,
    )?;

    let to_vv = frontiers_to_vv_for_export(&oplog, target_frontiers, "export_state_only_snapshot")?;
    let oplog_bytes =
        oplog.export_change_store_in_range(&start_vv, &start_from, &to_vv, target_frontiers);
    drop(oplog);
    let checkout = TemporaryCheckout::new(doc);
    let result = export_shallow_by_checkout(
        doc,
        oplog_bytes,
        &start_from,
        target_frontiers,
        &root_vv,
        true,
    );

    let restore_result = checkout.restore();
    let snapshot = result?;
    restore_result?;
    Ok((snapshot, start_from))
}

fn alive_indices_to_bytes(
    state: &DocState,
    alive_containers: &loro_common::FxHashSet<ContainerIdx>,
) -> FxHashSet<Vec<u8>> {
    alive_containers
        .iter()
        .map(|idx| state.arena.get_container_id(*idx).unwrap().to_bytes())
        .collect()
}

fn frontiers_to_vv_for_export(
    oplog: &crate::OpLog,
    frontiers: &Frontiers,
    context: &str,
) -> Result<VersionVector, LoroEncodeError> {
    oplog.dag().try_frontiers_to_vv(frontiers)?.ok_or_else(|| {
        LoroEncodeError::FrontiersNotFound(format!(
            "{context}: unreachable frontiers {frontiers:?}"
        ))
    })
}

/// Lets an export check the document out at other versions, hidden from other threads. The
/// document is restored before they see it again, also after an early return or a panic.
struct TemporaryCheckout<'a> {
    doc: &'a LoroDoc,
    state_frontiers: Frontiers,
    was_detached: bool,
    is_restored: bool,
    /// Dropped after `Drop::drop` has restored the document.
    _hidden: Option<crate::lock::ClosedView<'a>>,
}

impl<'a> TemporaryCheckout<'a> {
    fn new(doc: &'a LoroDoc) -> Self {
        let hidden = doc.hide_checkouts();
        Self {
            doc,
            state_frontiers: doc.state_frontiers(),
            was_detached: doc.is_detached(),
            is_restored: false,
            _hidden: hidden,
        }
    }

    fn restore(mut self) -> Result<(), LoroEncodeError> {
        self.restore_inner()
    }

    fn restore_inner(&mut self) -> Result<(), LoroEncodeError> {
        self.is_restored = true;
        let doc = self.doc;
        let checkout_result = if doc.state_frontiers() != self.state_frontiers {
            doc._checkout_without_emitting(&self.state_frontiers, false, false)
                .map_err(LoroEncodeError::from)
        } else {
            Ok(())
        };
        doc.set_detached(self.was_detached);
        doc.drop_pending_events();
        checkout_result
    }
}

impl Drop for TemporaryCheckout<'_> {
    fn drop(&mut self) {
        // After a panic that poisoned a lock, nobody can read the document any more, and
        // locking it here would abort.
        let is_poisoned = || {
            self.doc.oplog.is_poisoned()
                || self.doc.state.is_poisoned()
                || self.doc.diff_calculator.is_poisoned()
        };
        if !self.is_restored && !is_poisoned() {
            let _ = self.restore_inner();
        }
    }
}

/// Run `f` with the document checked out at `frontiers`, hidden from other threads. Call it with
/// the transaction lock held.
pub(crate) fn with_temporary_checkout<R>(
    doc: &LoroDoc,
    frontiers: &Frontiers,
    f: impl FnOnce() -> R,
) -> Result<R, LoroEncodeError> {
    let checkout = TemporaryCheckout::new(doc);
    doc._checkout_without_emitting(frontiers, false, false)?;
    let result = f();
    checkout.restore()?;
    Ok(result)
}

/// Picks the shallow root for an export at `frontiers`.
///
/// The root must be a *critical version* of every op the export retains: each
/// one is causally before the root or causally after it, never concurrent.
/// The shallow format stores the state at the root plus every op above it, so
/// an op concurrent with the root belongs to neither side and the snapshot
/// cannot be imported (loro-dev/loro#1095). The meet of the heads is not
/// enough.
///
/// `retained_to` is where the retained history ends: the latest version for a
/// shallow snapshot, `frontiers` itself for a state-only snapshot. It matters
/// because a branch merged after `frontiers` that forked below it is
/// concurrent with `frontiers`, so a single-head past version is not a valid
/// root on its own. See `docs/critical-version-spec.md`.
fn calc_shallow_doc_start(
    oplog: &crate::OpLog,
    frontiers: &Frontiers,
    retained_to: &Frontiers,
    allow_multi_head_clamp: bool,
) -> Result<Frontiers, LoroEncodeError> {
    if frontiers.is_empty() {
        return clamp_to_shallow_root(oplog, Frontiers::default(), allow_multi_head_clamp);
    }

    // Single-head or empty: the empty version is the answer when no critical
    // version exists, e.g. for independent heads with no common history.
    let root = oplog
        .dag()
        .try_latest_single_head_critical_version(frontiers, retained_to)?;

    let ans = advance_style_start_root(oplog, root);
    clamp_to_shallow_root(oplog, ans, allow_multi_head_clamp)
}

fn advance_style_start_root(oplog: &crate::OpLog, root: Frontiers) -> Frontiers {
    let mut ans = Frontiers::new();
    for id in root.iter() {
        let mut processed = false;
        if let Some(op) = oplog.get_op_that_includes(id) {
            if let crate::op::InnerContent::List(InnerListOp::StyleStart { .. }) = &op.content {
                // StyleStart and StyleEnd operations are kept together in the GC snapshot
                // when both exist, so we advance the frontier by one step to include both
                // operations. (Id.counter + 1 is guaranteed to be the StyleEnd Op.)
                //
                // When this doc's history ends at the StyleStart, the end op does not
                // exist here; the root keeps the lone start anchor, which the state
                // encoding supports (loro-dev/loro#1165).
                if oplog.vv().includes_id(id.inc(1)) {
                    ans.push(id.inc(1));
                    processed = true;
                }
            }
        }

        if !processed {
            ans.push(id);
        }
    }
    ans
}

fn clamp_to_shallow_root(
    oplog: &crate::OpLog,
    frontiers: Frontiers,
    allow_multi_head_clamp: bool,
) -> Result<Frontiers, LoroEncodeError> {
    if oplog.shallow_since_vv().is_empty() {
        return Ok(frontiers);
    }

    let shallow_root_vv = oplog
        .dag()
        .try_frontiers_to_vv(oplog.shallow_since_frontiers())?
        .unwrap_or_else(|| oplog.shallow_since_vv().to_vv());

    if let Some(vv) = oplog.dag().try_frontiers_to_vv(&frontiers)? {
        if vv.includes_vv(&shallow_root_vv) {
            return Ok(frontiers);
        }
    }

    if oplog.shallow_since_frontiers().len() > 1 && !allow_multi_head_clamp {
        return Err(LoroEncodeError::from(LoroError::NotImplemented(
            "exporting shallow snapshot with multi-head root",
        )));
    }
    Ok(oplog.shallow_since_frontiers().clone())
}

#[cfg(test)]
pub(crate) fn calc_multi_head_shallow_doc_start_for_test(
    oplog: &crate::OpLog,
    frontiers: &Frontiers,
    retained_to: &Frontiers,
) -> Result<Frontiers, LoroEncodeError> {
    if frontiers.is_empty() {
        return clamp_to_shallow_root(oplog, Frontiers::default(), true);
    }

    let from_vv = frontiers_to_vv_for_export(oplog, frontiers, "multi_head_shallow_test")?;
    let to_vv = frontiers_to_vv_for_export(oplog, retained_to, "multi_head_shallow_test")?;
    let mut merged_vv = from_vv.clone();
    merged_vv.merge(&to_vv);

    match oplog
        .try_latest_critical_version_below_meet(&from_vv, &to_vv, &merged_vv)
        .map_err(LoroEncodeError::from)?
    {
        crate::oplog::CriticalVersionSearch::Found(v) => {
            let f = oplog
                .dag()
                .try_vv_to_frontiers(&v)
                .map_err(LoroEncodeError::from)?;
            if oplog
                .dag()
                .try_frontiers_to_vv(&f)
                .map_err(LoroEncodeError::from)?
                .as_ref()
                == Some(&v)
            {
                let ans = if f.len() == 1 {
                    advance_style_start_root(oplog, f)
                } else {
                    f
                };
                clamp_to_shallow_root(oplog, ans, true)
            } else {
                calc_shallow_doc_start(oplog, frontiers, retained_to, true)
            }
        }
        crate::oplog::CriticalVersionSearch::NoneBelowMeet => {
            clamp_to_shallow_root(oplog, Frontiers::default(), true)
        }
        crate::oplog::CriticalVersionSearch::Unknown => {
            calc_shallow_doc_start(oplog, frontiers, retained_to, true)
        }
    }
}

/// Test-only helper that selects a multi-head critical version root via
/// `OpLog::try_latest_critical_version_below_meet` and encodes a real
/// `FastSnapshot` wire blob. Never compiled into non-test builds.
#[cfg(test)]
pub(crate) fn export_multi_head_shallow_snapshot_for_test(
    doc: &LoroDoc,
    start_from: &Frontiers,
    force_overlay: Option<bool>,
) -> Result<(Vec<u8>, Frontiers), LoroEncodeError> {
    doc.with_barrier(|| {
        let start_from = super::resolve_target_version(doc, start_from)?;
        let oplog = doc.oplog().lock();
        let start_from =
            calc_multi_head_shallow_doc_start_for_test(&oplog, &start_from, oplog.frontiers())?;
        let (start_from, root_vv, start_vv) =
            resolve_shallow_start_vvs(&oplog, start_from, "multi_head_shallow_test")?;
        let latest_frontiers = oplog.frontiers().clone();
        let oplog_bytes = oplog.export_change_store_from(&start_vv, &start_from);
        let ops_num: usize = oplog.vv().sub_iter(&start_vv).map(|x| x.atom_len()).sum();
        let include_overlay =
            force_overlay.unwrap_or(ops_num > MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE);
        drop(oplog);

        let checkout = TemporaryCheckout::new(doc);
        let result = export_shallow_by_checkout(
            doc,
            oplog_bytes,
            &start_from,
            &latest_frontiers,
            &root_vv,
            include_overlay,
        );
        let restore_result = checkout.restore();
        let snapshot = result?;
        restore_result?;
        let bytes = super::encode_snapshot_envelope(&snapshot)?;
        Ok((bytes, start_from))
    })
}

/// Test-only helper that encodes a real `FastSnapshot` state-only blob using
/// a multi-head critical version root. Never compiled into non-test builds.
#[cfg(test)]
pub(crate) fn export_multi_head_state_only_snapshot_for_test(
    doc: &LoroDoc,
    target_frontiers: &Frontiers,
) -> Result<(Vec<u8>, Frontiers), LoroEncodeError> {
    doc.with_barrier(|| {
        let target_frontiers = &super::resolve_target_version(doc, target_frontiers)?;
        let oplog = doc.oplog().lock();
        let start_from =
            calc_multi_head_shallow_doc_start_for_test(&oplog, target_frontiers, target_frontiers)?;
        let (start_from, root_vv, start_vv) =
            resolve_shallow_start_vvs(&oplog, start_from, "multi_head_state_only_test")?;
        let to_vv =
            frontiers_to_vv_for_export(&oplog, target_frontiers, "multi_head_state_only_test")?;
        let oplog_bytes =
            oplog.export_change_store_in_range(&start_vv, &start_from, &to_vv, target_frontiers);
        drop(oplog);

        let checkout = TemporaryCheckout::new(doc);
        let result = export_shallow_by_checkout(
            doc,
            oplog_bytes,
            &start_from,
            target_frontiers,
            &root_vv,
            true,
        );
        let restore_result = checkout.restore();
        let snapshot = result?;
        restore_result?;
        let bytes = super::encode_snapshot_envelope(&snapshot)?;
        Ok((bytes, start_from))
    })
}

/// Retains container state required by the exported version.
///
/// The supplied keys retain alive containers and roots. History also needs
/// deleted normal containers whose creating operations belong to `version`.
/// The scan reads encoded keys without decoding container state. Validation
/// completes before the KV store is filtered.
///
/// # Errors
///
/// Returns an encoding error for malformed keys or unknown normal containers
/// retained by history.
fn retain_containers_at_version(
    state_kv: &KvWrapper,
    mut retained_containers: FxHashSet<Vec<u8>>,
    version: &VersionVector,
) -> Result<(), LoroEncodeError> {
    for key in state_kv.keys() {
        let container = ContainerID::try_from_bytes(&key)?;
        if let ContainerID::Normal { peer, counter, .. } = container {
            if version.includes_id(ID::new(peer, counter)) {
                if container.is_unknown() {
                    return Err(LoroEncodeError::UnknownContainer);
                }
                retained_containers.insert(key);
            }
        }
    }
    state_kv.retain_keys(&retained_containers);
    Ok(())
}

/// Builds the container-state copy required by a full-history snapshot.
///
/// `state` MUST already represent `version`.
/// The returned copy retains alive containers and deleted normal containers
/// required by the retained history.
///
/// # Errors
///
/// Returns an encoding error for invalid container state, malformed keys,
/// or unsupported retained containers.
fn prepare_snapshot_container_state(
    state: &mut DocState,
    version: &VersionVector,
) -> Result<KvWrapper, LoroEncodeError> {
    let (state_kv, alive_container_keys) = capture_alive_state(state)?;
    retain_containers_at_version(&state_kv, alive_container_keys, version)?;
    Ok(state_kv)
}

pub(super) fn encode_snapshot_at_inner(
    doc: &LoroDoc,
    frontiers: &Frontiers,
) -> Result<Snapshot, LoroEncodeError> {
    let checkout = TemporaryCheckout::new(doc);
    // The caller already resolved the same minimal frontier for history and state.
    doc._checkout_without_emitting(frontiers, false, false)
        .map_err(LoroEncodeError::from)?;
    let result = (|| -> Result<Snapshot, LoroEncodeError> {
        let oplog = doc.oplog().lock();
        let mut state = doc.app_state().lock();
        if state.store.shallow_root_store().is_some() {
            return Err(LoroEncodeError::from(LoroError::NotImplemented(
                "fork_at on shallow docs",
            )));
        }
        if state.is_in_txn() {
            return Err(LoroEncodeError::internal(
                "encode_snapshot_at: state is unexpectedly still in a transaction",
            ));
        }
        let Some(oplog_bytes) = oplog.fork_changes_up_to(frontiers)? else {
            return Err(LoroEncodeError::FrontiersNotFound(format!(
                "encode_snapshot_at: unreachable frontiers {frontiers:?}"
            )));
        };
        if oplog.is_shallow() {
            return Err(LoroEncodeError::internal(
                "encode_snapshot_at: shallow oplog is missing shallow root frontiers",
            ));
        }
        let version = frontiers_to_vv_for_export(&oplog, frontiers, "encode_snapshot_at")?;
        let state_kv = prepare_snapshot_container_state(&mut state, &version)?;
        Snapshot::from_stores(oplog_bytes, Some(&state_kv), None)
    })();
    let restore_result = checkout.restore();
    let snapshot = result?;
    restore_result?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configure::Configure;
    use crate::container::idx::ContainerIdx;
    use crate::container::richtext::richtext_state::{PosType, RichtextStateChunk};
    use crate::container::richtext::AnchorType;
    use crate::encoding::ExportMode;
    use crate::handler::MapHandler;
    use crate::handler::TextHandler;
    use crate::state::{ContainerCreationContext, FastStateSnapshot, RichtextState};
    use crate::tests::{
        blob_utils::{assemble_snapshot_blob, shallow_sections},
        peer,
    };
    use crate::HandlerTrait;
    use crate::LoroDoc;
    use loro_common::LoroValue;

    fn import_doc(bytes: &[u8]) -> LoroDoc {
        let doc = LoroDoc::new();
        doc.import(bytes).unwrap();
        doc
    }

    fn kv_from(bytes: Bytes) -> KvWrapper {
        let kv = KvWrapper::new_mem();
        kv.import(bytes).unwrap();
        kv
    }

    fn add_overlay_filler(doc: &LoroDoc) {
        let filler = doc.get_map("filler");
        for i in 0..(MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE + 1) {
            filler.insert(&i.to_string(), i as i64).unwrap();
        }
        doc.commit_then_renew();
    }

    fn doc_with_dead_root_style(secret: &str) -> LoroDoc {
        let doc = peer(1);
        let text = doc.get_text("text");
        text.insert(0, "abc", PosType::Unicode).unwrap();
        text.mark(0, 3, "comment", secret.into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        text.delete(0, 3, PosType::Unicode).unwrap();
        doc.commit_then_renew();
        doc
    }

    #[test]
    fn snapshot_at_alive_walk_error_restores_source() {
        let document = peer(42);
        let child = document
            .get_map("parent-a")
            .insert_container("child", MapHandler::new_detached())
            .unwrap();
        child.insert("value", 1).unwrap();
        document.commit_then_renew();
        let target = document.oplog_frontiers();
        document.get_map("unrelated").insert("later", 2).unwrap();
        document.commit_then_renew();
        let head = document.oplog_frontiers();
        let mut sections = shallow_sections(&document.export(ExportMode::Snapshot).unwrap());
        let state = kv_from(sections.state_bytes.take().unwrap());

        let other = peer(42);
        let other_child = other
            .get_map("parent-b")
            .insert_container("child", MapHandler::new_detached())
            .unwrap();
        other_child.insert("value", 1).unwrap();
        assert_eq!(child.id(), other_child.id());
        let other_sections = shallow_sections(&other.export(ExportMode::Snapshot).unwrap());
        let other_state = kv_from(other_sections.state_bytes.unwrap());
        let child_key = child.id().to_bytes();
        state.insert(&child_key, other_state.get(&child_key).unwrap());
        sections.state_bytes = Some(state.export());
        let snapshot = assemble_snapshot_blob(&sections);

        for detached in [false, true] {
            let imported = LoroDoc::new_auto_commit();
            imported.import(&snapshot).unwrap();
            if detached {
                imported.detach();
            }
            let unaffected = imported.get_map("unrelated").get_value();
            let error = imported
                .export(ExportMode::SnapshotAt {
                    version: std::borrow::Cow::Borrowed(&target),
                })
                .unwrap_err();
            assert!(error.to_string().contains("snapshot state encodes parent"));
            assert_eq!(imported.state_frontiers(), head);
            assert_eq!(imported.is_detached(), detached);
            assert_eq!(imported.get_map("unrelated").get_value(), unaffected);
        }
    }

    /// Decode the style values of a text container straight out of exported
    /// state KV bytes, so assertions don't depend on whether the secret is
    /// visible through LZ4 compression.
    fn text_style_values(kv_bytes: &Bytes, cid: &ContainerID) -> Vec<(ID, LoroValue)> {
        let kv = kv_from(kv_bytes.clone());
        let value = kv
            .get(&cid.to_bytes())
            .expect("text container should be present in the exported state");
        let offset = ContainerWrapper::payload_offset(&value).unwrap();
        let (text, rest) = RichtextState::decode_value(&value[offset..]).unwrap();
        let idx = ContainerIdx::from_index_and_type(0, ContainerType::Text);
        let configure = Configure::default();
        let ctx = ContainerCreationContext {
            configure: &configure,
            peer: 0,
        };
        let state = RichtextState::decode_snapshot_fast(idx, (text, rest), ctx).unwrap();
        let mut styles = Vec::new();
        state.iter_raw(&mut |chunk| {
            if let RichtextStateChunk::Style {
                style,
                anchor_type: AnchorType::Start,
            } = chunk
            {
                styles.push((ID::new(style.peer, style.cnt), style.value.clone()));
            }
        });
        styles
    }

    fn root_text_cid() -> ContainerID {
        ContainerID::new_root("text", ContainerType::Text)
    }

    #[test]
    fn shallow_export_nulls_dead_style_values_for_root_and_nested_text() {
        let doc = peer(1);
        let root_text = doc.get_text("text");
        root_text.insert(0, "abc", PosType::Unicode).unwrap();
        root_text
            .mark(0, 3, "comment", "root-secret".into(), PosType::Unicode)
            .unwrap();
        let nested_text = doc
            .get_map("meta")
            .insert_container("note", TextHandler::new_detached())
            .unwrap();
        nested_text.insert(0, "xyz", PosType::Unicode).unwrap();
        nested_text
            .mark(0, 3, "comment", "nested-secret".into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        root_text.delete(0, 3, PosType::Unicode).unwrap();
        nested_text.delete(0, 3, PosType::Unicode).unwrap();
        doc.commit_then_renew();

        let blob = doc
            .export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))
            .unwrap();
        let sections = shallow_sections(&blob);

        for cid in [root_text_cid(), nested_text.id()] {
            let styles = text_style_values(&sections.shallow_root_state_bytes, &cid);
            assert_eq!(styles.len(), 1, "container {cid}");
            assert_eq!(styles[0].1, LoroValue::Null, "container {cid}");
        }
    }

    #[test]
    fn overlay_keeps_style_values_that_die_after_the_root() {
        let doc = peer(1);
        let text = doc.get_text("text");
        text.insert(0, "hello", PosType::Unicode).unwrap();
        text.mark(0, 5, "comment", "keep-me".into(), PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();
        let start = doc.oplog_frontiers();

        // The style dies after the shallow root...
        text.delete(0, 5, PosType::Unicode).unwrap();
        // ...and enough tail ops force the export to carry the latest state.
        add_overlay_filler(&doc);

        let blob = doc.export(ExportMode::shallow_snapshot(&start)).unwrap();
        let sections = shallow_sections(&blob);
        let state_bytes = sections
            .state_bytes
            .expect("overlay state should be encoded");

        let cid = root_text_cid();
        let keep = LoroValue::String("keep-me".into());
        assert_eq!(
            text_style_values(&sections.shallow_root_state_bytes, &cid)[0].1,
            keep,
            "style alive at the root must keep its value"
        );
        // The pair is dead in the latest state but was alive at the root, so a
        // checkout back into the retained range must still render it.
        assert_eq!(text_style_values(&state_bytes, &cid)[0].1, keep);
    }

    #[test]
    fn overlay_redacts_pairs_dead_at_the_root() {
        let doc = doc_with_dead_root_style("dead-secret");
        let start = doc.oplog_frontiers();

        // Make the latest text entry differ from the root entry so it survives
        // `remove_same` and must be redacted via the root's pair whitelist.
        doc.get_text("text")
            .insert(0, "later", PosType::Unicode)
            .unwrap();
        add_overlay_filler(&doc);

        let blob = doc.export(ExportMode::shallow_snapshot(&start)).unwrap();
        let sections = shallow_sections(&blob);
        let cid = root_text_cid();
        assert_eq!(
            text_style_values(&sections.shallow_root_state_bytes, &cid)[0].1,
            LoroValue::Null
        );
        let state_bytes = sections
            .state_bytes
            .expect("overlay state should be encoded");
        assert_eq!(text_style_values(&state_bytes, &cid)[0].1, LoroValue::Null);
    }

    #[test]
    fn legacy_unredacted_shallow_blob_is_cleaned_on_reexport() {
        let doc = doc_with_dead_root_style("legacy-secret");

        let blob = doc
            .export(ExportMode::shallow_snapshot(&doc.oplog_frontiers()))
            .unwrap();
        let mut sections = shallow_sections(&blob);

        // Rebuild the root state the way pre-redaction exports encoded it: the
        // doc's own state at the tip still holds the secret value.
        let unredacted_root = {
            let mut state = doc.app_state().lock();
            state.store.flush();
            let kv = state.store.get_kv_clone();
            drop(state);
            kv.insert(FRONTIERS_KEY, doc.oplog_frontiers().encode().into());
            kv.export()
        };
        let cid = root_text_cid();
        assert_eq!(
            text_style_values(&unredacted_root, &cid)[0].1,
            LoroValue::String("legacy-secret".into()),
            "test setup must produce an unredacted legacy root"
        );
        sections.shallow_root_state_bytes = unredacted_root;

        // Import the legacy-shaped blob; re-exporting must clean the stored
        // root bytes on the reuse branch.
        let legacy_doc = import_doc(&assemble_snapshot_blob(&sections));
        let reexported = legacy_doc
            .export(ExportMode::shallow_snapshot(&legacy_doc.oplog_frontiers()))
            .unwrap();
        let resections = shallow_sections(&reexported);
        assert_eq!(
            text_style_values(&resections.shallow_root_state_bytes, &cid)[0].1,
            LoroValue::Null
        );
    }

    /// Regression test for the P1 found in review of the bounded container
    /// value cache (loro-dev/loro#1092): after a shallow-snapshot import the
    /// store is `AllLoaded`, and a container walk evicts most decoded values.
    /// Re-exporting the same shallow root must still enumerate every container
    /// created after the root — otherwise the latest-state overlay silently
    /// drops the evicted ones and the next import loses them.
    #[test]
    fn reexport_same_shallow_root_after_walk_eviction_keeps_overlay_containers() {
        // Doc A: base content behind the shallow root.
        let a = peer(1);
        a.get_text("text")
            .insert(0, "base", PosType::Unicode)
            .unwrap();
        a.commit_then_renew();
        let start = a.oplog_frontiers();

        // Doc B: import the shallow snapshot, then create containers that live
        // only in the latest-state overlay (they are not in the root KV).
        let b = peer(2);
        b.import(&a.export(ExportMode::shallow_snapshot(&start)).unwrap())
            .unwrap();
        let n = 64;
        let list = b.get_list("list");
        for i in 0..n {
            let map = list
                .insert_container(i, MapHandler::new_detached())
                .unwrap();
            map.insert("key", i as i64).unwrap();
        }
        b.commit_then_renew();
        // 2 ops per container > MAX_OPS_NUM_TO_ENCODE_WITHOUT_LATEST_STATE
        // (16 in test builds), so this export ships the latest-state overlay.
        let blob = b.export(ExportMode::shallow_snapshot(&start)).unwrap();

        // Doc C imports the blob (store is AllLoaded with lazy wrappers) and
        // walks every overlay container, evicting most of them from the
        // bounded value cache.
        let c = import_doc(&blob);
        let list = c.get_list("list");
        for i in 0..n {
            let child_id = list.get(i).unwrap().as_container().unwrap().clone();
            assert_eq!(c.get_map(child_id).get("key"), Some((i as i64).into()));
        }

        // Re-exporting the same shallow root reuses the stored root bytes and
        // rebuilds the overlay by enumerating all containers. With the broken
        // `load_all` short-circuit this dropped every evicted container.
        let reexported = c.export(ExportMode::shallow_snapshot(&start)).unwrap();
        assert!(
            shallow_sections(&reexported).state_bytes.is_some(),
            "test setup must take the overlay export path"
        );

        let d = import_doc(&reexported);
        let list = d.get_list("list");
        assert_eq!(list.len(), n);
        for i in 0..n {
            let child_id = list
                .get(i)
                .unwrap_or_else(|| panic!("container {i} lost after shallow re-export"))
                .as_container()
                .unwrap()
                .clone();
            assert_eq!(d.get_map(child_id).get("key"), Some((i as i64).into()));
        }
    }

    #[test]
    fn forward_replay_gate_bounds_prefix_by_ops_ratio_and_bytes() {
        let min = MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE;
        let max_ops = MAX_PRE_ROOT_OPS_FOR_FORWARD_REPLAY;
        let max_bytes = MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY;

        // Tail below the minimum: never.
        assert!(!forward_replay_gate(min - 1, 0, 0));
        // Balanced prefix/tail: allowed.
        assert!(forward_replay_gate(min, min, 1));
        // Prefix larger than 16x the tail: blocked even though both op counts
        // are small.
        assert!(!forward_replay_gate(min, 17 * min, 1));
        // Prefix above the absolute op cap: blocked.
        assert!(!forward_replay_gate(max_ops, max_ops + 1, 1));
        // A byte-heavy but low-op prefix (a Map write is one atom regardless
        // of value size): blocked only by the byte leg.
        assert!(!forward_replay_gate(min, 1, max_bytes + 1));
        assert!(forward_replay_gate(min, 1, max_bytes));
    }

    /// A byte-heavy, low-op prefix (a huge payload nested inside a Map value,
    /// later overwritten) must not be replayed into a temporary doc just
    /// because the tail clears the retained-ops threshold. The export must
    /// still be correct.
    #[test]
    fn byte_heavy_low_op_prefix_exports_correctly() {
        let doc = peer(1);
        let map = doc.get_map("m");
        let big = "v".repeat(MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY + 1024);
        // Nested one level down: the estimator must recurse into it.
        let mut payload = crate::FxHashMap::default();
        payload.insert("payload".to_string(), LoroValue::String(big.into()));
        map.insert("k", LoroValue::Map(payload.into())).unwrap();
        map.insert("k", "small").unwrap();
        doc.commit_then_renew();
        let f = doc.oplog_frontiers();
        // Tail just past the (test-scale) retained-ops threshold.
        let text = doc.get_text("t");
        text.insert(
            0,
            &"x".repeat(MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE + 1),
            PosType::Unicode,
        )
        .unwrap();
        doc.commit_then_renew();

        let blob = doc.export(ExportMode::shallow_snapshot(&f)).unwrap();
        let imported = import_doc(&blob);
        assert_eq!(imported.get_deep_value(), doc.get_deep_value());
        assert_eq!(imported.shallow_since_frontiers(), f);
    }

    #[test]
    fn prefix_content_bytes_estimate_counts_value_bytes() {
        let doc = peer(1);
        // One atom carrying 2 MiB of payload.
        let big = "v".repeat(2 << 20);
        doc.get_map("m").insert("k", big.as_str()).unwrap();
        doc.get_text("t")
            .insert(0, "abc", PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();

        let oplog = doc.oplog().lock();
        let spans = vec![IdSpan::new(1, 0, 4)];
        let est = estimate_ops_content_bytes(&oplog, &spans, usize::MAX);
        assert!(
            est >= (2 << 20) + 3,
            "estimate must include the value bytes, got {est}"
        );
        // Early exit: a smaller cap stops the walk as soon as it is exceeded.
        let capped = estimate_ops_content_bytes(&oplog, &spans, 1024);
        assert!(capped > 1024 && capped <= 1024 + (2 << 20) + 64);
    }

    #[test]
    fn prefix_content_bytes_estimate_counts_nested_style_and_commit_msg_bytes() {
        let doc = peer(1);
        let big = "v".repeat(1 << 20);

        // One atom whose payload is a nested map/list holding the big string.
        let mut inner = crate::FxHashMap::default();
        inner.insert("payload".to_string(), LoroValue::String(big.clone().into()));
        let nested = LoroValue::List(vec![LoroValue::Map(inner.into())].into());
        doc.get_map("m").insert("k", nested).unwrap();

        // A style mark value.
        let text = doc.get_text("t");
        text.insert(0, "ab", PosType::Unicode).unwrap();
        text.mark(
            0,
            1,
            "comment",
            LoroValue::String(big.clone().into()),
            PosType::Unicode,
        )
        .unwrap();

        // A commit message.
        doc.set_next_commit_message(&big);
        doc.commit_then_renew();

        let oplog = doc.oplog().lock();
        let end = *oplog.vv().get(&1).unwrap();
        let spans = vec![IdSpan::new(1, 0, end)];
        let est = estimate_ops_content_bytes(&oplog, &spans, usize::MAX);
        assert!(
            est >= 3 * big.len(),
            "estimate must count nested values, style values and the commit message, got {est}"
        );
    }

    #[test]
    fn prefix_content_bytes_estimate_counts_style_keys_and_root_names() {
        let doc = peer(1);
        let big = "k".repeat(1 << 20);

        // A huge style key: the block encoder copies keys into the block's
        // key register.
        let mut styles = crate::container::richtext::config::StyleConfigMap::new();
        styles.insert(
            big.as_str().into(),
            crate::container::richtext::config::StyleConfig {
                expand: crate::container::richtext::ExpandType::After,
            },
        );
        doc.config_text_style(styles);
        let text = doc.get_text("t");
        text.insert(0, "ab", PosType::Unicode).unwrap();
        text.mark(0, 1, big.as_str(), LoroValue::Bool(true), PosType::Unicode)
            .unwrap();

        // A huge root container name: copied into the block's container arena.
        doc.get_text(big.as_str())
            .insert(0, "x", PosType::Unicode)
            .unwrap();
        doc.commit_then_renew();

        let oplog = doc.oplog().lock();
        let end = *oplog.vv().get(&1).unwrap();
        let spans = vec![IdSpan::new(1, 0, end)];
        let est = estimate_ops_content_bytes(&oplog, &spans, usize::MAX);
        assert!(
            est >= 2 * big.len(),
            "estimate must count style keys and root container names, got {est}"
        );
    }

    /// Unknown-container ops can carry OwnedValue::MarkStart / ListSet with
    /// variable-length key/value payloads (the decoder accepts any Value for
    /// unknown containers and owns it); the prefix estimator must count them.
    #[test]
    fn prefix_content_bytes_estimate_counts_unknown_owned_values() {
        use crate::change::Change;
        use crate::encoding::value::{MarkStart, OwnedValue};
        use crate::op::{FutureInnerContent, InnerContent, Op};
        use rle::RleVec;

        let big = "v".repeat(1 << 20);
        let doc = LoroDoc::new();
        let mut oplog = doc.oplog().lock();
        let idx = oplog
            .arena
            .register_container(&ContainerID::new_root("u", ContainerType::Unknown(7)));

        let mut ops: RleVec<[Op; 1]> = RleVec::new();
        ops.push(Op::new(
            ID::new(1, 0),
            InnerContent::Future(FutureInnerContent::Unknown {
                prop: 0,
                value: Box::new(OwnedValue::MarkStart(MarkStart {
                    len: 1,
                    key: big.as_str().into(),
                    value: LoroValue::Null,
                    info: 0,
                })),
            }),
            idx,
        ));
        ops.push(Op::new(
            ID::new(1, 1),
            InnerContent::Future(FutureInnerContent::Unknown {
                prop: 0,
                value: Box::new(OwnedValue::ListSet {
                    peer_idx: 0,
                    lamport: 0,
                    value: LoroValue::String(big.clone().into()),
                }),
            }),
            idx,
        ));
        oplog.insert_new_change(
            Change::new(ops, Frontiers::default(), ID::new(1, 0), 0, 0),
            false,
        );

        let est = estimate_ops_content_bytes(&oplog, &[IdSpan::new(1, 0, 2)], usize::MAX);
        assert!(
            est >= 2 * big.len(),
            "estimate must count MarkStart keys and ListSet values on unknown ops, got {est}"
        );
    }

    /// Rewrites the parent id in the header of `target`'s entry in the shallow
    /// root state of a replay-only (`E`) shallow blob, keeping its payload.
    fn forge_root_state(blob: &[u8], edit: impl FnOnce(&KvWrapper)) -> Vec<u8> {
        let mut sections = shallow_sections(blob);
        assert!(
            sections.state_bytes.is_none(),
            "fixture must use the replay path"
        );
        let kv = kv_from(sections.shallow_root_state_bytes.clone());
        edit(&kv);
        sections.shallow_root_state_bytes = kv.export();
        assemble_snapshot_blob(&sections)
    }

    fn with_header_parent(value: &[u8], parent: Option<ContainerID>) -> Bytes {
        let offset = ContainerWrapper::payload_offset(value).unwrap();
        let mut reader = &value[1..];
        let depth = leb128::read::unsigned(&mut reader).unwrap();
        let mut out = vec![value[0]];
        leb128::write::unsigned(&mut out, depth).unwrap();
        postcard::to_io(&parent, &mut out).unwrap();
        out.extend_from_slice(&value[offset..]);
        out.into()
    }

    fn set_header_parent(kv: &KvWrapper, target: &ContainerID, parent: Option<ContainerID>) {
        let key = target.to_bytes();
        let value = kv.get(&key).expect("target container is stored");
        kv.insert(&key, with_header_parent(&value, parent));
    }

    fn root_state_keys(blob: &[u8]) -> FxHashSet<Vec<u8>> {
        kv_from(shallow_sections(blob).shallow_root_state_bytes).keys()
    }

    /// Every export of a doc whose cached root has a forged header must succeed
    /// and keep the doc's content: the root is exported verbatim, and no
    /// referenced data is dropped.
    fn assert_exports_keep_content(doc: &LoroDoc, expected: &LoroValue, case: &str) {
        for mode in [
            ExportMode::shallow_snapshot(&doc.shallow_since_frontiers()),
            ExportMode::Snapshot,
        ] {
            let bytes = doc
                .export(mode)
                .unwrap_or_else(|e| panic!("{case}: export failed: {e}"));
            let again = import_doc(&bytes);
            assert_eq!(
                &again.get_deep_value(),
                expected,
                "{case}: export lost data"
            );
        }
        // A fork copies the cached root verbatim and must not panic.
        assert_eq!(&doc.fork().get_deep_value(), expected, "{case}: fork");
    }

    #[test]
    fn cached_root_with_forged_parent_header_never_drops_referenced_containers() {
        let doc = peer(1);
        doc.get_map("decoy").insert("k", 1).unwrap();
        let fill = |map: &MapHandler| -> ContainerID {
            map.insert("secret", "KEEP-ME").unwrap();
            let body = map
                .insert_container("body", TextHandler::new_detached())
                .unwrap();
            body.insert(0, "inner", PosType::Unicode).unwrap();
            body.id()
        };
        let row = doc
            .get_map("rows")
            .insert_container("row", MapHandler::new_detached())
            .unwrap();
        let row_body = fill(&row);
        let item = doc
            .get_list("list")
            .insert_container(0, MapHandler::new_detached())
            .unwrap();
        let item_body = fill(&item);
        let moved = doc
            .get_movable_list("movable")
            .insert_container(0, MapHandler::new_detached())
            .unwrap();
        let moved_body = fill(&moved);
        let tree = doc.get_tree("tree");
        let node = tree.create(crate::TreeParentId::Root).unwrap();
        let meta = tree.get_meta(node).unwrap();
        let meta_body = fill(&meta);
        doc.commit_then_renew();
        let root = doc.oplog_frontiers();
        doc.get_map("other").insert("after", 1).unwrap();
        doc.commit_then_renew();
        let expected = doc.get_deep_value();
        let blob = doc.export(ExportMode::shallow_snapshot(&root)).unwrap();

        let decoy = ContainerID::new_root("decoy", ContainerType::Map);
        let missing = ContainerID::new_normal(ID::new(99, 7), ContainerType::Map);
        let targets = [
            ("map row", row.id(), Some(row_body.clone())),
            ("list element", item.id(), Some(item_body)),
            ("movable list element", moved.id(), Some(moved_body)),
            ("tree meta", meta.id(), Some(meta_body)),
            ("inner text", row_body, None),
        ];
        let mut cases = 0;
        for (name, target, child) in targets {
            let mut parents = vec![
                ("decoy root", Some(decoy.clone())),
                ("missing id", Some(missing.clone())),
                ("itself", Some(target.clone())),
                ("none", None),
            ];
            if let Some(child) = child {
                parents.push(("own child (cycle)", Some(child)));
            }
            for (how, parent) in parents {
                let case = format!("{name} claims parent {how}");
                let forged =
                    forge_root_state(&blob, |kv| set_header_parent(kv, &target, parent.clone()));
                let shallow = import_doc(&forged);
                assert_eq!(shallow.get_deep_value(), expected, "{case}: import");
                assert_exports_keep_content(&shallow, &expected, &case);
                cases += 1;
            }
        }
        assert_eq!(cases, 24);
    }

    #[test]
    fn cached_root_keeps_children_of_unknown_containers() {
        let doc = peer(1);
        let tmp = ContainerID::new_root("tmp", ContainerType::Map);
        let row = doc
            .get_map("tmp")
            .insert_container("row", MapHandler::new_detached())
            .unwrap();
        row.insert("secret", "KEEP-ME").unwrap();
        doc.commit_then_renew();
        let root = doc.oplog_frontiers();
        doc.get_map("other").insert("after", 1).unwrap();
        doc.commit_then_renew();
        let blob = doc.export(ExportMode::shallow_snapshot(&root)).unwrap();

        // Re-home `row` under a root of a container type this version does not
        // know: its child references cannot be read, so the child must stay.
        let unknown = ContainerID::new_root("future", ContainerType::Unknown(9));
        let forged = forge_root_state(&blob, |kv| {
            let tmp_value = kv.remove(&tmp.to_bytes()).unwrap();
            let offset = ContainerWrapper::payload_offset(&tmp_value).unwrap();
            let mut header = with_header_parent(&tmp_value, None)[..offset].to_vec();
            header[0] = ContainerType::Unknown(9).to_u8();
            kv.insert(&unknown.to_bytes(), header.into());
            set_header_parent(kv, &row.id(), Some(unknown.clone()));
        });
        let shallow = import_doc(&forged);
        assert!(root_state_keys(&forged).contains(&row.id().to_bytes()));
        for mode in [
            ExportMode::shallow_snapshot(&shallow.shallow_since_frontiers()),
            ExportMode::Snapshot,
        ] {
            let bytes = shallow.export(mode).unwrap();
            assert!(
                root_state_keys(&bytes).contains(&row.id().to_bytes()),
                "child of an unknown container was dropped"
            );
            let _ = import_doc(&bytes);
        }
    }

    /// An encoded wrapper of an unknown container type with an empty payload.
    fn unknown_entry(kind: u8, parent: Option<ContainerID>) -> Bytes {
        let mut out = vec![kind];
        leb128::write::unsigned(&mut out, 1).unwrap();
        postcard::to_io(&parent, &mut out).unwrap();
        out.into()
    }

    #[test]
    fn unknown_types_do_not_shield_unrelated_dead_containers() {
        let doc = peer(1);
        // Op 0@1 is a scalar write, so no real container has id 0@1.
        doc.get_map("decoy").insert("k", 1).unwrap();
        let row = doc
            .get_map("rows")
            .insert_container("row", MapHandler::new_detached())
            .unwrap();
        row.insert("secret", "KEEP-ME").unwrap();
        doc.commit_then_renew();
        let root = doc.oplog_frontiers();
        doc.get_map("other").insert("after", 1).unwrap();
        doc.commit_then_renew();
        let expected = doc.get_deep_value();
        let blob = doc.export(ExportMode::shallow_snapshot(&root)).unwrap();

        let rows = ContainerID::new_root("rows", ContainerType::Map);
        // A pre-root map nothing references, carrying a copy of `row`'s content.
        let dead = ContainerID::new_normal(ID::new(1, 0), ContainerType::Map);
        let unknown = ContainerType::Unknown(9);
        type UnknownEntryCase<'a> = (&'a str, Option<ContainerID>, Option<(ContainerID, Bytes)>);
        let cases: [UnknownEntryCase<'_>; 4] = [
            (
                "dead entry claims a missing unknown root parent",
                Some(ContainerID::new_root("ghost", unknown)),
                None,
            ),
            (
                "dead entry claims a missing unknown normal parent",
                Some(ContainerID::new_normal(ID::new(5, 5), unknown)),
                None,
            ),
            (
                "unreferenced unknown root is stored",
                Some(rows.clone()),
                Some((
                    ContainerID::new_root("future", unknown),
                    unknown_entry(9, None),
                )),
            ),
            (
                "unreferenced unknown normal entry is stored",
                Some(rows.clone()),
                Some((
                    ContainerID::new_normal(ID::new(1, 0), unknown),
                    unknown_entry(9, Some(rows.clone())),
                )),
            ),
        ];
        for (case, dead_parent, extra) in cases {
            let forged = forge_root_state(&blob, |kv| {
                let value = kv.get(&row.id().to_bytes()).unwrap();
                kv.insert(&dead.to_bytes(), with_header_parent(&value, dead_parent));
                if let Some((id, value)) = &extra {
                    kv.insert(&id.to_bytes(), value.clone());
                }
            });
            assert!(root_state_keys(&forged).contains(&dead.to_bytes()));
            let shallow = import_doc(&forged);
            // An unknown root shows up as `Null`; everything else is unchanged.
            let imported = shallow.get_deep_value();
            for key in ["decoy", "rows", "other"] {
                assert_eq!(
                    imported.as_map().unwrap().get(key),
                    expected.as_map().unwrap().get(key),
                    "{case}: import"
                );
            }
            for mode in [
                ExportMode::shallow_snapshot(&shallow.shallow_since_frontiers()),
                ExportMode::Snapshot,
            ] {
                let bytes = shallow.export(mode).unwrap();
                let keys = root_state_keys(&bytes);
                assert!(!keys.contains(&dead.to_bytes()), "{case}: dead entry kept");
                assert!(keys.contains(&row.id().to_bytes()), "{case}: live row lost");
                if let Some((id, _)) = &extra {
                    // Roots are always retained; an unreferenced normal entry is not.
                    assert_eq!(keys.contains(&id.to_bytes()), id.is_root(), "{case}");
                }
                let again = import_doc(&bytes);
                assert_eq!(again.get_deep_value(), imported, "{case}");
            }
        }
    }

    /// Regression test for loro-dev/loro#1361 (Section D):
    /// In the forward-replay branch (`ops_num >= MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE`),
    /// mirroring mergeable containers into `root_doc` panicked with
    /// `InternalError: a container gets state only once its parent is known`
    /// whenever a mergeable child was created after the shallow root under a
    /// parent container that did not exist at the root.
    #[test]
    fn forward_replay_shallow_export_with_post_root_mergeable_children() {
        use crate::handler::{MapHandler, TextHandler, TreeHandler};
        use crate::state::TreeParentId;

        enum Case {
            // #1361 Section D controls:
            MergeableMapUnderPostRootTreeNode,
            MergeableMapUnderPreRootTreeNode,
            PlainValueUnderPostRootTreeNode,
            // Nested mergeable chain under a post-root tree node:
            NestedMergeableChainUnderPostRootTreeNode,
            // Post-root normal parents of other container types:
            MergeableUnderPostRootMapChild,
            MergeableUnderPostRootListChild,
            MergeableUnderPostRootMovableListChild,
        }

        let cases = [
            (
                "post-root tree node + mergeable map",
                Case::MergeableMapUnderPostRootTreeNode,
            ),
            (
                "pre-root tree node + mergeable map",
                Case::MergeableMapUnderPreRootTreeNode,
            ),
            (
                "post-root tree node + plain value",
                Case::PlainValueUnderPostRootTreeNode,
            ),
            (
                "post-root tree node + nested mergeable chain",
                Case::NestedMergeableChainUnderPostRootTreeNode,
            ),
            (
                "post-root map child + mergeable chain",
                Case::MergeableUnderPostRootMapChild,
            ),
            (
                "post-root list child + mergeable child",
                Case::MergeableUnderPostRootListChild,
            ),
            (
                "post-root movable-list child + mergeable child",
                Case::MergeableUnderPostRootMovableListChild,
            ),
        ];

        // Cover:
        // - below threshold (checkout path): 8 ops (< 16)
        // - forward-replay without overlay: 20 ops (>= 16, <= 256)
        // - forward-replay with overlay: 300 ops (> 256)
        for tail_ops in [8usize, MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE + 4, 300] {
            for (name, case) in &cases {
                let doc = LoroDoc::new_auto_commit();
                doc.set_peer_id(1).unwrap();

                let tree: TreeHandler = doc.get_tree("t");
                let existing_node = tree.create(TreeParentId::Root).unwrap();
                tree.get_meta(existing_node)
                    .unwrap()
                    .insert("name", "a")
                    .unwrap();
                // Pre-root hidden mergeable state must still survive shallow export.
                let pre_hidden = doc
                    .get_map("pre_root")
                    .ensure_mergeable_map("hidden")
                    .unwrap();
                pre_hidden.insert("kept", 42i64).unwrap();
                doc.get_map("pre_root").delete("hidden").unwrap();
                doc.commit_then_renew();

                let root = doc.oplog_frontiers();

                match case {
                    Case::MergeableMapUnderPostRootTreeNode => {
                        let node = tree.create(TreeParentId::Root).unwrap();
                        let props = tree
                            .get_meta(node)
                            .unwrap()
                            .ensure_mergeable_map("props")
                            .unwrap();
                        props.insert("w", 1i64).unwrap();
                    }
                    Case::MergeableMapUnderPreRootTreeNode => {
                        let props = tree
                            .get_meta(existing_node)
                            .unwrap()
                            .ensure_mergeable_map("props")
                            .unwrap();
                        props.insert("w", 1i64).unwrap();
                    }
                    Case::PlainValueUnderPostRootTreeNode => {
                        let node = tree.create(TreeParentId::Root).unwrap();
                        tree.get_meta(node).unwrap().insert("w", 1i64).unwrap();
                    }
                    Case::NestedMergeableChainUnderPostRootTreeNode => {
                        let node = tree.create(TreeParentId::Root).unwrap();
                        let lvl1 = tree
                            .get_meta(node)
                            .unwrap()
                            .ensure_mergeable_map("style")
                            .unwrap();
                        let lvl2 = lvl1.ensure_mergeable_map("fill").unwrap();
                        lvl2.insert("opacity", 0.5f64).unwrap();
                        let label: TextHandler = lvl2.ensure_mergeable_text("label").unwrap();
                        label.insert(0, "ok", PosType::Unicode).unwrap();
                    }
                    Case::MergeableUnderPostRootMapChild => {
                        let child_map = doc
                            .get_map("parent_map")
                            .insert_container("child", MapHandler::new_detached())
                            .unwrap();
                        let m = child_map
                            .ensure_mergeable_map("m1")
                            .unwrap()
                            .ensure_mergeable_map("m2")
                            .unwrap();
                        m.insert("v", "nested").unwrap();
                    }
                    Case::MergeableUnderPostRootListChild => {
                        let child_map = doc
                            .get_list("parent_list")
                            .insert_container(0, MapHandler::new_detached())
                            .unwrap();
                        let m = child_map.ensure_mergeable_map("props").unwrap();
                        m.insert("k", 7i64).unwrap();
                    }
                    Case::MergeableUnderPostRootMovableListChild => {
                        let child_map = doc
                            .get_movable_list("parent_mlist")
                            .insert_container(0, MapHandler::new_detached())
                            .unwrap();
                        let m = child_map.ensure_mergeable_map("props").unwrap();
                        m.insert("k", 9i64).unwrap();
                    }
                }

                let filler = doc.get_map("m");
                for i in 0..tail_ops {
                    filler.insert("k", i as i64).unwrap();
                }
                doc.commit_then_renew();

                let expected_latest = doc.get_deep_value();
                let bytes = doc
                    .export(ExportMode::shallow_snapshot(&root))
                    .unwrap_or_else(|e| panic!("{name} (tail={tail_ops}): export failed: {e:?}"));

                // Source doc must remain usable and readable after export.
                assert_eq!(
                    doc.get_deep_value(),
                    expected_latest,
                    "{name} (tail={tail_ops}): source doc state corrupted"
                );
                doc.checkout(&root).unwrap();
                let expected_at_root = doc.get_deep_value();
                doc.checkout_to_latest();
                doc.get_map("m").insert("after_export", true).unwrap();
                doc.commit_then_renew();

                // Exported shallow snapshot must import cleanly and preserve
                // both latest state and at-root state (including pre-root hidden
                // mergeable state).
                let imported = import_doc(&bytes);
                assert!(imported.is_shallow(), "{name} (tail={tail_ops})");
                assert_eq!(
                    imported.get_deep_value(),
                    expected_latest,
                    "{name} (tail={tail_ops}): imported latest mismatch"
                );
                imported.checkout(&root).unwrap();
                assert_eq!(
                    imported.get_deep_value(),
                    expected_at_root,
                    "{name} (tail={tail_ops}): imported at-root mismatch"
                );
                imported.checkout_to_latest();
                assert_eq!(
                    imported.get_deep_value(),
                    expected_latest,
                    "{name} (tail={tail_ops}): imported checkout_to_latest mismatch"
                );
                // Re-ensuring the pre-root hidden mergeable map recovers its preserved state.
                let recovered = imported
                    .get_map("pre_root")
                    .ensure_mergeable_map("hidden")
                    .unwrap();
                assert_eq!(
                    recovered.get_deep_value().as_map().unwrap().get("kept"),
                    Some(&LoroValue::I64(42)),
                    "{name} (tail={tail_ops}): pre-root hidden mergeable state lost"
                );
            }
        }
    }
}
