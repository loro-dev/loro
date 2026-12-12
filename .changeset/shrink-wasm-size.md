---
"loro-crdt": minor
---

Shrink `loro-crdt` WASM binary size by nearly 50% while preserving the full public API and `loro-crdt-map` v3 source maps (`bundler/loro_wasm_bg.wasm`: `Raw` 4,270.68 KB -> 2,189.19 KB `-48.74%`, `Gzip` 1,450.69 KB -> 897.88 KB `-38.11%`, `gzip -9` 895.78 KB, `Brotli` 1,008.45 KB -> 719.76 KB `-28.63%`).

- Configure `[profile.wasm-release]` (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`), `cargo rustc --crate-type cdylib`, `wasm-opt -Oz` pass tuning, and DWARF stripping in release builds while preserving `loro-crdt-map` v3 source maps and Safari 16.0–16.3 compatibility (no WebAssembly `reference-types`).
- Reduce generic code bloat across `generic-btree`, `loro-common` (`CompactHashMap`/`CompactBTreeMap`/`compact_sort`, inline LEB128 writers), `loro-kv-store` (block-only LZ4 + `xxh32` frame codec), `loro-internal` (persistent HAMT `PersistentVvMap` for `ImVersionVector` under `wasm32 + compact-map`), and `loro-wasm` (removing `serde-wasm-bindgen` / `tracing-wasm` / `flt2dec` in favor of `ryu` `small` + direct JS conversions, lightweight `ConsoleSubscriber`, and caught `JSON` helpers).
