"use strict";
const assert = require("node:assert/strict");
const test = require("node:test");
const { createDocPool } = require("../experimental/node-pool/pool.cjs");
const { TemporaryStorage } = require("../experimental/node-pool/disk.cjs");
const raw = require("loro-crdt/nodejs");
const { createNodeDocPool } = require("loro-crdt/experimental/node-pool");

test("public constructor is scoped to its pool", (t) => {
  const pool = createNodeDocPool({ capacity: 8, largeImportBytes: 1 });
  t.after(() => pool.close());
  assert.notEqual(pool.LoroDoc, raw.LoroDoc);
  const a = new pool.LoroDoc(),
    b = new pool.LoroDoc();
  a.getText("body").insert(0, "👋");
  const snap = a.export({ mode: "snapshot" });
  b.import(snap);
  assert.equal(pool.stats.evictions, 1);
  assert.equal(b.getText("body").toString(), "👋");
  assert.equal(a.getText("body").toString(), "👋");
  assert.equal(pool.stats.reopens, 1);
  assert.equal(pool.active, 1);
  assert.equal(pool.stats.evictions, 2);
  assert.throws(() => createNodeDocPool({ capacity: 0 }), RangeError);
});

function setup(t, capacity = 1) {
  const pool = createNodeDocPool({ capacity });
  t.after(() => pool.close());
  return { pool, Doc: pool.LoroDoc };
}

test("keep peers, callbacks and original handles through repeated eviction", (t) => {
  const { pool, Doc } = setup(t);
  const d = new Doc(),
    other = new Doc(),
    list = d.getList("stuff"),
    m = d.getMap("meta"),
    txt = d.getText("body");
  d.setPeerId("51");
  let callbacks = 0;
  const target = new raw.LoroDoc();
  const off = d.subscribeLocalUpdates((u) => {
    assert.equal(target.import(u).pending, null);
    callbacks++;
  });
  txt.insert(0, "📖");
  d.commit();
  const cur = txt.getCursor(0, 0);
  for (let j = 0; j < 60; j++) {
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
    assert.equal(txt.toString(), "中".repeat(j + 1) + "📖");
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
  txt.insert(0, "p");
  d.commit();
  assert.equal(callbacks, 61);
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

test("uncommitted writes and native leases are never evicted", (t) => {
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
});

// Exercise real file IO and WASM. Only the two failure cases replace storage.
function setupFaults(t, largeImportBytes) {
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
  const pool = createDocPool(storage, { capacity: 1, largeImportBytes });
  t.after(() => pool.close());
  return { storage, Doc: pool.LoroDoc };
}

test("full disk, failed reads or bad checksums preserve the last good state", (t) => {
  const { storage, Doc } = setupFaults(t);
  const a = new Doc(),
    b = new Doc();
  a.getMap("v").set("k", 1);
  a.commit();
  assert.ok(a.park());
  const m = a.getMap("v");
  assert.equal(m.get("k"), 1);
  m.set("k", 2);
  a.commit();
  storage.full = true;
  assert.throws(() => b.peerIdStr, /full/);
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

test("a failed snapshot cache write cannot lose a later edit or block export", (t) => {
  const { storage, Doc } = setupFaults(t, 1);
  const doc = new Doc();
  const text = doc.getText("body");
  text.insert(0, "first");
  doc.commit();
  doc.export({ mode: "snapshot" });
  storage.full = true;
  text.push(" second");
  doc.commit();
  const bytes = doc.export({ mode: "snapshot" });
  const loaded = raw.LoroDoc.fromSnapshot(bytes);
  assert.equal(loaded.toJSON().body, "first second");
  loaded.free();
  assert.throws(() => doc.park(), /storage full/);
  storage.full = false;
  assert.ok(doc.park());
  assert.equal(text.toString(), "first second");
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

test("callbacks receiving multiple peers survive fresh loads", (t) => {
  const { Doc, pool } = setup(t, 2);
  const a = new Doc(),
    b = new Doc(),
    c = new Doc();
  const pending = [];
  const off = a.subscribeLocalUpdates((x) => pending.push(x));
  const tb = b.getText("s");
  for (let i = 0; i < 120; i++) {
    a.getText("s").insert(i, "A");
    a.commit();
    c.getMap("m").set("v", i);
    c.commit();
    assert.equal(b.importUpdateBatch(pending.splice(0)).pending, null);
    assert.equal(tb.toString(), "A".repeat(i + 1));
  }
  assert.ok(pool.stats.reopens > 200);
  off();
  const snapshot = b.export({ mode: "snapshot" });
  const copy = new raw.LoroDoc();
  copy.import(snapshot);
  assert.deepEqual(copy.frontiers(), b.frontiers());
  assert.equal(copy.getText("s").toString(), tb.toString());
  copy.free();
});

test("duplicate handles and subscriptions survive reloading a peer snapshot", (t) => {
  const { Doc } = setup(t);
  const a = new Doc(),
    b = new Doc(),
    active = new Doc();
  const txt = a.getText("t"),
    first = a.getText("t");
  const stop = a.subscribeLocalUpdates((u) => b.import(u));
  txt.insert(0, "start");
  a.commit();
  const old = txt.getCursor(1, 0);
  a.park();
  const update = b.export({ mode: "snapshot" });
  active.getMap("x").set("y", 1);
  active.commit();
  a.import(update);
  txt.insert(0, "end");
  a.commit();
  assert.equal(first.toString(), "endstart");
  assert.equal(b.getText("t").toString(), first.toString());
  assert.equal(a.getCursorPos(old).offset, 4);
  old.free();
  first.free();
  assert.throws(() => first.length, /Freed/);
  assert.equal(txt.toString(), "endstart");
  stop();
});

test("UTF-8 operations, iteration and independent subscriptions survive eviction", (t) => {
  const { Doc } = setup(t);
  const d = new Doc(),
    other = new Doc();
  const text = d.getText("text");
  const seen = [];
  const stop1 = d.subscribeLocalUpdates(() => seen.push(1));
  const stop2 = d.subscribeLocalUpdates(() => seen.push(2));
  text.push("a🦊");
  d.commit();
  assert.ok(d.park());
  stop1();
  stop1();
  text.insertUtf8(1, "中");
  text.deleteUtf8(0, 1);
  d.commit();
  assert.deepEqual(seen, [1, 2, 2]);
  assert.ok(d.park());
  assert.deepEqual(text.sliceDeltaUtf8(3, 7), [{ insert: "🦊" }]);
  const parts = [];
  text.iter((s) => {
    parts.push(s);
    other.getMap("m").set("k", 1);
    other.commit();
    assert.equal(d.park(), false);
    return true;
  });
  assert.equal(parts.join(""), "中🦊");
  stop2();
});

test("a nested handle obtained from an imported root pins its document", (t) => {
  const { Doc } = setup(t);
  const src = new raw.LoroDoc();
  const parent = src.getMap("root");
  const child = parent.setContainer("item", new raw.LoroText());
  child.push("a");
  const doc = new Doc();
  doc.import(src.export({ mode: "snapshot" }));
  assert.ok(doc.park());
  const live = doc.getMap("root").get("item");
  assert.equal(doc.park(), false);
  const other = new Doc();
  other.getMap("m").set("k", 1);
  other.commit();
  live.push("b");
  doc.commit();
  assert.deepEqual(doc.toJSON(), { root: { item: "ab" } });
  live.free();
  child.free();
  parent.free();
  src.free();
});
