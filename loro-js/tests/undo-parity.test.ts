import { describe, expect, test } from "vitest";
import type * as Js from "../src/index";
import { LoroDoc as JsLoroDoc, UndoManager as JsUndoManager } from "../src/index";
import { getRuntimeCases, syncDocs } from "./support/test-utils";

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, LoroList, LoroMap, LoroMovableList, LoroText, UndoManager } = engine;

  function makeDoc(peer: number): Js.LoroDoc {
    const doc = new LoroDoc();
    doc.setPeerId(peer);
    return doc;
  }

  function styledDoc(
    peer: number,
    styles: Record<string, { expand: "before" | "after" | "both" | "none" }>,
  ): Js.LoroDoc {
    const doc = makeDoc(peer);
    doc.configTextStyle(styles);
    return doc;
  }

  function send(from: Js.LoroDoc, to: Js.LoroDoc): void {
    to.import(from.export({ mode: "update", from: to.version() }));
  }

  describe(`${name} UndoManager parity`, () => {
    test("onPush runs before container and doc subscribers with canUndo() already true", () => {
      const doc = makeDoc(1);
      const order: string[] = [];
      let canUndoInPush = false;
      const undo = new UndoManager(doc, {
        mergeInterval: 0,
        onPush: (isUndo, range, event) => {
          order.push(
            `push:${isUndo}:${range.start}-${range.end}:${event?.origin ?? "none"}`,
          );
          canUndoInPush = undo.canUndo();
          return { value: "meta-1" };
        },
      });
      doc.getText("text").subscribe(() => order.push("text"));
      doc.subscribe(() => order.push("doc"));

      doc.getText("text").insert(0, "a");
      doc.commit();

      expect(canUndoInPush).toBe(true);
      expect(order).toEqual(["push:true:0-1:", "text", "doc"]);
      expect(undo.topUndoValue()).toBe("meta-1");
    });

    test("merging keeps first commit metadata and omitted cursors defaults to []", () => {
      const doc = makeDoc(1);
      const popped: unknown[] = [];
      let pushCount = 0;
      const undo = new UndoManager(doc, {
        mergeInterval: 1000,
        onPush: () => {
          pushCount += 1;
          return { value: `v${pushCount}` };
        },
        onPop: (isUndo, value) => {
          popped.push({ isUndo, value });
        },
      });

      const t = doc.getText("t");
      t.insert(0, "a");
      doc.commit();
      t.insert(1, "b");
      doc.commit();

      expect(pushCount).toBe(2);
      expect(undo.topUndoValue()).toBe("v1");
      expect(undo.undo()).toBe(true);
      expect(popped).toEqual([{ isUndo: true, value: { value: "v1", cursors: [] } }]);
      expect(t.toString()).toBe("");
      expect(undo.canUndo()).toBe(false);
      expect(undo.canRedo()).toBe(true);
    });

    test("groupStart is non-nestable, rejects detached doc, and extra groupEnd is a no-op", () => {
      const doc = makeDoc(1);
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      undo.groupEnd(); // extra groupEnd is a no-op
      undo.groupStart();
      expect(() => undo.groupStart()).toThrow(/already an active undo group/);
      doc.getText("t").insert(0, "a");
      doc.commit();
      doc.getText("t").insert(1, "b");
      doc.commit();
      undo.groupEnd();
      undo.groupEnd();

      expect(undo.undo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("");
      expect(undo.canUndo()).toBe(false);

      doc.checkout([]);
      expect(() => undo.groupStart()).toThrow(/detached/i);
    });

    test("group merges across disjoint import and splits across overlapping import", () => {
      for (const overlapping of [false, true]) {
        const a = makeDoc(1);
        const b = makeDoc(2);
        const undo = new UndoManager(a, { mergeInterval: 0 });
        undo.groupStart();
        a.getMap("a").set("k1", 1);
        a.commit();
        b.getMap(overlapping ? "a" : "b").set("remote", 10);
        b.commit();
        send(b, a);
        a.getMap("a").set("k2", 2);
        a.commit();
        undo.groupEnd();

        expect(undo.undo()).toBe(true);
        expect(a.getMap("a").get("k2")).toBeUndefined();
        expect(a.getMap("a").get("k1")).toBe(overlapping ? 1 : undefined);
        expect(a.getMap("b").get("remote")).toBe(overlapping ? undefined : 10);
        expect(undo.canUndo()).toBe(overlapping);
      }
    });

    test("setPeerId updates peer(), clears stacks, and keeps active group open", () => {
      const doc = makeDoc(1);
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      undo.groupStart();
      doc.getText("t").insert(0, "hello");
      doc.commit();
      expect(undo.canUndo()).toBe(true);
      doc.setPeerId(2);
      expect(undo.peer()).toBe("2");
      expect(undo.canUndo()).toBe(false);
      expect(undo.canRedo()).toBe(false);
      expect(() => undo.groupStart()).toThrow(/already an active undo group/);
      undo.groupEnd();
    });

    test("pause/resume preserves stacks across checkout round-trip; unpaused checkout clears stacks", () => {
      const doc = makeDoc(1);
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      doc.getText("t").insert(0, "a");
      doc.commit();
      const f1 = doc.frontiers();
      doc.getText("t").insert(1, "b");
      doc.commit();

      undo.pause();
      doc.checkout(f1);
      expect(undo.canUndo()).toBe(true);
      doc.checkoutToLatest();
      undo.resume();
      expect(undo.canUndo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(doc.getText("t").toString()).toBe("a");

      doc.checkout([]);
      expect(undo.canUndo()).toBe(false);
      doc.checkoutToLatest();
      expect(undo.canUndo()).toBe(false);
    });

    test("maxUndoBytes, usedBytes, maxUndoSteps, excludeOriginPrefixes, clearUndo/clearRedo/clear", () => {
      const doc = makeDoc(1);
      const undo = new UndoManager(doc, {
        mergeInterval: 0,
        excludeOriginPrefixes: ["sys:"],
      });
      undo.addExcludeOriginPrefix("bot:");
      const t = doc.getText("t");
      t.insert(0, "ignored");
      doc.commit({ origin: "sys:init" });
      t.insert(7, "also-ignored");
      doc.commit({ origin: "bot:run" });
      expect(undo.canUndo()).toBe(false);

      t.insert(t.length, "one");
      doc.commit();
      t.insert(t.length, "two");
      doc.commit();
      t.insert(t.length, "three");
      doc.commit();
      expect(undo.usedBytes()).toBeGreaterThan(0);

      undo.setMaxUndoSteps(2);
      expect(undo.undo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(undo.canUndo()).toBe(false);
      expect(undo.canRedo()).toBe(true);

      undo.clearRedo();
      expect(undo.canRedo()).toBe(false);

      t.insert(t.length, "x".repeat(200));
      doc.commit();
      expect(undo.usedBytes()).toBeGreaterThan(200);
      expect(() => undo.setMaxUndoBytes(-1)).toThrow(/non-negative integer/i);
      undo.setMaxUndoBytes(0);
      expect(undo.canUndo()).toBe(false);
      expect(undo.canRedo()).toBe(false);
      undo.clear();
      expect(undo.isPaused()).toBe(false);
    });

    test("cursor transform onPop follows remote edits", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const t = a.getText("t");
      t.insert(0, "hello");
      a.commit();
      send(a, b);
      const cursor = t.getCursor(5, 0)!;
      const popped: Js.Cursor[] = [];
      const undo = new UndoManager(a, {
        mergeInterval: 0,
        onPush: () => ({ value: null, cursors: [cursor] }),
        onPop: (_isUndo, val) => {
          popped.push(...val.cursors);
        },
      });
      t.insert(5, " world");
      a.commit();
      b.getText("t").insert(0, ">> ");
      b.commit();
      send(b, a);
      expect(undo.undo()).toBe(true);
      expect(t.toString()).toBe(">> hello");
      expect(popped).toHaveLength(1);
      expect(a.getCursorPos(popped[0]!)?.offset).toBe(8);
    });

    test("ownership & provenance: collaborator overwrite preserved, restored collaborator value stays theirs", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("m").set("k", "a1");
      a.commit();
      send(a, b);
      b.getMap("m").set("k", "b1");
      b.commit();
      send(b, a);
      a.getMap("m").set("k", "a2");
      a.commit();

      // Undo a2 -> restores b1 (collaborator's value).
      expect(undo.undo()).toBe(true);
      expect(a.getMap("m").get("k")).toBe("b1");
      // Undo a1 -> b1 is still owned by collaborator B, so leave it alone!
      undo.undo();
      expect(a.getMap("m").get("k")).toBe("b1");
      // Redo brings a1 then a2 back (Rule 4).
      while (undo.canRedo()) undo.redo();
      expect(a.getMap("m").get("k")).toBe("a2");
    });

    test("loser scan: undoing own winning map write restores losing concurrent peer write", () => {
      const a = makeDoc(2); // higher peer wins tie
      const b = makeDoc(1);
      a.getMap("m").set("k", "init");
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMap("m").set("k", "a-win");
      a.commit();
      b.getMap("m").set("k", "b-lose");
      b.commit();
      send(b, a);
      expect(a.getMap("m").get("k")).toBe("a-win");

      expect(undo.undo()).toBe(true);
      expect(a.getMap("m").get("k")).toBe("b-lose");
      syncDocs(a, b);
      expect(b.getMap("m").get("k")).toBe("b-lose");
    });

    test("loser scan: undoing own winning movable-list set restores losing concurrent set", () => {
      const a = makeDoc(2);
      const b = makeDoc(1);
      a.getMovableList("l").push("init");
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getMovableList("l").set(0, "a-win");
      a.commit();
      b.getMovableList("l").set(0, "b-lose");
      b.commit();
      send(b, a);
      expect(a.getMovableList("l").toArray()).toEqual(["a-win"]);

      expect(undo.undo()).toBe(true);
      expect(a.getMovableList("l").toArray()).toEqual(["b-lose"]);
    });

    test("dead-step skipping skips dead map/text/tree steps without onPop", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const popped: string[] = [];
      const undo = new UndoManager(a, {
        mergeInterval: 0,
        onPush: () => ({ value: `step-${a.opCount()}` }),
        onPop: (_isUndo, v) => popped.push(JSON.stringify(v.value)),
      });
      a.getMap("m").set("keep", 1);
      a.commit();
      a.getMap("m").set("overwritten", "a");
      a.commit();
      send(a, b);
      b.getMap("m").set("overwritten", "b");
      b.commit();
      send(b, a);

      // `canUndo()` still reflects raw stack presence.
      expect(undo.canUndo()).toBe(true);
      // Dead `overwritten` step is skipped silently and `keep` is undone in the same call!
      expect(undo.undo()).toBe(true);
      expect(a.getMap("m").get("overwritten")).toBe("b");
      expect(a.getMap("m").get("keep")).toBeUndefined();
      expect(popped).toHaveLength(1);
      expect(undo.canUndo()).toBe(false);
    });

    test("text styles: undo keeps collaborator's later value (#1229)", () => {
      const a = styledDoc(1, { color: { expand: "after" } });
      const b = styledDoc(2, { color: { expand: "after" } });
      a.getText("text").insert(0, "x");
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").mark({ start: 0, end: 1 }, "color", "red");
      a.commit();
      send(a, b);
      b.getText("text").mark({ start: 0, end: 1 }, "color", "blue");
      b.commit();
      send(b, a);

      const blue = [{ insert: "x", attributes: { color: "blue" } }];
      expect(a.getText("text").toDelta()).toEqual(blue);
      undo.undo();
      expect(a.getText("text").toDelta()).toEqual(blue);
      undo.redo();
      expect(a.getText("text").toDelta()).toEqual(blue);
    });

    test("text styles: redo keeps collaborator's removal (#1229 case 2)", () => {
      const a = styledDoc(1, { color: { expand: "after" } });
      const b = styledDoc(2, { color: { expand: "after" } });
      a.getText("text").insert(0, "x");
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").mark({ start: 0, end: 1 }, "color", "red");
      a.commit();
      send(a, b);
      b.getText("text").unmark({ start: 0, end: 1 }, "color");
      b.commit();

      expect(undo.undo()).toBe(true);
      send(b, a);
      undo.redo();
      expect(a.getText("text").toDelta()).toEqual([{ insert: "x" }]);
    });

    test("text styles: undo removes style from concurrent insert it absorbed (#1009)", () => {
      for (const [peerA, peerB] of [
        [1, 2],
        [2, 1],
      ] as const) {
        const a = styledDoc(peerA, { bold: { expand: "after" } });
        const b = styledDoc(peerB, { bold: { expand: "after" } });
        const undo = new UndoManager(a, { mergeInterval: 0 });
        a.getText("text").insert(0, "important note");
        a.commit();
        send(a, b);
        a.getText("text").mark({ start: 0, end: 9 }, "bold", true);
        a.commit();
        b.getText("text").insert(0, "very ");
        b.commit();
        send(b, a);

        expect(undo.undo()).toBe(true);
        expect(a.getText("text").toDelta()).toEqual([{ insert: "very important note" }]);
      }
    });

    test("text styles: adjacent restored styles keep their own writers", () => {
      const a = styledDoc(1, { color: { expand: "after" } });
      const b = styledDoc(2, { color: { expand: "after" } });
      a.getText("text").insert(0, "😀y");
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").mark({ start: 0, end: 2 }, "color", "blue");
      a.commit();
      send(a, b);
      b.getText("text").mark({ start: 2, end: 3 }, "color", "blue");
      b.commit();
      send(b, a);
      a.getText("text").mark({ start: 0, end: 3 }, "color", "red");
      a.commit();

      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "😀y", attributes: { color: "blue" } },
      ]);
      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "😀" },
        { insert: "y", attributes: { color: "blue" } },
      ]);
    });

    test("text styles: redo re-applies own style over a value its undo restored", () => {
      const a = styledDoc(1, { color: { expand: "after" } });
      const b = styledDoc(2, { color: { expand: "after" } });
      a.getText("text").insert(0, "😀y");
      a.commit();
      send(a, b);
      b.getText("text").mark({ start: 0, end: 3 }, "color", "blue");
      b.commit();
      send(b, a);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").mark({ start: 0, end: 3 }, "color", "red");
      a.commit();
      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "😀y", attributes: { color: "blue" } },
      ]);
      expect(undo.redo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "😀y", attributes: { color: "red" } },
      ]);
    });

    test("tree deletion undo emits 1 op preserving subtree and metadata", () => {
      const doc = makeDoc(1);
      const peer = makeDoc(2);
      const tree = doc.getTree("t");
      const parent = tree.createNode();
      const child = parent.createNode();
      const grandchild = child.createNode();
      const text = grandchild.data.setContainer("text", new LoroText());
      text.insert(0, "deep");
      const list = child.data.setContainer("list", new LoroList());
      list.push("x");
      const map = child.data.setContainer("map", new LoroMap());
      map.set("k", 42);
      const ml = child.data.setContainer("ml", new LoroMovableList());
      ml.push(9);
      doc.commit();
      const beforeJson = doc.toJSON();
      send(doc, peer);

      const undo = new UndoManager(doc, { mergeInterval: 0 });
      tree.delete(parent.id);
      doc.commit();
      const deletedJson = doc.toJSON();

      for (let i = 0; i < 2; i += 1) {
        const beforeOps = doc.opCount();
        expect(undo.undo()).toBe(true);
        expect(doc.opCount() - beforeOps).toBe(1);
        expect(doc.toJSON()).toEqual(beforeJson);
        send(doc, peer);
        expect(peer.toJSON()).toEqual(beforeJson);

        const beforeRedo = doc.opCount();
        expect(undo.redo()).toBe(true);
        expect(doc.opCount() - beforeRedo).toBe(1);
        expect(doc.toJSON()).toEqual(deletedJson);
      }
    });

    test("tree undo rebases typing inside a deleted tree node (#1383)", () => {
      const doc = makeDoc(1);
      const tree = doc.getTree("tree");
      const node = tree.createNode();
      const text = node.data.setContainer("text", new LoroText());
      text.insert(0, "😀bc");
      doc.commit();

      const remote = makeDoc(2);
      remote.import(doc.export({ mode: "snapshot" }));
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      text.insert(3, "X");
      tree.delete(node.id);
      doc.commit();

      const remoteText = remote
        .getTree("tree")
        .getNodeByID(node.id)!
        .data.get("text") as Js.LoroText;
      remoteText.delete(0, 2);
      remote.commit();
      send(remote, doc);

      expect(undo.undo()).toBe(true);
      expect(tree.getNodeByID(node.id)!.data.get("text")?.toString()).toBe("bc");
    });

    test("tree undo keeps winning remote mark when restoring node", () => {
      const doc = styledDoc(1, { bold: { expand: "after" } });
      const tree = doc.getTree("tree");
      const node = tree.createNode();
      const text = node.data.setContainer("text", new LoroText());
      text.insert(0, "abc");
      doc.commit();

      const remote = makeDoc(2);
      remote.import(doc.export({ mode: "snapshot" }));
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      text.mark({ start: 0, end: 3 }, "bold", true);
      tree.delete(node.id);
      doc.commit();

      const remoteText = remote.getContainerById(text.id) as Js.LoroText;
      remoteText.mark({ start: 1, end: 2 }, "bold", "remote");
      remote.commit();
      send(remote, doc);

      expect(undo.undo()).toBe(true);
      expect(text.toDelta()).toEqual([
        { insert: "a" },
        { insert: "b", attributes: { bold: "remote" } },
        { insert: "c" },
      ]);
    });

    test("tree undo keeps concurrent remote move and ignores local move", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const n1 = a.getTree("t").createNode();
      const n2 = a.getTree("t").createNode();
      a.commit();
      send(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getTree("t").move(n1.id, n2.id);
      a.commit();
      b.getTree("t").delete(n1.id);
      b.commit();
      send(b, a);

      // Remote deletion wins; undo skips dead move without reviving n1.
      expect(undo.undo()).toBe(false);
      expect(a.getTree("t").getNodeByID(n1.id)!.isDeleted()).toBe(true);
    });
  });
}

describe("loro.js reply commits (undoneBy)", () => {
  test("subscriber commit during undo joins the redo step without clearing redo", () => {
    const doc = new JsLoroDoc();
    doc.setPeerId(1);
    const undo = new JsUndoManager(doc, { mergeInterval: 0 });
    doc.getText("t").insert(0, "hello");
    doc.commit();

    let replied = false;
    doc.subscribe((event) => {
      if (event.origin === "undo" && !replied) {
        replied = true;
        doc.getMap("m").set("replied", true);
        doc.commit({ origin: "reply" });
      }
    });

    expect(undo.undo()).toBe(true);
    expect(replied).toBe(true);
    expect(doc.toJSON()).toEqual({ m: { replied: true }, t: "" });
    expect(undo.canUndo()).toBe(false);
    expect(undo.canRedo()).toBe(true);

    expect(undo.redo()).toBe(true);
    expect(doc.toJSON()).toEqual({ m: {}, t: "hello" });
    expect(undo.canUndo()).toBe(true);
    expect(undo.canRedo()).toBe(false);
  });
});
