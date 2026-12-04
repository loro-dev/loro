import { afterEach, expect, test, vi } from "vitest";

import { LoroDoc, UndoManager } from "../src/index";

afterEach(() => {
  vi.useRealTimers();
});

test("a backwards wall clock does not merge separate undo items", () => {
  vi.useFakeTimers();
  vi.setSystemTime(10_000);
  const doc = new LoroDoc();
  doc.setPeerId(1);
  const undo = new UndoManager(doc, { mergeInterval: 1000 });
  const text = doc.getText("text");

  text.insert(0, "a");
  doc.commit();
  vi.setSystemTime(5_000);
  text.insert(1, "b");
  doc.commit();

  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("a");
});

test("edits inside the merge interval still merge", () => {
  vi.useFakeTimers();
  vi.setSystemTime(10_000);
  const doc = new LoroDoc();
  doc.setPeerId(1);
  const undo = new UndoManager(doc, { mergeInterval: 1000 });
  const text = doc.getText("text");

  text.insert(0, "a");
  doc.commit();
  vi.setSystemTime(10_500);
  text.insert(1, "b");
  doc.commit();

  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("");
});
