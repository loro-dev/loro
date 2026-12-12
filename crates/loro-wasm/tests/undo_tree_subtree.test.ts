import { describe, expect, it } from "vitest";
import {
  LoroDoc,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  TreeID,
  UndoManager,
} from "../bundler/index";
import { applyUpdate, makeDoc, roundTripSnapshot } from "./helpers";

// Undo and redo of a tree deletion bring the whole subtree back as it is:
// every node, metadata map and child container keeps its id and content
// (loro-dev/loro#1361). See context/undo-tree-revive.md.

const KEYS = [
  "list",
  "movable",
  "text",
  "map",
  "mergeableList",
  "mergeableMovable",
  "mergeableText",
  "mergeableMap",
];

/** One container of each kind, regular and mergeable, in `node`'s metadata. */
function fill(doc: LoroDoc, node: TreeID) {
  const data = doc.getTree("t").getNodeByID(node)!.data;
  const list = data.setContainer("list", new LoroList());
  const movable = data.setContainer("movable", new LoroMovableList());
  const text = data.setContainer("text", new LoroText());
  const map = data.setContainer("map", new LoroMap());
  const mList = data.ensureMergeableList("mergeableList");
  const mMovable = data.ensureMergeableMovableList("mergeableMovable");
  const mText = data.ensureMergeableText("mergeableText");
  const mMap = data.ensureMergeableMap("mergeableMap");
  for (const l of [list, movable, mList, mMovable]) {
    l.push("a");
    l.push("b");
  }
  text.insert(0, "ab");
  mText.insert(0, "ab");
  map.set("k", 1);
  mMap.set("k", 1);
}

/** The id and value of each container in `node`'s metadata. */
function read(doc: LoroDoc, node: TreeID) {
  const meta = doc.getTree("t").getNodeByID(node)!.data;
  return KEYS.map((k) => {
    const c = meta.get(k) as LoroMap | undefined;
    return [k, c?.id, c?.toJSON()];
  });
}

describe("undo of a tree deletion", () => {
  it("undo keeps the winning remote mark when restoring the node", () => {
    const doc = makeDoc(1);
    const tree = doc.getTree("tree");
    const node = tree.createNode();
    const text = node.data.setContainer("text", new LoroText());
    text.insert(0, "abc");
    doc.commit();
    const remote = roundTripSnapshot(doc, 2);
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    text.mark({ start: 0, end: 3 }, "bold", true);
    tree.delete(node.id);
    doc.commit();

    const other = remote.getContainerById(text.id) as LoroText;
    other.mark({ start: 1, end: 2 }, "bold", "remote");
    remote.commit();
    applyUpdate(remote, doc);
    expect(undo.undo()).toBe(true);
    expect(text.toDelta()).toEqual([
      { insert: "a" },
      { insert: "b", attributes: { bold: "remote" } },
      { insert: "c" },
    ]);
  });

  it.each([3, 4])(
    "undo rebases typing at UTF-16 position %s over a deletion under a hidden node (#1383)",
    (position) => {
      const doc = makeDoc(1);
      const tree = doc.getTree("tree");
      const node = tree.createNode();
      const text = node.data.setContainer("text", new LoroText());
      text.insert(0, "😀bc");
      doc.commit();

      const remote = roundTripSnapshot(doc, 2);
      const undo = new UndoManager(doc, { mergeInterval: 0 });
      text.insert(position, "X");
      tree.delete(node.id);
      doc.commit();

      const remoteText = remote
        .getTree("tree")
        .getNodeByID(node.id)!
        .data.get("text") as LoroText;
      remoteText.delete(0, 2);
      remote.commit();
      applyUpdate(remote, doc);

      expect(undo.undo()).toBe(true);
      expect(tree.getNodeByID(node.id)!.data.get("text")?.toString()).toBe("bc");
    },
  );

  it("keeps the containers in the metadata of the nodes below it", () => {
    const doc = makeDoc(1n);
    const tree = doc.getTree("t");
    const parent = tree.createNode();
    const child = parent.createNode();
    const grandchild = child.createNode();
    fill(doc, child.id);
    fill(doc, grandchild.id);
    doc.commit();
    const before = [read(doc, child.id), read(doc, grandchild.id)];
    const value = doc.toJSON();
    const peer = makeDoc(2n);
    applyUpdate(doc, peer);

    const undo = new UndoManager(doc, { mergeInterval: 0 });
    tree.delete(parent.id);
    doc.commit();
    const deleted = doc.toJSON();
    for (let round = 0; round < 3; round++) {
      let ops = doc.opCount();
      expect(undo.undo()).toBe(true);
      // One move brings the subtree back.
      expect(doc.opCount() - ops).toBe(1);
      expect([read(doc, child.id), read(doc, grandchild.id)]).toStrictEqual(
        before,
      );
      expect(doc.toJSON()).toStrictEqual(value);
      applyUpdate(doc, peer);
      expect(peer.toJSON()).toStrictEqual(value);
      expect([read(peer, child.id), read(peer, grandchild.id)]).toStrictEqual(
        before,
      );

      ops = doc.opCount();
      expect(undo.redo()).toBe(true);
      expect(doc.opCount() - ops).toBe(1);
      expect(doc.toJSON()).toStrictEqual(deleted);
      applyUpdate(doc, peer);
      expect(peer.toJSON()).toStrictEqual(deleted);
    }
  });

  it("keeps the metadata of a leaf opened from a snapshot", () => {
    const src = makeDoc(1n);
    const root = src.getTree("t").createNode();
    const leaf = root.createNode();
    leaf.data.set("name", "leaf");
    src.commit();
    const doc = roundTripSnapshot(src, 2n);
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    const tree = doc.getTree("t");
    tree.delete(leaf.id);
    doc.commit();

    for (let round = 0; round < 2; round++) {
      const ops = doc.opCount();
      expect(undo.undo()).toBe(true);
      expect(doc.opCount() - ops).toBe(1);
      expect(tree.getNodeByID(leaf.id)!.data.toJSON()).toStrictEqual({
        name: "leaf",
      });
      expect(undo.redo()).toBe(true);
      expect(tree.getNodeByID(leaf.id)!.isDeleted()).toBe(true);
    }
  });

  it("does not build history caches on a document opened from a snapshot", () => {
    const src = makeDoc(1n);
    const tree = src.getTree("t");
    const all = [tree.createNode()];
    for (let i = 1; i < 200; i++) {
      all.push(all[Math.floor((i - 1) / 8)].createNode());
    }
    for (let c = 0; c < 20; c++) {
      for (const [i, node] of all.entries()) node.data.set("name", `n${c}.${i}`);
      src.commit();
    }
    const doc = roundTripSnapshot(src, 2n);
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    const value = doc.toJSON();
    // A node with children, whose metadata this session never read.
    doc.getTree("t").delete(all[1].id);
    doc.commit();
    const deleted = doc.toJSON();
    const cache = () => {
      const stats = doc.memoryStats();
      return stats.historyCacheBytes + stats.diffCalcBytes;
    };
    const before = cache();
    for (let round = 0; round < 2; round++) {
      expect(undo.undo()).toBe(true);
      expect(doc.toJSON()).toStrictEqual(value);
      expect(undo.redo()).toBe(true);
      expect(doc.toJSON()).toStrictEqual(deleted);
    }
    // Verifying recorded inverses (`LORO_VERIFY_UNDO_LOG`, debug builds)
    // checks the document out for each step, which builds those caches.
    if (!process.env.LORO_VERIFY_UNDO_LOG) {
      expect(cache()).toBe(before);
    }
  });
});
