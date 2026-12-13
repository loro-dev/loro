"use strict";
const loro = require("../../nodejs/index.js");

// Opt-in residency control. All edits, commits and sync go through ordinary
// LoroDoc methods. This small interface is for attached docs with named roots.
// Call unwrap() before using arbitrary native objects, undo or custom settings.
// A document that gave a native handle to the caller must stay resident.
function createDocPool(
  storage,
  { capacity = 128, largeImportBytes: large = 8 * 1024 * 1024 } = {},
) {
  if (!Number.isSafeInteger(capacity) || capacity < 1)
    throw new RangeError("Invalid pool capacity");
  if (!Number.isSafeInteger(large) || large < 1)
    throw new RangeError("Invalid large import threshold");
  const hot = new Set();
  const stats = {
    evictions: 0,
    reopens: 0,
    opens: 0,
    high: 0,
    storage: storage.stats,
  };
  let tick = 0,
    closed = false;
  // Cleanup of an abandoned cold document is an optimization. No correctness
  // or memory limit depends on when the VM runs finalizers.
  const records = new FinalizationRegistry((record) => {
    if (!closed) storage.release(record);
  });
  function oldestParkable(exclude, minCleanBytes = 0) {
    let oldest;
    for (const doc of hot) {
      if (doc === exclude || (oldest && doc._used >= oldest._used)) continue;
      if (
        minCleanBytes &&
        (doc._dirty || (doc._record?.size ?? 0) < minCleanBytes)
      )
        continue;
      if (doc._canPark()) oldest = doc;
    }
    return oldest;
  }

  function trim(exclude, target) {
    while (hot.size > target) {
      if (!oldestParkable(exclude)?.park()) break;
    }
  }

  function makeRoom(exclude, bytes) {
    // Prefer one comparable clean snapshot over spilling unrelated small docs.
    if (!oldestParkable(exclude, bytes)?.park())
      trim(exclude, exclude._raw ? 1 : 0);
  }

  class Root {
    constructor(doc, method, name) {
      if (typeof name !== "string" || name.startsWith("cid:"))
        throw new TypeError("Expected a root name");
      doc._check();
      this._doc = doc;
      this._method = method;
      this._name = name;
      this._epoch = -1;
      this._handle = null;
    }
    _withHandle(run) {
      const doc = this._doc;
      if (!doc) throw new Error("Freed handle");
      return doc._withRaw((raw) => {
        if (this._epoch !== doc._epoch) {
          const names = (doc._roots[this._method] ??= new Map());
          if (!names.has(this._name))
            names.set(this._name, raw[this._method](this._name));
          this._handle = names.get(this._name);
          this._epoch = doc._epoch;
        }
        return run(this._handle, doc);
      });
    }
    free() {
      this._doc = null;
      this._handle = null;
    }
    toJSON() {
      return this._withHandle((h) => h.toJSON());
    }
    get length() {
      return this._withHandle((h) => h.length);
    }
    _write(method, a, b) {
      return this._withHandle((h, doc) => {
        doc._dirty = true;
        return h[method](a, b);
      });
    }
  }
  class Text extends Root {
    insert(i, s) {
      return this._write("insert", i, s);
    }
    delete(i, n) {
      return this._write("delete", i, n);
    }
    insertUtf8(i, s) {
      return this._write("insertUtf8", i, s);
    }
    deleteUtf8(i, n) {
      return this._write("deleteUtf8", i, n);
    }
    push(s) {
      return this._write("push", s);
    }
    toString() {
      return this._withHandle((h) => h.toString());
    }
    toDelta() {
      return this._withHandle((h) => h.toDelta());
    }
    slice(i, j) {
      return this._withHandle((h) => h.slice(i, j));
    }
    sliceDelta(i, j) {
      return this._withHandle((h) => h.sliceDelta(i, j));
    }
    sliceDeltaUtf8(i, j) {
      return this._withHandle((h) => h.sliceDeltaUtf8(i, j));
    }
    iter(f) {
      return this._withHandle((h) => h.iter(f));
    }
    charAt(i) {
      return this._withHandle((h) => h.charAt(i));
    }
    getCursor(i, side) {
      return this._withHandle((h) => h.getCursor(i, side));
    }
    getEditorOf(i) {
      return this._withHandle((h) => h.getEditorOf(i));
    }
    convertPos(i, a, b) {
      return this._withHandle((h) => h.convertPos(i, a, b));
    }
  }
  class List extends Root {
    insert(i, v) {
      return this._write("insert", i, v);
    }
    delete(i, n) {
      return this._write("delete", i, n);
    }
    toArray() {
      return this._withHandle((h, doc) => {
        const values = h.toArray();
        if (values.some(isContainer)) doc._pinned = true;
        return values;
      });
    }
  }
  class MapRoot extends Root {
    set(k, v) {
      return this._write("set", k, v);
    }
    delete(k) {
      return this._write("delete", k);
    }
    get(k) {
      return this._withHandle((h, doc) => {
        const value = h.get(k);
        if (isContainer(value)) doc._pinned = true;
        return value;
      });
    }
  }

  function isContainer(value) {
    return value && typeof value === "object" && loro.isContainer(value);
  }

  class ResidentDoc {
    constructor() {
      if (closed) throw new Error("Closed pool");
      this._raw = null;
      this._roots = null;
      this._subs = null;
      this._busy = 0;
      this._used = 0;
      this._epoch = 0;
      this._record = null;
      this._dirty = true;
      this._peer = undefined;
      this._freed = false;
      this._pinned = false;
      this._maybePending = false;
    }
    getText(k) {
      return new Text(this, "getText", k);
    }
    getMap(k) {
      return new MapRoot(this, "getMap", k);
    }
    getList(k) {
      return new List(this, "getList", k);
    }
    _check() {
      if (this._freed || closed) throw new Error("Closed document");
    }
    // All calls that can reenter JS must keep the document resident.
    // Only the outermost synchronous return or throw permits eviction again.
    _withRaw(run) {
      const raw = this._acquire();
      this._busy++;
      try {
        return run(raw);
      } finally {
        this._busy--;
      }
    }
    _acquire() {
      this._check();
      this._used = ++tick;
      if (this._raw) return this._raw;
      // Reopening an evicted document allocates the same contiguous input
      // as an explicit import. Make room before reading a large record.
      if (this._record?.size >= large) makeRoom(this, this._record.size);
      trim(null, capacity - 1);
      const raw = new loro.LoroDoc();
      try {
        if (this._record !== null) {
          const result = raw.import(storage.get(this._record));
          if (result.pending) throw new Error("Incomplete snapshot on reload");
          raw.setPeerId(this._peer);
          stats.reopens++;
        }
        if (this._subs)
          for (const sub of this._subs)
            sub.stop = raw.subscribeLocalUpdates(sub.f);
      } catch (err) {
        raw.free();
        throw err;
      }
      this._roots = Object.create(null);
      this._raw = raw;
      hot.add(this);
      stats.opens++;
      stats.high = Math.max(stats.high, hot.size);
      return raw;
    }
    _release() {
      if (!this._raw) return;
      if (this._subs)
        for (const sub of this._subs) {
          sub.stop();
          sub.stop = null;
        }
      for (const key in this._roots)
        for (const h of this._roots[key].values()) h.free();
      this._roots = null;
      this._epoch++;
      this._raw.free();
      this._raw = null;
      hot.delete(this);
    }
    _dropRecord() {
      if (this._record === null) return;
      records.unregister(this);
      storage.release(this._record);
      this._record = null;
    }
    _store(snapshot) {
      // Write a new slot before releasing the previous version. The caller
      // owns the exported array and can change it as soon as export returns.
      const next = storage.put(snapshot);
      this._dropRecord();
      this._record = next;
      records.register(this, next, this);
    }
    _canPark() {
      if (
        !this._raw ||
        this._busy ||
        this._pinned ||
        this._raw.getPendingTxnLength() ||
        this._raw.isDetached()
      )
        return false;
      // Normal snapshots omit updates that lack a dependency. Keep the doc
      // live until they resolve. Errors on import may also leave such updates.
      if (this._maybePending) {
        if (this._raw.exportPendingUpdates()) return false;
        this._maybePending = false;
      }
      return true;
    }
    park() {
      if (!this._canPark()) return false;
      return this._withRaw((raw) => {
        this._peer = raw.peerIdStr;
        if (this._dirty) {
          // Never discard a live document until the new record is complete.
          this._store(raw.export({ mode: "snapshot" }));
          this._dirty = false;
        }
        this._release();
        stats.evictions++;
        return true;
      });
    }
    free() {
      if (this._busy)
        throw new Error("Cannot free a document during a callback");
      this._release();
      this._subs = null;
      if (!closed) this._dropRecord();
      this._freed = true;
    }
    subscribeLocalUpdates(f) {
      this._check();
      if (typeof f !== "function") throw new TypeError("Expected a callback");
      const sub = { f, stop: this._raw?.subscribeLocalUpdates(f) };
      // Most documents have one listener. An array preserves registration
      // order on reload without allocating a Set for every cold document.
      if (!this._subs) this._subs = [sub];
      else this._subs.push(sub);
      return () => {
        if (!this._subs) return;
        const i = this._subs.indexOf(sub);
        if (i < 0) return;
        this._subs.splice(i, 1);
        if (!this._subs.length) this._subs = null;
        sub.stop?.();
        sub.stop = null;
      };
    }
    commit(options) {
      return this._withRaw((raw) => raw.commit(options));
    }
    export(options) {
      return this._withRaw((raw) => {
        // At capacity, reuse a full snapshot requested by the application.
        // Only accept an ordinary snapshot option. Getters, partial exports
        // and calls which could commit edits take the regular path.
        if (
          hot.size < capacity ||
          this._busy !== 1 ||
          !this._dirty ||
          this._pinned ||
          this._maybePending ||
          !options ||
          Object.getOwnPropertyDescriptor(options, "mode")?.value !==
            "snapshot" ||
          raw.getPendingTxnLength()
        )
          return raw.export(options);

        // Reentrant writes set _dirty again. Never replace the backing record
        // with an older version, even if a nested callback commits its edits.
        let cached = false;
        this._dirty = false;
        try {
          const bytes = raw.export({ mode: "snapshot" });
          if (bytes.length >= large && !this._dirty) {
            try {
              this._store(bytes);
              cached = true;
            } catch {
              // A full disk must not prevent the caller from saving. Keep
              // the doc dirty so a later park will retry or report failure.
            }
          }
          return bytes;
        } finally {
          if (!cached) this._dirty = true;
        }
      });
    }
    import(data) {
      return this._load("import", data);
    }
    importUpdateBatch(data) {
      return this._load("importUpdateBatch", data);
    }
    importBatch(data) {
      return this._load("importBatch", data);
    }
    _load(method, data) {
      this._check();
      // A large fresh contiguous input buffer can require memory.grow even
      // with many free pages. Release inactive docs before allocating it.
      if (method === "import" && data.length >= large)
        makeRoom(this, data.length);
      return this._withRaw((raw) => {
        this._dirty = true;
        try {
          const result = raw[method](data);
          if (result.pending) this._maybePending = true;
          return result;
        } catch (err) {
          this._maybePending = true;
          throw err;
        }
      });
    }
    get peerIdStr() {
      return this._withRaw((raw) => raw.peerIdStr);
    }
    get peerId() {
      return this._withRaw((raw) => raw.peerId);
    }
    unwrap() {
      this._pinned = true;
      return this._acquire();
    }
  }
  for (const method of [
    "exportPendingUpdates",
    "version",
    "oplogVersion",
    "setPeerId",
    "getPendingTxnLength",
    "frontiers",
    "oplogFrontiers",
    "opCount",
    "changeCount",
    "toJSON",
    "getCursorPos",
    "memoryStats",
    "compactChangeStore",
    "reclaimMemory",
  ]) {
    ResidentDoc.prototype[method] = function (...args) {
      return this._withRaw((raw) => raw[method](...args));
    };
  }
  return {
    LoroDoc: ResidentDoc,
    stats,
    get active() {
      return hot.size;
    },
    trim() {
      trim(null, capacity);
    },
    close() {
      if (closed) return;
      for (const d of hot)
        if (d._busy) throw new Error("Cannot close pool during a callback");
      for (const d of hot) d.free();
      closed = true;
      storage.close();
    },
  };
}
module.exports = { createDocPool };
