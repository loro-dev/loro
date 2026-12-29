# loro-crdt-map

## 1.21.4

### Patch Changes

- 934e136: Fix deadlocks when callbacks use the document, and undo racing with other threads (Rust and
  the native bindings; JavaScript runs on one thread).

  - Callbacks of `import`, `checkout`, `undo` and `redo` run after the document is released. Using
    the document in one could hang forever, even on one thread.
  - A delivery no longer waits for a callback on another thread, and events arrive in the order of
    the changes. `commit()` can return before its event is delivered if another thread is in a
    callback of the document. The event goes to those who were subscribed when it returned.
  - `undo()` no longer fails when another thread commits or changes the peer id at the same moment.
  - Text or list edits that a subscriber makes in reply to an undo or redo no longer make later
    undos and redos change the wrong positions.
  - A callback that panics during an undo no longer loses the redo step.
  - Commits made while another thread runs `diff()` no longer lose their events, and no longer wait
    for seconds if that thread calls it in a loop.
  - `pause()`, grouping and the other undo settings apply to exactly the edits made before or after
    them, also with several threads.
  - `set_peer_id()` commits pending edits first. What a subscriber writes in reply to that commit
    keeps the old peer id.

- 0037a6c: perf: commits with a subscriber or an undo manager, imports with a subscriber, undo and redo do less work per event
- 5e38e68: `VersionVector.encode()` now writes entries in ascending numeric peer ID order.
  The same entries produce the same bytes after snapshot import or update replay.
  Older encodings still decode, but re-encoding them may change their byte order.
- f8605f7: Clarify in the JS API docs that `importBatch()` can throw after importing valid updates. Show how to use `importBatchDetailed()` to identify individual failures and batch rollbacks.
- f7b262a: fix: `export`, `import`, `checkout` and other calls that commit first no longer hang when a subscriber writes a new value for every event, and commits no longer crawl while a callback waits for a lock that the committing thread holds
- 2012f0c: Fix wrong reads and failed edits when several threads use a document (Rust and the native
  bindings), and a panic in JSONPath.

  - While one thread ran `diff()`, `fork_at()` or some exports, other threads could read the
    content of an old version, and `fork()` could copy it. They now wait for the operation.
  - `revert_to()` and `apply_diff()` keep other threads' edits out while they run. `revert_to()`
    could fail, panic or change the wrong positions, and a failed `apply_diff()` could leave a part
    of the diff behind. Called in a pre-commit callback, they return an error.
  - A JSONPath query that needs something that is not implemented (`match()`, `search()`, the
    children of a tree) returns an error instead of a panic. Rust also gets `try_jsonpath_parsed()`.

- dcf4416: Fix `revertTo()` on trees writing about twice as many ops each time, once a node had been
  created or deleted since the target version.

  - `revertTo()` and `diff()` now compare the two versions of a tree directly. Nodes that existed
    only between them are left out, and each other node changes at most once. A deleted child that
    comes back with its parent, and that the target does not have, is still created and deleted.
  - Deleting a subtree is reported and written as one deletion of its root.
  - `revertTo()` restores the order of siblings that have the same fractional index.

## 1.21.3

### Patch Changes

- 416b334: `forkAt` accepts frontiers where one id is an ancestor of another again (#1426). Since 1.21.0 it failed with `DecodeDataCorruptionError` when the ancestor was not the last op of its peer. Rust `snapshot_at` and state-only exports at such frontiers can be imported again. Shallow exports accept a retained root id alongside its descendant.
- db2c2fd: Importing an update that creates a cycle in container parent links now returns a decode error and leaves the document usable, including after reopening a snapshot or forking a document (#1446). Rejected updates preserve existing container paths. Children created by pending updates become accessible once their dependencies arrive.
- 60b4ea7: Fix snapshots that failed to reopen after importing unknown container types
  16–127. Updates with type codes 128–255 now return an error on import because
  the snapshot format reserves the high bit for root IDs (#1445).
- 19f73f1: Fix undo and redo after nested commits in synchronous Rust and native callbacks. Public subscribers receive nested events in order. Subscriptions are checked when each event is delivered.

  For local edits, the undo listener (`onPush` in JavaScript, registered with `set_on_push` in Rust) now runs before container and document subscriptions, even if you subscribed first. If you save a selection in undo metadata, capture it in the editor before committing. A cache updated by a subscription still holds the previous selection. Pause recording or set up excluded origins before committing to skip an edit.

  In Rust and native bindings, writes inside undo hooks count as new edits even when the hook leaves them uncommitted. To keep redo history, set an excluded origin and commit these writes inside the hook. Otherwise the next user edit can join the same transaction and be excluded too. After writing, let the hook return before operating any undo manager on the document.

- 7a7f0c9: Fix a panic in `checkout`, `diff` and `revert_to` on a tree history where a move comes before the create of its target. `import` accepts such history, but retreating the create hit an assertion with the doc locks held.
- b2f26c4: Preserve a collaborator's formatting or style removal when undoing several local formatting changes in succession.
  Avoid redundant marks that could override a concurrent edit when both peers choose the same formatting. Keep redo working across equal styles and respect marks made while tracking is paused or excluded.
- fe78710: Undoing a text style leaves other style keys and ranges alone. This prevents formatting from spreading to a collaborator's text. Undo also preserves a collaborator's later changes on characters restored after a deletion, including when recording was paused or an edit's origin was excluded.

  Undo now targets the right characters when a subscriber edits the document or previews an older version while processing an import.

- 1a57f29: Reject invalid, freed or foreign `VersionVector` objects in update exports and `exportJsonUpdates` before committing pending edits. Subclasses and transparent proxies, including Vue reactive references, remain supported. Use the original vector if a proxy hides its own properties or wraps a frozen object. To transfer a vector between WASM instances, call `vector.encode()` and `VersionVector.decode(bytes)`.

## 1.21.2

### Patch Changes

- 4fbd091: Fix two concurrent text import performance issues:
  - Cache verified cold-block headers inside a scoped `ChangeHeaderReader` during `try_latest_critical_version_below_meet`, eliminating the O(N²) cold-block re-parse/re-verify regression after `fork()` and `detach()`/`attach()` (#1437).
  - Retain a memory-budget-tracked `ConcurrentImportCache` on `DiffCalculator` across consecutive small concurrent text imports when no critical version separates them, keeping per-import cost O(log N) instead of growing linearly with edits since the last full sync, and clearing/resetting it automatically at sync points, Stage 1/2/full memory reclamation, or import rollback (#1430).
- da192eb: Fix `toJSON()` on individual small containers taking time proportional to the whole document once encoded state exceeds 1 MiB (#1434), and prevent read-only handler queries such as `LoroTree.getNodes()` from marking flushed containers dirty.
- ad8a3e2: Fix an O(N) per-round DAG walk regression in `_find_meet_and_mode` during concurrent bidirectional syncs by terminating the walk as soon as either side has no remaining entries in the queue.
- 99e7619: Support safely importing shallow snapshots rooted at a multi-head critical version (Phase 1), while keeping all formal exports (`Snapshot`, `ShallowSnapshot`, `StateOnly`) single-head or empty for backward compatibility with older clients.
- ed1fbc0: Release unused history, snapshot buffers, undo provenance/remaps, and ephemeral state sooner. Prevent cycles when inserting detached containers, harden WASM JS/Proxy boundary reads and undo callback cleanup, and fix `PackedText` source compaction.

  Notes on `EphemeralStore` and `Awareness` lifecycle:

  - `EphemeralStoreWasm` now exposes `hasEntries()` (including deletion tombstones awaiting expiration), and `loro.js` aligns `isEmpty()` with `loro-crdt` to check live visible entries only.
  - `Awareness` and `EphemeralStore` wrappers now own freeing their underlying `inner` handle and support `destroy()`, `free()`, and `[Symbol.dispose]()`; callers should dispose the wrapper rather than freeing `wrapper.inner` directly.

## 1.21.1

### Patch Changes

- 1291075: Unify the low-memory snapshot, text, history, and JSON read paths as the default build (removing the `low-memory` Cargo feature flag), and fix edge cases in reentrant JSON cache reads, `SharedKvStore` forwarding, cold-span streaming, failed `park()` eviction in the experimental Node pool, and `PackedText` unpacking on no-op unmarks and undo deletes.

## 1.21.0

### Minor Changes

- 1720da5: Use compact plain text pages, smaller transaction buffers and segmented snapshot output in the standard WASM package. Single-threaded WASM reads snapshots of at least 4 MiB in blocks from a private JS buffer. Use `LoroDoc.fromSnapshotPaged(bytes, true)` to transfer a dedicated buffer, or keep using `fromSnapshot(bytes)` to retain ownership.

  Repeated large document and container reads can now reuse private JS templates automatically. This trades JS memory and setup time for faster repeated reads. Each result remains independently mutable. Use `setJsonCacheEnabled(false)` to disable caching on a handle. The experimental Node document pool for keeping inactive documents in a local temporary file remains opt-in. Pooled root reads keep the document resident until nested callbacks return or throw.

  Stream cold history when building indexes, checking out old versions or merging concurrent updates. Resolve recent concurrent map writes from a bounded range of history when possible. Keep newly encoded blocks of paged documents in private JS buffers and move cold state there after bursts of imports. Large string and binary map writes can start a new history block and use host storage even in a new document.

  Adapt the amount of decoded history retained per peer during checkout. This reduces repeated decoding when many authors take turns editing, while keeping the same estimated replay cache budget.

  Read historical map values in storage order across all affected maps during checkout and concurrent imports. Avoid extra copies of decoded maps during large JSON reads. Keep accepting plain byte arrays in the JavaScript `fromSnapshot` API.

  Use segmented output for full and shallow snapshots. Avoid decoding superseded large values when saving a snapshot. Allow `text.push()` through the same handle during `text.iter()`.

- 17b4b40: Shrink `loro-crdt` WASM binary size by nearly 50% while preserving the full public API and `loro-crdt-map` v3 source maps (`bundler/loro_wasm_bg.wasm`: `Raw` 4,270.68 KB -> 2,189.19 KB `-48.74%`, `Gzip` 1,450.69 KB -> 897.88 KB `-38.11%`, `gzip -9` 895.78 KB, `Brotli` 1,008.45 KB -> 719.76 KB `-28.63%`).

  - Configure `[profile.wasm-release]` (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`), `cargo rustc --crate-type cdylib`, `wasm-opt -Oz` pass tuning, and DWARF stripping in release builds while preserving `loro-crdt-map` v3 source maps and Safari 16.0–16.3 compatibility (no WebAssembly `reference-types`).
  - Reduce generic code bloat across `generic-btree`, `loro-common` (`CompactHashMap`/`CompactBTreeMap`/`compact_sort`, inline LEB128 writers), `loro-kv-store` (block-only LZ4 + `xxh32` frame codec), `loro-internal` (persistent HAMT `PersistentVvMap` for `ImVersionVector` under `wasm32 + compact-map`), and `loro-wasm` (removing `serde-wasm-bindgen` / `tracing-wasm` / `flt2dec` in favor of `ryu` `small` + direct JS conversions, lightweight `ConsoleSubscriber`, and caught `JSON` helpers).

### Patch Changes

- c16f356: Keep `applyDelta` style changes in sync when a selection starts or ends inside an emoji. The stored change and the event both cover the complete character, matching `mark` and `unmark` (#1370).
- eb99398: Reject malformed snapshot blocks, inconsistent container types and invalid version metadata before they can cause a panic on read or export. Stop cyclic history walks with an error. Reject empty operations and incorrect change lengths, and limit normal KV block decompression to the format's maximum size. Dropping a document after a lock was poisoned now skips the implicit commit to avoid a second panic.
- ad878f9: Fix `ChangeStore::insert_change_inner` panicking with `"counter should be continuous"` when committing or importing changes for a peer that has an older block cached in `mem_parsed_kv` while newer blocks remain cold in `external_kv` (#1382).
- 25a1f72: `getCursorPos` no longer panics on a document imported from a shallow snapshot when the cursor's character was deleted by the op at the shallow root. It now returns the history-cleared error, as it already did for characters deleted by earlier ops.
- 5faa434: Reject invalid root container names (empty, containing `/`, or containing NUL) with `DecodeError` during binary and JSON import instead of panicking, avoid calling `ContainerID::new_root` on decoded container IDs inside the import fast path, and guard `LoroDoc::drop` against poisoned locks so unwinding never double-panics.
- 7fbe747: Fix a panic when exporting a shallow snapshot at an earlier frontier via the forward-replay path if a mergeable container was created after that frontier under a post-root parent (such as a tree node created after the frontier) (#1361).
- 0e71d33: `UndoManager.resume()` no longer reads the ops of an open transaction as changes that reached the state without an event. Ops written while paused and committed after `resume()` were composed onto the stacks once as missed and once as the commit's own step, so a later undo reverted the wrong positions (typing `X` then `Z` into `hello` and undoing gave `XZello`), and every `resume()` with pending ops read history.
- 6b31195: Fix the one-line offset in the JavaScript source map for `loro-crdt/web`.
- a6a06be: `mark`/`unmark` now snap UTF-16 or UTF-8 positions inside a Unicode code point to the enclosing code point boundaries (rounding `start` down and `end` up). Before, such a mark was accepted locally as a zero-length style whose update other peers could not import.
- 2baa98e: `deleteRootContainer` now also works on a root container that is already
  unreachable, such as a mergeable root whose owning tree node was deleted, and
  deletes the visible content of every container nested in it (child containers,
  tree node metadata and mergeable children, also a mergeable child whose map key
  was later overwritten or deleted). The deletions are ordinary ops; hiding the
  root stays local to the document. It does not erase everything: history keeps
  the original ops, the old child container of an overwritten normal map value is
  not reached, and a text keeps the style anchors later edits need, with the
  values of marks whose style expands both ways (`expand: "both"`). A purge that
  fails changes nothing.

  Snapshots keep the state of a deleted root text that still holds style anchors,
  so a replica made from the snapshot can import later edits to that text. They
  used to drop it, and the import failed with "text diff retains 1 items but
  state only has 0". Such a root is now exported as an empty root.

- c5d8ab4: Recover documents and updates from older Loro versions that recorded an empty style when a selection split a character (#1370). Import keeps the original text, formatting and later edits. Readers that reject the old style still need to upgrade.
- d0d42a9: Shallow snapshot imports now reject missing history instead of leaving operations pending indefinitely (#1040). A batch can supply the missing history in any order. If the receiving document has trimmed a required dependency, the entire shallow snapshot is rejected. Fresh documents can initialize from another snapshot in the batch if the preferred snapshot fails to load or decode.
- ad9d0f0: Reject a tree create or move that would form a cycle in the author's version of the tree. The import returns a decode error and rolls back before applying the update. Concurrent moves from different branches still use the existing tree merge rules.
- 827554e: Fix UndoManager errors when undoing or redoing the removal of a movable-list child that contains marked text (#1394).

  Keep concurrent text deletions when undoing typing in a deleted tree node (#1383).

  Keep older edits in nested children undoable after repeated undo/redo of a parent deletion (#1396).

  Keep the original and its undo-created copy distinct when a remote move brings a movable-list child back. Undoing another removal of that item no longer appends its text twice. Preserve collaborators' text styles when undo restores a tree node or mergeable child.

- 3f66f97: Speed up undo bookkeeping that grew quadratically: rebasing undo items over remote tree moves, and committing one transaction that edits many movable lists while an UndoManager is attached.
- 6b2e8d7: Fix undo, redo and revert when one map edit hides a mergeable child and restores another. The restored child could lose its contents or an edit could fail with a deleted-container error (#1361).
- 1720da5: Speed up plain text edits, encoding local updates and importing batches from many peers. Preserve the binary format, synchronous local update notifications and per-blob import results.

  Reduce temporary allocations for `LoroText.update()` by diffing only the changed region of a string.

## 1.20.0

### Minor Changes

- 5501c64: Eliminate algorithmic and FFI performance cliffs across the Rust CRDT core and WASM bindings:

  - Replace O(N²) pending-update dependency scans, reversed-delete checkout walks, repeated rich-text style-mark overlays (`StyleRangeMap` Level A + Level B), linear list/tree diff calculation, and `direct_import` op scanning with O(log N) / O(N log N) structures.
  - Speed up undo grouping/remote composition, JSONPath evaluation (single-lock evaluation, query caching, root-query hoisting, zero-interning map lookups), and re-enable direct imports after all subscribers unsubscribe.
  - Optimize WASM hot paths: bulk `Uint8Array` memcpy, single-pass UTF-8 JSON streaming + `JSON.parse` for `toJSON()`, single-call node construction for `LoroTree.toArray()`, `Rc`/`Arc`-backed observers and JS-gated `callPendingEvents()`, zero-leak `LoroDoc.subscribe` unsubscribe cleanup, and fast paths for single-char `LoroText.insert`, `mark`/`unmark`, and `toJsonWithReplacer`.

- b7485d4: `UndoManager.undo()` / `redo()` now skip steps that would change nothing and perform the first step that has an effect.

  A step changes nothing when, for example, collaborators deleted all the text it inserted, another peer's write won every map key it set, or the tree node or movable-list element it moved was deleted or moved again by another peer. Before, such a step was consumed by a call that returned `false`, and the user had to press undo again. A step that still has some effect is performed and undoes what is left.

  What changes for callers:

  - One `undo()` / `redo()` call can remove more than one step from its stack: the steps it skips and the one it performs.
  - `onPop` is called only for the step that is performed, not for skipped steps; the metadata `onPush` stored for a skipped step is discarded.
  - `undo()` / `redo()` return `false` when only such steps were left (the stack is empty afterwards), when the stack was empty, or when the step performed is one Loro cannot check in advance and it wrote nothing.

  What does not change:

  - Nothing happens when changes are imported. `canUndo()` / `canRedo()` report whether any step is on the stack; the steps may all be without effect, in which case the next call returns `false`.
  - Steps Loro cannot check in advance are never skipped: text style marks, a text with inserted and deleted text in one step, steps that delete a child container, steps in a container that is only hidden and can come back (below a deleted tree node or movable-list element, or a mergeable map whose key was deleted), very large steps, and every step while the document is detached. They are performed one per call, as before.

### Patch Changes

- 0bbab23: Refuse crafted updates whose run-length columns declare far more rows than their bytes, without allocating memory for those rows. The block's delete-start-id column is read lazily, and its tree position arena is decoded row by row (loro-dev/loro#1349). Before, a 195-byte update allocated about 1 GiB and a 207-byte update requested 16 GiB before failing.
- 0e1f273: Stop small lazily loaded containers and change blocks from keeping a whole decoded 4 KiB KV block in memory. A value of at most 3 KiB that a document keeps (a loaded container, or a parsed change block) is now copied out of its block, so the block is freed when the block cache evicts it. Reading 75 small containers from 75 different blocks kept 394 KB before and 103 KB after; temporary reads and `load_all` stay zero-copy.
- 88cdfde: Release large snapshot input buffers when only `OpLog` or only `DocState` compacts/rewrites its base SSTable by copying much smaller sibling or shallow-root sections (`>= 8x` size skew with larger section `>= 4 KiB`) out of shared `Bytes` inputs on import, and decode borrowed `&[u8]` snapshot imports per-section without cross-section pinning.
- c768d2b: Fix SSTable block-cache retention across snapshot exports, compactions, and disk spills (loro-dev/loro#1367). Decoded `Block`s no longer retain zero-copy `Bytes` slices of the parent SSTable buffer, and dropped SSTables evict their own cached block entries from `SharedBlockCache` instead of leaving stale blocks allocated until `reclaimMemory()`.
- 67a69ab: Fix `UndoManager` text/list undo and cursor transform depending on how remote updates were split across imports by canonicalizing contiguous `Replace` runs (all inserts before deletes) in `DeltaRope::transform` and `DeltaRope::transform_pos`.
- 0d89686: Fix `UndoManager` getting stuck after `checkout()` / `checkoutToLatest()` (`groupStart()` failing with `UndoManager is not ready` and the first local edit after re-attaching being dropped from the undo stack).
- 4d26aec: Fix `UndoManager` failing to undo a `MovableList` deletion or anchoring a move/redo to the wrong item after a concurrent remote move revives an element previously restored by undo (#1234).
- 737772f: Fix `UndoManager` throwing `Cycle move` forever when undoing a tree move whose old parent was concurrently moved under the node. The cyclic move is now skipped, so older history stays reachable.
- df95d82: Route `workerd` and `worker` export conditions in `loro-crdt` to `./bundler/index.js` before `browser`, preventing Cloudflare Workers / `workerd` startup crashes caused by the browser synchronous `XMLHttpRequest` WASM loader.
- 62530b9: Speed up backspacing through long pasted text, including text with emoji. Small deletions near the end of a text chunk use its stored lengths to find the affected characters.
- 64ddee0: Make charAt and slice on text that has not been decoded since import cost what they read instead of scanning the whole string.
- 27616f6: Fix text diffs and checkout events between versions with concurrent marks. A style that the target version removes could come back in the diff, so applying it or mirroring the events gave the wrong formatting.
- 3672bc9: On a shallow document, checking out the shallow root now reports the real writer of a movable-list value from getLastEditorAt, instead of the peer that last moved it.
- 9949054: UndoManager.groupStart now always starts a new undo item. With a merge interval set, the group's first change used to merge into the item before it, so one undo removed both.
- 5c7494b: `UndoManager` undo/redo now only reverts this peer's own edits that are still in effect. It no longer overwrites a map key (including tree node metadata) or a `LoroMovableList` value that another peer set after the local edit, also after several undos/redos in a row. Before, undoing a local `map.set("k", …)` after importing another peer's later write to `k` deleted or reverted that peer's value.

  Undoing a map write (including tree node metadata) that won over a concurrent write by another peer now shows that peer's value, as if the undone write never happened, instead of the value before the edit. Redo puts the undone value back unless another peer wrote the key again after the undo.

  The same holds for `LoroMovableList` values. When the losing map value is a child container, undo brings back a copy with its contents (a map key can only hold a child its own op created).

- 48c1f84: `UndoManager` now applies its collaboration rule in one place for every container kind: undo/redo only reverts an op of this peer that is still in effect, and a value an undo restored keeps the writer of the op it restores.

  - Tree: undo/redo leaves a node alone when another peer's move or deletion of it is in effect. Before, only a redo that deleted a node was held back; an undo could move a node back from where a collaborator had put it, or revive a node a collaborator had deleted. A place an undo restored for a collaborator stays theirs: undoing an earlier move or the node's creation no longer takes the node away from it.
  - MovableList: when undo removes your winning `set` and a collaborator's concurrent `set` holds a child container, that container's content comes back (as a new container with the same content, like for Map), instead of the older value.
  - Undo no longer follows a stale "recreated copy" mapping when the original container or list element came back without an import event naming it (for example a list inside a tree node that was deleted locally while a collaborator moved the element).
  - Imports no longer scan the undo manager's recreated-id tables, and an undo step no longer copies them.
  - An older edit inside a container that undo had recreated (after its list element or map key was deleted) is now undone in the right place when collaborators edited the container since, before or after it was recreated. Before, the undo could remove a collaborator's text or list item instead of yours, or do nothing.
  - Undo after a reconnect: changes imported while the document was detached (`detach()` or a checkout, with the undo manager paused) are taken into account when an earlier step is undone. Before, positions were not adjusted for them, so the undo could delete a collaborator's insertion.
  - Undo in detached editing mode no longer leaves the document marked as attached.

- 97da5ea: `UndoManager` no longer overwrites a collaborator's concurrent text formatting: undoing or redoing a mark keeps a style key another peer set or removed afterwards (#1229), and undoing a mark also removes it from text a peer inserted concurrently inside the marked range (#1009).
- fec1e55: Fix undo/redo of a tree deletion damaging the revived nodes' data: lists in a descendant's metadata were appended again on every undo (2 entries became 4, then 8) and regular child containers came back under new container ids; the metadata of a leaf opened from a snapshot was cleared. The ops were synced to other peers. A subtree now comes back with one move op, as it is, with whatever other peers wrote inside it while it was deleted; and redoing a deletion leaves the node alone when another peer has moved it since. Undo and redo of tree deletions also no longer check the document out, so the first undo and redo after opening a long history no longer take time that grows with it (loro-dev/loro#1361).

## 1.19.1

### Patch Changes

- 16fe805: Allow smaller `FugueSpan` layouts on 32-bit targets while retaining the 64-byte memory bound. This fixes native i686 musl builds without changing the wire format or runtime behavior. Publish the Rust fix as `loro-internal` 1.19.1, compatible with `loro` 1.19.0.
- 4c6daa2: Prevent memory-budget reclamation thrashing and reduce flush write amplification:
  - Protect active and recently refaulted hot containers during soft watermark demotion, with cooldown refresh under sustained hot traffic and deterministic bypass on `reclaim_memory()` / hard-limit rescue.
  - Detect rapid Stage 1 cache-rebuild thrashing (such as repeated `block_cache` clear + `get_deep_value()` rebuild cycles) in `SoftBackoff` while preserving periodic probes and hard-limit rescue.
  - Route global import and WASM linear-allocation preflights through `SoftBackoff` (respecting configured watermarks and bypassing backoff whenever `projected > cap`), and run global batch preflight once per `import_batch` instead of per blob.
  - Retain the most recently used `DiffCalculator` trackers (LRU) during Stage 1 `reclaim_cold_caches` instead of evicting the largest active trackers first.
  - Bypass `SoftBackoff` when rescuing over hard memory limits, compact parsed history blocks during `compact_history()`, avoid starving post-rollback history compaction, skip futile Stage 2 demotion on unrescuable `try_commit` rejections, and clean up transient `DiffCalculator` caches after budget-rejected commits.
  - Flush `MemKvStore` / `FileKvStore` (`loro-kv-store`) incrementally to L0 SSTables with size-tiered suffix compaction and in-memory L0 Bloom filters instead of rewriting the full table on every flush (note for Rust `loro-kv-store` consumers: `flush()` may now retain multiple SSTables until `export_all()` or full compaction).

## 1.19.0

### Minor Changes

- b6d455a: Add per-document memory budgets, memory statistics, explicit reclamation and `tryCommit()`, plus UndoManager byte limits. Bound caches and demote cold state while preserving exact hard-quota checks and atomic rollback of rejected imports. Reduce retained memory with compact internal layouts and page-cached state statistics. Native Rust supports file-backed history and state spilling, shared immutable spill files, checked reads and reportable storage errors; forks inherit independent memory policies.
- 2c2d0f7: Add process-wide and WASM-instance-wide memory budgets, statistics and cross-document reclamation through `setGlobalMemoryBudget`, `getGlobalMemoryBudget`, `globalMemoryStats`, `reclaimGlobalMemory` and `tryReclaimGlobalToBudget`. Track WASM live heap and linear memory, report retained pages through `wasmLinearMemoryExceeded`, and check admission before large WASM input allocations. Incremental native accounting and reclamation backoff keep routine commits inexpensive.
- 3e3eb6f: Improve snapshot and export speed, reduce peak import/export memory, and stream WASM `toJSON()` and large batch imports. Add `freeHistoryCache()`, `freeDiffCalculator()`, and `compactChangeStore()` for explicit cache reclamation.

### Patch Changes

- 34d3b60: `checkout` to the version a detached doc is already at keeps it detached, even when that version is the latest.
- 94c61a0: Replay concurrent text branches with larger peer IDs first, including branches that become ready during replay, to avoid peer-ID-dependent quadratic import work.
- 7c9a2a0: Keep UndoManager undo/redo history across multi-blob `importBatch`. Its events change `by` from `"checkout"` to `"import"`, while preserving the existing `origin: "checkout"` contract.
- 5273c7a: Refuse an import whose op lengths disagree with the ops' content, instead of panicking or importing a history the document can't export again (#1293).
- 4184569: **JSON updates format change for binary values.** `exportJsonUpdates` (and `get_uncommitted_ops_as_json` / `redactJsonUpdates` output) now encodes `Uint8Array` / `Binary` values, including mergeable container markers and binary values nested in lists and maps, as the string `"🦜:binary:<base64>"` (canonical RFC 4648 Base64 with padding) instead of an array of numbers. Binary values now survive an `exportJsonUpdates` → `importJsonUpdates` round trip, so documents synced via JSON updates no longer fail with `UsedOpID` when they later import binary updates that overlap the same operation IDs.

  Compatibility when mixing versions:

  - **New reader, old data:** `importJsonUpdates` still accepts JSON updates written by earlier versions, where binary values are arrays of numbers, and also accepts raw `Uint8Array` instances in JavaScript `JsonSchema` objects.
  - **Old reader, new data:** `loro-crdt` / `loro` 1.18 and earlier reject JSON updates that contain `"🦜:binary:..."` values with an `Invalid container id` error; the whole import fails and the document is left unchanged. `loro.js` 0.4.1 and earlier import such a value as a plain string. Upgrade every peer that exchanges JSON updates before relying on binary values in them, or keep syncing through the binary `export` / `import` formats, which are unchanged.
  - **Reserved prefix:** when JSON updates or a `LoroValue` are deserialized from JSON, a string that starts with `"🦜:binary:"` is now read as a binary value, and is rejected if the rest is not valid Base64. As with the existing `"🦜:"` container id prefix, do not store application strings that begin with this prefix if they go through JSON updates.

- 25ff7a4: Speed up local map/text edits, block encode/decode, linear list diffs, and quiet causal update imports: skip unchanged map writes under the transaction state lock, batch block container registration with single-pass update block decoding, defer `RichtextTracker` allocation on linear diffs, and apply quiet linear causal imports directly to `DocState`.
- 519780f: Reduce repeated transaction bookkeeping allocation costs, share document ownership
  between related container handlers, and defer materialization of single text
  insertion inverses until undo needs them.

  Coalesce continuous text insertion runs within transactions and undo groups.
  Mixed text replacement inverses fall back to checkout to preserve their ordering
  relative to later remote edits.

  Avoid rescanning already-deleted delta fragments and cloning temporary diff
  batches during grouped undo/redo, including groups editing multiple containers
  and lists. Create shared document
  ownership lazily during traversal so empty and scalar-only lists do not allocate
  an unnecessary shared owner.

- 65e9751: Keep the requested frontier as the shallow snapshot root when it is a critical version. When another peer wrote both before and after it (for example two peers taking turns), the root used to retreat far below it, often to near the start of the history, so the snapshot kept history it did not need.
- 519780f: Reduce work per local update and bound event checks during synchronous edits. Speed up short text edits and imports while preserving the existing update and snapshot formats.

  Reduce single-operation encoding allocations and speed up concurrent text and list imports.

  Avoid parsing cold frontier change blocks during snapshot import and transaction creation, and cut peak WASM heap usage during concurrent text/list merges.

- 6d62244: Keep a tree's `enableFractionalIndex(jitter)` / `disableFractionalIndex()` setting when a snapshot is imported into the document and in `fork()` / `forkAt()`. Snapshot import used to reset it to jitter 0, while update import kept it (#1288).
- 9f2da82: Seed a tree's fractional-index jitter from the peer id. Every peer used to draw the same jitter bytes after `enableFractionalIndex(n)` on a fresh tree, so jitter never separated concurrent inserts at the same position (#1289).
- d57528f: Reject imported updates with a tree create or move whose parent node, or a tree delete whose target node, is not in the op's causal history. Such a malformed update used to be applied without the parent check; with a subscriber the event computation then panicked and trapped the WASM instance, leaving the document unusable. `import` and `importJsonUpdates` now throw a decode error and leave the document unchanged. Updates that name a parent the importing document merely has not received yet are unaffected: the parent only has to be in the op's own history, so every peer decides the same way. A parent re-created by `applyDiff` or undo in a build before 1.0.0-beta.5, which has no create op with its id, is still accepted.
- 0c627ec: Undo and redo text, list, map, counter, tree and movable-list edits from inverses recorded at commit, avoiding history-cache construction for supported steps. Preserve remote edits, checkpoint transforms and existing undo/redo behavior, and trim finite undo byte limits in one pass. Count recorded inverses, including the values they keep, toward `max_undo_bytes`, `undo_bytes` and the open transaction's `uncommitted_txn_bytes`.
- c7d01bf: Undo and redo bring a deleted tree node back with its own id, data and children instead of creating a new node.
- 33a3b56: Fix `UndoManager.undo()` failing with "Index out of bound" after importing a remote change that re-creates a local tree node in the import's event (#1310). The node's metadata is re-sent in full in that event, and undo treated it as a remote edit.

## 1.18.0

### Minor Changes

- c55cebf: `LoroMovableList` can read the stable id of each element.

  The id is assigned when the element is inserted and stays with that element when it is moved or its value is replaced. Two rows with the same value remain distinguishable, including after concurrent moves. The id is still there after checking out an older version and after loading a state-only or shallow snapshot, when the insert that created the element may no longer be in the history. An index past the end, or an id that is not visible at the current version, returns nothing.

  - Rust: `LoroMovableList::get_elem_id_at`, `get_index_of_elem_id`, and `get_elem_ids`, using the existing `IdLp` (`L{lamport}@{peer}`).
  - JS: `getElemIdAt`, `getIndexOfElemId`, and `getElemIds`. An id is `{ peer, lamport }`.

  This is the element's id, not the slot id a cursor anchors. `get_cursor` and `LoroList::get_id_at` (JS `LoroList.getIdAt`) return that slot id, `{ peer, counter }`. List diff events are unchanged.

- d33796d: Stop caller input and untrusted updates from panicking, trapping, aborting the process, or silently losing data. The Rust crates `loro` and `loro-internal` move to 1.18.0 with the same changes.

  **Writes can now be rejected.** A local write (`insert`, `set`, `commit`, `applyDiff`, `revertTo`, undo) throws instead of forking history that the doc already depends on:

  - `ConcurrentOpsWithSamePeerID`, in detached editing, when the peer id already has ops after the current version.
  - `ConcurrentOpsWithSamePeerID`, in any mode, while updates are waiting for a dependency (`pending` in `ImportStatus`) and they use the doc's peer id from its next counter on, or depend on such an id. Before, the write succeeded and importing the dependency later corrupted the document or aborted the process.
  - Rust only: `DuplicatedTransactionError` while a transaction opened through `LoroDoc::inner().txn()` is uncommitted.

  To recover: import the missing dependency, after which the waiting updates apply and writes work again, or switch to a fresh peer id with `setPeerId`. A remote can park an update under your peer id to block writes with it; a new peer id is the way out. In Rust, commit the open transaction and retry.

  **Imports can be rejected while a transaction runs.** Rust only: `import`, `import_json_updates` and `import_batch` return `ImportWhenInTxn` while a transaction opened through `LoroDoc::inner().txn()` is uncommitted, and when called from an event or pre-commit callback of the same document. Commit the transaction, or import after the callback returns. Starting a transaction from such a callback returns `DuplicatedTransactionError` instead of deadlocking.

  **`import` returns `UsedOpID` for conflicting data that brings no new ops.** Bytes whose ops reuse ids the document already has with different content used to return `Ok` and drop them silently. They now throw `UsedOpID`, as do updates that conflict with updates still waiting for a dependency, and a single update that contradicts itself. Importing what the document already has, or already holds as pending, is still a no-op. Data relayed through JSON can differ in representation only (numbers, binary, non-finite doubles): `importJsonUpdates` accepts that, and in Rust so do `import_with_history_mode` and `import_batch_with_history_mode` with `ImportHistoryMode::JsonLossy`.

  **`importBatch` is not all-or-nothing.** When one update in a batch fails on its own, the batch throws and keeps what the other updates imported, including a dependency that lets pending updates apply. Only a failure of the final checkout rolls the whole batch back. An error from `importBatch` does not mean nothing was applied, and it does not say which update failed.

  **New `importBatchDetailed` reports each update of a batch.** It imports as `importBatch` does and, instead of throwing for an update that fails, returns `{ blobs, status, rollbackError }`. `blobs[i]` is the outcome of the i-th update you passed:

  - `{ type: "imported", status }`: the update is in the document. `status` is the `ImportStatus` of that update: its `pending` ops wait for a dependency, which a later update of the same batch may have brought.
  - `{ type: "failed", error }`: the update failed on its own, for example with `UsedOpID` or a checksum mismatch. The other updates are not affected.
  - `{ type: "rolledBack" }`: the update imported, but the final checkout failed and the whole batch was rolled back.

  `status.success` is everything the batch imported and `status.pending` is everything the document still waits for when the batch ends. `rollbackError` is `null` unless the final checkout failed. Then it holds the error, the document is as it was before the call, no entry is `imported`, and no event is emitted. The checkout checks the batch as a whole, so it cannot say which update it rejected: import the updates one at a time to find it. Updates that failed on their own keep their `failed` entry in that case.

  Two differences from `importBatch`: an update whose metadata does not decode (`decodeImportBlobMeta` throws for it) is `failed` and the others are imported, where `importBatch` throws before it imports anything. When every update fails that way, nothing is imported and the document is left as it was, including an uncommitted local change. And a batch of one is a plain import, so the state checks it at once and its failure is `failed`, never `rolledBack`. In Rust this is `LoroDoc::import_batch_detailed` and `import_batch_detailed_with_history_mode`, returning `ImportBatchDetail` with one `ImportBlobOutcome` per blob. They return `Err(ImportWhenInTxn)` when the call is refused as a whole, as `import_batch` does. Nothing was tried then.

  **Rust: `UpdateTimeoutError` gains `Loro(LoroError)`.** `LoroText::update` and `update_by_line` return the edit's own error, such as a deleted container or a read-only document, instead of panicking. Exhaustive `match`es on `UpdateTimeoutError` need the new arm.

  **New and deprecated APIs.**

  - Rust: new `LoroDoc::try_attach` and `LoroDoc::try_checkout_to_latest` return the error, and the doc stays detached at its version and usable. `attach`, `checkout_to_latest` and `find_id_spans_between` are deprecated in favor of `try_attach`, `try_checkout_to_latest` and `try_find_id_spans_between`. They still panic on that input, now after releasing the document's locks.
  - JS: `attach()` and `checkoutToLatest()` now throw where they trapped the WASM instance. `findIdSpansBetween` already threw. No JS API is deprecated.
  - New `importBatchDetailed` (Rust: `import_batch_detailed`, `import_batch_detailed_with_history_mode`, `ImportBatchDetail`, `ImportBlobOutcome`), described above.
  - Rust: `checkout` returns `TransactionError` while a transaction opened through `inner().txn()` is uncommitted, where it used to panic.
  - `export({ mode: "snapshot" })` of a detached document throws when its latest version cannot be checked out, where it panicked.

  **Other fixes.**

  - `checkout` and `forkAt` accept frontiers with several ids of one peer or repeated ids, and use the greatest id of each peer. `decodeFrontiers` does the same for bytes that repeat a peer.
  - `LoroText.update` and `updateByLine` throw the edit's error, such as a deleted container, instead of trapping.
  - Frontiers, version vectors and id spans that the document does not have (unknown peers, negative or out-of-range counters) no longer panic or poison the document. `checkout`, `forkAt` and `diff` return an error; `frontiersToVV` returns `undefined`, `vvToFrontiers` returns the last id of each peer, and `getChangedContainersIn` covers the part of the range the document has.
  - In detached mode, an update that the state would reject (a list insert past the end) makes `attach` and `checkoutToLatest` throw, and the document stays usable.
  - A `JsonLossy` import of deeply nested values no longer overflows the stack.

- 204a995: Add opaque `ParsedJsonPath` and `LoroDoc::jsonpath_parsed` to reuse standard-parsed JSONPath syntax while reading current document values.

### Patch Changes

- adf618a: Fix importing one big text insert made right after a concurrent change taking quadratic time (3M characters: ~50 s, now ~0.1 s). The text tracker updated the id-to-cursor map once per rope leaf report, and the rope reported the same leaf once per 256-op fragment; each update walked the whole insert. Repeated leaves are now updated once.
- 6ee4b16: Merge adjacent text runs with equal effective attributes in `toDelta()` after unmarking. Incremental text events still include null attributes to remove styles.
- a2a3ff6: Speed up `checkout`, `diff`, `forkAt`, and concurrent imports across a single large text insert or delete by coalescing contiguous same-effect leaf updates in the rich-text tracker instead of splitting and re-merging the rope leaf at every 256-character fragment boundary.
- 49697b3: Reduce memory use: importing an update into a document opened from a snapshot no
  longer loads its whole history, version vectors keep sharing structure when merged,
  small tables reserve smaller block caches, and parsed ops keep no spare capacity.
- 499461f: Speed up concurrent imports by reusing the current frontier, reducing repeated
  ancestor traversal, and filtering unrelated container history before materializing
  replay version vectors.
- b1f960e: Reject out-of-range signed DeltaInt payloads as corrupted data instead of silently narrowing them to i32. Valid i32 values and accepted nonminimal signed varints keep their existing decoding behavior.
- 8932e46: Fix a panic when creating or moving a tree node between siblings whose fractional indexes were generated with jitter (#1211). `newBetween` now also compares the last byte of the shorter index, which jitter makes random, and `newAfter` accepts an all-0xFF suffix. Indexes generated without jitter are unchanged.
- 0cd0c16: Reject malformed change-header counts before allocating memory during import and batch import. Decode change-header and timestamp delta columns with checked bit reads and arithmetic so damaged updates return decoding errors instead of aborting or poisoning the document.
- 204a995: Reduce transient allocations when evaluating single-node JSONPath fields and filters, preserving multi-node query results and ordering.
- 9a48087: Avoid allocating a traversal stack for scalar value comparisons, removing repeated allocations when merging consecutive rich-text insertions with the same styles. Deep value comparisons remain non-recursive.
- 204a995: Resolve JSONPath root names as literal keys instead of parsing them as slash paths, numeric indexes or tree IDs.
- 204a995: Avoid allocating owned map key strings during value-only JSONPath traversal while preserving ordered snapshot callbacks and mergeable child translation.
- ff51428: Make undo, redo and checkouts to earlier versions of rich text cost the changes since the last one instead of the whole document history, by keeping the text tracker the first one rebuilds from history and replaying only newer ops into it.
- 01d066b: Fix selection restoration after remote edits when undoing the last history item.
- c66b75b: Fix undoing a step that creates and edits a mergeable container so its content does not reappear when the same container is ensured again. Preserve concurrent edits and existing hidden content across undo and redo.
- 35c6eb0: Reject imported changes whose dependencies do not causally include their same-peer predecessor, preventing malformed updates from poisoning later sync exports. Preserve valid transitive dependencies and out-of-order delivery, and recheck affected pending changes before they are unlocked.
- be467a5: Make the Rust JSONPath parser dependencies optional so builds without the `jsonpath` feature no longer require `pest` or `pest_derive`. Keep the default Rust features and WASM JSONPath support unchanged.
- 3774a24: Fix a panic and order-dependent lamports when a pending remote change gets its deps. The lamport now comes from the deps only, and the lamport in the update is ignored.
- 62fb36f: Apply pending updates after initializing full or shallow snapshots, keeping document state and history aligned. Preserve lazy snapshot state and empty roots, and restore pending changes without emitting events when snapshot import or batch validation fails.
- 1aa14ce: fix: reject overflowing or inverted text mark ranges during import decoding
- ab326e1: Reject imported changes that depend on an op of their own peer other than the previous one. Such a change made the import panic with "lamport is not continuous" and poisoned the document lock. The import now returns a decode error and leaves the document unchanged.
- 3f5f37d: Require generic-btree 0.10.8 for the published Rust crates so downstream builds include the in-tree text insertion and iterator fixes. Include the fractional-index package in npm publishing.
- 1cd9636: Return `ImportUpdatesThatDependsOnOutdatedVersion` instead of panicking when an
  import mixes retained shallow-root dependencies with trimmed history, or replays
  an obsolete pending change. Keep valid import progress and pending data usable
  without poisoning document locks.
- 7cb0c86: Fix operation-span queries between retained versions on shallow documents without
  walking pruned dependencies. Return a history error for versions before the
  shallow root, including equal endpoints.
- e42321a: Speed up importing a concurrent change into a document that has seen many peer ids. Turning the replay base into frontiers walked the history back once per peer; the walk now stops at nodes whose version vector is already cached, so a document with hundreds of peers imports in a fraction of a millisecond instead of tens to hundreds.
- c5e9ad7: Reject imported updates with a text style end anchor that does not directly follow its style start. Such a malformed update used to panic in the rich-text diff and leave the document unusable; `import` now returns a decode error and leaves the document unchanged.
- 0b6cc26: Avoid recursive parent queries in the tree history cache so deep trees do not
  exhaust the stack. Add regression coverage for historical operations after
  concurrent tree moves, including the skipped-cycle case from #1117 whose
  replay ordering was fixed in #1152.
- 2e1f365: Prevent automatic undo merging when the wall clock moves backwards, including when `mergeInterval` is zero. Explicit undo groups continue to merge normally.
- d4e8fc5: Changing the peer id during an active undo group no longer splits the new peer's edits into separate undo steps. The group now restarts from the new peer's counter, so one undo reverts everything the group recorded after the change.
- 332e76d: Make undoing a commit that created many lists fast: a retreat (undo, or a
  checkout to an older version) now certifies its target as a critical replay
  base, and the list and movable-list diff calculators trust a tracker seeded
  there instead of rebuilding it from the whole history once for every list
  the undone span touched.
- c9e4d18: Fix UndoManager's merge timer when an import or another history boundary forces a new undo item. Subsequent local edits now use the new item's merge window, while edits that actually merge keep the original window.
- 9f8518c: Keep `onPush` metadata (`value` and `cursors`) on undo and redo items pushed once the stack holds `maxUndoSteps` items. Each such push evicts the oldest item, so the stack length stays the same, and the metadata was dropped; `onPop` then received `null` and no cursors. The binding now attaches the metadata when the top item's counter span is the pushed span.
- 30c6086: Fix grouped undo across split history spans restoring deleted text out of order
  or reviving intermediate text after a causally dependent remote update. Compose
  inverse map writes in execution order so repeated writes to one key restore its
  pre-group value. Preserve remote edits and redo behavior.
- 32abb24: Enforce `setMaxUndoSteps` immediately when lowering the limit and when redo pushes an undo step. Oldest undo items are discarded with their metadata; a limit of zero retains no undo steps while preserving redo history.
- ea1d383: Stop deeply nested data from untrusted updates from aborting the process. `LoroValue` equality, container depth tracking, deep-value reads (`getDeepValue`/`toJSON`) and Map/List/MovableList snapshot export no longer recurse once per nesting level, and container depth no longer overflows past 65,535 levels. Mergeable container names whose ancestors' names together exceed 1 MiB are no longer treated as mergeable (they used to cost quadratic time and memory on import), and creating such a child with `ensureMergeable*` returns an error.
- b1f960e: Check encoded list/map counts against available value bytes before reserving their storage, and share a declared-slot budget across nested and successive collections in one value reader. Malformed counts return the existing corruption error earlier; valid encodings and the wire format are unchanged. This bounds these count-driven reservations, not all decoder memory.

## 1.17.1

### Patch Changes

- 785c44a: Restore the Rust `LoroDoc::state_vv()` return type to `VersionVector`, preserving
  source compatibility with versions before 1.17.0. Keep `try_state_vv()` as the
  fallible API for callers that need to handle unreadable history. The legacy
  method panics on resolution failure after releasing the document locks. WASM
  `version()` continues to return readable errors through the fallible API.

## 1.17.0

### Minor Changes

- 1cf1dc5: Add `LoroDoc.exportPendingUpdates()` (`export_pending_updates()` in Rust) to
  persist remote updates waiting for missing causal dependencies. It returns
  `undefined` in JavaScript (`None` in Rust) when there are no pending operations.
  The result uses the existing updates format and can be restored with ordinary
  `import` after a separately saved snapshot. Export is read-only and does not
  commit local transactions. Ordinary snapshot/update exports continue to exclude
  remote pending operations.

## 1.16.4

### Patch Changes

- 1b38000: `applyDiff` and `revertTo` are now all or nothing: when they throw (for example on an out-of-range position, a diff made for another version of the document, or a diff type that doesn't match its container), the document, its history and its subscribers are left as they were. Uncommitted edits made before the call are kept, still uncommitted. Applying a diff that names a tree parent the document doesn't have now throws instead of trapping.
- 29553d5: Fix panics and lost events involving containers of a type this version doesn't know (created by a newer loro-crdt):

  - `applyDiff` and `revertTo` no longer trap the WASM instance when they would have to create such a container, e.g. a diff that inserts `"🦜:cid:0@1:Unknown(9)"` into a List, MovableList, Map or tree node meta, or that recreates a deleted container holding one. They throw a readable error and leave the doc unchanged. Moves of unknown elements that are already in a MovableList keep working. With `{ fullState: true }`, re-activating a mergeable child that still holds such a container keeps it.
  - `UndoManager.undo()`/`redo()` throw the same error, without changing the doc, for a step that would recreate such a container. That step (with every edit merged into it) is dropped and its edits stay; the next call undoes the step before it, rebased over the dropped step's edits like over a remote peer's (previously the step was applied partially, losing data, and reported success).
  - Importing or checking out updates that create an unknown container and edit it in the same range no longer traps.
  - `subscribe` callbacks no longer lose a whole event batch when it touches an unknown container; only the events that can't be represented are left out.
  - `getCursorPos` returns `undefined` for cursors on Map, Tree, Counter or unknown containers instead of trapping.
  - `parent()` of a container whose parent has an unknown type throws a readable error instead of trapping.
  - Undo/redo no longer traps when an `onPush` cursor points to a missing container.

- 229c8eb: Fix containers that stayed deleted after being revived. After `isDeleted()` was called on the metadata of a tree node under a deleted ancestor, moving the subtree back (locally or through an import) left that metadata reported as deleted, and edits to it threw until the document was reloaded. The same happened to a movable-list child revived by importing a concurrent move. Cached deletions of tree metadata and movable-list children are now dropped whenever a tree move or a movable-list change is applied.
- 1b38000: A root container touched by a document's history is now part of the value after importing that history, even when its ops add up to an empty value (for example text inserted and then deleted). Previously the writing peer showed `{"t": ""}` while a replay of the same history showed `{}`.
- 1b38000: `export({ mode: "updates-in-range" })` no longer panics (a `RuntimeError: unreachable` trap in WASM) when the spans hold several non-contiguous or overlapping ranges of one peer; all the ranges are exported.
- 1b38000: After an import failed and was rolled back, containers created later could show state left over from containers the failed import had touched (for example a new root map showing a tree node's metadata), read as deleted, or trip an internal assertion when the same bad update was imported again. A failed import now leaves the document's containers unchanged.
- 1b38000: Importing updates or a snapshot that reuse op ids the document already has for different content (two clients that shared a peer id) now throws a "ID ... has been used" error and leaves the document unchanged and usable. Previously the import trapped the WASM instance (`RuntimeError: unreachable`) or silently scrambled text. Imports with a change that skips counters of its peer also throw instead of trapping.
- e75df25: Speed up the first import that is concurrent with a local edit to the same map on a shallow doc. The checkout index no longer decodes every map in the shallow root up front; each map's shallow-root entries are added the first time a diff needs that map. On a doc with 100k maps in the shallow root this import went from ~240 ms to ~3.5 ms natively, and from ~2.8 s to ~6 ms in the WASM build.
- 1eb14b3: Fix `revertTo` and undo adding a mergeable child's content twice after its map key was deleted. For example, `revertTo` a version before `map.delete("s")` turned a mergeable text `"hello"` into `"hellohello"`, a counter `7` into `14`, and a list `["keep"]` into `["keep", "keep"]`. They now write only the real difference and keep the child's characters, list elements and tree node ids.

  `applyDiff` accepts a new option, `applyDiff(diff, { fullState: true })`. Use it when applying the result of `doc.diff()` to a document that may still keep a deleted mergeable child the diff restores, such as the same document or a fork: the child's full content is then aligned with that hidden state instead of appended to it. Without the option, `applyDiff` behaves as before: that is right for documents without such hidden state, and for events forwarded to a document that shares the source's hidden state. Event shapes are unchanged. To build a mirror from scratch, use `diff()` or a snapshot.

  `UndoManager` also keeps a peer's own edit undoable after a remote undo restores the child it edited.

- cdbc239: `applyDiff` on a `LoroMovableList` now keeps every child container that the diff moves. Before, a diff that moved two or more children at once, such as `[{ delete: 2 }, { insert: ["🦜:" + b.id, "🦜:" + a.id] }]` to swap two `LoroText` children, could drop one of them or put elements in the wrong order. `UndoManager.undo()` and `redo()` go through the same code, and after some movable-list edits they could panic with an `OutOfBound` error.
- 5c7552d: Importing a malformed movable-list `move` or `set` op no longer aborts the process. These ops used to panic inside the document locks, poisoning them, and the process then aborted during unwind. Now:

  - A `move`/`set` whose element id is not an element of the same list in the op's causal history, or a `move` whose index is past the end of the list, makes `import`, `importJsonUpdates` and `importBatch` return an error. Nothing from that import is applied and the document stays usable. This also holds when the op depends on another change in the same import, which used to skip validation.
  - Insert, delete and move positions of 1,073,741,822 (about 2^30) or more in a List, MovableList or Text op are rejected when the op is decoded, instead of panicking during import. This is a hard limit on sequence length: it also applies when a document reads its own stored history or a snapshot. No peer could import such a document before either.
  - A `move`/`set` that targets an element deleted earlier in its own history is applied the same way a concurrent move/set of a deleted element is: the move brings the element back, and the set is not visible. Every import path, and a replay of the full history, gives the same result.

  Also fixed:

  - `getChangeAtLamport` returned `undefined` or the wrong change for changes that were loaded from a snapshot and not yet read. The change store misread the lamport range of stored blocks, a leftover from the block format change in 1.0. On a snapshot-loaded peer with many blocks, 42 of 669 sampled lamports returned `undefined` and 625 returned the wrong change; all 669 are now correct.
  - A rolled-back import could leave a cached change block behind that made the next import of the same changes panic with "counter should be continuous".
  - Imports of List and Tree ops no longer copy the peer's last change block on every import to keep a rollback copy. Many small List or Tree imports are about 30% faster.

  Performance: movable-list imports now check every `move`/`set` against the document's history. In release benchmarks that makes them about 2–8% slower for many small imports and 0–4% slower for a 120k-op import where about 70% of the ops are moves and sets.

- 27982a5: Fix three rich-text bugs that a randomized comparison with loro.js found:

  - Text inserted next to a style anchor could land on the wrong side of it, depending on an internal cursor cache (native Rust and WASM): for example, after an `unmark` that changed nothing, typing right after a mark that does not expand after put the new text inside the mark.
  - In the WASM build, a delete spanning text from separate inserts could record a `start_id` naming the wrong characters when an astral character (for example, an emoji) ended one of the inserts. Imports apply deletes by position, but shallow snapshot imports and cursors on deleted text use the recorded IDs, so they could disagree with a full import. This fixes new ops only; deletes already in a history keep their IDs (loro-dev/loro#1149).
  - In the WASM build, committing a transaction that merged backspaces over astral characters panicked with "Op/hint length mismatch" when the document had a subscriber or an `UndoManager`.

- 824bb69: Fix a map value disappearing after importing a shallow snapshot and checking out its root. It happened when a key was rewritten after the root with the value it had at the root (for example by `revertTo`) and the op that wrote the root value was trimmed. Checking out a version also now updates the last editor of map entries and movable-list items whose value is equal at both versions, so `getLastEditor` is correct after a checkout, and shallow and state-only snapshots record the right writer in their root state. Snapshots exported by older versions can still carry the wrong writer in their root state; export them again from a full-history document to fix them.
- 8488567: Re-exporting a shallow document at its own shallow root (a shallow snapshot at the same root, or a full snapshot of a shallow doc) now drops map/list containers that were deleted before the root. Shallow snapshots from older versions could still carry such containers, and re-exporting them used to keep that deleted content; it is now filtered with the same rules as a fresh shallow export, while tree node metadata that can still be revived is kept.

  If a shallow document's stored root state is internally inconsistent (a container's recorded parent does not match the container that references it) and some container looks unreachable, nothing is dropped: the root state is exported as it is, like before, so a container that is still referenced is never lost.

- 8ff700f: Shallow and state-only snapshots no longer keep map/list child containers that were deleted before the shallow root. When the export carried a latest-state overlay (more than 256 retained ops, or any state-only export), the check for "containers created after the root" compared creation ids to the root frontiers for exact equality, so almost every stored container was retained in the root state; those snapshots are now smaller.

  Tree node metadata is the exception: a tree node deleted before the root can be revived by a later op (for example, moving a child out of a deleted parent), so the meta maps of all tree nodes, including deleted ones, stay in the root state. Shallow snapshots with at most 256 retained ops can therefore be larger than before when a tree has many deleted nodes. This also fixes shallow snapshots where such a revived node lost its metadata, a checkout into the retained history lost the revived node's children, and importing such a snapshot panicked with "Parent is not registered".

- 1b38000: Fix a deadlock when a subscription is dropped and its callback owned another subscription or an `UndoManager` on the same document: subscriber callbacks are now dropped after the subscriber set's lock is released.
- 892ed30: Reject imported Text ops whose positions lie past the end of the text. An insert, delete or mark past the end used to panic inside the document (a `RuntimeError: unreachable` trap in WASM, leaving the doc unusable). `import`, `importBatch` and `importJsonUpdates` now throw a decode error and leave the document unchanged and usable, like out-of-bounds List and MovableList ops (#1160).
- 6e294c8: Fix tree checkouts that depended on the path taken. Checking out from a version to a concurrent one could keep a tree node the target version does not have, or, with a subscriber, panic with `get_index_by_tree_id(..).unwrap()` in `tree_state.rs` when the diff created a node's child without the node. The tree diff now retreats and replays from the smallest lamport that differs between the two versions instead of from a replay base, which could be a non-critical meet that skipped earlier concurrent ops. Tree checkouts also no longer search the DAG for a replay base.
- 1b38000: Fix missing tree events on import. When an imported move brought a node back out of a deleted subtree, only the node got a `create` event, not the nodes below it, so a tree rebuilt from events lost them. Importing a move of a node under a deleted node also emitted no `delete` event in some cases. This happened when the import had no concurrency with the local document, for example on a peer that only receives updates.
- 1b38000: Fix a panic (a `RuntimeError: unreachable` trap in WASM) when reading a document forked or snapshotted at a version that holds a mark's start but not its end ("unclosed style mark"). Such a start anchor is now decoded like `checkout` keeps it: it styles nothing until its end arrives. A shallow snapshot of a document whose history ends at such a start no longer fails with `FrontiersNotFound`.
- 1b38000: A map event that sets a key to a container of a type unknown to this version (created by a newer `loro-crdt`) is now delivered with its other keys; only the unknown child's entry is left out. Previously the whole map event was dropped, so edits to known keys in the same event never reached subscribers.
- ce6498b: Fix a crash in documents loaded from a snapshot or created by `fork()`: `isDeleted()`, edits, `getContainerById`, and events touching the metadata of a tree node that was created under an already deleted parent threw `RuntimeError: unreachable` ("Parent is not registered"). The parent of such a container is now found from the change that created it. Also, an import rejected by state validation could leave loaded history pointing at containers and values its rollback had removed, so a later export, checkout, or import crashed (#1161). When a change block is present but cannot be parsed (a corrupted snapshot), such a query no longer traps, and later `import`, `export`, `checkout`, `diff`, `revertTo` and `forkAt` calls throw a "cannot parse change block" error instead of working from a partial history. The current state stays readable.

## 1.16.3

### Patch Changes

- a99b911: Reject inserting a container attached to another `LoroDoc` (directly or nested inside a detached container) with a recoverable error instead of trapping the WASM instance. The target doc is left unchanged.

## 1.16.2

### Patch Changes

- 5a80c15: Fix shallow snapshots that exported successfully but could not be imported into an empty document. The shallow root is now always a critical version of the retained history. Previously two shapes picked a root that other retained changes were concurrent with: a version with an odd number of independent heads, and a past version when a branch that forked below it was merged later.
- c7bd1c3: Preserve deleted-container state required by the history retained in `forkAt`
  and snapshot-at exports. Historical diffs and checkouts can traverse deleted
  list and text descendants without a missing-state panic. Containers created
  after the requested frontier remain excluded.

  Restore the source frontier after snapshot-at validation errors and preserve
  explicit detached mode when exporting a document at its head.

- c3ffde6: Fix a panic followed by a deadlock when subscribing to an event source while
  it is emitting, e.g. calling `subscribeLocalUpdates` or `subscribe` from inside
  a callback, or subscribing on one thread while another thread commits or
  imports. A subscriber added during an emit is now registered for later events;
  it does not receive the event that is already being delivered.
- e2e41a3: Fix `LoroText.getCursor` at UTF-16 boundaries around non-BMP characters.
- be0e1ac: Accept tree snapshot state whose sibling nodes are not in fractional index
  order, such as `snapshot`/`shallow-snapshot` exports from loro.js 0.1.0/0.2.0
  after a tree `move()` (loro-dev/loro#1088). The decoder now sorts siblings by
  their (fractional index, idlp) position instead of panicking with
  `assertion failed: last.0 < pos` on the first read. Tree state with duplicate
  node ids or duplicate sibling positions is rejected as a decode error.

## 1.16.1

### Patch Changes

- 80a0e88: Make imports that are concurrent with the current version only on map/counter
  containers as fast as ordinary linear imports.

  Previously any concurrency between the new ops and the current version
  (for example a single unmerged head from another peer) forced every later
  import to retreat to a critical version and replay the whole branch, and the
  map diff scanned every key of every touched map. Per-import cost grew with
  both the branch length and the map size: 400 small imports on a 2000-note doc
  with one stale head took ~2.4s natively; they now take ~70ms, flat per import
  (a linear import of the same chain takes ~50ms).

  The oplog now proves, per container, whether the concurrent old history
  touches anything that needs positional context. When it only touches registers
  the import replays from the current version; the affected maps are still
  resolved from history so persisted state that drops tombstones (deleted roots,
  dead containers) cannot influence the result. Map diffs in the conservative
  path are also restricted to the keys the update touched.

## 1.16.0

### Patch Changes

- f03d283: Speed up `export({ mode: "shallow-snapshot" })` by up to ~20x on container-heavy documents with a large retained history.

  Building the state at the shallow root used to check the live document out
  backwards (latest -> root). That reverse diff makes the richtext/list diff
  calculators rebuild a full CRDT tracker from empty for every container touched
  in the range, which dominated the export cost: on a doc with ~66k containers
  and ~720k streaming-edit ops, shallow export at a mid-history root took ~3.2s
  versus ~1.5ms for a full snapshot. When at least 64k ops are retained since
  the root, the root state is now reconstructed by replaying the pre-root
  history forward into a temporary doc, and the latest state is read from the
  live store directly without moving the document. The pre-root prefix is bounded
  both relative to the tail (at most 16x the retained op count) and absolutely
  (at most 1M ops) and decoded payload size (at most 32 MiB, estimated by
  walking op payloads — recursing into nested values, style values, and commit
  messages — before any value is copied; op counts miss value sizes, since a Map
  write is one atom regardless of payload size), so a document whose
  pre-root history is huge or byte-heavy and unrelated to the tail keeps the
  previous checkout path. The same export drops to
  ~370ms and the produced blob is slightly smaller (~17% on the same fixture).
  With a small retained range — including a root at the latest version — the
  previous checkout path is kept: it is then equally fast and peaks at ~4x less
  memory, so exporting a lazily imported document no longer materializes its
  whole state. Exported blobs remain logically equivalent; detached or
  already-shallow source docs also keep the previous code path.

  Also fixes shallow snapshot export resurrecting, as an empty entry, a root
  container deleted with `deleteRootContainer` before the shallow root.

## 1.15.1

### Patch Changes

- 34b1fae: Cache immutable container ids per JavaScript wrapper to avoid repeated WASM string decoding.
- 48b3c52: Keep malformed `cid:`-prefixed strings returned from `toJsonWithReplacer` as
  plain strings instead of throwing while resolving them as container IDs.

## 1.15.0

### Patch Changes

- 4837d07: Fix unbounded degradation when re-asserting identical text marks over styled ranges.

  `mark` already tried to skip no-op marks, but the check used
  `StyleRangeMap::get_styles_of_range`, which returns `None` whenever the marked
  range spans more than one style-range leaf. On any document whose style ranges
  are already fragmented (i.e. any document with styles), re-asserting an
  identical mark recorded a new op every time.

  Each redundant mark leaves a pair of style anchors in the container state
  forever — they survive snapshots and are never consolidated — and every styled
  read walks all of them. Callers that re-assert marks (for example editor
  bindings syncing mark state) therefore permanently degraded styled reads without
  bound: reading a 724-character paragraph went from ~5µs to ~4ms after 1000
  redundant marks.

  The skip path now falls back to `StyleRangeMap::range_has_key_value`, which
  scans every style range covering the mark and reports whether each position
  already resolves the key to the given value. Attached and detached texts both
  use the new path when the single-leaf fast path cannot answer.

- f4e011f: Fix an O(n^2) slowdown when reading styled text.

  Building the per-range style metadata for `toDelta` / `getRichtextValue` (and
  the sliced variants used to emit text events) deep-copied the whole `Styles`
  map once per style range. Each key in that map owns the set of _every_ style op
  covering the range, while the resulting `StyleMeta` keeps only the LWW winner,
  so the copy scaled with the number of marks accumulated on the container and
  then discarded all but one element of it — O(marks) per range across O(marks)
  ranges. The conversion now borrows instead of cloning.

  Style anchors are never consolidated, so marks accumulate in the container
  state and every styled read paid for all of them. On a 724-character paragraph
  carrying 2000 accumulated marks, a styled read drops from ~103ms to ~1ms; a
  simulated editor binding that re-asserts marks on each keystroke drops from
  ~5ms to ~200us per read after 500 keystrokes.

## 1.14.1

### Patch Changes

- 76cc0f9: Make `importBatch` atomic and never leave the document detached.

  `importBatch` force-detaches the document so each blob only touches the OpLog, then
  reattaches with a single checkout at the end. Two exits skipped that reattach and
  stranded the document in detached mode, where later imports stop being reflected in
  the state, local edits branch off a stale version, and every later `attach()` re-runs
  the same failing checkout:

  - The closing checkout was `expect`ed to succeed. Remote ops that decode fine but are
    rejected by state validation (for example a list insert past the end of the list)
    only reach that validation here, because the blobs were imported while detached, so
    a malformed blob turned into a panic — a `RuntimeError: unreachable` trap in WASM —
    after the document had already been left detached.
  - Any other panic while decoding or applying a blob unwound past the reattach.

  The batch now runs inside an OpLog rollback scope. If the closing checkout cannot
  apply the accumulated changes, the whole batch is rolled back and `importBatch`
  returns the state-apply error with the document still attached and unchanged, instead
  of trapping. A panic inside the batch reattaches before it is re-raised.

  The pending-changes rollback journal now snapshots each touched slot as it was when
  the scope began, instead of undoing individual mutations. The previous two-phase undo
  resurrected changes that the same import both parked and unlocked — routine across a
  batch — leaving pending entries that referenced container registrations the rollback
  had already discarded, and pre-batch pending changes unlocked by a rolled-back batch
  are now re-parked instead of silently dropped.

  `importBatch` of out-of-order updates is also considerably faster: the import preflight
  no longer rescans the whole pending set once per blob, which made such a batch
  quadratic. Draining 12000 out-of-order updates in one `importBatch` goes from ~3.4s to
  ~0.45s, with peak memory unchanged. In-order batches and single `import` calls are
  unaffected.

## 1.14.0

### Minor Changes

- bbf21c3: fix: avoid unreadable WASM traps (`RuntimeError: unreachable executed`) on invalid arguments. `getCursor` with an invalid `side`, `getEditorOf` at an out-of-range position, and accessing an unknown container (created by a newer version of loro-crdt) now throw catchable JS errors with readable messages or return `undefined` instead of trapping the WASM instance.

  feat: on a Rust panic, the full panic info (message, `file:line`, and the complete stack including the Rust call path) is now stored as a JS `Error` on `globalThis.__LORO_WASM_LAST_PANIC__` before the instance traps, so applications can recover readable diagnostics from a caught `RuntimeError`.

  fix: the WASM start hook was never invoked in the `bundler`/`browser`/`base64` builds (the glue checked the JS namespace instead of the wasm exports for `__wbindgen_start`), so no panic hook was installed there at all. The start hook now runs in every build target.

  feat: out-of-memory failures are now reported too. Allocation failure in WASM bypasses the panic hook and traps silently; the package now wraps the global allocator so OOM stores `loro-crdt: out of WASM memory: allocation of N bytes failed` on `globalThis.__LORO_WASM_LAST_PANIC__` and prints it to `console.error` before trapping.

### Patch Changes

- bbcaef6: Fix a panic on import that could permanently break a document's sync.

  `import_changes_to_oplog` defers the changes whose deps are not yet in the DAG
  and hands them to `extend_pending_changes_with_unknown_lamport` to be parked.
  `try_apply_pending` runs in between and applies changes parked by earlier
  imports, which advances the oplog version, so a deferred change can become
  applicable — or already applied — by the time it is parked. Both outcomes used
  to hit `unreachable!`, compiling to `RuntimeError: unreachable` in WASM.

  The re-classification is now handled instead of asserted: a change that became
  applicable is applied and cascaded into whatever it unblocks, an already-applied
  one is skipped, and `ImportStatus` reports only what genuinely stayed pending.

  This mattered most through `import_batch`, which force-detaches the document for
  the duration of the batch and reattaches after the loop. The panic unwound past
  the reattach and left the document detached, so every later import and export
  failed and the document stopped syncing until the process restarted.

## 1.13.9

### Patch Changes

- ddc47ec: Retreat the conservative replay base to the latest single-head critical
  version of the two versions' combined history instead of the beginning of
  history. When an import or checkout involves a genuinely concurrent branch,
  the causal replay now starts at the most recent point that no concurrency
  crosses (in the sense of Eg-walker's critical versions), skipping the
  fully-synced common prefix that the old empty-version fallback replayed.
- ddc47ec: Fix a convergence bug where a movable tree's incrementally maintained state
  could diverge from a full replay of its own oplog. When newly imported
  operations were concurrent with part of the receiving peer's multi-head
  frontier, the diff mode was misclassified as concurrency-free and the tree
  fast path applied the new moves without adjudicating them against the
  existing concurrent branch. The classifier now verifies that every entry
  point of the imported region causally covers the whole current frontier,
  and otherwise retreats the replay base to the latest critical version so
  the competing branches are replayed together.
- ddc47ec: Correct LCA unmatched-branch detection when an explicit dependency already
  covers the same peer's implicit predecessor. Keep those causally newer imports
  on the current replay base, and avoid rebuilding unchanged list-like containers
  when a genuinely concurrent update needs a conservative base containing a large
  common history.

## 1.13.8

### Patch Changes

- 033f43a: Keep the source-map package changelog aligned with the matching `loro-crdt` release.

## 1.13.7

### Patch Changes

- 3986805: Speed up snapshot import. When decoding a Loro snapshot, the redundant per-block SSTable validation (eager block-metadata decode and per-block checksums) is now skipped, because the whole snapshot body is already protected by the document-level checksum verified during decoding. This removes a second hash pass over the data (roughly halving B4 snapshot import time) while preserving integrity guarantees.

  This fast path is internal to Loro's snapshot decoding. The public `MemKvStore::import_all` still verifies every block's checksum; a separate `import_all_unchecked` opts into the unchecked path and is only used where an outer checksum already guarantees integrity.

- 9b6330d: Speed up local text editing (~35% faster on the B4 editing trace). Three hot-path
  changes: the lock-order debug instrumentation is now compiled out of release
  builds (it ran on every per-op lock acquisition); the visible-op count is bumped
  incrementally for local ops instead of recomputing it from the version vectors
  (which also allocated) on every op; and a couple of per-op allocations on the
  text insert/delete path were removed (lazy error-context formatting and inline
  storage for entity ranges).
- c37e76a: Fix a checkout hang after snapshot import. Change-store blocks decoded from a snapshot recorded a wrong end lamport (`lamport_range.1` was set to the start lamport of the block's last change instead of its end). When a change was split across multiple blocks and a lamport-based lookup engaged the binary search path in `ChangeStore::get_change_by_lamport_lte` — e.g. the movable-list diff calculator resolving historical positions during `checkout` — the degenerate range made the search loop forever. The binary search now also caps its steps and falls back to a scan if it ever fails to converge; the fallback considers both unflushed in-memory blocks and the underlying kv store, so lamport lookups (e.g. `getChangeAtLamport`) stay correct for local changes that have not been flushed yet.

## 1.13.6

### Patch Changes

- a4e6174: Fix undo/redo restoring mergeable map children as regular non-mergeable containers.
- 78f6c8a: Fix a potential deadlock when lazy snapshot loading resolves mergeable container parent depths.

## 1.13.5

### Patch Changes

- 1727258: Improve text insert and snapshot import performance by avoiding duplicate text boundary validation and skipping eager imported change block parsing.
- 52d8168: Recover two per-operation editing slowdowns regressed since 1.11.

  Both are constant-factor regressions on the per-op (auto-commit) editing path
  introduced by the lazy-snapshot work in #985, measured against the 1.11.1
  release.

  1. Every `MapHandler`/`ListHandler`/`MovableListHandler` insert validated its
     value with `ensure_no_regular_container_value`, which heap-allocated a `Vec`
     on each call even for scalar values (the common case). A scalar fast-path now
     skips the allocation and traversal entirely. `map create 10^4 key`:
     ~19.4ms -> ~10.7ms.
  2. The per-op text bounds check (`TextHandler::len`/`len_unicode`/`len_utf16`)
     took two `DocState` locks — one to check whether the container state was
     decoded, then another to query the length. These are now consolidated into a
     single `DocState::get_text_len` that takes one lock and one container-store
     lookup. The lazy-snapshot memory behavior is preserved: a still-lazy
     container reads its cached length metadata without materializing the full
     richtext state. `bench_text B4 apply` (per-op text editing): ~389ms -> ~352ms.

## 1.13.4

### Patch Changes

- 4d577ad: Fix two O(n^2) editing slowdowns.

  1. Editing with UTF-16 / UTF-8 (byte) positions (the default in the JS binding)
     validated each position by materializing the entire `[0, pos)` prefix string,
     making every `insert`/`delete`/`splice`/`mark` O(n) and a run of edits O(n^2)
     (regression since 1.12.0). The boundary check now reads the rope's prefix
     caches via the cursor (O(log n)). Unicode-indexed editing was unaffected.
  2. When a subscriber is attached and many edits land on the same container within
     one event batch (e.g. random-position inserts, or many distinct map-key
     writes), building the event cloned the growing accumulated diff on every
     compose — O(n^2) in the number of fragments. The diffs are now composed in
     place. This affected text, map and list events.
  3. Converting a UTF-16 / UTF-8 position within a text chunk to a unicode offset
     scanned the chunk char-by-char, so editing/slicing a large contiguous chunk
     (a big insert, a loaded document, or a long run of typed text that merges into
     one chunk) was O(chunk length) per op. Chunks that contain no astral-plane
     characters (UTF-16) or are pure ASCII (UTF-8) now convert in O(1), covering
     essentially all real-world text (ASCII/Latin/CJK).

## 1.13.0

### Minor Changes

- fa888d8: Add mergeable child containers: child containers created under a map key that converge across peers on concurrent first-write instead of forking. Exposed as `ensureMergeable{Counter,Map,List,MovableList,Text,Tree}` on `LoroMap`. A mergeable child lives at a deterministic `ContainerID` derived from `(parent, key, kind)`, and its visibility is driven by a binary ref the parent map stores at the key, so deletes and kind conflicts resolve through the map's regular LWW. `getOrCreateContainer` is deprecated for lazy map-child creation; migrate those call sites to `ensureMergeable*`. `setContainer` and `insertContainer` regular semantics are unchanged.

## 1.12.4

### Patch Changes

- a6e23b6: Optimize snapshot export for shallow documents by reusing cached shallow-root state instead of checking out to the shallow root and back to latest.

## 1.12.2

### Patch Changes

- cc587ed: Add a browser package remapping so Vite/Rolldown production builds load WASM without top-level await or circular wasm wrapper chunks.

  Also make the base64 entry easier to bundle with plain esbuild, Rollup, and Next.js Webpack by avoiding static Node builtin `require()` calls and top-level await in browser bundles.

- 8f57f4c: Reduce memory usage for read-only access to snapshot-imported documents by avoiding unnecessary lazy container state initialization.

## 1.12.0

### Minor Changes

- 7dfda87: Make update imports atomic across oplog and document state application.

  - `import` and `import_json_updates` now roll back imported oplog changes when state application fails, so malformed updates do not leave the document with oplog/state divergence.
  - Pending changes that are activated during import are included in the rollback boundary when they can affect state application.
  - Import rollback uses conditional guards to avoid adding fixed overhead to successful detached or no-op imports.

### Patch Changes

- 64aa97c: Harden encoding, snapshot, and import paths against malformed input

  - JSON schema import (`import_json_updates`): out-of-range compressed peer indices now return `DecodeError` instead of being silently accepted as raw peer IDs; mismatched `JsonOpContent` vs container type returns `DecodeError` instead of panicking.
  - Outdated binary encoding decoder (`decode_op`): malformed op streams (missing delete iterators, type mismatches) now return `DecodeDataCorruptionError` instead of panicking.
  - Fast snapshot decoder (`decode_snapshot_blob_meta`): truncated or oversized section lengths now return `DecodeDataCorruptionError` instead of panicking on slice indexing.
  - Change store KV import (`import_all`): corrupted `VersionVector`/`Frontiers` metadata now returns `DecodeDataCorruptionError` instead of panicking.
  - Value encoding (`LoroValueKind::from_u8`, `read_str`): invalid byte values and invalid UTF-8 now return `DecodeDataCorruptionError` instead of panicking.
  - `LoroDoc::diff()`: checkout failures during diff calculation are now propagated as `LoroError` instead of panicking; state restore uses `unwrap()` to fail-fast on internal errors.
  - `try_get_text/list/map/tree/movable_list/counter`: now return `None` for wrong root container types instead of panicking.
  - Detached list insert out-of-bounds: returns `LoroError::OutOfBound` instead of panicking.
  - Tree `mov_after`/`mov_before` on deleted node: returns `TreeNodeDeletedOrNotExist` instead of panicking.
  - `JsonChange::op_len`: empty ops array returns `0` instead of panicking.
  - `renew_peer_id`: avoids theoretical collision with `PeerID::MAX`.

- 0977ad1: Fix lock-order panics when JavaScript callbacks re-enter Loro APIs.

  - `opCount()` no longer reacquires the OpLog lock while the current thread already holds a higher-order lock.
  - `LoroText.iter()` snapshots text chunks before invoking the user callback, so callback code can safely read or mutate the document.

- ef100e6: Reduce memory spikes when exporting snapshots from shallow documents.

  When a shallow document is re-exported from its existing shallow root with only a small tail of updates, Loro now reuses the stored shallow-root state instead of decoding all containers just to re-encode the same state.

- 933d5d6: feat: add clearRedo and clearUndo methods
  #921
- 17dc6c0: Fix several edge-case contract violations in document, text, and JSONPath APIs.

  - JSONPath `value(...)` comparisons now handle boolean values consistently with other scalar comparisons.
  - Rich text mark expansion now follows `ExpandType::Before` and `ExpandType::Both` at documented insertion boundaries.
  - Text delta slicing now validates invalid ranges and UTF-8/UTF-16 boundaries before slicing, and public deltas omit removed-style tombstones after unmarking.
  - Detached list and movable-list out-of-bounds operations now return `LoroError::OutOfBound` instead of panicking.

## 1.11.1

### Patch Changes

- 6f5b7a9: Fix production panic regressions

## 1.10.8

### Patch Changes

- 9f68a57: Return errors instead of panicking when diff or checkout targets frontiers before a shallow snapshot root.

## 1.10.6

### Patch Changes

- 85921d7: fix: don't hang when remapping nested containers w same ID (#911)

## 1.10.5

### Patch Changes

- 2d6c235: Fix counter undo after remote updates #906

## 1.10.4

### Patch Changes

- 864b5ca: perf(loro-internal): remove quadratic slow paths in text import/checkout #895
- a34134d: perf: rm the event calling wrapper for ops that will not trigger events

## 1.10.3

### Patch Changes

- 2800a4c: perf: skip useless unmark op #878
- fffaf45: feat: add JSONPath subscription #883

## 1.10.2

### Patch Changes

- 53635dd: fix: toDelta should ignore null style entries #875

## 1.10.1

### Patch Changes

- ca76d86: fix: Empty LoroText attach error #873

## 1.10.0

### Minor Changes

- ce16b52: feat: add sliceDelta method to slice a span of richtext #862

  Use `text.sliceDelta(start, end)` when you need a Quill-style delta for only part of a rich text field (for example, to copy a styled snippet). The method takes UTF-16 indices; use `sliceDeltaUtf8` if you want to slice by UTF-8 byte offsets instead.

  ```ts
  import { LoroDoc } from "loro-crdt";

  const doc = new LoroDoc();
  doc.configTextStyle({
    bold: { expand: "after" },
    comment: { expand: "none" },
  });
  const text = doc.getText("text");

  text.insert(0, "Hello World!");
  text.mark({ start: 0, end: 5 }, "bold", true);
  text.mark({ start: 6, end: 11 }, "comment", "greeting");

  const snippet = text.sliceDelta(1, 8);
  console.log(snippet);
  // [
  //   { insert: "ello", attributes: { bold: true } },
  //   { insert: " " },
  //   { insert: "Wo", attributes: { comment: "greeting" } },
  // ]
  ```

### Patch Changes

- a78d70f: fix: avoid convert panic #858
- ee94ee4: fix: EphemeralStore apply should ignore timeout entries #865
- 9e0a613: fix: Reject symbol-keyed map objects in wasm conversion #855

## 1.9.0

### Minor Changes

- 10a405b: feat: JSONPath rfc9535 #848

  Thanks to @zolero for the thorough implementation of JSONPath support!

  LoroDoc now supports querying and mutating document data using **JSONPath**, following the [RFC 9535](https://www.rfc-editor.org/rfc/rfc9535) specification.

  ### 🧩 API

  ```ts
  // Execute a JSONPath query on the document
  doc.JSONPath(path: string): any[];
  ```

  ### 📚 Query Examples

  Example data setup

  ```ts
  const doc = new LoroDoc();
  const store = doc.getMap("store");

  // Simplified setup for illustration purposes
  store.set("books", [
    {
      title: "1984",
      author: "George Orwell",
      price: 10,
      available: true,
      isbn: "978-0451524935",
    },
    {
      title: "Animal Farm",
      author: "George Orwell",
      price: 8,
      available: true,
    },
    {
      title: "Brave New World",
      author: "Aldous Huxley",
      price: 12,
      available: false,
    },
    {
      title: "Fahrenheit 451",
      author: "Ray Bradbury",
      price: 9,
      available: true,
    },
    {
      title: "The Great Gatsby",
      author: "F. Scott Fitzgerald",
      price: null,
      available: true,
    },
    {
      title: "To Kill a Mockingbird",
      author: "Harper Lee",
      price: 11,
      available: true,
    },
    {
      title: "The Catcher in the Rye",
      author: "J.D. Salinger",
      price: 10,
      available: false,
    },
    {
      title: "Lord of the Flies",
      author: "William Golding",
      price: 9,
      available: true,
    },
    {
      title: "Pride and Prejudice",
      author: "Jane Austen",
      price: 7,
      available: true,
    },
    {
      title: "The Hobbit",
      author: "J.R.R. Tolkien",
      price: 14,
      available: true,
    },
  ]);
  store.set("featured_authors", ["George Orwell", "Jane Austen"]);
  ```

  ```ts
  // 1. Get all book titles
  doc.JSONPath("$.store.books[*].title");
  // → ["1984", "Animal Farm", "Brave New World", "The Hobbit"]

  // 2. Filter: available books only
  doc.JSONPath("$.store.books[?(@.available)].title");
  // → ["1984", "Animal Farm", "The Hobbit"]

  // 3. Filter: books with price > 10
  doc.JSONPath("$.store.books[?(@.price > 10)].title");
  // → ["The Hobbit"]

  // 4. Use recursive descent to get all prices
  doc.JSONPath("$..price");
  // → [10, 8, 12, 9, null, 11, 14]

  // 5. Slice syntax: first three books
  doc.JSONPath("$.store.books[0:3].title");
  // → ["1984", "Animal Farm", "Brave New World"]

  // 6. Membership test: authors in featured list
  doc.JSONPath("$.store.books[?(@.author in $.store.featured_authors)].title");
  // → ["1984", "Animal Farm", "Pride and Prejudice"]

  // 7. String match using `contains`
  doc.JSONPath("$.store.books[?(@.title contains 'The')].author");
  // → ["F. Scott Fitzgerald", "J.R.R. Tolkien"]
  ```

- 10a405b: refactor!: remove deprecated encoding format in v0.x #849

### Patch Changes

- 3af6a85: fix: WASM loading compatibility for esbuild and rsbuild #851

## 1.8.9

### Patch Changes

- 53f5533: Extract sourcemap to another package
