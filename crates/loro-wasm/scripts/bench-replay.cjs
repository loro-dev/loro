// node bench-replay.cjs <base-nodejs> <candidate-nodejs> [peers] [commits] [samples] [chars]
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

function run(lib, samples) {
  const { early, expected, latest, data } = JSON.parse(readFileSync(0, "utf8"));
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
    const text = doc.getText("body");
    const start = cpu();
    doc.checkout(early);
    const backMs = elapsed(start);
    assert.equal(text.toString(), expected);
    const mid = cpu();
    doc.checkoutToLatest();
    const forwardMs = elapsed(mid);
    assert.equal(text.toString(), latest);
    text.free();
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
  ] = args;
  assert(
    base && candidate,
    "pass baseline and candidate Node package directories",
  );
  const baseline = require(resolve(base));
  for (const n of peers.split(",").map(Number)) {
    for (const value of [n, Number(commits), Number(samples), Number(width)]) {
      assert(Number.isSafeInteger(value) && value > 0);
    }
    assert(n >= 2 && Number(commits) > 6);
    const input = fixture(baseline, n, Number(commits), Number(width));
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
        width: Number(width),
        before,
        after,
        ratio: after.backMs / before.backMs,
      }),
    );
  }
}
