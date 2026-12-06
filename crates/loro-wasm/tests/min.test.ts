import { describe, expect, it } from "vitest";
import * as minMod from "../min/nodejs/index";

const {
  Awareness,
  EphemeralStore,
  LoroCounter,
  LoroDoc,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
  UndoManager,
  globalMemoryStats,
  setGlobalMemoryBudget,
} = minMod;

describe("loro-crdt/min", () => {
  it("supports core CRDT containers, sync, checkout, fork, diff, undo, ephemeral, awareness, and JSON reads", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");

    let subCalls = 0;
    const unsub = doc.subscribe(() => {
      subCalls += 1;
    });

    const text = doc.getText("text");
    doc.configTextStyle({ bold: { expand: "after" } });
    text.insert(0, "hello");
    text.mark({ start: 0, end: 5 }, "bold", true);

    const list = doc.getList("list");
    list.insert(0, 1);
    list.insert(1, "two");

    const movable = doc.getMovableList("movable");
    movable.insert(0, "a");
    movable.insert(1, "b");
    movable.move(0, 1);
    movable.set(0, "b2");

    const map = doc.getMap("map");
    map.set("k", "v");
    const nested = map.setContainer("nested", new LoroMap());
    nested.set("x", 42);

    const tree = doc.getTree("tree");
    const root = tree.createNode();
    root.data.set("label", "root");
    const child = tree.createNode(root.id);
    child.data.set("label", "child");

    const counter = doc.getCounter("counter");
    counter.increment(5);
    counter.decrement(2);

    const undo = new UndoManager(doc, { mergeInterval: 0 });
    doc.commit();
    // Synchronous flush of queued subscription events without `[LORO_INTERNAL_ERROR] Event not called`.
    expect(subCalls).toBeGreaterThan(0);

    const v1 = doc.frontiers();
    text.insert(5, " world");
    doc.commit();
    expect(text.toString()).toBe("hello world");

    expect(undo.undo()).toBe(true);
    expect(text.toString()).toBe("hello");
    expect(undo.redo()).toBe(true);
    expect(text.toString()).toBe("hello world");

    expect(doc.toJSON()).toEqual({
      text: "hello world",
      list: [1, "two"],
      movable: ["b2", "a"],
      map: { k: "v", nested: { x: 42 } },
      tree: [
        {
          id: root.id,
          parent: null,
          index: 0,
          fractional_index: expect.any(String),
          meta: { label: "root" },
          children: [
            {
              id: child.id,
              parent: root.id,
              index: 0,
              fractional_index: expect.any(String),
              meta: { label: "child" },
              children: [],
            },
          ],
        },
      ],
      counter: 3,
    });

    const containerTree = doc.toContainerTree({ text: "delta" });
    expect(containerTree.text.type).toBe("Text");
    const containerTreeJson = JSON.parse(doc.toContainerTreeJson());
    expect(containerTreeJson.counter.value).toBe(3);

    const snapBytes = doc.export({ mode: "snapshot" });
    const updateBytes = doc.export({ mode: "update" });
    const shallowBytes = doc.export({
      mode: "shallow-snapshot",
      frontiers: doc.frontiers(),
    });

    const replica = new LoroDoc();
    replica.import(snapBytes);
    expect(replica.toJSON()).toEqual(doc.toJSON());

    const deltaReplica = new LoroDoc();
    deltaReplica.import(updateBytes);
    expect(deltaReplica.getText("text").toString()).toBe("hello world");

    const shallowReplica = new LoroDoc();
    shallowReplica.import(shallowBytes);
    expect(shallowReplica.getCounter("counter").value).toBe(3);

    const diffBatches = doc.diff(v1, doc.frontiers());
    expect(diffBatches.length).toBeGreaterThan(0);

    const forked = doc.forkAt(v1);
    expect(forked.getText("text").toString()).toBe("hello");

    doc.checkout(v1);
    expect(doc.getText("text").toString()).toBe("hello");
    doc.checkoutToLatest();
    expect(doc.getText("text").toString()).toBe("hello world");

    const eph1 = new EphemeralStore();
    const eph2 = new EphemeralStore();
    eph1.set("cursor", { pos: 3 });
    eph2.apply(eph1.encodeAll());
    expect(eph2.get("cursor")).toEqual({ pos: 3 });
    eph1.destroy();
    eph2.destroy();

    const awareness1 = new Awareness("1", 30000);
    const awareness2 = new Awareness("2", 30000);
    awareness1.setLocalState({ name: "alice" });
    awareness2.apply(awareness1.encodeAll(), "remote");
    expect(awareness2.getAllStates()["1"]).toEqual({ name: "alice" });
    awareness1.destroy();
    awareness2.destroy();

    setGlobalMemoryBudget({});
    const memStats = globalMemoryStats();
    expect(memStats.wasmLinearMemoryBytes).toBeGreaterThan(0);
    expect(memStats.allocatedHeapBytes).toBeGreaterThanOrEqual(0);

    unsub();
    undo.free();
    doc.free();
    replica.free();
    deltaReplica.free();
    shallowReplica.free();
    forked.free();

    expect(typeof LoroList).toBe("function");
    expect(typeof LoroMovableList).toBe("function");
    expect(typeof LoroTree).toBe("function");
    expect(typeof LoroCounter).toBe("function");
    expect(typeof LoroText).toBe("function");
  });

  it("omits jsonpath, json-schema, and debug-hooks APIs", () => {
    const doc = new LoroDoc() as any;
    expect(doc.JSONPath).toBeUndefined();
    expect(doc.subscribeJsonpath).toBeUndefined();
    expect(doc.exportJsonUpdates).toBeUndefined();
    expect(doc.importJsonUpdates).toBeUndefined();
    expect(doc.exportJsonInIdSpan).toBeUndefined();
    expect(doc.getUncommittedOpsAsJson).toBeUndefined();
    expect((minMod as any).redactJsonUpdates).toBeUndefined();
    expect((minMod as any).setDebug).toBeUndefined();
    doc.free();
  });
});
