---
"loro-crdt": minor
---

Shrink `loro-crdt` WASM binary size by more than 50% and add slim `loro-crdt/min` package entrypoints (`loro-crdt/min`, `/min/bundler`, `/min/browser`, `/min/nodejs`, `/min/web`, `/min/base64`).

- Configure `[profile.wasm-release]` (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`), `cargo rustc --crate-type cdylib`, `wasm-opt -Oz` pass tuning, and DWARF stripping in release builds while preserving `loro-crdt-map` v3 source maps on the default variant.
- Reduce generic code bloat across `generic-btree`, `loro-common` (`CompactHashMap`/`CompactBTreeMap`/`compact_sort`, inline LEB128 writers), `loro-kv-store` (block-only LZ4 + `xxh32` frame codec), and `loro-wasm` (removing `serde-wasm-bindgen` / `tracing-wasm` / `flt2dec` in favor of `ryu` `small` + direct JS conversions, lightweight `ConsoleSubscriber`, and `JSON` helpers).
- Add `loro-crdt/min` (`min` Cargo feature) omitting optional `jsonpath`, `json-schema`, and `debug-hooks` runtime features while preserving full CRDT operations, binary import/export, checkout, fork, diff, undo/redo, ephemeral/awareness stores, and JSON/container-tree reads (`Raw` 1,744.22 KB / `Gzip` 723.60 KB / `gzip -9` 724.56 KB).
