import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { Cursor, LoroDoc, LoroMap, LoroText, UndoManager } from "../bundler/index";
import { describe, expect, test, vi } from "vitest";
import {
  applyUpdate,
  expectCursorPos,
  expectDefined,
  makeDoc,
  makePeerDocs,
  nextTick,
  roundTripSnapshot,
} from "./helpers";

function withMockClock(
  initialNow: number,
  fn: (setNow: (value: number) => void) => void,
) {
  const clock = vi.spyOn(Date, "now").mockReturnValue(initialNow);
  try {
    fn((value) => {
      clock.mockReturnValue(value);
    });
  } finally {
    clock.mockRestore();
  }
}

function setupSequencePair() {
  const doc = makeDoc("1");
  const list = doc.getMovableList("sequence");
  list.insert(0, "a");
  list.insert(1, "b");
  doc.commit();
  const remote = roundTripSnapshot(doc, "2");
  const undo = new UndoManager(doc, { mergeInterval: 0 });
  return { doc, remote, list, undo };
}

function runRemoteGroupTest(sameContainer: boolean) {
  const doc = new LoroDoc();
  const undoManager = new UndoManager(doc, {});
  undoManager.groupStart();

  const text = doc.getText("text");
  text.update("hello", undefined);
  doc.commit();
  text.update("hello world", undefined);
  doc.commit();

  const doc2 = roundTripSnapshot(doc);
  doc2.getText(sameContainer ? "text" : "text2").update("hello world world", undefined);
  doc2.commit();
  doc.import(doc2.export({ mode: "update" }));

  doc.getText("text").update("hello world world world", undefined);
  doc.commit();
  undoManager.groupEnd();
  undoManager.undo();
  return text.toString();
}

describe("undo", () => {
  test("undo targets a remotely revived original without shifting its copy", () => {
    const doc = makeDoc(1);
    const list = doc.getMovableList("list");
    list.push(1);
    const text = list.insertContainer(1, new LoroText());
    text.insert(0, "😀bc");
    doc.commit();
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    text.insert(3, "X");
    doc.commit();
    const remote = roundTripSnapshot(doc, 2);
    list.delete(1, 1);
    doc.commit();
    (remote.getContainerById(text.id) as LoroText).delete(0, 2);
    remote.commit();
    applyUpdate(remote, doc);
    expect(undo.undo()).toBe(true);
    expect(list.toJSON()).toEqual([1, "😀bXc"]);
    remote.getMovableList("list").move(1, 0);
    remote.commit();
    applyUpdate(remote, doc);
    expect(undo.undo()).toBe(true);
    expect(list.toJSON()).toEqual(["bc", 1, "😀bXc"]);
  });

  test.each([false, true])(
    "importBatch preserves undo and redo (redo=%s)",
    (redo) => {
      const doc = makeDoc(1);
      const undo = new UndoManager(doc, {});
      doc.getMap("local").set("value", 1);
      doc.commit();
      if (redo) expect(undo.undo()).toBe(true);
      const events: { by: string; origin?: string }[] = [];
      doc.subscribe((event) => events.push(event));
      const blobs = [2, 3].map((peer) => {
        const remote = makeDoc(peer);
        remote.getMap("remote").set(String(peer), peer);
        return remote.export({ mode: "update" });
      });
      doc.importBatch(blobs);
      expect(events).toHaveLength(1);
      expect(events[0]).toMatchObject({ by: "import", origin: "checkout" });
      if (redo) {
        expect(undo.canRedo()).toBe(true);
        expect(undo.redo()).toBe(true);
        expect(doc.getMap("local").get("value")).toBe(1);
      } else {
        expect(undo.canUndo()).toBe(true);
        expect(undo.undo()).toBe(true);
        expect(doc.getMap("local").get("value")).toBeUndefined();
      }
      expect(doc.getMap("remote").toJSON()).toEqual({ "2": 2, "3": 3 });
    },
  );

  test.each([false, true])(
    "undo skips an item a remote delete left with no effect and undoes the earlier one (parent=%s)",
    (parent) => {
      const doc = makeDoc(1);
      const list = doc.getMovableList("list");
      list.insert(0, 1);
      list.insert(1, 2);
      doc.commit();
      const remote = roundTripSnapshot(doc, 2);
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      const root = doc.getMap("root");
      if (parent) {
        root.setContainer("prior", new LoroMap()).set("value", 42);
      } else {
        root.set("prior", 42);
      }
      doc.commit();
      list.insert(0, 0);
      doc.commit();
      applyUpdate(doc, remote, null);
      remote.getMovableList("list").delete(0, 1);
      remote.commit();
      applyUpdate(remote, doc, null);

      // The inserted element is gone. Its item stays on the stack until an
      // undo meets it: that call skips it and undoes the item before it.
      const before = doc.toJSON();
      expect(undo.canUndo()).toBe(true);
      expect(undo.canRedo()).toBe(false);
      expect(undo.undo()).toBe(true);
      expect(root.get("prior")).toBeUndefined();
      expect(undo.canUndo()).toBe(false);
      expect(undo.redo()).toBe(true);
      expect(doc.toJSON()).toEqual(before);
      expect(undo.canRedo()).toBe(false);
    },
  );

  test("redo skips an item a remote delete left with no effect and redoes the parent creation", () => {
    const doc = makeDoc(1);
    const list = doc.getMovableList("list");
    list.insert(0, 1);
    list.insert(1, 2);
    doc.commit();
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    list.move(0, 1);
    doc.commit();
    const root = doc.getMap("root");
    root.setContainer("parent", new LoroMap());
    doc.commit();
    expect(undo.undo()).toBe(true);
    expect(undo.undo()).toBe(true);
    const remote = roundTripSnapshot(doc, 2);
    remote.getMovableList("list").delete(0, 1);
    remote.commit();
    applyUpdate(remote, doc, null);

    // Redoing the move has nothing to move any more: the call skips that
    // item and redoes the parent creation.
    const before = doc.toJSON();
    expect(undo.canRedo()).toBe(true);
    expect(undo.canUndo()).toBe(false);
    expect(undo.redo()).toBe(true);
    expect(root.get("parent")).toBeDefined();
    expect(undo.canRedo()).toBe(false);
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual(before);
  });

  describe("steps that would change nothing are skipped by undo/redo", () => {
    test("canUndo reports what is on the stack; undo returns false when only dead steps were left; no onPop for them", () => {
      const [a, b] = makePeerDocs(2);
      let pushed = 0;
      const popped: unknown[] = [];
      const undo = new UndoManager(a, {
        mergeInterval: 0,
        onPush: () => ({ value: ++pushed, cursors: [] }),
        onPop: (_isUndo, meta) => {
          popped.push(meta.value);
        },
      });
      a.getText("text").insert(0, "mine");
      a.commit();
      expect(pushed).toBe(1);
      applyUpdate(a, b);
      b.getText("text").delete(0, 4);
      b.commit();
      applyUpdate(b, a);
      expect(a.getText("text").toString()).toBe("");

      // The import leaves the stack alone: the step is dead but still there.
      expect(undo.canUndo()).toBe(true);
      expect(popped).toEqual([]);
      expect(undo.undo()).toBe(false);
      expect(undo.canUndo()).toBe(false);
      expect(popped).toEqual([]);
      expect(pushed).toBe(1);
      expect(undo.canRedo()).toBe(false);
      undo.free();
    });

    test("one undo call skips the dead step and performs the step before it", () => {
      const [a, b] = makePeerDocs(2);
      const popped: unknown[] = [];
      let pushed = 0;
      const undo = new UndoManager(a, {
        mergeInterval: 0,
        onPush: () => ({ value: ++pushed, cursors: [] }),
        onPop: (_isUndo, meta) => {
          popped.push(meta.value);
        },
      });
      a.getMap("map").set("kept", 1);
      a.commit();
      a.getMap("map").set("color", "red");
      a.commit();
      applyUpdate(a, b);
      b.getMap("map").set("color", "blue");
      b.commit();
      applyUpdate(b, a);

      // Another peer's write decides `color` now: undoing mine would change
      // nothing, so the call goes on to the step before it.
      expect(undo.undo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { color: "blue" } });
      // Only the step that was performed is reported.
      expect(popped).toEqual([1]);
      expect(undo.canUndo()).toBe(false);
      expect(undo.redo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { kept: 1, color: "blue" } });
      undo.free();
    });

    test("a partly dead step is performed and undoes what is left", () => {
      const [a, b] = makePeerDocs(2);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("map").set("x", 1);
      a.getMap("map").set("y", 1);
      a.commit();
      applyUpdate(a, b);
      b.getMap("map").set("x", 2);
      b.commit();
      applyUpdate(b, a);
      expect(undo.undo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { x: 2 } });
      undo.free();
    });

    test("a tree move is skipped when another peer deleted the node", () => {
      const [a, b] = makePeerDocs(2);
      const tree = a.getTree("tree");
      const parent = tree.createNode();
      const node = tree.createNode();
      a.commit();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("map").set("kept", 1);
      a.commit();
      tree.move(node.id, parent.id);
      a.commit();
      applyUpdate(a, b);
      b.getTree("tree").delete(node.id);
      b.commit();
      applyUpdate(b, a);
      expect(undo.undo()).toBe(true);
      expect(a.getMap("map").get("kept")).toBeUndefined();
      expect(undo.canUndo()).toBe(false);
      undo.free();
    });

    test("a redo step is skipped when another peer overwrote what the undo restored", () => {
      const [a, b] = makePeerDocs(2);
      a.getMap("map").set("k", 0);
      a.commit();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("map").set("k", 1);
      a.commit();
      expect(undo.undo()).toBe(true);
      applyUpdate(a, b);
      b.getMap("map").set("k", 2);
      b.commit();
      applyUpdate(b, a);
      expect(undo.canRedo()).toBe(true);
      expect(undo.redo()).toBe(false);
      expect(undo.canRedo()).toBe(false);
      expect(a.toJSON()).toStrictEqual({ map: { k: 2 } });
      undo.free();
    });
  });

  test("basic text undo", () => {
    const doc = makeDoc(1);
    const undo = new UndoManager(doc, { maxUndoSteps: 100, mergeInterval: 0 });
    expect(undo.canRedo()).toBeFalsy();
    expect(undo.canUndo()).toBeFalsy();
    doc.getText("text").insert(0, "hello");
    doc.commit();
    doc.getText("text").insert(5, " world!");
    doc.commit();
    expect(undo.canRedo()).toBeFalsy();
    expect(undo.canUndo()).toBeTruthy();
    undo.undo();
    expect(undo.canRedo()).toBeTruthy();
    expect(undo.canUndo()).toBeTruthy();
    expect(doc.toJSON()).toStrictEqual({
      text: "hello",
    });
    undo.undo();
    expect(undo.canRedo()).toBeTruthy();
    expect(undo.canUndo()).toBeFalsy();
    expect(doc.toJSON()).toStrictEqual({
      text: "",
    });
    undo.redo();
    expect(undo.canRedo()).toBeTruthy();
    expect(undo.canUndo()).toBeTruthy();
    expect(doc.toJSON()).toStrictEqual({
      text: "hello",
    });
    undo.redo();
    expect(undo.canRedo()).toBeFalsy();
    expect(undo.canUndo()).toBeTruthy();
    expect(doc.toJSON()).toStrictEqual({
      text: "hello world!",
    });
  });

  test.each([
    [0, -500, false, false],
    [0, 0, false, false],
    [0, 500, false, false],
    [1000, -500, false, false],
    [1000, 0, false, true],
    [1000, 500, false, true],
    [1000, 1000, false, false],
    [0, -500, true, true],
  ])(
    "merge interval %s with clock delta %s and manual group %s",
    (mergeInterval, delta, grouped, merges) => {
      withMockClock(100000, (setNow) => {
        const doc = new LoroDoc();
        const text = doc.getText("text");
        const undo = new UndoManager(doc, { mergeInterval });
        if (grouped) undo.groupStart();
        text.insert(0, "a");
        doc.commit();
        setNow(100000 + delta);
        text.insert(1, "b");
        doc.commit();
        if (grouped) undo.groupEnd();

        expect(undo.undo()).toBe(true);
        expect(text.toString()).toBe(merges ? "" : "a");
        expect(undo.redo()).toBe(true);
        expect(text.toString()).toBe("ab");
      });
    },
  );

  test("import starts a new merge window and preserves onPush metadata", () => {
    withMockClock(100000, (setNow) => {
      const [doc, remote] = makePeerDocs(2);
      const text = doc.getText("text");
      text.insert(0, "ab");
      doc.commit();
      const onPush = vi.fn(() => ({ value: text.toString(), cursors: [] }));
      const onPop = vi.fn();
      const undo = new UndoManager(doc, {
        mergeInterval: 500,
        onPush,
        onPop,
      });
      text.insert(1, "X");
      doc.commit();
      remote.import(doc.export({ mode: "snapshot" }));
      remote.getText("text").delete(1, 1);
      remote.commit();
      doc.import(remote.export({ mode: "snapshot" }));

      setNow(100300);
      text.delete(0, 1);
      doc.commit();
      setNow(100600);
      text.delete(0, 1);
      doc.commit();
      expect(onPush).toHaveBeenCalledTimes(3);
      expect(text.toString()).toBe("");
      expect(undo.undo()).toBe(true);
      expect(text.toString()).toBe("ab");
      // The merged edit must retain the new item's metadata from the first deletion.
      expect(onPop.mock.calls[0][1].value).toBe("b");
      expect(undo.redo()).toBe(true);
      expect(text.toString()).toBe("");
    });
  });

  test("merge", async () => {
    const doc = new LoroDoc();
    const undo = new UndoManager(doc, { maxUndoSteps: 100, mergeInterval: 50 });
    for (let i = 0; i < 10; i++) {
      doc.getText("text").insert(i, i.toString());
      doc.commit();
    }
    await nextTick(100);
    for (let i = 0; i < 10; i++) {
      doc.getText("text").insert(i, i.toString());
      doc.commit();
    }
    expect(doc.toJSON()).toStrictEqual({
      text: "01234567890123456789",
    });
    undo.undo();
    expect(doc.toJSON()).toStrictEqual({
      text: "0123456789",
    });
    undo.undo();
    expect(doc.toJSON()).toStrictEqual({
      text: "",
    });
  });

  test("max undo steps", () => {
    const doc = new LoroDoc();
    const undo = new UndoManager(doc, { maxUndoSteps: 100, mergeInterval: 0 });
    for (let i = 0; i < 200; i++) {
      doc.getText("text").insert(0, "0");
      doc.commit();
    }
    expect(doc.getText("text").length).toBe(200);
    while (undo.canUndo()) {
      undo.undo();
    }
    expect(doc.getText("text").length).toBe(100);
  });

  test("redo respects a reduced undo limit (#1232)", () => {
    const doc = new LoroDoc();
    const text = doc.getText("text");
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    text.insert(0, "a");
    doc.commit();
    text.insert(1, "b");
    doc.commit();
    expect(undo.undo()).toBe(true);
    undo.setMaxUndoSteps(1);
    expect(undo.redo()).toBe(true);
    expect(undo.undo()).toBe(true);
    expect(text.toString()).toBe("a");
    expect(undo.canUndo()).toBe(false);
    undo.free();
  });

  test.each([0, 1])("shrinking to %s keeps callbacks aligned", (limit) => {
    const doc = new LoroDoc();
    const text = doc.getText("text");
    let nextId = 0;
    const popped: { isUndo: boolean; value: unknown; cursors: number }[] = [];
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      onPush: () => ({
        value: ++nextId,
        cursors: [expectDefined(text.getCursor(0, -1))],
      }),
      onPop: (isUndo, meta) => {
        popped.push({
          isUndo,
          value: meta.value,
          cursors: meta.cursors.length,
        });
        for (const cursor of meta.cursors) {
          expect(expectCursorPos(doc, cursor).offset).toBe(0);
        }
      },
    });
    for (let i = 0; i < 3; i++) {
      text.insert(i, "x");
      doc.commit();
    }
    expect(undo.undo()).toBe(true); // Retain a redo item while shrinking.
    expect(popped).toEqual([{ isUndo: true, value: 3, cursors: 1 }]);
    undo.setMaxUndoSteps(limit);
    expect(undo.canUndo()).toBe(limit > 0);
    expect(popped).toHaveLength(1); // Eviction is not an undo/pop callback.
    expect(undo.redo()).toBe(true);
    expect(popped[1]).toEqual({ isUndo: false, value: 4, cursors: 1 });
    expect(text.toString()).toBe("xxx");
    expect(undo.undo()).toBe(limit > 0);
    expect(undo.canUndo()).toBe(false);
    if (limit > 0) {
      expect(popped[2]).toEqual({ isUndo: true, value: 5, cursors: 1 });
    } else {
      expect(popped).toHaveLength(2);
      text.insert(3, "y");
      doc.commit();
      expect(undo.canUndo()).toBe(false);
      undo.setMaxUndoSteps(1);
      text.insert(4, "z");
      doc.commit();
      expect(undo.undo()).toBe(true);
      expect(popped[2]).toEqual({ isUndo: true, value: 7, cursors: 1 });
      expect(text.toString()).toBe("xxxy");
      expect(undo.canUndo()).toBe(false);
    }
    undo.free();
  });

  test("onPush metadata survives eviction at the undo limit", () => {
    const doc = new LoroDoc();
    const text = doc.getText("text");
    let before = 0;
    let restored: { value: unknown; cursors: Cursor[] } | undefined;
    const undo = new UndoManager(doc, {
      maxUndoSteps: 3,
      mergeInterval: 0,
      onPush: () => ({ value: before, cursors: [expectDefined(text.getCursor(before))] }),
      onPop: (_isUndo, meta) => {
        restored = meta;
      },
    });
    for (let i = 0; i < 10; i++) {
      before = text.length;
      text.insert(before, "x");
      doc.commit();
    }
    for (let i = 0; i < 3; i++) {
      const length = text.length;
      expect(undo.undo()).toBe(true);
      expect(restored?.value).toBe(length - 1);
      expect(restored?.cursors.length).toBe(1);
    }
    expect(undo.undo()).toBe(false);
    undo.free();
  });

  test("max undo steps after remote update and undo", () => {
    const doc = makeDoc(1);
    const text = doc.getText("text");
    const undo = new UndoManager(doc, { maxUndoSteps: 3, mergeInterval: 0 });

    text.insert(0, "A");
    doc.commit();

    const remote = roundTripSnapshot(doc, 2);
    remote.getText("text").insert(0, "R");
    remote.commit();

    applyUpdate(remote, doc, null);
    expect(undo.undo()).toBeTruthy();
    expect(text.toString()).toBe("R");

    for (let i = 0; i < 4; i++) {
      text.insert(text.length, i.toString());
      doc.commit();
    }

    expect(doc.toJSON()).toStrictEqual({
      text: "R0123",
    });
  });

  test("Skip chosen events", () => {
    const doc = new LoroDoc();
    const undo = new UndoManager(doc, {
      maxUndoSteps: 100,
      mergeInterval: 0,
      excludeOriginPrefixes: ["sys:"],
    });
    doc.getText("text").insert(0, "hello");
    doc.commit();
    doc.getText("text").insert(0, "1");
    doc.commit({ origin: "sys:test" });
    doc.getText("text").insert(2, "2");
    doc.commit({ origin: "sys:test" });
    doc.getText("text").insert(4, "3");
    doc.commit({ origin: "sys:test" });
    doc.getText("text").insert(8, " world!");
    doc.commit();
    doc.getText("text").insert(0, "Alice ");
    doc.commit();
    expect(doc.toJSON()).toStrictEqual({
      text: "Alice 1h2e3llo world!",
    });
    undo.undo();
    expect(doc.toJSON()).toStrictEqual({
      text: "1h2e3llo world!",
    });
    undo.undo();
    expect(doc.toJSON()).toStrictEqual({
      text: "1h2e3llo",
    });
    undo.undo();
    expect(doc.toJSON()).toStrictEqual({
      text: "123",
    });
    expect(undo.canUndo()).toBeFalsy();
    undo.redo();
    expect(doc.toJSON()).toStrictEqual({
      text: "1h2e3llo",
    });
    undo.redo();
    expect(doc.toJSON()).toStrictEqual({
      text: "1h2e3llo world!",
    });
    expect(undo.redo()).toBeTruthy();
    expect(doc.toJSON()).toStrictEqual({
      text: "Alice 1h2e3llo world!",
    });
    expect(undo.redo()).toBeFalsy();
  });

  test("undo event's origin", async () => {
    const doc = new LoroDoc();
    let undoing = false;
    let ran = false;
    doc.subscribe((e) => {
      if (undoing) {
        expect(e.origin).toBe("undo");
        ran = true;
      }
    });

    const undo = new UndoManager(doc, {});
    doc.getText("text").insert(0, "hello");
    doc.commit();
    await nextTick(10);
    undoing = true;
    undo.undo();
    await nextTick(10);
    expect(ran).toBeTruthy();
  });

  test("undo event listener", async () => {
    const doc = new LoroDoc();
    let pushReturn: null | number = null;
    let expectedValue: null | number = null;

    let pushTimes = 0;
    let popTimes = 0;
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      onPop: (isUndo, value, counterRange) => {
        expect(value.value).toBe(expectedValue);
        expect(value.cursors).toStrictEqual([]);
        popTimes += 1;
      },
      onPush: (isUndo, counterRange) => {
        pushTimes += 1;
        return { value: pushReturn, cursors: [] };
      },
    });

    doc.getText("text").insert(0, "hello");
    pushReturn = 1;
    doc.commit();
    doc.getText("text").insert(5, " world");
    pushReturn = 2;
    doc.commit();
    doc.getText("text").insert(0, "alice ");
    pushReturn = 3;
    doc.commit();
    expect(pushTimes).toBe(3);
    expect(popTimes).toBe(0);

    for (const [idx, expected] of [3, 2, 1].entries()) {
      expectedValue = expected;
      undo.undo();
      expect(pushTimes).toBe(4 + idx);
      expect(popTimes).toBe(1 + idx);
    }
  });

  test("undo cursor transform", async () => {
    const doc = new LoroDoc();
    let cursors: Cursor[] = [];
    let poppedCursors: Cursor[] = [];
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      onPop: (isUndo, value, counterRange) => {
        poppedCursors = value.cursors;
      },
      onPush: () => {
        return { value: null, cursors: cursors };
      },
    });

    doc.getText("text").insert(0, "hello world");
    doc.commit();
    cursors = [
      doc.getText("text").getCursor(0)!,
      doc.getText("text").getCursor(5)!,
      doc.getText("text").getCursor(100)!,
    ];
    doc.getText("text").delete(0, 6);
    doc.commit();
    expect(poppedCursors.length).toBe(0);
    undo.undo();
    expect(poppedCursors.length).toBe(3);
    expect(doc.toJSON()).toStrictEqual({
      text: "hello world",
    });
    for (const [idx, expectedOffset] of [
      [0, 0],
      [1, 5],
      [2, 11],
    ] as const) {
      expect(expectCursorPos(doc, poppedCursors[idx]).offset).toBe(expectedOffset);
    }
  });

  test("onPush sees a local edit before its document and text subscribers", () => {
    const doc = new LoroDoc();
    const text = doc.getText("text");
    const calls: string[] = [];
    const stopDoc = doc.subscribe(() => calls.push("doc"));
    const stopText = text.subscribe(() => calls.push("text"));
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      onPush: () => {
        calls.push(`push ${text.length}`);
        return { value: null, cursors: [] };
      },
    });

    for (const s of ["a", "bc"]) {
      text.insert(text.length, s);
      doc.commit();
    }
    expect(calls).toEqual(["push 1", "text", "doc", "push 3", "text", "doc"]);
    stopText();
    stopDoc();
    undo.free();
  });

  test("it can retrieve event in onPush event", async () => {
    const doc = new LoroDoc();
    let ran = false;
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      onPush: (isUndo, counterRange, event) => {
        expect(event).toBeDefined();
        expect(event?.by).toBe("local");
        expect(event?.origin).toBe("test");
        ran = true;
        return { value: null, cursors: [] };
      },
    });

    doc.getText("text").insert(0, "hello");
    doc.commit({ origin: "test" });
    await nextTick(1);
    expect(ran).toBeTruthy();
  });

  test("should automatically push to undo stack", async () => {
    const doc = new LoroDoc();
    let counter = 0;
    new UndoManager(doc, {
      onPush: () => {
        counter += 1;
        return { value: null, cursors: [] };
      },
    });

    doc.getText("text").insert(0, "hello");
    doc.commit();
    expect(counter).toBe(1);

    doc.getText("text").insert(0, "world");
    doc.commit();
    expect(counter).toBe(2);
  });

  test("should group together local changes", async () => {
    const doc = new LoroDoc();
    const undoManager = new UndoManager(doc, {});
    const text = doc.getText("text");

    undoManager.groupStart();

    text.update("hello", undefined);
    doc.commit();

    text.update("world", undefined);
    doc.commit();

    undoManager.groupEnd();

    undoManager.undo();

    expect(text.toString()).toBe("");
  });

  test("should groups should split on conflicting remote changes", async () => {
    expect(runRemoteGroupTest(true)).toBe("hello world world");
  });

  test("should groups should not split on non-conflicting remote changes", () => {
    expect(runRemoteGroupTest(false)).toBe("");
  });

  test("undo tree move", () => {
    const doc = makeDoc(1);
    const undo = new UndoManager(doc, {
      mergeInterval: 0,
      maxUndoSteps: 100,
    });

    const tree = doc.getTree("1");
    tree.enableFractionalIndex(3);

    const a = tree.createNode(undefined, 0);
    a.data.set("title", "a");
    doc.commit();

    const b = tree.createNode(undefined, 1);
    b.data.set("title", "b");
    doc.commit();
    const docJson = doc.toJSON();
    tree.move(a.id, undefined, 1);
    doc.commit();
    undo.undo();
    const docJson1 = doc.toJSON();
    expect(docJson).toStrictEqual(docJson1);
  });

  test("avoid rust recursive use error", () => {
    const doc = new LoroDoc();
    const undoManager = new UndoManager(doc, {});
    undoManager.setOnPush(() => {
      undoManager.canUndo();
      return { cursors: [], value: null };
    });
    doc.getText("text").insert(0, "hello");
    doc.commit();
  });

  test("undo and redo keep another peer's later map write", () => {
    const [a, b] = makePeerDocs(2);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getMap("m").set("k", "a");
    a.getMap("m").set("j", "a");
    a.commit();
    applyUpdate(a, b, null);
    b.getMap("m").set("k", "b");
    b.commit();
    applyUpdate(b, a);

    undo.undo();
    expect(a.toJSON()).toStrictEqual({ m: { k: "b" } });
    undo.redo();
    expect(a.toJSON()).toStrictEqual({ m: { k: "b", j: "a" } });
  });

  test("undo deleting a MovableList element revived by a remote move (#1234)", () => {
    const { doc, remote, list, undo } = setupSequencePair();

    list.delete(0, 1);
    doc.commit();

    remote.getMovableList("sequence").move(0, 1);
    remote.commit();

    expect(undo.undo()).toBe(true);
    expect(list.toArray()).toEqual(["a", "b"]);

    doc.import(remote.export({ mode: "snapshot" }));
    expect(list.toArray()).toEqual(["a", "b", "a"]);

    list.delete(2, 1);
    doc.commit();
    expect(list.toArray()).toEqual(["a", "b"]);
    expect(undo.canUndo()).toBe(true);

    expect(undo.undo()).toBe(true);
    expect(list.toArray()).toEqual(["a", "b", "a"]);
  });

  test("undo then redo MovableList move after remote move revives original anchor (#1234)", () => {
    const { doc, remote, list, undo } = setupSequencePair();

    list.move(0, 1);
    doc.commit();

    list.delete(0, 1);
    doc.commit();
    expect(undo.undo()).toBe(true);

    remote.getMovableList("sequence").move(1, 0);
    remote.commit();
    doc.import(remote.export({ mode: "snapshot" }));

    const before = list.toArray();
    expect(before).toEqual(["b", "b", "a"]);

    expect(undo.undo()).toBe(true);
    expect(undo.redo()).toBe(true);
    expect(list.toArray()).toEqual(before);
  });

  test("doc.free cleans up self-referencing subscribe unsub closure", async () => {
    const WeakRefCtor = (global as unknown as {
      WeakRef?: new <T extends object>(target: T) => { deref(): T | undefined };
    }).WeakRef;
    const setup = () => {
      const doc = new LoroDoc();
      let fired = 0;
      let unsub!: () => void;
      const callback = () => {
        fired += 1;
        if (fired > 10) unsub();
      };
      const ref = WeakRefCtor ? new WeakRefCtor(callback) : undefined;
      unsub = doc.subscribe(callback);
      doc.getText("t").insert(0, "a");
      doc.commit();
      expect(fired).toBe(1);
      doc.free();
      return { unsub, ref };
    };
    const { unsub, ref } = setup();
    if (ref && typeof global.gc === "function") {
      // Do not call `ref.deref()` before GC: WeakRef.prototype.deref() keeps
      // the target alive for the remainder of the current job.
      for (let i = 0; i < 15; i++) {
        await new Promise((r) => setImmediate(r));
        global.gc();
      }
      expect(ref.deref()).toBeUndefined();
    }
    // Calling unsub after doc.free() must be a safe no-op.
    unsub();
  });
});

test("omitted cursors and throwing cursor getters do not retain the undo callback or publish partial metadata", () => {
  const result = spawnSync(process.execPath, ["--expose-gc", "-e", `
    const assert = require("node:assert/strict");
    const { LoroDoc, UndoManager } = require("./nodejs/index.js");
    const errors = [];
    process.on("unhandledRejection", error => errors.push(String(error)));
    function exercise(mode) {
      const doc = new LoroDoc();
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      const popped = [];
      undo.setOnPop((_isUndo, value) => popped.push(value.value));
      const callback = () => {
        if (mode === "omitted") return { value: 1 };
        if (mode === "u8") {
          return { value: new Uint8Array([1, 2]), cursors: [] };
        }
        if (mode === "proxy_u8") {
          return { value: new Proxy(new Uint8Array([1, 2]), {}), cursors: [] };
        }
        if (mode === "proxy_u8_throw") {
          return {
            value: new Proxy(new Uint8Array([1]), {
              get() { throw Error("proxy_u8"); },
            }),
            cursors: [],
          };
        }
        let cursors = [];
        if (mode === "index") {
          Object.defineProperty(cursors, 0, { get() { throw Error("index"); } });
        } else if (mode === "length") {
          cursors = new Proxy([], { get() { throw Error("length"); } });
        } else if (mode === "revoked") {
          const pair = Proxy.revocable([], {});
          pair.revoke();
          cursors = pair.proxy;
        }
        return { value: 1, cursors };
      };
      const ref = new WeakRef(callback);
      undo.setOnPush(callback);
      const text = doc.getText("t");
      text.insert(0, "a");
      doc.commit();
      if (mode === "normal" || mode === "omitted") {
        assert.equal(undo.topUndoValue(), 1);
        assert.equal(undo.undo(), true);
        assert.deepEqual(popped, [1]);
      } else if (mode === "u8") {
        assert.deepEqual(Array.from(undo.topUndoValue()), [1, 2]);
      } else {
        assert.ok(undo.topUndoValue() == null);
      }
      // Verify the global WASM pending event queue is never wedged for other docs.
      const other = new LoroDoc();
      let fired = 0;
      other.subscribe(() => { fired += 1; });
      other.getText("t").insert(0, "b");
      other.commit();
      assert.equal(fired, 1, "mode " + mode + " wedged global pending events");
      other.free();
      text.free();
      undo.free();
      doc.free();
      return ref;
    }
    const refs = ["normal", "omitted", "u8", "proxy_u8", "proxy_u8_throw", "index", "length", "revoked"].map(exercise);
    let turns = 0;
    setImmediate(function collect() {
      global.gc();
      if (++turns < 15) return setImmediate(collect);
      assert.equal(errors.length, 5);
      for (const ref of refs) assert.equal(ref.deref(), undefined);
    });
  `], { cwd: fileURLToPath(new URL("..", import.meta.url)), encoding: "utf8" });
  expect(result.status, result.stderr).toBe(0);
});
