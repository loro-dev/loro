# WASM Binary Size Optimization and `loro-crdt/min`

Verified against code 2026-12-07.

This note documents the structural, toolchain, and packaging changes that cut `loro-crdt` release `.wasm` size by more than 50% while preserving native `[profile.release]` (`opt-level = 3`) performance and Safari 16.0–16.3 compatibility (no WebAssembly `reference-types`).

## Baseline vs Current Release Sizes

Measured on `bundler/loro_wasm_bg.wasm` and `min/bundler/loro_wasm_bg.wasm` built by `pnpm release-wasm`:

| Build | Raw | `build.ts` Gzip | `gzip -9` | Brotli |
| --- | --- | --- | --- | --- |
| Baseline (`15e0c72e`) | 4,270.68 KB | 1,450.69 KB | — | 1,008.45 KB |
| `default` (`loro-crdt`) | 2,060.70 KB (-51.75%) | 858.14 KB (-40.85%) | 859.73 KB | 692.50 KB (-31.33%) |
| `min` (`loro-crdt/min`) | 1,744.22 KB (-59.16%) | 723.60 KB (-50.12%) | 724.56 KB | 585.26 KB (-41.96%) |

## Workspace Profiles & Cargo Feature Graph

- **`[profile.wasm-release]`** (`Cargo.toml`): inherits from `release` with `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`. Native `release` builds keep `opt-level = 3`.
- **`cdylib`-only release link** (`crates/loro-wasm/scripts/build.ts`): `release` invokes `cargo rustc --target wasm32-unknown-unknown --profile wasm-release --crate-type cdylib`, omitting the unused `rlib` artifact during release builds.
- **`crates/loro-wasm/Cargo.toml` features**:
  - `default = ["debug-hooks", "json-schema", "jsonpath"]`
  - `debug-hooks = ["dep:tracing"]` gates `src/log.rs`, `init_panic_hook`, and `ReportingAlloc` panic/OOM JS formatting helpers (`src/lib.rs`).
  - `json-schema = ["dep:serde", "dep:serde_json", "serde_json/unbounded_depth", "loro-internal/json-schema"]` gates JSON schema import/export APIs. `js_json_schema_to_loro_json_schema` (`crates/loro-wasm/src/convert.rs`) first serializes JS objects iteratively with `js_value_to_json_string` (`MAX_JS_JSON_DEPTH = 160`) before deserializing with `disable_recursion_limit()`, so `JsonSchema`/`LoroValue` apply their 128-level nesting limit rather than `serde_json`'s default 128 JSON frame cap.
  - `jsonpath = ["loro-internal/jsonpath"]` gates `JSONPath` and `subscribe_jsonpath`.
  - `min = ["loro-internal/min"]` sets `tracing/release_max_level_off`, `loro-common/min`, and `loro-kv-store/min`, stubbing `Debug` `fmt` bodies and `{:?}` error/panic payloads under `cfg(all(target_arch = "wasm32", feature = "min"))`.
- **`compact-map`** (`loro-common/compact-map`, `loro-kv-store/compact-map`, `loro-internal/compact-map`): enabled in `crates/loro-wasm/Cargo.toml` without changing native Rust data structures.

## Structural Code-Size Reductions

- **`CompactHashMap`/`CompactHashSet`, `CompactBTreeMap`/`CompactBTreeSet`, and `compact_sort`** (`crates/loro-common/src/{compact_map.rs,compact_btree.rs,compact_sort.rs}`):
  - Under `cfg(all(target_arch = "wasm32", feature = "compact-map"))`, `loro_common::FxHashMap`/`FxHashSet` alias `CompactHashMap`/`CompactHashSet` and `BTreeMap`/`BTreeSet` re-exports in `loro-internal`/`loro-common` use `CompactBTreeMap`/`CompactBTreeSet`, delegating probing, rehash, RB-tree balancing, and destruction to non-generic `RawMap`/`RawTree` cores parameterized by static `MapOps`/`TreeOps` descriptors instead of monomorphizing SwissTable/`alloc::collections::BTreeMap` across every `(K, V)` pair.
  - `RawMap::prepare_insert_slot` checks `self.cap == 0 || self.growth_left == 0` *before* probing keys so existing-key overwrites at exact hashbrown load-factor boundaries (`3, 7, 14, 28, ...`) rehash identically to `reserve(1)` and `doc.toJSON()` matches `deep_value_of` key order; `cap_for_len` enforces `MAX_CAP = 1 << (usize::BITS - 2)` and `alloc_table` validates `data_layout` before allocating `ctrl`; `RawMap::clear` updates `ctrl` to `DELETED` and decrements `len` before each element `drop` for unwind safety.
  - `CompactBTreeMap::{range, range_mut}` store both range bounds in outer-scope `MaybeUninit<&T>` slots (`raw_range_bounds`) before taking pointers; never take `*const &T` to temporary `match`-arm bindings that LLVM stack coloring can alias under `wasm-release`.
  - In `crates/loro-internal/src/version.rs`, `ImVersionVector` replaces `imbl` under `wasm32 + compact-map` with `PersistentVvMap`, a zero-generic 32-way persistent HAMT keyed by a bijective SplitMix64 `PeerID` mixer (`vv_hash`) so `clone` stays $O(1)$ and DAG/history traversal keeps $O(\log_{32} M)$ structural sharing without whole-map `Arc::make_mut` copies.
- **`generic-btree` internal-node de-monomorphization** (`crates/generic-btree/src/lib.rs`):
  - Keeps `#![forbid(unsafe_code)]`; routes structural internal-node split/merge/borrow/insert logic through `trait InternalNodeOps` (`*_dyn` helpers) and replaces `HeaplessVec` `.unwrap()` sites (which pulled `<RawChild<C> as Debug>` formatting) with `push_cap`/`insert_cap`/`from_slice_cap`/`extend_from_slice_cap` -> `btree_cap_overflow`.
  - Native hot and traversal paths (`propagate_cache_diff`, `visit_previous_caches`, `get_path`, `adjacent_same_level_in_node`, `edge_path`/`edge_leaf`, `next_sibling`, `recursive_update_cache`, `FromIterator::from_iter`, `update_inner<const MERGE: bool>`) stay direct/generic on non-`wasm32` targets so native performance is preserved while `wasm32` uses `#[inline(never)]` `*_dyn` dispatch.
- **Infallible LEB128 & block-only LZ4** (`crates/loro-common/src/lib.rs`, `crates/kv-store/src/compress.rs`):
  - `write_uleb128`, `write_sleb128`, `write_uleb128_io`, and `write_sleb128_io` replace `leb128::write` + `.unwrap()` error-formatting glue in non-test code.
  - `loro-kv-store` replaces `lz4_flex/frame` with `lz4_flex`'s block codec (`safe-encode`, `safe-decode`) plus `xxhash_rust::xxh32` frame headers/trailers (`compress.rs`), matching `lz4_flex`'s `select_block_size` (`64 KiB` / `256 KiB` / `4 MiB` blocks by input length) and moving `lz4_flex/frame` to `[dev-dependencies]`; `decompress_lz4_frames_inner` never pre-allocates from untrusted `content_size` headers.
- **Zero-`serde-wasm-bindgen` / `tracing-wasm` in `crates/loro-wasm`**:
  - JS conversion/formatting uses caught `js_sys`/`Reflect` & `inline_js` helpers (`js_array_len`, `js_array_get`, `object_entries_checked`, `map_entries_checked`, `has_own_symbols`, bounded `Vec::with_capacity`, lazy `JsonWork::ArrayNext`, preserving `undefined` object properties -> `null` in `JsonSchema`, direct JS conversion for `loro_json_schema_to_js_json_schema` / `exportJsonInIdSpan` preserving `NaN`/`Infinity` and own `__proto__` properties) in `src/convert.rs`, `src/container_tree.rs`, and `src/lib.rs`, and pure-Rust `ryu` (`small`) + safe-integer `write_json_i64` in `src/json_write.rs` (zero JS callbacks while holding `DocState` locks).
  - Under `debug-hooks` (`default`), `src/log.rs` keeps a lightweight `ConsoleSubscriber` emitting console logs plus `performance.mark`/`measure`/`clearMarks` spans without pulling `tracing-wasm` / `tracing-subscriber`.
  - Under single-threaded `wasm32` (`not(target_feature = "atomics")`), `thread_mark()` in `crates/loro-internal/src/sync.rs` returns `1` (must be non-zero because `LoroMutex::holder` reserves `0` for unlocked).

## Post-Processing, Path Remapping, & Packaging (`scripts/build.ts`, `rollup.config.mjs`)

1. **`target_features` strip before `wasm-bindgen`**: `stripReferenceTypesFeatureHint()` strips the `target_features` custom section before running `wasm-bindgen --keep-debug --weak-refs`, forcing slab handles instead of `externref` tables so Safari 16.0–16.3 stays supported (verified via `wasm-tools validate --features=-reference-types` on all 8 `.wasm` outputs).
2. **`--remap-path-prefix` ordering**: In `rustc`, the *last* matching `--remap-path-prefix` wins, so `externalRemapFlags(true)` emits broad `$CARGO_HOME` / sysroot / workspace prefixes before specific `crates/*/src` short prefixes (`/c`, `/r`, `/w`, `i`, `c`, `b`, `w`, `k`, `d`) in `min`.
3. **Variant flags (`cargoBuild`)**:
   - `default` keeps `-C debuginfo=1` and `CARGO_PROFILE_WASM_RELEASE_STRIP=none`, generates `.wasm.map` v3 sourcemaps into `crates/loro-wasm-map/`, strips DWARF with `loro-wasm-tools strip-dwarf`, and rewrites sourcemaps via `wasm-opt -ism/-osm/-osu`.
   - `min` builds with `--no-default-features --features min`, `CARGO_PROFILE_WASM_RELEASE_DEBUG=0`, `CARGO_PROFILE_WASM_RELEASE_STRIP=none` (retaining `"name"` until `wasm-opt --reorder-functions-by-name` strips it), plus LLVM size flags `--enable-merge-functions`, `--inlinehint-threshold=0`, `--inline-threshold=0`, and `--disable-tail-duplicate`.
4. **`wasm-opt` flags (`postProcessWasm`)**:
   - Runs Binaryen `version_119` (pinned directly in `.github/workflows/{rust,release_wasm}.yml`; invokes `cmd /c wasm-opt` on Windows) with `-Oz -c --always-inline-max-function-size=0 --flexible-inline-max-function-size=0 --one-caller-inline-max-function-size=0 --low-memory-unused --gufa-optimizing --reorder-locals --reorder-functions-by-name --strip-producers --enable-bulk-memory --enable-sign-ext --enable-mutable-globals --enable-nontrapping-float-to-int`.
   - Writes to `.opt` temp files, validates non-empty `.wasm`/`.wasm.map` and `sourceMappingURL` (for `default`) before atomic rename so older/no-op `wasm-opt` shims cannot silently skip optimization.
   - Do **not** enable `wasm-opt --outlining`: Binaryen v119 crashes on this module with `Fatal: popping from empty stack`.
5. **Exports & `d.ts`**: `crates/loro-wasm/package.json`, `rollup.config.mjs`, `rollup.base64.config.mjs`, and `scripts/post-rollup.ts` publish matching `./min` and `./min/{bundler,browser,nodejs,web,base64}` entrypoints, with declaration verification in `tests/declarations/consumer.ts` (`pnpm -C crates/loro-wasm test:declarations`).
