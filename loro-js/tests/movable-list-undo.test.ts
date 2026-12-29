import { describe, expect, test } from "vitest";
import type * as js from "../src/index";
import { exchangeUpdates, getRuntimeCases, syncDocs } from "./support/test-utils";

for (const [name, engine] of getRuntimeCases()) {
  describe(`${name} MovableList undo identities`, () => {
    const { LoroDoc, UndoManager, LoroText, LoroMovableList, LoroMap } = engine;
    const doc = (peer: number) => {
      const created = new LoroDoc();
      created.setPeerId(peer);
      return created;
    };
    const pair = (values: number[]) => {
      const a = doc(1);
      values.forEach((value, i) => a.getMovableList("list").insert(i, value));
      a.commit();
      const b = doc(2);
      exchangeUpdates(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      return {
        a,
        b,
        undo,
        list: a.getMovableList("list"),
        remote: b.getMovableList("list"),
      };
    };
    const sync = (a: js.LoroDoc, b: js.LoroDoc) => {
      syncDocs(a, b);
      expect(a.toJSON()).toEqual(b.toJSON());
    };

    test("move and set undo write one native op with the same element ID", () => {
      const { a, undo, list } = pair([0, 1, 2]);
      list.move(0, 2);
      a.commit();
      const forward = a
        .exportJsonUpdates()
        .changes.flatMap((c) => c.ops)
        .at(-1)!.content;
      const before = a.oplogVersion();
      expect(undo.undo()).toBe(true);
      const inverse = a.exportJsonUpdates(before).changes.flatMap((c) => c.ops);
      expect(inverse).toHaveLength(1);
      expect(inverse[0]!.content).toMatchObject({
        type: "move",
        elem_id: (forward as { elem_id: string }).elem_id,
      });
      expect(list.toArray()).toEqual([0, 1, 2]);
      list.set(0, 9);
      a.commit();
      const setVersion = a.oplogVersion();
      expect(undo.undo()).toBe(true);
      const setInverse = a.exportJsonUpdates(setVersion).changes.flatMap((c) => c.ops);
      expect(setInverse).toHaveLength(1);
      expect(setInverse[0]!.content).toMatchObject({
        type: "set",
        elem_id: (forward as { elem_id: string }).elem_id,
        value: 0,
      });
    });

    test.each(["scalar", "map"] as const)(
      "undo keeps a revived original and its recreated %s replacement distinct",
      (kind) => {
        const { a, b, list, remote } = pair([-1, 1]);
        if (kind === "scalar") list.insert(1, 0);
        else list.insertContainer(1, new LoroMap()).set("value", 7);
        a.commit();
        sync(a, b);
        const undo = new UndoManager(a, { mergeInterval: 0 });
        list.delete(1, 1);
        a.commit();
        expect(undo.undo()).toBe(true);
        remote.move(1, 0);
        b.commit();
        sync(a, b);
        const before = list.toJSON();
        list.delete(2, 1);
        a.commit();
        // Old Rust panicked in planning and trapped the WASM instance here.
        expect(undo.undo()).toBe(true);
        expect(list.toJSON()).toEqual(before);
        sync(a, b);
        if (kind === "map") {
          (remote.get(0) as js.LoroMap).set("remote", true);
          b.commit();
          sync(a, b);
        }
        expect(list.toJSON()).toEqual(
          kind === "map"
            ? [{ value: 7, remote: true }, -1, { value: 7 }, 1]
            : [0, -1, 0, 1],
        );
        list.push("usable");
        a.commit();
        sync(a, b);
      },
    );

    test("concurrent moves preserve identity even for equal scalar values", () => {
      const { a, b, undo, list, remote } = pair([7, 7, 7]);
      list.move(0, 2);
      a.commit();
      remote.move(0, 1);
      b.commit();
      sync(a, b);
      undo.undo();
      expect(list.toArray()).toEqual([7, 7, 7]);
      // B still addresses the original element without receiving the undo.
      remote.set(1, 99);
      b.commit();
      sync(a, b);
      // Both runtimes apply provenance rules: B's concurrent move won
      // (peer 2 > peer 1), so A's undo leaves element 0 at index 1.
      expect(list.toArray()).toEqual([7, 99, 7]);
    });

    test.each(["moved", "deleted", "crossed", "inserted"] as const)(
      "removal undo follows %s neighbours",
      (kind) => {
        const { a, b, undo, list, remote } = pair([0, 1, 2, 3]);
        list.delete(1, 1);
        a.commit();
        if (kind === "moved") remote.move(0, 1);
        if (kind === "deleted") remote.delete(0, 1);
        if (kind === "crossed") remote.move(0, 3);
        if (kind === "inserted") remote.insert(1, 9);
        b.commit();
        sync(a, b);
        const removed = list.toArray();
        const expected = {
          moved: [0, 1, 2, 3],
          deleted: [1, 2, 3],
          crossed: [2, 3, 0, 1],
          inserted: [0, 1, 9, 2, 3],
        }[kind];
        for (let i = 0; i < 3; i += 1) {
          undo.undo();
          expect(list.toArray()).toEqual(expected);
          sync(a, b);
          undo.redo();
          expect(list.toArray()).toEqual(removed);
          sync(a, b);
        }
      },
    );

    test.each(["move", "set"] as const)(
      "undo of %s does not revive a remote deletion",
      (kind) => {
        const { a, b, undo, list, remote } = pair([0, 1, 2]);
        if (kind === "move") list.move(0, 2);
        else list.set(0, 9);
        a.commit();
        exchangeUpdates(a, b);
        remote.delete(kind === "move" ? 2 : 0, 1);
        b.commit();
        sync(a, b);
        const version = a.oplogVersion().toJSON();
        expect(undo.undo()).toBe(false);
        expect(a.oplogVersion().toJSON()).toEqual(version);
        expect(list.toArray()).toEqual([1, 2]);
        expect(undo.canUndo()).toBe(false);
        expect(undo.canRedo()).toBe(false);
        sync(a, b);
      },
    );

    test("an inverse insertion delete follows the moved identity", () => {
      const { a, b, undo, list, remote } = pair([7, 7]);
      list.insert(1, 7);
      a.commit();
      exchangeUpdates(a, b);
      remote.move(1, 2);
      b.commit();
      sync(a, b);
      undo.undo();
      remote.set(0, 10);
      remote.set(1, 20);
      b.commit();
      sync(a, b);
      expect(list.toArray()).toEqual([10, 20]);
    });

    test("earlier insertion undo finds an identity recreated by removal undo", () => {
      const { a, undo, list } = pair([0, 1]);
      list.insert(1, 7);
      a.commit();
      list.delete(1, 1);
      a.commit();
      for (let i = 0; i < 3; i += 1) {
        undo.undo();
        expect(list.toArray()).toEqual([0, 7, 1]);
        undo.undo();
        expect(list.toArray()).toEqual([0, 1]);
        undo.redo();
        expect(list.toArray()).toEqual([0, 7, 1]);
        undo.redo();
        expect(list.toArray()).toEqual([0, 1]);
      }
    });

    test("removal anchors follow a neighbour recreated by an earlier undo", () => {
      const { a, b, undo, list, remote } = pair([0, 1, 2, 3]);
      list.delete(1, 1);
      a.commit();
      list.delete(0, 1);
      a.commit();
      remote.move(2, 0);
      b.commit();
      sync(a, b);
      for (let i = 0; i < 3; i += 1) {
        undo.undo();
        expect(list.toArray()).toEqual([0, 2, 3]);
        undo.undo();
        expect(list.toArray()).toEqual([0, 1, 2, 3]);
        sync(a, b);
        undo.redo();
        expect(list.toArray()).toEqual([0, 2, 3]);
        undo.redo();
        expect(list.toArray()).toEqual([2, 3]);
        sync(a, b);
      }
    });

    test("one undo item can span an unrelated remote import", () => {
      const { a, b, undo, list } = pair([0, 1, 2, 3]);
      undo.groupStart();
      list.delete(1, 1);
      a.commit();
      b.getMap("remote").set("unrelated", true);
      b.commit();
      exchangeUpdates(b, a);
      list.move(0, 2);
      a.commit();
      undo.groupEnd();
      undo.undo();
      expect(list.toArray()).toEqual([0, 1, 2, 3]);
      expect(a.getMap("remote").get("unrelated")).toBe(true);
      undo.redo();
      expect(list.toArray()).toEqual([2, 3, 0]);
      sync(a, b);
    });

    test.each(["same-element", "neighbour-move", "neighbour-insert"] as const)(
      "identity replay after an excluded %s matches Rust",
      (kind) => {
        const a = doc(1);
        const list = a.getMovableList("list");
        const initial = kind === "same-element" ? ["X", "A", "B"] : ["A", "B", "C", "D"];
        for (const value of initial)
          list.insertContainer(list.length, new LoroText()).insert(0, value);
        a.commit();
        const undo = new UndoManager(a, {
          mergeInterval: 0,
          excludeOriginPrefixes: ["system"],
        });
        list.move(0, kind === "same-element" ? 2 : 1);
        a.commit();
        if (kind === "same-element") list.move(2, 1);
        if (kind === "neighbour-move") list.move(0, 3);
        if (kind === "neighbour-insert") list.insert(0, "new");
        a.commit({ origin: "system" });
        expect(undo.undo()).toBe(true);
        expect(list.toJSON()).toEqual(
          {
            "same-element": ["X", "A", "B"],
            "neighbour-move": ["C", "D", "A", "B"],
            "neighbour-insert": ["new", "A", "B", "C", "D"],
          }[kind],
        );
      },
    );

    test("move undo after snapshot hydration keeps the original identity", () => {
      const { a } = pair([0, 1, 2]);
      const restored = doc(3);
      restored.import(a.export({ mode: "snapshot" }));
      const undo = new UndoManager(restored, { mergeInterval: 0 });
      const list = restored.getMovableList("list");
      list.move(0, 2);
      restored.commit();
      undo.undo();
      expect(list.toArray()).toEqual([0, 1, 2]);
      a.getMovableList("list").set(0, 99);
      a.commit();
      sync(restored, a);
      expect(list.toArray()).toEqual([99, 1, 2]);
    });

    test("a recreated list child keeps aliases for an older insertion undo", () => {
      const a = doc(1);
      const parent = a.getMovableList("parent");
      const child = parent.insertContainer(0, new LoroMovableList());
      child.insert(0, 0);
      a.commit();
      const undo = new UndoManager(a, { mergeInterval: 0 });
      child.insert(1, 1);
      a.commit();
      parent.delete(0, 1);
      a.commit();
      for (let i = 0; i < 3; i += 1) {
        undo.undo();
        expect(parent.toJSON()).toEqual([[0, 1]]);
        undo.undo();
        expect(parent.toJSON()).toEqual([[0]]);
        undo.redo();
        expect(parent.toJSON()).toEqual([[0, 1]]);
        undo.redo();
        expect(parent.toJSON()).toEqual([]);
      }
    });

    test("a child moved concurrently keeps its ID and contents", () => {
      const { a, b, list, remote } = pair([0, 1]);
      const child = list.insertContainer(0, new LoroText());
      child.insert(0, "content");
      a.commit();
      sync(a, b);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      list.move(0, 2);
      a.commit();
      remote.move(0, 1);
      b.commit();
      sync(a, b);
      undo.undo();
      expect((list.get(1) as js.LoroText).id).toBe(child.id);
      expect(list.toJSON()).toEqual([0, "content", 1]);
      sync(a, b);
    });

    test("concurrent remote set on a deleted element is preserved on undo", () => {
      const p1 = doc(1);
      const u1 = new UndoManager(p1, { mergeInterval: 0 });
      const p2 = doc(2);
      const p3 = doc(3);
      const u3 = new UndoManager(p3, { mergeInterval: 0 });

      p1.getMovableList("list2").insert(0, "v0");
      p1.commit();
      p2.getMovableList("list2").insert(0, "v2");
      p2.commit();
      p1.getMovableList("list2").insert(0, "v3");
      p1.commit();
      u1.undo();
      u1.redo();
      p1.getMovableList("list2").delete(1, 1);
      p1.commit();
      sync(p2, p3);
      u1.undo();
      sync(p1, p3);
      p3.getMovableList("list2").delete(1, 2);
      p3.commit();
      p1.getMovableList("list2").set(1, "v11");
      p1.commit();
      sync(p1, p3);
      u3.undo();
      expect(p3.toJSON()).toEqual({ list2: ["v3", "v11", "v2"] });
    });

    test("concurrent remote set on an element deleted by undo is preserved on redo", () => {
      const p1 = doc(1);
      const u1 = new UndoManager(p1, { mergeInterval: 0 });
      const p2 = doc(2);
      const p3 = doc(3);

      p1.getMovableList("list").insert(0, "v0");
      p1.getMovableList("list2").insert(0, "v1");
      p2.getMovableList("list").insert(0, "v2");
      p1.getMovableList("list2").set(0, 3);
      p1.commit();
      sync(p1, p3);
      p2.commit();
      sync(p2, p3);
      p2.getMovableList("list2").insert(0, "v4");
      p3.getMovableList("list2").set(0, "v5");
      u1.undo();
      p3.commit();
      sync(p3, p1);
      u1.redo();
      expect(p1.toJSON()).toEqual({ list: ["v0", "v2"], list2: ["v5"] });
    });

    test("modifying and deleting a child MovableList in one commit restores it empty", () => {
      const p1 = doc(1);
      const p3 = doc(3);
      const u3 = new UndoManager(p3, { mergeInterval: 0 });

      p3.getMovableList("list").insert(0, "v3");
      p1.getMovableList("list2").insert(0, "v5");
      const child = p3.getMovableList("list2").insertContainer(0, new LoroMovableList());
      p3.getMovableList("list2").insert(0, "v12");
      p3.commit();
      p1.commit();
      sync(p1, p3);
      child.insert(0, "v15");
      p3.getMovableList("list2").delete(2, 1);
      p3.commit();
      u3.undo();
      expect(p3.toJSON()).toEqual({ list: ["v3"], list2: ["v5", "v12", []] });
    });

    test("concurrent losing move whose position is deleted falls back to live anchors", () => {
      const p1 = doc(1);
      const p2 = doc(2);
      const p3 = doc(3);
      const u3 = new UndoManager(p3, { mergeInterval: 0 });

      p2.getMovableList("list").insert(0, 1);
      p2.getMovableList("list").insert(0, "v4");
      p2.commit();
      sync(p2, p3);
      sync(p2, p1);
      p1.getMovableList("list").move(0, 1);
      p1.getMovableList("list").delete(0, 2);
      p1.getMovableList("list").insert(0, "v11");
      p1.commit();
      p3.getMovableList("list").move(0, 1);
      p3.commit();
      sync(p1, p3);
      expect(u3.undo()).toBe(true);
      expect(p3.toJSON()).toEqual({ list: ["v4", "v11"] });
    });
  });
}
