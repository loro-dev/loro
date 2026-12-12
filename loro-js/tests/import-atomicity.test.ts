import { describe, expect, test } from "vitest";

import {
  LoroDoc,
  LoroMap,
  LoroText,
  UndoManager,
  VersionVector,
  type JsonSchema,
  type LoroEventBatch,
} from "../src/index";
import {
  assertDocUsable,
  exchangeUpdates,
  makeDoc,
  observeDoc,
} from "./support/test-utils";

/**
 * A failed import or importBatch leaves no trace: value, version, frontiers,
 * pending changes, events and undo are as before, and the document stays
 * usable. Rust's contract: context/import-batch-atomicity.md.
 */

/** Peer 1's list [a, b, c] and a later change by peer 1 that moves `a`. */
function base(): { readonly source: LoroDoc; readonly update: Uint8Array } {
  const source = makeDoc(1);
  const list = source.getMovableList("list");
  for (const value of ["a", "b", "c"]) list.push(value);
  source.commit();
  return { source, update: source.export({ mode: "update" }) };
}

/** A JSON change whose move op names `from`, which may be out of range. */
function forgedMove(source: LoroDoc, from: number): JsonSchema {
  const version = source.oplogVersion();
  source.getMovableList("list").move(0, 2);
  source.commit();
  const json = source.exportJsonUpdates(version);
  const content = json.changes[0]!.ops[0]!.content as { from: number };
  content.from = from;
  return json;
}

/** A detached import only records history, which lets it carry the forged op as binary. */
function forgedUpdate(
  seedBytes: Uint8Array,
  source: LoroDoc,
  counter: number,
): Uint8Array {
  const forged = new LoroDoc();
  forged.import(seedBytes);
  forged.detach();
  forged.importJsonUpdates(forgedMove(source, 9));
  return forged.export({
    mode: "updates-in-range",
    spans: [{ id: { peer: "1", counter }, len: 1 }],
  });
}

describe("import is atomic", () => {
  test("an op that fails while it is applied rolls back history and state", () => {
    const { source, update } = base();
    const target = makeDoc(2);
    target.import(update);
    target.getMovableList("list").push("d");
    target.commit();
    const before = observeDoc(target);
    const events: LoroEventBatch[] = [];
    target.subscribe((event) => events.push(event));

    expect(() => target.importJsonUpdates(forgedMove(source, 9))).toThrow(
      /out of range/u,
    );
    expect(observeDoc(target)).toEqual(before);
    expect(events).toEqual([]);
    assertDocUsable(target);
  });

  test("importBatch applies no blob when one fails", () => {
    const { source, update } = base();
    const target = makeDoc(2);
    target.import(update);
    const before = observeDoc(target);
    const valid = makeDoc(3);
    valid.import(update);
    valid.getMovableList("list").push("valid");
    valid.commit();
    const validUpdate = valid.export({ mode: "update", from: target.oplogVersion() });
    const badUpdate = forgedUpdate(update, source, 3);

    expect(() => target.importBatch([validUpdate, badUpdate])).toThrow(/out of range/u);
    expect(observeDoc(target)).toEqual(before);
    expect(() => target.importBatch([validUpdate, new Uint8Array([1, 2, 3])])).toThrow(
      /too short/u,
    );
    expect(observeDoc(target)).toEqual(before);
    assertDocUsable(target);
  });

  test("a failed import keeps the pending changes it would have unlocked", () => {
    const { source, update } = base();
    const target = makeDoc(2);
    target.import(update);
    const version = source.oplogVersion();
    // The forged move (counter 3) and a valid change after it (counter 4).
    const forged = forgedMove(source, 9);
    source.getMovableList("list").push("later");
    source.commit();
    const later = source.export({
      mode: "updates-in-range",
      spans: [{ id: { peer: "1", counter: 4 }, len: 1 }],
    });
    const pendingStatus = target.import(later);
    expect(pendingStatus.pending).not.toBeNull();
    const before = observeDoc(target);

    expect(() => target.importJsonUpdates(forged)).toThrow(/out of range/u);
    expect(observeDoc(target)).toEqual(before);
    // The pending change is still pending and unlocks once its dependency is valid.
    const honest = makeDoc(1);
    honest.import(update);
    honest.getMovableList("list").move(0, 2);
    honest.commit();
    target.import(
      honest.export({ mode: "update", from: new VersionVector(version.toJSON()) }),
    );
    expect(target.getMovableList("list").toJSON()).toEqual(["b", "c", "a", "later"]);
  });

  test("a checkout that fails keeps the document where it was", () => {
    const { source, update } = base();
    const target = makeDoc(2);
    target.import(update);
    target.detach();
    const before = observeDoc(target);
    // A detached import only touches history; the reattaching checkout applies
    // it and fails. Rust panics here (context/movable-list-op-validation.md).
    target.importJsonUpdates(forgedMove(source, 9));
    expect(() => target.attach()).toThrow(/out of range/u);
    expect(target.isDetached()).toBe(true);
    expect(target.toJSON()).toEqual(before.value);
    expect(target.frontiers()).toEqual(before.frontiers);
  });

  test("a failed snapshot import leaves an empty document empty", () => {
    const { source } = base();
    const snapshot = source.export({ mode: "snapshot" });
    const corrupted = snapshot.slice(0, snapshot.length - 8);
    const target = new LoroDoc();
    const list = target.getMovableList("list");
    expect(() => target.import(corrupted)).toThrow(/checksum/u);
    expect(target.toJSON()).toEqual({ list: [] });
    expect(target.changeCount()).toBe(0);
    expect(list.length).toBe(0);
    target.import(snapshot);
    expect(target.toJSON()).toEqual(source.toJSON());
  });

  test("a failed import into a snapshot-loaded document rolls back its completion", () => {
    const { source, update } = base();
    source.getMovableList("list").push("d");
    source.commit();
    const hydrated = LoroDoc.fromSnapshot(source.export({ mode: "snapshot" }));
    const before = observeDoc(hydrated);
    // Peer 2 has not seen "d", so its move is concurrent with the snapshot and
    // importing it first rebuilds the list from its history
    // (#prepareSnapshotImport).
    const concurrent = makeDoc(2);
    concurrent.import(update);
    concurrent.getMovableList("list").move(2, 0);
    concurrent.commit();
    const concurrentUpdate = concurrent.export({ mode: "update" });
    const badUpdate = forgedUpdate(source.export({ mode: "update" }), source, 4);

    expect(() => hydrated.importBatch([concurrentUpdate, badUpdate])).toThrow(
      /out of range/u,
    );
    expect(observeDoc(hydrated)).toEqual(before);
    hydrated.import(concurrentUpdate);
    const expected = makeDoc(3);
    expected.import(update);
    exchangeUpdates(hydrated, expected);
    expect(hydrated.toJSON()).toEqual(expected.toJSON());
    expect(hydrated.toJSON()).toEqual({ list: ["c", "a", "b", "d"] });
    assertDocUsable(hydrated);
  });

  test("undo is unaffected by a failed import", () => {
    const { source, update } = base();
    const target = makeDoc(2);
    target.import(update);
    const undo = new UndoManager(target, { mergeInterval: 0 });
    target.getMovableList("list").push("mine");
    target.commit();
    expect(() => target.importJsonUpdates(forgedMove(source, 9))).toThrow(
      /out of range/u,
    );
    expect(undo.undo()).toBe(true);
    expect(target.getMovableList("list").toJSON()).toEqual(["a", "b", "c"]);
  });

  test("an import costs the same however many texts a snapshot hydrated", () => {
    /** Best of three runs of 200 one-character imports into a document with n hydrated texts. */
    function importsMs(size: number): number {
      const source = makeDoc(1);
      const items = source.getList("items");
      for (let index = 0; index < size; index += 1) {
        const item = items.insertContainer(index, new LoroMap());
        item.setContainer("title", new LoroText()).insert(0, "t");
      }
      source.commit();
      const target = new LoroDoc();
      // A subscriber hydrates every text, and each becomes a snapshot sequence.
      target.subscribe(() => {});
      target.import(source.export({ mode: "snapshot" }));
      const title = (items.get(0) as LoroMap).get("title") as LoroText;
      const updates: Uint8Array[] = [];
      for (let step = 0; step < 600; step += 1) {
        const version = source.oplogVersion();
        title.insert(0, "x");
        source.commit();
        updates.push(source.export({ mode: "update", from: version }));
      }
      let best = Infinity;
      for (let run = 0; run < 3; run += 1) {
        const started = performance.now();
        for (const update of updates.slice(run * 200, run * 200 + 200)) {
          target.import(update);
        }
        best = Math.min(best, performance.now() - started);
      }
      expect(target.toJSON()).toEqual(source.toJSON());
      return best;
    }
    // Each import copied the table of snapshot sequences to roll it back
    // (16x the texts took about 10x the time).
    const ratio = importsMs(8_000) / importsMs(500);
    expect(ratio).toBeLessThan(4);
  }, 60_000);
});
