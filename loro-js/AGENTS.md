# loro.js

Pure TypeScript implementation of Loro (`loro-js/src`). It must read and write
the same binary and JSON data as Rust (`loro-crdt`) and give the same results.

## Context

- Concurrent tree moves, skipped cycles, replay, checkout, and undo:
  [context/loro-js-tree-moves.md](../context/loro-js-tree-moves.md).
- Undo/redo pipeline: recorded inverses, hidden containers and copies, delta
  order, cost: [context/loro-js-undo.md](../context/loro-js-undo.md).
- Undo/redo no-op return values and item boundaries:
  [context/undo-history-boundaries.md](../context/undo-history-boundaries.md).
- Index structures, complexity contracts, and benchmarks:
  [context/loro-js-performance.md](../context/loro-js-performance.md).
- Randomized Text comparison with Rust (build the nodejs WASM package first):
  [context/loro-js-rust-differential.md](../context/loro-js-rust-differential.md).
- Multi-peer fuzzing of all containers against replay, checkout, event, and
  shallow-snapshot oracles, optionally in lockstep with Rust:
  [context/loro-js-differential-fuzz.md](../context/loro-js-differential-fuzz.md).
- MovableList model (Rust's positions + LWW elements) and its multi-peer Rust
  differential suite (`tests/differential/`):
  [context/loro-js-movable-list.md](../context/loro-js-movable-list.md).
- Rich text: style anchors live in the Text sequence and op positions count
  them. Read [context/loro-js-richtext-anchors.md](../context/loro-js-richtext-anchors.md)
  before changing Text positions, marks, or Text snapshot state.
- Ephemeral & lifecycle parity (`src/runtime/ephemeral.ts`): `EphemeralStoreWasm.isEmpty()`
  checks live entries only (excluding deletion tombstones, matching `loro-crdt`),
  while `EphemeralStoreWasm.hasEntries()` checks all internal map entries including
  tombstones so `EphemeralStore` keeps its periodic cleanup timer armed until
  tombstones expire. Both `Awareness` and `EphemeralStore` share
  `ManagedPeriodicHandle` (destroy-before-free, `try`/`finally` timer arm/stop,
  post-destroy error, `free()`, and `[Symbol.dispose]()`). Timestamps use `bigint`
  with saturating expiration checks, postcard values enforce depth limit 512,
  `ListenerQueue` delivers FIFO, absent-key `delete()` suppresses empty `local`
  events, `AwarenessWasm.apply()` inserts an absent `self.peer`, and
  `Awareness.setLocalState()` checks `== null`.
- Rust-parity modules added in `src/runtime/`:
  - `undo-diff.ts`, `undo-ownership.ts`, `undo-text-styles.ts`, `movable-list-undo.ts`,
    and `undo.ts`: unified ownership/rebase/Rule 3/dead-step-skipping undo pipeline
    with lazy container/element remaps, exact `CounterSum` deltas, and anchor fallback
    (`hasMissingMovableAnchor`).
  - `jsonpath.ts`: RFC 9535 parser/evaluator (`JsonPathDocRoot`, 64-entry LRU cache,
    strict typing and escapes, Rust-matching errors) and conservative NFA
    `compileJsonPathEventMatcher`.
  - `container-tree.ts` and `text-diff.ts`: structured container-tree reads and
    text diffing helpers.
- Dual-runtime parity suites (`tests/*-parity.test.ts`): `api-parity`,
  `container-parity`, `events-diff-parity`, `shallow-import-parity`,
  `import-validation-parity`, `undo-parity`, `jsonpath-parity`, and
  `ephemeral-parity` run side by side against `loadRustReference()`.
- Encoding formats: [context/internal-encoding.md](../context/internal-encoding.md)
  and `docs/encoding*.md`.

## Interop fixtures

- Rust output read by loro.js: `tests/fixtures/rust/*.blob` and `*.json`.
- loro.js output read by Rust: `pnpm fixtures:rewrite` runs
  `scripts/rewrite-rust-fixture.mjs`, which writes `tests/fixtures/rust/*.ts.blob`;
  `crates/loro/tests/loro_js_interop.rs` imports them. Container state encoders
  live in `src/runtime/document.ts` (`#containerState`) and must follow
  `docs/encoding-container-states.md`.
- loro.js 0.2 output read by later versions: `scripts/write-legacy-fixtures.mjs`
  writes `tests/fixtures/loro-js-0.2/` with a 0.2 build; `tests/legacy-data.test.ts`
  pins that loro.js and Rust read it the same way. Later versions read 0.2 data
  with Rust's semantics, with no version marker (README "Upgrading from 0.2"; the
  decision is in [context/loro-js-rust-differential.md](../context/loro-js-rust-differential.md)).

## Commands

From `loro-js/`: `pnpm test`, `pnpm typecheck`, `pnpm lint`, `pnpm format:check`,
`pnpm build`, or `pnpm check` for all of them. From the root, `pnpm test-loro-js`
runs the tests and fails if the Rust WASM reference is missing (CI runs it after
`release-wasm`). Benchmarks: `pnpm bench:b4`,
`pnpm bench:complexity -- 1000,2000,4000,8000`.
