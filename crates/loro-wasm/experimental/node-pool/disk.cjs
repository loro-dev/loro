"use strict";
const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const { randomUUID } = require("node:crypto");

// Users should close the pool deterministically. Also release the OS handle
// if a worker abandons an entire pool without calling close().
const files = new FinalizationRegistry((fd) => {
  try {
    fs.closeSync(fd);
  } catch {
    // A finalizer cannot report a failed close to the original caller.
  }
});

function openUnlinkedTempFd(dir) {
  const p = path.join(dir, "loro-resident-" + randomUUID());
  const fd = fs.openSync(p, "wx+", 0o600);
  try {
    fs.unlinkSync(p);
    return fd;
  } catch (err) {
    try {
      fs.closeSync(fd);
    } catch {
      // Ignore secondary close failure.
    }
    try {
      fs.unlinkSync(p);
    } catch {
      // Ignore if file was already removed.
    }
    throw err;
  }
}

// Pure-data dual-indexed free-block allocator:
// - `_free`: size class -> stack of free start offsets (O(1) reuse)
// - `_byEnd`: block end offset -> { block, index } (O(1) unlink and tail trimming)
class FreeBlockIndex {
  constructor() {
    this._free = new Map();
    this._byEnd = new Map();
    this._end = 0;
  }

  get end() {
    return this._end;
  }

  alloc(size) {
    // A few reusable size classes for short notes. Large documents grow
    // in smaller steps to limit padding while keeping the number of bins bounded.
    const unit = Math.max(4096, 2 ** (Math.floor(Math.log2(size)) - 4));
    const block =
      size <= 4096
        ? 2 ** Math.ceil(Math.log2(Math.max(size, 128)))
        : Math.ceil(size / unit) * unit;
    const reuse = this._free.get(block)?.at(-1);
    if (reuse !== undefined) {
      this._takeBlock(reuse + block);
      return { off: reuse, block, reused: true };
    }
    const off = this._end;
    this._end = off + block;
    return { off, block, reused: false };
  }

  free(off, block) {
    this._returnBlock(off, block);
  }

  trimTail() {
    const before = this._end;
    while (this._byEnd.has(this._end)) {
      this._end = this._takeBlock(this._end);
    }
    return this._end !== before;
  }

  clear() {
    this._free.clear();
    this._byEnd.clear();
    this._end = 0;
  }

  _returnBlock(off, block) {
    let list = this._free.get(block);
    if (!list) this._free.set(block, (list = []));
    this._byEnd.set(off + block, { block, index: list.length });
    list.push(off);
  }

  _takeBlock(end) {
    const { block, index } = this._byEnd.get(end);
    const list = this._free.get(block);
    const last = list.pop();
    if (index < list.length) {
      list[index] = last;
      this._byEnd.get(last + block).index = index;
    }
    if (list.length === 0) this._free.delete(block);
    this._byEnd.delete(end);
    return end - block;
  }
}

// Synchronous storage for a Node worker on POSIX. The file is private and
// unlinked on creation. Its contents are disposable, never a durable save.
class TemporaryStorage {
  constructor(dir = os.tmpdir()) {
    this.fd = openUnlinkedTempFd(dir);
    files.register(this, this.fd, this);
    this._index = new FreeBlockIndex();
    this._released = new WeakSet();
    this.stats = {
      fileBytes: 0,
      writtenBytes: 0,
      readBytes: 0,
      writes: 0,
      reads: 0,
    };
  }
  put(bytes) {
    if (this.fd === null) throw new Error("Closed storage");
    const size = bytes.length;
    const { off, block } = this._index.alloc(size);
    try {
      for (let i = 0; i < size; ) {
        const n = fs.writeSync(this.fd, bytes, i, size - i, off + i);
        if (n <= 0) throw new Error("Short spill write");
        i += n;
      }
    } catch (e) {
      this._index.free(off, block);
      this._trimEnd();
      throw e;
    }
    this.stats.writes++;
    // `writeSync` extends the OS file only up to `off + size` (whereas
    // `ftruncateSync` in `_trimEnd` sets the OS file length to `_index.end`).
    this.stats.fileBytes = Math.max(this.stats.fileBytes, off + size);
    this.stats.writtenBytes += size;
    return { off, size, block };
  }
  get(record) {
    if (this.fd === null) throw new Error("Closed storage");
    if (this._released.has(record)) throw new Error("Released storage record");
    const { off, size } = record;
    const bytes = new Uint8Array(size);
    for (let i = 0; i < size; ) {
      const n = fs.readSync(this.fd, bytes, i, size - i, off + i);
      if (n <= 0) throw new Error("Short spill read");
      i += n;
    }
    this.stats.reads++;
    this.stats.readBytes += size;
    return bytes;
  }
  _trimEnd() {
    if (!this._index.trimTail()) return;
    try {
      fs.ftruncateSync(this.fd, this._index.end);
      this.stats.fileBytes = this._index.end;
    } catch {
      // The logical tail can still be reused if truncation fails.
    }
  }
  release(record) {
    if (this.fd === null || !record || this._released.has(record)) return;
    this._released.add(record);
    this._index.free(record.off, record.block);
    this._trimEnd();
  }
  close() {
    if (this.fd === null) return;
    const fd = this.fd;
    this.fd = null;
    this._index.clear();
    files.unregister(this);
    fs.closeSync(fd);
  }
}
module.exports = { FreeBlockIndex, TemporaryStorage };
