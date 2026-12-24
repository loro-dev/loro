# Encoding Guidelines

This module owns Loro import/export formats. Read
[../../../../context/internal-encoding.md](../../../../context/internal-encoding.md)
for the verified map of supported modes, outdated modes, shallow snapshots, JSON
schema, and validation entry points.

## Local Entry Points

- [Adaptive snapshots and paged storage](../../../../context/wasm-low-memory.md)
  documents immutable paged input, segmented WASM output (`trait SnapshotOutput`
  encoding state before oplog), and streaming text columns.
- `counter_snapshot.rs`: writes counter precision metadata only to a private
  snapshot copy of the history KV store, never into live state.
- `state/richtext_state.rs`: both `decode_plain` and `decode_snapshot_fast`
  share `validate_text_span_bounds` so untrusted text spans cannot overflow
  counter/lamport delta columns.
- `../encoding.rs`: `ExportMode`, `EncodeMode`, 22-byte `loro` header, checksum
  validation, top-level dispatch, and `decode_import_blob_meta`.
- `fast_snapshot.rs`: current `FastSnapshot` and `FastUpdates` body layouts.
- `shallow_snapshot.rs`: `ShallowSnapshot`, `StateOnly`, and `SnapshotAt`.
  Phase 1 supports importing multi-head critical-version shallow snapshots while
  keeping all formal exports single-head or empty (re-exporting an imported
  multi-head shallow doc without a single-head critical root at/above it returns
  `Err`; in-process `fork()` copies the cached root verbatim). Multi-head root
  selection/encoding is `#[cfg(test)]`-only.
  Shallow exports null dead rich-text style values before the state KV is
  exported; read
  [../../../../context/shallow-snapshot-style-redaction.md](../../../../context/shallow-snapshot-style-redaction.md)
  before changing that pass or the surrounding branch structure.
- `json_schema.rs`: JSON updates, peer compression, validation, import/export,
  and redaction.
- `outdated_encode_reordered.rs`: legacy-named op/value columnar helpers still
  used by current fast paths; do not confuse this with unsupported top-level
  outdated blob modes.
- `value.rs`, `value_register.rs`, `arena.rs`: op/value encoding support.

## Rules

- Current binary modes are `FastSnapshot = 3` and `FastUpdates = 4`.
- Top-level `OutdatedRle = 1` and `OutdatedSnapshot = 2` are compatibility
  detections, not formats to extend.
- Malformed bytes or JSON schema should return `Err`, not partially import.
- Do not decode `serde_columnar` tables from untrusted bytes with
  `serde_columnar::from_bytes`: run-length columns expand before they are
  checked. See "Run-length columns in change blocks" in
  [../../../../context/internal-encoding.md](../../../../context/internal-encoding.md).
- Snapshot import/export must preserve rollback and attached/detached state
  invariants.
- Unknown container types must block shallow/state snapshot export rather than
  producing a blob that cannot be decoded correctly.
  [Unknown type tags](../../../../context/unknown-containers.md#which-type-tags-survive-a-snapshot)
  covers the seven-bit snapshot key limit and the full type on ordinary snapshots.

## Validation

- `cargo test -p loro-internal import_atomicity`
- `cargo test -p loro-internal decode_updates_rejects_truncated_block`
- `cargo test -p loro-internal --test mergeable_container` when snapshot changes
  can affect mergeable child retention.
- Root `pnpm test` for shared import/export semantic changes.
