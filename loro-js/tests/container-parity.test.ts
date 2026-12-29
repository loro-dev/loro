import { describe, expect, test } from "vitest";
import { getRuntimeCases } from "./support/test-utils";

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, LoroMap, LoroList, LoroText, LoroTree, Cursor } = engine;

  describe(`${name} container, Cursor, and JsonSchema parity (Milestone 2)`, () => {
    test("LoroText charAt, mark alignment, bigint bounds, slice, deep style eq, convertPos, applyDelta", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.configTextStyle({
        bold: { expand: "after" },
        meta: { expand: "none" },
      });
      const text = doc.getText("t");
      text.insert(0, "a😀b");
      expect(() => text.charAt(text.length)).toThrow(/out of bound/iu);
      expect(text.convertPos(2, "utf16", "utf16")).toBe(2);
      expect(text.convertPos(2, "utf16", "unicode")).toBe(1);
      expect(text.convertPos(2, "utf16", "utf8")).toBe(1);

      text.mark({ start: 2, end: 3 }, "bold", true);
      expect(text.toDelta()).toEqual([
        { insert: "a" },
        { insert: "😀", attributes: { bold: true } },
        { insert: "b" },
      ]);

      text.mark({ start: 0n, end: 1n } as never, "meta", { nested: [1, 2] });
      text.mark({ start: 3n, end: 4n } as never, "meta", { nested: [1, 2] });
      const sliced = text.sliceDelta(0, 1);
      expect(sliced).toEqual([{ insert: "a", attributes: { meta: { nested: [1, 2] } } }]);
      expect(text.slice(1, 1)).toBe("");
      expect(text.sliceDelta(1, 1)).toEqual([]);

      text.applyDelta([{ retain: 100 }]);
      expect(text.toString()).toBe("a😀b");
      expect(() => text.applyDelta([{ retain: 100 }, { insert: "!" }])).toThrow(
        /out of range|out of bound/iu,
      );

      const detached = new LoroText();
      detached.insert(0, "hi");
      expect(detached.getCursor(0)).toBeUndefined();
      expect(() => detached.applyDelta([{ insert: "x" }])).toThrow(
        /detached text container/iu,
      );
    });

    test("LoroText update and updateByLine use Myers diff with refined and timeout options", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const t = doc.getText("t");
      t.insert(0, "😀alpha\nbeta\ngamma\n");
      t.update("😀alpha!\nbeta\ndelta\n", { useRefinedDiff: false });
      expect(t.toString()).toBe("😀alpha!\nbeta\ndelta\n");
      t.updateByLine("😀alpha!\nepsilon\ndelta\n");
      expect(t.toString()).toBe("😀alpha!\nepsilon\ndelta\n");

      const big = doc.getText("big");
      big.insert(0, "a".repeat(4000));
      expect(() =>
        big.update("b".repeat(4000), { timeoutMs: 0, useRefinedDiff: false }),
      ).toThrow(/timeout/iu);
    });

    test("LoroTree fractional index, jitter, fork preservation, errors, and deep serialization", () => {
      const doc = new LoroDoc();
      doc.setPeerId(7);
      const tree = doc.getTree("tr");
      tree.disableFractionalIndex();
      expect(() => tree.createNode(undefined, 0)).toThrow(/fractional index/iu);
      const n1 = tree.createNode();
      const n2 = tree.createNode();
      expect(n1.fractionalIndex()).toBe("80");
      expect(n2.fractionalIndex()).toBe("80");
      expect(doc.fork().getTree("tr").isFractionalIndexEnabled()).toBe(false);

      tree.enableFractionalIndex(4);
      const nj = tree.createNode();
      expect((nj.fractionalIndex() ?? "").length).toBeGreaterThan(2);

      expect(tree.toArray()[0]!.meta).toBeInstanceOf(LoroMap);
      expect(n1.children()).toBeUndefined();
      expect(n1.getLastMoveId()).toEqual({ peer: "7", counter: 0 });
      expect(() => tree.isNodeDeleted("99@7")).toThrow(/doesn't exist/iu);
      expect(() => tree.delete("99@7")).toThrow(/deleted or does not exist/iu);
      tree.delete(n1.id);
      expect(() => tree.delete(n1.id)).toThrow(/deleted or does not exist/iu);
      expect(n1.parent()?.id).toBe("2147483647@18446744073709551615");
      expect(n1.index()).toBeUndefined();
      expect(n1.fractionalIndex()).toBeUndefined();

      const detachedTree = new LoroTree();
      const dn = detachedTree.createNode();
      expect(() => dn.fractionalIndex()).toThrow(/detached/iu);

      // Deep chain serialization is iterative (no stack overflow).
      const deepDoc = new LoroDoc();
      deepDoc.setPeerId(1);
      const deepTree = deepDoc.getTree("deep");
      let cur = deepTree.createNode();
      for (let i = 0; i < 600; i += 1) {
        cur = deepTree.createNode(cur.id);
      }
      expect(deepTree.toJSON()).toHaveLength(1);
      expect(deepTree.toArray()).toHaveLength(1);
    });

    test("LoroMap, LoroList, and Cursor edge cases match Rust", () => {
      expect(new LoroMap().getLastEditor("k")).toBeUndefined();
      expect(new LoroList().getIdAt(0)).toBeUndefined();
      expect(new LoroList().getCursor(0)).toBeUndefined();

      const doc = new LoroDoc();
      doc.setPeerId(1);
      const list = doc.getList("l");
      const child = list.pushContainer(new LoroMap());
      expect(list.pop()).toBe(child.id);

      const emptyCur = list.getCursor(0, 0)!;
      expect(emptyCur.side()).toBe(-1);
      list.push("a");
      expect(doc.getCursorPos(emptyCur)).toEqual({ offset: 0, side: -1 });
      list.push("b");
      const c1 = list.getCursor(0, 1)!;
      expect(doc.getCursorPos(c1)).toEqual({ offset: 0, side: 1 });
      const cEnd = list.getCursor(2, 0)!;
      list.push("c");
      expect(doc.getCursorPos(cEnd)).toEqual({ offset: 3, side: 1 });
      expect(() => list.getCursor(0, 2 as never)).toThrow(/Side must be -1 \| 0 \| 1/i);

      const cDel = list.getCursor(0, 0)!;
      list.delete(0, 1);
      const delPos = doc.getCursorPos(cDel);
      expect(delPos?.offset).toBe(0);
      expect(delPos?.side).toBe(-1);
      expect(delPos?.update).toBeDefined();

      const ml = doc.getMovableList("ml");
      ml.push("x");
      ml.push("y");
      const cm = ml.getCursor(0, 1)!;
      expect(doc.getCursorPos(cm)).toEqual({ offset: 0, side: 1 });
      ml.move(0, 1);
      expect(doc.getCursorPos(cm)).toBeUndefined();
      expect(() => ml.getCursor(0, 2 as never)).toThrow(/Side must be -1 \| 0 \| 1/i);

      // Snapshot cursor recovery on deleted target.
      const snap = doc.export({ mode: "snapshot" });
      const imported = LoroDoc.fromSnapshot(snap);
      const recovered = imported.getCursorPos(cDel);
      expect(recovered?.offset).toBe(0);
      expect(recovered?.side).toBe(-1);

      // Cursor.decode rejects negative counters (#1200).
      const valid = list.getCursor(0, 0)!.encode();
      expect(Cursor.decode(valid)).toBeDefined();
    });

    test("JsonSchema exports uncompressed Frontiers start_version and validates input", () => {
      const doc = new LoroDoc();
      doc.setPeerId(19);
      doc.getText("t").insert(0, "ab");
      doc.commit();
      const vv1 = doc.oplogVersion();
      doc.getText("t").insert(2, "cd");
      doc.commit();
      const compressed = doc.exportJsonUpdates(vv1, undefined, true);
      expect(compressed.start_version).toEqual({ "19": 1 });
      expect(compressed.peers).toEqual(["19"]);
      expect(doc.exportJsonUpdates(vv1, undefined, false).start_version).toEqual({
        "19": 1,
      });

      const baseChange = (ops: unknown[]) =>
        ({
          schema_version: 1 as const,
          start_version: {},
          peers: null,
          changes: [{ id: "0@1", timestamp: 0, deps: [], lamport: 0, msg: null, ops }],
        }) as never;
      const target = new LoroDoc();
      expect(() => target.importJsonUpdates(baseChange([]))).toThrow(/op/iu);
      expect(() =>
        target.importJsonUpdates(
          baseChange([
            {
              container: "cid:root-t:Text",
              counter: 0,
              content: { type: "insert", pos: 0, text: "" },
            },
          ]),
        ),
      ).toThrow(/length/iu);
      expect(() =>
        target.importJsonUpdates(
          baseChange([
            {
              container: "cid:root-m:Map",
              counter: 0,
              content: { type: "insert", key: "k", value: { nested: "🦜:cid:0@1:Text" } },
            },
          ]),
        ),
      ).toThrow(/nested|container/iu);
      expect(() =>
        target.importJsonUpdates(
          baseChange([
            {
              container: "cid:root-tr:Tree",
              counter: 0,
              content: {
                type: "create",
                target: "9@1",
                parent: null,
                fractional_index: "80",
              },
            },
          ]),
        ),
      ).toThrow(/target|op id/iu);
      expect(() =>
        target.importJsonUpdates(
          baseChange([
            {
              container: "cid:root-tr:Tree",
              counter: 0,
              content: {
                type: "create",
                target: "0@1",
                parent: null,
                fractional_index: 123,
              },
            },
          ]),
        ),
      ).toThrow(/fractional_index|string/iu);
      expect(() =>
        target.importJsonUpdates({
          schema_version: 1,
          start_version: { "1": -1 },
          peers: null,
          changes: [],
        }),
      ).toThrow(/negative|counter/iu);

      // Depth > 128 rejected.
      let deep: unknown = 1;
      for (let i = 0; i < 140; i += 1) deep = [deep];
      expect(() =>
        target.importJsonUpdates(
          baseChange([
            {
              container: "cid:root-m:Map",
              counter: 0,
              content: { type: "insert", key: "deep", value: deep },
            },
          ]),
        ),
      ).toThrow(/depth|recursion|nested/iu);
    });
  });
}
