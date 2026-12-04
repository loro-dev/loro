import { afterEach, describe, expect, expectTypeOf, it } from "vitest";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  globalMemoryStats,
  getGlobalMemoryBudget,
  LoroDoc,
  reclaimGlobalMemory,
  setGlobalMemoryBudget,
  tryReclaimGlobalToBudget,
  type GlobalMemoryBudget,
  type GlobalMemoryStats,
  type MemoryLimitKind,
} from "../bundler/index";

function expectGlobalLimitError(
  fn: () => void,
  expectedKind: MemoryLimitKind = "GlobalBudget",
) {
  let caught: any;
  try {
    fn();
  } catch (e) {
    caught = e;
  }
  expect(caught).toBeInstanceOf(Error);
  expect(caught.name).toBe("MemoryLimitExceededError");
  expect(caught.code).toBe("MemoryLimitExceeded");
  expect(caught.kind).toBe(expectedKind);
  expect(typeof caught.usedBytes).toBe("number");
  expect(typeof caught.limitBytes).toBe("number");
  expect(caught.usedBytes).toBeGreaterThan(caught.limitBytes);
  return caught;
}

afterEach(() => {
  setGlobalMemoryBudget({});
});

describe("Global WASM MemoryBudget & GlobalMemoryStats", () => {
  it("tracks real WASM heap, linear memory pages, liveDocCount, and safe 64-bit budget values >= 4 GiB", () => {
    const budget: GlobalMemoryBudget = {
      maxHeapBytes: 3_500_000_000,
      maxWasmLinearBytes: 4 * 1024 * 1024 * 1024, // 4 GiB (> u32::MAX)
      highWatermarkBytes: 2_800_000_000,
      targetWatermarkBytes: 2_000_000_000,
      maxImportBlobBytes: 64 * 1024 * 1024,
      maxKvBlockCacheBytes: 8 * 1024 * 1024,
    };
    setGlobalMemoryBudget(budget);
    expect(getGlobalMemoryBudget()).toStrictEqual(budget);

    const before = globalMemoryStats();
    expectTypeOf(before).toEqualTypeOf<GlobalMemoryStats>();
    expect(before.allocatedHeapBytes).toBeGreaterThan(0);
    expect(before.peakAllocatedHeapBytes).toBeGreaterThanOrEqual(
      before.allocatedHeapBytes,
    );
    expect(before.wasmLinearMemoryBytes).toBeGreaterThanOrEqual(
      before.allocatedHeapBytes,
    );
    expect(before.wasmLinearMemoryBytes % 65536).toBe(0);

    const doc = new LoroDoc();
    const text = doc.getText("body");
    text.insert(0, "hello ".repeat(4000));
    doc.commit();

    const during = globalMemoryStats();
    expect(during.liveDocCount).toBeGreaterThanOrEqual(before.liveDocCount + 1);
    expect(during.allocatedHeapBytes).toBeGreaterThan(before.allocatedHeapBytes);

    text.free();
    doc.free();
    const after = globalMemoryStats();
    expect(after.liveDocCount).toBe(before.liveDocCount);
    expect(after.peakAllocatedHeapBytes).toBeGreaterThanOrEqual(
      during.allocatedHeapBytes,
    );
  });

  it("reclaims idle docs across the WASM instance and preserves JSON state", () => {
    const docs: LoroDoc[] = [];
    const expected: unknown[] = [];
    for (let i = 0; i < 6; i++) {
      const src = new LoroDoc();
      src.setPeerId(i + 1);
      for (let k = 0; k < 20; k++) {
        const m = src.getMap(`m_${k}`);
        m.set("payload", `d${i}_${k}_` + "x".repeat(512));
        m.free();
      }
      src.commit();
      const snap = src.export({ mode: "snapshot" });
      src.free();

      const d = new LoroDoc();
      d.setPeerId(100 + i);
      d.import(snap);
      for (let k = 0; k < 20; k++) {
        const m = d.getMap(`m_${k}`);
        m.set("local", k);
        m.free();
      }
      d.commit();
      expected.push(d.toJSON());
      docs.push(d);
    }

    const before = globalMemoryStats();
    // Set non-triggering watermarks first so explicit `reclaimGlobalMemory()` exercises
    // full idle-doc eviction directly.
    setGlobalMemoryBudget({
      maxHeapBytes: before.allocatedHeapBytes * 2,
      highWatermarkBytes: before.allocatedHeapBytes * 2,
      targetWatermarkBytes: Math.floor(before.allocatedHeapBytes * 0.45),
    });

    const freed = reclaimGlobalMemory();
    expect(freed).toBeGreaterThan(0);
    const after = globalMemoryStats();
    expect(after.allocatedHeapBytes).toBeLessThan(before.allocatedHeapBytes);

    for (let i = 0; i < docs.length; i++) {
      expect(docs[i].toJSON()).toStrictEqual(expected[i]);
      docs[i].free();
    }
  });

  it("rejects oversized Uint8Array before copying into WASM heap and rolls back oversized tryCommit/importBatch", () => {
    const idle = new LoroDoc();
    idle.setPeerId(1);
    const idleText = idle.getText("t");
    idleText.insert(0, "p".repeat(16 * 1024));
    idleText.free();
    idle.commit();

    const active = new LoroDoc();
    active.setPeerId(2);
    const activeRoot = active.getMap("root");
    activeRoot.set("k", "v");
    active.commit();

    let events = 0;
    const unsub = active.subscribe(() => {
      events += 1;
    });

    const pseudoRandom = (seed: number, len: number) => {
      let s = (seed + 0x9e3779b9) >>> 0;
      const chars = new Array<string>(len);
      for (let i = 0; i < len; i++) {
        s = (Math.imul(1664525, s) + 1013904223) >>> 0;
        chars[i] = String.fromCharCode(97 + ((s >>> 24) % 26));
      }
      return chars.join("");
    };

    const s1 = new LoroDoc();
    s1.setPeerId(101);
    const s1t = s1.getText("t1");
    s1t.insert(0, pseudoRandom(1, 24 * 1024));
    s1t.free();
    s1.commit();
    const u1 = s1.export({ mode: "update" });
    s1.free();

    const s2 = new LoroDoc();
    s2.setPeerId(102);
    const s2t = s2.getText("t2");
    s2t.insert(0, pseudoRandom(2, 24 * 1024));
    s2t.free();
    s2.commit();
    const u2 = s2.export({ mode: "update" });
    s2.free();

    reclaimGlobalMemory();
    const base = globalMemoryStats();
    const linearBeforeGiant = base.wasmLinearMemoryBytes;

    setGlobalMemoryBudget({
      maxHeapBytes: base.allocatedHeapBytes + 256 * 1024,
      highWatermarkBytes: base.allocatedHeapBytes + 128 * 1024,
      targetWatermarkBytes: base.allocatedHeapBytes,
    });

    // 1) Giant 8 MiB Uint8Array is rejected BEFORE allocating/growing WASM linear memory!
    const giant = new Uint8Array(8 * 1024 * 1024);
    expectGlobalLimitError(() => active.import(giant), "GlobalBudget");
    expect(globalMemoryStats().wasmLinearMemoryBytes).toBe(linearBeforeGiant);
    expect(events).toBe(0);

    // 1b) With only maxHeapBytes set and headroom between 1x and 3x of an ASCII string
    // (100 KiB ASCII with 256 KiB headroom), LoroText.insert must NOT be falsely rejected
    // by a 3x worst-case UTF-8 preflight estimate.
    const fitDoc = new LoroDoc();
    fitDoc.setPeerId(77);
    const fitText = fitDoc.getText("fit");
    fitText.insert(0, "A".repeat(100 * 1024));
    expect(fitText.length).toBe(100 * 1024);
    fitText.free();
    fitDoc.free();

    // 2) Oversized local tryCommit fails with GlobalBudget and rolls back atomically.
    const snapBefore = active.toJSON();
    const bigText = active.getText("big");
    bigText.insert(0, "Z".repeat(512 * 1024));
    bigText.free();
    expectGlobalLimitError(() => active.tryCommit(), "GlobalBudget");
    expect(active.toJSON()).toStrictEqual(snapBefore);
    expect(events).toBe(0);

    // 3) Very tight maxHeapBytes rejects each update pre-malloc in importBatch / importBatchDetailed.
    reclaimGlobalMemory();
    const tightBase = globalMemoryStats();
    setGlobalMemoryBudget({
      maxHeapBytes: tightBase.allocatedHeapBytes + 4 * 1024,
      highWatermarkBytes: tightBase.allocatedHeapBytes + 2 * 1024,
      targetWatermarkBytes: tightBase.allocatedHeapBytes,
    });
    expectGlobalLimitError(() => active.importBatch([u1, u2]), "GlobalBudget");
    expect(active.toJSON()).toStrictEqual(snapBefore);

    const perBlobRejectDetail = active.importBatchDetailed([u1, u2]);
    expect(perBlobRejectDetail.rollbackError).toBeNull();
    expect(perBlobRejectDetail.blobs[0].type).toBe("failed");
    expect(perBlobRejectDetail.blobs[1].type).toBe("failed");
    if (perBlobRejectDetail.blobs[0].type === "failed") {
      expect(perBlobRejectDetail.blobs[0].error).toContain("MemoryLimitExceeded");
    }
    expect(perBlobRejectDetail.status.success.size).toBe(0);
    expect(events).toBe(0);

    // When each blob passes individual preflight (~24 KiB each) and loading, but the resulting
    // materialized state pushes heap past maxHeapBytes, `importBatchDetailed` rolls both back.
    reclaimGlobalMemory();
    const batchBase = globalMemoryStats();
    const batchBudgetMargin =
      u1.byteLength + Math.floor(u2.byteLength * 1.1) + 4 * 1024;
    setGlobalMemoryBudget({
      maxHeapBytes: batchBase.allocatedHeapBytes + batchBudgetMargin,
      highWatermarkBytes:
        batchBase.allocatedHeapBytes + Math.floor(batchBudgetMargin * 0.75),
      targetWatermarkBytes: batchBase.allocatedHeapBytes,
    });
    const detail = active.importBatchDetailed([u1, u2]);
    expect(detail.rollbackError).toContain("MemoryLimitExceeded");
    expect(detail.rollbackError).toContain("global_budget");
    expect(detail.blobs.every((b) => b.type === "rolledBack")).toBe(true);
    expect(detail.status.success.size).toBe(0);
    expect(active.toJSON()).toStrictEqual(snapBefore);
    expect(events).toBe(0);

    // 4) Freeing idle recovers headroom and allows commits again.
    idle.free();
    setGlobalMemoryBudget({
      maxHeapBytes: batchBase.allocatedHeapBytes + 64 * 1024,
    });
    tryReclaimGlobalToBudget();
    activeRoot.set("ok", true);
    active.tryCommit();
    expect(events).toBe(1);
    expect((active.toJSON() as any).root.ok).toBe(true);

    // Tight ceiling makes tryReclaimGlobalToBudget fail cleanly.
    setGlobalMemoryBudget({ maxHeapBytes: 128 });
    expectGlobalLimitError(() => tryReclaimGlobalToBudget(), "GlobalBudget");
    unsub();
    activeRoot.free();
    active.free();
  });

  it("prevents OOM WASM trap inside a 64 MiB Durable-Object-style V8 memory cap", (ctx) => {
    // A file URL: Node rejects an absolute Windows path as a module specifier.
    const nodejsEntry = pathToFileURL(
      path.resolve(
        path.dirname(fileURLToPath(import.meta.url)),
        "../nodejs/index.js",
      ),
    ).href;
    const probe = spawnSync(
      process.execPath,
      ["--wasm-max-mem-pages=1024", "-e", ""],
      { encoding: "utf8" },
    );
    if (probe.error || String(probe.stderr).includes("bad option")) {
      ctx.skip();
    }

    const script = `
      import {
        LoroDoc,
        setGlobalMemoryBudget,
        globalMemoryStats,
      } from ${JSON.stringify(nodejsEntry)};

      // Durable Object style guard inside a 64 MiB WASM hard ceiling (1024 pages).
      setGlobalMemoryBudget({
        maxHeapBytes: 24 * 1024 * 1024,
        maxWasmLinearBytes: 48 * 1024 * 1024,
        highWatermarkBytes: 16 * 1024 * 1024,
        targetWatermarkBytes: 10 * 1024 * 1024,
        maxKvBlockCacheBytes: 2 * 1024 * 1024,
      });

      const docs = [];
      for (let i = 0; i < 20; i++) {
        const d = new LoroDoc();
        d.setPeerId(i + 1);
        for (let k = 0; k < 25; k++) {
          const m = d.getMap("m_" + k);
          m.set("v", "chunk_" + i + "_" + k + "_" + "a".repeat(2048));
          m.free();
        }
        d.tryCommit();
        docs.push(d);
      }

      // 1) Oversized 30 MiB Uint8Array import is rejected pre-malloc (0 WASM bytes copied).
      let importRejectedKind = "";
      try {
        docs[0].import(new Uint8Array(30 * 1024 * 1024));
      } catch (e) {
        importRejectedKind = String(e.name) + ":" + String(e.kind);
      }

      // 2) Catastrophic 26 MiB JS string LoroText.insert is rejected pre-malloc before hitting 64 MiB V8 OOM trap.
      let hugeStringRejectedKind = "";
      const hugeText = docs[0].getText("catastrophic");
      try {
        hugeText.insert(0, "X".repeat(26 * 1024 * 1024));
      } catch (e) {
        hugeStringRejectedKind = String(e.name) + ":" + String(e.kind);
      }
      hugeText.free();

      // 3) Moderate 14 MiB edit grows past maxHeapBytes (24 MiB) / maxWasmLinearBytes (48 MiB) on tryCommit(),
      //    throws GlobalBudget, and rolls back atomically WITHOUT trapping V8's 64 MiB limit.
      let commitRejectedKind = "";
      const overText = docs[0].getText("overflow");
      overText.insert(0, "Y".repeat(14 * 1024 * 1024));
      overText.free();
      try {
        docs[0].tryCommit();
      } catch (e) {
        commitRejectedKind = String(e.name) + ":" + String(e.kind);
      }

      // 4) Isolate is NOT trapped and docs[0] rolled back cleanly; existing docs stay usable
      //    within existing freed dlmalloc pages (without growing linear memory toward 64 MiB).
      const rolledBack = (docs[0].toJSON()).overflow === undefined;
      const lastMap = docs[docs.length - 1].getMap("m_0");
      lastMap.set("alive", true);
      lastMap.free();
      docs[docs.length - 1].tryCommit();
      const aliveVal = (docs[docs.length - 1].toJSON()).m_0.alive;
      const stats = globalMemoryStats();
      console.log("RESULT:" + JSON.stringify({
        importRejectedKind,
        hugeStringRejectedKind,
        commitRejectedKind,
        rolledBack,
        aliveVal,
        liveDocCount: stats.liveDocCount,
        wasmLinearMemoryBytes: stats.wasmLinearMemoryBytes,
        allocatedHeapBytes: stats.allocatedHeapBytes,
      }));
    `;

    const res = spawnSync(
      process.execPath,
      ["--wasm-max-mem-pages=1024", "--input-type=module", "-e", script],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    if (res.error) {
      throw res.error;
    }
    expect(res.status, `stderr: ${res.stderr}\nstdout: ${res.stdout}`).toBe(0);
    const line = res.stdout
      .split("\n")
      .find((l) => l.startsWith("RESULT:"));
    expect(line).toBeDefined();
    const parsed = JSON.parse(line!.slice("RESULT:".length));
    expect(parsed.importRejectedKind).toBe(
      "MemoryLimitExceededError:GlobalBudget",
    );
    expect(parsed.hugeStringRejectedKind).toBe(
      "MemoryLimitExceededError:GlobalBudget",
    );
    expect(parsed.commitRejectedKind).toBe(
      "MemoryLimitExceededError:GlobalBudget",
    );
    expect(parsed.rolledBack).toBe(true);
    expect(parsed.aliveVal).toBe(true);
    expect(parsed.liveDocCount).toBe(20);
    expect(parsed.wasmLinearMemoryBytes).toBeLessThan(64 * 1024 * 1024);
    expect(parsed.allocatedHeapBytes).toBeLessThan(24 * 1024 * 1024);
  }, 60_000);
});

it("does not repeatedly demote idle state after WASM pages stay high but heap is free", () => {
  const transient = new LoroDoc();
  const transientText = transient.getText("large");
  transientText.insert(0, "x".repeat(8 * 1024 * 1024));
  transient.commit();
  transientText.free();
  transient.free();
  const stats = globalMemoryStats();
  const linearLimit = Math.ceil(stats.wasmLinearMemoryBytes * 1.1);
  expect(stats.allocatedHeapBytes).toBeLessThan(linearLimit * 0.7);
  setGlobalMemoryBudget({ maxWasmLinearBytes: linearLimit });
  const idle = new LoroDoc();
  for (let i = 0; i < 16; i++) {
    const item = idle.getMap(`idle-${i}`);
    item.set("v", i);
    item.free();
  }
  idle.commit();
  const before = idle.memoryStats().stateBytes;
  const active = new LoroDoc();
  const map = active.getMap("active");
  for (let i = 0; i < 20; i++) {
    map.set("v", i);
    active.tryCommit();
  }
  expect(idle.memoryStats().stateBytes).toBe(before);
  const last = idle.getMap("idle-15");
  expect(last.get("v")).toBe(15);
  last.free();
  map.free();
  active.free();
  idle.free();
});

it("tryReclaimGlobalToBudget accepts grown pages once the heap fits, and reports the pages", () => {
  const transient = new LoroDoc();
  const transientText = transient.getText("large");
  transientText.insert(0, "x".repeat(8 * 1024 * 1024));
  transient.commit();
  transientText.free();
  transient.free();
  const stats = globalMemoryStats();
  // Below the pages already allocated, but with room for the live heap.
  const linearLimit = stats.wasmLinearMemoryBytes - 65536;
  expect(stats.allocatedHeapBytes).toBeLessThan(linearLimit * 0.7);
  setGlobalMemoryBudget({ maxWasmLinearBytes: linearLimit });
  try {
    expect(globalMemoryStats().wasmLinearMemoryExceeded).toBe(true);
    // Used to throw forever once the pages grew, while tryCommit succeeded.
    const after = tryReclaimGlobalToBudget();
    expect(after.wasmLinearMemoryExceeded).toBe(true);
    const doc = new LoroDoc();
    doc.getMap("m").set("v", 1);
    doc.tryCommit();
    doc.free();
  } finally {
    setGlobalMemoryBudget({});
  }
  expect(globalMemoryStats().wasmLinearMemoryExceeded).toBe(false);
});

it("read-only toJSON fallback on large plain arrays does not blow WASM linear memory budget for subsequent tryCommit", () => {
  const testDir = path.dirname(fileURLToPath(import.meta.url));
  const nodejsEntry = pathToFileURL(
    path.resolve(testDir, "../nodejs/index.js"),
  ).href;

  const script = `
    import {
      LoroDoc,
      setGlobalMemoryBudget,
      globalMemoryStats,
    } from ${JSON.stringify(nodejsEntry)};

    const doc = new LoroDoc();
    const map = doc.getMap("m");
    const arr = Array.from({ length: 10000 }, (_, i) => i);
    for (let i = 0; i < 30; i++) {
      map.set("a" + i, arr);
    }
    // Put Binary in a root that sorts AFTER "m" to also exercise mid-stream budget bailout.
    doc.getMap("zzz").set("bin", new Uint8Array([1, 2, 3]));
    doc.commit();

    const before = globalMemoryStats();
    // Tight 2 MiB headroom over the document's live linear memory.
    const limit = before.wasmLinearMemoryBytes + 2 * 1024 * 1024;
    setGlobalMemoryBudget({ maxWasmLinearBytes: limit });

    const docJson = doc.toJSON();
    const mapJson = map.toJSON();
    const afterJson = globalMemoryStats();

    map.set("post", 33);
    doc.tryCommit();
    const afterCommit = globalMemoryStats();

    console.log("RESULT:" + JSON.stringify({
      beforeLinear: before.wasmLinearMemoryBytes,
      afterJsonLinear: afterJson.wasmLinearMemoryBytes,
      afterCommitLinear: afterCommit.wasmLinearMemoryBytes,
      limit,
      exceededAfterJson: afterJson.wasmLinearMemoryExceeded,
      docLen0: docJson.m.a0.length,
      mapLen0: mapJson.a0.length,
      post: map.get("post"),
    }));
  `;

  const res = spawnSync(
    process.execPath,
    ["--input-type=module", "-e", script],
    { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  );
  if (res.error) {
    throw res.error;
  }
  expect(res.status, `stderr: ${res.stderr}\nstdout: ${res.stdout}`).toBe(0);
  const line = res.stdout.split("\n").find((l) => l.startsWith("RESULT:"));
  expect(line).toBeDefined();
  const parsed = JSON.parse(line!.slice("RESULT:".length));
  expect(parsed.docLen0).toBe(10000);
  expect(parsed.mapLen0).toBe(10000);
  expect(parsed.post).toBe(33);
  expect(parsed.exceededAfterJson).toBe(false);
  expect(parsed.afterJsonLinear).toBeLessThanOrEqual(parsed.limit);
});

it("read-only toJSON on heavily escaped long strings and mixed object+scalar arrays stays within WASM linear memory budget", () => {
  const testDir = path.dirname(fileURLToPath(import.meta.url));
  const nodejsEntry = pathToFileURL(
    path.resolve(testDir, "../nodejs/index.js"),
  ).href;

  for (const mode of [
    "escaped_nulls",
    "mixed_array",
    "long_map_keys",
    "root_map_long_keys",
    "root_map_long_keys_binary",
    "nested_long_keys",
    "wide_nested_arrays",
    "wide_nested_map",
    "deep_wide_map",
  ] as const) {
    const script = `
      import {
        LoroDoc,
        setGlobalMemoryBudget,
        globalMemoryStats,
      } from ${JSON.stringify(nodejsEntry)};

      const doc = new LoroDoc();
      const map = doc.getMap("m");
      const mode = ${JSON.stringify(mode)};
      if (mode === "escaped_nulls") {
        // 2 MiB of NUL bytes expands to ~12 MiB of \\u0000 escapes in JSON.
        map.set("a_nul", "\\0".repeat(2 * 1024 * 1024));
      } else if (mode === "mixed_array") {
        // Leading object followed by 65,000 numbers must not push the entire tail onto the task stack.
        const mixed = [{}];
        for (let i = 0; i < 65000; i++) mixed.push(i);
        map.set("mixed", mixed);
      } else if (mode === "long_map_keys") {
        // 2,000 keys of ~4 KiB each (~8 MiB total) must not be bulk-cloned onto the fast-path stack or KeyCache.
        const pad = "k".repeat(4080);
        const obj = {};
        for (let i = 0; i < 2000; i++) obj[pad + i] = i;
        map.set("longKeys", obj);
      } else if (mode === "root_map_long_keys" || mode === "root_map_long_keys_binary") {
        // 4,500 keys of ~4 KiB each (~18 MiB total) written directly to a root LoroMap container must
        // share InternalString keys in both doc.toJSON() and independent map.toJSON() without duplicating ~18 MiB.
        if (mode === "root_map_long_keys_binary") {
          map.set("a_bin", new Uint8Array([1, 2, 3]));
        }
        const pad = "k".repeat(4080);
        for (let i = 0; i < 4500; i++) map.set(pad + i, i);
      } else if (mode === "nested_long_keys") {
        // 25 nested maps each with 100 x 4 KiB keys (~10 MiB total) must accumulate stacked key bytes against budget.
        const pad = "k".repeat(4080);
        let cur = { leaf: 1 };
        for (let d = 0; d < 25; d++) {
          const next = { a_child: cur };
          for (let i = 0; i < 100; i++) next[pad + d + "_" + i] = i;
          cur = next;
        }
        map.set("deepLong", cur);
      } else if (mode === "wide_nested_arrays") {
        // Early Binary forces fallback; 50,000 nested [1] arrays must iterate with O(depth) cursor stack.
        map.set("a_bin", new Uint8Array([1, 2, 3]));
        const wide = [];
        for (let i = 0; i < 50000; i++) wide.push([1]);
        map.set("wide", wide);
      } else if (mode === "wide_nested_map") {
        // Early Binary forces fallback; 20,000 nested { k: [1] } entries must iterate with O(depth) cursor stack.
        map.set("a_bin", new Uint8Array([1, 2, 3]));
        const wideMap = {};
        for (let i = 0; i < 20000; i++) wideMap["k" + i] = [1];
        map.set("wideMap", wideMap);
      } else {
        // Early Binary forces fallback; 22 levels of 65-wide maps + 40,000-entry leaf map
        // must iterate in O(N) time with O(depth) stack and zero recursion.
        map.set("a_bin", new Uint8Array([1, 2, 3]));
        const leaf = {};
        for (let i = 0; i < 40000; i++) leaf["k" + i] = [1];
        let cur = leaf;
        for (let d = 0; d < 22; d++) {
          const next = {};
          for (let i = 0; i < 65; i++) next["p" + i] = [1];
          next["child"] = cur;
          cur = next;
        }
        map.set("deepWide", cur);
      }
      doc.commit();

      const before = globalMemoryStats();
      const limit = before.wasmLinearMemoryBytes + 4 * 1024 * 1024;
      setGlobalMemoryBudget({ maxWasmLinearBytes: limit });

      const docJson = doc.toJSON();
      const mapJson = map.toJSON();
      const afterJson = globalMemoryStats();

      map.set("post", 33);
      doc.tryCommit();

      let ok = false;
      if (mode === "escaped_nulls") {
        ok = docJson.m.a_nul.length === 2 * 1024 * 1024 && mapJson.a_nul.length === 2 * 1024 * 1024;
      } else if (mode === "mixed_array") {
        ok = docJson.m.mixed.length === 65001 && mapJson.mixed.length === 65001 && docJson.m.mixed[65000] === 64999;
      } else if (mode === "long_map_keys") {
        ok = Object.keys(docJson.m.longKeys).length === 2000 && Object.keys(mapJson.longKeys).length === 2000;
      } else if (mode === "root_map_long_keys") {
        ok = Object.keys(docJson.m).length === 4500 && Object.keys(mapJson).length === 4500;
      } else if (mode === "root_map_long_keys_binary") {
        ok = Object.keys(docJson.m).length === 4501 && Object.keys(mapJson).length === 4501 && mapJson.a_bin instanceof Uint8Array;
      } else if (mode === "nested_long_keys") {
        let n = docJson.m.deepLong;
        for (let d = 0; d < 25; d++) n = n.a_child;
        ok = n.leaf === 1 && Object.keys(mapJson.deepLong).length === 101;
      } else if (mode === "wide_nested_arrays") {
        ok = docJson.m.wide.length === 50000 && docJson.m.wide[49999][0] === 1 && mapJson.wide.length === 50000;
      } else if (mode === "wide_nested_map") {
        ok = Object.keys(docJson.m.wideMap).length === 20000 && docJson.m.wideMap.k19999[0] === 1;
      } else {
        let n = docJson.m.deepWide;
        for (let d = 0; d < 22; d++) n = n.child;
        ok = Object.keys(n).length === 40000 && n.k39999[0] === 1;
      }

      console.log("RESULT:" + JSON.stringify({
        beforeLinear: before.wasmLinearMemoryBytes,
        afterJsonLinear: afterJson.wasmLinearMemoryBytes,
        limit,
        exceededAfterJson: afterJson.wasmLinearMemoryExceeded,
        ok,
        post: map.get("post"),
      }));
    `;

    const res = spawnSync(
      process.execPath,
      ["--input-type=module", "-e", script],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    if (res.error) {
      throw res.error;
    }
    expect(res.status, `${mode}: stderr: ${res.stderr}\nstdout: ${res.stdout}`).toBe(0);
    const line = res.stdout.split("\n").find((l) => l.startsWith("RESULT:"));
    expect(line, mode).toBeDefined();
    const parsed = JSON.parse(line!.slice("RESULT:".length));
    expect(parsed.ok, mode).toBe(true);
    expect(parsed.post, mode).toBe(33);
    expect(parsed.exceededAfterJson, mode).toBe(false);
    expect(parsed.afterJsonLinear, mode).toBeLessThanOrEqual(parsed.limit);
  }
});

it("read-only doc.toJSON on cold snapshot loaded in a fresh process stays within 64 MiB WASM linear memory budget", () => {
  const testDir = path.dirname(fileURLToPath(import.meta.url));
  const nodejsEntry = pathToFileURL(
    path.resolve(testDir, "../nodejs/index.js"),
  ).href;

  // Build snapshots in one process and load them cold in fresh processes so
  // cold Maps (4,500 x ~4 KiB keys) and 1,200,000 numbers are streamed directly
  // from ColdPostcard bytes without materializing BTreeMap/FxHashMap/Vec<LoroValue>.
  const buildScript = `
    import fs from "node:fs";
    import os from "node:os";
    import path from "node:path";
    import { LoroDoc } from ${JSON.stringify(nodejsEntry)};

    const pad = "k".repeat(4080);

    // Snapshot A: separate root Map (4500x4KiB keys) + root LoroList (1.2M numbers)
    const docA = new LoroDoc();
    const rootA = docA.getMap("root");
    for (let i = 0; i < 4500; i++) rootA.set(pad + i, i);
    const numsA = docA.getList("nums");
    for (let i = 0; i < 1200000; i++) numsA.push(i);
    docA.commit();
    const snapA = path.join(os.tmpdir(), "loro-cold-tojson-a-" + process.pid + "-" + Date.now() + ".bin");
    fs.writeFileSync(snapA, docA.export({ mode: "snapshot" }));

    // Snapshot B: same root Map holding both 4500x4KiB keys and a 1.2M plain number array
    const docB = new LoroDoc();
    const rootB = docB.getMap("root");
    for (let i = 0; i < 4500; i++) rootB.set(pad + i, i);
    const arrB = new Array(1200000);
    for (let i = 0; i < 1200000; i++) arrB[i] = i;
    rootB.set("nums", arrB);
    docB.commit();
    const snapB = path.join(os.tmpdir(), "loro-cold-tojson-b-" + process.pid + "-" + Date.now() + ".bin");
    fs.writeFileSync(snapB, docB.export({ mode: "snapshot" }));

    console.log("SNAPS:" + JSON.stringify({ snapA, snapB }));
  `;
  const buildRes = spawnSync(
    process.execPath,
    ["--input-type=module", "-e", buildScript],
    { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  );
  if (buildRes.error) {
    throw buildRes.error;
  }
  expect(buildRes.status, `build stderr: ${buildRes.stderr}`).toBe(0);
  const snapLine = buildRes.stdout.split("\n").find((l) => l.startsWith("SNAPS:"));
  expect(snapLine).toBeDefined();
  const { snapA, snapB } = JSON.parse(snapLine!.slice("SNAPS:".length).trim());

  const runRead = (snapPath: string, preGrowChunks: number, sameRoot: boolean) => {
    const readScript = `
      import fs from "node:fs";
      import {
        LoroDoc,
        setGlobalMemoryBudget,
        globalMemoryStats,
      } from ${JSON.stringify(nodejsEntry)};

      const snapPath = ${JSON.stringify(snapPath)};
      const snap = new Uint8Array(fs.readFileSync(snapPath));
      if (${preGrowChunks} > 0) {
        const p = new LoroDoc();
        const m = p.getMap("p");
        for (let i = 0; i < ${preGrowChunks}; i++) {
          m.set("k" + i, String(i).padStart(65536, "x"));
        }
        p.commit();
        m.free();
        p.free();
      }
      const doc = new LoroDoc();
      doc.import(snap);
      const before = globalMemoryStats();
      const limit = 64 * 1024 * 1024;
      setGlobalMemoryBudget({ maxWasmLinearBytes: limit });

      const json = doc.toJSON();
      const afterJson = globalMemoryStats();

      doc.getMap("other").set("v", 33);
      doc.tryCommit();

      const nums = ${sameRoot ? "json.root.nums" : "json.nums"};
      console.log("RESULT:" + JSON.stringify({
        beforeLinear: before.wasmLinearMemoryBytes,
        afterJsonLinear: afterJson.wasmLinearMemoryBytes,
        limit,
        exceededAfterJson: afterJson.wasmLinearMemoryExceeded,
        rootKeys: Object.keys(json.root).length,
        numsLen: nums.length,
        lastNum: nums[1199999],
        otherV: doc.getMap("other").get("v"),
      }));
    `;
    const readRes = spawnSync(
      process.execPath,
      ["--input-type=module", "-e", readScript],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    if (readRes.error) {
      throw readRes.error;
    }
    expect(readRes.status, `read stderr: ${readRes.stderr}\nstdout: ${readRes.stdout}`).toBe(0);
    const line = readRes.stdout.split("\n").find((l) => l.startsWith("RESULT:"));
    expect(line).toBeDefined();
    return JSON.parse(line!.slice("RESULT:".length));
  };

  try {
    const aFresh = runRead(snapA, 0, false);
    expect(aFresh.rootKeys).toBe(4500);
    expect(aFresh.numsLen).toBe(1200000);
    expect(aFresh.lastNum).toBe(1199999);
    expect(aFresh.otherV).toBe(33);
    expect(aFresh.exceededAfterJson).toBe(false);
    expect(aFresh.afterJsonLinear).toBeLessThanOrEqual(aFresh.limit);

    const bFresh = runRead(snapB, 0, true);
    expect(bFresh.rootKeys).toBe(4501);
    expect(bFresh.numsLen).toBe(1200000);
    expect(bFresh.lastNum).toBe(1199999);
    expect(bFresh.otherV).toBe(33);
    expect(bFresh.exceededAfterJson).toBe(false);
    expect(bFresh.afterJsonLinear).toBeLessThanOrEqual(bFresh.limit);

    const aNearLimit = runRead(snapA, 950, false);
    expect(aNearLimit.beforeLinear).toBeGreaterThanOrEqual(58 * 1024 * 1024);
    expect(aNearLimit.beforeLinear).toBeLessThanOrEqual(aNearLimit.limit);
    expect(aNearLimit.afterJsonLinear).toBe(aNearLimit.beforeLinear);
    expect(aNearLimit.exceededAfterJson).toBe(false);
    expect(aNearLimit.otherV).toBe(33);
  } finally {
    try { fs.unlinkSync(snapA); } catch {}
    try { fs.unlinkSync(snapB); } catch {}
  }
});
