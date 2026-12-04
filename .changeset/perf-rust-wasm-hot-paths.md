---
"loro-crdt": minor
---

Eliminate algorithmic and FFI performance cliffs across the Rust CRDT core and WASM bindings:

- Replace O(N²) pending-update dependency scans, reversed-delete checkout walks, repeated rich-text style-mark overlays (`StyleRangeMap` Level A + Level B), linear list/tree diff calculation, and `direct_import` op scanning with O(log N) / O(N log N) structures.
- Speed up undo grouping/remote composition, JSONPath evaluation (single-lock evaluation, query caching, root-query hoisting, zero-interning map lookups), and re-enable direct imports after all subscribers unsubscribe.
- Optimize WASM hot paths: bulk `Uint8Array` memcpy, single-pass UTF-8 JSON streaming + `JSON.parse` for `toJSON()`, single-call node construction for `LoroTree.toArray()`, `Rc`/`Arc`-backed observers and JS-gated `callPendingEvents()`, zero-leak `LoroDoc.subscribe` unsubscribe cleanup, and fast paths for single-char `LoroText.insert`, `mark`/`unmark`, and `toJsonWithReplacer`.
