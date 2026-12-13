// node bench-replay.cjs <base-nodejs> <candidate-nodejs> [peers] [commits] [samples] [chars|map] [maps]
// A single document rotates authors on every commit to force a strict
// round-robin replay order. The two-peer sync case is in bench-adaptive.cjs.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { readFileSync } = require("node:fs");
const { resolve } = require("node:path");

function fixture(lib, peers, commits, width) {
  const doc = new lib.LoroDoc();
  const text = doc.getText("body");
  let early, expected;
  for (let i = 0; i < commits; i++) {
    doc.setPeerId((i % peers) + 1);
    text.push(String.fromCharCode(97 + (i % 26)).repeat(width));
    doc.commit();
    if (i === 5) {
      early = doc.frontiers();
      expected = text.toString();
    }
  }
  assert.equal(doc.changeCount(), commits);
  const latest = text.toString();
  const bytes = doc.export({ mode: "snapshot" });
  text.free();
  doc.free();
  return JSON.stringify({
    early,
    expected,
    latest,
    data: Buffer.from(bytes).toString("base64"),
  });
}

// Commit each key separately, then overwrite the entire map. Checking out
// the midpoint has to recover the original values from many cold blocks.
function mapFixture(lib, peers, commits, count) {
  const doc = new lib.LoroDoc();
  const maps = Array.from({ length: count }, (_, i) => doc.getMap("m" + i));
  const keys = commits / 2;
  doc.setChangeMergeInterval(0);
  let early;
  for (let i = 0; i < commits; i++) {
    doc.setPeerId((i % peers) + 1);
    const key = i % keys;
    maps[key % count].set("key" + Math.floor(key / count), i);
    doc.commit({ timestamp: i + 1 });
    if (i + 1 === keys) early = doc.frontiers();
  }
  assert.equal(doc.changeCount(), commits);
  const bytes = doc.export({ mode: "snapshot" });
  maps.forEach((map) => map.free());
  doc.free();
  return JSON.stringify({
    early,
    keys,
    count,
    expected: 0,
    latest: keys,
    data: Buffer.from(bytes).toString("base64"),
  });
}

function run(lib, samples) {
  const { early, keys, count, expected, latest, data } = JSON.parse(
    readFileSync(0, "utf8"),
  );
  const bytes = Buffer.from(data, "base64");
  const cpu =
    process.threadCpuUsage?.bind(process) ?? process.cpuUsage.bind(process);
  const elapsed = (start) => {
    const { user, system } = cpu(start);
    return (user + system) / 1000;
  };
  const back = [],
    forward = [];
  for (let i = -1; i < samples; i++) {
    const doc = lib.LoroDoc.fromSnapshot(bytes);
    const containers = keys
      ? Array.from({ length: count }, (_, k) => doc.getMap("m" + k))
      : [doc.getText("body")];
    const verify = (value) => {
      if (!keys) return assert.equal(containers[0].toString(), value);
      assert.equal(
        containers.reduce((n, map) => n + map.size, 0),
        keys,
      );
      for (let k = 0; k < keys; k++) {
        assert.equal(
          containers[k % count].get("key" + Math.floor(k / count)),
          value + k,
        );
      }
    };
    const start = cpu();
    doc.checkout(early);
    const backMs = elapsed(start);
    verify(expected);
    const mid = cpu();
    doc.checkoutToLatest();
    const forwardMs = elapsed(mid);
    verify(latest);
    containers.forEach((container) => container.free());
    doc.free();
    if (i >= 0) {
      back.push(backMs);
      forward.push(forwardMs);
    }
  }
  const median = (values) => {
    const sorted = [...values].sort((a, b) => a - b);
    const m = Math.floor(sorted.length / 2);
    return sorted.length % 2 ? sorted[m] : (sorted[m - 1] + sorted[m]) / 2;
  };
  return {
    backMs: median(back),
    forwardMs: median(forward),
    wasmBytes: lib.globalMemoryStats().wasmLinearMemoryBytes,
    back,
    forward,
  };
}

const args = process.argv.slice(2);
if (args[0] === "--measure") {
  const [, build, samples] = args;
  console.log(JSON.stringify(run(require(build), Number(samples))));
} else {
  const [
    base,
    candidate,
    peers = "2,16,20,24,32,40,64,128,200",
    commits = "24000",
    samples = "3",
    width = "1",
    maps = "1",
  ] = args;
  assert(
    base && candidate,
    "pass baseline and candidate Node package directories",
  );
  const baseline = require(resolve(base));
  const map = width === "map";
  for (const n of peers.split(",").map(Number)) {
    for (const value of [n, Number(commits), Number(samples)]) {
      assert(Number.isSafeInteger(value) && value > 0);
    }
    if (map) {
      assert(Number(commits) % 2 === 0);
      assert(
        Number.isSafeInteger(Number(maps)) &&
          Number(maps) > 0 &&
          Number(maps) <= Number(commits) / 2,
      );
    } else {
      assert(n >= 2 && Number(commits) > 6);
      assert(Number.isSafeInteger(Number(width)) && Number(width) > 0);
    }
    const input = map
      ? mapFixture(baseline, n, Number(commits), Number(maps))
      : fixture(baseline, n, Number(commits), Number(width));
    // Isolate the WASM high-water marks from fixture setup and previous cases.
    const [before, after] = [base, candidate].map((build) =>
      JSON.parse(
        execFileSync(
          process.execPath,
          [__filename, "--measure", resolve(build), samples],
          {
            input,
            encoding: "utf8",
          },
        ),
      ),
    );
    console.log(
      JSON.stringify({
        peers: n,
        commits: Number(commits),
        ...(map
          ? { keys: Number(commits) / 2, maps: Number(maps) }
          : { width: Number(width) }),
        before,
        after,
        ratio: after.backMs / before.backMs,
      }),
    );
  }
}
