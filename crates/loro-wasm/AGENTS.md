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

Keep pooled calls synchronous, route user-code paths through
`ResidentDoc._withRaw` / `Root._withHandle`, never park or free inside nested
calls, and preserve the `ResidentDoc._state` FSM and `disk.cjs` release
invariants in
[Node worker storage](../../context/wasm-low-memory.md#node-worker-storage).

## `toJSON` Architecture & Invariants

`src/to_json/{mod,budget,walker,js_fallback,read_cache}.rs` implements
`LoroDoc.toJSON()` and attached container `toJSON()` via one iterative walker
(`AnySink` + `AnySource`). Full `read_cache.rs`, `paged_snapshot.rs`, and
upfront `importBatch` normalization invariants live in
[context/wasm-low-memory.md](../../context/wasm-low-memory.md):

- **Fast JSON path (`budget.rs`)**: Caps staging buffer at `headroom / 8` before
  allocations/copies and drops `DocState` before `JSON.parse`. Uncached
  single-container reads on `>= 1 MiB` stores resolve `SmallReadLimits::DEFAULT`
  (`<= READ_CACHE_MIN_CONTAINERS - 1` containers, `<= 256 KiB`) via
  `DocState::try_get_container_shallow_value_bounded` before falling back to
  whole-doc `SnapshotReader`, keeping small container `toJSON()` O(container)
  with no gap before `ReadCache` promotion.
- **Two-phase fallback (`js_fallback.rs`)**: Never hold `DocState` while
  constructing JS values or converting errors; capture fallibly in Rust first.
- **Paged reads (`paged_snapshot.rs`)**: Copy bytes under locks via captured JS
  intrinsics only (never user callbacks), and normalize batch inputs before
  taking locks.
- **Key order**: Independent container `toJSON()` matches
  `DocState::deep_value_of` order without duplicating map key strings.

## Lifecycle & FFI Boundary Invariants

- Return JS version vectors through `VersionVector::wrap`. Update exports
  resolve live wrappers and transparent proxies by identity before committing.
  Keep the constructor prototype and finalizer token on the same wrapper. See
  [WASM update exports](../../context/version-input-contract.md#wasm-update-exports).
- **Proxy/getter FFI `catch` & read-before-lock**: Never call unchecked
  `.is_array()`, `.iter()`, or `.dyn_into::<Array>()` / `.dyn_ref::<Array>()` on
  untrusted JS values (such as revoked `Proxy` objects or throwing getters). Use
  the `#[wasm_bindgen(catch)]`-backed helpers in `src/convert.rs`
  (`is_array_checked`, `js_array_len`, `js_array_get`, `expect_js_array`, and
  `for_each_js_array_item`), and finish reading all JS properties/arrays (e.g.,
  `read_undo_meta`, `normalize_js_binary_array`) before acquiring `DocState` or
  `UndoManager` locks.
- **`Weak` subscribe invariant**: `LoroDoc::subscribe` downgrades
  `root_event_sub` to `Weak` inside `doc.subscribe_root`'s callback so no strong
  `Arc` cycle forms, while `LoroDoc::drop` still drains and drops
  `self.root_event_sub.lock().unwrap().take()`.
- **`PendingCall::Rust` rule**: Internal deferred Rust work on the pending
  event queue (e.g., `UndoManager::setOnPush`) enqueues
  `PendingCall::Rust(Box::new(...))` directly rather than building a
  self-referential `Closure::once` + `Rc<RefCell<Option<Closure>>>` JS trampoline.
- **JS wrapper destroy-before-free lifecycle**: `Awareness` and `EphemeralStore`
  in `index.ts` share `ManagedPeriodicHandle<T>`. `destroy(onBeforeFree)`
  transitions state to `{ alive: false }` and clears the interval **before**
  running `onBeforeFree` and `inner.free()` (reentrancy-safe and idempotent);
  `mutate()` and periodic ticks wrap callbacks in `try`/`finally` so throwing
  listeners still arm/stop the cleanup timer; post-destroy calls fail fast with
  `"<Name> has been destroyed"`; and both classes implement `[Symbol.dispose]()`.
