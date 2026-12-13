import { expect, it } from "vitest";
import { LoroDoc, UndoManager, type LoroEventBatch } from "../bundler/index";

// The ordinary LoroDoc API is also the contract for compact plain text.
it("stops at a text run and snapshots remaining runs before reentrant edits", () => {
  const doc = new LoroDoc();
  const text = doc.getText("body");
  try {
    text.insert(0, "🦊中");
    text.insert(2, "abc");
    const first: string[] = [];
    text.iter((s) => {
      first.push(s);
      return false;
    });
    expect(first).toEqual(["🦊"]);
    const seen: string[] = [];
    text.iter((s) => {
      if (!seen.length) text.push("!");
      seen.push(s);
      return true;
    });
    expect(seen).toEqual(["🦊", "abc", "中"]);
    expect(text.toString()).toBe("🦊abc中!");
  } finally {
    text.free();
    doc.free();
  }
});

it("delivers all edits to a text listener attached in pre-commit", () => {
  const doc = new LoroDoc();
  const text = doc.getText("t");
  text.insert(0, "a中🙌EF");
  doc.commit();
  const batches: LoroEventBatch[] = [];
  let stop: (() => void) | undefined;
  const pre = doc.subscribePreCommit(() => {
    stop = doc.subscribe((batch) => batches.push(batch));
  });
  try {
    text.insert(1, "b");
    text.delete(0, 1);
    text.insert(4, "x");
    doc.commit();
    expect(text.toString()).toBe("b中🙌xEF");
    expect(batches).toHaveLength(1);
    expect(batches[0].events[0].diff).toEqual({
      type: "text",
      diff: [{ insert: "b" }, { delete: 1 }, { retain: 3 }, { insert: "x" }],
    });
  } finally {
    stop?.();
    pre();
    text.free();
    doc.free();
  }
});

it("preserves history, cursors and UTF-8 edits across a large paste and a later mark", () => {
  const doc = new LoroDoc();
  const replica = new LoroDoc();
  doc.setPeerId(42);
  replica.setPeerId(99);
  for (const d of [doc, replica])
    d.configTextStyle({ bold: { expand: "after" } });
  const t = doc.getText("body");
  const other = replica.getText("body");
  const updates: Uint8Array[] = [];
  const stop = doc.subscribeLocalUpdates((bytes) => updates.push(bytes));
  // Cross both the arena and history compaction thresholds.
  const prefix = "a".repeat(128 * 1024 - 4);
  const suffix = "中🦊".repeat(66_000);
  let cursor: ReturnType<typeof t.getCursor>;
  try {
    t.insert(0, prefix);
    doc.commit();
    t.push("中");
    t.push("🦊");
    t.push(suffix);
    doc.commit();
    cursor = t.getCursor(prefix.length + 1, 0)!;
    const base = prefix + "中🦊" + suffix;
    const before = doc.frontiers();
    expect(updates).toHaveLength(2);
    expect(t.toString()).toBe(base);
    expect(doc.getCursorPos(cursor)?.offset).toBe(prefix.length + 1);
    expect(() => t.insertUtf8(prefix.length + 1, "!")).toThrow();
    expect(() => t.delete(prefix.length + 2, 1)).toThrow();
    expect(doc.getPendingTxnLength()).toBe(0);
    const snapshot = doc.export({ mode: "snapshot" });
    expect(replica.import(snapshot).pending).toBeNull();
    expect(replica.getCursorPos(cursor)?.offset).toBe(prefix.length + 1);
    const parts: string[] = [];
    other.iter((s) => {
      parts.push(s);
      return true;
    });
    expect(parts.join("")).toBe(base);
    t.insertUtf8(prefix.length + 3, "字");
    t.deleteUtf8(prefix.length, 3);
    doc.commit();
    other.insert(0, "📖");
    replica.commit();
    expect(replica.import(updates[2]).pending).toBeNull();
    expect(doc.import(replica.export({ mode: "update" })).pending).toBeNull();
    const merged = "📖" + prefix + "字🦊" + suffix;
    expect(t.toString()).toBe(merged);
    expect(other.toString()).toBe(merged);
    const pos = prefix.length + 3;
    expect(t.getEditorOf(pos)).toBe("42");
    expect(doc.getCursorPos(cursor)?.offset).toBe(pos);
    t.mark({ start: pos, end: pos + 2 }, "bold", true);
    doc.commit();
    expect(updates).toHaveLength(4);
    expect(replica.import(updates[3]).pending).toBeNull();
    expect(other.sliceDelta(pos, pos + 2)).toEqual([
      { insert: "🦊", attributes: { bold: true } },
    ]);
    expect(other.toDelta()).toEqual(t.toDelta());
    replica.checkout(before);
    expect(other.toString()).toBe(base);
    replica.checkoutToLatest();
    expect(other.toString()).toBe(merged);
    expect(replica.getCursorPos(cursor)?.offset).toBe(pos);
    expect(replica.frontiers()).toEqual(doc.frontiers());
  } finally {
    stop();
    cursor?.free();
    t.free();
    other.free();
    doc.free();
    replica.free();
  }
}, 30_000);

it("edits several disjoint regions of styled text at Unicode offsets", () => {
  const doc = new LoroDoc();
  const text = doc.getText("text");
  const before = "中😀abc 🏔️ old ✨end";
  const after = "中😀xyz 🏔️ new ✨end";
  text.insert(0, before);
  text.mark({ start: 0, end: 3 }, "bold", true);
  text.mark(
    { start: before.indexOf("✨"), end: before.length },
    "italic",
    true,
  );
  doc.commit();
  const original = text.toDelta();
  const undo = new UndoManager(doc, { mergeInterval: 0 });
  text.update(after);
  doc.commit();
  expect(text.toString()).toBe(after);
  const result = text.toDelta();
  expect(result[0].attributes?.bold).toBe(true);
  expect(result[result.length - 1].attributes?.italic).toBe(true);
  expect(undo.undo()).toBe(true);
  expect(text.toDelta()).toEqual(original);
  expect(undo.redo()).toBe(true);
  expect(text.toDelta()).toEqual(result);
  undo.free();
  text.free();
  doc.free();
});
