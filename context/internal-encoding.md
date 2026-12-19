# Internal Encoding Context

Verified against code 2026-12-19.

Loro has one binary blob envelope, two current binary body formats, two
recognized-but-unsupported legacy top-level modes, and a separate JSON updates
schema. The most common mistake is to treat `outdated_encode_reordered.rs` as an
obsolete file; only top-level blob modes 1 and 2 are obsolete. Several helpers in
that file are still used by current fast paths.

The [standard WASM package](wasm-low-memory.md) writes the same snapshot envelope
in parts and reads and writes unstyled text columns incrementally. The
grouping of spans and compressed blocks may differ between builds.
`fast_snapshot::LoroDoc::from_snapshot_source` validates the envelope and
imports a regular snapshot using an immutable byte source. This is a storage
choice. There is no additional encoding mode. See the
[reader and lifetime rules](wasm-low-memory.md#paged-snapshot-input).

## Two-Hop Answer

If an agent asks "how does Loro encoding work?", start here:

- [crates/loro-internal/src/encoding.rs](../crates/loro-internal/src/encoding.rs):
  `ExportMode`, `EncodeMode`, `parse_header_and_body`, `encode_with`,
  `decode_oplog_changes`, `decode_snapshot`, `decode_import_blob_meta`.
- [crates/loro-internal/src/loro.rs](../crates/loro-internal/src/loro.rs):
  `LoroDoc::import_without_emitting_input` chooses snapshot-vs-updates application behavior.
- [crates/loro-internal/src/encoding/fast_snapshot.rs](../crates/loro-internal/src/encoding/fast_snapshot.rs):
  `Snapshot`, `encode_snapshot_inner`, `decode_snapshot_inner`, `encode_updates`,
  `decode_updates`.
- [crates/loro-internal/src/encoding/shallow_snapshot.rs](../crates/loro-internal/src/encoding/shallow_snapshot.rs):
  `export_shallow_snapshot_inner`, `export_state_only_snapshot`,
  `encode_snapshot_at`.
- [crates/loro-internal/src/encoding/json_schema.rs](../crates/loro-internal/src/encoding/json_schema.rs):
  `JsonSchema`, `export_json`, `decode_changes`, `redact`.
- [docs/encoding.md](../docs/encoding.md),
  [docs/encoding-container-states.md](../docs/encoding-container-states.md),
  [docs/encoding-lz4.md](../docs/encoding-lz4.md), and
  [docs/encoding-xxhash32.md](../docs/encoding-xxhash32.md): normative current
  binary-format references, pinned to a verified code commit.

## Binary Envelope

Every binary export starts with:

- magic bytes `loro` from `encoding.rs:MAGIC_BYTES`,
- a 16-byte checksum field,
- a big-endian `u16` `EncodeMode`,
- mode-specific body bytes.

For current `FastSnapshot` and `FastUpdates` blobs, `ParsedHeaderAndBody::check_checksum`
uses `xxhash32` over bytes starting at offset 20, which includes the mode bytes
and body. Legacy modes use the older MD5 check path only for detection.

## Supported And Outdated Modes

Current modes:

- `EncodeMode::FastSnapshot = 3`: used by `ExportMode::Snapshot`,
  `ShallowSnapshot`, `StateOnly`, and `SnapshotAt`.
- `EncodeMode::FastUpdates = 4`: used by `ExportMode::Updates` and
  `UpdatesInRange`.

Recognized but unsupported top-level modes:

- `EncodeMode::OutdatedRle = 1`
- `EncodeMode::OutdatedSnapshot = 2`

`encoding.rs:decode_oplog_changes`, `encoding.rs:decode_snapshot`, and
`LoroDoc::decode_import_blob_meta` return `ImportUnsupportedEncodingMode` for
these outdated top-level modes. Do not extend them without compatibility
fixtures and a migration plan.

Important nuance: [outdated_encode_reordered.rs](../crates/loro-internal/src/encoding/outdated_encode_reordered.rs)
still contains current helpers including `import_changes_to_oplog`, `encode_op`,
`decode_op`, and `ValueRegister`.

## FastSnapshot

`LoroDoc::from_snapshot_bytes` retains shared ownership of a `bytes::Bytes`
buffer, including an owner-backed memory mapping. It avoids a full-buffer copy;
it does not avoid reading the full snapshot during import. Envelope and SSTable
block checksum verification still scan the encoded data. Container state can
remain lazily decoded, and decoding may allocate additional memory.
The borrowed `from_snapshot(&[u8])` entry point validates the envelope and mode
before copying the supported snapshot body. Do not delegate it by eagerly
copying the input into `Bytes`: malformed or unsupported input must be rejected
without an input-sized allocation.
Ownership contract: the SSTable `data` of the oplog/state stores, the shallow
root's `encoded_state_bytes`, and lazy container wrappers hold `slice_ref`s into
the caller's buffer, so the doc can keep that buffer alive for its whole
lifetime, including after compaction or deletion of the containers stored in it.
Lazy reads trust bytes verified at import, so the buffer must not change while
the doc lives (an mmapped file rewritten in place gives `SIGBUS` or wrong data).
The public docs on `loro::LoroDoc::from_snapshot_bytes` state this; keep them in
sync. `loro` re-exports `bytes` as `loro::bytes` so callers need not match the
crate version themselves. Regressions: `test_from_snapshot_bytes` in
`crates/loro/tests/loro_rust_test.rs` and the allocation-counting tests in
`crates/loro/tests/snapshot_import_allocation.rs`.

`fast_snapshot.rs:Snapshot` has three body sections:

1. `oplog_bytes`: KV-store encoded change history.
2. `state_bytes`: KV-store encoded materialized state, or the one-byte
   `EMPTY_MARK` (`E`) sentinel when a shallow snapshot omits its end-state
   overlay and retained history must be replayed. A zero-byte state section is
   an empty KV store, not `EMPTY_MARK`.
3. `shallow_root_state_bytes`: KV-store encoded shallow root state; empty for a
   non-shallow snapshot.

`decode_snapshot_inner` only initializes directly when importing into an empty
document. If a snapshot is imported into a non-empty document,
`LoroDoc::import_without_emitting_input` routes through decoded oplog changes instead. Failed
direct snapshot import must reset both state and oplog.
“Empty” here means an attached doc with no applied DAG history and snapshot-compatible
state. Parked changes alone do not rule out initialization. Acquiring empty root
handles is fine. Once an export persists them or an import restores them,
`InnerStore::can_import_snapshot` refuses to replace a nonempty KV store.
The direct state decoder requires an empty store even when the VV is empty.
Use a fresh doc for bootstrap or supply full history to merge into that store.
`LoroDoc::init_snapshot_preserving_pending_with`
takes the original parking set aside, loads both snapshot state and history, then
imports its claimed spans through the ordinary known-id, dependency, reference and
state validation paths. Each id uses its original claimant, so overlaps previously
accepted with JSON-lossy equality do not become conflicting duplicates during replay.
Only the newly unlocked suffix needs a diff; a full snapshot's untouched state stays
lazy, and snapshot-only empty roots remain visible. Shallow snapshots keep both their
root state and optional latest-state overlay (or replay the retained tail for `E`).
Pending changes whose dependencies precede the shallow root return an error and
restore the pre-import document, rather than silently disappearing or preventing the
snapshot from ever becoming applicable. Pending changes still missing valid deps
remain parked, and the returned status includes them.

The bootstrap owns a checkpoint outside the suffix import's rollback scope. On any
returned decode/replay error it resets both stores, restores original pending claims
and pre-existing empty handles, clears the diff calculator, and drops all queued
events. Shallow tail replay must not emit events internally: the enclosing import
emits them only after pending replay succeeds. In `import_batch`, the same bootstrap
runs before the suffix journal; its batch checkpoint additionally keeps the original
pending set so closing-checkout failure can undo both snapshot and unlocked changes.
Regression coverage: `crates/loro/tests/pending_snapshot.rs` (both issue reproductions,
full/shallow snapshots, replay-only/overlay shallow state, chained pending, events
re-applied to a mirror, and subsequent edit/export/replay) and the `pending_snapshot_*`
tests in `crates/loro-internal/src/tests/import_atomicity.rs` (lazy state, rollback,
corrupt snapshots, conflicting ids, pruned deps and JSON-lossy duplicate claims).

On the history-only path, `ChangeStore::decode_snapshot_for_updates` checks
that the receiver’s applied version vector covers the omitted prefix from
`BatchDecodeInfo::start_version` before merging blocks (#1040).
Bootstrap installs this prefix as `shallow_since_vv`. The root operation itself is retained.
The receiver may have concurrent edits and need not have that root operation.
If the prefix is missing, return `ImportUpdatesThatDependsOnOutdatedVersion`
before changing history or parking anything. A [batch](import-batch-atomicity.md)
defers that check until other blobs have had a chance to supply the prefix.

The same error can also mean that the **receiver** already trimmed a dependency.
`fast_snapshot::decode_oplog` identifies a shallow snapshot by its root section,
including snapshots with an empty prefix. After known operations are trimmed,
`decode_snapshot_for_updates` checks the remaining dependencies against the
receiver's shallow root in the temporary arena. Reject the entire shallow
snapshot if a new branch depends on trimmed history. Otherwise a valid branch
could apply while descendants of the rejected branch remain pending. Ordinary
updates keep their existing partial-success behavior.

Previously this path discarded the incoming start version.
`import_changes_to_oplog` checked only the receiver's shallow cut and could
not resolve the root's Lamport. `import_unknown_lamport_pending_changes`
then parked the root. The returned range identified the blocked op, while
the dependency it needed was absent from the snapshot. Independent heads
can produce an empty cut, but multiple heads sharing a prefix can also trim
history. See `crates/loro/tests/shallow_snapshot_concurrency.rs`.

The non-empty path compares byte-identical known blocks without parsing them;
unmatched incoming blocks use a temporary arena, and only checked new suffixes
are moved into the document arena. This changes no on-wire format. See
[import-peer-id-reuse.md](import-peer-id-reuse.md) for the semantic fallback and
[arena-parent-links.md](arena-parent-links.md) for converted-op parent links.

### What is checked before a snapshot becomes readable

Verified against code 2026-12-13. For #1392, checking only the checksums left
several failures for the first infallible read. Changing read signatures would
break callers. A separate checked constructor would leave existing callers
exposed. The default path checks the structures needed to dispatch those reads
and leaves the contents lazy.

- `MemKvStore::import_all` and paged import validate the table before installing
  it. Normal blocks are decoded one at a time, including offsets, key prefixes,
  ordering and agreement with the index. This adds work proportional to the
  normal blocks even when the application reads only a few keys. Validation
  does not fill the block cache. For a large single value, raw bytes and standard
  independent LZ4 frames can be checked without allocating the decoded value.
  Other frame types use the ordinary decoder.
- State stores use `check_state_entry` to parse the container ID and require
  the same type in the key and the wrapper's first byte. This protects both
  map decoding and the tree meta walk. Empty values are tombstones. The
  reserved frontiers key is metadata. This check does not decode the rest
  of a wrapper or verify its parent graph.
- `ChangeStore::import_all` compares the version vector with the frontier
  counters and checks the last retained block range for every peer. A peer
  entirely below a shallow cut has no retained block to read. The shared
  `HeaderColumnCursor::read_lengths` rejects empty changes, including the last
  one whose length is implicit. A separate guard in `AppDag::compute_vv_dfs`
  rejects an edge to an active ancestor. A pending sibling or a completed
  shared dependency is valid.
- The checks apply to tables that are consumed. Import into a nonempty doc
  can use only the history. Import success does not certify all lazy state
  payloads or change bodies. The explicit unchecked KV path is for trusted
  bytes only.

Run `cargo test -p loro --test snapshot_validation` for the seven examples,
atomic retry and batch import. `cargo test -p loro-internal --lib ensure_vv_for`
covers cycles and shared dependencies directly.

`ChangeStore::import_all` calls `validate_frontiers_and_head_summary` in
`change_store.rs`. It visits retained peer ends in SSTable key order. For
each end, `MemKvStore::get_le` seeks to the candidate block via the index.
Opening a two-ended range iterator for every peer would also read the first
block each time, even when that block contains an unrelated large value.
The header supplies the counter range. Only frontier peers need
`decode_lamport_and_timestamp_at` to read the `change_meta` timestamp column.
This leaves `mem_parsed_kv` empty and `SharedArena` untouched while returning
`(next_lamport, max_timestamp)` in `BatchDecodeInfo`.
`AppDag` (`loro_dag.rs`) caches `(head_next_lamport, head_max_timestamp)` at
the current frontiers and updates them incrementally across local transactions,
remote imports, merged commits (`ChangeStore::insert_change*` returns the
stored timestamp), and import rollbacks so subsequent `Transaction` creation
stays $O(1)$ without loading cold DAG nodes or change blocks. See
`crates/loro/tests/hot_path_regressions.rs`.

Default snapshot export does not walk the alive-container graph. It relies on a
write-time invariant: every container brought alive by an applied op or diff
gets a store entry when the reference is applied
(`DocState::ensure_containers_created_by_op` for local ops,
`DocState::ensure_containers_created_by_internal_diff` for imported/checkout
diffs — this covers empty children that have no ops of their own and therefore
no diff, plus tree `Create` meta maps). Full export is then `flush` + KV export:
byte-faithful, never decodes lazy wrappers, and never materializes state, so a
malformed payload beyond the type byte may still round-trip before the
wrapper is read. Ensured-but-empty mergeable children are
deliberately NOT materialized — the parent map's marker is their single source
of truth and `has_container` must stop resolving them when the marker is
removed (`loro_get_container_for_deleted_mergeable_children`).

Shallow snapshot export still needs the complete alive set for its
`retain_keys` filter. That set is a *retention* set (`AliveWalk::Retention` in
`state.rs`): for Tree containers it follows the meta map of every node,
including deleted ones, because a retained op can revive a node deleted before
the root with its old meta — a node dead only through a deleted ancestor can be
moved out locally, and any peer's `Move` op revives even a directly deleted node
(the handler refuses that locally; undo/`revert_to` create a new `TreeID`
instead, but the CRDT applies it). Map/list children deleted before the root
are still dropped: re-inserting creates a new container id, so no retained op
can re-attach them. When the export also ships a latest-state overlay,
`retain_created_after_root` adds every stored container whose creation id the
root version vector does not include (`!root_vv.includes_id(..)`), never by
matching the root frontiers (that kept almost every container). So "deleted
before the root" is safe to drop only for non-tree children; see
`crates/loro/tests/shallow_snapshot_deleted_containers.rs`, which also checks
checkout into the retained range against a full-history replica.

The cached-root reuse branch (a shallow doc re-exported at its own root, which
also serves `ExportMode::Snapshot` on a shallow doc) applies the same rule. The
cached keys cannot be trusted as the retention set: exporters before #1119 kept
containers deleted before the root whenever they shipped an overlay, and a
re-export was the only way to scrub them. `prune_cached_root` runs on a scratch
doc in two steps:

1. `DocState::unreached_stored_containers(root_vv)` is a cheap filter that
   returns candidate keys. It reads each stored container's parent from its
   encoded header, and it decodes only the containers that are the header
   parent of another stored container. Leaf maps, texts and tree metas are
   never decoded; a tree that parents stored metas is decoded for its node
   list. Two kinds of entries are never candidates. The first is containers
   created after the root (`!root_vv.includes_id(..)`): a root state written
   by the checkout/overlay path keeps an empty placeholder for them that
   nothing at the root references yet. The second is stored children of a
   *reached*, stored container of an unknown type: unknown states decode to
   `Null`, so no walk can list their children. An unknown id that appears
   only as a header parent, or an unreferenced unknown entry, protects
   nothing. With no candidates, the root is reused as-is. That is the case
   for roots written by current exporters with only valid, reachable
   entries. Debug builds assert that the full walk agrees when no
   unknown-type container is stored.
2. With candidates, the full `ensure_all_alive_containers` walk runs as well.
   A container counts as reached in step 1 only through its header parent, so
   a forged header makes it a candidate; the full walk then rejects the
   inconsistency with `Err` instead of dropping a container that is still
   referenced. `export_shallow_snapshot_inner` logs that `Err` and exports the
   root verbatim, as exporters before #1123 did: a root that cannot be judged
   (documents hit by the #1161 family can hold one) must still be exportable,
   and keeping everything drops nothing that is referenced. Only keys that
   both steps leave unreached are removed. The
   filter protects placeholders and unknown subtrees that the walk cannot see,
   and the walk vetoes anything it still reaches. Never drop keys on either
   step's word alone.

The overlay (>256 ops) branch still rejects unknown root keys, as before.

The result (`None` for "reuse as-is", including the verbatim fallback, or the
pruned bytes plus the removed keys) is memoized in
`GcStore::pruned_root` because the cached root never changes. Only the first
re-export of a root pays for the check. Repeated re-exports cost the same as
before the fix, legacy roots are not re-encoded every time, and import is
unaffected. `LoroDoc::fork` uses `encode_snapshot_inner_for_fork`
(`CachedShallowRoot::Verbatim`): a fork copies the cached root verbatim, so it
never runs the check or panics on an inconsistent root. Do not replace the
check with the latest state's alive set: tree metas that are dead at the latest
version but alive inside the retained range would be lost.
`legacy_*.bin` fixtures in the same test file pin both the dead-map drop and
tree-meta revival for such blobs. The forged-header and unknown-container
regressions are `cached_root_*` unit tests in `shallow_snapshot.rs`.
`crates/loro/tests/perf_shallow_reexport.rs` is the ignored release benchmark
for first and repeated re-export and import.

The pure TypeScript runtime (`loro-js`) uses the same retention rule when it
rebuilds both states in `LoroDoc.#encodeShallowSnapshot`. The root state keeps
`#retainedContainerKeys()` at the root: root containers (every mergeable
container is one, as in Rust's `existing_retention_roots`, so a child hidden by
a deleted or different-kind marker keeps its state), visible Map/List children,
and every tree node's meta, including deleted nodes. The latest state
additionally keeps containers alive at the latest version and containers whose
creation id the root version does not include. `loro-js` always rebuilds the
root state by replay instead of reusing its cached root store, so re-exporting
an older blob at the same root also prunes it (the #1123 case). Tests are in
`loro-js/tests/shallow-snapshot-deleted-containers.test.ts`.

Two import-side pieces support revived tree nodes. `TreeOpGroup::record_shallow_root_state`
seeds the tree diff cache with deleted nodes as well (directly deleted as
`Delete`, their descendants as `Create` under their real parent); with only
alive nodes, reviving a node lost its root-time subtree and checkout could not
retreat later moves of its children. `DocState::register_meta_parents_of_created_tree_nodes`
registers the tree as the parent of each (re)created node's meta before a diff
batch is sorted by depth, so blobs from pre-fix exporters (root state without
the revived meta) no longer panic with "Parent is not registered" or drop the
meta's diff as a dangling container.

The alive walk in `DocState::ensure_all_alive_containers`
registers root keys, reads snapshot-backed values ephemerally (via
`try_get_value_ephemeral`, which never caches the decoded value or retains a
probe-only wrapper), and only inserts a wrapper when an alive container has no
KV entry. Do not replace this with `InnerStore::load_all` or cache every
decoded value: documents with many small/deleted containers retain that memory
for the rest of the WASM instance. The walk may retain only the resulting set
of arena indices, capped at an estimated 4 MiB, reused while both the state
frontiers and the existing retention-root list are unchanged (an empty
top-level root does not advance the CRDT version), bypassed during a
transaction. The walk reads an uncached container's encoded parent and value
through one temporary wrapper, checks the parent header against the reachable
edge (or a mergeable ID's intrinsic edge), and returns an export error on
conflicting external state. Decompressed SSTable blocks are bounded separately
by the kv-store's byte-weighted block cache (`BLOCK_CACHE_MAX_BYTES` in
`sstable.rs`).

`Snapshot::encoded_len` is available after the three section `Bytes` values are
created. The default exporter uses it to reserve the final envelope once; keep
the checksum offset and the `EMPTY_MARK` length in that calculation aligned with
`_encode_snapshot`.

## FastUpdates

`FastUpdates` is a sequence of LEB128 length-prefixed change blocks.
`fast_snapshot.rs:decode_updates` rejects invalid block lengths, length
overflow, and truncated block payloads, then sorts decoded changes by lamport.
`encoding.rs:apply_decoded_changes_to_oplog` imports changes, separates pending
changes, applies newly-unlocked pending changes, and rejects dependencies before
a shallow root.

### Legacy empty text marks

Verified against code 2026-12-13.

The binary and JSON readers share `InnerListOp::check_positions`. For #1370,
`list_op::StyleOp::has_replayable_range` also accepts equal positions after
the start of the text with exactly the flags the affected writers emitted
(`0x80` plus either or both expansion bits, or neither). The old position
lookup used the character at `offset - 1` and advanced past it, so a collapsed
range always had a positive position. Bounds checks, checked length addition
and `StyleEnd` pairing still apply.

This recognizes a stored shape. An update can precede its dependencies or
arrive with only one anchor. Decoding cannot infer the user's original
selection from the receiving document. Keep both anchors, including on
[checkout](richtext-insert-positions.md#reading-legacy-empty-marks). Re-export
preserves the history, so older readers that reject it still need to upgrade.

### Local updates and small blocks

`Transaction::_commit` asks `ChangeStore::insert_change_with_local_update`
for the update bytes when there is a local-update subscriber. The store
encodes a small unsplit change at insertion time. For merged commits it
encodes the incoming ops with the inherited timestamp and previous self ID.
A deletion that coalesces across the boundary uses the stored slice because
merging can change its direction. Debug assertions compare the bytes to an
export of the stored slice. Split changes and rollback-managed history use
normal range export. `emit_post_commit` still tests for subscribers after
observer callbacks and can export the range if an observer registered a new
subscriber. Callbacks run after the commit locks are released.

Both paths use the same block columns, envelope and checksum. Registers for
blocks of one change with up to eight ops begin inline and switch to indexed
lookup if they grow. Byte-only exports skip the cached `ChangesBlockHeader`.
`local_update_encoding.rs` checks the wire bytes against the exact range
and imports updates into a replica.

A one-op change with no foreign dependencies or Tree positions writes its
singleton column runs into the final update buffer. In `block_encode.rs`,
`write_single_row` only takes fixed-count integer fields small enough for
a one-byte row length. Peer tables, keys, messages and values have variable
lengths. `encode_single_update_block` reserves the minimum block prefix width
from those payloads and widens it if metadata crosses a ULEB128 boundary.
The debug path compares the bytes against the general block encoder, including
the length prefix. Both paths use the same op/value registration, postcard
wire layout and checksum.

A FastUpdates decoder reuses the first nonempty block's change vector and
sorts only if two or more changes are present. For in-memory and streaming batches, the
sort-key pass validates all update bodies in a temporary arena and keeps
only the change count and mode. Checksum verification and history application
still occur at each blob's turn. See
[import-batch-atomicity.md](import-batch-atomicity.md).

For many-peer histories, a lookup at counter zero can use the exact key
in memory and in KV. No earlier block of that peer can cover zero, so a range
that includes counter zero also skips the predecessor lookup. Canonical
ordered frontiers reserve their map from the decoded peer count. Duplicate
or unordered input uses the existing deduplication. Postcard already
provides the decoded entry count to the version-vector map decoder.

### Change-header allocation and malformed columns (#1262)

Verified against code 2026-11-12. In
`oplog/change_store/block_meta_encode.rs::decode_changes_header`, the peer table
must fit its bytes before allocation. The `n_changes - 1` explicit length
varints bound every change-sized allocation. Each external dependency count is
less than the peer-table size (the block's own peer has a separate boolean),
and the total uses `checked_add`. The dependency counters use delta-of-delta:
after the first value each needs at least one bit, so the remaining header
bytes also bound the total before either dependency vector is allocated. A
peer-count bound alone would still permit quadratic RLE expansion.

`decode_delta_of_delta` reads this existing wire format with checked bit reads,
checked signed arithmetic, output conversion, and a count/byte bound. It is
used for dependency counters, Lamports and timestamps; the upstream decoder's
unchecked reads can panic on truncated prefixes. Trailing header bytes return
a decoding error rather than a debug assertion. In `block_encode.rs::decode_block`,
the count must agree with the cached header and fit the raw header before
allocating changes or decoding metadata columns.

Batch metadata still uses `decode_import_blob_meta(_, false)` for sorting.
Checksum verification is not an allocation bound: public-seed checksums can be
recomputed. These decoder checks apply before the checksum-free metadata path
can reserve memory from hostile counts, without changing batch partial-success
semantics or hashing every blob twice. See
`crates/loro/tests/import_header_allocation.rs`: six issue reproduction paths
run in child processes with a 1 MiB single-allocation cap, then check unchanged
history/state, continued editing and a later valid import. Module tests cover
single-change hostile dependency lengths, RLE-amplified totals, cached-header
count mismatch, all delta prefix widths, truncation and arithmetic overflow.

### Rejecting dependencies trimmed by a shallow root

`AppDag::try_import_deps_before_shallow_root` checks each dependency id against
`shallow_since_vv` **before** resolving its frontier. The root's own deps have
no retained DAG nodes, but `try_frontiers_to_vv` deliberately resolves that exact
frontier to the shallow VV for re-export. A retained root in a mixed frontier
must not hide another peer's trimmed dep. Retained root + missing future peer
is still allowed to park (the #974 cross-peer boundary case).

Pending replay uses the same id check in `remote_change_apply_state`, after
checking whether the change is already applied. For a partially covered change,
classify and resolve the trimmed suffix's predecessor. Lamport resolution in
`apply_change_from_remote` uses the fallible DAG API rather than unwrapping.
An obsolete parked change is removed and the unlocking import reports
`ImportUpdatesThatDependsOnOutdatedVersion`; valid progress is kept under the
existing partial-success contract. Pending identity claims remain reserved,
so dropping an obsolete pending slot does not allow its op ids to be reused.

Public snapshot bootstrap replays parked changes after decoding the snapshot and
rolls back to the pre-import pending state if a shallow cut trimmed their deps;
internal unit tests also reconstruct parked-before-cut state directly to defend
`try_apply_pending` independently of bootstrap rollback.
The no-state-apply path must retain arena allocations on the obsolete-pending
error: newly parked ops still reference them. Batch rollback continues to use
its slot journal and keeps container indices, as described in
[import-batch-atomicity.md](import-batch-atomicity.md) and
[failed-import-arena-indices.md](failed-import-arena-indices.md).

Regressions: `crates/loro/tests/shallow_import_trimmed_deps.rs` (public imports,
JSON, batches, detached docs, future deps, post-error writes and roundtrips), and
`pending_changes.rs::shallow_cut_tests` (legacy pending replay and parked text
arena retention). Cases are adapted from community PR #1083 for issue #1068.

### Persisting remote pending updates

Normal snapshot/update exports cover applied history and exclude remote changes
parked in `OpLog::pending_changes` for missing causal dependencies.
`LoroDoc::export_pending_updates` (JS `exportPendingUpdates`) exports those
operations as an optional sidecar. Restore the ordinary snapshot first, then
pass the sidecar to normal `import`; missing dependencies must still arrive
before the operations apply. Prevent document mutations/imports while capturing
the pair: the two export calls are not an atomic snapshot. Persist/replace the
snapshot and sidecar consistently as one checkpoint, atomically or as one
versioned generation. `None`/`undefined` in the new checkpoint records absence
and must clear any old sidecar rather than skipping its write. An export error
is not an empty result. This API does not define or advance a transport cursor,
prove that the document is synced, or fetch/invent predecessors that were never
received from a remote peer. Ordinary snapshot export still commits local edits;
the pending export itself does not.
A sidecar preserves the ordinary import rules of its target. It does not restore
history trimmed by a shallow root: updates based before that root are rejected
with `ImportUpdatesThatDependsOnOutdatedVersion`, while missing post-root
predecessors can remain pending and later unlock normally.

`encoding.rs::export_pending_updates` uses the existing `FastUpdates = 4`
envelope with singleton change blocks, not a temporary `ChangeStore`: pending
history can have holes and cannot satisfy the store's continuity contract.
`PendingChange` (`oplog/pending_changes.rs`) retains the Lamport supplied by the
input alongside its cached byte estimate even though the local DAG cannot yet
resolve it. Export preserves that value (adjusted by a
slice offset); it does not invent a Lamport or fill missing history. Import
resolves Lamport values through the existing import path. When the deps of a
pending change arrive, its Lamport comes from the deps only. The supplied value
is ignored. An unrepresentable input Lamport range returns an encode error.

`PendingChanges::export_changes` sorts by operation ID and removes already
applied prefixes and duplicate overlaps, independently of the missing-dependency
slots. Slicing retains cross-peer dependencies plus the immediate own-peer
predecessor: normal `Change::slice` assumes an applied causal prefix and would
discard the original dependencies. The exporter only reads the oplog lock; it
does not enter `with_barrier`, commit local edits, consume pending, emit events,
or advance the applied version/frontiers. Rust public regressions are in
`crates/loro/tests/pending_updates.rs`; real WASM regressions are in
`crates/loro-wasm/tests/pending_updates.test.ts`.

The pure TS runtime implements the same sidecar API in
`loro-js/src/runtime/document.ts`. Its remote `#pendingHistory` is separate from
the uncommitted local `#pending` transaction. Deferred snapshot index
materialization must preserve `#pendingHistory`: the staged, applied-only history
has no pending entries to copy back. Pending export normalizes overlapping spans
per peer and preserves cross-peer dependencies when slicing.
Its pending-only encoder compacts each record's referenced key indices, including
nested Map values, instead of copying a shared input block's complete key table
once per change. Named keys are registered by the existing codec. Opaque future
operations retain their original table because their index semantics are unknown;
that conservative path can retain unused keys. Ordinary update export is unchanged.

`loro.rs:isolated_scalar_root_batch` is a conservative import optimization for
a causally closed batch of brand-new peers whose operations are scalar Map
writes on top-level root names absent from old history and current state. It is
checked against the decoded changes *before* they are applied to the oplog,
while the store still holds only old history: every batch peer must be absent
from the current vv and contiguously covered from counter 0, every dependency
must point inside the batch, and every op must be a scalar Map write on a root
Map (no container values, no mergeable markers). After apply, the candidate is
kept only if the vv delta equals exactly the batch spans (pending changes may
have been unlocked). The fast path then calculates the state diff from the
empty version to that batch, avoiding replay of an unrelated large history.
`ChangeStore::old_history_may_touch_root_names` answers the "absent from old
history" part with a size-capped set of every root name in the store, built
once by scanning encoded block container arenas (no op parsing, no
parsed-change cache fill) and updated incrementally on each inserted change.
Because the set is only ever conservative, a rollback needs no invalidation —
stale names just force the general diff path. Decode failures or exceeding the
name-byte cap permanently disable the optimization for that store.

The general diff path may choose a replay base older than the current state
(the latest single-head critical version, Eg-walker §3.5) so list-like trackers
have enough position context. When that happens,
`DiffCalculator::calc_diff_internal` still walks the common causal history, but
routes it only to containers that have operations in the version-vector
difference between `before` and `after`. Do not treat every container seen since
the conservative base as changed: the List/Text/MovableList safety fallback can
otherwise replay the full history once per unchanged container.

The replay-base walk expands both explicit change dependencies and the implicit previous
counter of the same peer. A change from an existing peer can therefore produce
two paths: an explicit relay dependency and an implicit same-peer predecessor.
The relay may already contain that predecessor. In that case the second path can
reach the end of the queue without meeting the other side even though it is not
concurrent.

To distinguish those cases, `_find_meet_and_mode` carries the dependency
tip where each path split. When a path remains unmatched, it checks only that tip
against the ancestors of the candidate common frontiers. A covered tip is a
redundant route and does not lower the replay base; an uncovered tip is a real
concurrent branch and keeps the conservative fallback. This is a targeted DAG
reachability check with visited-node and Lamport pruning. Do not replace it with
a complete version-vector containment check for every new peer range: that work
scales with both the update's peer count and the size of the current version
vector, and it duplicates the causal decision the walk is already making.

For a large snapshot regression check, first build the Node package, then run:

```sh
pnpm -C crates/loro-wasm test:snapshot-memory -- /path/to/input.procloud 100
```

The budget argument is in MiB. Use `95` when the requirement is a strict
100,000,000-byte ceiling; 95 MiB is about 99.6 MB.

The gate keeps the `toJSON()` result alive through update import and snapshot
export. It measures the memory directly attributable to this API round: input
snapshot/update buffers, the WASM linear-memory high-water mark, the returned
snapshot `Uint8Array`, retained JS heap growth, and unique binary backing stores
reachable from the retained JSON value. It reports process RSS separately; RSS
also includes the Node/V8 runtime and executable/code pages.

## Shallow, State-Only, And SnapshotAt

All three use `FastSnapshot` mode; there is no on-wire subtype field:

- `ShallowSnapshot` retains history since a calculated shallow start frontier.
- `StateOnly` is a shallow snapshot with minimal history at the target version.
- `SnapshotAt` exports full history up to target frontiers plus state at that
  version, but only from a non-shallow source document; a shallow source
  currently returns `NotImplemented`.

`SnapshotAt` MUST retain the encoded state of normal containers whose creating
operation belongs to the exported version, including deleted descendants.
Historical checkout reverses operations on those containers; an alive-only
filter can leave their operation history present while their materialized state
is absent. `prepare_snapshot_container_state` owns construction of the filtered
state copy. It combines `alive_indices_to_bytes` with
`retain_containers_at_version`, which extends the alive set from encoded KV
keys and checks creation IDs against the target version vector. It excludes normal
containers created after the target, without decoding their state. Root and
mergeable-container retention follows the existing alive walk. Shallow and
state-only exports keep their history-boundary filtering and redaction rules.
The public `snapshot_at_test` regressions exercise historical diffs, removed
list/text descendants, later-created containers, and detached-source restoration.
All recoverable errors after the temporary checkout MUST reach source
restoration. The saved attachment mode MUST be restored explicitly, including
a source detached at its current head.

For `ShallowSnapshot`, the root is the latest single-head *critical version*
(`latest_single_head_critical_version`, spec lemma L11) of the requested
frontier together with the latest version, because every op from the root up
to the latest version is retained and each one must be causally before or
after the root, never concurrent with it (loro-dev/loro#1095). The meet of
the requested heads is not enough: a branch merged later that
forked below the requested version is concurrent with it. `StateOnly` retains
history only up to its target, so it uses the target on both sides.
`crates/loro/tests/shallow_root_critical.rs` checks the property op by op.
Phase 1 multi-head shallow snapshot support (2026-12-19):
- **Import**: `ChangeStore::import_all`, `AppDag::set_version_by_fast_snapshot_import`,
  `OpLog::validate_multi_head_shallow_tail`, and `decode_snapshot_inner` accept
  valid shallow snapshots whose `START_FRONTIERS_KEY` (`sf`) contains multiple
  concurrent op IDs (a multi-head critical version), while preserving single-head,
  empty-root, and legacy snapshot compatibility. Every root head is validated
  against `start_vv`, continuous block reachability, `node.cnt == id.counter`,
  `node.len == 1` when `f.len() > 1`, and all root-head deps lying strictly inside
  `start_vv`; for multi-head roots only (`f.len() > 1`), `validate_multi_head_shallow_tail`
  additionally checks every retained post-root entry change header (spec L12) so
  non-critical tails (including crossing changes whose union covers the root) are
  rejected atomically without scanning single-head snapshots. Mismatched root-state
  frontiers or missing root-state bytes on a shallow oplog are also rejected.
  `AppDag::shallow_root_frontiers_deps` is `Option<Frontiers>` (`Some` only for
  single-head roots, `None` for multi-head roots). `AppDag::try_frontiers_to_vv`
  returns `Ok(None)` for proper subsets of a trimmed multi-head root instead of
  fabricating a VV containing other peers' trimmed prefixes, while full-root and
  post-root versions resolve normally. `AppDag::try_import_deps_before_shallow_root`
  plus pending-change replay require imported deps to cover
  `shallow_since_vv ∪ shallow_since_frontiers` so ops concurrent with any root
  head are rejected. `OpLog::iter_from_replay_base_causally` clamps against the
  full shallow root VV (`try_frontiers_to_vv(shallow_since_frontiers)`), covering
  independent counter-0 multi-head roots where `shallow_since_vv` has all zero
  counters.
- **Export (Phase 1 guard)**: All formal exports (`ExportMode::Snapshot`,
  `ShallowSnapshot`, `StateOnly`, segmented WASM snapshots) remain single-head or
  empty (`allow_multi_head_clamp = false`). On an already-imported multi-head
  shallow doc, `ExportMode::Snapshot` always re-exports from the document's own
  `shallow_since_frontiers()` (still multi-head) and therefore returns
  `LoroEncodeError::from(LoroError::NotImplemented("exporting shallow snapshot with multi-head root"))`
  even after later single-head versions exist; only `ExportMode::ShallowSnapshot`
  or `ExportMode::StateOnly` targeting an available single-head critical version
  at or above the multi-head root can succeed with a single-head root, and
  otherwise they return the same `NotImplemented` error instead of emitting a
  multi-head blob that older clients panic on or silently losing history.
  In-process `LoroDoc::fork()` (`CachedShallowRoot::Verbatim`) and
  `check_state_diff_calc_consistency_slow` construct internal in-memory
  `Snapshot`s without writing external wire bytes. Multi-head root selection and
  encoding exist only in `#[cfg(test)]` helpers (`shallow_snapshot.rs`) and
  regressions/differential fuzzing in
  `crates/loro-internal/src/tests/multi_head_shallow_snapshot.rs`.

Because the root state is materialized by a checkout, it is only as correct as
the checkout's winner metadata (lamport/peer), not just its values: see
"Winner metadata, not just values" in
[crates/loro-internal/docs/diff_calc.md](../crates/loro-internal/docs/diff_calc.md). The
root is then moved past a rich-text StyleStart when necessary and clamped to
an existing shallow root. The root state carries `fr`; a later state overlay
does not. Import loads the root first and then either overlays the later state
or replays retained changes when the state section is `E`. Unknown handling is
path-dependent: rebuilding a root, or reusing a cached root to build an
overlay, rejects unknown root-state containers that survive retention
filtering; the cached-root replay-only `E` fast path skips that check. Containers introduced after the
root are not checked again and can survive either in retained operations (`E`)
or as raw/lazy overlay state bytes.

When the source doc is not shallow, its state is already at the latest
version, and at least `MIN_RETAINED_OPS_FOR_FORWARD_ROOT_STATE` (65536; 16 in
unit tests) ops are retained since the root, `export_shallow_snapshot_inner`
builds the root state by replaying pre-root history forward into a temporary
doc (`export_fast_updates_in_range` pre-encoded under the oplog lock, then
imported), not by checking the live doc out backwards: a reverse checkout
makes the richtext/list diff calculators rebuild a full CRDT tracker from
empty per touched container (the `should_rebuild` path in
`RichtextDiffCalculator::calculate_diff`), which dominated shallow export cost
(~20x slower than forward replay on container-heavy docs). Below the retained-ops
threshold the checkout path is used instead: it ties in time around ~8k
retained ops and peaks at ~4x less memory, which matters for lazily imported
docs (exporting right after import must not materialize the whole state).
The fast path pays for re-encoding and replaying the ENTIRE pre-root history,
so the prefix is also gated: `pre_root_ops <= 16 * ops_num`
(`MAX_PRE_ROOT_TO_RETAINED_OPS_RATIO`; measured crossover — fast wins at
ratio 9, loses at 19), `pre_root_ops <= 1_000_000`
(`MAX_PRE_ROOT_OPS_FOR_FORWARD_REPLAY`), and a decoded-byte cap on the prefix
(`MAX_PRE_ROOT_BYTES_FOR_FORWARD_REPLAY`, 32 MiB) because op counts miss value
sizes — a Map write is one atom regardless of how large its Binary/String
value is. The byte leg runs BEFORE encoding: `estimate_ops_content_bytes`
walks op payloads by reference (arena slices are never copied), recursing into
nested `LoroValue::List`/`Map` and counting everything the block encoder
copies: map and style keys, style values, fractional indexes, root container
names, unknown-op OwnedValue payloads (including MarkStart keys and
MarkStart/ListSet values), and commit messages, with a budget-aware early
exit past the cap, while
`export_fast_updates_in_range` slice-copies values into a fresh store — so the
cap must be checked before any prefix bytes are copied.
A huge unrelated prefix with a large tail must stay on the checkout path —
see the `shallow_export_scalar_prefix` and `shallow_export_byte_prefix`
benches.
The replay doc mirrors the live store's root container entries via
`DocState::existing_retention_roots` (a root-only key scan — never
`iter_all_container_ids`, which calls `load_all`) so accessed-but-op-less root
containers still ship, and it receives a copy of the live doc's
`deleted_root_containers` config so roots deleted before the root are dropped
at flush instead of being resurrected as empty entries (roots deleted after
the root keep their at-root content because flush only drops entries whose
value is empty). Detached or already-shallow sources keep the old checkout
path (the reuse branch handles cached roots; a shallow source's trimmed
history cannot be forward-replayed). The forward path never moves the live
doc, so no state restore is needed.

Pre-shallow frontier safety lives in `loro.rs`: `checkout`, `diff`, and
`revert_to` must return `SwitchToVersionBeforeShallowRoot` instead of traversing
history before the shallow root.

Operation-span queries also require both endpoints to include the shallow root,
including equal endpoints. `DagUtils::try_find_path` validates endpoints before
walking. The retained span walk can still reach a pruned predecessor while its
minimum-span bound requires descent: that predecessor is shared by both validated
versions, so `_walk_to_meet` stops that edge and updates its queue counts. Missing
dependencies outside the stored shallow cut remain errors. The public regressions
are in `crates/loro/tests/shallow_span_queries.rs`.

Merge semantics of a shallow replica meeting concurrent full-history peers
(which updates apply, pend, or are rejected, and why a never-synced peer can
never merge): [docs/shallow-snapshot-concurrency.md](../docs/shallow-snapshot-concurrency.md)
with tests in `crates/loro/tests/shallow_snapshot_concurrency.rs`.

## JSON Updates

`json_schema.rs` is not wrapped in the binary `loro` envelope. Its
`JsonSchema` carries:

- `schema_version = 1`,
- `start_version`,
- optional peer compression table,
- JSON changes and ops, with `LoroValue::Container` encoded as `🦜:cid:...` and
  `LoroValue::Binary` (including mergeable container markers and nested binary
  values) encoded as canonical RFC 4648 Base64 `🦜:binary:<base64>` so JSON
  update round-trips preserve `Binary` for subsequent exact binary imports.
  `ToJson` / `LoroValue::Serialize` outside `JsonSchema` still writes byte lists.

Malformed JSON schema should return `Err` without partial import. Look at
[crates/loro-internal/src/tests/import_atomicity.rs](../crates/loro-internal/src/tests/import_atomicity.rs)
when changing JSON import validation or rollback behavior.

## Signed DeltaInt bounds

Verified against code 2026-11-06. `value.rs::ValueReader::read_i32` uses the
existing signed i64 LEB128 parser, then checks conversion to i32. Its only
production caller is `Value::decode` for `ValueKind::DeltaInt`; the matching
writer starts from an i32. Out-of-range signed values return the existing
`DecodeDataCorruptionError` instead of wrapping. In-range values, including
nonminimal encodings accepted by that parser, retain their decoded value and
byte consumption. Primitive parser errors keep the same corruption mapping;
the range check does not rewind the reader. The two `delta_int_decoding_*`
module tests cover literal oversized values, both bounds, nonminimal zero and
minus one, and a truncated varint. `read_usize`, raw-tree counters and other
integer fields are separate paths and are unchanged by this fix.

## Run-length columns in change blocks

Verified against code 2026-11-26. `serde_columnar` run-length columns
(`Rle`, `DeltaRle`, `BoolRle`) let a few bytes declare a run of up to
`MAX_RLE_COUNT` (10^9) rows. `serde_columnar::from_bytes` expands every column
of a table in full before zipping them (and the zip silently drops the rows of
the longer columns), so decoding a table from untrusted bytes this way
allocates in proportion to the declared runs, not to the input.
loro-dev/loro#1349: a 195-byte update grew a 1 GiB `Vec` of delete start ids,
and a 207-byte update a 16 GiB position arena.

Which columns in an `EncodedBlock` (`block_encode.rs`) are columnar:

- `ops` (`EncodedOps`) and `delete_start_ids` (`EncodedDeleteStartIds`) are
  read lazily with `serde_columnar::iter_from_bytes`, so only rows the op loop
  consumes are decoded.
- `positions` (`PositionArena`, `encoding/arena.rs`) is decoded by
  `PositionArena::decode_columns`, which walks both columns of the generated
  `IterablePositionDelta` in lockstep. Each `rest` row is a length-prefixed
  byte string and takes at least one byte, so the row count is bounded by the
  input length. The columns must end together. Snapshot tree state
  (`tree_state.rs`) uses the same decoder through `PositionArena::decode`.
- `cids` is **not** columnar despite `ContainerArena`'s derive: it is encoded
  with `serde_columnar::to_vec(&Vec<EncodedContainer>)`, which serializes rows
  through serde's `Vec` impl (a length, then four fields per row). Its row
  count is bounded by the bytes, and serde caps the preallocation.

When adding a columnar table to an import path, decode it lazily or walk its
columns like `decode_columns`; do not call `serde_columnar::from_bytes` on it.
`try_parse_to_positions` is still quadratic in the worst case: each position
may copy a long prefix of the previous one. Snapshot container states
(`EncodedTree`, `EncodedListIds`, `EncodedText`) still decode eagerly.
Tests: `cargo test -p loro --test crafted_update_allocation` and
`cargo test -p loro-internal --lib encoding::arena`.

## Op lengths must match their content

Verified against code 2026-11-18. A change block gives each op a `len` column,
and `block_encode.rs::decode_block` advances the op counter by it. The op's
content is decoded separately (`decode_op`), so the two can disagree in a
damaged block whose checksum still matches. A text insert of 11 characters
with `len` 4 overlapped the next op's counters and panicked in the diff
calculator. With `len` 3 it was imported, and the doc could not export a
readable copy of itself (loro-dev/loro#1293). `decode_block` now requires
`content.atom_len() == len` for every op. A list insert whose values are
patched in after the block's value buffer is filled is checked after the
patch. `visit_text_insert_block` (the known-history reader) already had the
text check. Test: `cargo test -p loro --test import_text_insert_length`.

## Decoded size is bounded by the declared ranges

Verified against code 2026-12-13. The op and delete-id columns of a change
block are run-length encoded, so a few bytes can declare many entries.
`decode_block` reads both lazily and requires that every op has `len >= 1` and
that the ops cover each change's counter range exactly: an op may not run past
the end of its change, and the last op of the block must end at the block's
counter end. So the ops decoded from a block never outnumber its counter range.
`visit_text_insert_block` refuses zero-length ops too. In `loro-kv-store`,
`NormalBlock::decode_slice` caps output at `MAX_NORMAL_BLOCK_DECODED_LEN` (196,607 bytes),
the largest block its own checks accept. A large-value block holds one value of
any size, so it has no such limit. The counter range itself can still be large
(up to `i32::MAX`); a decode budget for imports would bound that. Tests:
`cargo test -p loro-internal --lib block_encode::test`
and `cargo test -p loro-kv-store block::tests`.

## Validation Shortcuts

- Binary malformed input or rollback: `cargo test -p loro-internal import_atomicity`
- Truncated fast updates: `cargo test -p loro-internal decode_updates_rejects_truncated_block`
- Pre-shallow checkout/diff/revert behavior:
  `cargo test -p loro --test issue issue_928` and
  `cargo test -p loro --test contracts shallow`
- Snapshot retention that might involve mergeable containers:
  `cargo test -p loro-internal --test mergeable_container`
- Shared behavior: root `pnpm test`

## Common Misconceptions

- "Outdated modes are still supported because `LoroDoc::import_without_emitting_input` branches on
  them." They are detected, then route to decode paths that return unsupported.
- "`outdated_encode_reordered.rs` is dead." It is legacy-named but still contains
  active op/value helpers.
- "Snapshot import always initializes state directly." Only empty docs can reset
  from snapshot; non-empty imports use oplog-change application.
