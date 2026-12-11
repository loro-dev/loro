import { describe, expect, it } from "vitest";
import { LoroMap, LoroText } from "../bundler/index";
import { applyUpdate, makeDoc, makePeerDocs } from "./helpers";

// A container that was reported deleted must count as alive again once it is
// revived. See context/dead-container-cache.md.

function deletedSubtree() {
  const doc = makeDoc(1n);
  const tree = doc.getTree("tree");
  const parent = tree.createNode();
  const child = tree.createNode(parent.id);
  const grandchild = tree.createNode(child.id);
  doc.commit();
  tree.delete(parent.id);
  doc.commit();

  const meta = tree.getNodeByID(grandchild.id)!.data;
  expect(meta.isDeleted()).toBe(true);
  expect(() => {
    meta.set("k", 1);
    doc.commit();
  }).toThrow();
  return { doc, tree, child, grandchild, meta };
}

describe("dead container cache", () => {
  it("revives tree metadata after a local move", () => {
    const { doc, tree, child, grandchild, meta } = deletedSubtree();
    tree.move(child.id, undefined, 0);
    doc.commit();

    expect(tree.isNodeDeleted(grandchild.id)).toBe(false);
    expect(meta.isDeleted()).toBe(false);
    meta.set("key", 1);
    doc.commit();
    expect(tree.getNodeByID(grandchild.id)!.data.get("key")).toBe(1);
  });

  it("revives tree metadata after an imported move", () => {
    const { doc, child, grandchild, meta } = deletedSubtree();
    const other = makeDoc(2n);
    applyUpdate(doc, other, null);
    other.getTree("tree").move(child.id, undefined, 0);
    other.commit();

    applyUpdate(other, doc);
    expect(doc.getTree("tree").isNodeDeleted(grandchild.id)).toBe(false);
    expect(meta.isDeleted()).toBe(false);
    meta.set("key", 1);
    doc.commit();
  });

  it("revives a movable list child after importing a concurrent move", () => {
    const [a, b] = makePeerDocs(2);
    const list = a.getMovableList("list");
    list.insert(0, 0);
    const child = list.insertContainer(1, new LoroMap());
    child.set("x", 1);
    a.commit();

    applyUpdate(a, b, null);
    b.getMap("pad").set("k", 1);
    b.commit();
    b.getMovableList("list").move(1, 0);
    b.commit();

    list.delete(1, 1);
    a.commit();
    expect(child.isDeleted()).toBe(true);

    applyUpdate(b, a, null);
    expect(list.length).toBe(2);
    expect(child.isDeleted()).toBe(false);
    child.set("y", 2);
    a.commit();
  });
});

describe("dead container cache after a forward checkout", () => {
  it("drops the answer given at an older version", () => {
    const doc = makeDoc(1n);
    doc.getMap("m").set("a", 1);
    doc.commit();
    const v1 = doc.frontiers();
    const child = doc.getMap("m").setContainer("c", new LoroMap());
    doc.commit();

    doc.checkout(v1);
    expect(child.isDeleted()).toBe(true);
    doc.checkoutToLatest();
    expect(child.isDeleted()).toBe(false);
    child.set("x", 1);
    doc.commit();
    expect(child.get("x")).toBe(1);
  });

  it("drops the answer given while detached after attach", () => {
    const [a, b] = makePeerDocs(2);
    a.getMap("m").set("a", 1);
    a.commit();
    applyUpdate(a, b, null);
    const text = a.getMap("m").setContainer("c", new LoroText());
    a.commit();

    b.detach();
    applyUpdate(a, b, null);
    const inB = b.getContainerById(text.id) as LoroText;
    expect(inB.isDeleted()).toBe(true);
    b.attach();
    expect(inB.isDeleted()).toBe(false);
    inB.insert(0, "x");
    b.commit();
    expect(inB.toString()).toBe("x");
  });
});
