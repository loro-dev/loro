# WASM Package Guidelines

This subtree builds the `loro-crdt` JS/WASM package. It contains the Rust
`#[wasm_bindgen]` bindings in `src/lib.rs`, the JS/TS wrapper in `index.ts`,
Rollup/build scripts, package exports, and WASM-specific tests.

## Commands

Run commands from the repository root unless noted.

- Build/test release package: `pnpm release-wasm`.
- Automatic paging, JSON caching, memory limits and the experimental Node
  pool: [context/wasm-low-memory.md](../../context/wasm-low-memory.md).
- Local dev package build: `pnpm -C crates/loro-wasm build-dev`.
- Package-local release build: `pnpm -C crates/loro-wasm build-release`.
- Package-local tests after an existing build: `pnpm -C crates/loro-wasm test`.
- CRDT benchmarks and the B4 text replay vs snapshot diagnostic:
  [context/hot-path-prototypes.md](../../context/hot-path-prototypes.md#measuring-wasm-text-edits-and-reopening-a-document).
- Fast bundler smoke tests after entrypoint/export changes:
  `pnpm test-bundlers`.
- Browser runtime smoke tests for packaging changes:
  `pnpm --dir examples/bundler-smoke-tests run test:browser`.

`pnpm release-wasm` runs version sync, installs this package's dependencies, and
builds the release artifacts. Use it for final validation when changing
`src/lib.rs`, `index.ts`, package exports, Rollup config, or build scripts.

## Pending Events Invariant

Subscription callbacks (`subscribe*`, container `subscribe`, and related APIs)
do not call user JS immediately. Rust queues JS calls into a global pending queue
and schedules one outstanding microtask check per WASM instance. Synchronous
`callPendingEvents()` drains the queue without rearming the check. The microtask
clears its scheduled flag and looks at the current queue. If events remain, the
package logs:

```text
[LORO_INTERNAL_ERROR] Event not called
```

Any WASM-exposed API that can enqueue subscription events must flush pending
events before returning control to JS. This is intentionally implemented as a
small JS-side allowlist in `index.ts`. To avoid a WASM FFI round-trip on quiet
mutations, `index.ts` shares a single-element `pendingFlagBox` (`{ active }`)
with Rust (`setPendingFlag`):

- `enqueue_pending_call` sets `pendingFlagBox.active = true` whenever the flag
  transitions from inactive to active (including when a synchronous enqueue
  arrives while a microtask check is already scheduled).
- `callPendingEvents()` returns early on re-entrant nested calls
  (`!try_enter_drain()`) without clearing the flag, and clears
  `setPendingFlag(false)` only after `pop_or_finish_drain()` empties the queue
  (with `IS_CALLING` cleared). A callback can enqueue more calls during a drain,
  and the outer drain delivers them in queue order.
- Hot-path JS wrappers (`fastCommit` on `LoroDoc.prototype.commit`, and
  `callWithFastRange` for `LoroText.prototype.mark`/`unmark`) check
  `pendingFlagBox.active` after the WASM call and only invoke
  `callPendingEvents()` when active.

When adding or changing a `#[wasm_bindgen]` API in `src/lib.rs`, check whether it
can:

- mutate document or container state,
- trigger an implicit commit or barrier (`commit`, `with_barrier`,
  `implicit_commit_then_stop`),
- emit events,
- apply diffs (`revertTo`, `applyDiff`), or
- change ephemeral store state that has JS subscribers.

If yes, add the JS method name to the relevant installed `decorateMethods(...)`
allowlist near the bottom of `index.ts`. Today those wrappers cover
`LoroDoc.prototype`, `EphemeralStoreWasm.prototype`, and `UndoManager.prototype`;
add another prototype only when the wrapper is wired there. Pure read/query APIs
should not be decorated.

A quick behavioral check is to run with an active `doc.subscribe(...)` or
container `subscribe(...)` and confirm the mutation does not produce the internal
error above. Keep or add a regression test when the issue is observable from JS.

## Error Handling

Never let Rust panics escape to JS: on `wasm32-unknown-unknown` a panic traps as
an unreadable `RuntimeError: unreachable executed` and leaves the instance corrupt.
Validate arguments and return `JsResult` errors instead of `unwrap`/`expect`/
`unreachable!()` on any path reachable from JS input. `handler_to_js_value`
returns `JsResult` for this reason: unknown containers (written by newer Loro
versions) must surface a readable error, matching `getContainerById`.
Event batches skip only the container events that can't be converted, and
`diff()` leaves out the empty entries of unknown containers
([context/unknown-containers.md](../../context/unknown-containers.md)).

When a panic or OOM does trap, the full message and stack are stored on
`globalThis.__LORO_WASM_LAST_PANIC__` and printed to `console.error`. Mechanism
and pitfalls (the `__wbindgen_start` glue invariant, why OOM uses a global
allocator wrapper, stack-frame limits): see
[context/wasm-error-reporting.md](../../context/wasm-error-reporting.md).

Container `id` wrapper identity, lazy-cache lifetime, and the focused benchmark
are documented in
[context/wasm-container-id-cache.md](../../context/wasm-container-id-cache.md).

## Packaging Rules

- Preserve the public `loro-crdt` API names and package export paths used by
  tests and docs.
- Do not hand-edit generated package output. Regenerate with `build-dev`,
  `build-release`, or `pnpm release-wasm`.
- Package entrypoint changes must consider `bundler`, `browser`, `nodejs`,
  `web`, and `base64` outputs. See
  [context/wasm-size-optimization.md](../../context/wasm-size-optimization.md)
  for `[profile.wasm-release]`, `compact-map`, `cdylib`-only release builds,
  and `strip-dwarf`/`wasm-opt`/LLVM size optimization flags.
- Vite and Webpack can emit the `.wasm` asset from `new URL(...)`; plain esbuild
  and Rollup need either the `base64` entry or an explicit asset copy. Keep the
  bundler smoke tests aligned with these expectations.
- If package output or published behavior changes, add a changeset.

`pnpm -C crates/loro-wasm test:declarations` checks a consumer of all five
generated entrypoints with `strict: true` and `skipLibCheck: false`. It runs
as part of the package tests after building. Keep this check separate from
the tooling/test tsconfig, which skips checking dependency declarations.

`LoroDoc.toContainerTree` constructs typed nested snapshots with fixed JS helpers. See
[context/wasm-container-tree.md](../../context/wasm-container-tree.md) for identity, ownership,
range and Mirror integration contracts.

`LoroDoc.toContainerTreeJson` uses the same traversal and options but writes a single
JSON string in Rust. Reject binary and non-finite numbers instead of silently
changing them. Keep the existing object API and its TypeScript return types intact.

`toContainerTree` on attached containers recursively applies its text format.
Document `roots` filters before reading values; missing roots are omitted. List
`toContainerTreeSlice` returns coordinates and items under one state lock, never
a partial ContainerNode. Keep receiver and text-format inference in TypeScript.

Only a required `text` option can exclude the default plain format from the
return type. Optional options/text must retain plain, including explicit generic
arguments. Required root selections preserve literal keys as optional properties.

The nodejs target must load without Node's `require(esm)` support. Convert
wasm-bindgen snippets to CommonJS during the build and keep the package test's
`--no-experimental-require-module` smoke check. Other targets retain ESM snippets.

## Node document pool

Keep pooled calls synchronous. Route calls that can run user code through
`ResidentDoc._withRaw` or `Root._withHandle`. `ResidentDoc._state` is an
explicit tagged FSM (`unopened | resident | parked | freed`); complete all JS
state transitions (`_state`, `hot.delete`, `_releaseRecord`) **before** calling
`raw.free()`, guard `free()` against busy re-entry, and re-check `_state` after
`makeRoom()`/`trim()`. `disk.cjs` tracks released records in a `WeakSet` so
double-release cannot alias recycled offsets. Never park or free the document
inside a nested call. Publish a replacement record only after a complete write.
See [Node worker storage](../../context/wasm-low-memory.md#node-worker-storage).

## `toJSON` Architecture & Invariants

`src/to_json/{mod,budget,walker,js_fallback,read_cache}.rs` implements
`LoroDoc.toJSON()` and attached container `toJSON()` (`LoroMap`, `LoroList`,
`LoroMovableList`, `LoroTree`) via a single iterative walker (`walker.rs`,
`AnySink` + `AnySource`):

- **Fast JSON path (`budget.rs` + `walker.rs`)**: Pairs `BudgetedJsonSink` with
  private `LiveDocSource` to stream UTF-8 JSON into its staging buffer capped at
  `headroom / 8` before every reserve, write, escape, cold-map rehash, and
  refcount>1 map clone (`SharedMap` streams via owned `IntoIter` without a
  temporary `Vec`, and refcount>1 `LoroValue::Map` checks `check_cloned_map`
  **before** collecting). Drops `DocState` before calling `JSON.parse`.
- **Two-phase fallback lock invariant (`js_fallback.rs` + `walker.rs`)**: Never
  hold a `DocState` lock while constructing JS values or triggering re-entrant
  JS/GC work. Keep `capture_eager` and `SnapshotRoots::capture` fallible in Rust.
  Drop the state guard before converting even an error to JS. Only then use
  `JsValueSink` + `SnapshotSource` (builds JS objects iteratively from
  owned/shared snapshots and `ColdPostcard` bytes without touching `DocState`).
- **Adaptive template cache (`read_cache.rs`)**: Keeps private `PrivateLink`
  templates per handle, tracked against a lightweight `ReadCursor` (`epoch`).
  `CacheLease::checkout` bumps `generation` immediately so a reentrant read or
  `clear()` invalidates any outer in-flight lease and prevents stale clobber.
  `Links::contains` inspects only Rust maps (never calls JS under the `DocState`
  lock). `materialize` resets `cell.visiting = false` in a `finally` block and
  returns fresh mutable arrays, objects, and `Uint8Array` copies. Each container
  handle starts at one link and preserves deep-value key order throughout its
  subtree.
- **Paged snapshot reads (`paged_snapshot.rs`)**: In single-threaded WASM,
  reads/writes copy bytes under Rust locks using captured JS intrinsics only
  (never user callbacks), with `#[wasm_bindgen(catch)]` on host FFI helpers and
  bounds checks on `HostBytes::read_exact`. `importBatch` /
  `importBatchDetailed` normalize and length-snapshot all JS byte views up front
  **before** taking the document `txn` lock or opening `BatchImportGuard`.
  `fromSnapshotPaged(input, true)` detaches the caller's `ArrayBuffer` before
  decoding/validation.
- **Key enumeration order**: Independent container `toJSON()` must match
  `DocState::deep_value_of` key order without duplicating map key strings
  (`map_needs_deep_rehash` / `ColdPostcard::scan_container` single-pass
  borrowed-offset rehash).
