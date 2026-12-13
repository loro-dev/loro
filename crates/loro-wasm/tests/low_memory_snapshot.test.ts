import { describe, expect, it } from "vitest";
import {
  LoroDoc,
  LoroMap,
  LoroText,
  UndoManager,
  globalMemoryStats,
  getGlobalMemoryBudget,
  setGlobalMemoryBudget,
} from "../bundler/index";

it("accepts plain JS byte arrays on the copying snapshot API only", () => {
  const doc = new LoroDoc();
  doc.getMap("m").set("key", "value");
  const bytes = doc.export({ mode: "snapshot" });
  for (const array of [Array.from(bytes), Uint16Array.from(bytes)]) {
    const input = array as unknown as Uint8Array;
    const copy = LoroDoc.fromSnapshot(input);
    expect(copy.toJSON()).toEqual({ m: { key: "value" } });
    expect(() => LoroDoc.fromSnapshotPaged(input)).toThrow(TypeError);
    copy.free();
  }
  doc.free();
});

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

// Attached container handles keep a document alive. A sequence of tests
// sharing one small WASM memory must not rely on JS finalizer timing.
function withHandle<T extends { free(): void }, R>(
  handle: T,
  run: (handle: T) => R,
): R {
  try {
    return run(handle);
  } finally {
    handle.free();
  }
}

function noise(length: number) {
  // Incompressible padding keeps this on the snapshot-backed read path.
  let seed = 201;
  const out = new Uint8Array(length);
  for (let i = 0; i < length; i++) {
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    out[i] = seed;
  }
  return out;
}

let base: Uint8Array | undefined;
function fixture() {
  if (base) return base.slice();
  const doc = new LoroDoc();
  withHandle(doc.getMap("large"), (m) => m.set("bin", noise(1152 * 1024)));
  const special = doc.getMap("special");
  special.set("__proto__", { a: true });
  special.set("toString", "key");
  special.set("nested", [{ bytes: new Uint8Array([1, 2]), arr: [2, 3] }]);
  special.set("nan", Number.NaN);
  withHandle(special.ensureMergeableText("note"), (t) => t.insert(0, "ok"));
  special.free();
  const rows = doc.getList("rows");
  const row = withHandle(new LoroMap(), (m) => rows.pushContainer(m));
  const text = withHandle(new LoroText(), (t) => row.setContainer("text", t));
  text.insert(0, "start🎉");
  text.free();
  row.free();
  rows.free();
  const tree = doc.getTree("tree");
  const root = tree.createNode();
  withHandle(root.data, (m) => m.set("title", "root"));
  root.free();
  tree.free();
  withHandle(doc.getText("body"), (t) => t.insert(0, "start"));
  base = doc.export({ mode: "snapshot" });
  doc.free();
  return base.slice();
}

describe("paged snapshots", () => {
  it("promotes frequently read large views independently and releases their templates", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const rows = doc.getList("rows");
    const tiny = doc.getMap("special");
    const saved = getGlobalMemoryBudget();
    const live = () => globalMemoryStats().allocatedHeapBytes;
    const released = (handle: {
      setJsonCacheEnabled(enabled: boolean): void;
    }) => {
      const before = live();
      handle.setJsonCacheEnabled(false);
      return before - live();
    };
    try {
      for (let i = 1; i < 180; i++) {
        withHandle(new LoroMap(), (m) =>
          withHandle(rows.pushContainer(m), (item) => item.set("id", i)),
        );
      }
      doc.commit();
      const once = doc.getList("rows");
      once.toJSON();
      expect(released(once)).toBe(0);
      once.free();
      for (let i = 0; i < 4; i++) {
        tiny.toJSON();
        rows.toJSON();
        const view = doc.toJSON() as any;
        expect(view.rows[1].id).toBe(1);
        view.rows[1].id = -1;
        view.large.bin.fill(0);
      }
      expect(released(tiny)).toBe(0);
      expect(released(rows)).toBeGreaterThan(0);
      withHandle(rows.get(1) as LoroMap, (m) => m.set("id", 42));
      expect((doc.toJSON() as any).rows[1].id).toBe(42);
      expect(released(doc)).toBeGreaterThan(0);
      for (let i = 0; i < 4; i++) doc.toJSON();
      expect(released(doc)).toBe(0);

      const pressured = doc.getList("rows");
      pressured.toJSON();
      pressured.toJSON();
      setGlobalMemoryBudget({
        highWatermarkBytes: 1024,
        targetWatermarkBytes: 512,
      });
      expect((pressured.toJSON() as any)[1].id).toBe(42);
      expect(released(pressured)).toBe(0);
      pressured.free();
    } finally {
      setGlobalMemoryBudget(saved);
      tiny.free();
      rows.free();
      doc.free();
    }
  });

  it("caches attached handles independently, with native container key order", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const other = LoroDoc.fromSnapshotPaged(fixture());
    const rows = doc.getList("rows");
    const regular = doc.getList("rows");
    const map = rows.get(0) as LoroMap;
    const sameMap = regular.get(0) as LoroMap;
    const special = doc.getMap("special");
    const simple = doc.getMap("special");
    const remote = other.getList("rows");
    const old = doc.frontiers();
    try {
      doc.setJsonCacheEnabled(true);
      rows.setJsonCacheEnabled(true);
      map.setJsonCacheEnabled(true);
      special.setJsonCacheEnabled(true);
      const check = () => {
        expect(rows.toJSON()).toStrictEqual(regular.toJSON());
        expect(map.toJSON()).toStrictEqual(sameMap.toJSON());
        expect(Object.keys(map.toJSON())).toEqual(
          Object.keys(sameMap.toJSON()),
        );
        expect(Object.keys(special.toJSON())).toEqual(
          Object.keys(simple.toJSON()),
        );
        expect(JSON.stringify(rows.toJSON())).toBe(
          JSON.stringify(regular.toJSON()),
        );
        expect(doc.toJSON().rows).toStrictEqual(rows.toJSON());
      };
      check();
      const mutate = rows.toJSON() as any[];
      mutate[0].text = "private";
      mutate.push(5);
      const first = special.toJSON() as any;
      first.nested[0].bytes[1] = 45;
      delete first.__proto__;
      expect(special.toJSON()).toStrictEqual(simple.toJSON());
      expect(
        Object.prototype.hasOwnProperty.call(special.toJSON(), "__proto__"),
      ).toBe(true);
      for (let i = 0; i < 135; i++) {
        map.set("slot" + (i % 13), i);
        if (i % 6 === 0) map.delete("slot" + ((i + 1) % 13));
        if (i % 3 === 0) rows.push({ a: i, b: "z" });
        if (i % 8 === 0 && rows.length > 2) rows.delete(1, 1);
        if (i % 17 === 0) check();
        doc.commit();
        if (i % 13 === 0) doc.export({ mode: "snapshot" });
        if (i % 29 === 0) doc.reclaimMemory();
        check();
      }
      remote.push(123);
      other.commit();
      withHandle(doc.version(), (from) => {
        doc.import(other.export({ mode: "update", from }));
      });
      check();
      doc.checkout(old);
      check();
      doc.checkoutToLatest();
      check();
      rows.setJsonCacheEnabled(false);
      special.setJsonCacheEnabled(false);
      doc.setJsonCacheEnabled(false);
      map.set("second", "updated");
      check();
    } finally {
      for (const obj of [
        remote,
        special,
        simple,
        sameMap,
        map,
        regular,
        rows,
        other,
        doc,
      ])
        obj.free();
    }
  });

  it("keeps detached reads and separate movable list and tree handles independent", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const detached = new LoroMap();
    const tree = doc.getTree("tree");
    const otherTree = doc.getTree("tree");
    const list = doc.getMovableList("move");
    const otherList = doc.getMovableList("move");
    try {
      for (const handle of [detached, tree, list])
        handle.setJsonCacheEnabled(true);
      detached.set("key", "v");
      expect(detached.toJSON()).toEqual({ key: "v" });
      list.push("abc");
      list.push(1);
      doc.commit();
      for (let i = 0; i < 5; i++) {
        list.move(0, 1);
        withHandle(tree.createNode(), (n) => {
          withHandle(n.data, (m) => m.set("v", i));
        });
        doc.commit();
        const a = tree.toJSON() as any[];
        expect(a).toStrictEqual(otherTree.toJSON());
        a.splice(0, a.length);
        expect(tree.toJSON()).toStrictEqual(otherTree.toJSON());
        expect(list.toJSON()).toStrictEqual(otherList.toJSON());
      }
    } finally {
      for (const obj of [otherList, list, otherTree, tree, detached, doc])
        obj.free();
    }
  });

  it("copies subarrays, validates before use and rejects a partial transfer", () => {
    const bytes = fixture();
    const parent = new Uint8Array(bytes.length + 1);
    parent.set(bytes, 1);
    const view = parent.subarray(1);
    expect(() => LoroDoc.fromSnapshotPaged(view, true)).toThrow();
    expect(view.byteLength).toBe(bytes.length);
    const doc = LoroDoc.fromSnapshotPaged(view);
    view.fill(0);
    expect(withHandle(doc.getText("body"), (t) => t.toString())).toBe("start");
    expect((doc.toJSON() as any).large.bin[100]).toBe(noise(101)[100]);
    doc.free();
    bytes[bytes.length - 2] ^= 0x11;
    expect(() => LoroDoc.fromSnapshotPaged(bytes)).toThrow();
    expect(() => LoroDoc.fromSnapshotPaged(bytes.subarray(0, 9))).toThrow();
  });

  it.runIf("transferToFixedLength" in ArrayBuffer.prototype)(
    "takes ownership only on explicit request",
    () => {
      const bytes = fixture();
      const alias = bytes.subarray(10);
      const doc = LoroDoc.fromSnapshotPaged(bytes, true);
      expect(alias.byteLength).toBe(0);
      expect(withHandle(doc.getText("body"), (t) => t.toString())).toBe(
        "start",
      );
      doc.free();
    },
  );

  it("keeps medium snapshots outside the WASM heap on ordinary opens", () => {
    const base = new LoroDoc();
    const blob = noise(2304 * 1024);
    withHandle(base.getMap("blob"), (m) => m.set("bytes", blob));
    const bytes = base.export({ mode: "snapshot" });
    base.free();
    expect(bytes.length).toBeGreaterThan(4 * 1024 * 1024);
    expect(bytes.length).toBeLessThan(8 * 1024 * 1024);
    const before = globalMemoryStats().allocatedHeapBytes;
    const opened = LoroDoc.fromSnapshot(bytes);
    // The index is small. In particular, reading the head's timestamp
    // during validation must not pin a second copy of the large value.
    expect(globalMemoryStats().allocatedHeapBytes - before).toBeLessThan(
      256 * 1024,
    );
    bytes.fill(0);
    expect(Buffer.compare((opened.toJSON() as any).blob.bytes, blob)).toBe(0);
    opened.free();
  });

  it("keeps fromSnapshot inputs caller-owned above the paging threshold", () => {
    const base = new LoroDoc();
    const blob = noise(4352 * 1024);
    withHandle(base.getMap("blob"), (m) => m.set("bytes", blob));
    const bytes = base.export({ mode: "snapshot" });
    base.free();
    expect(bytes.length).toBeGreaterThan(8 * 1024 * 1024);
    const input = new Uint8Array(bytes.length + 1);
    input.set(bytes, 1);
    const opened = LoroDoc.fromSnapshot(input.subarray(1));
    expect(input.byteLength).toBe(bytes.length + 1);
    input.fill(0);
    expect(Buffer.compare((opened.toJSON() as any).blob.bytes, blob)).toBe(0);
    withHandle(opened.getText("next"), (t) => t.insert(0, "ok"));
    const again = LoroDoc.fromSnapshot(opened.export({ mode: "snapshot" }));
    expect(withHandle(again.getText("next"), (t) => t.toString())).toBe("ok");
    expect(Buffer.compare((again.toJSON() as any).blob.bytes, blob)).toBe(0);
    again.free();
    opened.free();
  });

  it("refreshes indexed parents, newly linked rows and a large flush", () => {
    const base = LoroDoc.fromSnapshot(fixture());
    const rows = base.getList("more");
    for (let i = 0; i < 600; i++) {
      const row = withHandle(new LoroMap(), (m) => rows.pushContainer(m));
      const text = withHandle(new LoroText(), (t) =>
        row.setContainer("text", t),
      );
      text.insert(0, String(i));
      row.set(
        "arr",
        Array.from({ length: i % 8 }, (_, k) => ({ k })),
      );
      text.free();
      row.free();
    }
    const snap = base.export({ mode: "snapshot" });
    rows.free();
    base.free();
    const doc = LoroDoc.fromSnapshotPaged(snap);
    doc.setJsonCacheEnabled(true);
    const read = () => (doc.toJSON() as any).more;
    const list = doc.getList("more");
    const first = read();
    first[1].arr[0].k = 1;
    first[13].arr.pop();
    const last = list.get(599) as LoroMap;
    last.set("status", "changed");
    const newRow = withHandle(new LoroMap(), (m) => list.pushContainer(m));
    newRow.set("status", "new");
    const second = read();
    expect(second[1].arr[0].k).toBe(0);
    expect(second[13].arr).toHaveLength(5);
    expect(second[599].status).toBe("changed");
    expect(second[600].status).toBe("new");
    expect(first).toHaveLength(600);
    for (let i = 0; i < 600; i++) {
      const row = list.get(i) as LoroMap;
      row.set("status", i);
      row.free();
    }
    doc.export({ mode: "snapshot" });
    const third = read();
    expect(third.slice(0, 600).map((r: any) => r.status)).toEqual(
      Array.from({ length: 600 }, (_, i) => i),
    );
    expect(third[600].status).toBe("new");
    newRow.free();
    last.free();
    list.free();
    doc.free();
  });

  it("restores children after an unreachable template is swept", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const old = doc.frontiers();
    const rows = doc.getList("rows");
    doc.setJsonCacheEnabled(true);
    const read = () => doc.toJSON() as any;
    expect(read().rows[0].text).toBe("start🎉");
    rows.delete(0, 1);
    for (let n = 0; n < 520; n++) {
      const row = withHandle(new LoroMap(), (m) => rows.pushContainer(m));
      row.set("n", n);
      row.free();
    }
    doc.commit();
    // Trigger both growth-based and periodic sweeps without a KV reset.
    for (let i = 0; i < 65; i++) {
      const view = read();
      expect(view.rows).toHaveLength(520);
      expect(view.rows[514].n).toBe(514);
      expect(view.special.note).toBe("ok");
      view.rows[514].n = -1;
    }
    doc.checkout(old);
    expect(read().rows).toEqual([{ text: "start🎉" }]);
    doc.checkoutToLatest();
    expect(read().rows[514].n).toBe(514);
    rows.free();
    doc.free();
  });

  it("keeps template objects and binary values private on every read", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const original = doc.toJSON() as any;
    doc.setJsonCacheEnabled(true);
    const a = doc.toJSON() as any;
    expect(Object.keys(a.special)).toEqual(Object.keys(original.special));
    expect(a.tree).toStrictEqual(original.tree);
    expect(a.special).toStrictEqual(original.special);
    expect(Object.getPrototypeOf(a.special)).toBe(Object.prototype);
    expect(Object.hasOwnProperty.call(a.special, "__proto__")).toBe(true);
    a.special.__proto__.a = false;
    a.special.nested[0].bytes.fill(0);
    a.special.nested[0].arr.pop();
    a.special.note = "mutated";
    a.rows[0].text = "mutated";
    a.large.bin[0] ^= 1;
    a.tree.length = 0;
    const b = doc.toJSON() as any;
    expect(b.special).toStrictEqual(original.special);
    expect(b.rows).toStrictEqual(original.rows);
    expect(b.tree).toStrictEqual(original.tree);
    expect(b.large.bin[0]).toBe(original.large.bin[0]);
    expect(Array.isArray(b.rows)).toBe(true);
    expect(Object.getPrototypeOf(b.rows)).toBe(Array.prototype);
    doc.free();
  });

  it("caches an updates-only document without committing or exporting on reads", () => {
    const doc = new LoroDoc();
    const remote = new LoroDoc();
    const blob = noise(320 * 1024);
    const map = remote.getMap("m");
    map.set("data", blob);
    map.set("remote", 1);
    const source = remote.getText("note");
    source.insert(0, "version one");
    remote.commit();
    doc.setJsonCacheEnabled(true);
    doc.import(remote.export({ mode: "update" }));
    const read = () => doc.toJSON() as any;
    const copy = read();
    copy.m.data[0] ^= 1;
    const local = doc.getText("local");
    let receipts = 0;
    const off = doc.subscribeLocalUpdates(() => {
      receipts++;
    });
    local.insert(0, "draft");
    expect(read().m.data[0]).toBe(blob[0]);
    expect(read().local).toBe("draft");
    expect(receipts).toBe(0);
    local.push(" two");
    expect(read().local).toBe("draft two");
    doc.commit();
    expect(receipts).toBe(1);
    map.delete("remote");
    source.update("version two");
    const from = doc.version();
    doc.import(remote.export({ mode: "update", from }));
    from.free();
    expect(read().m.remote).toBeUndefined();
    expect(read().note).toBe("version two");
    expect(copy.note).toBe("version one");
    expect(read().local).toBe("draft two");
    off();
    local.free();
    source.free();
    map.free();
    remote.free();
    doc.free();
  });

  it("tracks hot, flushed, detached, deleted and incoming containers", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const remote = LoroDoc.fromSnapshot(fixture());
    const old = doc.frontiers();
    doc.setJsonCacheEnabled(true);
    const rows = doc.getList("rows");
    const read = () => doc.toJSON() as any;
    expect(read().body).toBe("start");
    const text = doc.getText("body");
    text.push("!");
    expect(read().body).toBe("start!");
    const special = doc.getMap("special");
    withHandle(special.ensureMergeableText("note"), (t) => t.push("!"));
    special.free();
    const next = withHandle(new LoroMap(), (m) => rows.pushContainer(m));
    next.set("status", 1);
    doc.commit();
    expect(read().special.note).toBe("ok!");
    expect(read().rows[1].status).toBe(1);
    // Flush and change state twice without an intermediate read.
    next.set("status", 2);
    doc.export({ mode: "snapshot" });
    rows.delete(0, 1);
    const saved = doc.export({ mode: "snapshot" });
    expect(read().rows).toEqual([{ status: 2 }]);
    const savedPeer = LoroDoc.fromSnapshot(saved);
    expect(savedPeer.toJSON().rows).toStrictEqual(read().rows);
    savedPeer.free();
    doc.checkout(old);
    expect(read().rows[0].text).toBe("start🎉");
    expect(read().body).toBe("start");
    doc.checkoutToLatest();
    expect(read().rows).toEqual([{ status: 2 }]);
    withHandle(remote.getText("other"), (t) => t.insert(0, "remote"));
    doc.import(remote.export({ mode: "update", from: doc.version() }));
    expect(read().other).toBe("remote");
    doc.reclaimMemory();
    expect(read().body).toBe("start!");
    doc.setJsonCacheEnabled(false);
    expect(read().special.note).toBe("ok!");
    next.free();
    rows.free();
    text.free();
    remote.free();
    doc.free();
  });

  it("tracks uncommitted values and reads dirty histories larger than 8192 containers", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    doc.setJsonCacheEnabled(true);
    const list = doc.getList("more");
    const read = () => (doc.toJSON() as any).more;
    for (let i = 0; i < 8200; i++) {
      const entry = withHandle(new LoroMap(), (m) => list.pushContainer(m));
      entry.set("n", i);
      entry.free();
    }
    doc.commit();
    const before = read();
    expect(before).toHaveLength(8200);
    const row = list.get(4100) as LoroMap;
    for (const n of [1, 2, 3]) {
      row.set("n", n);
      const copy = read();
      expect(copy[4100].n).toBe(n);
      copy[4199].n = -1;
      expect(copy[8199].n).toBe(8199);
    }
    expect(read()[4199].n).toBe(4199);
    expect(before[4100].n).toBe(4100);
    doc.commit();
    doc.setJsonCacheEnabled(false);
    expect(read()[4100].n).toBe(3);
    row.free();
    list.free();
    doc.free();
  });

  it("preserves remote history, cached views and local edits as new blocks move to the host", () => {
    const reader = LoroDoc.fromSnapshotPaged(fixture());
    const writer = LoroDoc.fromSnapshot(fixture());
    const local = reader.getText("body");
    const data = noise(384 * 1024);
    const versions = [];
    let next = new Uint8Array();
    const off = writer.subscribeLocalUpdates((update) => {
      next = update.slice();
    });
    reader.setJsonCacheEnabled(true);
    for (let i = 0; i < 20; i++) {
      const map = writer.getMap("part" + (i % 14));
      data[0] = i;
      map.set("data", data);
      writer.commit();
      map.free();
      const result = reader.import(next);
      expect(result.pending?.size ?? 0).toBe(0);
      local.update("local " + i);
      reader.commit();
      versions.push(reader.frontiers());
      const view = reader.toJSON() as any;
      expect(view.body).toBe("local " + i);
      for (let j = 0; j <= Math.min(i, 13); j++) {
        const value = view["part" + j].data;
        expect(value[0]).toBe(j + 14 <= i ? j + 14 : j);
        value[0] = 255;
      }
    }
    const reopened = LoroDoc.fromSnapshot(reader.export({ mode: "snapshot" }));
    for (const i of [19, 0, 13, 7, 15]) {
      reopened.checkout(versions[i]);
      const view = reopened.toJSON() as any;
      expect(view.body).toBe("local " + i);
      expect(view["part" + (i % 14)].data[0]).toBe(i);
    }
    off();
    reopened.free();
    local.free();
    writer.free();
    reader.free();
  });

  it("packs repeated oversized map writes while retaining their history", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("data");
    const before = globalMemoryStats().allocatedHeapBytes;
    const size = 4 * 1024 * 1024 + 1;
    const saved = [];
    for (let i = 0; i < 8; i++) {
      map.set("body", String(i).padEnd(size, "p"));
      doc.commit();
      saved.push(doc.frontiers());
    }
    // Compressible history should have been sealed as new writes arrived.
    expect(globalMemoryStats().allocatedHeapBytes - before).toBeLessThan(
      size * 4,
    );
    for (const i of [1, 5, 7, 0, 6, 2, 3, 4, 1, 0, 5, 6, 7]) {
      doc.checkout(saved[i]);
      expect(map.get("body") === String(i).padEnd(size, "p")).toBe(true);
      // Neither the header lookup nor replay may keep past versions
      // alive in the change cache as the selected version changes.
      expect(globalMemoryStats().allocatedHeapBytes - before).toBeLessThan(
        size * 5,
      );
    }
    doc.checkoutToLatest();
    map.free();
    doc.free();
  });

  it("keeps old versions across repeated large map writes and concurrent imports", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const peer = LoroDoc.fromSnapshotPaged(fixture());
    const map = doc.getMap("large");
    const other = peer.getMap("remote");
    const bytes = noise(512 * 1024);
    const versions = [];
    let patch = new Uint8Array();
    const off = peer.subscribeLocalUpdates((u) => {
      patch = u.slice();
    });
    for (let i = 0; i < 18; i++) {
      other.set("n", i);
      peer.commit();
      expect(doc.import(patch).pending?.size ?? 0).toBe(0);
      bytes[0] = i;
      map.set("payload", bytes);
      doc.commit();
      versions.push(doc.frontiers());
    }
    const saved = doc.export({ mode: "snapshot" });
    const loaded = LoroDoc.fromSnapshotPaged(saved);
    const after = loaded.getMap("large");
    for (const i of [17, 0, 10, 7, 14]) {
      loaded.checkout(versions[i]);
      expect((after.get("payload") as Uint8Array)[0]).toBe(i);
      expect(withHandle(loaded.getMap("remote"), (m) => m.get("n"))).toBe(i);
    }
    loaded.checkoutToLatest();
    expect((after.get("payload") as Uint8Array)[0]).toBe(17);
    expect((map.get("payload") as Uint8Array)[0]).toBe(17);
    off();
    after.free();
    loaded.free();
    other.free();
    map.free();
    peer.free();
    doc.free();
  });

  it("returns a consistent view if JS edits during object creation", () => {
    const doc = LoroDoc.fromSnapshotPaged(fixture());
    const text = doc.getText("body");
    const original = Object.defineProperty;
    let calls = 0;
    let result;
    try {
      Object.defineProperty = ((
        obj: object,
        name: PropertyKey,
        desc: PropertyDescriptor,
      ) => {
        if (name === "body" && calls++ === 0) text.push("new");
        return original(obj, name, desc);
      }) as typeof Object.defineProperty;
      result = doc.toJSON();
    } finally {
      Object.defineProperty = original;
    }
    expect(calls).toBeGreaterThan(0);
    expect(result.body).toBe("start");
    expect(doc.toJSON().body).toBe("startnew");
    text.free();
    doc.free();
  });
});
