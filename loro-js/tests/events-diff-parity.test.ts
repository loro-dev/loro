import { describe, expect, test } from "vitest";
import { LoroDoc as JsLoroDoc } from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, LoroMap, LoroText, UndoManager } = engine;

  describe(`${name} events, diffs, applyDiff, and callback parity (Milestone 3)`, () => {
    test("normalizes event origin across local, undo/redo, checkout, and importBatch", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const origins: [string, string | undefined][] = [];
      doc.subscribe((batch) => origins.push([batch.by, batch.origin]));
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      doc.getText("t").insert(0, "a");
      doc.commit();
      undo.undo();
      undo.redo();
      doc.checkout([]);
      doc.checkoutToLatest();

      const r1 = new LoroDoc();
      r1.setPeerId(2);
      r1.getMap("m").set("a", 1);
      r1.commit();
      const r2 = new LoroDoc();
      r2.setPeerId(3);
      r2.getMap("m").set("b", 2);
      r2.commit();
      doc.importBatch([r1.export({ mode: "update" })]);

      const doc2 = new LoroDoc();
      doc2.subscribe((batch) => origins.push([`batch2-${batch.by}`, batch.origin]));
      doc2.importBatch([r1.export({ mode: "update" }), r2.export({ mode: "update" })]);

      expect(origins).toEqual([
        ["local", ""],
        ["local", "undo"],
        ["local", "undo"],
        ["checkout", "checkout"],
        ["checkout", "checkout"],
        ["import", ""],
        ["batch2-import", "checkout"],
      ]);
    });

    test("delivers callbacks in Rust order", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const order: string[] = [];
      let localUpdateBytes: Uint8Array | undefined;

      doc.subscribePreCommit(() => order.push("preCommit"));
      doc.subscribeFirstCommitFromPeer(() => order.push("firstCommit"));
      doc.getText("t").subscribe(() => order.push("containerSub"));
      doc.subscribe(() => order.push("docSub"));
      doc.subscribeLocalUpdates((bytes) => {
        order.push("localUpdates");
        localUpdateBytes = bytes;
      });

      doc.getText("t").insert(0, "x");
      doc.commit();
      expect(order).toEqual([
        "preCommit",
        "firstCommit",
        "containerSub",
        "docSub",
        "localUpdates",
      ]);
      expect(localUpdateBytes).toBeInstanceOf(Uint8Array);
      expect(doc.getText("t").toString()).toBe("x");
    });

    test("sorts events parent-first", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const depths: number[] = [];
      const root = doc.getMap("root");
      const child = root.setContainer("child", new LoroMap());
      doc.commit();

      doc.subscribe((batch) => {
        for (const ev of batch.events) depths.push(ev.path.length);
      });
      child.set("k", 1);
      root.set("r", 2);
      doc.commit();
      expect(depths).toEqual([1, 2]);
    });

    test("applyDiff rejects missing normal containers and out-of-bounds batches atomically", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getList("list").push(1);
      doc.commit();
      const before = doc.toJSON();
      let events = 0;
      doc.subscribe(() => {
        events += 1;
      });

      expect(() =>
        doc.applyDiff([["cid:99@1:Text", { type: "text", diff: [{ insert: "x" }] }]]),
      ).toThrow(/not found/iu);
      expect(() =>
        doc.applyDiff([
          ["cid:root-text:Text", { type: "text", diff: [{ insert: "partial" }] }],
          ["cid:root-list:List", { type: "list", diff: [{ delete: 5 }] }],
        ]),
      ).toThrow(/consumes|out of (?:range|bound)|index/iu);
      doc.commit();
      expect(doc.toJSON()).toEqual(before);
      expect(events).toBe(0);
    });

    test("applyDiff keeps prior uncommitted edits and rolls back stale diffs", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getList("list").push(1);
      doc.commit();
      doc.getText("mine").insert(0, "abc");
      expect(() =>
        doc.applyDiff([
          ["cid:root-text:Text", { type: "text", diff: [{ insert: "partial" }] }],
          ["cid:root-list:List", { type: "list", diff: [{ delete: 5 }] }],
        ]),
      ).toThrow(/consumes|out of (?:range|bound)|index/iu);
      doc.commit();
      expect(doc.toJSON()).toEqual({ list: [1], mine: "abc" });

      const source = new LoroDoc();
      source.setPeerId(2);
      const st = source.getText("text");
      st.insert(0, "hello world");
      source.commit();
      const v1 = source.frontiers();
      source.getMap("map").set("k", 1);
      st.delete(0, 6);
      source.commit();
      const stale = source.diff(v1, source.frontiers(), false);

      const target = new LoroDoc();
      target.setPeerId(3);
      target.getText("text").insert(0, "hi");
      target.commit();
      const before = target.toJSON();
      expect(() => target.applyDiff(stale)).toThrow(
        /out of (?:range|bound)|consumes|index|length/iu,
      );
      target.commit();
      expect(target.toJSON()).toEqual(before);
    });

    test("getContainerById resolves ensured-but-empty mergeable children and rejects phantoms", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const note = doc.getMap("records").ensureMergeableMap("note");
      expect(doc.hasContainer(note.id)).toBe(true);
      expect(doc.getContainerById(note.id)?.id).toBe(note.id);
      const phantom = note.id.replace("note", "phantom");
      expect(doc.getContainerById(phantom as never)).toBeUndefined();

      doc.commit();
      const peer = new LoroDoc();
      peer.setPeerId(2);
      peer.import(doc.export({ mode: "update" }));
      expect(peer.toJSON()).toEqual({ records: { note: {} } });
      expect(peer.getContainerById(note.id)?.id).toBe(note.id);
    });

    test("tree revival import event creates descendants under a node moved out of a deleted subtree", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const tree = doc.getTree("tree");
      const p = tree.createNode();
      const x = p.createNode();
      const y1 = x.createNode();
      x.createNode();
      y1.createNode();
      doc.commit();
      tree.delete(p.id);
      doc.commit();
      const base = doc.export({ mode: "snapshot" });
      const v0 = doc.oplogVersion();
      tree.move(x.id, undefined, 0);
      doc.commit();
      const update = doc.export({ mode: "update", from: v0 });

      const replica = LoroDoc.fromSnapshot(base);
      const created: string[] = [];
      replica.subscribe((batch) => {
        for (const ev of batch.events) {
          if (ev.diff.type === "tree") {
            for (const item of ev.diff.diff) {
              if (item.action === "create") created.push(item.target);
            }
          }
        }
      });
      replica.import(update);
      expect(created.sort()).toEqual(
        replica
          .getTree("tree")
          .getNodes()
          .map((n) => n.id)
          .sort(),
      );
    });

    test("revertTo revives deleted tree node in place so a second revertTo emits 0 ops", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const tree = doc.getTree("tr");
      const node = tree.createNode();
      node.data.set("name", "kept");
      doc.commit();
      const f1 = doc.frontiers();

      tree.delete(node.id);
      doc.commit();
      doc.revertTo(f1);
      doc.commit();
      expect(tree.isNodeDeleted(node.id)).toBe(false);
      expect(node.data.get("name")).toBe("kept");
      const opsAfterFirst = doc.opCount();

      doc.revertTo(f1);
      doc.commit();
      expect(doc.opCount()).toBe(opsAfterFirst);
    });

    test("handles mergeable child overwrite and nested text cleanly", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const map = doc.getMap("m");
      const text = map.ensureMergeableText("t");
      text.insert(0, "hello");
      doc.commit();
      const f1 = doc.frontiers();

      map.set("t", "replaced");
      doc.commit();
      doc.revertTo(f1);
      doc.commit();
      expect(doc.toJSON()).toEqual({ m: { t: "hello" } });
    });

    test("does not crash when a newly attached map holds tombstones", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const root = doc.getMap("root");
      const child = root.setContainer("child", new LoroMap());
      child.set("temp", 1);
      child.delete("temp");
      doc.commit();
      const f1 = doc.frontiers();
      root.delete("child");
      doc.commit();
      doc.revertTo(f1);
      doc.commit();
      expect(doc.toJSON()).toEqual({ root: { child: {} } });
      expect(new LoroText().length).toBe(0);
    });
  });
}

describe("loro.js callback error isolation (panic = unwind parity)", () => {
  test("isolates subscriber and preCommit throws while completing commit and localUpdates", () => {
    const doc = new JsLoroDoc();
    doc.setPeerId(1);
    const order: string[] = [];
    let localUpdateBytes: Uint8Array | undefined;

    doc.subscribePreCommit(() => order.push("preCommit"));
    doc.subscribeFirstCommitFromPeer(() => order.push("firstCommit"));
    doc.getText("t").subscribe(() => order.push("containerSub"));
    doc.subscribe(() => {
      order.push("docSub1");
      throw new Error("subscriber boom");
    });
    doc.subscribe(() => order.push("docSub2"));
    doc.subscribeLocalUpdates((bytes) => {
      order.push("localUpdates");
      localUpdateBytes = bytes;
    });

    doc.getText("t").insert(0, "x");
    expect(() => doc.commit()).toThrow("subscriber boom");
    expect(order).toEqual([
      "preCommit",
      "firstCommit",
      "containerSub",
      "docSub1",
      "docSub2",
      "localUpdates",
    ]);
    expect(localUpdateBytes).toBeInstanceOf(Uint8Array);
    expect(doc.getText("t").toString()).toBe("x");

    const firstCalls: string[] = [];
    doc.subscribeFirstCommitFromPeer(({ peer }) => firstCalls.push(peer));
    doc.getText("t").insert(1, "y");
    expect(() => doc.commit()).toThrow("subscriber boom");
    expect(firstCalls).toEqual([]);

    const doc2 = new JsLoroDoc();
    doc2.setPeerId(1);
    let updated = false;
    doc2.subscribePreCommit(() => {
      throw new Error("preCommit boom");
    });
    doc2.subscribeLocalUpdates(() => {
      updated = true;
    });
    doc2.getText("t").insert(0, "ok");
    expect(() => doc2.commit()).toThrow("preCommit boom");
    expect(doc2.getText("t").toString()).toBe("ok");
    expect(updated).toBe(true);
  });
});
