"use strict";
const loro = require("../../nodejs/index.js");

function installRootMethods(Proto, { read = [], write = [] }) {
  for (const method of read) {
    Proto.prototype[method] = function (...args) {
      return this._withHandle((h) => h[method](...args));
    };
  }
  for (const method of write) {
    Proto.prototype[method] = function (...args) {
      return this._withHandle((h, doc) => {
        doc._markDirty();
        return h[method](...args);
      });
    };
  }
}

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
  function oldestMatching(exclude, predicate) {
    let oldest;
    for (const doc of hot) {
      if (doc === exclude || (oldest && doc._used >= oldest._used)) continue;
      if (predicate && !predicate(doc)) continue;
      if (doc._canPark()) oldest = doc;
    }
    return oldest;
  }

  function trim(exclude, target) {
    while (hot.size > target) {
      if (!oldestMatching(exclude)?.park()) break;
    }
  }

  function makeRoom(exclude, bytes) {
    // Prefer one comparable clean snapshot over spilling unrelated small docs.
    if (!oldestMatching(exclude, (d) => d._cleanRecordBytes() >= bytes)?.park())
      trim(exclude, 0);
  }

  function isContainer(value) {
    return value && typeof value === "object" && loro.isContainer(value);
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
      return doc._withRaw(() => {
        if (this._epoch !== doc._epoch) {
          this._handle = doc._getRootHandle(this._method, this._name);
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
  }
  class Text extends Root {}
  installRootMethods(Text, {
    write: ["insert", "delete", "insertUtf8", "deleteUtf8", "push"],
    read: [
      "toString",
      "toDelta",
      "slice",
      "sliceDelta",
      "sliceDeltaUtf8",
      "iter",
      "charAt",
      "getCursor",
      "getEditorOf",
      "convertPos",
    ],
  });
  class List extends Root {
    toArray() {
      return this._withHandle((h, doc) => {
        const values = h.toArray();
        if (values.some(isContainer)) doc._pin();
        return values;
      });
    }
  }
  installRootMethods(List, { write: ["insert", "delete"] });
  class MapRoot extends Root {
    get(k) {
      return this._withHandle((h, doc) => {
        const value = h.get(k);
        if (isContainer(value)) doc._pin();
        return value;
      });
    }
  }
  installRootMethods(MapRoot, { write: ["set", "delete"] });

  class ResidentDoc {
    constructor() {
      if (closed) throw new Error("Closed pool");
      // Live native state (`{ raw, roots }`) is grouped so parked/freed docs
      // always hold `null` rather than half-initialized fields.
      this._live = null;
      this._subs = null;
      this._busy = 0;
      this._used = 0;
      this._epoch = 0;
      this._record = null;
      this._recordSize = 0;
      this._dirty = true;
      this._writeVersion = 0;
      this._peer = undefined;
      this._freed = false;
      this._pinned = false;
      this._maybePending = false;
    }
    _markDirty() {
      this._dirty = true;
      this._writeVersion++;
    }
    _pin() {
      this._pinned = true;
    }
    _isBusy() {
      return this._busy > 0;
    }
    _cleanRecordBytes() {
      return this._dirty ? 0 : this._recordSize;
    }
    _getRootHandle(method, name) {
      const names = (this._live.roots[method] ??= new Map());
      if (!names.has(name)) names.set(name, this._live.raw[method](name));
      return names.get(name);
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
    _guardBusy(run) {
      this._busy++;
      try {
        return run();
      } finally {
        this._busy--;
      }
    }
    _withRaw(run) {
      const raw = this._acquire();
      return this._guardBusy(() => run(raw));
    }
    _acquire() {
      this._check();
      this._used = ++tick;
      if (this._live) return this._live.raw;
      // Reopening an evicted document allocates the same contiguous input
      // as an explicit import. Make room before reading a large record.
      if (this._record !== null && this._recordSize >= large)
        makeRoom(this, this._recordSize);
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
        // Clear any partially registered unsubscribe closures before freeing
        // `raw` so later teardown never invokes a closure on a freed WASM doc.
        if (this._subs) {
          for (const sub of this._subs) sub.stop = null;
        }
        raw.free();
        throw err;
      }
      this._live = { raw, roots: Object.create(null) };
      hot.add(this);
      stats.opens++;
      stats.high = Math.max(stats.high, hot.size);
      return raw;
    }
    _release() {
      if (!this._live) return;
      const { raw, roots } = this._live;
      if (this._subs)
        for (const sub of this._subs) {
          sub.stop();
          sub.stop = null;
        }
      for (const key in roots)
        for (const h of roots[key].values()) h.free();
      this._live = null;
      this._epoch++;
      raw.free();
      hot.delete(this);
    }
    _dropRecord() {
      if (this._record === null) return;
      records.unregister(this);
      storage.release(this._record);
      this._record = null;
      this._recordSize = 0;
    }
    _store(snapshot) {
      // Write a new slot before releasing the previous version. The caller
      // owns the exported array and can change it as soon as export returns.
      const next = storage.put(snapshot);
      this._dropRecord();
      this._record = next;
      this._recordSize = snapshot.length;
      records.register(this, next, this);
    }
    _isSnapshotEligible(raw) {
      return (
        !this._pinned && !raw.getPendingTxnLength() && !raw.isDetached()
      );
    }
    _canPark() {
      if (!this._live || this._busy || !this._isSnapshotEligible(this._live.raw))
        return false;
      // Normal snapshots omit updates that lack a dependency. Keep the doc
      // live until they resolve. Errors on import may also leave such updates.
      if (this._maybePending) {
        if (this._live.raw.exportPendingUpdates()) return false;
        this._maybePending = false;
      }
      return true;
    }
    park() {
      if (!this._canPark()) return false;
      // Guard `_busy` directly without calling `_acquire()` so a failed disk
      // write does not bump `_used` and promote the victim to MRU.
      const { raw } = this._live;
      return this._guardBusy(() => {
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
      const sub = { f, stop: this._live?.raw.subscribeLocalUpdates(f) ?? null };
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
    export(options) {
      return this._withRaw((raw) => {
        // At capacity, reuse a full snapshot requested by the application.
        // Only accept a plain `{ mode: "snapshot" }` object with no extra keys,
        // getters, or pending edits.
        if (
          hot.size < capacity ||
          this._busy !== 1 ||
          !this._dirty ||
          this._maybePending ||
          !this._isSnapshotEligible(raw) ||
          !options ||
          typeof options !== "object" ||
          Object.keys(options).length !== 1 ||
          Object.getOwnPropertyDescriptor(options, "mode")?.value !==
            "snapshot"
        )
          return raw.export(options);

        // Snapshot `_writeVersion` before exporting so a reentrant write
        // cannot let an older snapshot mark the doc clean.
        const versionBefore = this._writeVersion;
        const bytes = raw.export({ mode: "snapshot" });
        if (bytes.length >= large && this._writeVersion === versionBefore) {
          try {
            this._store(bytes);
            this._dirty = false;
          } catch {
            // A full disk must not prevent the caller from saving. Keep
            // the doc dirty so a later park will retry or report failure.
          }
        }
        return bytes;
      });
    }
    _load(method, data) {
      this._check();
      // A large fresh contiguous input buffer can require memory.grow even
      // with many free pages. Release inactive docs before allocating it.
      if (method === "import" && data?.length >= large)
        makeRoom(this, data.length);
      return this._withRaw((raw) => {
        this._markDirty();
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
  for (const method of ["import", "importUpdateBatch", "importBatch"]) {
    ResidentDoc.prototype[method] = function (data) {
      return this._load(method, data);
    };
  }
  for (const method of [
    "commit",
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
        if (d._isBusy()) throw new Error("Cannot close pool during a callback");
      closed = true;
      for (const d of hot) d.free();
      storage.close();
    },
  };
}
module.exports = { createDocPool };
