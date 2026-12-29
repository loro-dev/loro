# loro.js

`loro.js` is an experimental, pure TypeScript implementation of the current Loro
binary format and CRDT runtime. It targets wire and API compatibility with
[`loro-crdt`](https://www.npmjs.com/package/loro-crdt) without loading WebAssembly.

The package has no asynchronous initialization step and exposes two entry points:

- `loro.js`: the `LoroDoc` runtime and container APIs.
- `loro.js/codec`: low-level binary format readers and writers.

The published ESM output targets ES2022. Consumers need a runtime or bundler
that supports ES2022 syntax and built-ins.

## Install

```sh
pnpm add loro.js
```

## Synchronize documents

```ts
import { LoroDoc } from "loro.js";

const alice = new LoroDoc();
alice.setPeerId(1);
alice.getText("body").insert(0, "hello");
alice.getMap("meta").set("published", false);

const bob = new LoroDoc();
bob.setPeerId(2);
bob.import(alice.export({ mode: "update" }));

bob.getText("body").push(" world");
alice.import(bob.export({ mode: "update", from: alice.oplogVersion() }));

console.log(alice.toJSON());
// { body: "hello world", meta: { published: false } }
```

Remote updates received through import APIs can remain pending because their
causal dependencies have not arrived. These are different from uncommitted local
operations. Ordinary snapshot and update exports exclude remote pending updates;
`doc.exportPendingUpdates()` exports them as an optional sidecar. It returns
`undefined` when none remain.

Restore the snapshot first, then pass the pending bytes to ordinary `import()`.
They still wait for the real missing dependencies. Repeated imports are safe, but
the bytes cannot reconstruct predecessors the document never received.

```ts
import { LoroDoc } from "loro.js";

const source = new LoroDoc();
source.setPeerId("1");
source.getText("text").insert(0, "base|");
const baseSnapshot = source.export({ mode: "snapshot" });
const beforeA = source.oplogVersion();
source.getText("text").insert(5, "A");
const a = source.export({ mode: "update", from: beforeA });
const beforeB = source.oplogVersion();
source.getText("text").insert(6, "B");
const b = source.export({ mode: "update", from: beforeB });

const doc = new LoroDoc();
doc.import(baseSnapshot);
doc.import(b); // A is missing, so B stays pending.
// Coordinate checkpoint collection and storage with document mutations.
let savedCheckpoint = {
  snapshot: doc.export({ mode: "snapshot" }),
  pending: doc.exportPendingUpdates(),
};

const restored = new LoroDoc();
restored.import(savedCheckpoint.snapshot);
if (savedCheckpoint.pending !== undefined) restored.import(savedCheckpoint.pending);
console.assert(restored.getText("text").toString() === "base|");
restored.import(a);
console.assert(restored.getText("text").toString() === "base|AB");

savedCheckpoint = {
  snapshot: restored.export({ mode: "snapshot" }),
  pending: restored.exportPendingUpdates(),
};
console.assert(savedCheckpoint.pending === undefined);
// After both exports succeed, replace the checkpoint and remove its old pending sidecar.
```

`exportPendingUpdates()` is read-only: it does not consume pending updates, commit
local edits, or advance the applied version vector or frontiers. Ordinary snapshot
export can commit local edits.

Persist the snapshot and pending sidecar as one consistent checkpoint. Coordinate
collection and persistence with document mutations; the two export calls are not an
atomic API. Replace the previous checkpoint only after both exports succeed. If
either throws, keep the previous checkpoint; an error is not an empty result. When
a successful replacement has `pending: undefined`, you **must delete the old pending
sidecar as part of that replacement**, rather than skip the write and retain stale
bytes.

This API is a persistence primitive. A successful export, including an `undefined`
result, does not prove the document is synced or authorize advancing a sync cursor
or received checkpoint. The application must define and validate that policy.

`LoroMap`, `LoroList`, `LoroMovableList`, `LoroText`, `LoroTree`, and `LoroCounter`
are available as attached or detached containers. The runtime also includes snapshots,
shallow snapshots, checkout and fork, cursors, rich-text deltas, mergeable children,
JSON updates, JSONPath, diffs, events, undo/redo, `Awareness`, and `EphemeralStore`.

## Navigate text by line

`LoroText` builds its line index on the first line query and maintains it through later
edits, imports, and checkouts. Positions use UTF-16 code units, matching the rest of the
text API. A line break is `\n`; `getLine()` removes the preceding `\r` from CRLF text.

```ts
const text = alice.getText("body");

console.log(text.lineCount);
console.log(text.lineStart(10));
console.log(text.lineAt(120));
console.log(text.getLine(10));
```

After an unusually fragmented edit workload, `text.compact()` rebuilds adjacent
physical text spans without changing visible content or CRDT history.

## Read and rewrite the binary format

```ts
import {
  decodeChangeBlock,
  decodeFastUpdates,
  encodeChangeBlock,
  encodeFastUpdates,
} from "loro.js/codec";

const blocks = decodeFastUpdates(bytes);
const rewritten = encodeFastUpdates(
  blocks.map((block) => encodeChangeBlock(decodeChangeBlock(block))),
);
```

The codec entry point also exposes the document envelope, change blocks, state
snapshots, SSTables, serde-columnar data, postcard values, LZ4 blocks, XXHash32,
container IDs, frontiers, version vectors, and primitive byte readers/writers.

## Compatibility status

The following paths are checked against the Rust implementation:

- Current FastUpdates (mode 4) import, export, decode, and re-encode.
- Current FastSnapshot (mode 3), including full and shallow snapshots.
- Map, list, movable-list, text/rich-text, tree, counter, nested-container, and
  mergeable-container state.
- Concurrent Fugue text updates, concurrent container updates, and cursor bytes.
- Rust-parity `UndoManager` (`undo-diff.ts`, `undo-ownership.ts`, `undo-text-styles.ts`,
  `movable-list-undo.ts`): ownership rules, Rule 3 losing concurrent writes, container
  and element remapping, dead-step skipping, checkout fallback, rich-text style
  recovery, reply commits, `groupStart`/`groupEnd`, `maxUndoBytes`/`usedBytes`, and
  multi-peer MovableList identity undo.
- RFC 9535 `JSONPath` parser/evaluator and conservative NFA `subscribeJsonpath()`.
- JSON update import/export, `importBatchDetailed`, `deleteRootContainer`, shallow
  snapshots with critical-root validation, mergeable containers, unknown containers,
  and the postcard Awareness/EphemeralStore protocols (including depth limits,
  saturating `i64` timestamps, FIFO reentrant delivery, and tombstone handling).
- Rust-produced fixtures imported by TypeScript and TypeScript-produced fixtures
  imported by Rust.
- Randomized multi-peer text and rich-text edits run side by side with the
  `loro-crdt` WASM build (`tests/richtext-differential.test.ts`): positions, deletes,
  marks with every expand mode, concurrency, checkout, snapshots, cursors, events,
  `revertTo`, and concurrent undo/redo (`undoParity: true`).
- Dual-runtime parity suites against the compiled `loro-crdt` Node.js WASM build:
  `api-parity`, `container-parity`, `events-diff-parity`, `shallow-import-parity`,
  `import-validation-parity`, `undo-parity`, `jsonpath-parity`, `ephemeral-parity`,
  `differential/movable-list` (10 profiles including multi-peer undo), and
  `differential-fuzz` (all containers in lockstep with Rust).

This is not yet a claim of complete behavioral equivalence with every `loro-crdt`
edge case. Important current limits are:

- Legacy/outdated Loro update and snapshot modes (v0.16 mode 1/2) are not decoded;
  use a current Loro release to migrate them first.
- Encoded updates and snapshots are wire-compatible, but their byte layout is not
  canonical. TypeScript output can differ byte-for-byte and be larger than Rust output.
- WASM/native memory-budget and allocator internals (`fromSnapshotPaged`,
  `setMemoryBudget`, `setGlobalMemoryBudget`, `memoryStats`, `reclaimMemory`,
  `setDecodedValueCacheLimit`, `setJsonCacheEnabled`, `freeHistoryCache`,
  `freeDiffCalculator`, `compactChangeStore`) are not implemented.
- `diff()` and multi-container undo/revert preserve parent-before-child ordering, but
  independent containers at the same depth can appear in a different order than
  Rust's internal `FxHashMap` iteration.
- `subscribeJsonpath()` uses conservative event-path invalidation matching Rust's
  implementation, so its callback can have false positives and can miss mutations
  inside nested filter predicates (for example, `$.items[?@.nested.flag == true].title`
  when `nested.flag` changes).
- `JSONPath` mirrors Rust's current unimplemented errors for `match()`, `search()`,
  and tree length/traversal.

Treat the package as experimental when data can be produced by untrusted or older
clients. Keep a `loro-crdt` interoperability test for the formats and operations your
application depends on.

## Upgrading from 0.2

0.3 reads every document the way Rust (`loro-crdt`) does, including documents
written by 0.2. The data has no version marker, so a document edited only with 0.2
can read differently after the upgrade:

- **Concurrent text inserts.** 0.2 could order an insert after a sibling's subtree
  differently from Rust. 0.3 orders it like Rust, so such a history can give other
  text (`bé9a` in 0.2, `béa9` in 0.3 and Rust).
- **Rich text.** 0.2 counted text positions without a mark's start and end anchors;
  Rust and 0.3 count them. Every insert, delete, and mark op that 0.2 wrote after a
  mark can therefore apply elsewhere (with bold on `ab` in `abcd`, inserting `X` at
  3 and deleting 1 gave `acXd` in 0.2; its ops read as `bXcd` in 0.3 and Rust), and
  styles can cover other text.
- **Cursors.** 0.3 resolves cursors like Rust: a cursor reports its target's own
  offset. A cursor encoded by 0.2 with side 1, or at the end of the text, therefore
  resolves one character earlier, whatever the characters are (on `abc`, the end
  cursor is at 3 in 0.2 and 2 in 0.3; a side-1 cursor on `b` at 2 and 1). Other
  cursors resolve as before. Get new cursors from the upgraded document.
- **`LoroTreeNode` nullable return types.** To match `loro-crdt` WASM,
  `children()`, `index()`, and `getLastMoveId()` now return `| undefined` when a
  node has no children, is deleted, or is missing. Update strict TypeScript
  callers to handle `undefined` explicitly.

Documents also edited by `loro-crdt` peers already disagreed with Rust in these cases;
0.3 makes them agree.

How 0.3 reads data written by 0.2 (measured on the examples above):

| 0.2 data              | 0.3 reads                                                                       |
| --------------------- | ------------------------------------------------------------------------------- |
| Updates, JSON updates | Rust's reading: `béa9`, `bXcd`                                                  |
| Full/shallow snapshot | The 0.2 text (`bé9a`, `acXd`) as current state, but the history reads like Rust |

A document loaded from a 0.2 snapshot therefore holds a current state that its own
history disagrees with. Its current state is safe to read right after the import,
but do not keep using the document: exporting it as updates gives `béa9`, a
replica loaded from updates holds other text and stays different after new edits
(`béQ9aZ` and `béQa9Z`), older versions it checks out are approximate (`acd` for
`abcd`), and a fork can rebuild it from its history, which switches it to Rust's reading.
Exporting a shallow snapshot from it (`export({ mode: "shallow-snapshot" })`) does
the same to the document itself: its current state becomes Rust's reading (`bé9a`
turns into `béa9`). Rust can even show text that matches neither reading after a
checkout there and back.

**Migrate every replica the same way.** Recommended paths:

1. **Keep the content, drop the history (safest).** Read the final state with 0.2,
   after checking out the latest version: `doc.toJSON()`, or `text.toDelta()` for
   rich text. Build one new document from it in 0.3 and share that document with
   every replica. Do not import old updates or snapshots into it. Reading the state
   with 0.3 right after importing a 0.2 snapshot gives the same result only when
   that snapshot is the final version: if updates were stored after it, 0.3 (like
   Rust) reads those updates the Rust way. For a 0.2 snapshot of bold `ab` in
   `abcd` followed by the update that inserted `X` at 3 and deleted 1, 0.2 shows
   `[a]cXd` and 0.3 and Rust show `[bX]cd`; read such data with 0.2.
2. **Keep the history, accept Rust's reading.** Import the 0.2 updates (not
   snapshots) on every replica, and check the content, because it can differ from
   what 0.2 showed.

## Development checks

From this directory:

```sh
pnpm test
pnpm exec tsgo -p tsconfig.json --noEmit
pnpm lint
pnpm build
pnpm fixtures:rewrite
```

From the repository root, the Rust-side compatibility suite is:

```sh
cargo test -p loro --test loro_js_interop
```

The format implementation follows the repository reference in
[`docs/encoding.md`](https://github.com/loro-dev/loro/blob/main/docs/encoding.md).
