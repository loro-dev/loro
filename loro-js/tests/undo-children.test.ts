import { describe, expect, test } from "vitest";
import type * as Js from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

/**
 * Undo of steps that hide, delete or copy child containers. Each expectation
 * holds for `loro-crdt` too: the cases run on both.
 */
type Kind = "Counter" | "List" | "Map" | "MovableList" | "Text" | "Tree";
const KINDS: Kind[] = ["Counter", "List", "Map", "MovableList", "Text", "Tree"];
const HOSTS = ["List", "Map", "MovableList", "node data"] as const;

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, UndoManager } = engine;

  function makeDoc(peer: number): Js.LoroDoc {
    const doc = new LoroDoc();
    doc.setPeerId(peer);
    return doc;
  }

  function track(doc: Js.LoroDoc): Js.UndoManager {
    return new UndoManager(doc, { mergeInterval: 0 });
  }

  function send(from: Js.LoroDoc, to: Js.LoroDoc): void {
    to.import(from.export({ mode: "update", from: to.version() }));
  }

  /** The document that `write` makes as peer 3, loaded by peer 1. */
  function load(mode: "snapshot" | "update", write: (doc: Js.LoroDoc) => void) {
    const source = makeDoc(3);
    write(source);
    source.commit();
    const doc = makeDoc(1);
    doc.import(source.export({ mode }));
    return doc;
  }

  function newChild(kind: Kind): Js.Container {
    const Child = engine[`Loro${kind}`] as new () => Js.Container;
    return new Child();
  }

  /** Where `host` keeps its child, and how it loses it. */
  function slot(doc: Js.LoroDoc, host: (typeof HOSTS)[number]) {
    if (host === "node data") {
      const tree = doc.getTree("tree");
      const node = tree.roots()[0] ?? tree.createNode();
      return {
        put: (child: Js.Container) => node.data.setContainer("child", child),
        get: () => tree.roots()[0]!.data.get("child") as Js.Container,
        remove: () => tree.delete(node.id),
      };
    }
    if (host === "Map") {
      const map = doc.getMap("map");
      return {
        put: (child: Js.Container) => map.setContainer("child", child),
        get: () => map.get("child") as Js.Container,
        remove: () => map.delete("child"),
      };
    }
    const list = host === "List" ? doc.getList("list") : doc.getMovableList("movable");
    return {
      put: (child: Js.Container) => list.insertContainer(0, child),
      get: () => list.get(0) as Js.Container,
      remove: () => list.delete(0, 1),
    };
  }

  function fill(child: Js.Container): void {
    switch (child.kind()) {
      case "Counter":
        (child as Js.LoroCounter).increment(5);
        return;
      case "Map":
        (child as Js.LoroMap).set("key", 1);
        return;
      case "Text":
        (child as Js.LoroText).insert(0, "abc");
        return;
      case "Tree": {
        const tree = child as Js.LoroTree;
        const first = tree.createNode();
        first.data.set("title", "first");
        first.createNode().data.set("title", "below");
        tree.createNode().data.set("title", "second");
        tree.createNode(undefined, 0).data.set("title", "front");
        return;
      }
      default:
        (child as Js.LoroList).push("a");
        (child as Js.LoroList).push("b");
        (child as Js.LoroList).push("c");
    }
  }

  /** Several edits of every kind that `child` knows. */
  function edit(child: Js.Container): void {
    switch (child.kind()) {
      case "Counter":
        (child as Js.LoroCounter).increment(2);
        return;
      case "Map":
        (child as Js.LoroMap).set("key", 2);
        (child as Js.LoroMap).set("other", 3);
        return;
      case "Text":
        (child as Js.LoroText).insert(1, "X");
        (child as Js.LoroText).delete(0, 1);
        return;
      case "Tree": {
        const tree = child as Js.LoroTree;
        const [front, first, second] = tree.roots();
        tree.move(second!.id, front!.id);
        first!.data.set("title", "edited");
        tree.delete(first!.id);
        return;
      }
      case "MovableList": {
        const list = child as Js.LoroMovableList;
        list.insert(1, "new");
        list.move(0, 2);
        list.set(0, "set");
        list.delete(2, 1);
        return;
      }
      default:
        (child as Js.LoroList).insert(1, "new");
        (child as Js.LoroList).delete(0, 1);
    }
  }

  /** The value of `doc` without the ids of tree nodes, which a copy changes. */
  function content(doc: Js.LoroDoc): unknown {
    const strip = (value: unknown): unknown => {
      if (Array.isArray(value)) return value.map(strip);
      if (typeof value !== "object" || value === null) return value;
      if ("meta" in value && "children" in value) {
        return { meta: strip(value.meta), children: strip(value.children) };
      }
      return Object.fromEntries(
        Object.entries(value).map(([key, inner]) => [key, strip(inner)]),
      );
    };
    return strip(doc.toJSON());
  }

  /** Op ids are unique, a node's id is its op's id, and other peers agree. */
  function expectSoundHistory(doc: Js.LoroDoc): void {
    const seen = new Set<string>();
    const { changes, peers } = doc.exportJsonUpdates();
    const full = (id: string): string => {
      const [counter, peer] = id.split("@");
      return `${counter}@${peers?.[Number(peer)] ?? peer}`;
    };
    for (const change of changes) {
      const peer = full(change.id).split("@")[1];
      for (const op of change.ops) {
        const id = `${op.counter}@${peer}`;
        expect(seen.has(id)).toBe(false);
        seen.add(id);
        const written = op.content as { type: string; target?: string };
        const node = written.type === "create" ? full(written.target!) : id;
        expect(node).toBe(id);
      }
    }
    const peer = makeDoc(9);
    peer.import(doc.export({ mode: "update" }));
    expect(peer.toJSON()).toEqual(doc.toJSON());
    peer.getMap("peer").set("key", 1);
    doc.import(peer.export({ mode: "update" }));
    expect(doc.toJSON()).toEqual(peer.toJSON());
  }

  describe.each(["snapshot", "update"] as const)(
    `${name} undo, loaded from %s`,
    (mode) => {
      describe.each(HOSTS)("child in a %s", (host) => {
        test.each(KINDS)("deleting a child %s restores its content", (kind) => {
          const doc = load(mode, (source) =>
            fill(slot(source, host).put(newChild(kind)) as Js.Container),
          );
          const before = content(doc);
          const undo = track(doc);
          slot(doc, host).remove();
          doc.commit();
          const after = content(doc);
          for (let round = 0; round < 3; round += 1) {
            expect(undo.undo()).toBe(true);
            expect(content(doc)).toEqual(before);
            expect(undo.redo()).toBe(true);
            expect(content(doc)).toEqual(after);
          }
          undo.undo();
          expectSoundHistory(doc);
        });

        test.each(KINDS)(
          "editing a child %s and deleting its host in one step",
          (kind) => {
            const doc = load(mode, (source) =>
              fill(slot(source, host).put(newChild(kind)) as Js.Container),
            );
            const before = content(doc);
            const undo = track(doc);
            doc.getMap("earlier").set("step", 1);
            doc.commit();
            edit(slot(doc, host).get());
            slot(doc, host).remove();
            doc.commit();
            const after = content(doc);
            for (let round = 0; round < 2; round += 1) {
              expect(undo.undo()).toBe(true);
              expect(content(doc)).toEqual({
                ...(before as object),
                earlier: { step: 1 },
              });
              expect(undo.redo()).toBe(true);
              expect(content(doc)).toEqual(after);
            }
            undo.undo();
            expect(undo.undo()).toBe(true);
            expect(content(doc)).toEqual({ ...(before as object), earlier: {} });
            expectSoundHistory(doc);
          },
        );
      });

      test.each(KINDS)(
        "editing a mergeable %s and deleting its node in one step",
        (kind) => {
          const child = (doc: Js.LoroDoc) =>
            doc.getTree("tree").roots()[0]!.data[`ensureMergeable${kind}`]("child");
          const doc = load(mode, (source) => {
            source.getTree("tree").createNode();
            fill(child(source));
          });
          const before = content(doc);
          const undo = track(doc);
          edit(child(doc));
          doc.getTree("tree").delete(doc.getTree("tree").roots()[0]!.id);
          doc.commit();
          expect(undo.undo()).toBe(true);
          expect(content(doc)).toEqual(before);
          expect(undo.redo()).toBe(true);
          expect(undo.undo()).toBe(true);
          expect(content(doc)).toEqual(before);
          expectSoundHistory(doc);
        },
      );

      test.each(KINDS.flatMap((from) => KINDS.map((to) => [from, to] as const)))(
        "a mergeable %s replaced by a %s does not keep what was undone",
        (from, to) => {
          const child = (doc: Js.LoroDoc, kind: Kind) =>
            doc.getMap("map")[`ensureMergeable${kind}`]("child");
          const doc = load(mode, (source) => {
            if (from === to) source.getMap("map").set("other", 0);
            else fill(child(source, from));
          });
          const before = content(doc);
          const undo = track(doc);
          fill(child(doc, to));
          doc.commit();
          expect(undo.undo()).toBe(true);
          expect(content(doc)).toEqual(before);
          // The key shows the same container again. It is empty.
          const again = child(doc, to);
          const value = "value" in again ? again.value : again.toJSON();
          expect([0, "", [], {}]).toContainEqual(value);
        },
      );

      test("a step that moves a node out of a deleted one restores both", () => {
        const doc = load(mode, (source) => {
          const tree = source.getTree("tree");
          const outer = tree.createNode();
          outer.data.set("title", "outer");
          outer.createNode().data.set("title", "inner");
          source
            .getTree("other")
            .createNode()
            .data.setContainer("list", newChild("List"));
        });
        const before = content(doc);
        const undo = track(doc);
        const tree = doc.getTree("tree");
        const outer = tree.roots()[0]!;
        doc.getTree("other").roots()[0]!.data.setContainer("list", newChild("Tree"));
        tree.move(outer.children()![0]!.id);
        tree.delete(outer.id);
        doc.commit();
        undo.undo();
        expect(content(doc)).toEqual(before);
      });

      test("a mergeable child of a copied map is edited in the copy", () => {
        const doc = load(mode, (source) => {
          const map = source.getMovableList("movable").pushContainer(newChild("Map"));
          fill((map as Js.LoroMap).ensureMergeableText("text"));
        });
        const undo = track(doc);
        const list = doc.getMovableList("movable");
        (list.get(0) as Js.LoroMap).ensureMergeableText("text").delete(0, 1);
        doc.commit();
        list.delete(0, 1);
        doc.commit();
        undo.undo();
        expect(content(doc)).toEqual({ movable: [{ text: "bc" }] });
        undo.undo();
        expect(content(doc)).toEqual({ movable: [{ text: "abc" }] });
      });

      test.each(["Map", "MovableList"] as const)(
        "gives way to a peer's child Tree that a local write to a %s had covered",
        (host) => {
          const a = load(mode, (source) => {
            if (host === "Map") source.getMap("map").set("child", 0);
            else source.getMovableList("movable").push(0);
          });
          const b = makeDoc(2);
          send(a, b);
          const undo = track(a);
          const put = (doc: Js.LoroDoc, child: Js.Container) =>
            host === "Map"
              ? doc.getMap("map").setContainer("child", child)
              : doc.getMovableList("movable").setContainer(0, child);
          fill(put(b, newChild("Tree")));
          b.commit();
          // Later than every write of the peer, so that it wins.
          for (let i = 0; i < 30; i += 1) a.getMap("clock").set("tick", i);
          if (host === "Map") a.getMap("map").set("child", 1);
          else a.getMovableList("movable").set(0, 1);
          a.commit();
          send(b, a);
          undo.undo();
          const expected = content(b) as Record<string, unknown>;
          expect(content(a)).toEqual({ ...expected, clock: {} });
          expectSoundHistory(a);
        },
      );
    },
  );

  describe(`${name} undo steps`, () => {
    test.each(["Text", "List"] as const)(
      "a group that reaches a %s after a peer's edit undoes its own edit only",
      (kind) => {
        const [a, b] = [makeDoc(1), makeDoc(2)];
        const insert = (doc: Js.LoroDoc, key: string, value: string): void => {
          if (kind === "Text") doc.getText(key).insert(0, value);
          else doc.getList(key).insert(0, value);
          doc.commit();
        };
        const read = (key: string): string =>
          kind === "Text"
            ? a.getText(key).toString()
            : (a.getList(key).toJSON() as string[]).join("");
        insert(a, "shared", "b");
        const undo = track(a);
        undo.groupStart();
        insert(a, "own", "o");
        send(a, b);
        insert(b, "shared", "P");
        insert(b, "shared", "Q");
        send(b, a);
        insert(a, "shared", "L");
        undo.groupEnd();
        expect(read("shared")).toBe("LQPb");
        undo.undo();
        expect([read("shared"), read("own")]).toEqual(["QPb", ""]);
        undo.redo();
        expect([read("shared"), read("own")]).toEqual(["LQPb", "o"]);
      },
    );

    test("merges into the last step after a peer edited an unrelated container", () => {
      const [a, b] = [makeDoc(1), makeDoc(2)];
      const undo = new UndoManager(a, { mergeInterval: 1_000_000 });
      a.getText("own").insert(0, "o");
      a.commit();
      b.getText("shared").insert(0, "P");
      b.commit();
      send(b, a);
      a.getText("shared").insert(0, "L");
      a.commit();
      undo.undo();
      expect(a.getText("own").toString()).toBe("");
      expect(a.getText("shared").toString()).toBe("P");
      expect(undo.canUndo()).toBe(false);
    });

    test.each(["Text", "List"] as const)(
      "skips a commit that only inserts into a %s what it deletes",
      (kind) => {
        const doc = makeDoc(1);
        const undo = track(doc);
        doc.getMap("map").set("key", 1);
        doc.commit();
        if (kind === "Text") {
          doc.getText("child").insert(0, "ab");
          doc.getText("child").delete(0, 2);
        } else {
          doc.getList("child").push(1);
          doc.getList("child").delete(0, 1);
        }
        doc.commit();
        expect(undo.undo()).toBe(true);
        expect(doc.getMap("map").toJSON()).toEqual({});
        expect(undo.canUndo()).toBe(false);
      },
    );
  });

  // Copying what a commit deleted so far on every deletion took 16 times as long
  // for 4 times as many. The bound leaves room for a busy machine.
  test.runIf(name === "loro.js")(
    `${name} records many single deletions of one commit in linear time`,
    () => {
      const measure = (count: number, front: boolean): number => {
        const doc = makeDoc(1);
        const list = doc.getList("list");
        for (let i = 0; i < count; i += 1) list.push(i);
        doc.commit();
        const before = doc.toJSON();
        const undo = track(doc);
        const start = performance.now();
        for (let i = 0; i < count; i += 1) list.delete(front ? 0 : list.length - 1, 1);
        doc.commit();
        const elapsed = performance.now() - start;
        undo.undo();
        expect(doc.toJSON()).toEqual(before);
        return elapsed;
      };
      for (const front of [true, false]) {
        const best = (count: number) =>
          Math.min(...[0, 1, 2].map(() => measure(count, front)));
        expect(best(20_000) / best(5_000)).toBeLessThan(9);
      }
    },
  );

  describe(`${name} other writes`, () => {
    test("a detached Tree keeps its nodes when it is attached", () => {
      const doc = makeDoc(1);
      const tree = newChild("Tree");
      fill(tree);
      doc.getMap("map").setContainer("child", tree);
      doc.commit();
      expect(content(doc)).toEqual({
        map: {
          child: [
            { meta: { title: "front" }, children: [] },
            {
              meta: { title: "first" },
              children: [{ meta: { title: "below" }, children: [] }],
            },
            { meta: { title: "second" }, children: [] },
          ],
        },
      });
      expectSoundHistory(doc);
    });

    test("Text.update keeps a new character out of an expand-none style", () => {
      const doc = makeDoc(1);
      doc.configTextStyle({ link: { expand: "none" } });
      const text = doc.getText("text");
      text.insert(0, "hey x");
      text.mark({ start: 1, end: 4 }, "link", "url");
      text.update("heQx");
      expect(text.toDelta()).toEqual([
        { insert: "h" },
        { insert: "e", attributes: { link: "url" } },
        { insert: "Qx" },
      ]);
    });

    test("revertTo counts the roots of each tree on its own", () => {
      const doc = makeDoc(1);
      // A tree with many roots between trees with one, whatever the diff's order.
      const trees = ["a", "b", "c"].map((key) => doc.getTree(key));
      for (const tree of trees) tree.createNode();
      for (let i = 0; i < 5; i += 1) trees[1]!.createNode();
      doc.commit();
      const target = doc.frontiers();
      for (const tree of trees) tree.delete(tree.roots().at(-1)!.id);
      doc.commit();
      doc.revertTo(target);
      expect(trees.map((tree) => tree.roots().length)).toEqual([1, 6, 1]);
    });

    test.each(["move", "set", "delete", "insert"] as const)(
      "imports a peer's MovableList %s while an own move is checked out",
      (what) => {
        const a = makeDoc(1);
        const list = a.getMovableList("list");
        list.push("x");
        list.push("y");
        a.commit();
        const b = makeDoc(2);
        send(a, b);
        const before = a.frontiers();
        list.move(1, 0);
        a.commit();
        const other = b.getMovableList("list");
        if (what === "move") other.move(1, 0);
        else if (what === "set") other.set(1, "z");
        else if (what === "delete") other.delete(1, 1);
        else other.insert(1, "z");
        b.commit();
        a.checkout(before);
        a.import(b.export({ mode: "update" }));
        a.checkoutToLatest();
        send(a, b);
        expect(a.toJSON()).toEqual(b.toJSON());
      },
    );
  });
}
