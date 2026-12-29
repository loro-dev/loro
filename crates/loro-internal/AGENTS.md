# loro-internal Guidelines

This crate contains Loro's unstable internal CRDT implementation. Public API
compatibility concerns still matter because `crates/loro` and `crates/loro-wasm`
wrap this crate directly, but the internal priority is preserving invariants
over graceful degradation.

## Internal Map

- The [WASM storage policy](../../context/wasm-low-memory.md) covers compact
  text, transaction storage, history flushes, paged snapshots and JSON reads.
- Transaction capacity, lock-free user handle counting, shared handler ownership,
  and compact text/list inverse optimizations:
  [../../context/hot-path-prototypes.md](../../context/hot-path-prototypes.md).

- `src/undo.rs`: one performed item per undo/redo call, including no-ops.
  `src/undo/dead_steps.rs`: each `undo()`/`redo()` call skips steps that would
  change nothing (judged by the ownership rule; undecidable steps are never
  skipped) and performs the first step that has an effect; `can_undo()`
  reports whether any step remains, which may all be dead. Judged only inside
  undo/redo, by a dry run of the undo pipeline; no `on_pop` for a skipped
  step; nothing happens on import:
  [../../context/undo-history-boundaries.md](../../context/undo-history-boundaries.md).
- Undo transaction rollback and writer gate:
  [../../context/undo-atomicity.md](../../context/undo-atomicity.md).
- Undo steps use the inverse recorded at commit (`txn.rs` `local_op_inverse`,
  `undo::LocalInverse`) instead of checkouts; `LORO_VERIFY_UNDO_LOG` compares
  both: [../../context/undo-log.md](../../context/undo-log.md).
- `src/undo/ownership.rs`: the one place an undo/redo step is held to the
  collaboration rule. Undo/redo invariant: the result is as if this peer's undone writes never
  happened — only this peer's writes that are still in effect are reverted, the
  remaining writes (including other peers' concurrent ones) re-decide each
  target, nothing another peer's op currently decides is overwritten, deleted
  or revived, and a value an undo restored keeps its original writer.
  One exception: a tree node's losing concurrent move is not replayed; the node
  returns to its place at the step's deps.
  Each `undo()`/`redo()` call skips steps that would change nothing (judged by
  the ownership rule; undecidable steps are never skipped) and performs the
  first step that has an effect; `can_undo()` reports whether any step
  remains, which may all be dead.
  `decide` runs once per step for every kind of target; `provenance.rs` holds a step's ops and the restore chains, and
  `txn.rs` `RestoreRecorder` logs what each undo op restores when it is written:
  [../../context/undo-log.md](../../context/undo-log.md), "Which ops an undo may revert".
- Undo recovery invariant in `src/loro.rs` and `src/undo/remap.rs`: collect
  identities at historical versions, then restore the current version before
  selecting a target. A live original or copy receives only actual changes.
  A new copy starts at removal. Record revivals even with no text edit.
  Write visible marks before list removals and deferred marks after parent
  recovery, before text positions change. See
  [Which state comes back](../../context/undo-log.md#the-transform-still-picks-the-value)
  and `crates/loro/tests/undo_deleted_containers.rs`.
- `src/undo/remap.rs`: containers and list elements an earlier undo recreated
  are followed lazily (only while the original is dead, and only by older
  steps); revivals on import never prune remaps, while `UndoTables` tracks
  per-generation `copy_cutoffs` to expire copies once both stacks pass them and
  `ProvenancePair` marks superseded single-winner map restores on remote map
  overwrites before pruning in `UndoManagerInner::reconcile_tables`:
  [../../context/movable-list-apply-diff.md](../../context/movable-list-apply-diff.md),
  "Remaps are followed lazily".
- Non-type-enforceable undo/handler invariants:
  - Lock order: `UndoManagerInner -> UndoTables -> DocState/OpLog`. In
    `UndoManager::perform`, drop the `UndoTables` lock before acquiring
    `UndoManagerInner` to rebase `before_diff` onto `stack_mut(kind)` and before
    dropping `CommitWhenDrop`.
  - `processing_undo` `DiffBatch` `Arc::ptr_eq` rollback invariant:
    `Stack::restore_popped` requires the popped row's `Arc<Mutex<DiffBatch>>` to
    remain at the back of the stack while `processing_undo == true`.
  - CRDT anchor pinning and `match_any_container`: `recheck_text_style_coverage`
    must query monotonic CRDT anchor spans (`StyleRangeMap::active_by_key`),
    never numeric text offsets, and must conservatively match across containers
    (`match_any_container`) whenever `container_remap` is non-empty.
  - `watch` hull completeness: `PruneState::Active { watch: Some(w) }` must
    enclose every live chain hop, superseded expiry window, and `pinned_by`
    span so disjoint stack removals (`RemovedSpans`) can skip live-span scans
    safely.
  - `StepTextStyles` delete conservatism: `text_styles_from_diff` must yield
    `StepTextStyles::Unknown` whenever a checkout text diff contains a deletion
    without styled retains.
  - `DETACHED_EDGES -> DetachedInner` lock order in `src/handler.rs` when
    inserting detached child containers.
- `src/undo/text_styles.rs`: text-style undo applies that rule per character
  and style key: [../../context/undo-text-styles.md](../../context/undo-text-styles.md).
- `src/loro.rs`: document-level orchestration for commit, import/export,
  checkout, barriers, state/oplog coordination, and event emission.
  `apply_diff`/`revert_to` roll a failed batch back:
  [../../context/apply-diff-atomicity.md](../../context/apply-diff-atomicity.md).
- `src/encoding.rs`: public/internal `ExportMode`, binary header parsing,
  checksum verification, `EncodeMode` dispatch, import metadata, and the bridge
  from decoded changes into `OpLog`.
- `src/encoding/`: concrete binary and JSON encoding implementations. Read
  `src/encoding/AGENTS.md` and
  [../../context/internal-encoding.md](../../context/internal-encoding.md)
  before changing binary layout, JSON schema, import metadata, shallow snapshot,
  or op/value encoding.
- `src/oplog/` and `src/dag/`: change storage (`src/oplog/change_store/`),
  dependency ordering, pending changes, version vectors/frontiers, shallow
  roots, and history traversal. Read `src/oplog/AGENTS.md` before changing
  `ChangeStore`, `ReplayCache`, `SpanContainers`, or
  `HistoryPackPolicy`. Frontiers and version vectors from callers:
  [../../context/version-input-contract.md](../../context/version-input-contract.md).
  `ChangeStore` is also read without the op log lock, so keep its lock order:
  [../../context/arena-parent-links.md](../../context/arena-parent-links.md).
  `visit_history_blocks` and `visit_cold_span_changes` hold `external_kv` then
  `inner`; resident blocks win and callbacks must never reenter the store.
  Resolve cold map winners across containers in one pass per diff
  (`DiffCalculator::resolve_map_diffs`), before child notifications.
  See [map diff rules](docs/diff_calc.md#register-only-concurrency).
- Retained memory by component, what forces a full history parse, explicit parsed-cache
  release versus ordinary flushing, which kept KV values are copied out of their
  decoded blocks (`utils::detach_small_kv_value`), and why replay callers must pass a `from`
  that is exactly the vv of `from_frontiers`:
  [../../context/memory-analysis.md](../../context/memory-analysis.md).
- `src/fork.rs` owns `fork_at_inner`; both fork paths copy the local memory
  budget. See the memory-budget context below.
- Bounded `LoroDoc` & global memory budgets (`MemoryBudget`,
  `GlobalMemoryBudget`, `DocMemoryStats`, `GlobalMemoryStats`, Stage 1/2
  hysteresis & clock/LRU demotion, Stage 3 hard quotas, state-before-oplog
  rollback, and `try_commit`):
  [../../context/memory-budget.md](../../context/memory-budget.md).
- `src/arena.rs`: container IDs, indices, and parent links. How a parent is
  found in a lazily loaded document, and the locking rules:
  [../../context/arena-parent-links.md](../../context/arena-parent-links.md).
  Parsed change blocks keep text and list values out of doc-wide arenas; the
  trackers use `diff_calc/tracker_texts.rs` and `tracker_values.rs`:
  [../../context/text-arena-growth.md](../../context/text-arena-growth.md).
- `src/utils/subscription.rs`, `src/subscription.rs`, `src/txn.rs` commit:
  user callbacks may use the document from any thread, and one that panics must not poison
  locks or drop events. Never wait for a public delivery, never call back under the
  transaction lock, the undo gate or a manager's lock; updating the undo managers runs no
  user code. `src/undo/delivery.rs` orders the events:
  [../../context/callback-panics.md](../../context/callback-panics.md).
- `src/state.rs` and `src/state/`: materialized document state, container stores,
  diff application, checkout/replay, deep value, dead-container tracking, and
  mergeable container visibility. `Observer` (`src/subscription.rs`) splits
  `root_subs` and `container_subs` and shares an `ObserverActivity`
  (`Arc<AtomicBool>`) with `DocState` so adding/dropping subscribers converges
  recording state immediately without lock nesting inside `emit_inner`.
  `EventRecorder` tracks `RecordingFlags` (`explicit_recording`,
  `subscriber_recording`, `suspended`) and exposes RAII `RecordingSuspendGuard`
  so early `?` returns (e.g. `undo_internal_with`) never leak suspended event
  recording; dropping all subscribers re-enables zero-diff commits and
  `src/state/direct_import.rs` (`try_apply`). `direct_import::try_apply`
  binary-searches merged changes' ops (`try_visit_ops`) and applies quiet
  attached linear causal appends (plain text, list, map, counter)
  directly from `BlockChangeRef` to `DocState` after `validate_and_simulate`
  pre-validation before any container write, falling back to `DiffCalculator` on
  styled text, trees, movable lists, child containers, binary markers, deleted
  or dangling containers, or subscribers. Read `src/state/AGENTS.md` and
  [../../context/mergeable-containers.md](../../context/mergeable-containers.md)
  before changing mergeable containers. In `LoroDoc::order_mergeable_removals`,
  finish outgoing subtree edits (including recreated descendants) before
  switching markers, then edit restored children. Preflight and application
  must agree on that order.
- `src/handler.rs`: typed container handlers, local operation creation, and
  `MapHandler::ensure_mergeable_*`.
  `src/handler/movable_list_apply_delta.rs` applies movable-list diffs for
  `apply_diff`; `src/undo/movable_list.rs` preserves undo identities/anchors:
  [../../context/movable-list-apply-diff.md](../../context/movable-list-apply-diff.md).
- `src/diff_calc/`: diff calculation when moving between versions. `DiffCalculator`
  holds an optional `ConcurrentImportCache` (counted in `estimated_bytes()` and
  cleared as a whole by any `reclaim_cold_caches` pass, `free_diff_calculator()`,
  linear/critical imports including `direct_import::try_apply`, sync points
  where `covered_frontiers` becomes critical for `after \ covered_vv`, and
  import rollbacks) that advances cached `RichtextDiffCalculator`s incrementally
  via `OpLog::try_iter_changes_causally_in_span` for small concurrent text
  deltas (`<= 64` ops) with no intervening critical version (#1430), verifying
  each new op still covers `base_vv` before trusting the cached base. The tree
  calculator's cache transitions:
  [../../context/tree-checkout-window.md](../../context/tree-checkout-window.md).
  Which tree diff modes carry raw ops, how tree events are built for each, and why
  `revert_to`/`diff` must use net diffs (`tree/net.rs`), not the steps in between:
  [../../context/tree-events.md](../../context/tree-events.md).
- `src/undo/tree_revive.rs`, `txn.rs` `tree_op_inverse`, the tree arm of
  `Handler::apply_diff`: a deleted tree node comes back as it is; never append a
  full state to a node that kept its own:
  [../../context/undo-tree-revive.md](../../context/undo-tree-revive.md).
- `src/container/richtext/`: text state with style anchors. Where local inserts
  go next to anchors, the insert cursor cache, delete `start_id`s, and offset
  lookup within a large `TextChunk`. Align partial-character style selections
  in `prepare_mark_params` for both direct and batched marks. The operation
  and event must use the same selection. On import, preserve both anchors
  of [legacy empty marks](../../context/internal-encoding.md#legacy-empty-text-marks)
  at their recorded positions. See
  [../../context/richtext-insert-positions.md](../../context/richtext-insert-positions.md).
  `StyleRangeMap` Level A + Level B winning-only leaves and active-range index:
  [../../context/style-range-map.md](../../context/style-range-map.md).
  `tracker/`: one big op is one rope leaf but many id-to-cursor fragments; keep
  checkout linear in its length:
  [../../context/large-text-linear-time.md](../../context/large-text-linear-time.md).
- `docs/diff_calc.md`: design notes for diff calculation.
- `docs/critical-version-spec.md`: specification and proof skeleton for
  replay-base selection (Eg-walker-aligned terminology; defines critical
  version, the entry check, and the fallback sweep).
- `docs/mergeable-container-id.md`: current mergeable container id encoding.
- `tests/mergeable_container/` and `tests/mergeable_cid_encoding.rs`: focused
  mergeable container regression tests.
- `src/tests/import_atomicity.rs`: import rollback and malformed-input
  regressions. A failed import keeps its arena indices and drops only parent
  links, values, and the dead-container cache:
  [../../context/failed-import-arena-indices.md](../../context/failed-import-arena-indices.md).
- Movable-list `Move`/`Set` element validation on import, plus change-store
  rollback records and KV block-range decoding:
  [../../context/movable-list-op-validation.md](../../context/movable-list-op-validation.md).
- Tree `Create`/`Move` parent and `Delete` target validation on import
  and cycle rejection in the author's tree
  (`validate_tree_parent_refs_in_import_scope`, `validate_tree_edge`):
  [../../context/tree-parent-validation.md](../../context/tree-parent-validation.md).
- `LoroDoc::try_delete_root_container` and `txn.rs` `PurgeScope`: purge
  admits ops on deleted containers under the held txn lock and rolls back as a
  whole: [../../context/delete-root-container.md](../../context/delete-root-container.md).
- Root container visibility after import/checkout (`materialize_touched_roots`):
  [../../context/root-container-visibility.md](../../context/root-container-visibility.md).
- Imported changes that reuse local op ids are checked against local history
  before anything is applied (`src/oplog/known_history.rs`):
  [../../context/import-peer-id-reuse.md](../../context/import-peer-id-reuse.md).
- `import_batch` force-detach, its batch-wide rollback scope, the
  never-exit-detached invariant, partial success, and `import_batch_detailed`
  (both run `import_blobs_as_batch`):
  [../../context/import-batch-atomicity.md](../../context/import-batch-atomicity.md).

## Commands

Use narrow checks first:

- `cargo check -p loro-internal`
- `cargo test -p loro-internal --doc`
- `cargo test -p loro-internal --test mergeable_container`
- `cargo test -p loro-internal --test mergeable_cid_encoding`
- `cargo test -p loro-internal import_atomicity`

For broad shared behavior, run the root commands from `AGENTS.md`. For changes
to import, checkout, encoding, state replay, or diff calculation, consider fuzz
coverage under `crates/fuzz` and ask before running long fuzz targets.

## Working Rules

- Replay-base selection uses Eg-walker terminology (arXiv:2409.14252 §3.5):
  a version V is **critical** when every event outside `Events(V)` happened
  after all of `Events(V)` — no concurrency crosses the cut. Non-`Checkout`
  diff modes are only sound when the base satisfies this (the tree
  calculator's `Checkout` path takes its window from the two versions
  instead); `dag.rs`/`oplog.rs` enforce it via the
  `ImportGreaterUpdates` entry check and, on conservative retreat, the
  multi-head fixpoint `OpLog::latest_critical_version_below_meet`, with
  the `latest_single_head_critical_version` descent as fallback. A retreat
  (undo, checkout to an older version) certifies its target with the same
  entry check, roles swapped (spec L14); list and movable-list trackers then
  serve the retreat unless they have deleted part of their opaque span
  (`Tracker::has_deleted_unknown`). Do not
  use "LCA" or "common ancestor" in new code or docs: the meet of two
  versions is generally NOT a safe replay base, and a caller that needs a
  critical version must ask for one (loro-dev/loro#1095). Read
  `docs/critical-version-spec.md` before touching `find_replay_base` or diff
  modes.
  `OpLog::iter_from_replay_base_causally` may bypass the DAG when the
  concurrency is register-only (`docs/diff_calc.md`, "Register-only
  concurrency"); keep that check container-granular, history-based, and
  fail-closed whenever history may contain unparsed/corrupt block bodies
  (`may_have_unparsed_bodies` / `corrupt_block_error`).
- Internal invariant violation should fail fast. Invalid external bytes or JSON
  should return `Err`.
- Do not silently skip ops, containers, state entries, diffs, or pending changes.
- Snapshot/import paths must be atomic: if decode or state application fails,
  rollback must leave the document usable.
- Preserve attached/detached document state when export paths temporarily
  checkout another version, and hide it from other threads with
  `LoroDoc::hide_checkouts`; see
  [temporary checkouts](../../context/temporary-checkouts.md).
- If a change affects `crates/loro` or `crates/loro-wasm` behavior, add or update
  tests at the wrapper layer as well as the internal layer when practical.
