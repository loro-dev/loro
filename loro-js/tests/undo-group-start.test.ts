import { afterEach, expect, test, vi } from "vitest";

import { LoroDoc, UndoManager } from "../src/index";

afterEach(() => {
  vi.useRealTimers();
});

function setup() {
  vi.useFakeTimers();
  vi.setSystemTime(10_000);
  const doc = new LoroDoc();
  doc.setPeerId(1);
  const undo = new UndoManager(doc, { mergeInterval: 1000 });
  return { doc, undo, text: doc.getText("text") };
}

test("groupStart opens a new undo item after the merge interval", () => {
  const { doc, undo, text } = setup();
  text.insert(0, "a");
  doc.commit();
  vi.setSystemTime(20_000);
  undo.groupStart();
  text.insert(1, "b");
  doc.commit();
  undo.groupEnd();

  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("a");
});

test("groupStart opens a new undo item inside the merge interval", () => {
  const { doc, undo, text } = setup();
  text.insert(0, "a");
  doc.commit();
  vi.setSystemTime(10_100);
  undo.groupStart();
  text.insert(1, "b");
  doc.commit();
  text.insert(2, "c");
  doc.commit();
  undo.groupEnd();

  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("a");
  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("");
});

test("commits inside one group still merge across the merge interval", () => {
  const { doc, undo, text } = setup();
  undo.groupStart();
  text.insert(0, "a");
  doc.commit();
  vi.setSystemTime(20_000);
  text.insert(1, "b");
  doc.commit();
  undo.groupEnd();

  expect(undo.undo()).toBe(true);
  expect(text.toString()).toBe("");
});
