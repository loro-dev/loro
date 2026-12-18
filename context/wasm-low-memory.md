# Adaptive WASM storage and reads

Verified against code 2026-12-18.

## Default behavior

All adaptive storage, compact text, cold history streaming, and segmented
snapshot paths are built in unconditionally. The Rust `loro-internal` and
`loro-kv-store` crates accept the legacy `low-memory` feature for manifest
compatibility. Runtime selection
(`HistoryPackPolicy`, `ReadCache` policy, and `target_arch = "wasm32"` paged JS
buffers) keeps native and WASM builds unified. The Node document pool and
transferring ownership of an input buffer remain opt-in.

`crates/loro-wasm/scripts/build.ts` also accepts `LORO_WASM_MAX_PAGES`
for release builds. For a targeted test, use `1525` for 99,942,400 bytes
(1,525 × 65,536). The maximum in the module's memory section enforces
this ceiling even during a synchronous call. Test the required workload
against that binary. The full package tests include fixtures that need
larger heaps. Keep the linker limit unset for those tests and ordinary use.
An allocation failure at the linker limit can trap and invalidate the
instance. For recoverable application limits see [memory budgets](memory-budget.md).

`globalMemoryStats().wasmLinearMemoryBytes` measures the current linear
memory. Once grown, the memory of an instance keeps its pages even if the
allocator can reuse them. A terminal reading therefore also records the
peak for a single continuously used instance. `peakAllocatedHeapBytes` is
the allocator's peak live allocation count in bytes. JS handles, returned
buffers, the JS heap, compiled code and file system cache have separate
lifetimes. Measure process RSS separately, including input loading.

Watch the lifetime of subscriptions. In `loro-wasm/src/lib.rs`,
`subscribe_local_updates` stores the JS listener in an `Observer`. If that
listener captures the document, the WASM reference can keep the JS wrapper
alive, preventing its finalizer from releasing the native document. Dropping
the returned unsubscribe function leaves the listener registered. Call the
function at teardown and release owned handles explicitly. With a pool,
`close()` also disconnects the active subscriptions. Releasing live allocations
makes space reusable inside WASM without shrinking the linear memory.

## Paged snapshot input

In single-threaded WASM, `LoroDoc.fromSnapshot` sends
inputs of 4 MiB or more through `paged_snapshot.rs` before wasm-bindgen
can copy the entire blob into WASM. Smaller inputs retain the contiguous
path. The ordinary JS API still converts plain byte arrays and other
numeric typed arrays before checking the threshold. The explicit
`fromSnapshotPaged(input)` requires a Uint8Array and opts in for any size.
Both paged paths copy input
bytes into a private JS buffer so the caller may reuse its array.
`fromSnapshotPaged(input, true)` explicitly takes an entire transferable
buffer. This requires `ArrayBuffer.prototype.transferToFixedLength`. The
old views are detached before validation. Use this only if every view is
disposable. Never transfer a pooled Node buffer or the WASM heap.

- `SnapshotSource` and `SnapshotSlice` in `crates/kv-store` require stable,
  immutable bytes and infallible in-range reads. The WASM source keeps the
  buffer private, captures intrinsic accessors for bounded copies, marks host
  FFI helpers `#[wasm_bindgen(catch)]`, and bounds-checks `HostBytes::read_exact`.
  KV reads can run inside locks. No callbacks, dynamically looked-up methods
  on the input or escaping views of linear memory are allowed there.
  `LoroDoc::import`, `importBatch`, and `importBatchDetailed` likewise normalize
  and length-snapshot all JS byte views (`Uint8Array`, `ArrayBuffer`, sparse
  holes, etc.) up front via `snapshotNormalizeView` (`new U8(input)`) **before**
  taking the `txn` lock or opening `BatchImportGuard`.
- `encoding/fast_snapshot.rs::from_snapshot_source` checks the envelope
  and section ranges. `SsTable::from_snapshot_slice` checks the index
  and every block checksum. It checks block structure and state type tags
  before installing a table (see [snapshot validation](internal-encoding.md#what-is-checked-before-a-snapshot-becomes-readable)).
  Adjacent blocks share a 256 KiB window. Larger blocks stream their checksum
  through that space. A large raw value needs only its first byte after that
  pass. A compressed block larger than the window also needs its encoded
  bytes temporarily for frame validation.
  Opening still reads the full input. Version-vector validation uses a
  temporary one-pass block cache. It visits peer ends in key order so peers
  sharing a normal block reuse the same read. An indexed `get_le` lookup
  avoids reopening the first block for every peer. The native
  `paged_open_` tests in `encoding.rs` count source calls and bytes with
  no contiguous view, including a 3 MiB first value. Obtaining a timestamp
  from a large head change must not pin the decoded block in the regular
  document or shared cache. A paged document starts with a 512 KiB local
  block cache. A shared parent cache or an explicit budget can override
  this starting size. A large value or a history operation
  that needs many blocks can require much more space than that buffer.
- The paged path targets full snapshots with state and history. Shallow
  snapshots and snapshots missing the current state may need contiguous
  data or replay. `doc.import` can also take a full buffer into WASM. Use
  the constructor for the baseline and import subsequent updates normally.
- `ChangeStore::change_num` counts in-memory blocks then walks the remaining
  encoded headers. An in-memory block takes precedence over its stored
  version. Counting still costs a scan and can decode an entire KV block.
- `MemKvStore::export_segments` combines fresh chunks with ranges of
  unchanged blocks. Existing snapshots stay immutable. The WASM export
  assembles a normal, independently owned JS snapshot with history and
  checksum. The input and output buffers can coexist during that call.
- When a `SnapshotSource` supplies a writer, `MemKvStore::flush_paged`
  and `install_paged` replace edited blocks and the index. Unchanged
  ranges still reference their original bytes. `SnapshotSlice::persist`
  flattens those ranges, so replacing the table does not retain a chain
  of earlier indexes. Old readers keep their own slices alive. A small
  range can still retain a larger underlying buffer. The WASM writer
  copies the new immutable chunks to JS under the same rules as a read.
  Even a small edit updates the backing index on segmented export, allowing
  subsequent saves to reuse the result. Only a locally completed builder that
  stripped tombstones (`!include_none`) can pass `SmallBlocks::VerifiedLive` to
  `SsTable::from_parts`. Any external table passes `SmallBlocks::Unverified`.
  A dirty block covering a range entirely past `external_vv` also avoids a
  preceding-block scan in full history. Partial spans and shallow stores keep
  validating KV.
- `compress::large_external_value` handles a single independent LZ4 frame
  with a 2–4 MiB payload in one workspace. It validates the frame before
  decoding, checks every overlap with unread input and falls back to the
  ordinary decoder when the layout is unsuitable. On export, the builder
  separates large values so the encoder can use a fresh output buffer as
  scratch for a single block. The frame and checksum formats are unchanged.

## Document and container reads

`to_json_js_value` chooses the template cache, lazy snapshot, budgeted JSON
stream or eager snapshot for both kinds of attached reads via a single iterative
walker (`to_json/walker.rs`, `AnySink` + `AnySource`). `SnapshotRoots`
keeps a document's sorted roots distinct from an independent container.
Both `capture_eager` and `SnapshotRoots::capture` return Rust errors so the
state lock is released before any JS error conversion or materialization.
`to_json/read_cache.rs` keeps private `PrivateLink` templates per handle keyed
against a lightweight `ReadCursor` (`epoch`); `CacheLease::checkout` bumps
`generation` immediately so reentrant reads or `clear()` invalidate any outer
in-flight lease, `Links::contains` inspects only Rust maps (never calling JS
under the `DocState` lock), and `materialize` resets `cell.visiting = false` in
a `finally` block. `SnapshotRead::Incremental` (`OverlayEntry::AlreadyRendered`
+ `SyncState::DirtyStamped`) and `InnerStore::snapshot_for_large_read`
(`iter_pages_mut_preserve_stats`, preserving `StorePage::cached_state_bytes`)
keep read-only snapshots from invalidating cached memory stats.
`TextStorage` (`Loader` / `Packed` / `Rich`) stays encapsulated inside
`state::RichtextState` so plain text never accidentally unpacks `Packed -> Rich`
(`Page::cursor` stays on UTF-8 boundaries; on `wasm32` `len_event` is UTF-16
while `len_unicode` and `len_entity` are Unicode scalars).

`InnerStore::snapshot_for_large_read` clones a private KV view, snapshots
unflushed wrappers and gives the view a 1 MiB block cache. A single-value
block is consumed directly. Whole-document reads stay on this path even
with more than 8,192 unflushed wrappers. An uncached single-container read
first tries the bounded small-container path (`SmallReadLimits::DEFAULT`:
`<= READ_CACHE_MIN_CONTAINERS - 1` = 127 containers and `<= 256 KiB`, resolved
via `SmallReadLimits::resolve` only when `DocState::is_large_snapshot_read()`
is true so small docs never regress from `JSON.parse` to the JS object builder)
through `budget::try_to_json_string` and, for binary/non-finite values,
`js_fallback::try_materialize`, using `DocState::try_get_container_shallow_value_bounded`
and the document's existing warm block cache so reading small containers in a
`>= 1 MiB` document stays O(container) instead of scanning all resident pages,
copying unrelated dirty overlays, or cloning KV (loro-dev/loro#1434). Read-only
handler queries (`BasicHandler::with_state` / `MaybeDetached::with_attached_state`)
borrow `&State` via `get_or_create_imm` so reads such as `TreeHandler::get_nodes_under`
do not mark clean flushed containers dirty. Larger single-container subtrees
(`>= READ_CACHE_MIN_CONTAINERS` containers or `> 256 KiB`) fall through to
`SnapshotRead::Container` (which pre-checks whether dirty wrappers exceed 8,192
before materializing any overlay values, and uses `KvStore::get_bounded` so
oversized cold single-value blocks are rejected without decoding twice or
polluting the warm block cache) and automatically qualify for `ReadCache` once
`>= READ_CACHE_MIN_CONTAINERS` containers are visited. `budget::fast_path_byte_cap`
reads the O(1) allocator and linear-memory counters directly instead of calling
`global_memory_stats()`, and `InnerStore::get_container` preserves
`StorePage::cached_state_bytes` when a container is already materialized. State
access ends before `JsValueSink` calls JS.
Reentrant edits from JS see a live document while this read continues on its
original snapshot. `ContainerWrapper` can borrow the leading postcard text for
the duration of the visit. Avoid registering every cold descendant in the arena
on a full read.

Automatic caching is per WASM wrapper. Each uncached JSON path counts
containers already visited by that view. A read of at least 128 containers
qualifies the next read for a template cache if the store also meets the
size threshold below. A tiny child of a large graph can stay on the normal
reader. `ReadCache::use_cache` checks live WASM allocations before reading
and retaining templates. At the lower of 64 MiB and the global high
watermark, the next read clears that handle's automatic cache. This does
not measure JS heap pressure or evict caches on idle handles.
`setJsonCacheEnabled(false)` disables caching on that handle. Passing
`true` skips the read-count and pressure tests. In
`to_json/read_cache.rs`, templates refer to child containers through
private links. Each public call materializes a new mutable graph, including
a new copy of each byte array. A previous result never becomes a template.
The cache becomes eligible when either the encoded state store or the
resident container state is estimated at 256 KiB or more. A document built
only from updates may have no encoded state yet. The dirty wrappers
already hold its values, so the reader can use them without committing
or exporting. Small documents and stores without a usable read revision
can fall back to the normal reader.

Refresh new, changed and removed overrides and every key written since the
previous read. `ContainerWrapper::get_state_mut` invalidates its read stamp
before returning a mutable borrow, including within an uncommitted edit.
`SnapshotRead::Incremental` skips a shallow copy only for a matching
stamp with an existing link and an unchanged KV revision. Its predicate
only consults Rust data. It must never call JS while holding a state lock.
The walker borrows decoded maps directly from the immutable overlay.
A deep read still needs a private copy when a full hash table with child
containers must grow to reproduce the original key order.

A flush can remove an override before the next read. `ReadRevision` tracks
keys, never values, and exposes a lightweight `ReadCursor` (`generation` +
`position`). Rotate the window on a read after at least 512 writes and retain
only a `ReadCursor` (never a cloned `ReadRevision`) in `ReadCache` and
`SpanContainers`. A single sweep of cold state can write up to 16,384 keys
before forcing a rebuild. A gap, store replacement, oversized key or counter
overflow also invalidates reuse.
The link index groups normal IDs by peer and type, with sorted counters
for large groups and a map for later additions. During every 64th copy,
or after 25% growth (512–8,192 new links), mark the links visited by the
copy and release unreachable templates. A later checkout can rediscover
these children. Keep all copies independent even during such a sweep.

Each attached map, list, movable list and tree wrapper tracks its own reads.
Detached reads still use their regular conversion. A new wrapper starts
in automatic mode, even when created from an existing handle. An
enabled container uses the same incremental reader as a document but
starts at one private link. `CellWalk` keeps deep-value key order for every
descendant. A document uses document key order instead. Do not share
templates between readers. During a sweep, mark the starting link as
well as its children. Losing the root link would invalidate reuse.

The cache is checked out via an RAII `CacheLease` that bumps `generation`
immediately on checkout. Reentrant reads or `clear()` therefore invalidate any
outer in-flight lease so an outer call cannot clobber fresher data or reinstall
cleared templates. `doc.reclaimMemory()` clears the document's own cache.
Disable or free independently retained container handles to release their
templates. There is no registry of live handles.

Caching trades first-read work and retained JS memory for cheaper repeated
reads. Both the encoded input and the templates stay live while the document
is active. Clear the cache on idle views. If the UI needs one turn, read
that container directly. In a separate diagnostic process, compare heap
usage with zero, one and several results kept alive. Keep explicit GC out
of latency measurements.

## Plain text

`TextHandler::update` compares the equal UTF-8 prefix,
then the equal suffix of the remainder, before allocating Unicode scalar
and Myers scratch vectors. `text_update::changed_region` rounds the two
cuts back to complete scalars. Offsets passed to the diff remain relative
to the middle and the edit cursor starts at the prefix's **scalar** count.
A pure insert or delete needs no diff vectors. Computing the old string
still costs space proportional to the whole text. A replacement with no
common prefix or suffix can still be expensive. The line diff is unchanged.

- `state/richtext_state.rs` uses `TextStorage::Packed` for unstyled text.
  `container/richtext/packed.rs` stores multiple runs and their UTF-8 text
  together in B-tree leaves. Each run keeps a counter, a length and an
  index into a per-text table of (peer, Lamport offset) pairs. The offset
  uses wrapping arithmetic to round-trip the full ID. Run merging requires
  both a common source and contiguous counters.
- UTF-8, Unicode and UTF-16 lengths are cached per page and in the B-tree.
  Positions inside a scalar round down for conversion. Edit APIs validate
  boundaries separately. Keep `Page::cursor` on a scalar boundary when
  editing or splitting. `TextHandler::iter` snapshots text and run ends
  before callbacks so a reentrant edit cannot alter the iteration.
- `try_apply_packed` registers all sources before changing the text. Styles
  or an exhausted source table use the ordinary rich-text state.
  `TextStorage::get_mut` materializes it using the original IDs. That
  conversion, a large checkout, a large transaction or retained undo steps
  can exceed the footprint of a plain text editing session.
- In the fast snapshot, `encode_snapshot_fast` writes the UTF-8 pages
  and four DeltaRle columns. `decode_plain` reads columns together and
  checks their row lengths, ID ranges and coverage against the decoded
  string. A mark or style table requires the regular decoder. Keep the
  existing wire layout and the checks on untrusted data.

## Live editing and export

- `SharedArena::convert_txn_op` uses an owning slice for each local text
  insertion. `StrArena::alloc_op` rotates the append buffer between
  transactions with a 128 KiB target. Outstanding events, history and
  undo steps can keep an earlier allocation alive. One large transaction
  can exceed the target. Imported history and older decoders still follow
  their own allocation paths.
- `txn.rs` keeps `EventHint` compact (`<= 24` bytes on both 64-bit and `wasm32`)
  by boxing rare/heavy variants (`Mark`, `SetList`, `Move`, `Map`, `Tree`,
  `TreeRevive`, `InsertText.styles`), eliminating the need for a separate
  `pending_hints` wrapper. A listener can attach during pre-commit, so retain
  positions and lengths until the decision to record events is final.
- `OpLog::import_local_change` delegates local packing and cold streaming
  decisions to `HistoryPackPolicy` (auto-packing enabled by default on `wasm32`
  and whenever a paged snapshot or `history_writer` is attached). It compacts
  parsed history on crossing each 65,536-counter boundary. Every 1,048,576
  counters it also asks the KV backend to compress recent writes via
  `MemKvStore::seal_buffer(Option<SnapshotWriter>)`. A scalar map assignment
  consumes just one counter. String and binary values of 4 KiB or more fill
  their history block and trigger both operations each time their cumulative
  size crosses a 4 MiB boundary. If a transaction exceeds both that window and
  the preceding cumulative large map payload, defer packing so a first large
  commit keeps sharing its values with live state. Repeated overwrites still
  trigger packing. Pack only after inserting the change, once the DAG is stable.
  In single-threaded WASM, `LoroDoc::from_inner` gives the log a writer even if
  the document started without a snapshot. After a large local map payload
  crosses the window, `seal_buffer(Some(writer))` merges existing tables and the
  memtable into a first paged table.
  Subsequent seals replace only edited blocks. This also bounds the
  number of large values a merge iterator has to decode at once.
  For in-memory tables without a writer, sealing leaves old tables
  alone. At 32 tables, writes stay in the memtable until an explicit
  flush or export. Normal flush compacts to at most six tables. Keep the
  rollback and pending-transaction guards around both operations.
- For a writable paged snapshot, `OpLog::pack_imported_bytes` also packs
  after 512 KiB of direct import inputs that advanced the version. Grow
  this window to 2 MiB while tracked live allocations are below 16 MiB.
  Untracked builds keep the smaller window. Wait for
  the rollback scope to close. Keep the last history block per peer and
  the active indexes. If decoded state exceeds twice the larger of 512 KiB
  and twice the last input size, move cold containers toward that target
  and flush to the paged store. This avoids repeatedly encoding a single
  large value immediately after receiving it. This is a heuristic for
  bursts of updates, separate from configured budgets and batch imports.
- A concurrent import may need to find every container touched in the
  old branch. `ChangeStore::collect_cold_span` validates persisted blocks
  one at a time and leaves the unpersisted suffix to the regular iterator.
  Reverse spans, shallow history and unversioned stores keep the normal
  path. `SpanContainers` retains one validated span per peer, capped at
  1,024 peers and 131,072 container IDs. Invalidate a peer if a rewritten
  block could touch its span, including a block starting before it. Drop
  the projections on a revision gap, rollback, retirement or reclamation.
  A new DAG header lookup also releases the underlying cold block.
- For a forward import with concurrent map edits, see
  [the bounded history lookup](../crates/loro-internal/docs/diff_calc.md#register-only-concurrency).
  `DiffCalculator::resolve_recent_map_imports` compares incoming winners
  with a suffix of the old history, even when a deleted root has lost
  its in-memory metadata. Checkout and shallow snapshots still use the
  full index. When the need for the full index is known before replay,
  collect only keys. A wide Lamport window can also force a fallback
  after the incoming candidates have been collected. Validate every peer's
  range before removing any candidate. One result applies to all importing
  maps and expires at the end of the diff.
- `MapHistoryCache::resolve_winners` groups reads across all affected
  maps, including the full-index fallback during import. It sorts changed
  winners by peer and Lamport time and fills their original delta tables.
  The temporary list stores only map slots and history entry references.
  Each entry names its key in the immutable index. Drop the reader for each
  peer before the next peer.
  Sorting each map separately would still decode the same blocks repeatedly
  for interleaved writes to many small maps.
- `ContainerHistoryCache` builds the map, movable-list and tree indexes
  with `ChangeStore::visit_all_changes_cold`. It shares `visit_history_blocks`
  with change counting. This scan merges cached and persisted entries in
  ID order, favoring resident changes. The callback runs under the external
  KV and inner locks and must never reenter the store. Temporary bodies do not
  prove that all arena registrations will survive rollback. Keep the
  global unverified-body flag conservative and record corrupt blocks.
- `ChangeStore::try_iter_change_headers`, `collect_span_containers` (via
  `collect_cold_span`), and `DiffCalculator::resolve_recent_map_imports` all
  stream cold history through `visit_cold_span_blocks_locked` without pinning
  cold blocks in `mem_parsed_kv`. Full history validates contiguity; shallow
  history allows an absent prefix.
- `ChangeStore::replay_reader` (`change_store/replay_cache.rs`) shares a 2 MiB
  estimated block budget across peers during checkout, replay of paged or
  large-map documents, and map winner lookups. The former full-block LRU could
  miss on every change when authors alternated and their decoded blocks just
  exceeded capacity. `ReplayCache` starts with whole blocks and two inline
  slots. Additional peers use a hash index. A clock sweep gives reused entries
  a second chance and advances even after swapping out a victim. Otherwise the
  same slot can evict every new arrival. There is no fixed peer limit.
- After the first overflow, the reader divides space by the number of
  active peers rounded up to a power of two. The number of reads since
  the previous access to a peer bounds this count when replacing that
  peer's block. A sequential run can therefore use whole blocks again.
  `extract_replay_window` keeps complete changes starting at the requested
  change as a `BlockOwner::Window(Arc<Vec<Change>>)` (never a `ChangesBlock`,
  so a trimmed window can never re-enter `mem_parsed_kv`). Seeking outside
  the window reloads the original block. Copy retained text and list slices
  out of the shared decode buffers so a tracker retaining one op cannot
  pin a full buffer for every window. Shared blocks remain intact.
  Blocks larger than the entire budget bypass the cache. The estimate
  excludes index storage, decoding scratch and blocks held by callers.
  `OpLog::get_max_lamport_at` reads the endpoint via
  `ChangeStore::get_change_uncached`, which borrows resident parsed blocks or
  parses a cold block into a transient `BlockOwner::Window` without pinning
  `mem_parsed_kv` or allocating a `ReplayCache`. The bound uses the start of
  the change's last op, even for an ID inside a text op.
  Returning `BlockChangeRef` keeps that specific block or window alive for the
  caller. Dropping the cursor releases its last reference to cold blocks
  without evicting any dirty or pre-existing resident entries.
  This does not change the replay base, DAG traversal, or winning IDs.
- `fast_snapshot::encode_snapshot_inner` (`trait SnapshotOutput`) encodes
  attached state first (for both `Bytes` and segmented `Vec<SnapshotSlice>`
  outputs) so merging history can reuse compression buffers. A detached
  snapshot still needs the checkout before encoding state. With Counter
  enabled, `counter_snapshot` writes any precision metadata to a private copy
  of the history store and leaves live wrappers intact.
  In the KV store,
  an overlapping memtable entry replaces an entire single-value block.
  `export_with_encoded_block` can discard that block without decoding it.
- `LoroDoc::export_snapshot_parts` keeps the export barrier and history
  validation. `encoding::export_snapshot_parts` computes the envelope
  checksum across its slices. WASM copies them into one JS-owned array
  after leaving document locks. For envelopes up to 64 KiB, coalesce
  sections before crossing into JS. It never exposes a view into mutable WASM
  memory. A regular export keeps the full history. An explicit
  `shallow-snapshot` export uses the same writer with the existing
  reachability checks and root pruning. Its individual sections are
  still contiguous, but it avoids building a second complete envelope.

## Node worker storage

`experimental/node-pool/index.cjs` exposes `createNodeDocPool` for Node on
POSIX. The returned constructor implements the subset declared in
`index.d.cts`. For example, a worker can retain a text handle for each
open note, commit changes normally, and let the pool evict idle notes.
Use the [package example](../crates/loro-wasm/README.md#keeping-many-documents-open-in-a-node-worker).

`ResidentDoc._withRaw` protects a synchronous call and all its nested
callbacks with a counter released in `finally`. Root methods enter the same
scope through `Root._withHandle`. Never return a promise from these helpers.
An asynchronous operation would outlive the protection.

`pool.cjs` ranks eligible documents by last use. A document must be attached
with no open edits and no unresolved updates. Native objects exposed by
`unwrap()`, map reads or list reads can pin it. Calls in progress cannot be
evicted. Capacity is therefore a soft document count. On reload, import the
snapshot, restore the peer, then reattach listeners. Named roots reacquire
their native handle on the next access. Never free a borrowed native document.
Callbacks, root wrappers and storage records still consume JS memory.

`makeRoom` runs before an import or reload of at least `largeImportBytes`
(8 MiB by default). It first looks for one clean, inactive document with a
backing record at least as large as the incoming data. Without a match it
parks all eligible documents except the target. This reduces the chance
that a large contiguous allocation forces `memory.grow`. A snapshot's
encoded size is only a hint about its resident size.

In particular, an update with many concurrent dependencies can be small
on the wire and expand into a large version vector and history in memory.
Test the first edit and the next sync after loading a document. In a stress
test with two writers each merging 30,000 initial peers, the next two
concurrent updates took about 317 KB each. Importing both after reloading
the writers exceeded a 100 MB linear memory ceiling at the default threshold.
Using `largeImportBytes: 256 * 1024` let the pool release the idle writer
before the other one imported its update. A smaller threshold can also
evict useful documents more often. For explicit control, call `doc.park()`
on an idle, committed document and check its boolean result.

Treat serialized bytes as opaque. As with manually reopening a snapshot,
the iteration order of a multi-peer dependency set can change on reload.
Compare version frontiers as sets, and compare logical state after syncing.

`disk.cjs` uses a private temporary file, unlinked at creation, tracks released
records in a `WeakSet` so duplicate `release` calls cannot alias recycled disk
offsets, and nulls `this.fd` before `fs.closeSync`. `ResidentDoc._state` is an
explicit 4-state FSM (`unopened | resident | parked | freed`): all JS state
transitions (`_state`, `hot.delete`, `_releaseRecord`) complete **before**
`raw.free()`, `free()` is guarded against busy re-entry, and `_acquire()`
re-checks `_state` after `makeRoom()`/`trim()`. At capacity,
a large, full snapshot of a committed document can be written to its backing
file during export. The caller owns the returned buffer. A subsequent edit
invalidates the disk copy and forces a new write before eviction. Replacement
writes finish before the previous record is released. A failed write keeps
the document active and a failed read keeps the last record available for
retry. Reads and writes are synchronous. A workload that continually cycles
through more active documents than fit can be substantially slower. Call
`pool.close()` to discard the file and free the active handles. Save application
data separately for durability.

`disk.cjs` separates POSIX fd lifecycle (`openUnlinkedTempFd(dir)` +
`TemporaryStorage`) from the pure-data `FreeBlockIndex` (`alloc(size)`,
`free(off, block)`, `trimTail()`, `clear()`, `get end()`). `FreeBlockIndex`
indexes free blocks by size class and by end offset; removing a slot moves the
last slot into it and updates the end index, and `trimTail()` coalesces across
`k` adjacent trailing free blocks in `O(k)` expected time. `TemporaryStorage`
allocates from `_index` before writing; on any `writeSync` failure it returns
the block via `_index.free(off, block)` and calls `_trimEnd()` so trailing
partial writes are truncated via `ftruncateSync`. `stats.fileBytes` tracks the OS
file extent (`Math.max(fileBytes, off + size)` on write, and `_index.end` after
`ftruncateSync` succeeds in `_trimEnd()`).

## Regression checks

- `cargo test -p loro-internal -p loro-kv-store -p loro -p loro-wasm --lib`
  covers text IDs, page boundaries, snapshots, undo, import, KV merging, and
  `to_json` cache/budget invariants.
- `pnpm release-wasm` builds all targets and runs the package tests.
  `scripts/test-node-pool.cjs`
  checks disk errors, callbacks, invalidation and unresolved dependencies.
  Use `pnpm test-bundlers` after package changes.
- `tests/low_memory_snapshot.test.ts` exercises caller ownership, transfer,
  mutation isolation, reentrancy, edits, checkout, flush, incoming updates,
  automatic promotion, pressure, explicit overrides and cache replacement.
- `node --expose-gc crates/loro-wasm/scripts/bench-adaptive.cjs <base-nodejs> <new-nodejs>`
  compares two separately built Node packages using the same input bytes.
  It alternates sample order, reports median CPU time and paired ratios,
  and checks public results. The two-peer case reopens the same snapshot
  before every checkout to avoid measuring a warmed document. The Rust test
  `interleaved_replay_decodes_each_cold_block_once` checks decode counts
  independently of timings. Include the upstream CRDT benchmarks separately.
  Report JS memory and RSS separately from the module's linear memory.
- `node crates/loro-wasm/scripts/bench-replay.cjs <base-nodejs> <new-nodejs> 16,20,24,32,40,64 24000 5 1`
  changes author on each commit. The final arguments select peer counts,
  commit count, samples and characters per commit. Try `256,257,512 24000 3 96`
  to stress retention of text buffers. Each build runs in a separate
  process on the same snapshot, with a warm-up followed by fresh opens.
  The script checks both versions of the text and reports median CPU
  times for checkout and return to latest, plus WASM linear memory.
  `interleaved_replay_shares_budget_across_many_peers` exercises the
  same pressure using smaller blocks and a scaled budget in Rust tests.
- `node crates/loro-wasm/scripts/bench-replay.cjs <base-nodejs> <new-nodejs> 1,2,40 40000 3 map`
  overwrites 20,000 keys and returns to the midpoint. Append `1000` to
  spread writes across 1,000 maps. The script checks every key in both
  directions outside the timer. The Rust regression test
  `map_checkout_reads_cold_winners_in_block_order` bounds block parses
  for both one map and many maps.
