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

// Synchronous storage for a Node worker on POSIX. The file is private and
// unlinked on creation. Its contents are disposable, never a durable save.
class TemporaryStorage {
  constructor(dir = os.tmpdir()) {
    const p = path.join(dir, "loro-resident-" + randomUUID());
    this.fd = fs.openSync(p, "wx+", 0o600);
    try {
      fs.unlinkSync(p);
    } catch (err) {
      try {
        fs.closeSync(this.fd);
      } catch {
        // Ignore secondary close failure.
      }
      this.fd = null;
      try {
        fs.unlinkSync(p);
      } catch {
        // Ignore if file was already removed.
      }
      throw err;
    }
    files.register(this, this.fd, this);
    this._free = new Map();
    // End offset -> size class and slot in that class. Both reuse and
    // tail trimming can unlink any free block in constant time.
    this._byEnd = new Map();
    this._released = new WeakSet();
    this._end = 0;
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
    // A few reusable size classes for short notes. Large documents grow
    // in smaller steps to limit padding while keeping the number of bins bounded.
    const unit = Math.max(4096, 2 ** (Math.floor(Math.log2(size)) - 4));
    const block =
      size <= 4096
        ? 2 ** Math.ceil(Math.log2(Math.max(size, 128)))
        : Math.ceil(size / unit) * unit;
    const reuse = this._free.get(block)?.at(-1);
    if (reuse !== undefined) this._takeBlock(reuse + block);
    const off = reuse ?? this._end;
    try {
      for (let i = 0; i < size; ) {
        const n = fs.writeSync(this.fd, bytes, i, size - i, off + i);
        if (n <= 0) throw new Error("Short spill write");
        i += n;
      }
    } catch (e) {
      if (reuse !== undefined) {
        this._returnBlock(off, block);
      } else {
        try {
          fs.ftruncateSync(this.fd, this._end);
        } catch {
          // Best-effort cleanup of partial trailing write.
        }
      }
      throw e;
    }
    this._end = Math.max(this._end, off + block);
    this.stats.writes++;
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
  _trimEnd() {
    while (this._byEnd.has(this._end)) {
      this._end = this._takeBlock(this._end);
    }
    try {
      fs.ftruncateSync(this.fd, this._end);
      this.stats.fileBytes = this._end;
    } catch {
      // The logical tail can still be reused if truncation fails.
    }
  }
  release(record) {
    if (this.fd === null || !record || this._released.has(record)) return;
    this._released.add(record);
    this._returnBlock(record.off, record.block);
    if (record.off + record.block === this._end) {
      this._trimEnd();
    }
  }
  close() {
    if (this.fd === null) return;
    const fd = this.fd;
    this.fd = null;
    this._free.clear();
    this._byEnd.clear();
    files.unregister(this);
    fs.closeSync(fd);
  }
}
module.exports = { TemporaryStorage };
