import { describe, expect, expectTypeOf, test } from "vitest";
import {
  ContainerType,
  encodeChangeBlock,
  encodeDocument,
  encodeFastUpdatesBody,
  EncodeMode,
  type DecodedChange,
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
