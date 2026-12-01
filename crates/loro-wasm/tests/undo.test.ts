import { Cursor, LoroDoc, LoroMap, UndoManager } from "../bundler/index";
import { describe, expect, test, vi } from "vitest";
import { expectDefined } from "./helpers";

describe("undo", () => {
  test.each([false, true])(
    "importBatch preserves undo and redo (redo=%s)",
    (redo) => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const undo = new UndoManager(doc, {});
      doc.getMap("local").set("value", 1);
      doc.commit();
      if (redo) expect(undo.undo()).toBe(true);
      const events: { by: string; origin?: string }[] = [];
      doc.subscribe((event) => events.push(event));
      const blobs = [2, 3].map((peer) => {
        const remote = new LoroDoc();
        remote.setPeerId(peer);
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
    "a step a remote delete left with no effect is dropped; undo reaches the earlier item (parent=%s)",
    (parent) => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const list = doc.getMovableList("list");
      list.insert(0, 1);
      list.insert(1, 2);
      doc.commit();
      const remote = new LoroDoc();
      remote.setPeerId(2);
      remote.import(doc.export({ mode: "snapshot" }));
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
      remote.import(doc.export({ mode: "update" }));
      remote.getMovableList("list").delete(0, 1);
      remote.commit();
      doc.import(remote.export({ mode: "update" }));

      // The inserted element is gone, and its step went with it when the
      // deletion was imported: one call undoes the item before it.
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

  test("a redo step a remote delete left with no effect is dropped; redo reaches the parent creation", () => {
    const doc = new LoroDoc();
    doc.setPeerId(1);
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
    const remote = new LoroDoc();
    remote.setPeerId(2);
    remote.import(doc.export({ mode: "snapshot" }));
    remote.getMovableList("list").delete(0, 1);
    remote.commit();
    doc.import(remote.export({ mode: "update" }));

    // Redoing the move has nothing to move any more: that step is gone, and
    // one call redoes the parent creation.
    const before = doc.toJSON();
    expect(undo.canRedo()).toBe(true);
    expect(undo.canUndo()).toBe(false);
    expect(undo.redo()).toBe(true);
    expect(root.get("parent")).toBeDefined();
    expect(undo.canRedo()).toBe(false);
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual(before);
  });

  describe("steps that remote changes left with no effect", () => {
    const pair = () => {
      const a = new LoroDoc();
      a.setPeerId(1);
      const b = new LoroDoc();
      b.setPeerId(2);
      return { a, b };
    };
    const send = (from: LoroDoc, to: LoroDoc) => {
      to.import(from.export({ mode: "update", from: to.oplogVersion() }));
    };

    test("deleted text: canUndo turns false without an undo call, and onPop is not called", () => {
      const { a, b } = pair();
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
      send(a, b);

      // Part of it is deleted: the step still has an effect.
      b.getText("text").delete(0, 2);
      b.commit();
      send(b, a);
      expect(undo.canUndo()).toBe(true);

      // All of it is deleted: the step is removed when the change arrives.
      b.getText("text").delete(0, 2);
      b.commit();
      send(b, a);
      expect(a.getText("text").toString()).toBe("");
      expect(undo.canUndo()).toBe(false);
      expect(popped).toEqual([]);
      expect(pushed).toBe(1);
      expect(undo.undo()).toBe(false);
      expect(popped).toEqual([]);
      expect(undo.canRedo()).toBe(false);
      undo.free();
    });

    test("one undo call performs the previous step that has an effect", () => {
      const { a, b } = pair();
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
      send(a, b);
      b.getMap("map").set("color", "blue");
      b.commit();
      send(b, a);

      // Another peer's write decides `color` now: undoing mine would change
      // nothing, so that step is gone.
      expect(undo.canUndo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { color: "blue" } });
      // Only the step that was performed is reported.
      expect(popped).toEqual([1]);
      expect(undo.canUndo()).toBe(false);
      expect(undo.redo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { kept: 1, color: "blue" } });
      undo.free();
    });

    test("a partly dead step stays and undoes what is left", () => {
      const { a, b } = pair();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("map").set("x", 1);
      a.getMap("map").set("y", 1);
      a.commit();
      send(a, b);
      b.getMap("map").set("x", 2);
      b.commit();
      send(b, a);
      expect(undo.canUndo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(a.toJSON()).toStrictEqual({ map: { x: 2 } });
      undo.free();
    });

    test("a tree move dies when another peer deletes the node", () => {
      const { a, b } = pair();
      const tree = a.getTree("tree");
      const parent = tree.createNode();
      const node = tree.createNode();
      a.commit();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      tree.move(node.id, parent.id);
      a.commit();
      expect(undo.canUndo()).toBe(true);
      send(a, b);
      b.getTree("tree").delete(node.id);
      b.commit();
      send(b, a);
      expect(undo.canUndo()).toBe(false);
      expect(undo.undo()).toBe(false);
      undo.free();
    });

    test("a redo step dies when another peer overwrites what the undo restored", () => {
      const { a, b } = pair();
      a.getMap("map").set("k", 0);
      a.commit();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("map").set("k", 1);
      a.commit();
      expect(undo.undo()).toBe(true);
      expect(undo.canRedo()).toBe(true);
      send(a, b);
      b.getMap("map").set("k", 2);
      b.commit();
      send(b, a);
      expect(undo.canRedo()).toBe(false);
      expect(undo.redo()).toBe(false);
      expect(a.toJSON()).toStrictEqual({ map: { k: 2 } });
      undo.free();
    });
  });

  test("basic text undo", () => {
    const doc = new LoroDoc();
    doc.setPeerId(1);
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
      const clock = vi.spyOn(Date, "now").mockReturnValue(100000);
      try {
        const doc = new LoroDoc();
        const text = doc.getText("text");
        const undo = new UndoManager(doc, { mergeInterval });
        if (grouped) undo.groupStart();
        text.insert(0, "a");
        doc.commit();
        clock.mockReturnValue(100000 + delta);
        text.insert(1, "b");
        doc.commit();
        if (grouped) undo.groupEnd();

        expect(undo.undo()).toBe(true);
        expect(text.toString()).toBe(merges ? "" : "a");
        expect(undo.redo()).toBe(true);
        expect(text.toString()).toBe("ab");
      } finally {
        clock.mockRestore();
      }
    },
  );

  test("import starts a new merge window and preserves onPush metadata", () => {
    const clock = vi.spyOn(Date, "now").mockReturnValue(100000);
    try {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const remote = new LoroDoc();
      remote.setPeerId(2);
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

      clock.mockReturnValue(100300);
      text.delete(0, 1);
      doc.commit();
      clock.mockReturnValue(100600);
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
    } finally {
      clock.mockRestore();
    }
  });

  test("merge", async () => {
    const doc = new LoroDoc();
    const undo = new UndoManager(doc, { maxUndoSteps: 100, mergeInterval: 50 });
    for (let i = 0; i < 10; i++) {
      doc.getText("text").insert(i, i.toString());
      doc.commit();
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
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
          expect(expectDefined(doc.getCursorPos(cursor)).offset).toBe(0);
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
    const doc = new LoroDoc();
    doc.setPeerId(1);
    const text = doc.getText("text");
    const undo = new UndoManager(doc, { maxUndoSteps: 3, mergeInterval: 0 });

    text.insert(0, "A");
    doc.commit();

    const remote = new LoroDoc();
    remote.setPeerId(2);
    remote.import(doc.export({ mode: "snapshot" }));
    remote.getText("text").insert(0, "R");
    remote.commit();

    doc.import(remote.export({ mode: "update" }));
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
    await new Promise((r) => setTimeout(r, 10));
    undoing = true;
    undo.undo();
    await new Promise((r) => setTimeout(r, 10));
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

    expectedValue = 3;
    undo.undo();
    expect(pushTimes).toBe(4);
    expect(popTimes).toBe(1);

    expectedValue = 2;
    undo.undo();
    expect(pushTimes).toBe(5);
    expect(popTimes).toBe(2);

    expectedValue = 1;
    undo.undo();
    expect(pushTimes).toBe(6);
    expect(popTimes).toBe(3);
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
    const cursor0 = expectDefined(
      doc.getCursorPos(poppedCursors[0]),
      "cursor pos missing",
    );
    const cursor1 = expectDefined(
      doc.getCursorPos(poppedCursors[1]),
      "cursor pos missing",
    );
    const cursor2 = expectDefined(
      doc.getCursorPos(poppedCursors[2]),
      "cursor pos missing",
    );
    expect(cursor0.offset).toBe(0);
    expect(cursor1.offset).toBe(5);
    expect(cursor2.offset).toBe(11);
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
    await new Promise((r) => setTimeout(r, 1));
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
    const doc = new LoroDoc();
    const undoManager = new UndoManager(doc, {});

    undoManager.groupStart();

    let text = doc.getText("text");
    text.update("hello", undefined);
    doc.commit();
    text.update("hello world", undefined);
    doc.commit();

    let snapshot = doc.export({ mode: "snapshot" });

    const doc2 = new LoroDoc();
    doc2.import(snapshot);
    doc2.getText("text").update("hello world world", undefined);
    doc2.commit();
    const update = doc2.export({ mode: "update" });

    doc.import(update);

    doc.getText("text").update("hello world world world", undefined);

    doc.commit();

    undoManager.groupEnd();

    undoManager.undo();

    expect(text.toString()).toBe("hello world world");
  });

  test("should groups should not split on non-conflicting remote changes", () => {
    const doc = new LoroDoc();
    const undoManager = new UndoManager(doc, {});
    undoManager.groupStart();

    let text = doc.getText("text");
    text.update("hello", undefined);
    doc.commit();
    text.update("hello world", undefined);
    doc.commit();

    let snapshot = doc.export({ mode: "snapshot" });

    const doc2 = new LoroDoc();
    doc2.import(snapshot);
    doc2.getText("text2").update("hello world world", undefined);
    doc2.commit();
    const update = doc2.export({ mode: "update" });

    doc.import(update);

    doc.getText("text").update("hello world world world", undefined);

    doc.commit();

    undoManager.groupEnd();

    undoManager.undo();

    expect(text.toString()).toBe("");
  });

  test("undo tree move", () => {
    const doc = new LoroDoc();
    doc.setPeerId(1);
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
    const a = new LoroDoc();
    a.setPeerId(1);
    const b = new LoroDoc();
    b.setPeerId(2);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getMap("m").set("k", "a");
    a.getMap("m").set("j", "a");
    a.commit();
    b.import(a.export({ mode: "update" }));
    b.getMap("m").set("k", "b");
    b.commit();
    a.import(b.export({ mode: "update", from: a.oplogVersion() }));

    undo.undo();
    expect(a.toJSON()).toStrictEqual({ m: { k: "b" } });
    undo.redo();
    expect(a.toJSON()).toStrictEqual({ m: { k: "b", j: "a" } });
  });

  test("undo deleting a MovableList element revived by a remote move (#1234)", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const remote = new LoroDoc();
    remote.setPeerId("2");

    const list = doc.getMovableList("sequence");
    list.insert(0, "a");
    list.insert(1, "b");
    doc.commit();
    remote.import(doc.export({ mode: "snapshot" }));

    const undo = new UndoManager(doc, { mergeInterval: 0 });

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
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const remote = new LoroDoc();
    remote.setPeerId("2");

    const list = doc.getMovableList("sequence");
    list.insert(0, "a");
    list.insert(1, "b");
    doc.commit();
    remote.import(doc.export({ mode: "snapshot" }));

    const undo = new UndoManager(doc, { mergeInterval: 0 });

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
});
