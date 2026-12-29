# Repository Guidelines

## Project Snapshot

Loro is a Rust CRDT workspace with JS/WASM packaging.

- `crates/loro`: public Rust API; avoid breaking downstream users.
- `crates/loro-internal`: core CRDT logic. Read its
  [AGENTS.md](crates/loro-internal/AGENTS.md) before changing import/export,
  encoding, state, diff, checkout, or replay behavior.
- `crates/loro-wasm`: `loro-crdt` WASM/TypeScript package. Read its
  [AGENTS.md](crates/loro-wasm/AGENTS.md) before changing bindings, exports,
  wrappers, or build scripts.
- `crates/kv-store`: SSTable-backed KV store, paged snapshots, and compression.
  Read its [AGENTS.md](crates/kv-store/AGENTS.md) before changing `MemKvStore`,
  `SsTable`, `SnapshotSlice`, or `ReadRevision`/`ReadCursor`.
- `crates/delta`, `crates/rle`, `crates/fractional_index`,
  `crates/loro-common`, and `packages/fractional-index`: shared primitives and
  packages.

## Context Index

- Adaptive WASM storage, JSON reads and the experimental Node
  document pool: [context/wasm-low-memory.md](context/wasm-low-memory.md).
- Experimental hot-path allocation changes and their invariants:
  [context/hot-path-prototypes.md](context/hot-path-prototypes.md).

- Undo/redo invariant: the result is as if this peer's undone writes never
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
  Stated with its four rules in `crates/loro-internal/src/undo/ownership.rs`
  and [context/undo-log.md](context/undo-log.md), "Which ops an undo may revert".
- Undo container recovery: select the original or copy on the restored
  document. A full revival event can mean zero edits to the selected text.
  Preserve this distinction in replay, dry runs and detached catch-up.
  See [context/undo-log.md](context/undo-log.md), "Which state comes back".
- Undo/redo item boundaries, and skipping steps that remote edits left with no
  effect (`undo/dead_steps.rs`: only inside undo/redo, a dry run of the undo
  pipeline, no `on_pop`, nothing on import):
  [context/undo-history-boundaries.md](context/undo-history-boundaries.md).
- Rust undo failure rollback and transaction writer serialization:
  [context/undo-atomicity.md](context/undo-atomicity.md).
- Undo without checkouts: inverses recorded at local commit, the rules they
  follow to match a checkout, fallbacks, the verification switch, and the
  rule for which ops an undo may revert, applied in one stage
  (`undo::ownership`):
  [context/undo-log.md](context/undo-log.md).
- Undo/redo of text styles next to collaborators' marks and concurrent inserts
  (styles read from the state's style ops):
  [context/undo-text-styles.md](context/undo-text-styles.md).
- Encoding/import/export modes, current vs outdated formats, shallow snapshots:
  [context/internal-encoding.md](context/internal-encoding.md).
- Mergeable container model, marker/cid rules, tests, and common pitfalls:
  [context/mergeable-containers.md](context/mergeable-containers.md).
- `import_batch` force-detach, batch-wide rollback scope, the never-exit-detached
  invariant, partial success and the per-blob outcomes of `import_batch_detailed`:
  [context/import-batch-atomicity.md](context/import-batch-atomicity.md).
- `delete_root_container` purges (unreachable roots, `PurgeScope`, what is
  reached, all-or-nothing rollback, lenient vs `try_*`):
  [context/delete-root-container.md](context/delete-root-container.md).
- Which root containers are visible (history-touched vs handle-acquired), and
  why replays materialize empty roots:
  [context/root-container-visibility.md](context/root-container-visibility.md).
- Imports that reuse local op ids (a shared peer id): the known-history check,
  parked changes, local writes, what counts as equal, and what it cannot catch:
  [context/import-peer-id-reuse.md](context/import-peer-id-reuse.md).
- Frontiers, version vectors and peer ids from callers: normalization, APIs with
  no error in their signature, a peer that cannot write in detached editing:
  [context/version-input-contract.md](context/version-input-contract.md).
- `apply_diff`/`revert_to` rollback of a failed batch, reused op ids, other
  threads: [context/apply-diff-atomicity.md](context/apply-diff-atomicity.md).
- Operations that check the state out for a while (`diff`, `fork_at`, some exports) hide it
  from other threads: [context/temporary-checkouts.md](context/temporary-checkouts.md).
- Movable-list `Move`/`Set` import validation, and why a move of a deleted element
  is applied rather than rejected:
  [context/movable-list-op-validation.md](context/movable-list-op-validation.md).
- Tree `Create`/`Move` parent and `Delete` target validation on import (the op's
  causal history, lookup by id then by target, why a fast-path orphan crashed
  event conversion, and rejecting a placement that closes a cycle in the author's
  tree):
  [context/tree-parent-validation.md](context/tree-parent-validation.md).
- Shallow-snapshot dead-style redaction (null-only, both-expand exclusion,
  root-whitelisted latest state):
  [context/shallow-snapshot-style-redaction.md](context/shallow-snapshot-style-redaction.md).
- Rich-text insert positions next to style anchors, the insert cursor cache,
  delete `start_id`s, and offsets inside long pasted text:
  [context/richtext-insert-positions.md](context/richtext-insert-positions.md).
- `StyleRangeMap` Level A (winning-only merged leaves) + Level B
  (`active_by_key` active-range index, batched anchor drains, bulk snapshot
  load, undo style queries):
  [context/style-range-map.md](context/style-range-map.md).
- Why a checkout across one big text op is linear (coalesced leaf updates in the
  text tracker): [context/large-text-linear-time.md](context/large-text-linear-time.md).
- Text delta UTF-8 chunks and B-tree batch insertion order:
  [context/text-delta-chunking.md](context/text-delta-chunking.md).
- Tree diff cache transitions and why their lamport window comes from the two
  versions, not the replay base: [context/tree-checkout-window.md](context/tree-checkout-window.md).
- Tree event invariants (revived subtrees get `Create`s), the two event
  paths, diff-calculator vs raw ops, and the net diffs of `revert_to` and `diff`: [context/tree-events.md](context/tree-events.md).
- Undo/redo of tree deletions: the subtree comes back as it is with one move,
  recorded in O(1); the `Create`/`Move` rules of `apply_diff` for nodes a doc
  already has; which tree items an undo applies next to a peer's moves:
  [context/undo-tree-revive.md](context/undo-tree-revive.md).
- Deep tree traversal, snapshot order, and iterative result disposal:
  [context/tree-depth.md](context/tree-depth.md).
- Fractional indexes with jitter (random trailing bytes) and the `new_between`
  rules shared with the TS ports: [context/fractional-index-jitter.md](context/fractional-index-jitter.md).
- loro.js tree diff item order, index counting, apply resolution, and batch dry-run:
  [context/loro-js-tree-diff.md](context/loro-js-tree-diff.md).
- loro.js concurrent tree moves, skipped cycles, replay, checkout, and undo:
  [context/loro-js-tree-moves.md](context/loro-js-tree-moves.md).
- User-facing Loro usage, sync, editor integration, and performance guidance:
  [skills/loro/SKILL.md](skills/loro/SKILL.md).
- Pure TypeScript runtime indexes, complexity contracts, benchmarks, and remaining gaps:
  [context/loro-js-performance.md](context/loro-js-performance.md).
- loro.js undo/redo: recorded inverses and what they leave out, changes that go
  to a hidden container or its copy, delta order, pruning cost, and how it can
  differ from Rust: [context/loro-js-undo.md](context/loro-js-undo.md).
- loro.js vs Rust randomized Text differential tests and the Rust behaviors they
  work around: [context/loro-js-rust-differential.md](context/loro-js-rust-differential.md).
- loro.js rich-text style anchors, entity positions, and Rust's insert/delete/mark
  position rules: [context/loro-js-richtext-anchors.md](context/loro-js-richtext-anchors.md).
- loro.js multi-peer differential fuzzing against replay, checkout, event, and
  Rust/WASM oracles: [context/loro-js-differential-fuzz.md](context/loro-js-differential-fuzz.md).
- loro.js MovableList model, the MovableList Rust differential suite
  (`loro-js/tests/differential/`), and known loro.js/Rust divergences:
  [context/loro-js-movable-list.md](context/loro-js-movable-list.md).
- WASM panic/OOM reporting channels, `__wbindgen_start` glue invariant, and
  trap-testing recipes:
  [context/wasm-error-reporting.md](context/wasm-error-reporting.md).
- WASM container id wrapper identity, lazy caching, and benchmark:
  [context/wasm-container-id-cache.md](context/wasm-container-id-cache.md).
- WASM binary size optimizations (`[profile.wasm-release]`, `compact-map`,
  `generic-btree` internal-node de-monomorphization, `wasm-opt` / LLVM flags,
  Safari `reference-types` strip, Miri hardening, and Lean 4 proofs in
  [CompactCollections.lean](crates/loro-common/proofs/CompactCollections.lean)):
  [context/wasm-size-optimization.md](context/wasm-size-optimization.md).
- Bounded decoded-value cache in `InnerStore` (second-chance FIFO, eviction
  safety contract, loro-dev/loro#1092):
  [context/container-value-cache.md](context/container-value-cache.md).
- Deep plain value decoding, Drop, and WASM conversion stack safety:
  [context/deep-value-stack-safety.md](context/deep-value-stack-safety.md).
- How the arena learns a container's parent (parsed changes, state KV, the op
  log's creator resolver), its locking (including `ChangeStore`'s lock order),
  and import rollback: [context/arena-parent-links.md](context/arena-parent-links.md).
- KV store SSTable, paged snapshot, `SharedBlockCache`, `ReadCursor`, and
  explicit block/iterator state invariants:
  [context/kv-store-invariants.md](context/kv-store-invariants.md).
- OpLog & `ChangeStore` sparse cache, `BlockOwner`, `BodyVerificationState`,
  rollback latch, `SpanContainers`, and `EncodedBlock` wire invariants:
  [context/change-store-invariants.md](context/change-store-invariants.md).
- Why a failed import's rollback keeps arena indices (DocState, caches and handlers
  are keyed by them) and what it drops instead:
  [context/failed-import-arena-indices.md](context/failed-import-arena-indices.md).
- Which deletions `DocState::is_deleted` caches, and how tree/movable-list
  children are revived: [context/dead-container-cache.md](context/dead-container-cache.md).
- Movable-list `apply_diff`/undo: delete + re-insert of a child becomes a move,
  cursor invariant, pitfalls; undo's remaps of recreated containers and
  elements, followed lazily (`undo::remap`):
  [context/movable-list-apply-diff.md](context/movable-list-apply-diff.md).
- Unknown container types (newer-version containers): never created locally,
  `apply_diff`/undo pre-check, events, test forging:
  [context/unknown-containers.md](context/unknown-containers.md).
- Why parsed change blocks keep text and list values out of doc-wide arenas
  (`ValueSlice`, tracker tables): [context/text-arena-growth.md](context/text-arena-growth.md).
- User callbacks (subscribers, pre-commit, local updates, undo hooks): which locks they
  run under, why a delivery never waits for another thread, the order of events
  across threads, and panics: [context/callback-panics.md](context/callback-panics.md).
- Where a long-lived `LoroDoc`'s memory goes, which operations expand lazy history,
  release paths, the ranked optimization list, and what has landed:
  [context/memory-analysis.md](context/memory-analysis.md).
- Bounded `LoroDoc` & global WASM memory budgets (`MemoryBudget`,
  `GlobalMemoryBudget`, 14 `DocMemoryStats` fields, `GlobalMemoryStats`, Stage
  1/2 hysteresis & clock/LRU demotion, Stage 3 hard limits & atomic rollback,
  `try_commit`, allocator tracking, and WASM error shapes):
  [context/memory-budget.md](context/memory-budget.md).
- Context backlog: [context/CONTEXT-GAPS.md](context/CONTEXT-GAPS.md).

## Commands

- Release preparation, component versions and tag exclusions:
  [context/release-preparation.md](context/release-preparation.md).
- JS deps: `pnpm install --frozen-lockfile`.
- Rust build/check/format/lint: `cargo build`, `cargo check -p loro-internal`,
  `cargo fmt --all`, `pnpm check`.
- Rust tests: `pnpm test`; internal doctests: `cargo test -p loro-internal --doc`.
- Loom: `pnpm test-loom`.
- WASM: `pnpm release-wasm`, or `pnpm -C crates/loro-wasm build-dev`.
- Bundlers after WASM packaging changes: `pnpm test-bundlers`; browser runtime:
  `pnpm --dir examples/bundler-smoke-tests run test:browser`.
- Fractional-index TS: `pnpm test-fractional-index`.
- Fuzz smoke: `pnpm run-fuzz-corpus`.

Use narrow checks first. Ask before broad fuzzing or long browser matrices.

## Working Rules

- Start with `git status --short --branch`; treat uncommitted changes as user
  work unless you made them.
- Before editing, read every `AGENTS.md` from root to target directory. Keep
  `CLAUDE.md` as a symlink to the nearest `AGENTS.md`.
- Use `rg` / `rg --files` for search.
- Public API changes in `loro` or `loro-crdt` should be backward-compatible when
  possible. Prefer new `try_*` APIs over breaking signatures.
- Internal corruption should fail fast; invalid external input should return
  `Err`. Returning wrong state is worse than panicking on an impossible internal
  invariant.
- Add regression tests near behavior: `crates/loro/tests`,
  `crates/loro-internal/tests`, module tests, or `crates/loro-wasm/tests`.
- Add a changeset for publishing behavior or package output changes.
- Do not hand-edit generated WASM package output; regenerate it with package
  scripts.

## Self-Maintained Agent Context

- Treat "why was that hard to find?" as a context bug. Add a nearby
  `AGENTS.md` pointer or a `context/` article, or append a line to
  [context/CONTEXT-GAPS.md](context/CONTEXT-GAPS.md).
- Keep root context short. If an `AGENTS.md` grows past about 4000 characters, move
  detail into a linked `context/` article.
- Header context articles with `Verified against code YYYY-MM-DD`, anchor claims
  to files/symbols, and link them from root plus the nearest per-directory
  `AGENTS.md`.
- If code changes make an `AGENTS.md` or context article stale, update the docs
  in the same change.
- When a commit needs non-obvious rationale, land that rationale in the nearest
  context file and keep the commit message as a pointer.

## Commit And PR Notes

History uses short imperative commits, often prefixed by `fix:`, `test:`,
`chore:`, or `refactor:`. PRs should include summary, rationale, validation, and
linked issues or traces when relevant.
- Structured WASM reads, node identity, ranges and performance responsibilities:
  [context/wasm-container-tree.md](context/wasm-container-tree.md).
