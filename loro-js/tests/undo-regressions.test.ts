import { describe, expect, test } from "vitest";
import type * as Js from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

/**
 * Undo, redo and `revertTo` next to other peers' edits, for every way to load a
 * document. Each expectation holds for `loro-crdt` too: the cases run on both.
 */
for (const [name, engine] of getRuntimeCases()) {
  const {
    LoroCounter,
    LoroDoc,
    LoroList,
    LoroMap,
    LoroMovableList,
    LoroText,
    UndoManager,
  } = engine;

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

  function sync(a: Js.LoroDoc, b: Js.LoroDoc): void {
    send(a, b);
    send(b, a);
    expect(a.toJSON()).toEqual(b.toJSON());
  }

  /** A document of peer `3`, loaded by peers `1` and `2`. */
  function loadTwice(
    mode: "snapshot" | "update",
    write: (doc: Js.LoroDoc) => void,
  ): [Js.LoroDoc, Js.LoroDoc] {
    const source = makeDoc(3);
    write(source);
    source.commit();
    const bytes = source.export({ mode });
    const a = makeDoc(1);
    const b = makeDoc(2);
    a.import(bytes);
    b.import(bytes);
    return [a, b];
  }

  /** The number of characters that `run` inserts and deletes, from its events. */
  function textChanges(doc: Js.LoroDoc, run: () => void): number {
    let changed = 0;
    const stop = doc.subscribe((batch) => {
      for (const event of batch.events) {
        if (event.diff.type !== "text") continue;
        for (const item of event.diff.diff) {
          if ("insert" in item) changed += item.insert!.length;
          else if ("delete" in item) changed += item.delete!;
        }
      }
    });
    run();
    doc.commit();
    stop();
    return changed;
  }

  describe.each(["snapshot", "update"] as const)(
    `${name} undo, loaded from %s`,
    (mode) => {
      test("undoing a style leaves a peer's concurrent text alone", () => {
        const [a, b] = loadTwice(mode, (doc) =>
          doc.getText("t").insert(0, "hello world"),
        );
        const undo = track(a);
        const text = a.getText("t");
        text.mark({ start: 0, end: 5 }, "bold", true);
        a.commit();
        b.getText("t").delete(6, 5);
        b.getText("t").insert(6, "there");
        b.commit();

        let undone = false;
        expect(textChanges(a, () => (undone = undo.undo()))).toBe(0);
        expect(undone).toBe(true);
        expect(text.toDelta()).toEqual([{ insert: "hello world" }]);
        sync(a, b);
        expect(text.toDelta()).toEqual([{ insert: "hello there" }]);

        expect(textChanges(a, () => (undone = undo.redo()))).toBe(0);
        expect(undone).toBe(true);
        sync(a, b);
        expect(text.toDelta()).toEqual([
          { insert: "hello", attributes: { bold: true } },
          { insert: " there" },
        ]);
      });

      test("undoing a style on text that already has styles changes no text", () => {
        const [a, b] = loadTwice(mode, (doc) => {
          const text = doc.getText("t");
          text.insert(0, "one two three");
          text.mark({ start: 4, end: 7 }, "italic", true);
          doc.commit();
          text.delete(0, 1);
          text.insert(0, "O");
        });
        const undo = track(a);
        const before = a.getText("t").toDelta();
        a.getText("t").mark({ start: 2, end: 9 }, "bold", true);
        a.commit();
        b.getText("t").insert(5, "X");
        b.commit();
        expect(textChanges(a, () => undo.undo())).toBe(0);
        expect(a.getText("t").toDelta()).toEqual(before);
        sync(a, b);
        expect(a.getText("t").toString()).toBe("One tXwo three");
        expect(textChanges(a, () => undo.redo())).toBe(0);
        sync(a, b);
      });

      test("undoing a delete restores text after a peer's replacement of the text before it", () => {
        const [a, b] = loadTwice(mode, (doc) =>
          doc.getText("t").insert(0, "See teh quick fox"),
        );
        const undo = track(b);
        const text = b.getText("t");
        text.delete(7, 6);
        b.commit();
        a.getText("t").delete(4, 3);
        a.getText("t").insert(4, "the");
        a.commit();
        send(a, b);
        expect(text.toString()).toBe("See the fox");
        expect(undo.undo()).toBe(true);
        expect(text.toString()).toBe("See the quick fox");
        expect(undo.redo()).toBe(true);
        expect(text.toString()).toBe("See the fox");
        sync(a, b);
      });

      test("text.update() by a peer keeps the place of an undone delete", () => {
        const [a, b] = loadTwice(mode, (doc) =>
          doc.getText("t").insert(0, "See teh quick fox"),
        );
        const undo = track(b);
        b.getText("t").delete(7, 6);
        b.commit();
        a.getText("t").update("See one quick fox");
        a.commit();
        send(a, b);
        expect(undo.undo()).toBe(true);
        expect(b.getText("t").toString()).toBe("See one quick fox");
      });

      test("undoing a List delete restores items after a peer's replacement", () => {
        const [a, b] = loadTwice(mode, (doc) => {
          for (const [index, value] of ["a", "b", "c", "d"].entries()) {
            doc.getList("l").insert(index, value);
          }
        });
        const undo = track(b);
        b.getList("l").delete(2, 1);
        b.commit();
        a.getList("l").delete(1, 1);
        a.getList("l").insert(1, "B");
        a.commit();
        send(a, b);
        expect(undo.undo()).toBe(true);
        expect(b.getList("l").toJSON()).toEqual(["a", "B", "c", "d"]);
        expect(undo.redo()).toBe(true);
        expect(b.getList("l").toJSON()).toEqual(["a", "B", "d"]);
        sync(a, b);
      });

      test.each([
        [
          "Text",
          "base",
          () => new LoroText(),
          (c: Js.Container) => (c as Js.LoroText).insert(0, "base"),
        ],
        [
          "Counter",
          5,
          () => new LoroCounter(),
          (c: Js.Container) => (c as Js.LoroCounter).increment(5),
        ],
        [
          "List",
          [1, 2],
          () => new LoroList(),
          (c: Js.Container) => {
            (c as Js.LoroList).insert(0, 1);
            (c as Js.LoroList).insert(1, 2);
          },
        ],
        [
          "Map",
          { k: 1 },
          () => new LoroMap(),
          (c: Js.Container) => (c as Js.LoroMap).set("k", 1),
        ],
        [
          "MovableList",
          [1, 2],
          () => new LoroMovableList(),
          (c: Js.Container) => {
            (c as Js.LoroMovableList).insert(0, 1);
            (c as Js.LoroMovableList).insert(1, 2);
          },
        ],
      ] as [string, unknown, () => Js.Container, (child: Js.Container) => void][])(
        "undoing the delete of a %s that a peer moved keeps one copy of its content",
        (_kind, content, create, fill) => {
          const [a, b] = loadTwice(mode, (doc) => {
            doc.getMovableList("l").insert(0, "x");
            fill(doc.getMovableList("l").insertContainer(1, create()));
          });
          const undo = track(a);
          a.getMovableList("l").delete(1, 1);
          a.commit();
          b.getMovableList("l").move(1, 0);
          b.commit();
          send(b, a);
          // The move already brought the item back, so there is nothing to undo.
          expect(a.getMovableList("l").toJSON()).toEqual([content, "x"]);
          expect(undo.undo()).toBe(false);
          expect(a.getMovableList("l").toJSON()).toEqual([content, "x"]);
          sync(a, b);
        },
      );

      test.each([false, true])(
        "one step that edits an item's nested text and deletes the item is undone in full (moved by a peer: %s)",
        (moved) => {
          const [a, b] = loadTwice(mode, (doc) => {
            const map = doc.getMovableList("l").insertContainer(0, new LoroMap());
            const inner = map.setContainer("m", new LoroMap());
            inner.setContainer("t", new LoroText()).insert(0, "T");
          });
          const undo = track(a);
          const list = a.getMovableList("l");
          const inner = (list.get(0) as Js.LoroMap).get("m") as Js.LoroMap;
          (inner.get("t") as Js.LoroText).insert(0, "Q");
          list.delete(0, 1);
          a.commit();
          b.getMovableList("l").insert(0, "peer");
          if (moved) b.getMovableList("l").move(1, 0);
          b.commit();
          send(b, a);
          expect(undo.undo()).toBe(true);
          const original = { m: { t: "T" } };
          expect(list.toJSON()).toEqual([original, "peer"]);
          expect(undo.redo()).toBe(true);
          // The step deleted the item; a peer's move that brought it back stays.
          expect(list.toJSON()).toEqual(moved ? [{ m: { t: "QT" } }, "peer"] : ["peer"]);
          sync(a, b);
        },
      );

      test("the edit made before an item's delete can be undone after the delete", () => {
        const [a] = loadTwice(mode, (doc) => {
          const map = doc.getMovableList("l").insertContainer(0, new LoroMap());
          map.setContainer("t", new LoroText()).insert(0, "T");
        });
        const undo = track(a);
        const list = a.getMovableList("l");
        ((list.get(0) as Js.LoroMap).get("t") as Js.LoroText).insert(0, "Q");
        a.commit();
        list.delete(0, 1);
        a.commit();
        const seen: unknown[] = [];
        for (const step of ["undo", "undo", "redo", "redo"] as const) {
          expect(undo[step]()).toBe(true);
          seen.push(list.toJSON());
        }
        expect(seen).toEqual([[{ t: "QT" }], [{ t: "T" }], [{ t: "QT" }], []]);
      });

      test.each([
        ["insert", [1, 9, 2, 3], (l: Js.LoroMovableList) => l.insert(1, 9)],
        ["set", [1, 9, 3], (l: Js.LoroMovableList) => l.set(1, 9)],
        ["delete", [1, 3], (l: Js.LoroMovableList) => l.delete(1, 1)],
        ["move", [2, 3, 1], (l: Js.LoroMovableList) => l.move(0, 2)],
      ] as [string, number[], (list: Js.LoroMovableList) => void][])(
        "a nested MovableList's %s can be undone after its item was deleted twice",
        (_op, edited, edit) => {
          const [a] = loadTwice(mode, (doc) => {
            const map = doc.getMovableList("l").insertContainer(0, new LoroMap());
            const nested = map.setContainer("n", new LoroMovableList());
            for (const value of [1, 2, 3]) nested.insert(value - 1, value);
          });
          const undo = track(a);
          const list = a.getMovableList("l");
          edit((list.get(0) as Js.LoroMap).get("n") as Js.LoroMovableList);
          a.commit();
          list.delete(0, 1);
          a.commit();
          expect(undo.undo()).toBe(true);
          list.delete(0, 1);
          a.commit();
          const seen: unknown[] = [];
          for (const step of ["undo", "undo", "redo", "redo"] as const) {
            expect(undo[step]()).toBe(true);
            seen.push(list.toJSON());
          }
          expect(seen).toEqual([
            [{ n: edited }],
            [{ n: [1, 2, 3] }],
            [{ n: edited }],
            [],
          ]);
        },
      );

      test.each(["deletes what is above", "moves below the node"] as const)(
        "undoing a tree move leaves the node where it is when a peer %s its old parent",
        (peerEdit) => {
          const [a, b] = loadTwice(mode, (doc) => {
            const tree = doc.getTree("tr");
            const outer = tree.createNode();
            outer.data.set("name", "outer");
            const parent = outer.createNode();
            parent.data.set("name", "parent");
            parent.createNode().data.set("name", "node");
          });
          const find = (doc: Js.LoroDoc, wanted: string): Js.LoroTreeNode =>
            doc
              .getTree("tr")
              .getNodes({ withDeleted: false })
              .find((n: Js.LoroTreeNode) => n.data.get("name") === wanted)!;
          const undo = track(a);
          a.getMap("m").set("k", 1);
          a.commit();
          find(a, "node").move();
          a.commit();
          sync(a, b);
          if (peerEdit === "deletes what is above") {
            b.getTree("tr").delete(find(b, "outer").id);
          } else {
            find(b, "parent").move(find(b, "node"));
          }
          b.commit();
          sync(a, b);
          const before = a.getTree("tr").toJSON();

          // The move cannot be undone: its step is used up and the node stays.
          expect(undo.undo()).toBe(false);
          expect(a.getTree("tr").toJSON()).toEqual(before);
          expect(find(a, "node").parent()).toBeUndefined();
          expect(a.getMap("m").toJSON()).toEqual({ k: 1 });
          expect(undo.undo()).toBe(true);
          expect(a.getTree("tr").toJSON()).toEqual(before);
          expect(a.getMap("m").toJSON()).toEqual({});
          sync(a, b);
        },
      );

      test("redoing a tree move below a node that a peer deleted hides the node again", () => {
        const [a, b] = loadTwice(mode, (doc) => {
          const tree = doc.getTree("tr");
          tree.createNode().data.set("name", "node");
          const outer = tree.createNode();
          outer.data.set("name", "outer");
          outer.createNode().data.set("name", "parent");
        });
        const names = (): unknown[] =>
          a
            .getTree("tr")
            .getNodes({ withDeleted: false })
            .map((n: Js.LoroTreeNode) => n.data.get("name"));
        const find = (doc: Js.LoroDoc, wanted: string): Js.LoroTreeNode =>
          doc
            .getTree("tr")
            .getNodes({ withDeleted: false })
            .find((n: Js.LoroTreeNode) => n.data.get("name") === wanted)!;
        const undo = track(a);
        find(a, "node").move(find(a, "parent"));
        a.commit();
        b.getTree("tr").delete(find(b, "outer").id);
        b.commit();
        sync(a, b);
        expect(names()).toEqual([]);

        expect(undo.undo()).toBe(true);
        expect(names()).toEqual(["node"]);
        expect(undo.redo()).toBe(true);
        expect(names()).toEqual([]);
        expect(undo.undo()).toBe(true);
        expect(names()).toEqual(["node"]);
        sync(a, b);
      });

      test("undoing one step that edits a tree node's data and deletes it restores the data", () => {
        const [a, b] = loadTwice(mode, (doc) => {
          const node = doc.getTree("tr").createNode();
          node.data.set("title", "old");
          node.data.set("other", 1);
        });
        const undo = track(a);
        const tree = a.getTree("tr");
        const node = tree.getNodes()[0]!;
        node.data.set("title", "new");
        a.commit();
        undo.groupStart();
        node.data.set("title", "newer");
        a.commit();
        tree.delete(node.id);
        a.commit();
        undo.groupEnd();
        b.getTree("tr").getNodes()[0]!.data.set("other", 2);
        b.commit();
        send(b, a);
        expect(undo.undo()).toBe(true);
        const meta = () =>
          a
            .getTree("tr")
            .toJSON()
            .map((n: { meta: unknown }) => n.meta);
        expect(meta()).toEqual([{ title: "new", other: 2 }]);
        expect(undo.undo()).toBe(true);
        expect(meta()).toEqual([{ title: "old", other: 2 }]);
        expect(undo.redo()).toBe(true);
        expect(undo.redo()).toBe(true);
        expect(meta()).toEqual([]);
        sync(a, b);
      });

      test.each(["revertTo", "applyDiff"] as const)(
        "%s restores a deleted tree node as it was at the version",
        (how) => {
          const [a] = loadTwice(mode, (doc) => {
            const node = doc.getTree("tr").createNode();
            node.data.setContainer("text", new LoroText()).insert(0, "abc");
            node.createNode().data.set("k", 1);
          });
          const target = a.frontiers();
          const before = a.toJSON();
          const tree = a.getTree("tr");
          const node = tree
            .getNodes()
            .find((n: Js.LoroTreeNode) => n.parent() === undefined)!;
          node.data.set("title", "later");
          (node.data.get("text") as Js.LoroText).insert(1, "ZZ");
          node.children()![0]!.data.set("k", 2);
          node.createNode(0).createNode().data.set("late", true);
          a.commit();
          tree.delete(node.id);
          a.commit();
          if (how === "revertTo") a.revertTo(target);
          else a.applyDiff(a.diff(a.frontiers(), target, false));
          a.commit();
          expect(withoutPlaces(a.toJSON().tr)).toEqual(withoutPlaces(before.tr));
        },
      );
    },
  );

  /** A tree's nodes without what a revival may write differently. */
  function withoutPlaces(nodes: unknown): unknown[] {
    return (nodes as { meta: unknown; children: unknown }[]).map(
      ({ meta, children }) => ({
        meta,
        children: withoutPlaces(children),
      }),
    );
  }

  describe(`${name} undo next to concurrent writes`, () => {
    test("undoing a first write to a key shows a peer's concurrent losing container", () => {
      const a = makeDoc(2);
      const b = makeDoc(1);
      const undo = track(a);
      a.getMap("m").setContainer("k", new LoroText()).insert(0, "mine");
      a.commit();
      b.getMap("m").setContainer("k", new LoroList()).insert(0, 7);
      b.commit();
      send(b, a);
      expect(a.toJSON()).toEqual({ m: { k: "mine" } });
      expect(undo.undo()).toBe(true);
      expect(a.toJSON()).toEqual({ m: { k: [7] } });
      // What the undo placed is the peer's: another undo has nothing to take.
      expect(undo.undo()).toBe(false);
      expect(a.toJSON()).toEqual({ m: { k: [7] } });
      sync(a, b);
    });

    test.each([
      // [the key before the step, whether the undo lets the peer's lost write show]
      ["never written", true],
      ["deleted", false],
    ] as [string, boolean][])(
      "undoing a set and delete of a key that was %s",
      (before, peerWins) => {
        for (const child of [false, true]) {
          const a = makeDoc(2);
          const b = makeDoc(1);
          if (before === "deleted") {
            a.getMap("m").set("k", "old");
            a.getMap("m").delete("k");
            a.commit();
            send(a, b);
          }
          const undo = track(a);
          undo.groupStart();
          if (child) a.getMap("m").setContainer("k", new LoroText()).insert(0, "mine");
          else a.getMap("m").set("k", "mine");
          a.commit();
          a.getMap("m").delete("k");
          a.commit();
          undo.groupEnd();
          b.getMap("m").set("k", "peer");
          b.commit();
          send(b, a);
          expect(a.toJSON()).toEqual({ m: {} });
          // The key has the same value before and after the step. Only a key
          // without any earlier write still counts as changed.
          expect(undo.undo()).toBe(peerWins);
          expect(a.toJSON()).toEqual({ m: peerWins ? { k: "peer" } : {} });
          expect(undo.redo()).toBe(peerWins);
          expect(a.toJSON()).toEqual({ m: {} });
          sync(a, b);
        }
      },
    );

    test("undoing a write that a peer's equal write decides leaves the key to the peer", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const map = a.getMap("m");
      map.set("k", "start");
      a.commit();
      send(a, b);
      const undo = track(a);
      map.delete("k");
      a.commit();
      b.getMap("m").set("k", "older");
      b.getMap("m").set("k", "same");
      b.commit();
      // Later in lamport order than the peer's write, so ours wins.
      map.set("x", 1);
      map.set("y", 1);
      map.set("k", "same");
      a.commit();
      send(b, a);
      expect(undo.undo()).toBe(true);
      expect(map.toJSON()).toEqual({ k: "same" });
      // The key is the peer's now, so undoing our delete changes nothing.
      expect(undo.undo()).toBe(false);
      expect(map.toJSON()).toEqual({ k: "same" });
      sync(a, b);
    });

    test("undoing two styles keeps a peer's equal style below them", () => {
      const a = makeDoc(1);
      const b = makeDoc(2);
      a.getText("t").insert(0, "0123456789");
      a.commit();
      send(a, b);
      const undo = track(a);
      const text = a.getText("t");
      text.mark({ start: 2, end: 8 }, "bold", "light");
      a.commit();
      text.mark({ start: 4, end: 10 }, "bold", true);
      a.commit();
      b.getText("t").insert(0, "x");
      b.getText("t").mark({ start: 4, end: 10 }, "bold", true);
      b.commit();
      send(b, a);
      expect(undo.undo()).toBe(true);
      expect(undo.undo()).toBe(true);
      expect(text.toDelta()).toEqual([
        { insert: "x012" },
        { insert: "345678", attributes: { bold: true } },
        { insert: "9" },
      ]);
      expect(undo.redo()).toBe(true);
      expect(undo.redo()).toBe(true);
      sync(a, b);
    });

    test("undoing a merged step writes nothing into the containers it created", () => {
      const doc = makeDoc(1);
      const undo = track(doc);
      undo.groupStart();
      const list = doc.getMap("m").setContainer("k", new LoroList());
      list.insert(0, 1);
      doc.commit();
      list.insert(1, 2);
      doc.commit();
      undo.groupEnd();
      const ops = doc.opCount();
      expect(undo.undo()).toBe(true);
      expect(doc.opCount() - ops).toBe(1);
      expect(undo.redo()).toBe(true);
      expect(doc.toJSON()).toEqual({ m: { k: [1, 2] } });
    });

    describe.each(["map", "node data"] as const)(
      "one step sets a key back, imports, and sets it again, in %s",
      (host) => {
        type Value = string | false | undefined;
        const child = { child: ["ours"] };
        /** `parts` of one step, with commits in them. A peer's edit comes after each. */
        function step(
          start: Value,
          parts: readonly (readonly (Value | typeof child)[])[],
        ) {
          const source = makeDoc(3);
          if (host === "node data") source.getTree("tree").createNode();
          source.commit();
          const [a, b] = [makeDoc(1), makeDoc(2)];
          a.import(source.export({ mode: "snapshot" }));
          b.import(source.export({ mode: "snapshot" }));
          const map =
            host === "map" ? a.getMap("map") : a.getTree("tree").getNodes()[0]!.data;
          if (start !== undefined) map.set("key", start);
          a.commit();
          const undo = track(a);
          undo.groupStart();
          for (const [index, part] of parts.entries()) {
            if (index > 0) {
              b.getText("other").insert(0, "P");
              b.commit();
              send(b, a);
            }
            for (const value of part) {
              if (value === undefined) map.delete("key");
              else if (typeof value === "object") {
                map.setContainer("key", new LoroList()).push("ours");
              } else map.set("key", value);
              a.commit();
            }
          }
          undo.groupEnd();
          return { a, b, map, undo };
        }

        test.each<[string, Value, (Value | typeof child)[][], unknown]>([
          ["a value", false, [["x", false], ["new"]], "new"],
          ["a child", false, [["x", false], [child]], ["ours"]],
          ["a deletion", "old", [["x", "old"], [undefined]], undefined],
          ["a key that was not there", undefined, [["x", undefined], ["new"]], "new"],
          ["a new child", undefined, [["x", undefined], [child]], ["ours"]],
          ["several parts set back", "old", [["x", "old"], ["y", "old"], ["new"]], "new"],
          [
            "a change in between",
            "old",
            [["x", "old"], ["y"], ["z", "y"], ["new"]],
            "new",
          ],
          ["a part without the key", "old", [["x", "old"], [], ["new"]], "new"],
          ["deleted and set back", "old", [[undefined, "old"], ["new"]], "new"],
          ["set back last", "old", [["x"], ["y", "x"], ["old", "new"]], "new"],
        ])("%s", (_, start, parts, last) => {
          const { a, b, map, undo } = step(start, parts);
          const shown = (): unknown => (map.toJSON() as Record<string, unknown>)["key"];
          for (let round = 0; round < 2; round += 1) {
            expect(shown()).toEqual(last);
            expect(undo.undo()).toBe(true);
            expect(shown()).toEqual(start);
            expect(undo.canUndo()).toBe(false);
            expect(undo.redo()).toBe(true);
          }
          expect(shown()).toEqual(last);
          expect(undo.undo()).toBe(true);
          expect(a.getText("other").length).toBe(parts.length - 1);
          sync(a, b);
        });
      },
    );

    test("redo after undoing a step that sets a peer's value back", () => {
      const [a] = loadTwice("snapshot", (doc) => doc.getMap("map").set("key", 1));
      const map = a.getMap("map");
      const undo = track(a);
      undo.groupStart();
      map.set("other", 1);
      a.commit();
      const aside = makeDoc(4);
      aside.getText("aside").insert(0, "x");
      aside.commit();
      send(aside, a);
      map.set("key", 2);
      a.commit();
      map.set("key", 1);
      a.commit();
      undo.groupEnd();
      map.set("key", 3);
      a.commit();
      for (let round = 0; round < 2; round += 1) {
        expect(undo.undo()).toBe(true);
        expect(map.toJSON()).toEqual({ key: 1, other: 1 });
        expect(undo.undo()).toBe(true);
        expect(map.toJSON()).toEqual({ key: 1 });
        expect(undo.redo()).toBe(true);
        expect(undo.redo()).toBe(true);
        expect(map.toJSON()).toEqual({ key: 3, other: 1 });
      }
    });

    // The parts of the step must agree on what was there before all of them.
    test.each(["key", "node"] as const)(
      "a step with an import in it gives way to a peer's older write to a %s",
      (target) => {
        const [a, b] = loadTwice("snapshot", (doc) => {
          doc.getMap("map").set("other", 0);
          const [x, y, z] = [0, 1, 2].map(() => doc.getTree("tree").createNode());
          x!.data.set("name", "x");
          y!.data.set("name", "y");
          z!.data.set("name", "z");
        });
        const undo = track(a);
        const map = a.getMap("map");
        const [node, first, second] = a.getTree("tree").roots();
        undo.groupStart();
        // Our lamports are higher than the peer's: we win until the undo.
        for (let count = 0; count < 5; count += 1) map.set("other", count);
        if (target === "key") map.set("key", 1);
        else node!.move(first);
        a.commit();
        const aside = makeDoc(4);
        aside.getText("aside").insert(0, "x");
        aside.commit();
        send(aside, a);
        if (target === "key") map.set("key", 2);
        else node!.move(second);
        a.commit();
        undo.groupEnd();
        if (target === "key") b.getMap("map").set("key", "peer's");
        else b.getMap("map").set("elsewhere", "peer's");
        b.commit();
        send(b, a);
        for (let round = 0; round < 2; round += 1) {
          expect(undo.undo()).toBe(true);
          expect(map.get(target === "key" ? "key" : "elsewhere")).toBe("peer's");
          expect(a.getTree("tree").roots()).toHaveLength(3);
          expect(undo.redo()).toBe(true);
          expect(node!.parent()?.id).toBe(target === "key" ? undefined : second!.id);
        }
        sync(a, b);
      },
    );
  });
}
