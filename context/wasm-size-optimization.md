# WASM Binary Size Optimization

Verified against code 2026-12-07.

This note documents the structural, toolchain, and packaging changes that cut `loro-crdt` release `.wasm` size by more than 50% while preserving the full public API, `loro-crdt-map` v3 source maps, native `[profile.release]` (`opt-level = 3`) performance, and Safari 16.0–16.3 compatibility (no WebAssembly `reference-types`).

## Baseline vs Current Release Size

Measured on `bundler/loro_wasm_bg.wasm` built by `pnpm release-wasm`:

| Build | Raw | `build.ts` Gzip | `gzip -9` | `build.ts` Brotli |
| --- | --- | --- | --- | --- |
| Baseline (`15e0c72e`) | 4,270.68 KB | 1,450.69 KB | — | 1,008.45 KB |
| Current (`loro-crdt`) | 2,062.02 KB (-51.72%) | 858.81 KB (-40.80%) | 856.11 KB | 692.18 KB (-31.36%) |

A separate `loro-crdt/min` entrypoint split was evaluated and intentionally omitted: `default` already cuts raw `.wasm` size in half without removing `jsonpath`, `json-schema`, debug/panic hooks, or external sourcemaps, and adding an `11 MB` `min/` artifact tree only saved `134.5 KB` Gzip (`107.2 KB` Brotli) at the cost of dual entrypoints and ~150 `#[cfg]` branches. Extra `RUSTFLAGS` LLVM passes (`--enable-merge-functions`, `--inlinehint-threshold=0`, `--inline-threshold=0`, `--disable-tail-duplicate`) were also A/B/C tested against `default` (`-C debuginfo=1`, LTO fat, `wasm-opt -Oz`): `--enable-merge-functions` saved `0 B`, and disabling LLVM inlining + tail duplication saved only `6.67 KB` `build.ts` Gzip (`25.38 KB` Raw), so `crates/loro-wasm/scripts/build.ts` stays free of fragile non-standard `-C llvm-args` flags.

## Workspace Profiles & Feature Configuration

- **`[profile.wasm-release]`** (`Cargo.toml`): inherits from `release` with `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`. Native `release` builds keep `opt-level = 3`.
- **`cdylib`-only release link** (`crates/loro-wasm/scripts/build.ts`): `release` invokes `cargo rustc --target wasm32-unknown-unknown --profile wasm-release --crate-type cdylib`, omitting the unused `rlib` artifact during release builds.
- **`compact-map`** (`loro-common/compact-map`, `loro-kv-store/compact-map`, `loro-internal/compact-map`): enabled in `crates/loro-wasm/Cargo.toml` without changing native Rust data structures.

## Structural Code-Size Reductions

- **`CompactHashMap`/`CompactHashSet`, `CompactBTreeMap`/`CompactBTreeSet`, and `compact_sort`** (`crates/loro-common/src/{compact_map.rs,compact_btree.rs,compact_sort.rs}`):
  - Under `cfg(all(target_arch = "wasm32", feature = "compact-map"))`, `loro_common::FxHashMap`/`FxHashSet` alias `CompactHashMap`/`CompactHashSet` and `BTreeMap`/`BTreeSet` re-exports in `loro-internal`/`loro-common` use `CompactBTreeMap`/`CompactBTreeSet`, delegating probing, rehash, RB-tree balancing, and destruction to non-generic `RawMap`/`RawTree` cores parameterized by static `MapOps`/`TreeOps` descriptors instead of monomorphizing SwissTable/`alloc::collections::BTreeMap` across every `(K, V)` pair.
  - `RawMap::prepare_insert_slot` checks `self.cap == 0 || self.growth_left == 0` *before* probing keys so existing-key overwrites at exact hashbrown load-factor boundaries (`3, 7, 14, 28, ...`) rehash identically to `reserve(1)` and `doc.toJSON()` matches `deep_value_of` key order; on 32-bit targets (`target_pointer_width = "32"`), `h2_32` mixes `(hash >> 25) ^ (hash >> 57)` because `rustc_hash::FxHasher` populates only the low 32 bits (`hash >> 57 == 0`); `cap_for_len` enforces `MAX_CAP = 1 << (usize::BITS - 2)` and `alloc_table` validates `data_layout` before allocating `ctrl`; `RawMap::clear` updates `ctrl` to `DELETED` and decrements `len` before each element `drop` for unwind safety.
  - `CompactBTreeMap::{range, range_mut}` store both range bounds in outer-scope `MaybeUninit<&T>` slots (`raw_range_bounds`) before taking pointers; never take `*const &T` to temporary `match`-arm bindings that LLVM stack coloring can alias under `wasm-release`.
  - In `crates/loro-internal/src/version.rs`, `ImVersionVector` replaces `imbl` under `wasm32 + compact-map` with `PersistentVvMap`, a zero-generic 32-way persistent HAMT keyed by a bijective SplitMix64 `PeerID` mixer (`vv_hash`) so `clone` stays $O(1)$ and DAG/history traversal keeps $O(\log_{32} M)$ structural sharing without whole-map `Arc::make_mut` copies.
- **`generic-btree` internal-node de-monomorphization** (`crates/generic-btree/src/lib.rs`):
  - Keeps `#![forbid(unsafe_code)]`; routes structural internal-node split/merge/borrow/insert logic through `trait InternalNodeOps` (`*_dyn` helpers) and replaces `HeaplessVec` `.unwrap()` sites (which pulled `<RawChild<C> as Debug>` formatting) with `push_cap`/`insert_cap`/`from_slice_cap`/`extend_from_slice_cap` -> `btree_cap_overflow`.
  - Native hot and traversal paths (`propagate_cache_diff`, `visit_previous_caches`, `get_path`, `adjacent_same_level_in_node`, `edge_path`/`edge_leaf`, `next_sibling`, `recursive_update_cache`, `FromIterator::from_iter`, `update_inner<const MERGE: bool>`) stay direct/generic on non-`wasm32` targets so native performance is preserved while `wasm32` uses `#[inline(never)]` `*_dyn` dispatch.
- **Infallible LEB128 & block-only LZ4** (`crates/loro-common/src/lib.rs`, `crates/kv-store/src/compress.rs`):
  - `write_uleb128`, `write_sleb128`, `write_uleb128_io`, and `write_sleb128_io` replace `leb128::write` + `.unwrap()` error-formatting glue in non-test code.
  - `loro-kv-store` replaces `lz4_flex/frame` with `lz4_flex`'s block codec (`safe-encode`, `safe-decode`) plus `xxhash_rust::xxh32` frame headers/trailers (`compress.rs`), matching `lz4_flex`'s `select_block_size` (`64 KiB` / `256 KiB` / `1 MiB` / `4 MiB` blocks by input length) and moving `lz4_flex/frame` to `[dev-dependencies]`; `decompress_lz4_frames_inner` never pre-allocates from untrusted `content_size` headers.
- **Zero-`serde-wasm-bindgen` / `tracing-wasm` in `crates/loro-wasm`**:
  - JS conversion/formatting uses caught `js_sys`/`Reflect` & `inline_js` helpers (`js_array_len`, `js_array_get`, `object_entries_checked`, `map_entries_checked`, `has_own_symbols`, bounded `Vec::with_capacity`, lazy `JsonWork::ArrayNext`, preserving `undefined` object properties -> `null` in `JsonSchema`, direct JS conversion for `loro_json_schema_to_js_json_schema` / `exportJsonInIdSpan` / `getOpsInChange` enforcing JS safe-integer range via `i64_to_safe_js_number` and `BigInt` parity for `usize`/`isize` fields while preserving `NaN`/`Infinity` and own `__proto__` properties) in `src/convert.rs`, `src/container_tree.rs`, and `src/lib.rs`, and pure-Rust `ryu` (`small`) + safe-integer `write_json_i64` in `src/json_write.rs` (zero JS callbacks while holding `DocState` locks).
  - `js_json_schema_to_loro_json_schema` (`crates/loro-wasm/src/convert.rs`) first serializes JS objects iteratively with `js_value_to_json_string` (`MAX_JS_JSON_DEPTH = 160`, normalizing JS `-0` to `"0"` for integer fields) before deserializing with `disable_recursion_limit()` (`serde_json/unbounded_depth`), so `JsonSchema`/`LoroValue` apply their 128-level nesting limit rather than `serde_json`'s default 128 JSON frame cap.
  - `src/log.rs` keeps a lightweight `ConsoleSubscriber` emitting console logs plus ref-counted `performance.mark`/`measure`/`clearMarks` spans without pulling `tracing-wasm` / `tracing-subscriber`.
  - Under single-threaded `wasm32` (`not(target_feature = "atomics")`), `thread_mark()` in `crates/loro-internal/src/sync.rs` returns `1` (must be non-zero because `LoroMutex::holder` reserves `0` for unlocked).
  - `crates/loro-common/src/error.rs` skips `std::backtrace::Backtrace::capture()` on `target_arch = "wasm32"`.

## Post-Processing, Path Remapping, & Packaging (`scripts/build.ts`, `rollup.config.mjs`)

1. **`target_features` strip before `wasm-bindgen`**: `stripReferenceTypesFeatureHint()` strips the `target_features` custom section before running `wasm-bindgen --keep-debug --weak-refs`, forcing slab handles instead of `externref` tables so Safari 16.0–16.3 stays supported (verified via `wasm-tools validate --features=-reference-types` on all 4 `.wasm` outputs).
2. **`--remap-path-prefix` ordering**: `externalRemapFlags()` remaps `$CARGO_HOME` -> `/cargo` and sysroot -> `/rust` outside workspace roots while preserving workspace source paths for `embed-wasm-sourcemap.mjs` (`--workspace-root`).
3. **Source maps & stripping (`cargoBuild`, `postProcessWasm`)**: Release builds enable `-C debuginfo=1` and `CARGO_PROFILE_WASM_RELEASE_STRIP=none`, generate `.wasm.map` v3 sourcemaps into `crates/loro-wasm-map/`, strip DWARF with `loro-wasm-tools strip-dwarf`, and rewrite sourcemaps via `wasm-opt -ism/-osm/-osu`.
4. **`wasm-opt` flags (`postProcessWasm`)**:
   - Runs Binaryen `version_119` (pinned directly in `.github/workflows/{rust,release_wasm}.yml`; invokes `cmd /c wasm-opt` on Windows) with `-Oz -c --always-inline-max-function-size=0 --flexible-inline-max-function-size=0 --one-caller-inline-max-function-size=0 --low-memory-unused --gufa-optimizing --reorder-locals --reorder-functions-by-name --strip-producers --enable-bulk-memory --enable-sign-ext --enable-mutable-globals --enable-nontrapping-float-to-int`.
   - Writes to `.opt` temp files, validates non-empty `.wasm`/`.wasm.map` and `sourceMappingURL` before atomic rename so older/no-op `wasm-opt` shims cannot silently skip optimization.
   - Do **not** enable `wasm-opt --outlining`: Binaryen v119 crashes on this module with `Fatal: popping from empty stack`.
