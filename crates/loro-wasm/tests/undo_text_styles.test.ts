// Undo/redo of text marks next to a collaborator's edits (loro-dev/loro#1229,
// loro-dev/loro#1009). See context/undo-text-styles.md.
import { describe, expect, test } from "vitest";
import { LoroDoc, LoroText, UndoManager } from "../bundler/index";
import { applyUpdate, makeStyledDoc } from "./helpers";

function styledDoc(peer: number, key: string): LoroDoc {
  return makeStyledDoc({ [key]: { expand: "after" } }, peer);
}

describe("undo of text marks next to collaborators", () => {
  test("undo keeps a collaborator's later value for the same key (#1229)", () => {
    const a = styledDoc(1, "color");
    const b = styledDoc(2, "color");
    a.getText("text").insert(0, "x");
    a.commit();
    applyUpdate(a, b);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getText("text").mark({ start: 0, end: 1 }, "color", "red");
    a.commit();
    applyUpdate(a, b);
    b.getText("text").mark({ start: 0, end: 1 }, "color", "blue");
    b.commit();
    applyUpdate(b, a);

    const blue = [{ insert: "x", attributes: { color: "blue" } }];
    expect(a.getText("text").toDelta()).toEqual(blue);
    undo.undo();
    expect(a.getText("text").toDelta()).toEqual(blue);
    undo.redo();
    expect(a.getText("text").toDelta()).toEqual(blue);
  });

  test("redo keeps a collaborator's removal (#1229 case 2)", () => {
    const a = styledDoc(1, "color");
    const b = styledDoc(2, "color");
    a.getText("text").insert(0, "x");
    a.commit();
    applyUpdate(a, b);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getText("text").mark({ start: 0, end: 1 }, "color", "red");
    a.commit();
    applyUpdate(a, b);
    b.getText("text").unmark({ start: 0, end: 1 }, "color");
    b.commit();

    expect(undo.undo()).toBe(true);
    applyUpdate(b, a);
    undo.redo();
    expect(a.getText("text").toDelta()).toEqual([{ insert: "x" }]);
  });

  test.each([
    ["ab", "x"],
    ["😀a😀", "🎉x🎉"],
  ])(
    "undo removes the style when only inherited text remains (%s, %s)",
    (original, inserted) => {
      const a = styledDoc(1, "bold");
      const b = styledDoc(2, "bold");
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").insert(0, original);
      a.commit();
      applyUpdate(a, b);
      // UTF-16 lengths: an emoji counts 2.
      const len = a.getText("text").length;
      a.getText("text").mark({ start: 0, end: len }, "bold", true);
      a.commit();
      applyUpdate(a, b);
      const textB = b.getText("text");
      const first = [...original][0].length;
      textB.insert(first, inserted);
      textB.delete(0, first);
      textB.delete(inserted.length, len - first);
      b.commit();
      applyUpdate(b, a);

      const bold = [{ insert: inserted, attributes: { bold: true } }];
      const plain = [{ insert: inserted }];
      expect(a.getText("text").toDelta()).toEqual(bold);
      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual(plain);
      expect(undo.redo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual(bold);
      expect(undo.undo()).toBe(true);
      applyUpdate(a, b);
      expect(b.getText("text").toDelta()).toEqual(plain);
    },
  );

  test("undo removes the style from a concurrent insert it absorbed (#1009)", () => {
    for (const [peerA, peerB] of [
      [1, 2],
      [2, 1],
    ]) {
      const a = styledDoc(peerA, "bold");
      const b = styledDoc(peerB, "bold");
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").insert(0, "important note");
      a.commit();
      applyUpdate(a, b);
      a.getText("text").mark({ start: 0, end: 9 }, "bold", true);
      a.commit();
      b.getText("text").insert(0, "very ");
      b.commit();
      applyUpdate(b, a);

      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "very important note" },
      ]);
    }
  });

  test("undo leaves a collaborator's style that an undo wrote back alone", () => {
    const a = styledDoc(1, "color");
    const b = styledDoc(2, "color");
    a.getText("text").insert(0, "😀y");
    a.commit();
    applyUpdate(a, b);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    const end = a.getText("text").length; // 3: the emoji counts 2
    a.getText("text").mark({ start: 0, end }, "color", "red");
    a.commit();
    applyUpdate(a, b);
    b.getText("text").mark({ start: 0, end }, "color", "blue");
    b.commit();
    applyUpdate(b, a);
    a.getText("text").mark({ start: 0, end }, "color", "red");
    a.commit();

    const blue = [{ insert: "😀y", attributes: { color: "blue" } }];
    expect(undo.undo()).toBe(true);
    expect(a.getText("text").toDelta()).toEqual(blue);
    undo.undo();
    expect(a.getText("text").toDelta()).toEqual(blue);
    while (undo.canRedo()) undo.redo();
    expect(a.getText("text").toDelta()).toEqual([
      { insert: "😀y", attributes: { color: "red" } },
    ]);
  });

  test("adjacent restored styles keep their own writers", () => {
    const a = styledDoc(1, "color");
    const b = styledDoc(2, "color");
    a.getText("text").insert(0, "😀y");
    a.commit();
    applyUpdate(a, b);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getText("text").mark({ start: 0, end: 2 }, "color", "blue");
    a.commit();
    applyUpdate(a, b);
    b.getText("text").mark({ start: 2, end: 3 }, "color", "blue");
    b.commit();
    applyUpdate(b, a);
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

  test("redo re-applies own style over a value its undo restored", () => {
    for (const remarkAfterUndo of [false, true]) {
      const a = styledDoc(1, "color");
      const b = styledDoc(2, "color");
      a.getText("text").insert(0, "😀y");
      a.commit();
      applyUpdate(a, b);
      b.getText("text").mark({ start: 0, end: 3 }, "color", "blue");
      b.commit();
      applyUpdate(b, a);
      const undo = new UndoManager(a, { mergeInterval: 0 });
      a.getText("text").mark({ start: 0, end: 3 }, "color", "red");
      a.commit();
      expect(undo.undo()).toBe(true);
      expect(a.getText("text").toDelta()).toEqual([
        { insert: "😀y", attributes: { color: "blue" } },
      ]);
      if (remarkAfterUndo) {
        applyUpdate(a, b);
        b.getText("text").mark({ start: 0, end: 3 }, "color", "green");
        b.commit();
        applyUpdate(b, a);
      }
      undo.redo();
      expect(a.getText("text").toDelta()).toEqual([
        {
          insert: "😀y",
          attributes: { color: remarkAfterUndo ? "green" : "red" },
        },
      ]);
    }
  });

  test("undo on a recreated text keeps a style written on the copy", () => {
    const a = styledDoc(1, "color");
    const b = styledDoc(2, "color");
    const undo = new UndoManager(a, { mergeInterval: 0 });
    const text = a.getMap("m").setContainer("t", new LoroText());
    text.insert(0, "😀y");
    a.commit();
    const child = (doc: LoroDoc) => doc.getMap("m").get("t") as LoroText;
    child(a).mark({ start: 0, end: 3 }, "color", "red");
    a.commit();
    a.getMap("m").delete("t");
    a.commit();
    expect(undo.undo()).toBe(true);
    applyUpdate(a, b);
    child(b).mark({ start: 0, end: 3 }, "color", "blue");
    b.commit();
    applyUpdate(b, a);

    undo.undo();
    expect(child(a).toDelta()).toEqual([
      { insert: "😀y", attributes: { color: "blue" } },
    ]);
  });

  test("undo lets a concurrent losing style decide", () => {
    const a = styledDoc(2, "color");
    const b = styledDoc(1, "color");
    a.getText("text").insert(0, "😀y");
    a.commit();
    applyUpdate(a, b);
    const undo = new UndoManager(a, { mergeInterval: 0 });
    a.getText("text").mark({ start: 0, end: 3 }, "color", "red");
    a.commit();
    b.getText("text").mark({ start: 0, end: 3 }, "color", "blue");
    b.commit();
    applyUpdate(b, a);
    expect(a.getText("text").toDelta()).toEqual([
      { insert: "😀y", attributes: { color: "red" } },
    ]);
    expect(undo.undo()).toBe(true);
    expect(a.getText("text").toDelta()).toEqual([
      { insert: "😀y", attributes: { color: "blue" } },
    ]);
  });
});
