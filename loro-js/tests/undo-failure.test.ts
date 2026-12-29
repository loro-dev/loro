import { afterEach, describe, expect, test, vi } from "vitest";
import { LoroDoc, LoroMap, UndoManager } from "../src/index";

/**
 * What a step that throws leaves behind. The fault is injected into the write
 * that comes after the step's text edit, so half of the step was applied.
 */
describe.each([1, 0])("a failing undo step, %s peers", (peers) => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  function setup(): { doc: LoroDoc; undo: UndoManager; state: () => unknown } {
    const doc = new LoroDoc();
    doc.setPeerId(1);
    doc.getText("text").insert(0, "abc");
    doc.commit();
    const undo = new UndoManager(doc, { mergeInterval: 0 });
    doc.getText("text").insert(3, "OLD");
    doc.commit();
    doc.getText("text").insert(0, "zz");
    doc.getMap("map").set("key", 1);
    doc.commit();
    if (peers > 0) {
      const peer = new LoroDoc();
      peer.setPeerId(2);
      peer.import(doc.export({ mode: "update" }));
      peer.getText("text").insert(0, "p");
      doc.import(peer.export({ mode: "update" }));
    }
    const state = (): unknown => [
      doc.toJSON(),
      doc.version().toJSON(),
      doc.frontiers(),
      doc.opCount(),
    ];
    return { doc, undo, state };
  }

  function breakMapDelete(): void {
    vi.spyOn(LoroMap.prototype, "delete").mockImplementation(() => {
      throw new Error("injected");
    });
  }

  const peerText = peers > 0 ? "p" : "";

  test("changes nothing and can be retried", () => {
    const { doc, undo, state } = setup();
    const before = state();
    breakMapDelete();
    expect(() => undo.undo()).toThrow("injected");
    expect(state()).toEqual(before);
    vi.restoreAllMocks();
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}abcOLD`, map: {} });
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}abc`, map: {} });
    expect(undo.redo()).toBe(true);
    expect(undo.redo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}zzabcOLD`, map: { key: 1 } });
  });

  test("does not block the steps before it when it fails again", () => {
    const { doc, undo, state } = setup();
    const before = state();
    breakMapDelete();
    expect(() => undo.undo()).toThrow("injected");
    expect(() => undo.undo()).toThrow("injected");
    expect(state()).toEqual(before);
    // The failed step's text stays, and the step before it still finds its own.
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}zzabc`, map: { key: 1 } });
    expect(undo.canUndo()).toBe(false);
    expect(undo.redo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}zzabcOLD`, map: { key: 1 } });
  });

  test("is retried after the document changed", () => {
    const { doc, undo } = setup();
    breakMapDelete();
    expect(() => undo.undo()).toThrow("injected");
    const other = new LoroDoc();
    other.setPeerId(3);
    other.getList("list").push(1);
    doc.import(other.export({ mode: "update" }));
    expect(() => undo.undo()).toThrow("injected");
    vi.restoreAllMocks();
    expect(undo.undo()).toBe(true);
    expect(doc.toJSON()).toEqual({ text: `${peerText}abcOLD`, map: {}, list: [1] });
  });
});
