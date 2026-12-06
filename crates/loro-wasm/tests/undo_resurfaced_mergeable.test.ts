import { describe, expect, test } from "vitest";
import { LoroDoc, LoroMap, UndoManager } from "../bundler/index";

// Undoing a step that re-ensured a hidden mergeable list and deleted an item of
// it used to restore the item without its mergeable child, or to throw
// `ContainersNotFound` when the same step also created a three-deep mergeable
// chain. See context/mergeable-containers.md, "Undoing creation and content
// together", and crates/loro/tests/undo_resurfaced_mergeable_list.rs.

function setup(withChain: boolean) {
  const doc = new LoroDoc();
  doc.setPeerId("1");
  const undo = new UndoManager(doc, { mergeInterval: 0 });
  const m = doc.getMap("m");
  m.ensureMergeableList("L")
    .insertContainer(0, new LoroMap())
    .ensureMergeableMap("b")
    .set("c", 1);
  doc.commit();
  const original = doc.toJSON();
  m.delete("L"); // hides the list; its state is kept
  doc.commit();
  const hidden = doc.toJSON();
  if (withChain) {
    m.ensureMergeableMap("X")
      .ensureMergeableMap("Y")
      .ensureMergeableText("t")
      .insert(0, "a");
  }
  m.ensureMergeableList("L").delete(0, 1); // resurfaces it, drops the old item
  doc.commit();
  const latest = doc.toJSON();
  return { doc, undo, original, hidden, latest };
}

describe("undo across a resurfaced mergeable list", () => {
  for (const withChain of [false, true]) {
    test(`restores the deleted item with its mergeable child (three-deep chain: ${withChain})`, () => {
      const { doc, undo, original, hidden, latest } = setup(withChain);
      expect(original).toEqual({ m: { L: [{ b: { c: 1 } }] } });

      expect(undo.undo()).toBe(true);
      expect(doc.toJSON()).toEqual(hidden);
      expect(undo.undo()).toBe(true);
      expect(doc.toJSON()).toEqual(original);

      expect(undo.redo()).toBe(true);
      expect(undo.redo()).toBe(true);
      expect(doc.toJSON()).toEqual(latest);
    });
  }

  test("a peer that imports the undo converges", () => {
    const { doc, undo, original } = setup(true);
    const peer = new LoroDoc();
    peer.setPeerId("2");
    peer.import(doc.export({ mode: "update" }));
    undo.undo();
    undo.undo();
    peer.import(doc.export({ mode: "update", from: peer.version() }));
    expect(peer.toJSON()).toEqual(original);
  });
});
