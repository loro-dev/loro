import { describe, expect, expectTypeOf, test, vi } from "vitest";
import {
  ContainerType,
  encodeChangeBlock,
  encodeDocument,
  encodeFastUpdatesBody,
  EncodeMode,
  type DecodedChange,
  type DecodedOperation,
} from "../src/codec/index";
import {
  Awareness as JsAwareness,
  EphemeralStore as JsEphemeralStore,
  LoroDoc as JsLoroDoc,
  UndoManager as JsUndoManager,
  type ContainerID,
  type LoroList,
  type LoroMap,
  type LoroMovableList,
  type LoroText,
  type LoroTree,
  type Value,
  type ValueWithContainerID,
} from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

function makeFastUpdate(
  changes: readonly DecodedChange[],
  keys: readonly string[] = ["child"],
): Uint8Array {
  const blocks = changes.map((change) => {
    const peerSet = new Set<bigint>([change.id.peer]);
    for (const dep of change.dependencies) peerSet.add(dep.peer);
    return encodeChangeBlock({
      peers: [...peerSet],
      keys: [...keys],
      containers: [],
      positions: [],
      changes: [change],
    });
  });
  return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody(blocks));
}

function makeNestedArrays(nesting: number): unknown {
  let value: unknown = [];
  for (let i = 0; i < nesting; i += 1) {
    value = [value];
  }
  return value;
}

function makeSplitParentCycleBlobs(): [Uint8Array, Uint8Array] {
  const edgeAtoB = makeFastUpdate([
    {
      id: { peer: 1n, counter: 0 },
      dependencies: [],
      lamport: 0,
      timestamp: 0n,
      message: undefined,
      operations: [
        {
          container: {
            kind: "normal",
            peer: 1n,
            counter: 1,
            containerType: ContainerType.Map,
          },
          counter: 0,
          length: 1,
          content: {
            type: "map-insert",
            key: "child",
            value: { type: "container-type", value: 0 },
          },
        },
      ],
    },
  ]);
  const edgeBtoA = makeFastUpdate([
    {
      id: { peer: 1n, counter: 1 },
      dependencies: [{ peer: 1n, counter: 0 }],
      lamport: 1,
      timestamp: 0n,
      message: undefined,
      operations: [
        {
          container: {
            kind: "normal",
            peer: 1n,
            counter: 0,
            containerType: ContainerType.Map,
          },
          counter: 1,
          length: 1,
          content: {
            type: "map-insert",
            key: "child",
            value: { type: "container-type", value: 0 },
          },
        },
      ],
    },
  ]);
  return [edgeAtoB, edgeBtoA];
}

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, LoroMap, UndoManager, EphemeralStore } = engine;

  describe(`${name} PR #1473 review regressions`, () => {
    test("B1: failed applyDiff does not corrupt pending list or movable-list ops", () => {
      for (const kind of ["list", "movable"] as const) {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        const text = doc.getText("t");
        text.insert(0, "x");
        doc.commit();

        const list = kind === "list" ? doc.getList("l") : doc.getMovableList("l");
        list.push("saved");

        expect(() => {
          doc.applyDiff([
            [list.id, { type: "list", diff: [{ retain: 1 }, { insert: ["ghost"] }] }],
            [text.id, { type: "text", diff: [{ delete: 5 }] }],
          ]);
        }).toThrow(/range|bounds|delete|length/iu);

        expect(list.toArray()).toEqual(["saved"]);
        doc.commit();
        const update = doc.export({ mode: "update" });
        const other = new LoroDoc();
        other.import(update);
        expect(other.toJSON()).toEqual({ t: "x", l: ["saved"] });
      }
    });

    test("M1: rollback preserves event recording and undo info for pre-existing edits", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const text = doc.getText("t");
      text.insert(0, "a");
      doc.commit();

      const undo = new UndoManager(doc, { mergeInterval: 0 });
      const deltas: unknown[] = [];
      doc.subscribe((batch) => {
        for (const ev of batch.events) {
          if (ev.diff.type === "text") deltas.push(ev.diff.diff);
        }
      });

      text.insert(1, "b");
      expect(() => {
        doc.applyDiff([
          [
            text.id,
            {
              type: "text",
              diff: [{ insert: "p" }, { delete: 10 }],
            },
          ],
        ]);
      }).toThrow(/range|bounds|delete|length/iu);

      expect(text.toString()).toBe("ab");
      doc.commit();
      expect(deltas).toEqual([[{ retain: 1 }, { insert: "b" }]]);
      expect(undo.undo()).toBe(true);
      expect(text.toString()).toBe("a");
    });

    test("B2: rejects parent-link cycles split across blobs while detached, in batch, and after snapshot", () => {
      const [blob1, blob2] = makeSplitParentCycleBlobs();

      // Detached sequential imports.
      const detached = new LoroDoc();
      detached.detach();
      detached.import(blob1);
      expect(() => detached.import(blob2)).toThrow(/cycle/iu);
      detached.attach();
      const child = detached.getContainerById("cid:0@1:Map" as ContainerID);
      expect(child === undefined || child.isDeleted()).toBe(true);

      // Multi-blob importBatchDetailed.
      const batched = new LoroDoc();
      const detail = batched.importBatchDetailed([blob1, blob2]);
      expect(detail.blobs[0]?.type).toBe("imported");
      expect(detail.blobs[1]?.type).toBe("failed");
      const failedBlob = detail.blobs[1] as { type: "failed"; error: string };
      expect(failedBlob.error).toMatch(/cycle/iu);
      const batchChild = batched.getContainerById("cid:0@1:Map" as ContainerID);
      expect(batchChild === undefined || batchChild.isDeleted()).toBe(true);

      // Cold snapshot containing first edge, followed by second edge.
      const seed = new LoroDoc();
      seed.import(blob1);
      const cold = LoroDoc.fromSnapshot(seed.export({ mode: "snapshot" }));
      expect(() => cold.import(blob2)).toThrow(/cycle/iu);
    });

    test("M3: partial importBatch delivers events for integrated blobs before throwing", () => {
      const validSrc = new LoroDoc();
      validSrc.setPeerId(2);
      validSrc.getText("t").insert(0, "ok");
      validSrc.commit();
      const validBlob = validSrc.export({ mode: "update" });

      const conflictSrc = new LoroDoc();
      conflictSrc.setPeerId(1);
      conflictSrc.getText("other").insert(0, "conflict");
      conflictSrc.commit();
      const conflictBlob = conflictSrc.export({ mode: "update" });

      const dst = new LoroDoc();
      dst.setPeerId(1);
      dst.getText("other").insert(0, "local");
      dst.commit();

      const origins: string[] = [];
      dst.subscribe((batch) => {
        origins.push(batch.by);
      });

      expect(() => dst.importBatch([validBlob, conflictBlob])).toThrow(
        /used|unique|op id/iu,
      );
      expect(dst.getText("t").toString()).toBe("ok");
      expect(origins).toContain("import");
    });

    test("m3: importBatchDetailed([blob]) imports valid single blob", () => {
      const src = new LoroDoc();
      src.setPeerId(2);
      src.getText("t").insert(0, "hi");
      src.commit();
      const blob = src.export({ mode: "update" });

      const dst = new LoroDoc();
      const detail = dst.importBatchDetailed([blob]);
      expect(detail.blobs[0]?.type).toBe("imported");
      expect(dst.getText("t").toString()).toBe("hi");
    });

    test("M4: repopulating deleted roots restores visibility across all read APIs", () => {
      // Variant 1: delete existing root then repopulate.
      const existing = new LoroDoc();
      existing.setPeerId(1);
      const map = existing.getMap("m");
      map.set("a", 1);
      existing.commit();
      existing.deleteRootContainer(map.id);
      expect(existing.toJSON()).toEqual({});
      expect(Object.keys(existing.toContainerTree())).toEqual([]);
      expect(JSON.parse(existing.toContainerTreeJson())).toEqual({});

      map.set("back", 2);
      expect(existing.toJSON()).toEqual({ m: { back: 2 } });
      expect(existing.getShallowValue()).toEqual({ m: map.id });
      expect(Object.keys(existing.toContainerTree())).toEqual(["m"]);
      expect(Object.keys(JSON.parse(existing.toContainerTreeJson()))).toEqual(["m"]);

      // Variant 2: delete root container before acquiring it.
      const fresh = new LoroDoc();
      fresh.setPeerId(1);
      fresh.deleteRootContainer("cid:root-no:Map" as ContainerID);
      expect(fresh.toJSON()).toEqual({});
      expect(fresh.getShallowValue()).toEqual({ no: "cid:root-no:Map" });
      expect(Object.keys(fresh.toContainerTree())).toEqual([]);

      const acquired = fresh.getMap("no");
      expect(fresh.toJSON()).toEqual({});
      expect(fresh.getShallowValue()).toEqual({ no: "cid:root-no:Map" });
      expect(Object.keys(fresh.toContainerTree())).toEqual([]);

      acquired.set("k", 1);
      expect(fresh.toJSON()).toEqual({ no: { k: 1 } });
      expect(fresh.getShallowValue()).toEqual({ no: "cid:root-no:Map" });
      expect(Object.keys(fresh.toContainerTree())).toEqual(["no"]);
      expect(Object.keys(JSON.parse(fresh.toContainerTreeJson()))).toEqual(["no"]);

      acquired.delete("k");
      expect(fresh.toJSON()).toEqual({});
      expect(fresh.getShallowValue()).toEqual({ no: "cid:root-no:Map" });
      expect(Object.keys(fresh.toContainerTree())).toEqual([]);
    });

    test("M5: JSONPath hydrates lazily loaded nested maps before reading", () => {
      const src = new LoroDoc();
      const inner = src.getMap("m").setContainer("inner", new LoroMap());
      inner.set("k", 2);
      inner.set("nil", null);

      const loaded = LoroDoc.fromSnapshot(src.export({ mode: "snapshot" }));
      expect(loaded.JSONPath("$.m.inner.k")).toEqual([2]);
      expect(loaded.JSONPath("$.m.inner.nil")).toEqual([null]);
      expect(loaded.JSONPath("$.m.inner.missing")).toEqual([]);
    });

    test("M6: negative maxUndoSteps and maxUndoBytes do not hang", () => {
      const d1 = new LoroDoc();
      const u1 = new UndoManager(d1, { maxUndoSteps: -1 });
      d1.getText("t").insert(0, "x");
      d1.commit();
      expect(u1.canUndo()).toBe(false);

      const d2 = new LoroDoc();
      const u2 = new UndoManager(d2, { maxUndoBytes: -1 });
      d2.getText("t").insert(0, "x");
      d2.commit();
      expect(u2.canUndo()).toBe(true);
    });

    test("M7: reused long text op mismatch is detected in linear time", () => {
      const n = 8000;
      const prefix = "a".repeat(n - 1);
      const src = new LoroDoc();
      src.setPeerId(1);
      src.getText("t").insert(0, `${prefix}X`);
      src.commit();
      const blob = src.export({ mode: "update" });

      const dst = new LoroDoc();
      dst.setPeerId(1);
      dst.getText("t").insert(0, `${prefix}Y`);
      dst.commit();

      const start = performance.now();
      let errMsg = "";
      try {
        dst.import(blob);
      } catch (err) {
        errMsg = err instanceof Error ? err.message : String(err);
      }
      const elapsed = performance.now() - start;
      expect(errMsg).toContain(`ID ${n - 1}@1`);
      expect(elapsed).toBeLessThan(name === "loro.js" ? 100 : 10_000);
    });

    test("M8: maxUndoBytes accounts for large binary and nested metadata", () => {
      const doc = new LoroDoc();
      const undo = new UndoManager(doc, {
        mergeInterval: 0,
        onPush: () => ({
          value: {
            buf: new Uint8Array(100_000),
            nested: [{ s: "hello" }],
          },
        }),
      });
      doc.getText("t").insert(0, "a");
      doc.commit();
      expect(undo.usedBytes()).toBeGreaterThan(100_000);
      undo.setMaxUndoBytes(3000);
      expect(undo.canUndo()).toBe(false);
    });

    test("M9: indexed rich-text undo handles large styled docs and complex provenance", () => {
      // Large uniformly styled text: tiny insert + undo and tiny mark + undo.
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        const text = doc.getText("t");
        text.insert(0, "a".repeat(20_000));
        text.mark({ start: 0, end: 20_000 }, "bold", true);
        doc.commit();

        const undo = new UndoManager(doc, { mergeInterval: 0 });
        const t0 = performance.now();
        text.insert(10_000, "Z");
        doc.commit();
        expect(undo.undo()).toBe(true);
        expect(text.length).toBe(20_000);
        expect(text.toDelta()).toEqual([
          { insert: "a".repeat(20_000), attributes: { bold: true } },
        ]);

        text.mark({ start: 100, end: 105 }, "italic", true);
        doc.commit();
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "a".repeat(20_000), attributes: { bold: true } },
        ]);
        expect(performance.now() - t0).toBeLessThan(name === "loro.js" ? 250 : 10_000);
      }

      // Restored style provenance chain (double undo of overlapping marks).
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        doc.configTextStyle({ color: { expand: "after" } });
        const text = doc.getText("t");
        text.insert(0, "abcdef");
        doc.commit();
        const undo = new UndoManager(doc, { mergeInterval: 0 });
        text.mark({ start: 1, end: 5 }, "color", "red");
        doc.commit();
        text.mark({ start: 2, end: 4 }, "color", "blue");
        doc.commit();
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "a" },
          { insert: "bcde", attributes: { color: "red" } },
          { insert: "f" },
        ]);
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([{ insert: "abcdef" }]);
      }

      // #1009 concurrent insert inside style anchors + #1229 collaborator overwrite.
      {
        const a = new LoroDoc();
        a.setPeerId(1);
        const b = new LoroDoc();
        b.setPeerId(2);
        a.getText("t").insert(0, "abcd");
        a.commit();
        b.import(a.export({ mode: "snapshot" }));

        const undoA = new UndoManager(a, { mergeInterval: 0 });
        a.getText("t").mark({ start: 0, end: 4 }, "bold", true);
        a.commit();

        b.getText("t").insert(2, "X");
        b.commit();
        a.import(b.export({ mode: "update", from: a.oplogVersion() }));

        b.getText("t").mark({ start: 1, end: 3 }, "bold", false);
        b.commit();
        a.import(b.export({ mode: "update", from: a.oplogVersion() }));

        expect(undoA.undo()).toBe(true);
        expect(a.getText("t").toDelta()).toEqual([
          { insert: "a" },
          { insert: "bX", attributes: { bold: false } },
          { insert: "cd" },
        ]);
      }
    });

    test("M10: toContainerTreeSlice returns exact range on large list and movable list", () => {
      for (const kind of ["list", "movable"] as const) {
        const doc = new LoroDoc();
        const list = kind === "list" ? doc.getList("l") : doc.getMovableList("l");
        for (let i = 0; i < 20_000; i += 1) {
          list.push(i);
        }
        const empty = list.toContainerTreeSlice(0, 0);
        expect(empty.start).toBe(0);
        expect(empty.totalLength).toBe(20_000);
        expect(empty.items).toEqual([]);

        const slice = list.toContainerTreeSlice(10_000, 10_005);
        expect(slice.start).toBe(10_000);
        expect(slice.totalLength).toBe(20_000);
        expect(slice.items).toEqual([
          { type: "Value", value: 10_000 },
          { type: "Value", value: 10_001 },
          { type: "Value", value: 10_002 },
          { type: "Value", value: 10_003 },
          { type: "Value", value: 10_004 },
        ]);
      }
    });

    test("m1: JSONPath treats user object with kind loro-doc-root as plain data", () => {
      const doc = new LoroDoc();
      doc.getMap("m").set("obj", { kind: "loro-doc-root", val: 42 });
      expect(doc.JSONPath("$.m.obj.val")).toEqual([42]);
    });

    test("m2: JSONPath compares supplementary Unicode strings in scalar/UTF-8 order", () => {
      const doc = new LoroDoc();
      doc.getList("l").push("😀");
      expect(doc.JSONPath('$.l[?@ > "\\uE000"]')).toEqual(["😀"]);
      expect(doc.JSONPath('$.l[?@ < "\\uE000"]')).toEqual([]);
    });

    test("m4: EphemeralStore and Awareness align depth limits and keep set atomic", () => {
      const ok512 = makeNestedArrays(511); // 512 nested arrays
      const over513 = makeNestedArrays(512); // 513 nested arrays

      const e1 = new EphemeralStore();
      e1.set("ok", ok512 as Value);
      const okBytes = e1.encodeAll();
      const e2 = new EphemeralStore();
      e2.apply(okBytes);
      expect(e2.get("ok")).toEqual(ok512);

      e1.set("over", over513 as Value);
      const overBytes = e1.encodeAll();
      expect(() => e2.apply(overBytes)).toThrow(/deep|depth|serde|decode/iu);
    });

    test("N1: subscribeJsonpath shares upstream nested-predicate miss limitation", () => {
      const doc = new LoroDoc();
      const item = doc.getList("items").insertContainer(0, new LoroMap());
      const nested = item.setContainer("nested", new LoroMap());
      nested.set("flag", false);
      item.set("title", "yes");
      doc.commit();

      let calls = 0;
      doc.subscribeJsonpath("$.items[?@.nested.flag == true].title", () => {
        calls += 1;
      });
      expect(doc.JSONPath("$.items[?@.nested.flag == true].title")).toEqual([]);
      nested.set("flag", true);
      doc.commit();
      expect(doc.JSONPath("$.items[?@.nested.flag == true].title")).toEqual(["yes"]);
      expect(calls).toBe(0);
    });

    test("B3: undoing deleted plain roots restores the root without skipping to earlier edits", () => {
      for (const kind of [
        "Text",
        "List",
        "Map",
        "Counter",
        "MovableList",
        "Tree",
      ] as const) {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        let rootId: ContainerID;
        let expected: unknown;
        if (kind === "Text") {
          const c = doc.getText("x");
          c.insert(0, "hi");
          rootId = c.id;
          expected = "hi";
        } else if (kind === "List") {
          const c = doc.getList("x");
          c.push(1);
          rootId = c.id;
          expected = [1];
        } else if (kind === "Map") {
          const c = doc.getMap("x");
          c.set("k", 1);
          rootId = c.id;
          expected = { k: 1 };
        } else if (kind === "Counter") {
          const c = doc.getCounter("x");
          c.increment(5);
          rootId = c.id;
          expected = 5;
        } else if (kind === "MovableList") {
          const c = doc.getMovableList("x");
          c.push(1);
          rootId = c.id;
          expected = [1];
        } else {
          const c = doc.getTree("x");
          const node = c.createNode();
          rootId = c.id;
          expected = [
            {
              id: node.id,
              parent: null,
              index: 0,
              fractional_index: node.fractionalIndex(),
              meta: {},
              children: [],
            },
          ];
        }
        doc.commit();
        const fBefore = doc.frontiers();

        const undo = new UndoManager(doc, { mergeInterval: 0 });
        doc.getText("other").insert(0, "keep");
        doc.commit();

        doc.deleteRootContainer(rootId);
        doc.commit();

        expect(undo.undo()).toBe(true);
        expect(doc.getText("other").toString()).toBe("keep");
        expect(doc.toJSON().x).toEqual(expected);
        expect(fBefore.length).toBe(1);
      }

      // diff across deleteRootContainer for Map.
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        const map = doc.getMap("x");
        map.set("k", 1);
        doc.commit();
        const fKeep = doc.frontiers();
        doc.deleteRootContainer(map.id);
        doc.commit();
        const fAfter = doc.frontiers();
        expect(doc.diff(fKeep, fAfter)).toEqual([[map.id, { type: "map", updated: {} }]]);
        expect(doc.diff(fAfter, fKeep)).toEqual([
          [map.id, { type: "map", updated: { k: 1 } }],
        ]);
      }

      // Repopulating a deleted map, undoing, and redoing preserves the map.
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const map = doc.getMap("m");
      map.set("a", 1);
      doc.commit();
      doc.deleteRootContainer(map.id);
      doc.commit();
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      map.set("back", 2);
      doc.commit();
      expect(undo.undo()).toBe(true);
      expect(doc.toJSON()).toEqual({});
      expect(undo.redo()).toBe(true);
      expect(doc.toJSON()).toEqual({ m: { back: 2 } });
    });

    test("M11: overlapping style marks support full repeated undo/redo cycles", () => {
      // 2, 3, and 4 full-range overlapping marks.
      for (const values of [
        ["a", "b"],
        ["a", "b", "c"],
        ["a", "b", "c", "d"],
      ]) {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        const text = doc.getText("t");
        text.insert(0, "abc");
        doc.commit();
        const undo = new UndoManager(doc, { mergeInterval: 0 });
        for (const v of values) {
          text.mark({ start: 0, end: 3 }, "bold", v);
          doc.commit();
        }
        for (let cycle = 0; cycle < 2; cycle += 1) {
          for (let i = values.length - 1; i >= 0; i -= 1) {
            expect(undo.undo()).toBe(true);
            const expected =
              i === 0
                ? [{ insert: "abc" }]
                : [{ insert: "abc", attributes: { bold: values[i - 1] } }];
            expect(text.toDelta()).toEqual(expected);
          }
          for (let i = 0; i < values.length; i += 1) {
            expect(undo.redo()).toBe(true);
            expect(text.toDelta()).toEqual([
              { insert: "abc", attributes: { bold: values[i] } },
            ]);
          }
        }
      }

      // Partial-range overlapping marks + unmark + equal-value mark.
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const text = doc.getText("t");
      text.insert(0, "abcdef");
      doc.commit();
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      text.mark({ start: 0, end: 6 }, "bold", "a");
      doc.commit();
      text.mark({ start: 1, end: 5 }, "bold", "b");
      doc.commit();
      text.mark({ start: 2, end: 4 }, "bold", "b");
      doc.commit();
      text.mark({ start: 2, end: 4 }, "bold", null);
      doc.commit();

      const snap0 = [{ insert: "abcdef" }];
      const snap1 = [{ insert: "abcdef", attributes: { bold: "a" } }];
      const snap2 = [
        { insert: "a", attributes: { bold: "a" } },
        { insert: "bcde", attributes: { bold: "b" } },
        { insert: "f", attributes: { bold: "a" } },
      ];
      const snap4 = [
        { insert: "a", attributes: { bold: "a" } },
        { insert: "b", attributes: { bold: "b" } },
        { insert: "cd" },
        { insert: "e", attributes: { bold: "b" } },
        { insert: "f", attributes: { bold: "a" } },
      ];

      expect(text.toDelta()).toEqual(snap4);
      expect(undo.undo()).toBe(true);
      expect(text.toDelta()).toEqual(snap2);
      expect(undo.undo()).toBe(true);
      expect(text.toDelta()).toEqual(snap1);
      expect(undo.undo()).toBe(true);
      expect(text.toDelta()).toEqual(snap0);
      expect(undo.redo()).toBe(true);
      expect(text.toDelta()).toEqual(snap1);
      expect(undo.redo()).toBe(true);
      expect(text.toDelta()).toEqual(snap2);
      expect(undo.redo()).toBe(true);
      expect(text.toDelta()).toEqual(snap4);
    });

    test("M12: identical astral Unicode history with different op segmentation imports in linear time", () => {
      const count = 16_000;
      const singleOpDoc = new LoroDoc();
      singleOpDoc.setPeerId(1);
      singleOpDoc.getText("t").insert(0, "😀".repeat(count));
      singleOpDoc.commit();

      const segmentedOps: DecodedOperation[] = [];
      for (let i = 0; i < count; i += 1) {
        segmentedOps.push({
          container: { kind: "root", name: "t", containerType: ContainerType.Text },
          counter: i,
          length: 1,
          content: { type: "text-insert", position: i, value: "😀" },
        });
      }
      const segmentedBlob = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: segmentedOps,
          },
        ],
        [],
      );

      const start = performance.now();
      singleOpDoc.import(segmentedBlob);
      const elapsed = performance.now() - start;
      expect(singleOpDoc.getText("t").length).toBe(count * 2);
      expect(elapsed).toBeLessThan(name === "loro.js" ? 250 : 10_000);
    });

    test("m6: mergeInterval handles Infinity, negative/NaN, and fractional values like WASM", () => {
      const check = (mergeInterval: number, expectedAfterOneUndo: string): void => {
        const doc = new LoroDoc();
        const undo = new UndoManager(doc, { mergeInterval });
        doc.getText("t").insert(0, "a");
        doc.commit();
        doc.getText("t").insert(1, "b");
        doc.commit();
        expect(undo.undo()).toBe(true);
        expect(doc.getText("t").toString()).toBe(expectedAfterOneUndo);
      };
      check(Infinity, "");
      check(-Infinity, "a");
      check(Number.NaN, "a");
      check(-1, "a");
      check(0, "a");
      check(0.9, "a");
      check(5000.9, "");
    });

    test("M15: undo restores exact formatting on reinserted characters", () => {
      // Astra Round 3 exact reproduction + repeated undo/redo cycles.
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        const text = doc.getText("t");
        text.insert(0, "abc");
        doc.commit();

        const undo = new UndoManager(doc, { mergeInterval: 0 });
        text.mark({ start: 0, end: 1 }, "bold", true);
        doc.commit();
        text.mark({ start: 0, end: 3 }, "bold", true);
        doc.commit();
        text.delete(1, 1);
        doc.commit();

        for (let cycle = 0; cycle < 2; cycle += 1) {
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual([{ insert: "abc", attributes: { bold: true } }]);
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual([
            { insert: "a", attributes: { bold: true } },
            { insert: "bc" },
          ]);
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual([{ insert: "abc" }]);

          expect(undo.redo()).toBe(true);
          expect(text.toDelta()).toEqual([
            { insert: "a", attributes: { bold: true } },
            { insert: "bc" },
          ]);
          expect(undo.redo()).toBe(true);
          expect(text.toDelta()).toEqual([{ insert: "abc", attributes: { bold: true } }]);
          expect(undo.redo()).toBe(true);
          expect(text.toDelta()).toEqual([{ insert: "ac", attributes: { bold: true } }]);
        }
      }

      // context/undo-text-styles.md restored-mark copy case.
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        doc.configTextStyle({ color: { expand: "after" } });
        const text = doc.getText("t");
        text.insert(0, "ab");
        doc.commit();

        const undo = new UndoManager(doc, { mergeInterval: 0 });
        text.mark({ start: 0, end: 1 }, "color", "red");
        doc.commit();
        text.mark({ start: 0, end: 2 }, "color", "red");
        doc.commit();
        text.delete(1, 1);
        doc.commit();
        text.mark({ start: 0, end: 1 }, "color", "green");
        doc.commit();

        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([{ insert: "a", attributes: { color: "red" } }]);
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([{ insert: "ab", attributes: { color: "red" } }]);
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "a", attributes: { color: "red" } },
          { insert: "b" },
        ]);
        expect(undo.redo()).toBe(true);
        expect(text.toDelta()).toEqual([{ insert: "ab", attributes: { color: "red" } }]);
      }
    });

    test("M16: identical astral Unicode history split across many changes imports cleanly", () => {
      const count = 4_000;
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "😀".repeat(count));
      doc.commit();

      const changes: DecodedChange[] = [];
      for (let i = 0; i < count; i += 1) {
        changes.push({
          id: { peer: 1n, counter: i },
          dependencies: i === 0 ? [] : [{ peer: 1n, counter: i - 1 }],
          lamport: i,
          timestamp: 0n,
          message: undefined,
          operations: [
            {
              container: { kind: "root", name: "t", containerType: ContainerType.Text },
              counter: i,
              length: 1,
              content: { type: "text-insert", position: i, value: "😀" },
            },
          ],
        });
      }
      const blob = makeFastUpdate(changes, []);
      doc.import(blob);
      expect(doc.getText("t").length).toBe(count * 2);
    });

    test("m7: contiguous delete comparison stays O(1) and catches opposite-direction mismatch", () => {
      const n = 1_000_000;
      const deleteOp = (length: bigint, position: number, startCounter: number) =>
        makeFastUpdate(
          [
            {
              id: { peer: 1n, counter: n },
              dependencies: [{ peer: 1n, counter: n - 1 }],
              lamport: n,
              timestamp: 0n,
              message: undefined,
              operations: [
                {
                  container: {
                    kind: "root",
                    name: "t",
                    containerType: ContainerType.Text,
                  },
                  counter: n,
                  length: Number(length < 0n ? -length : length),
                  content: {
                    type: "text-delete",
                    position,
                    length,
                    startId: { peer: 1n, counter: startCounter },
                  },
                },
              ],
            },
          ],
          [],
        );

      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "a".repeat(n));
      doc.commit();
      const sameDelete = deleteOp(BigInt(n), 0, 0);
      doc.import(sameDelete);
      const t0 = performance.now();
      doc.import(sameDelete);
      expect(performance.now() - t0).toBeLessThan(name === "loro.js" ? 25 : 1_000);

      // Opposite-direction contiguous delete (length 2) matches atom 0 and diverges at ctr + 1.
      const d2 = new LoroDoc();
      d2.setPeerId(1);
      d2.getText("t").insert(0, "abc");
      d2.commit();
      const delAt = (length: bigint, position: number, startCounter: number) =>
        makeFastUpdate(
          [
            {
              id: { peer: 1n, counter: 3 },
              dependencies: [{ peer: 1n, counter: 2 }],
              lamport: 3,
              timestamp: 0n,
              message: undefined,
              operations: [
                {
                  container: {
                    kind: "root",
                    name: "t",
                    containerType: ContainerType.Text,
                  },
                  counter: 3,
                  length: Number(length < 0n ? -length : length),
                  content: {
                    type: "text-delete",
                    position,
                    length,
                    startId: { peer: 1n, counter: startCounter },
                  },
                },
              ],
            },
          ],
          [],
        );
      d2.import(delAt(2n, 1, 1));
      let errMsg = "";
      try {
        d2.import(delAt(-2n, 1, 0));
      } catch (err) {
        errMsg = err instanceof Error ? err.message : String(err);
      }
      expect(errMsg).toContain("ID 4@1");

      // Single-atom reversed delete matches forward length-1 delete.
      const d1 = new LoroDoc();
      d1.setPeerId(1);
      d1.getText("t").insert(0, "a");
      d1.commit();
      d1.import(
        makeFastUpdate(
          [
            {
              id: { peer: 1n, counter: 1 },
              dependencies: [{ peer: 1n, counter: 0 }],
              lamport: 1,
              timestamp: 0n,
              message: undefined,
              operations: [
                {
                  container: {
                    kind: "root",
                    name: "t",
                    containerType: ContainerType.Text,
                  },
                  counter: 1,
                  length: 1,
                  content: {
                    type: "text-delete",
                    position: 0,
                    length: 1n,
                    startId: { peer: 1n, counter: 0 },
                  },
                },
              ],
            },
          ],
          [],
        ),
      );
      d1.import(
        makeFastUpdate(
          [
            {
              id: { peer: 1n, counter: 1 },
              dependencies: [{ peer: 1n, counter: 0 }],
              lamport: 1,
              timestamp: 0n,
              message: undefined,
              operations: [
                {
                  container: {
                    kind: "root",
                    name: "t",
                    containerType: ContainerType.Text,
                  },
                  counter: 1,
                  length: 1,
                  content: {
                    type: "text-delete",
                    position: 0,
                    length: -1n,
                    startId: { peer: 1n, counter: 0 },
                  },
                },
              ],
            },
          ],
          [],
        ),
      );
      expect(d1.getText("t").toString()).toBe("");
    });

    test("B4: undo preserves collaborator formatting on restored text (including shifted remote overwrites)", () => {
      const send = (
        from: InstanceType<typeof LoroDoc>,
        to: InstanceType<typeof LoroDoc>,
      ) => {
        to.import(from.export({ mode: "update", from: to.oplogVersion() }));
      };
      const makePair = (
        expand: "none" | "before" | "after" | "both",
        initial: string,
      ) => {
        const a = new LoroDoc();
        const b = new LoroDoc();
        a.setPeerId(1);
        b.setPeerId(2);
        a.configTextStyle({ p: { expand }, q: { expand: "before" } });
        b.configTextStyle({ p: { expand }, q: { expand: "before" } });
        a.getText("text").insert(0, initial);
        a.commit();
        send(a, b);
        return { a, b };
      };

      // 1. Astra Round 4 exact reproduction + sync A -> B.
      {
        const { a, b } = makePair("none", "ab");
        const text = a.getText("text");
        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 0, end: 2 }, "p", "red");
        a.commit();
        send(a, b);
        b.getText("text").mark({ start: 1, end: 2 }, "p", "blue");
        b.commit();
        send(b, a);
        text.delete(1, 1);
        a.commit();
        expect(undo.undo()).toBe(true);
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "a" },
          { insert: "b", attributes: { p: "blue" } },
        ]);
        send(a, b);
        expect(b.getText("text").toDelta()).toEqual(text.toDelta());
      }

      // 2. Rust undo_on_a_reinserted_character_keeps_a_shifted_remote_overwrite.
      {
        const { a, b } = makePair("none", "ab");
        const text = a.getText("text");
        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 0, end: 2 }, "p", "red");
        a.commit();
        send(a, b);
        b.getText("text").mark({ start: 1, end: 2 }, "p", "blue");
        b.commit();
        send(b, a);
        text.delete(1, 1);
        a.commit();
        expect(undo.undo()).toBe(true);
        send(a, b);
        b.getText("text").insert(0, "🐈");
        b.commit();
        send(b, a);
        const shifted = text.toDelta();
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "🐈a" },
          { insert: "b", attributes: { p: "blue" } },
        ]);
        expect(undo.redo()).toBe(true);
        expect(text.toDelta()).toEqual(shifted);
      }

      // 3. Rust undo_of_a_mark_keeps_a_later_remote_style_on_original_and_restored_chars.
      {
        const { a, b } = makePair("none", "#ab#");
        const text = a.getText("text");
        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 1, end: 3 }, "p", "red");
        a.commit();
        text.delete(2, 1);
        a.commit();
        expect(undo.undo()).toBe(true);
        send(a, b);
        b.getText("text").mark({ start: 1, end: 3 }, "p", "blue");
        b.commit();
        send(b, a);
        const blue = b.getText("text").toDelta();
        undo.undo();
        expect(text.toDelta()).toEqual(blue);
        send(a, b);
        expect(b.getText("text").toDelta()).toEqual(blue);
      }

      // 4. Rust undo_after_an_excluded_unmark_and_reinsertion_keeps_a_remote_overwrite.
      {
        const { a, b } = makePair("none", "ab");
        const text = a.getText("text");
        text.mark({ start: 0, end: 2 }, "p", "green");
        a.commit();
        const undo = new UndoManager(a, { mergeInterval: 0 });
        undo.addExcludeOriginPrefix("sys");
        undo.groupStart();
        text.mark({ start: 0, end: 2 }, "q", true);
        a.commit();
        text.mark({ start: 0, end: 2 }, "p", "red");
        a.commit();
        undo.groupEnd();

        text.unmark({ start: 0, end: 2 }, "p");
        a.setNextCommitOrigin("sys:style");
        a.commit();
        send(a, b);
        b.getText("text").mark({ start: 1, end: 2 }, "p", "blue");
        b.commit();
        send(b, a);

        const before = text.toDelta();
        text.delete(0, 2);
        a.commit();
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual(before);
        send(a, b);
        b.getText("text").insert(0, "🐈");
        b.commit();
        send(b, a);

        const shifted = text.toDelta();
        for (let cycle = 0; cycle < 2; cycle += 1) {
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual([
            { insert: "🐈" },
            { insert: "a", attributes: { p: "green" } },
            { insert: "b", attributes: { p: "blue" } },
          ]);
          expect(undo.redo()).toBe(true);
          expect(text.toDelta()).toEqual(shifted);
        }
        send(a, b);
        expect(b.getText("text").toDelta()).toEqual(shifted);
      }

      // 5. Rust skipped_local_style_does_not_claim_a_matching_remote_color_after_catch_up.
      const cases: readonly (readonly [
        boolean,
        string,
        readonly [number, number],
        boolean,
      ])[] = [
        [false, "blue", [0, 3], false],
        [true, "blue", [0, 3], false],
        [false, "red", [0, 3], false],
        [true, "red", [0, 3], false],
        [false, "red", [1, 2], false],
        [true, "red", [1, 2], true],
        [false, "red", [0, 1], true],
      ];
      for (const [delayed, color, skipped, other] of cases) {
        const { a, b } = makePair("none", "abc");
        const text = a.getText("text");
        if (other) {
          const c = new LoroDoc();
          c.setPeerId(3);
          c.configTextStyle({ p: { expand: "none" }, q: { expand: "before" } });
          send(a, c);
          c.getText("text").mark({ start: 0, end: 3 }, "p", "green");
          c.commit();
          send(c, a);
        } else {
          text.mark({ start: 0, end: 3 }, "p", "green");
          a.commit();
        }
        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 0, end: 3 }, "p", "red");
        a.commit();
        undo.pause();
        text.mark({ start: skipped[0], end: skipped[1] }, "p", "blue");
        a.commit();
        undo.resume();
        send(a, b);
        b.getText("text").mark({ start: 1, end: 2 }, "p", "yellow");
        b.commit();
        b.getText("text").mark({ start: 1, end: 2 }, "p", color);
        b.commit();

        if (delayed) {
          undo.pause();
          a.detach();
        }
        send(b, a);
        if (delayed) {
          a.attach();
        }
        const before = text.toDelta();
        text.delete(1, 1);
        if (delayed) {
          undo.resume();
        }
        a.commit();
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual(before);
        expect(undo.undo()).toBe(true);
        expect(text.toDelta()).toEqual([
          { insert: "a", attributes: { p: "green" } },
          { insert: "b", attributes: { p: color } },
          { insert: "c", attributes: { p: "green" } },
        ]);
        expect(undo.redo()).toBe(true);
        expect(text.toDelta()).toEqual(before);
      }
    });

    test("M17: paused and excluded local formatting matches across restored and original characters", () => {
      // Astra Round 4 reproduction without deletion (and redo).
      {
        const doc = new LoroDoc();
        doc.setPeerId(1);
        doc.configTextStyle({ p: { expand: "none" } });
        const text = doc.getText("t");
        text.insert(0, "ab");
        doc.commit();
        const plain = text.toDelta();

        const undo = new UndoManager(doc, { mergeInterval: 0 });
        text.mark({ start: 0, end: 2 }, "p", "red");
        doc.commit();
        undo.pause();
        text.mark({ start: 0, end: 2 }, "p", "blue");
        doc.commit();
        undo.resume();
        const blue = text.toDelta();

        for (let cycle = 0; cycle < 2; cycle += 1) {
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual(plain);
          expect(undo.redo()).toBe(true);
          expect(text.toDelta()).toEqual(blue);
        }
      }

      // Rust undo_of_a_mark_treats_a_later_local_style_the_same_on_restored_chars.
      for (const paused of [false, true]) {
        for (const deleted of [1, 2]) {
          const doc = new LoroDoc();
          doc.setPeerId(1);
          doc.configTextStyle({ p: { expand: "none" }, q: { expand: "before" } });
          const text = doc.getText("text");
          text.insert(0, "#ab#");
          doc.commit();
          const plain = text.toDelta();
          const undo = new UndoManager(doc, { mergeInterval: 0 });
          undo.addExcludeOriginPrefix("sys");
          text.mark({ start: 1, end: 3 }, "p", "red");
          doc.commit();
          const red = text.toDelta();
          text.delete(deleted, 1);
          doc.commit();
          expect(undo.undo()).toBe(true);
          expect(text.toDelta()).toEqual(red);

          if (paused) undo.pause();
          text.mark({ start: 1, end: 3 }, "p", "blue");
          if (!paused) doc.setNextCommitOrigin("sys:style");
          doc.commit();
          if (paused) undo.resume();
          const blue = text.toDelta();

          for (let cycle = 0; cycle < 2; cycle += 1) {
            expect(undo.undo()).toBe(true);
            expect(text.toDelta()).toEqual(plain);
            expect(undo.redo()).toBe(true);
            expect(text.toDelta()).toEqual(blue);
          }
        }
      }

      // Rust undo_keeps_a_skipped_style_outside_the_range_it_changed.
      for (const grouped of [false, true]) {
        for (const paused of [false, true]) {
          const doc = new LoroDoc();
          doc.setPeerId(1);
          doc.configTextStyle({ p: { expand: "none" }, q: { expand: "before" } });
          const text = doc.getText("text");
          text.insert(0, "ab");
          text.mark({ start: 0, end: 2 }, "p", "green");
          doc.commit();
          const undo = new UndoManager(doc, { mergeInterval: 0 });
          undo.addExcludeOriginPrefix("sys");
          if (grouped) {
            undo.groupStart();
            text.mark({ start: 1, end: 2 }, "p", "red");
            doc.commit();
          }
          text.mark({ start: 0, end: 2 }, "q", true);
          doc.commit();
          if (grouped) undo.groupEnd();
          if (paused) undo.pause();
          text.mark({ start: 0, end: 2 }, "p", "blue");
          if (!paused) doc.setNextCommitOrigin("sys:paint");
          doc.commit();
          if (paused) undo.resume();

          const blue = text.toDelta();
          let deletedUndoOk = true;
          let afterDeleteUndo = blue;
          if (grouped) {
            text.delete(0, 1);
            doc.commit();
            deletedUndoOk = undo.undo();
            afterDeleteUndo = text.toDelta();
          }
          expect(deletedUndoOk).toBe(true);
          expect(afterDeleteUndo).toEqual(blue);
          const expected = grouped
            ? [
                { insert: "a", attributes: { p: "blue" } },
                { insert: "b", attributes: { p: "green" } },
              ]
            : [{ insert: "ab", attributes: { p: "blue" } }];

          for (let cycle = 0; cycle < 2; cycle += 1) {
            expect(undo.undo()).toBe(true);
            expect(text.toDelta()).toEqual(expected);
            expect(undo.redo()).toBe(true);
            expect(text.toDelta()).toEqual(blue);
          }
        }
      }
    });

    test("M18: alternating-order astral Unicode history is accepted", () => {
      const count = 1_000;
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "😀".repeat(count));
      doc.commit();

      const changes: DecodedChange[] = [];
      for (let i = 0; i < count; i += 1) {
        changes.push({
          id: { peer: 1n, counter: i },
          dependencies: i === 0 ? [] : [{ peer: 1n, counter: i - 1 }],
          lamport: i,
          timestamp: 0n,
          message: undefined,
          operations: [
            {
              container: { kind: "root", name: "t", containerType: ContainerType.Text },
              counter: i,
              length: 1,
              content: { type: "text-insert", position: i, value: "😀" },
            },
          ],
        });
      }
      const alternating: DecodedChange[] = [];
      let lo = 0;
      let hi = changes.length - 1;
      while (lo <= hi) {
        alternating.push(changes[lo]!);
        lo += 1;
        if (lo <= hi) {
          alternating.push(changes[hi]!);
          hi -= 1;
        }
      }
      doc.import(makeFastUpdate(alternating, []));
      expect(doc.getText("t").length).toBe(count * 2);
    });

    test("B5: undo preserves equal-valued remote style when final mark extends past intermediate mark", () => {
      const send = (
        from: InstanceType<typeof LoroDoc>,
        to: InstanceType<typeof LoroDoc>,
      ) => {
        to.import(from.export({ mode: "update", from: to.oplogVersion() }));
      };

      // Astra Round 5 exact reproduction (live and delayed) + sync A -> B.
      for (const delayed of [false, true]) {
        const a = new LoroDoc();
        const b = new LoroDoc();
        a.setPeerId(1);
        b.setPeerId(2);
        a.configTextStyle({ p: { expand: "none" } });
        b.configTextStyle({ p: { expand: "none" } });

        const text = a.getText("t");
        text.insert(0, "ab");
        a.commit();

        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 0, end: 2 }, "p", "red");
        a.commit();

        undo.pause();
        text.mark({ start: 0, end: 2 }, "p", "blue");
        a.commit();
        undo.resume();
        send(a, b);

        const f1 = a.frontiers();
        b.getText("t").mark({ start: 1, end: 2 }, "p", "yellow");
        b.commit();
        b.getText("t").mark({ start: 0, end: 2 }, "p", "blue");
        b.commit();

        if (delayed) {
          undo.pause();
          a.detach();
        }
        send(b, a);
        const expectedDiff = [{ retain: 2, attributes: { p: "blue" } }];
        let observedDiff: unknown = expectedDiff;
        if (delayed) {
          a.attach();
        } else {
          const raw = a.diff(f1, a.frontiers()) as [
            string,
            {
              readonly type: string;
              readonly diff: { retain?: number; attributes?: Record<string, unknown> }[];
            },
          ][];
          const normalized: { retain?: number; attributes?: Record<string, unknown> }[] =
            [];
          for (const item of raw[0]![1].diff) {
            const prev = normalized.at(-1);
            if (
              prev?.retain !== undefined &&
              item.retain !== undefined &&
              JSON.stringify(prev.attributes) === JSON.stringify(item.attributes)
            ) {
              prev.retain += item.retain;
            } else {
              normalized.push({ ...item });
            }
          }
          observedDiff = normalized;
        }
        expect(observedDiff).toEqual(expectedDiff);

        text.delete(0, 1);
        if (delayed) undo.resume();
        a.commit();
        expect(undo.undo()).toBe(true);
        expect(undo.undo()).toBe(false);
        expect(text.toDelta()).toEqual([{ insert: "ab", attributes: { p: "blue" } }]);
        send(a, b);
        expect(b.getText("t").toDelta()).toEqual([
          { insert: "ab", attributes: { p: "blue" } },
        ]);
      }

      // Concurrent equal-valued remote mark (without intermediate yellow), live and delayed.
      for (const delayed of [false, true]) {
        const a = new LoroDoc();
        const b = new LoroDoc();
        a.setPeerId(1);
        b.setPeerId(2);
        a.configTextStyle({ p: { expand: "none" } });
        b.configTextStyle({ p: { expand: "none" } });

        const text = a.getText("t");
        text.insert(0, "ab");
        a.commit();

        const undo = new UndoManager(a, { mergeInterval: 0 });
        text.mark({ start: 0, end: 2 }, "p", "red");
        a.commit();
        send(a, b);

        undo.pause();
        text.mark({ start: 0, end: 2 }, "p", "blue");
        a.commit();
        undo.resume();

        b.getText("t").mark({ start: 0, end: 2 }, "p", "blue");
        b.commit();

        if (delayed) {
          undo.pause();
          a.detach();
        }
        send(b, a);
        if (delayed) a.attach();

        text.delete(0, 1);
        if (delayed) undo.resume();
        a.commit();
        expect(undo.undo()).toBe(true);
        expect(undo.undo()).toBe(false);
        expect(text.toDelta()).toEqual([{ insert: "ab", attributes: { p: "blue" } }]);
        send(a, b);
        expect(b.getText("t").toDelta()).toEqual([
          { insert: "ab", attributes: { p: "blue" } },
        ]);
      }
    });

    test("M19: drained undo stack drops stale remote diffs and preserves byte-budgeted steps", () => {
      const send = (
        from: InstanceType<typeof LoroDoc>,
        to: InstanceType<typeof LoroDoc>,
      ) => {
        to.import(from.export({ mode: "update", from: to.oplogVersion() }));
      };

      const a = new LoroDoc();
      const b = new LoroDoc();
      a.setPeerId(1);
      b.setPeerId(2);
      const text = a.getText("t");
      const undo = new UndoManager(a, { mergeInterval: 0 });
      const chunk = "x".repeat(10_000);

      for (let i = 0; i < 10; i += 1) {
        text.insert(0, "a");
        a.commit();
        send(a, b);
        b.getText("t").insert(0, chunk);
        b.commit();
        send(b, a);
        expect(undo.undo()).toBe(true);
        // Individual undo-stack cleanup must drop the 10k remote diff even while redo is non-empty.
        // (WASM base overhead for a single redo entry is ~1,388 bytes vs >20,000 if leaked.)
        expect(undo.canUndo()).toBe(false);
        expect(undo.canRedo()).toBe(true);
        expect(undo.usedBytes()).toBeLessThan(2_000);

        undo.clearRedo();
        expect(undo.canUndo()).toBe(false);
        expect(undo.canRedo()).toBe(false);
        expect(undo.usedBytes()).toBeLessThan(500);
      }

      undo.setMaxUndoBytes(10_000);
      text.insert(0, "Y");
      a.commit();
      expect(undo.canUndo()).toBe(true);
      expect(undo.undo()).toBe(true);
    });
  });
}

describe("loro.js review regression specifics", () => {
  test("M2: throwing onPop, onPush, or subscriber during undo preserves stack transition", () => {
    // onPop throwing once.
    {
      const doc = new JsLoroDoc();
      doc.setPeerId(1);
      let fail = true;
      const undo = new JsUndoManager(doc, {
        mergeInterval: 0,
        onPop: () => {
          if (fail) {
            fail = false;
            throw new Error("onPop-boom");
          }
        },
      });
      doc.getText("t").insert(0, "a");
      doc.commit();
      doc.getText("t").insert(1, "b");
      doc.commit();

      expect(() => undo.undo()).toThrow("onPop-boom");
      expect(doc.getText("t").toString()).toBe("a");
      expect(undo.canUndo()).toBe(true);
      expect(undo.canRedo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("");
      expect(undo.redo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("a");
    }

    // onPush throwing once.
    {
      const doc = new JsLoroDoc();
      doc.setPeerId(1);
      let pushed = 0;
      const undo = new JsUndoManager(doc, {
        mergeInterval: 0,
        onPush: () => {
          pushed += 1;
          if (pushed === 3) throw new Error("onPush-boom");
          return { value: pushed };
        },
      });
      doc.getText("t").insert(0, "a");
      doc.commit();
      doc.getText("t").insert(1, "b");
      doc.commit();

      expect(() => undo.undo()).toThrow("onPush-boom");
      expect(doc.getText("t").toString()).toBe("a");
      expect(undo.undo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("");
    }

    // Document subscriber throwing once during undo.
    {
      const doc = new JsLoroDoc();
      doc.setPeerId(1);
      const undo = new JsUndoManager(doc, { mergeInterval: 0 });
      doc.getText("t").insert(0, "a");
      doc.commit();
      doc.getText("t").insert(1, "b");
      doc.commit();

      let threw = false;
      doc.subscribe(() => {
        if (!threw) {
          threw = true;
          throw new Error("sub-boom");
        }
      });
      expect(() => undo.undo()).toThrow("sub-boom");
      expect(doc.getText("t").toString()).toBe("a");
      expect(undo.undo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("");
      expect(undo.redo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("a");
    }
  });

  test("m3: importBatchDetailed([blob]) propagates subscriber error instead of reporting failed", () => {
    const src = new JsLoroDoc();
    src.setPeerId(2);
    src.getText("t").insert(0, "hi");
    src.commit();
    const blob = src.export({ mode: "update" });

    const dst = new JsLoroDoc();
    dst.subscribe(() => {
      throw new Error("sub-boom");
    });
    expect(() => dst.importBatchDetailed([blob])).toThrow("sub-boom");
    expect(dst.getText("t").toString()).toBe("hi");
  });

  test("m4: atomic EphemeralStore and Awareness set preserves prior state on failure", () => {
    const atomicStore = new JsEphemeralStore();
    atomicStore.set("k", "good");
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    expect(() => atomicStore.set("k", circular as Value)).toThrow(/circular/iu);
    expect(atomicStore.get("k")).toBe("good");
    expect(() => atomicStore.encodeAll()).not.toThrow();

    const atomicAwareness = new JsAwareness(1);
    atomicAwareness.setLocalState({ ok: true });
    expect(() => atomicAwareness.setLocalState(circular as Value)).toThrow(/circular/iu);
    expect(atomicAwareness.getLocalState()).toEqual({ ok: true });
    expect(() => atomicAwareness.encodeAll()).not.toThrow();
  });

  test("M13: EphemeralStore and Awareness preserve own __proto__ keys", () => {
    const payload = JSON.parse('{"__proto__":{"flag":true},"a":3}') as Value;

    const s1 = new JsEphemeralStore();
    s1.set("k", payload);
    const s2 = new JsEphemeralStore();
    s2.apply(s1.encodeAll());
    const decodedStore = s2.get("k") as Record<string, unknown>;
    expect(Object.hasOwn(decodedStore, "__proto__")).toBe(true);
    expect(decodedStore.flag).toBeUndefined();
    expect(JSON.stringify(decodedStore)).toBe('{"__proto__":{"flag":true},"a":3}');

    const a1 = new JsAwareness(1);
    a1.setLocalState(payload);
    const a2 = new JsAwareness(2);
    a2.apply(a1.encodeAll());
    const decodedAwareness = a2.getAllStates()["1"] as Record<string, unknown>;
    expect(Object.hasOwn(decodedAwareness, "__proto__")).toBe(true);
    expect(decodedAwareness.flag).toBeUndefined();
    expect(JSON.stringify(decodedAwareness)).toBe('{"__proto__":{"flag":true},"a":3}');
  });

  test("M14: throwing onPush during ordinary commits still enforces undo limits", () => {
    const d1 = new JsLoroDoc();
    const u1 = new JsUndoManager(d1, {
      mergeInterval: 0,
      maxUndoSteps: 0,
      onPush() {
        throw new Error("callback failed");
      },
    });
    for (let i = 0; i < 4; i += 1) {
      d1.getText("t").insert(i, "x");
      expect(() => d1.commit()).toThrow("callback failed");
    }
    expect(u1.canUndo()).toBe(false);
    expect(u1.usedBytes()).toBeLessThan(200);

    const d2 = new JsLoroDoc();
    const u2 = new JsUndoManager(d2, {
      mergeInterval: 0,
      maxUndoBytes: 0,
      onPush() {
        throw new Error("callback failed");
      },
    });
    for (let i = 0; i < 4; i += 1) {
      d2.getText("t").insert(i, "x");
      expect(() => d2.commit()).toThrow("callback failed");
    }
    expect(u2.canUndo()).toBe(false);
    expect(u2.usedBytes()).toBeLessThan(200);
  });

  test("M16/M18: codePointAt call count stays linear across forward, reverse, and alternating astral changes", () => {
    const makeChanges = (count: number): DecodedChange[] => {
      const changes: DecodedChange[] = [];
      for (let i = 0; i < count; i += 1) {
        changes.push({
          id: { peer: 1n, counter: i },
          dependencies: i === 0 ? [] : [{ peer: 1n, counter: i - 1 }],
          lamport: i,
          timestamp: 0n,
          message: undefined,
          operations: [
            {
              container: { kind: "root", name: "t", containerType: ContainerType.Text },
              counter: i,
              length: 1,
              content: { type: "text-insert", position: i, value: "😀" },
            },
          ],
        });
      }
      return changes;
    };
    const measure = (
      count: number,
      order: "forward" | "reverse" | "alternating",
    ): number => {
      const doc = new JsLoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "😀".repeat(count));
      doc.commit();

      let changes = makeChanges(count);
      if (order === "reverse") {
        changes.reverse();
      } else if (order === "alternating") {
        const alt: DecodedChange[] = [];
        let lo = 0;
        let hi = changes.length - 1;
        while (lo <= hi) {
          alt.push(changes[lo]!);
          lo += 1;
          if (lo <= hi) {
            alt.push(changes[hi]!);
            hi -= 1;
          }
        }
        changes = alt;
      }
      const blob = makeFastUpdate(changes, []);

      let calls = 0;
      const orig = Object.getOwnPropertyDescriptor(String.prototype, "codePointAt")!
        .value as (this: string, pos: number) => number | undefined;
      const spy = vi.spyOn(String.prototype, "codePointAt").mockImplementation(function (
        this: string,
        pos: number,
      ) {
        calls += 1;
        return orig.call(this, pos);
      });
      try {
        doc.import(blob);
      } finally {
        spy.mockRestore();
      }
      expect(doc.getText("t").length).toBe(count * 2);
      return calls;
    };

    expect(measure(4_000, "forward")).toBeLessThan(40_000);
    expect(measure(4_000, "reverse")).toBeLessThan(100_000);
    const alt1k = measure(1_000, "alternating");
    const alt4k = measure(4_000, "alternating");
    // Previously 4,072,616 calls (quadratic); stride-16 checkpoints stay strictly linear.
    expect(alt4k).toBeLessThan(100_000);
    expect(alt4k / alt1k).toBeLessThan(5);
  });
});

describe("m5: compile-time TypeScript return-type parity", () => {
  test("exports ValueWithContainerID and narrows container tree return types", () => {
    const doc = new JsLoroDoc();
    const map: LoroMap = doc.getMap("m");
    const list: LoroList = doc.getList("l");
    const movable: LoroMovableList = doc.getMovableList("ml");
    const text: LoroText = doc.getText("t");
    const tree: LoroTree = doc.getTree("tr");

    expectTypeOf(map.getDeepValueWithID()).toEqualTypeOf<ValueWithContainerID>();
    expectTypeOf(list.getDeepValueWithID()).toEqualTypeOf<ValueWithContainerID>();
    expectTypeOf(movable.getDeepValueWithID()).toEqualTypeOf<ValueWithContainerID>();
    expectTypeOf(list.getRangeDeepValueWithID(0, 1)).toEqualTypeOf<
      (ValueWithContainerID | Value)[]
    >();
    expectTypeOf(text.getDeepValueWithID()).toEqualTypeOf<{
      cid: ContainerID;
      value: string;
    }>();
    expectTypeOf(tree.getDeepValueWithID()).toEqualTypeOf<ValueWithContainerID>();

    expectTypeOf(list.toContainerTree().type).toEqualTypeOf<"List">();
    expectTypeOf(movable.toContainerTree().type).toEqualTypeOf<"MovableList">();

    expect(list.toContainerTree().type).toBe("List");
    expect(movable.toContainerTree().type).toBe("MovableList");
  });
});
