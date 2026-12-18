"use strict";
const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const { createDocPool } = require("../experimental/node-pool/pool.cjs");
const { FreeBlockIndex, TemporaryStorage } = require("../experimental/node-pool/disk.cjs");
const raw = require("loro-crdt/nodejs");
const { createNodeDocPool } = require("loro-crdt/experimental/node-pool");

function setup(t, capacity = 1) {
  const pool = createNodeDocPool({ capacity });
  t.after(() => pool.close());
  return { pool, Doc: pool.LoroDoc };
}

test("keep peers, callbacks, UTF-8 ops and original handles through repeated eviction", (t) => {
  assert.throws(() => createNodeDocPool({ capacity: 0 }), RangeError);
  const { pool, Doc } = setup(t);
  assert.notEqual(Doc, raw.LoroDoc);
  const d = new Doc(),
    other = new Doc(),
    list = d.getList("stuff"),
    m = d.getMap("meta"),
    txt = d.getText("body"),
    alias = d.getText("body");
  d.setPeerId("51");
  let callbacks = 0;
  const target = new raw.LoroDoc();
  const off = d.subscribeLocalUpdates((u) => {
    assert.equal(target.import(u).pending, null);
    callbacks++;
  });
  const seen = [];
  const off2 = d.subscribeLocalUpdates(() => seen.push(1));
  txt.insert(0, "📖");
  d.commit();
  const cur = txt.getCursor(0, 0);
  for (let j = 0; j < 40; j++) {
    other.getText("body").insert(0, "#");
    other.commit();
    assert.equal(d.peerIdStr, "51");
    txt.insert(0, "中");
    list.insert(j, j);
    m.set("key", { value: j });
    assert.equal(d.park(), false);
    d.commit();
    assert.equal(callbacks, j + 2);
    assert.equal(d.getCursorPos(cur).offset, j + 1);
    assert.equal(txt.length, j + 3);
    assert.equal(alias.toString(), "中".repeat(j + 1) + "📖");
    assert.deepEqual(m.get("key"), { value: j });
    assert.deepEqual(
      list.toArray(),
      Array.from({ length: j + 1 }, (_, i) => i),
    );
    assert.deepEqual(d.frontiers(), target.frontiers());
    assert.deepEqual(d.toJSON(), target.toJSON());
  }
  assert.equal(pool.stats.high, 1);
  const { fileBytes, writtenBytes } = pool.stats.storage;
  assert.ok(fileBytes < writtenBytes / 3);
  cur.free();
  d.park();
  off();
  off2();
  off2(); // idempotent unsubscribe
  txt.insertUtf8(0, "a");
  txt.deleteUtf8(0, 1);
  d.commit();
  assert.equal(callbacks, 41);
  assert.equal(seen.length, 41);
  // UTF-8 slicing and callback busy guard during text.iter()
  const parts = [];
  txt.iter((s) => {
    parts.push(s);
    assert.equal(d.park(), false);
    return true;
  });
  assert.equal(parts.join(""), alias.toString());
  assert.deepEqual(txt.sliceDeltaUtf8(0, 3), [{ insert: "中" }]);
  alias.free();
  assert.throws(() => alias.length, /Freed/);
  target.free();
  d.free();
  assert.throws(() => txt.toString(), /Closed/);
  pool.close();
  assert.throws(() => other.peerIdStr, /Closed/);
});

test("pending import is kept until missing dependencies arrive", (t) => {
  const { Doc, pool } = setup(t);
  const source = new raw.LoroDoc(),
    u = [];
  const stop = source.subscribeLocalUpdates((x) => u.push(x));
  const text = source.getText("body");
  for (let i = 0; i < 3; i++) {
    text.insert(i, String(i));
    source.commit();
  }
  const d = new Doc();
  assert.ok(d.import(u[2]).pending);
  assert.equal(d.park(), false);
  const second = new Doc();
  second.getMap("cfg").set("k", 1);
  second.commit();
  assert.equal(pool.active, 2);
  assert.ok(d.import(u[1]).pending);
  assert.equal(d.park(), false);
  d.import(u[0]);
  assert.equal(d.park(), true);
  assert.equal(d.getText("body").toString(), "012");
  assert.equal(pool.active, 1);
  stop();
  text.free();
  source.free();
});

test("uncommitted writes, native leases and nested container handles pin their doc", (t) => {
  const { pool, Doc } = setup(t);
  const a = new Doc(),
    b = new Doc();
  a.getText("body").insert(0, "hello");
  const native = b.unwrap();
  const handle = native.getText("cpp");
  assert.equal(a.park(), false);
  assert.equal(b.park(), false);
  assert.equal(pool.active, 2);
  a.commit();
  pool.trim();
  assert.equal(pool.active, 1);
  assert.equal(a.getText("body").toString(), "hello");
  handle.insert(0, "live");
  native.commit();
  assert.equal(b.getText("cpp").toString(), "live");
  handle.free();
  b.free();
  assert.equal(pool.active, 1);

  // A nested handle returned by MapRoot.get() also pins the doc.
  const src = new raw.LoroDoc();
  const parent = src.getMap("root");
  const child = parent.setContainer("item", new raw.LoroText());
  child.push("a");
  const c = new Doc();
  c.import(src.export({ mode: "snapshot" }));
  assert.ok(c.park());
  const live = c.getMap("root").get("item");
  assert.equal(c.park(), false);
  live.push("b");
  c.commit();
  assert.deepEqual(c.toJSON(), { root: { item: "ab" } });
  live.free();
  child.free();
  parent.free();
  src.free();
});

// Exercise real file IO and WASM. Only the failure cases replace storage.
function setupFaults(t, { capacity = 1, largeImportBytes } = {}) {
  class Faulty extends TemporaryStorage {
    put(data) {
      if (this.full) throw new Error("storage full");
      return super.put(data);
    }
    get(record) {
      if (this.broken) throw new Error("broken");
      const x = super.get(record);
      if (this.corrupt) x[x.length - 3] ^= 0x10;
      return x;
    }
  }
  const storage = new Faulty();
  const pool = createDocPool(storage, { capacity, largeImportBytes });
  t.after(() => pool.close());
  return { storage, pool, Doc: pool.LoroDoc };
}

test("full disk, failed reads, bad checksums and failed park preserve state and LRU order", (t) => {
  const { storage, pool, Doc } = setupFaults(t, {
    capacity: 2,
    largeImportBytes: 1,
  });
  const a = new Doc(),
    b = new Doc(),
    c = new Doc();
  a.getMap("v").set("k", 1);
  a.commit();
  assert.ok(a.park());
  const m = a.getMap("v");
  assert.equal(m.get("k"), 1);
  // Make `b` live & dirty (older than `a`), then touch `a` so `b` is the LRU victim.
  b.getMap("v").set("k", 10);
  b.commit();
  m.set("k", 2);
  a.commit();
  const bUsedBefore = b._used;
  storage.full = true;
  assert.throws(() => b.park(), /storage full/);
  assert.equal(b._used, bUsedBefore, "failed park must not promote victim to MRU");
  // Export still succeeds even when snapshot-cache write hits a full disk.
  const bytes = a.export({ mode: "snapshot" });
  const loaded = raw.LoroDoc.fromSnapshot(bytes);
  assert.equal(loaded.toJSON().v.k, 2);
  loaded.free();
  assert.throws(() => c.peerIdStr, /full/);
  assert.equal(m.get("k"), 2);
  storage.full = false;
  assert.ok(a.park());
  storage.broken = true;
  assert.throws(() => m.get("k"), /broken/);
  storage.broken = false;
  storage.corrupt = true;
  assert.throws(() => m.get("k"));
  storage.corrupt = false;
  assert.equal(m.get("k"), 2);
  assert.equal(a.park(), true);
  assert.equal(m.get("k"), 2);
  pool.close();
  assert.throws(() => storage.put(new Uint8Array([1])), /Closed storage/);
});

test("reuse only complete, current snapshots independently of caller-owned bytes", (t) => {
  const pool = createNodeDocPool({ capacity: 1, largeImportBytes: 1 });
  t.after(() => pool.close());
  const doc = new pool.LoroDoc();
  const text = doc.getText("body");
  text.insert(0, "A");
  doc.commit();
  const saved = doc.export({ mode: "snapshot" });
  saved.fill(0);
  assert.equal(pool.stats.storage.writes, 1);
  assert.ok(doc.park());
  assert.equal(pool.stats.storage.writes, 1);
  assert.equal(text.toString(), "A");
  text.push("B");
  doc.commit();
  doc.export({ mode: "update" });
  assert.equal(pool.stats.storage.writes, 1);
  assert.ok(doc.park());
  assert.equal(pool.stats.storage.writes, 2);
  assert.equal(text.toString(), "AB");
  text.push("C");
  doc.commit();
  doc.export({ mode: "snapshot" });
  text.push("D");
  doc.commit();
  assert.ok(doc.park());
  assert.equal(text.toString(), "ABCD");
});

test("a large read can release a clean document without spilling other roots", (t) => {
  const pool = createNodeDocPool({ capacity: 2, largeImportBytes: 1 });
  t.after(() => pool.close());
  const small = new pool.LoroDoc();
  const note = small.getText("note");
  note.insert(0, "active");
  small.commit();
  const source = new pool.LoroDoc();
  const text = source.getText("doc");
  text.insert(0, "hello".repeat(500));
  source.commit();
  const bytes = source.export({ mode: "snapshot" });
  const next = new pool.LoroDoc();
  next.import(bytes);
  assert.equal(pool.stats.evictions, 1);
  assert.equal(pool.stats.storage.writes, 1);
  assert.equal(note.toString(), "active");
  assert.equal(pool.stats.reopens, 0);
  assert.equal(next.getText("doc").toString(), "hello".repeat(500));
  assert.equal(text.toString(), "hello".repeat(500));
  assert.equal(pool.stats.reopens, 1);
});

test("nested callbacks, cancellation and reentrant getters", (t) => {
  const { pool, Doc } = setup(t);
  const a = new Doc(),
    b = new Doc(),
    c = new Doc();
  const seen = [];
  const off1 = a.subscribeLocalUpdates((u) => {
    assert.throws(() => pool.close(), /callback/);
    assert.throws(() => a.free(), /callback/);
    assert.equal(a.park(), false);
    seen.push("a");
    b.import(u);
    b.getText("t").insert(0, "b");
    b.commit();
  });
  const off2 = b.subscribeLocalUpdates((u) => {
    seen.push("b");
    a.import(u);
  });
  a.getText("t").insert(0, "a");
  a.commit();
  assert.deepEqual(seen, ["a", "b"]);
  off1();
  off2();
  assert.equal(a.getText("t").toString(), "ba");
  assert.equal(b.getText("t").toString(), "ba");
  const map = a.getMap("m");
  map.set("k", {
    get test() {
      c.getText("t").insert(0, "c");
      c.commit();
      return 42;
    },
  });
  a.commit();
  assert.equal(map.get("k").test, 42);
  assert.equal(c.getText("t").toString(), "c");
});

test("a reentrant root read prevents eviction and releases the document on throw", (t) => {
  const { Doc } = setup(t);
  const doc = new Doc();
  const map = doc.getMap("m");
  // Binary values force the JS object builder. Reenter through its own-property write.
  map.set("blob", new Uint8Array([7]));
  doc.commit();
  const define = Object.defineProperty;
  let parked;
  try {
    Object.defineProperty = (obj, key, desc) => {
      if (key === "blob") {
        parked = doc.park();
        throw new Error("interrupted read");
      }
      return define(obj, key, desc);
    };
    assert.throws(() => map.toJSON(), /interrupted read/);
  } finally {
    Object.defineProperty = define;
  }
  assert.equal(parked, false);
  assert.ok(doc.park());
  assert.deepEqual(map.toJSON().blob, new Uint8Array([7]));
});

test("TemporaryStorage ignores duplicate release and pool free() is idempotent", (t) => {
  const storage = new TemporaryStorage();
  t.after(() => storage.close());
  const r1 = storage.put(new Uint8Array([1, 2, 3, 4]));
  storage.release(r1);
  // Duplicate release must not return the same offset twice to the free list.
  storage.release(r1);
  assert.throws(() => storage.get(r1), /Released/);
  const r2 = storage.put(new Uint8Array([10, 20, 30, 40]));
  const r3 = storage.put(new Uint8Array([50, 60, 70, 80]));
  assert.notEqual(r2.off, r3.off);
  assert.deepEqual(storage.get(r2), new Uint8Array([10, 20, 30, 40]));
  assert.deepEqual(storage.get(r3), new Uint8Array([50, 60, 70, 80]));

  const { pool, Doc } = setup(t);
  const doc = new Doc();
  doc.getText("t").insert(0, "hi");
  doc.commit();
  doc.free();
  doc.free();
  assert.equal(pool.active, 0);
  assert.throws(() => doc.toJSON(), /Closed/);
});

test("TemporaryStorage truncates trailing free blocks across growing size classes", (t) => {
  const storage = new TemporaryStorage();
  t.after(() => storage.close());
  const r1 = storage.put(new Uint8Array(1024));
  const r2 = storage.put(new Uint8Array(8192));
  const r3 = storage.put(new Uint8Array(32768));
  assert.ok(storage.stats.fileBytes >= 32768);
  storage.release(r2);
  storage.release(r3);
  // Releasing r3 coalesces with r2 at the tail and truncates back to r1's end.
  assert.equal(storage.stats.fileBytes, r1.off + r1.block);
  storage.release(r1);
  assert.equal(storage.stats.fileBytes, 0);
});

test("tail trimming stops at a reused live block", (t) => {
  const storage = new TemporaryStorage();
  t.after(() => storage.close());
  const records = Array.from({ length: 4096 }, () => storage.put(Uint8Array.of(1)));
  for (let i = 0; i < records.length - 1; i += 2) storage.release(records[i]);
  const live = storage.put(Uint8Array.of(42));
  for (let i = 1; i < records.length; i += 2) storage.release(records[i]);
  assert.equal(storage.stats.fileBytes, live.off + live.block);
  assert.deepEqual(storage.get(live), Uint8Array.of(42));
  storage.release(live);
  assert.equal(storage.stats.fileBytes, 0);
});

test("FreeBlockIndex maintains dual indexes across alloc, swap-pop reuse, trimTail, and clear", () => {
  const index = new FreeBlockIndex();
  assert.equal(index.end, 0);

  const b0 = index.alloc(1);
  const b1 = index.alloc(128);
  const b2 = index.alloc(500);
  const b3 = index.alloc(8192);
  assert.equal(b0.reused, false);
  assert.equal(b0.off, 0);
  assert.equal(b0.block, 128);
  assert.equal(b1.off, 128);
  assert.equal(b1.block, 128);
  assert.equal(b2.off, 256);
  assert.equal(b2.block, 512);
  assert.equal(b3.off, 768);
  assert.equal(b3.block, 8192);
  assert.equal(index.end, 768 + 8192);

  // Freeing interior blocks does not change end until tail blocks are freed and trimmed.
  index.free(b0.off, b0.block);
  index.free(b1.off, b1.block);
  assert.equal(index.trimTail(), false);
  assert.equal(index.end, 768 + 8192);

  // Reallocating reuses from the matching size class.
  const reused = index.alloc(100);
  assert.equal(reused.reused, true);
  assert.equal(reused.off, b1.off);

  // Freeing tail blocks and calling trimTail stops at the highest live block (`reused`).
  index.free(b2.off, b2.block);
  index.free(b3.off, b3.block);
  assert.equal(index.trimTail(), true);
  assert.equal(index.end, reused.off + reused.block);

  // Freeing remaining blocks trims all the way back to 0 and empties both indexes.
  index.free(reused.off, reused.block);
  assert.equal(index.trimTail(), true);
  assert.equal(index.end, 0);
  assert.equal(index._byEnd.size, 0);
  assert.equal(index._free.size, 0);

  // clear() resets end and both maps even with live/untrimmed blocks.
  const x = index.alloc(256);
  const y = index.alloc(256);
  index.free(x.off, x.block);
  assert.equal(index.end, y.off + y.block);
  index.clear();
  assert.equal(index.end, 0);
  assert.equal(index._byEnd.size, 0);
  assert.equal(index._free.size, 0);
});

test("TemporaryStorage truncates partial trailing writes on writeSync failure", (t) => {
  const storage = new TemporaryStorage();
  t.after(() => storage.close());
  const r1 = storage.put(Uint8Array.from({ length: 100 }, (_, i) => i));
  assert.equal(storage.stats.fileBytes, 100);
  assert.equal(fs.fstatSync(storage.fd).size, 100);

  const origWriteSync = fs.writeSync;
  let calls = 0;
  fs.writeSync = (fd, buffer, offset, length, position) => {
    if (fd === storage.fd) {
      calls += 1;
      if (calls === 1) {
        // Simulate a partial write of 100 bytes before failing on the remainder.
        return origWriteSync(fd, buffer, offset, Math.min(length, 100), position);
      }
      throw new Error("simulated write failure");
    }
    return origWriteSync(fd, buffer, offset, length, position);
  };
  try {
    assert.throws(() => storage.put(new Uint8Array(512)), /simulated write failure/);
  } finally {
    fs.writeSync = origWriteSync;
  }

  // Failed trailing write was rolled back and truncated to r1's block end.
  assert.equal(storage.stats.fileBytes, r1.off + r1.block);
  assert.equal(fs.fstatSync(storage.fd).size, r1.off + r1.block);

  // Reallocating reclaims the exact offset after r1.
  const r2 = storage.put(Uint8Array.of(9, 8, 7));
  assert.equal(r2.off, r1.off + r1.block);
  assert.deepEqual(storage.get(r2), Uint8Array.of(9, 8, 7));
});
