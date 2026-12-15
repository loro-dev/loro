import { execFileSync } from "node:child_process";
import path from "node:path";
import { describe, expect, it } from "vitest";
import {
  LoroDoc,
  getGlobalMemoryBudget,
  globalMemoryStats,
  reclaimGlobalMemory,
  setGlobalMemoryBudget,
} from "../bundler/index";

const NODE_ENTRY = path.resolve(__dirname, "../nodejs/index.js");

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

function incompressibleBytes(length: number, seedInit: number): Uint8Array {
  let seed = seedInit >>> 0;
  const out = new Uint8Array(length);
  for (let i = 0; i < length; i++) {
    seed ^= seed << 13;
    seed ^= seed >>> 17;
    seed ^= seed << 5;
    out[i] = seed & 0xff;
  }
  return out;
}

describe("end-to-end WASM memory ceilings", () => {
  it("keeps WASM linear memory and peak heap bounded across a full >=4 MiB paged snapshot lifecycle", () => {
    // Run in an isolated Node process so linear memory & peak heap start at a
    // clean baseline and mirror real production single-instance budgets.
    const script = `
      const assert = require("node:assert/strict");
      const { LoroDoc, globalMemoryStats } = require(${JSON.stringify(NODE_ENTRY)});

      function noise(length, seedInit) {
        let seed = seedInit >>> 0;
        const out = new Uint8Array(length);
        for (let i = 0; i < length; i++) {
          seed ^= seed << 13;
          seed ^= seed >>> 17;
          seed ^= seed << 5;
          out[i] = seed & 0xff;
        }
        return out;
      }

      // Build a ~5 MiB multi-container snapshot (auto-triggers >= 4 MiB paged open).
      const builder = new LoroDoc();
      builder.setPeerId("1");
      const media = builder.getMap("media");
      for (let i = 0; i < 4; i++) {
        media.set("blob_" + i, noise(1200 * 1024, 100 + i));
      }
      media.free();
      const meta = builder.getMap("meta");
      for (let i = 0; i < 400; i++) {
        meta.set("k_" + i, "entry-" + i + "-" + "x".repeat(120));
      }
      meta.free();
      const body = builder.getText("body");
      body.insert(0, "hello-world-".repeat(2000));
      body.free();
      builder.commit();
      const snap = builder.export({ mode: "snapshot" });
      assert.ok(snap.byteLength > 4 * 1024 * 1024, "snapshot must trigger >=4 MiB paged path: " + snap.byteLength);

      // Build a remote causal update on top of the snapshot.
      const vvBefore = builder.version();
      const meta2 = builder.getMap("meta");
      meta2.set("remote_update", "ok");
      meta2.free();
      builder.commit();
      const remoteUpdate = builder.export({ mode: "update", from: vvBefore });
      vvBefore.free();
      builder.free();

      // Reopen cold with NO explicit global budget configured.
      const beforeOpen = globalMemoryStats();
      const doc = LoroDoc.fromSnapshot(snap);
      doc.setPeerId("2");
      const afterOpen = globalMemoryStats();
      const openHeapDelta = afterOpen.allocatedHeapBytes - beforeOpen.allocatedHeapBytes;
      assert.ok(
        openHeapDelta < 768 * 1024,
        "paged >=4 MiB open should not materialize full snapshot into WASM heap: delta=" + openHeapDelta
      );

      // Unbudgeted cold toJSON() must stay bounded and leave low retained heap.
      const json = doc.toJSON();
      assert.equal(json.meta.k_0.startsWith("entry-0-"), true);
      assert.equal(json.media.blob_0.byteLength, 1200 * 1024);
      const afterJson = globalMemoryStats();
      const jsonRetainedDelta = afterJson.allocatedHeapBytes - afterOpen.allocatedHeapBytes;
      assert.ok(
        jsonRetainedDelta < 2 * 1024 * 1024,
        "cold toJSON() retained too much WASM heap: delta=" + jsonRetainedDelta
      );

      // Remote import + 32 local updates + update export + segmented snapshot export.
      doc.import(remoteUpdate);
      const localMap = doc.getMap("meta");
      const localBase = doc.version();
      for (let i = 0; i < 32; i++) {
        localMap.set("local_" + i, "val_" + i);
        doc.commit();
      }
      localMap.free();
      const localUpdate = doc.export({ mode: "update", from: localBase });
      localBase.free();
      assert.ok(localUpdate.byteLength > 0);
      const reExported = doc.export({ mode: "snapshot" });
      assert.ok(reExported.byteLength > 4 * 1024 * 1024);

      const finalStats = globalMemoryStats();
      assert.ok(
        finalStats.wasmLinearMemoryBytes <= 64 * 1024 * 1024,
        "WASM linear memory exceeded 64 MiB ceiling: " + finalStats.wasmLinearMemoryBytes
      );
      assert.ok(
        finalStats.allocatedHeapBytes - beforeOpen.allocatedHeapBytes < 8 * 1024 * 1024,
        "final retained WASM heap delta exceeded 8 MiB: " + (finalStats.allocatedHeapBytes - beforeOpen.allocatedHeapBytes)
      );

      // Round-trip verification on exported snapshot.
      const verify = LoroDoc.fromSnapshot(reExported);
      const vMeta = verify.getMap("meta");
      assert.equal(vMeta.get("remote_update"), "ok");
      assert.equal(vMeta.get("local_31"), "val_31");
      vMeta.free();
      verify.free();
      doc.free();
    `;

    execFileSync(process.execPath, ["--expose-gc", "-e", script], {
      stdio: "pipe",
      timeout: 30_000,
    });
  }, 35_000);

  it("keeps plain-text state and WASM heap compact across commits, snapshots, imports, and checkout", () => {
    const COMMITS = 200;
    const CHUNK = "hello-😀-".repeat(200); // ~2000 UTF-8 bytes per commit -> ~400 KiB total

    const src = new LoroDoc();
    src.setPeerId("1");
    let midFrontiers = src.oplogFrontiers();
    withHandle(src.getText("t"), (text) => {
      for (let i = 0; i < COMMITS; i++) {
        text.insert(text.length, CHUNK);
        src.commit();
        if (i === Math.floor(COMMITS / 2) - 1) {
          midFrontiers = src.oplogFrontiers();
        }
      }
    });
    const fullLen = withHandle(src.getText("t"), (t) => t.length);
    const snap = src.export({ mode: "snapshot" });

    // Remote plain-text update.
    const vvBefore = src.version();
    withHandle(src.getText("t"), (t) => t.insert(t.length, "remote-tail"));
    src.commit();
    const remoteUpdate = src.export({ mode: "update", from: vvBefore });
    vvBefore.free();
    src.free();

    const beforeHeap = globalMemoryStats().allocatedHeapBytes;
    const doc = LoroDoc.fromSnapshot(snap);
    try {
      doc.import(remoteUpdate);
      withHandle(doc.getText("t"), (text) => {
        expect(text.length).toBe(fullLen + "remote-tail".length);
        expect(text.slice(0, 8)).toBe("hello-😀");
        const cursor = text.getCursor(50);
        expect(cursor).toBeDefined();
        expect(doc.getCursorPos(cursor!)?.offset).toBe(50);
        cursor!.free();
      });

      // Plain-text checkout & return to latest must stay on Packed storage.
      doc.checkout(midFrontiers);
      expect(withHandle(doc.getText("t"), (t) => t.length)).toBe(
        Math.floor(fullLen / 2),
      );
      doc.checkoutToLatest();
      expect(withHandle(doc.getText("t"), (t) => t.length)).toBe(
        fullLen + "remote-tail".length,
      );

      const stats = doc.memoryStats();
      const heapDelta = globalMemoryStats().allocatedHeapBytes - beforeHeap;
      // Packed plain text keeps ~400 KiB text well under 1.2 MiB stateBytes.
      expect(stats.stateBytes).toBeLessThan(1_200_000);
      expect(heapDelta).toBeLessThan(4 * 1024 * 1024);
    } finally {
      doc.free();
    }
  });

  it("enforces shared block cache cap, dynamic shrink, and global heap reclamation across multiple docs", () => {
    const savedBudget = getGlobalMemoryBudget();
    const DOCS = 6;
    const MAPS = 60;
    const CAP_INITIAL = 64 * 1024;
    const CAP_SHRUNK = 16 * 1024;

    const snapshots: Uint8Array[] = [];
    for (let d = 0; d < DOCS; d++) {
      const src = new LoroDoc();
      src.setPeerId(d + 1);
      for (let i = 0; i < MAPS; i++) {
        withHandle(src.getMap(`d${d}_m${i}`), (m) => {
          m.set(
            "body",
            `doc=${d}:idx=${i}:` + String((i * 31 + d) % 97).repeat(600),
          );
          m.set("bin", incompressibleBytes(256, d * 1000 + i + 1));
        });
      }
      src.commit();
      snapshots.push(src.export({ mode: "snapshot" }));
      src.free();
    }

    const docs: LoroDoc[] = [];
    try {
      setGlobalMemoryBudget({
        maxHeapBytes: 64 * 1024 * 1024,
        maxKvBlockCacheBytes: CAP_INITIAL,
      });

      for (let d = 0; d < DOCS; d++) {
        const doc = LoroDoc.fromSnapshot(snapshots[d]);
        doc.setPeerId(1000 + d);
        docs.push(doc);
        for (let i = 0; i < MAPS; i++) {
          withHandle(doc.getMap(`d${d}_m${i}`), (m) => {
            expect((m.get("bin") as Uint8Array).byteLength).toBe(256);
            m.set("touched", i);
          });
        }
        doc.commit();
        expect(globalMemoryStats().globalBlockCacheBytes).toBeLessThanOrEqual(
          CAP_INITIAL,
        );
      }

      // Dynamic shrink evicts shared block cache immediately.
      setGlobalMemoryBudget({
        maxHeapBytes: 64 * 1024 * 1024,
        maxKvBlockCacheBytes: CAP_SHRUNK,
      });
      expect(globalMemoryStats().globalBlockCacheBytes).toBeLessThanOrEqual(
        CAP_SHRUNK,
      );

      const heapBeforeReclaim = globalMemoryStats().allocatedHeapBytes;
      const stateBeforeReclaim = docs.reduce(
        (sum, d) => sum + d.memoryStats().stateBytes,
        0,
      );
      expect(stateBeforeReclaim).toBeGreaterThan(200 * 1024);

      reclaimGlobalMemory();

      const heapAfterReclaim = globalMemoryStats().allocatedHeapBytes;
      const stateAfterReclaim = docs.reduce(
        (sum, d) => sum + d.memoryStats().stateBytes,
        0,
      );
      expect(stateAfterReclaim).toBe(0);
      expect(heapAfterReclaim).toBeLessThan(heapBeforeReclaim - 200 * 1024);

      // Rehydration preserves exact data across every doc.
      for (let d = 0; d < DOCS; d++) {
        withHandle(docs[d].getMap(`d${d}_m0`), (m) => {
          expect(m.get("touched")).toBe(0);
          expect((m.get("bin") as Uint8Array).byteLength).toBe(256);
          expect(String(m.get("body")).startsWith(`doc=${d}:idx=0:`)).toBe(true);
        });
      }
    } finally {
      for (const doc of docs) {
        doc.free();
      }
      setGlobalMemoryBudget(savedBudget);
    }
  });
});
