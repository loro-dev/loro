# `import_batch` Atomicity and the Detached-Mode Invariant

Verified against code 2026-12-29.

`LoroDoc::import_batch` (`crates/loro-internal/src/loro.rs`) stops the auto-commit txn,
keeps the txn mutex for the whole critical section, force-detaches with
`set_detached(true)`, and reattaches with a **single**
`_checkout_to_latest_without_commit_with_event` at the end, reporting
`by: "import"` so UndoManager keeps its undo/redo stacks, while preserving the
existing `origin: "checkout"` contract. Single-blob batches still use standalone
import labels.
The checkout clears the dead-container cache even on a forward transition: a
query while state lags behind imported history can cache a live child as deleted. Usually every blob updates only the
`OpLog`, so a batch of N blobs costs one state apply instead of N.

For an attached document with no applied history and snapshot-compatible state,
the selected full or shallow snapshot uses the same
`init_snapshot_preserving_pending_with` bootstrap as standalone `import`
(loro-dev/loro#1193, #1215). A full snapshot's state stays lazy; only unlocked pending
changes and following updates need checkout. Shallow snapshots load their root and
optional overlay, replaying the retained tail when the overlay is omitted. The
bootstrap temporarily removes pre-existing pending changes and re-imports their
original claimed spans after initialization; invalid/pruned dependencies reject the
blob and restore its original pending set. Non-empty state/history and explicitly
detached documents keep the ordinary path. A failed candidate leaves the document
eligible for the next snapshot, with the original pending changes and empty
container handles intact. Each attempt can replace the DAG. Start the suffix
rollback journal once, after the first successful initialization or before the
first ordinary update if all snapshots failed. If every candidate fails and
there are no updates, there is no journal to commit.
`BatchImportGuard::snapshot_checkpoint` keeps the
pre-snapshot arena checkpoint and original pending claims: if the closing
validation/checkout fails, the guard resets both state and history to empty,
including the snapshot, restores the pending set, and clears the diff calculator. Container indices remain valid for existing handles. Snapshot events
stay queued until the closing checkout succeeds; per-blob imports do not emit them.

## Shallow snapshots waiting for another blob (#1040)

Before deferring any merges, `import_blobs_as_batch` tries full snapshots
first, then shallow snapshots in ascending order of omitted operations.
Stop initializing after the first success. A failed loader, checksum check
or decode gets its own result in input order. Counting results to decide
whether initialization already happened would turn the next valid snapshot
into a merge against empty history. The sum of nonnegative counters in `shallow_prefix`
strictly increases when the omitted history grows by inclusion. Equal totals
keep the existing change-count order. This ranks candidates without loading
their payloads. It does not prove that incomparable histories can merge.

For X → A → B and a concurrent C based on A, bootstrapping at B trims A
and makes C impossible to apply. Bootstrapping at A preserves that dependency,
even when the B snapshot retains more changes. Regression coverage lives in
`fresh_batch_keeps_the_dependency_of_a_concurrent_branch`,
`failed_snapshot_does_not_consume_the_bootstrap_slot`,
`failed_bootstrap_loaders_run_once_in_candidate_order` and
`fallback_bootstrap_rolls_back_to_before_the_first_attempt`.

After the optional bootstrap, `import_blobs_as_batch` uses the omitted prefix
in `BatchBlobSortKey::shallow_prefix` to defer a shallow snapshot whose prefix
is missing. For example, a batch can contain a snapshot that retains A and
an update supplying its predecessor X. Mode sorting puts the snapshot first.
Defer it before consuming the source so that a streaming `FnOnce` loader runs
only once and its bytes need not be kept during other imports.

The loop counts how many entries remain to check at the current applied VV.
Any import with a nonempty success range starts a new pass over the remaining
queue. Once a pass makes no progress, drain the blocked sources through normal
validation. Size, checksum, loader errors and the actual prefix in the payload
still determine the result. No failed import is retried. In particular the
receiver having trimmed a dependency is a different cause of
`ImportUpdatesThatDependsOnOutdatedVersion` and cannot be repaired this way.
The original input index follows the source through the queue. All applications
stay inside the same rollback scope and closing checkout.

## The invariant

**A batch that started attached must never return, or unwind, with the document still
detached.** A stranded detached document is silently broken rather than loudly broken:
`DocState` stops tracking the `OpLog`, later imports do not show up, local edits branch
off a stale version, and every later `attach()` re-runs the same failing checkout.

Two exits used to break it, both fixed in `BatchImportGuard`:

- The closing checkout was `.expect(...)`-ed. Only that checkout runs state validation
  for a batch, so a blob that decodes fine but is rejected by `ContainerState::validate_diff`
  (e.g. a list insert past the end of the list) turned into a panic — a
  `RuntimeError: unreachable` trap in WASM — *after* the doc was left detached.
- Any panic while decoding/applying a blob unwound straight past the reattach. See the
  `unreachable!` fixed in `try_apply_pending` (`src/oplog/pending_changes.rs`) for the
  shape this took in production.

## Why a batch-wide rollback scope

Outside the snapshot bootstrap above, `DocState` is untouched while the batch runs,
so if the closing checkout fails the state is still at its pre-batch version and the
`OpLog` is the only thing that moved. Undoing the `OpLog` therefore makes the two
agree again, which is what lets the doc stay attached. `import_batch` opens
`OpLog::begin_import_rollback` before importing the history-only blobs and
`BatchImportGuard::finish` either commits it or rolls the whole batch back and returns
the state-apply error. Before that checkout, `finish` also validates the movable-list element references
of every blob in the batch ([movable-list-op-validation.md](movable-list-op-validation.md)).
A failure there rolls the batch back the same way.

A doc that was already detached gets a batch-wide scope only when it has
`max_doc_bytes` or `max_pending_bytes`. Its blobs then skip their own op reference
checks too (an enclosing scope exists), so `finish` runs
`validate_op_refs_in_import_scope` on that branch as well, before the budget check
and the commit. A failure rolls the batch back and the doc stays detached with no
event. Regression: `detached_budgeted_import_batch_validates_tree_refs`
(`crates/loro/tests/tree_parent_invalid_ops.rs`).

Consequences to keep in mind:

- Rollback scopes **cannot nest**: `begin_import_rollback_with_arena` overwrites the
  journal and the matching commit/rollback clears it. `update_oplog_and_apply_delta_to_state_if_needed`
  (the legacy `OutdatedRle`/`OutdatedSnapshot` path) therefore checks
  `OpLog::has_import_rollback` and skips its own per-blob scope inside a batch. A legacy
  blob that fails mid-decode inside a batch keeps its partial prefix until the batch
  ends — the same weaker guarantee the modern `Fast*` detached path already had.
- The rollback discards the *whole* batch, including blobs that imported cleanly. That
  only happens on the closing-checkout failure, where the alternative is an unusable doc.
- After `rollback_import` the shared `self.diff_calculator` still caches ranges against
  the rolled-back history, so `finish` replaces it with a fresh `DiffCalculator::new(true)`.
- `PendingChangesRollback` (`src/oplog/pending_changes.rs`) records **what each touched
  `[peer][counter]` slot held when the scope began**, on first touch, and restores slots
  wholesale — it is not a mutation log. One scope can park a change and later unlock it:
  rare within a single blob (the lamport-ordered main pass applies deps first), routine
  across a batch, where later blobs unlock what earlier blobs parked. Undoing individual
  mutations then depends on getting their relative order right, and getting it wrong
  resurrects scope-local changes whose value slices and parent links the arena rollback
  already dropped (before loro-dev/loro#1164 it also freed their `ContainerIdx`
  registrations — a corruption vector on the next unlock).
  Per-slot snapshots are order-independent by construction. The batch must also *re-park*
  pre-batch pending changes it unlocked, or they are silently dropped and the doc
  diverges when their deps arrive; the same snapshot handles both directions. Note that
  peers waiting on the same missing dep share one slot, so a batch can append to a slot
  that already held a pre-batch change — `PendingSlot::Truncate` is what trims off only
  the batch's own entries.

## Why `catch_unwind`, not `Drop`

Cleanup cannot run *while* unwinding. `std::sync::MutexGuard::drop` poisons its mutex
when `std::thread::panicking()`, so a `Drop` impl that reattaches would poison the
OpLog/DocState/txn locks one by one and then panic on the next `LoroMutex::lock`
("poisoned LoroMutex") — a second panic during unwind aborts the process. The blob loop
runs inside `std::panic::catch_unwind`; `finish` runs after unwinding has stopped and
the original payload is re-raised with `resume_unwind`. `BatchImportGuard` therefore has
no release-mode `Drop` cleanup at all — every exit path calls `finish` explicitly, and
the `#[cfg(debug_assertions)]` `Drop` impl only asserts that contract.

On `wasm32-unknown-unknown` panics are traps, not unwinds, so `catch_unwind` never fires
there: a genuine panic still leaves the WASM instance and the document broken. What the
fix buys in WASM is that the common malformed-blob case is now an `Err` returned through
`importBatch` rather than a trap.

## Cost of the rollback scope

A batch-wide scope keeps its journal alive for the whole batch, so anything recorded
per change is now recorded per *batch*. Two things keep that from turning into a
regression on out-of-order batches, where every blob parks and is later unlocked:

- `PendingChangesRollback` clones only content that predates the scope. A slot the
  batch created itself is recorded as `PendingSlot::Absent` — nothing to keep, since
  rollback drops it either way. Journaling the removed `Vec<PendingChange>`
  unconditionally instead cost ~35% extra peak RSS on a 6k-blob out-of-order batch.
- `OpLog::preflight_import_changes` scans the pending set only when `applies_to_dag`
  is set. A blob whose deps have not arrived leaves it false, so an out-of-order batch
  does not re-scan the pending set the earlier blobs grew, once per blob. Doing it
  eagerly made such a batch quadratic (12k blobs: 3.4s vs 0.45s).

Standalone detached imports do not apply state, so preflight uses
`import_op_can_reject(op, true)`: only MovableList `Move`/`Set` element validation
and Text `StyleEnd` anchor validation
(`OpLog::validate_style_end_anchors_in_import_scope`, loro-dev/loro#1254) and Tree
parent/delete-target validation (`OpLog::validate_tree_parent_refs_in_import_scope`,
[tree-parent-validation.md](tree-parent-validation.md)) require a
rollback scope. Text/List/Tree state validation still opens a scope
when attached. An applied Text or scalar update can unlock a pre-existing bad
MovableList pending change, so preflight includes pending `Move`/`Set` ops when
`applies_to_dag` is true. The batch's history journal (the suffix journal after
snapshot bootstrap) remains unconditional and is not replaced or nested by this
optimization. Regression:
`detached_text_import_that_unlocks_invalid_movable_list_ops_rolls_back`.

`import_changes_and_apply_delta_to_state_if_needed` reads the detached flag once
and uses that value for both preflight and the execution branches. Attach/detach
can change the flag without holding the op log lock; reading it again could
choose attached state application after preflight skipped its rollback scope.
The batch keeps the txn mutex across force-detach, blob imports and reattach,
and keeps its outer rollback scope; the per-blob decision does not replace it.
Under `cfg(test)`, preflight forces rollback only for
`applies_to_dag && !detached`, so detached tests still exercise this distinction.

`crates/examples/examples/import_batch_perf.rs` is the ad-hoc probe for these shapes
(not part of CI; run it on two revisions and compare).

### Snapshot bootstrap measurement (#1193)

`crates/examples/examples/import_batch_snapshot.rs` builds an equivalent synthetic
editor workload: 1,108 paragraph blocks, nested node/attribute maps and child lists,
2,216 marked texts, 12,189 containers total, and a 381,467-byte snapshot. Run with
`cargo run -p examples --release --example import_batch_snapshot`. Each shape has
two warmups and 12 samples alternating batch and split imports into fresh docs;
state, frontiers and history versions are checked outside the timed region.

Native Rust timings on Apple M5 Pro, comparing main `3827945f` with this fix:

| Shape | Main batch (ms) | Fixed batch (ms) | Fixed split (ms) |
| --- | ---: | ---: | ---: |
| Snapshot + 1 update, import only | 68.270 | 0.782 | 0.545 |
| Snapshot + 20 updates, import only | 147.777 | 1.169 | 1.044 |
| Snapshot + 1 update, import + deep read | 87.120 | 10.665 | 9.986 |
| Snapshot + 20 updates, import + deep read | 83.922 | 11.274 | 10.625 |

These are local medians under concurrent machine load, not the issue author's
document or browser measurements. The deterministic lazy-state regression below
pins the mechanism independently of timing.

## Partial success and `import_batch_detailed`

`import_batch` is not all-or-nothing. A blob that fails on its own (a conflict with
known ids, bytes that do not decode, a bad checksum) does not stop the loop and does
not undo the others. The batch then returns the error of the **last blob to fail in
import order** and keeps everything else, including a dep that unlocked parked
changes. Only the closing checkout rolls the whole batch back. The owner kept this
(loro-dev/loro#1258) and asked for a call that reports each blob.

Once a blob's metadata has decoded, both calls run `LoroDoc::import_blobs_as_batch`
(`crates/loro-internal/src/loro.rs`), so `import_batch_detailed` holds the transaction
lock, checks for an open manual transaction before it detaches, and owns the rollback
scope exactly as `import_batch` does. When none of the blobs decode, the detailed call
returns each one as `Failed` before that section, as `import_batch` returns the decode
error before it. The section commits the local transaction and, with detached editing,
renews the peer id, so an empty decoded list must not enter it. `check_import_not_nested`
runs first in both. These refusals are the outer `Err(ImportWhenInTxn)`: no blob was
tried, so there is no detail to give.

The result is `ImportBatchDetail { blobs, status, rollback_error }` (`src/encoding.rs`),
with one `ImportBlobOutcome` per input blob:

- Blobs are initially sorted by mode and change count. Bootstrap favors a
  full snapshot, then the smallest omitted prefix. A shallow snapshot
  waiting for its omitted prefix can run later. `blobs` is
  in **input order**, and each `Imported(status)` holds what that blob's import
  returned at its turn. Its `pending` can be gone by the end of the batch, and the dep
  that unlocked it counts those changes in its own `success`.
- `status.success` is the union over the imported blobs. `status.pending` is
  `pending_changes.version_range()` when the batch ends: everything the doc waits
  for, updates parked before the batch included. The batch of one computes it the same
  way, so the field means one thing. (`import_batch` of one blob returns that blob's
  own pending instead. That is the plain `import` it forwards to, and it is unchanged.)
- **Three outcomes, not `Result`.** After a rollback nothing of the batch is in the
  doc, so a blob that imported cleanly cannot stay `Ok`: that would tell the caller its
  ops are in the doc, the lie this PR removes from `import`. It cannot become the
  checkout error either. The checkout validates the batch as a whole and does not know
  which blob it rejected, so a copy of its error on every blob would blame the good
  ones, and a caller that drops failed blobs would drop them. `RolledBack` carries no
  error for that reason; the one error is in `rollback_error`. A blob that failed on
  its own keeps `Failed`: it was never part of what was rolled back.
- `rollback_error.is_some()` implies no `Imported` entry, `status.success` empty, the
  doc at its pre-batch version and attached, and no event.
- Metadata that does not decode (`decode_import_blob_meta`, which reads the header
  and part of the body but skips the checksum) is `Failed` for that blob alone, and
  the rest is imported. `import_batch` returns that error before it imports
  anything, and has to keep doing so. This is the one input where the two calls leave
  different documents. When every blob fails to decode, both leave the document
  unchanged: the detailed call returns before the critical section too.
- A batch of one is a plain attached import in both calls. The state validates it at
  once, so its failure is `Failed`, never `RolledBack`. The detailed call maps the
  import's `ImportWhenInTxn` to the outer `Err`; only the transaction checks produce
  that error.
- A detached doc has no closing checkout and no batch scope, so `rollback_error` stays
  `None` and history the state would reject is `Imported`, as with `import`.
- `Failed` does not promise that nothing of the blob is left. The usual failures are
  found before anything is applied, but the weaker guarantee of the nested scope below
  (a legacy blob that fails mid-decode keeps its prefix) applies here too.

Sorting FastUpdates requires only the mode and change count. Both in-memory
batches and the WASM streaming path (`make_streaming_batch_loaders`, multiple
blobs over 256 KiB in total) use `BatchBlobSortKey`. The metadata pass still
decodes every update block in an isolated arena so malformed operation bodies
fail at the same stage. It drops each block's changes after counting them.
Small update bodies reuse that arena for up to 64 KiB of input. Large ones get
their own arena. The scratch space is dropped before applying any updates.
This pass draws no random peer ID for FastUpdates. Snapshots keep their own
metadata decoder. Streaming loaders still read each blob again at its turn,
with the same per-blob limits, checksum checks, rollback boundaries and order.

In `loro-crdt`, `importBatchDetailed` returns plain objects (`{ type: "imported" |
"failed" | "rolledBack" }`, errors as the strings `import` throws) and is in the
`decorateMethods` allowlist of `index.ts`, because the closing checkout emits events.

## Tests

- `crates/loro-internal/src/tests/import_atomicity.rs`:
  `import_batch_snapshot_keeps_untouched_state_lazy` (fails before #1193),
  `import_batch_snapshot_checkout_failure_resets_state_and_history` (also checks
  event silence and existing handles),
  `import_batch_snapshot_preserves_preexisting_pending_changes`,
  `import_batch_snapshot_panic_keeps_prefix_attached`,
  `import_batch_snapshot_into_detached_empty_doc_only_updates_history`,
  `corrupt_snapshot_batch_preserves_empty_handles`,
  `import_batch_with_unappliable_update_stays_attached_and_rolls_back` (also pins that
  batch-parked pendings do not survive the rollback),
  `import_batch_panic_leaves_doc_attached` (uses the `panic_at_batch_import_blob_for_test`
  failpoint), `import_batch_keeps_explicitly_detached_doc_detached`,
  `failed_import_batch_reparks_prebatch_pending_changes`,
  `failed_import_batch_trims_only_its_own_entry_from_a_shared_pending_slot`,
  `failed_import_reparks_only_preexisting_pending_changes`.
- `crates/loro/tests/import_batch_detailed.rs`: the outcome of each blob for a
  conflict in the middle of a batch, a parked blob and its dep, a rolled-back batch,
  unreadable metadata, a batch of one and a detached doc, each next to what
  `import_batch` does with the same input. `crates/loro-internal/tests/import_in_txn.rs`
  covers the refusals (manual transaction, callbacks).
  `crates/loro-wasm/tests/import_batch_detailed.test.ts` covers the JS shape.
- `crates/loro/tests/contracts/sync_import.rs`:
  `snapshot_batch_matches_split_import_with_overlapping_and_concurrent_updates`
  (1/20 updates, reversed order, duplicates, concurrent peer, snapshot roundtrip),
  `import_batch_failure_leaves_doc_attached_and_unchanged`.
- `crates/loro-wasm/tests/import_batch_snapshot.test.ts`: JS batch/split equivalence
  and a rejected suffix update that rolls back the bootstrap without events.
- `crates/loro-internal/src/oplog/pending_changes.rs`: the `import_batch_*` regressions
  that assert the doc is attached after a batch.

## loro.js

Verified against code 2026-09-30. `loro-js/src/runtime/document.ts` gives
`import`, `importBatch` and `importJsonUpdates` the same all-or-nothing contract
through `LoroDoc.#atomically`:

- While an import runs, every in-place change to history structures (records,
  per-peer arrays and ends, merged records, Map/Tree operation indexes,
  containers and roots) and to the snapshot-sequence entries
  (`#journalSnapshotSequence`) pushes an undo closure onto `#importUndo`. The
  snapshot-sequence table can hold one entry per hydrated Text/List/MovableList,
  so copying it made every import O(hydrated containers). Fields the import
  replaces wholesale (frontiers, pending changes, deferred snapshot
  history/state, shallow root and its entry index, counters) are saved by
  reference or copied, since they are small.
- On failure the closures run in reverse and the saved fields are restored.
  If the import had started to change container state (`#applyRecords`,
  `#hydrateState` or `#rebuildFromHistory` ran), state is rebuilt from the
  restored history at the previous version. The rebuild only happens on this
  failure path. The per-container record index is invalidated. A snapshot
  container that the import completed from its own history first
  (`#prepareSnapshotImport`) keeps that replay, which equals its snapshot
  state, and gets its snapshot entry back.
- Importing into a pristine document skips the journal: a failure empties it
  again.
- `import` emits its event only after the import succeeded, so subscribers and
  `UndoManager` never see a partial single-blob import. In `importBatch` and
  `importBatchDetailed`, independent per-blob validation failures retain the
  other successfully integrated blobs and emit their events (with `importBatch`
  rethrowing after delivery), while a failed closing checkout or state
  application rolls back the entire batch and suppresses event delivery.
- `checkout`/`attach` that fail (for example on a forged op a detached import
  recorded) restore the previous version and attachment instead of leaving the
  document half switched (`#transitionTo`, from loro-dev/loro#1126).

Tests: `loro-js/tests/import-atomicity.test.ts`.
