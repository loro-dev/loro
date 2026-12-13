// node --expose-gc bench-adaptive.cjs <baseline nodejs> <candidate nodejs> [samples]
// Use identical input bytes, alternate order and warm each binding separately.
// Linear memory is cumulative per module. JS memory is shared by both modules.
const assert = require("node:assert/strict");
const { resolve } = require("node:path");
const { realpathSync } = require("node:fs");
const args = process.argv.slice(2);
assert(args.length >= 2);
const builds = args.slice(0, 2).map((p) => require(realpathSync(resolve(p))));
assert.notEqual(
  builds[0].LoroDoc,
  builds[1].LoroDoc,
  "use two separate builds",
);
const samples = Number(args[2] ?? 9);
assert(Number.isSafeInteger(samples) && samples > 0);
const cpu =
  process.threadCpuUsage?.bind(process) ?? process.cpuUsage.bind(process);
function median(a) {
  const sorted = [...a].sort((x, y) => x - y);
  const mid = Math.floor(a.length / 2);
  return a.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function measure(name, iterations, workers) {
  const timings = [[], []];
  for (let j = -2; j < samples; j++) {
    for (const k of j % 2 ? [0, 1] : [1, 0]) {
      const run = workers[k];
      global.gc?.();
      const start = cpu();
      for (let i = 0; i < iterations; i++) run(i);
      const { user, system } = cpu(start);
      if (j >= 0) timings[k].push((user + system) / iterations);
    }
  }
  const [base, candidate] = timings;
  const ratios = candidate.map((t, i) => t / base[i]);
  console.log(
    JSON.stringify({
      name,
      iterations,
      medianUs: timings.map(median),
      pairedRatio: median(ratios),
      samplesUs: timings,
      wasmHighWaterBytes: builds.map(
        (lib) => lib.globalMemoryStats().wasmLinearMemoryBytes,
      ),
    }),
  );
}

function fixture(rows, length) {
  const { LoroDoc, LoroMap } = builds[0];
  const doc = new LoroDoc();
  doc.setPeerId(1);
  const list = doc.getList("rows");
  let seed = 42;
  for (let i = 0; i < rows; i++) {
    const detached = new LoroMap();
    const row = list.pushContainer(detached);
    detached.free();
    let value = "";
    for (let j = 0; j < length; j++) {
      seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
      value += String.fromCharCode(32 + (seed >>> 26));
    }
    row.set("message", value);
    row.set("id", i);
    row.free();
  }
  const bytes = doc.export({ mode: "snapshot" });
  list.free();
  doc.free();
  return bytes;
}

for (const [label, count, length, n] of [
  ["small", 8, 32, 500],
  ["medium", 512, 256, 50],
  ["large", 2048, 1280, 8],
]) {
  const bytes = fixture(count, length);
  if (label === "large") assert(bytes.length >= 4 * 1024 * 1024);
  const open = builds.map(
    ({ LoroDoc }) =>
      () =>
        LoroDoc.fromSnapshot(bytes),
  );
  measure(
    label + "/open",
    n,
    open.map((load) => () => load().free()),
  );
  measure(
    label + "/open+first-read",
    n,
    open.map((load) => () => {
      const doc = load();
      assert.equal(doc.toJSON().rows.length, count);
      doc.free();
    }),
  );
  const views = open.map((load) => {
    const doc = load();
    doc.setPeerId(2);
    const list = doc.getList("rows");
    return { doc, list, row: list.get(0) };
  });
  function bench(task, repetitions, run) {
    measure(
      label + "/" + task,
      repetitions,
      views.map((view) => (i) => run(view, i)),
    );
  }
  bench("small-child", 1000, ({ row }) => assert.equal(row.toJSON().id, 0));
  bench("edit+read", n, ({ doc, row }, i) => {
    row.set("id", i);
    doc.commit();
    const rows = doc.toJSON().rows;
    assert.equal(rows[0].id, i);
    assert.equal(rows[count - 1].id, count - 1);
    rows[count - 1].id = -1;
  });
  bench("list", n, ({ list }) => assert.equal(list.toJSON().length, count));
  bench("export", n, ({ doc }) =>
    assert(doc.export({ mode: "snapshot" }).length),
  );
  bench("edit+export", n, ({ doc, row }, i) => {
    row.set("id", i);
    doc.commit();
    assert(doc.export({ mode: "snapshot" }).length);
  });
  for (const { row, list, doc } of views) {
    row.free();
    list.free();
    doc.free();
  }
}

// Exchange concurrent edits on every round so causal traversal alternates
// peers. Reopen for every sample: a second checkout may have warm history.
function interleavedHistory(rounds) {
  const { LoroDoc } = builds[0];
  const a = new LoroDoc();
  const b = new LoroDoc();
  a.setPeerId(1);
  b.setPeerId(2);
  const left = a.getText("body");
  const right = b.getText("body");
  let early, expected;
  for (let i = 0; i < rounds; i++) {
    const from = a.version();
    left.push("a");
    right.push("b");
    a.commit();
    b.commit();
    const x = a.export({ mode: "update", from });
    const y = b.export({ mode: "update", from });
    from.free();
    a.import(y);
    b.import(x);
    if (i === 2) {
      early = a.frontiers();
      expected = left.toString();
    }
  }
  assert.equal(left.toString(), right.toString());
  const bytes = a.export({ mode: "snapshot" });
  left.free();
  right.free();
  a.free();
  b.free();
  return { bytes, early, expected };
}

const history = interleavedHistory(1000);
measure(
  "two-peers/open+checkout",
  1,
  builds.map(({ LoroDoc }) => () => {
    const doc = LoroDoc.fromSnapshot(history.bytes);
    doc.checkout(history.early);
    assert.equal(doc.toJSON().body, history.expected);
    doc.free();
  }),
);
