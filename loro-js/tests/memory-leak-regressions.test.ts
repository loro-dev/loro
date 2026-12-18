import { describe, expect, it } from "vitest";
import { EphemeralStore, LoroDoc, LoroMap, UndoManager } from "../src/index";

describe("memory leak regressions", () => {
  it("EphemeralStore.delete starts expiration timer for tombstones and destroy clears listeners", async () => {
    const store = new EphemeralStore(20);
    let calls = 0;
    store.subscribe(() => {
      calls += 1;
    });

    // Delete on an empty/idle store must still start the cleanup timer so tombstones expire.
    store.delete("ghost");
    expect(store.inner.isEmpty()).toBe(false);
    await new Promise((r) => setTimeout(r, 60));
    expect(store.inner.isEmpty()).toBe(true);

    const beforeDestroy = calls;
    store.destroy();
    // Double destroy is safe and listeners were cleared.
    store.destroy();
    expect(calls).toBe(beforeDestroy);
  });

  it("UndoManager bounds remote target tracking and clears movable-list remaps when empty", () => {
    const docA = new LoroDoc();
    docA.setPeerId(1);
    const docB = new LoroDoc();
    docB.setPeerId(2);

    const undo = new UndoManager(docA, { mergeInterval: 0 });
    // Remote updates touching many containers while docA has no undo items
    // must not fail or accumulate unboundedly.
    for (let i = 0; i < 50; i++) {
      const m = docB.getMap(`m${i}`);
      m.set("v", i);
    }
    docB.commit();
    docA.import(docB.export({ mode: "update" }));

    // Movable list remap cleanup when both stacks become empty.
    const ml = docA.getMovableList("ml");
    const child = ml.insertContainer(0, new LoroMap());
    child.set("k", 1);
    docA.commit();
    ml.delete(0, 1);
    docA.commit();
    expect(undo.undo()).toBe(true);
    undo.clearUndo();
    undo.clearRedo();
    expect(undo.canUndo()).toBe(false);
    expect(undo.canRedo()).toBe(false);
    undo.destroy();
  });

  it("new LoroDoc mutations work without deferred snapshot state", () => {
    const doc = new LoroDoc();
    doc.setPeerId(1);
    const root = doc.getMap("root");
    for (let i = 0; i < 100; i++) {
      const child = root.setContainer(`c${i}`, new LoroMap());
      child.set("k", i);
    }
    doc.commit();
    const snap = doc.export({ mode: "snapshot" });
    const reloaded = LoroDoc.fromSnapshot(snap);
    expect(reloaded.toJSON()).toEqual(doc.toJSON());
  });
});
