import { readFileSync } from "node:fs";
import { assert, describe, expect, it } from "vitest";
import { LoroDoc, LoroTreeNode, TreeDiff } from "../bundler/index";
import { makeDoc, nextTick } from "./helpers";

const TREE_NODE_KEYS = [
  "id",
  "parent",
  "index",
  "fractionalIndex",
  "meta",
  "children",
] as const;

function expectTreeNodeKeys(obj: Record<string, unknown>) {
  const keys = Object.keys(obj);
  for (const key of TREE_NODE_KEYS) {
    assert(keys.includes(key));
  }
}

describe("loro tree", () => {
  const loro = new LoroDoc();
  const tree = loro.getTree("root");
  tree.enableFractionalIndex(0);

  it("create", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    expect(child.parent()!.id).toStrictEqual(root.id);
    const child2 = tree.createNode(root.id);
    expect(child.index()).toStrictEqual(0);
    expect(child2.index()).toStrictEqual(1);
  });

  it("create with index", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    expect(child.parent()!.id).toStrictEqual(root.id);
    const child2 = tree.createNode(root.id, 0);
    expect(child.index()).toStrictEqual(1);
    expect(child2.index()).toStrictEqual(0);
  });

  it("move", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    const child2 = tree.createNode(root.id);
    expect(child2.parent()!.id).toStrictEqual(root.id);
    tree.move(child2.id, child.id);
    expect(child2.parent()!.id).toStrictEqual(child.id);
    expect(child.children()![0].id).toStrictEqual(child2.id);
    expect(() => tree.move(child2.id, child.id, 1)).toThrowError();
  });

  it("delete", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    const child2 = tree.createNode(root.id);
    tree.delete(child.id);
    expect(child2.index()).toStrictEqual(0);
  });

  it("has", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    expect(tree.has(child.id)).toStrictEqual(true);
    tree.delete(child.id);
    expect(tree.has(child.id)).toStrictEqual(true);
    expect(tree.isNodeDeleted(child.id)).toStrictEqual(true);
  });

  it("getNodeByID", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    expect(tree.getNodeByID(child.id)!.id).toStrictEqual(child.id);
    tree.delete(child.id);
    expect(child.isDeleted()).toStrictEqual(true);
    expect(tree.getNodeByID(child.id)!.id).toStrictEqual(child.id);
  });

  it("parent", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    expect(child.parent()!.id).toStrictEqual(root.id);
  });

  it("children", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    const child2 = tree.createNode(root.id);
    expect(root.children()!.length).toStrictEqual(2);
    expect(root.children()![0].id).toStrictEqual(child.id);
    expect(root.children()![1].id).toStrictEqual(child2.id);
  });

  it("toArray", () => {
    const loro2 = makeDoc(1);
    const tree2 = loro2.getTree("root");
    const root = tree2.createNode();
    tree2.createNode(root.id);
    tree2.createNode(root.id);
    const arr = tree2.toArray();
    expect(arr).toMatchSnapshot();
    expect(arr.length).toStrictEqual(1);
    expect(arr[0].children.length).toStrictEqual(2);
    expectTreeNodeKeys(arr[0]);
  });

  it("getNodes", () => {
    const loro2 = new LoroDoc();
    const tree2 = loro2.getTree("root");
    const root = tree2.createNode();
    const child = root.createNode();
    const nodes = tree2.getNodes({ withDeleted: false });
    expect(nodes.length).toStrictEqual(2);
    expect(nodes.map((n) => n.id)).toStrictEqual([root.id, child.id]);
    tree2.delete(child.id);
    const nodesWithDeleted = tree2.getNodes({ withDeleted: true });
    expect(nodesWithDeleted.map((n) => n.id)).toStrictEqual([
      root.id,
      child.id,
    ]);
    expect(
      tree2.getNodes({ withDeleted: false }).map((n) => n.id),
    ).toStrictEqual([root.id]);
  });

  it("subscribe", async () => {
    const root = tree.createNode();
    const child: LoroTreeNode = tree.createNode(root.id);
    let count = 0;
    const sub = tree.subscribe(() => {
      count += 1;
    });
    expect(count).toStrictEqual(0);
    child.move();
    expect(count).toStrictEqual(0);
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(1);
    sub();
    child.data.set("a", 123);
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(1);
  });

  it("meta", () => {
    const root: LoroTreeNode = tree.createNode();
    root.data.set("a", 123);
    expect(root.data.get("a")).toStrictEqual(123);
  });
});

describe("loro tree node", () => {
  const loro = makeDoc(1);
  const tree = loro.getTree("root");
  tree.enableFractionalIndex(0);

  it("create", () => {
    const root = tree.createNode();
    const child = root.createNode();
    expect(child.parent()!.id).toStrictEqual(root.id);
    const child2 = root.createNode();
    expect(child.index()).toStrictEqual(0);
    expect(child2.index()).toStrictEqual(1);
  });

  it("create with index", () => {
    const root = tree.createNode();
    const child = root.createNode();
    expect(child.parent()!.id).toStrictEqual(root.id);
    const child2 = root.createNode(0);
    expect(child.index()).toStrictEqual(1);
    expect(child2.index()).toStrictEqual(0);
  });

  it("moveTo", () => {
    const root = tree.createNode();
    const child = root.createNode();
    const child2 = root.createNode();
    expect(child2.parent()!.id).toStrictEqual(root.id);
    child2.move(child);
    expect(child2.parent()!.id).toStrictEqual(child.id);
    expect(child.children()![0].id).toStrictEqual(child2.id);
    expect(() => child2.move(child, 1)).toThrowError();
  });

  it("moveAfter", () => {
    const root = tree.createNode();
    const child = root.createNode();
    const child2 = root.createNode();
    expect(child2.parent()!.id).toStrictEqual(root.id);
    child2.moveAfter(child);
    expect(child2.parent()!.id).toStrictEqual(root.id);
    expect(child.index()).toStrictEqual(0);
    expect(child2.index()).toStrictEqual(1);
  });

  it("moveBefore", () => {
    const root = tree.createNode();
    const child = root.createNode();
    const child2 = root.createNode();
    expect(child2.parent()!.id).toStrictEqual(root.id);
    child2.moveBefore(child);
    expect(child2.parent()!.id).toStrictEqual(root.id);
    expect(child.index()).toStrictEqual(1);
    expect(child2.index()).toStrictEqual(0);
  });

  it("index", () => {
    const root = tree.createNode();
    const child = tree.createNode(root.id);
    const child2 = tree.createNode(root.id, 0);
    expect(child.index()).toStrictEqual(1);
    expect(child2.index()).toStrictEqual(0);
  });

  it("old parent", () => {
    const root = tree.createNode();
    const child = root.createNode();
    const child2 = root.createNode();
    loro.commit();
    const unsub = tree.subscribe((e) => {
      if (e.events[0].diff.type == "tree") {
        const diff = e.events[0].diff as TreeDiff;
        if (diff.diff[0].action == "move") {
          expect(diff.diff[0].oldParent).toStrictEqual(root.id);
          expect(diff.diff[0].oldIndex).toStrictEqual(1);
        }
      }
    });
    child2.move(child);
    loro.commit();
    unsub();
    expect(child2.parent()!.id).toStrictEqual(child.id);
  });

  it("toJSON", () => {
    const loro = makeDoc(1);
    const tree = loro.getTree("root");
    tree.enableFractionalIndex(0);
    const root = tree.createNode();
    root.createNode();
    root.createNode();
    const json = root.toJSON();
    expect(json).toMatchSnapshot();
    expect(json.children.length).toStrictEqual(2);
    expectTreeNodeKeys(json);
    expectTreeNodeKeys(json.children[0]);
  });
});

describe("loro.js tree snapshots (loro-dev/loro#1088)", () => {
  const fixture = (name: string) =>
    new Uint8Array(
      readFileSync(
        new URL(`../../../loro-js/tests/fixtures/rust/${name}`, import.meta.url),
      ),
    );

  it("reads loro.js <= 0.2.0 snapshots whose moved siblings are out of order", () => {
    for (const name of [
      "legacy-tree-move-snapshot.ts.blob",
      "legacy-tree-move-shallow.ts.blob",
    ]) {
      const doc = new LoroDoc();
      doc.import(fixture(name));
      const root = doc.getTree("x").roots()[0]!;
      expect(root.children()!.map((node) => node.id)).toEqual(["2@1", "1@1"]);
      expect(doc.toJSON()).toEqual({
        x: [
          {
            id: "0@1",
            parent: null,
            index: 0,
            fractional_index: "80",
            meta: {},
            children: [
              {
                id: "2@1",
                parent: "0@1",
                index: 0,
                fractional_index: "7F80",
                meta: {},
                children: [],
              },
              {
                id: "1@1",
                parent: "0@1",
                index: 1,
                fractional_index: "80",
                meta: {},
                children: [],
              },
            ],
          },
        ],
      });
    }
  });

  it("matches the update import for loro.js snapshots with moves and deletes", () => {
    const expected = new LoroDoc();
    expected.import(fixture("tree-move-updates.ts.blob"));
    for (const name of ["tree-move-snapshot.ts.blob", "tree-move-shallow.ts.blob"]) {
      const doc = new LoroDoc();
      doc.import(fixture(name));
      expect(doc.toJSON()).toEqual(expected.toJSON());
    }
  });
});
