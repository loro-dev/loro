import { afterEach, describe, expect, it, vi } from "vitest";
import { Awareness, EphemeralStore, LoroDoc, LoroMap, UndoManager } from "../src/index";

afterEach(() => {
  vi.useRealTimers();
});

describe("memory leak regressions", () => {
  it("EphemeralStore tracks tombstones with hasEntries(), handles throwing listeners, and blocks post-destroy access", () => {
    vi.useFakeTimers();
    const store = new EphemeralStore(20);
    let calls = 0;
    let throwOnLocal = false;
    let throwOnTimeout = false;
    store.subscribe((e) => {
      calls += 1;
      if (throwOnLocal && e.by === "local") throw new Error("local listener boom");
      if (throwOnTimeout && e.by === "timeout" && e.removed.length > 0) {
        throw new Error("timeout listener boom");
      }
    });

    store.set("k", "v");
    expect(store.inner.isEmpty()).toBe(false);
    expect(store.inner.hasEntries()).toBe(true);

    // Deleting the last live key leaves a tombstone: isEmpty() is true, hasEntries() keeps timer alive.
    store.delete("k");
    expect(store.inner.isEmpty()).toBe(true);
    expect(store.inner.hasEntries()).toBe(true);
    vi.advanceTimersByTime(60);
    expect(store.inner.hasEntries()).toBe(false);
    expect(vi.getTimerCount()).toBe(0);

    // Delete on an empty/idle store must still start the cleanup timer so tombstones expire.
    store.delete("ghost");
    expect(store.inner.isEmpty()).toBe(true);
    expect(store.inner.hasEntries()).toBe(true);
    vi.advanceTimersByTime(60);
    expect(store.inner.hasEntries()).toBe(false);
    expect(vi.getTimerCount()).toBe(0);

    // Throwing listeners must still arm on mutate and stop when idle on tick.
    throwOnLocal = true;
    expect(() => store.set("x", 1)).toThrow("local listener boom");
    throwOnLocal = false;
    expect(vi.getTimerCount()).toBe(1);
    throwOnTimeout = true;
    vi.advanceTimersByTime(20);
    expect(() => vi.advanceTimersByTime(10)).toThrow("timeout listener boom");
    expect(store.inner.hasEntries()).toBe(false);
    expect(vi.getTimerCount()).toBe(0);

    const beforeDestroy = calls;
    store.destroy();
    // Double destroy is safe, timers are stopped, and post-destroy operations throw.
    store.destroy();
    expect(calls).toBe(beforeDestroy);
    expect(vi.getTimerCount()).toBe(0);
    expect(() => store.inner).toThrow(/EphemeralStore has been destroyed/);
    expect(() => store.get("x")).toThrow(/EphemeralStore has been destroyed/);
    expect(() => store.set("x", 2)).toThrow(/EphemeralStore has been destroyed/);

    const disposable = new EphemeralStore(20);
    disposable.set("d", 1);
    disposable[Symbol.dispose]();
    expect(vi.getTimerCount()).toBe(0);
    expect(() => disposable.get("d")).toThrow(/EphemeralStore has been destroyed/);
  });

  it("Awareness stops timers, clears listeners, and blocks post-destroy access", () => {
    vi.useFakeTimers();
    const awareness = new Awareness("1", 20);
    let calls = 0;
    let throwOnLocal = false;
    let throwOnTimeout = false;
    awareness.addListener((_, origin) => {
      calls += 1;
      if (throwOnLocal && origin === "local") throw new Error("awareness local boom");
      if (throwOnTimeout && origin === "timeout")
        throw new Error("awareness timeout boom");
    });

    throwOnLocal = true;
    expect(() => awareness.setLocalState({ ok: true })).toThrow("awareness local boom");
    throwOnLocal = false;
    expect(vi.getTimerCount()).toBe(1);

    throwOnTimeout = true;
    vi.advanceTimersByTime(20);
    expect(() => vi.advanceTimersByTime(10)).toThrow("awareness timeout boom");
    expect(vi.getTimerCount()).toBe(0);

    const beforeDestroy = calls;
    awareness.setLocalState({ active: true });
    expect(vi.getTimerCount()).toBe(1);
    awareness.destroy();
    awareness.free();
    expect(vi.getTimerCount()).toBe(0);
    expect(calls).toBe(beforeDestroy + 1);
    expect(() => awareness.inner).toThrow(/Awareness has been destroyed/);
    expect(() => awareness.getLocalState()).toThrow(/Awareness has been destroyed/);
    expect(() => awareness.setLocalState({ active: false })).toThrow(
      /Awareness has been destroyed/,
    );
    expect(() => awareness.addListener(() => {})).toThrow(/Awareness has been destroyed/);

    const disposable = new Awareness("2", 20);
    disposable.setLocalState({ ok: true });
    disposable[Symbol.dispose]();
    expect(vi.getTimerCount()).toBe(0);
    expect(() => disposable.getLocalState()).toThrow(/Awareness has been destroyed/);
  });

  it("UndoManager isolates remoteConflict per UndoItem, clears stale conflict on clearUndo(), and prunes tracked ranges", () => {
    vi.useFakeTimers();
    const docA = new LoroDoc();
    docA.setPeerId(1);
    const docB = new LoroDoc();
    docB.setPeerId(2);

    const undo = new UndoManager(docA, { mergeInterval: 1000 });
    const mapA = docA.getMap("a");

    // Non-conflicting remote edit on mapB must NOT break merging of local edits on mapA.
    mapA.set("k1", 1);
    docA.commit();
    docB.getMap("b").set("remote", 10);
    docB.commit();
    docA.import(docB.export({ mode: "update" }));
    mapA.set("k2", 2);
    docA.commit();
    expect(undo.undo()).toBe(true);
    expect(mapA.toJSON()).toEqual({});
    expect(undo.canUndo()).toBe(false);

    // Conflicting remote edit on mapA MUST break merging of local edits on mapA.
    undo.clear();
    mapA.set("k1", 1);
    docA.commit();
    docB.getMap("a").set("remote", 20);
    docB.commit();
    docA.import(docB.export({ mode: "update" }));
    mapA.set("k2", 2);
    docA.commit();
    expect(undo.undo()).toBe(true);
    expect(mapA.get("k2")).toBeUndefined();
    expect(mapA.get("k1")).toBe(1);
    expect(undo.undo()).toBe(true);
    expect(mapA.get("k1")).toBeUndefined();

    // clearUndo() while redo is non-empty must not leave stale conflict state.
    undo.clear();
    mapA.set("x1", 1);
    docA.commit();
    vi.advanceTimersByTime(2000);
    mapA.set("x2", 2);
    docA.commit();
    expect(undo.undo()).toBe(true); // moves x2 to #redo
    docB.getMap("a").set("remote2", 30);
    docB.commit();
    docA.import(docB.export({ mode: "update" })); // marks x1 as remoteConflict
    undo.clearUndo(); // clears #undo while #redo is non-empty
    expect(undo.redo()).toBe(true); // re-applies x2 with remoteConflict=false
    mapA.set("x3", 3);
    docA.commit();
    // x3 must merge with redone x2 into a single undo item.
    expect(undo.undo()).toBe(true);
    expect(mapA.get("x3")).toBeUndefined();
    expect(mapA.get("x2")).toBeUndefined();
    expect(undo.canUndo()).toBe(false);

    // Movable list + tracked range cleanup when both stacks become empty.
    undo.clear();
    const ml = docA.getMovableList("ml");
    const child = ml.insertContainer(0, new LoroMap());
    child.set("k", 1);
    docA.commit();
    vi.advanceTimersByTime(2000);
    ml.delete(0, 1);
    docA.commit();
    expect(undo._trackedRangeCount()).toBeGreaterThan(0);
    expect(undo.undo()).toBe(true);
    undo.clearUndo();
    undo.clearRedo();
    expect(undo.canUndo()).toBe(false);
    expect(undo.canRedo()).toBe(false);
    expect(undo._trackedRangeCount()).toBe(0);
    undo.destroy();
  });

  it("deleteRootContainer works cleanly with and without deferred snapshot state", () => {
    // Without deferred snapshot state.
    const doc = new LoroDoc();
    doc.setPeerId(1);
    doc.getMap("keep").set("a", 1);
    doc.getMap("temp").set("b", 2);
    doc.commit();
    doc.deleteRootContainer("cid:root-temp:Map");
    expect(doc.toJSON()).toEqual({ keep: { a: 1 } });
    expect(LoroDoc.fromSnapshot(doc.export({ mode: "snapshot" })).toJSON()).toEqual({
      keep: { a: 1 },
    });

    // With deferred snapshot state: deleting an unhydrated root must persist in snapshot export.
    const base = new LoroDoc();
    base.setPeerId(2);
    base.getMap("keep").set("a", 1);
    base.getMap("temp").set("b", 2);
    base.commit();
    const lazyDeleted = LoroDoc.fromSnapshot(base.export({ mode: "snapshot" }));
    lazyDeleted.deleteRootContainer("cid:root-temp:Map");
    expect(
      LoroDoc.fromSnapshot(lazyDeleted.export({ mode: "snapshot" })).toJSON(),
    ).toEqual({
      keep: { a: 1 },
    });

    // Mid-batch application failure after an earlier blob already hydrated and mutated
    // deferred snapshot containers must roll back cleanly via the O(1) journal.
    const seed = new LoroDoc();
    seed.setPeerId(1);
    seed.getMap("keep").set("a", 1);
    seed.getMap("untouched").set("b", 2);
    const list = seed.getMovableList("list");
    for (const v of ["x", "y", "z"]) list.push(v);
    seed.commit();
    const seedSnap = seed.export({ mode: "snapshot" });
    const seedVersion = seed.oplogVersion();

    const remote = LoroDoc.fromSnapshot(seedSnap);
    remote.setPeerId(3);
    remote.getMap("keep").set("a", 99);
    remote.getMap("extra").set("c", 3);
    remote.commit();
    const validUpdate = remote.export({ mode: "update", from: seedVersion });

    // Forge a decodable update whose MovableList move fails during application (`from: 9`).
    const moveFrom = seed.oplogVersion();
    seed.getMovableList("list").move(0, 2);
    seed.commit();
    const moveJson = seed.exportJsonUpdates(moveFrom);
    (moveJson.changes[0]!.ops[0]!.content as { from: number }).from = 9;
    const forgedDoc = new LoroDoc();
    forgedDoc.import(seedSnap);
    forgedDoc.detach();
    forgedDoc.importJsonUpdates(moveJson);
    const badUpdate = forgedDoc.export({
      mode: "updates-in-range",
      spans: [
        { id: { peer: "1", counter: moveJson.changes[0]!.ops[0]!.counter }, len: 1 },
      ],
    });

    const lazy = LoroDoc.fromSnapshot(seedSnap);
    expect(() => lazy.importBatch([validUpdate, badUpdate])).toThrow(/out of range/u);
    expect(LoroDoc.fromSnapshot(lazy.export({ mode: "snapshot" })).toJSON()).toEqual({
      keep: { a: 1 },
      untouched: { b: 2 },
      list: ["x", "y", "z"],
    });

    // Subsequent valid import succeeds cleanly after rollback.
    lazy.import(validUpdate);
    expect(LoroDoc.fromSnapshot(lazy.export({ mode: "snapshot" })).toJSON()).toEqual({
      keep: { a: 99 },
      untouched: { b: 2 },
      extra: { c: 3 },
      list: ["x", "y", "z"],
    });
  });
});
