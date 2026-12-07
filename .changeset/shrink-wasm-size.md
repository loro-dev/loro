---
"loro-crdt": minor
---

Shrink `loro-crdt` WASM binary size by more than 50% while preserving the full public API and `loro-crdt-map` v3 source maps (`bundler/loro_wasm_bg.wasm`: `Raw` 4,270.68 KB -> 2,062.02 KB `-51.72%`, `Gzip` 1,450.69 KB -> 858.81 KB `-40.80%`, `gzip -9` 856.11 KB, `Brotli` 1,008.45 KB -> 692.18 KB `-31.36%`).

- Configure `[profile.wasm-release]` (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`), `cargo rustc --crate-type cdylib`, `wasm-opt -Oz` pass tuning, and DWARF stripping in release builds while preserving `loro-crdt-map` v3 source maps and Safari 16.0–16.3 compatibility (no WebAssembly `reference-types`).
- Reduce generic code bloat across `generic-btree`, `loro-common` (`CompactHashMap`/`CompactBTreeMap`/`compact_sort`, inline LEB128 writers), `loro-kv-store` (block-only LZ4 + `xxh32` frame codec), `loro-internal` (persistent HAMT `PersistentVvMap` for `ImVersionVector` under `wasm32 + compact-map`), and `loro-wasm` (removing `serde-wasm-bindgen` / `tracing-wasm` / `flt2dec` in favor of `ryu` `small` + direct JS conversions, lightweight `ConsoleSubscriber`, and caught `JSON` helpers).
