# loro-js Differential Tests Against Rust

Verified against code 2026-12-29.

`loro-js/tests/richtext-differential.test.ts` runs random multi-peer Text
scenarios in loro.js and in Rust (`loro-crdt`, nodejs WASM build) side by side
and compares them after every step. It is the check for "does loro.js mean the
same thing as Rust" questions about Text positions, deletes, concurrency,
checkout, snapshots, cursors, and events.

## Running it

1. Build the reference: `pnpm -C crates/loro-wasm build-dev` (or
   `build-release`). The tests load `crates/loro-wasm/nodejs/index.js`, or the
   file named by `LORO_WASM_NODEJS`. Only the nodejs target is needed.
2. `pnpm --dir loro-js test` runs the suite; it is skipped when no build exists.
   Set `LORO_REQUIRE_WASM_REFERENCE=1` to fail instead of skipping.
3. Scale with `LORO_DIFF_SEEDS` (default 40), `LORO_DIFF_STEPS` (default 80),
   and `LORO_DIFF_FIRST_SEED`. 40 × 80 takes a few seconds.

CI runs the loro.js suite with the reference required (`pnpm test-loro-js`, part
of `test-all` after `release-wasm`), so a Rust change that alters Text behavior
also shows up here.

## What a scenario does

`tests/support/richtext-differential.ts` generates plain-data actions from a
seed (`generateActions`), so a failure replays exactly. Each peer exists once
per runtime with the same peer ID. Actions:

- `insert`/`delete` at UTF-16 or UTF-8 boundaries (BMP, CJK, astral, and
  multi-scalar emoji), `mark`/`unmark` with before/after/both/none styles;
- `sync` by binary or JSON updates, within a runtime or crossed (Rust imports
  the loro.js peer's updates and loro.js imports Rust's), so each side reads
  the other's positions;
- `checkout` to two versions in a row, then back to the latest: each is a
  recorded commit version or the version right after a random op, which can
  split a change or an op (a mark with only its start anchor, for example), so
  transitions also run between historical and mid-change versions;
- full and shallow snapshot export from either runtime, imported into both;
  a full snapshot's copies then check out three versions in a row (picked like
  `checkout`'s), diff the last two, and attach, so an imported state moves back
  and forward over elements it already holds. The loro.js diff must turn the
  `from` text into the `to` text; Rust's is only logged, because between
  concurrent versions it can put a style value on the wrong side (seed 162 at
  120 steps, September 29: its diff sets `hl:false` on text its own checkout
  shows with `hl:"x"`);
- movable-list inserts and sets, written by Rust and imported by loro.js. The
  list is not compared; its set ops keep checkouts off the incremental path, so
  they replay the text's records (the path of the `duplicate sequence id`
  regression that seed 19 catches). Moves and deletes are left out: loro.js and
  Rust disagree on such lists (loro-dev/loro#1132), and Rust panics
  (`movable_list_state.rs` "consistency check failed") when it checks out a
  snapshot loro.js wrote with the differing state;
- cursor creation, then cursor resolution after every later step;
- `revertTo` and undo/redo.

After each step it compares the delta (normalized: merged runs, `null`
attributes dropped), UTF-16/Unicode/UTF-8 lengths, cursor positions, and the
atoms of the JSON history (every inserted scalar and mark with its entity
position; Rust groups atoms into ops depending on its encoding state). loro.js
events must rebuild the loro.js state; Rust events are not checked (see below).

`revertTo` must produce the same state on forks of both runtimes, but its ops
may differ, so the replica runs it in one runtime and the other imports the
change. `tests/richtext-differential.test.ts` also runs `undoParity: true`
suites for both rich text and plain text (with `movableList: false`,
`revert: false`, `crossRuntimeSync: false`, `compareOps: false` so peers stay
synchronized step by step); on 2026-12-29, `LORO_DIFF_SEEDS=60` passed 150/150
tests (including 30 rich-text and 30 plain-text concurrent undo/redo seeds).

## Shrinking a failure

`shrinkActions(rust, actions, options)` removes actions while the scenario
still fails with the same first-line message (numbers ignored). A throwaway
Vitest file that calls `generateActions`, `runActions`, and `shrinkActions`
and prints the result is the quickest loop; paste the shrunk action list into a
regression test.

## Rust behaviors the harness works around

WASM builds before loro-dev/loro#1135 had bugs of their own. The harness still
tolerates them, so it also runs against older reference builds:

- A subscribed transaction that merges deletes of astral text could panic with
  "Op/hint length mismatch" (`change_to_diff` in
  `crates/loro-internal/src/txn.rs`). The harness subscribes only to loro.js
  documents.
- `get_text_entity_ranges` advanced the recorded delete `start_id` by the UTF-16
  length of astral text, so Rust could write a delete whose `start_id` names the
  wrong elements; such deletes stay in existing histories (loro-dev/loro#1149).
  Rust applies deletes by position, and so does loro.js
  (`LoroText._deleteTargets`). Rust resolves a deleted cursor target through the
  recorded IDs, so the harness skips cursors Rust cannot resolve.
- Rust's shallow import labels placeholders with the recorded delete IDs, which
  can diverge from its own full-history import when they are wrong. The harness
  compares loro.js with the source document instead.

Checkout after a full snapshot import (`snapshotCheckout`) is on. Checkout into
the retained range of a shallow snapshot (`shallowCheckout`) is off: loro.js
still diverges there when it wrote the snapshot. `#calculateShallowStart` in
`loro-js/src/runtime/document.ts` uses the requested frontiers as the root,
while Rust moves the root back to the nearest critical version, and retained
ops concurrent with a non-critical root do not replay from its state. The
harness visits only a few versions per export and fails 6 of 40 rich and 5 of
20 plain 120-step seeds (September 29). An exhaustive check of every retained
version from every commit root (second review of loro-dev/loro#1136/#1137)
finds most multi-peer histories affected: over half of the non-critical-root
versions diverge, and none with a critical root. The fix is to choose the root
like Rust; it is not done yet.

## Data written by loro.js 0.2

loro.js 0.2 ordered some concurrent text inserts differently from Rust (a
concurrent insert after a sibling's subtree, fixed by loro-dev/loro#1139) and resolved
side-1 and end-of-text cursors one character after their target. Decision (2026-09-28): later versions read all
data with Rust's semantics and add no version marker. The same bytes must mean
the same thing in both runtimes, documents shared with `loro-crdt` peers had
already diverged, and a marker would need a format change that Rust does not
have. The cost falls on documents edited only with 0.2: their history can read
differently, and a replica loaded from a 0.2 snapshot keeps the 0.2 text while
one loaded from updates follows Rust. `README.md` ("Upgrading from 0.2")
describes the migration paths; `tests/legacy-data.test.ts` pins the readings
with fixtures written by `scripts/write-legacy-fixtures.mjs`.
