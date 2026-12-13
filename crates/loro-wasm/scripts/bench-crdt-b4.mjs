// Diagnostic only. Run the upstream factory separately for benchmark scores.
// node --expose-gc bench-crdt-b4.mjs <b4-editing-trace.js> [nodejs dir] [rounds]
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const [trace, entry, rounds = "7"] = process.argv.slice(2);
assert(trace && Number.isSafeInteger(+rounds) && +rounds > 0);
const { edits, finalText } = await import(pathToFileURL(resolve(trace)).href);
const { LoroDoc } = createRequire(import.meta.url)(entry ? resolve(entry) : "../nodejs");
const peer = "97531";
const tailOps = 1000;
const split = [{ peer, counter: edits.length - tailOps - 1 }];

// Only valid for initializing a NEW document from this single-ASCII-edit
// trace. Keep a gap at the cursor, then insert the resulting text once.
function initialText() {
  const data = new Uint8Array(edits.length);
  let left = 0, right = data.length;
  for (let i = 0; i < edits.length; i++) {
    const edit = edits[i];
    const pos = edit[0], del = edit[1];
    const move = pos - left;
    if (!Number.isSafeInteger(pos) || pos < 0 || right + move + del > data.length) {
      throw Error("Invalid position");
    }
    // Backspace just grows the gap one byte to the left.
    if (move === -1 && del === 1 && edit.length === 2) {
      left--;
      continue;
    }
    if (move < 0) data.copyWithin(right + move, pos, left);
    if (move > 0) data.copyWithin(left, right, right + move);
    right += move + del;
    left = pos;
    if (del === 0) {
      const str = edit[2];
      if (str?.length !== 1 || str.charCodeAt(0) >= 128) throw Error("Expected an ASCII character");
      data[left++] = str.charCodeAt(0);
    } else if (del !== 1 || edit.length !== 2) {
      throw Error("Expected one deletion");
    }
  }
  data.copyWithin(left, right);
  return Buffer.from(data.buffer, 0, left + data.length - right).toString("ascii");
}

// Prepare reusable inputs from a real replay, outside the reopen timers.
function checkpoint(doc) {
  const before = performance.now();
  const snapshot = doc.export({ mode: "snapshot" });
  const snapshotExportMs = performance.now() - before;
  const history = doc.export({ mode: "update" });
  const prefix = doc.forkAt(split);
  const earlier = prefix.export({ mode: "snapshot" });
  const version = prefix.version();
  const tail = doc.export({ mode: "update", from: version });
  const prefixText = prefix.getText("text");
  const earlierText = prefixText.toString();
  prefixText.free();
  version.free();
  prefix.free();
  return { snapshot, snapshotExportMs, history, earlier, tail, earlierText };
}

let saved;
function measure(mode) {
  const catchUp = mode === "snapshotPlusTail";
  const reopen = mode === "reopenSnapshot" || catchUp;
  const input = reopen && (catchUp ? saved.earlier : saved.snapshot);
  let cpu = process.cpuUsage();
  let start = performance.now();
  const doc = reopen ? LoroDoc.fromSnapshot(input) : new LoroDoc();
  const status = catchUp && doc.import(saved.tail);
  const text = doc.getText("text");
  let calls = 0, bytes = 0;
  if (!reopen) {
    doc.setPeerId(peer);
    doc.subscribeLocalUpdates((update) => {
      calls++;
      bytes += update.length;
    });
    cpu = process.cpuUsage();
    start = performance.now();
    if (mode === "initializeTextOnly") {
      text.insert(0, initialText());
    } else {
      for (const [pos, del, str] of edits) {
        if (del) text.delete(pos, del);
        if (str) text.insert(pos, str);
        if (mode === "commitEach") doc.commit();
      }
    }
    if (mode !== "commitEach") doc.commit();
  }
  assert.equal(text.toString(), finalText);
  const ms = performance.now() - start;
  const { user, system } = process.cpuUsage(cpu);
  const ops = doc.opCount();
  assert.equal(ops, mode === "initializeTextOnly" ? finalText.length : edits.length);
  assert.equal(calls, reopen ? 0 : mode === "commitEach" ? edits.length : 1);
  if (!saved) {
    saved = checkpoint(doc);
  } else if (catchUp) {
    assert.equal(status.pending, null);
    assert.deepEqual(doc.frontiers(), [{ peer, counter: edits.length - 1 }]);
    doc.checkout(split);
    assert.equal(text.toString(), saved.earlierText);
  } else if (reopen) {
    // Outside the timer, verify the entire stored history as well as the text.
    assert.equal(Buffer.compare(doc.export({ mode: "update" }), saved.history), 0);
  }
  text.free();
  doc.free();
  return { ms, cpuMs: (user + system) / 1000, calls, bytes, ops };
}

const modes = ["commitEach", "commitOnce", "reopenSnapshot", "snapshotPlusTail", "initializeTextOnly"];
const warmup = Object.fromEntries(modes.map((mode) => [mode, measure(mode)]));
const samples = [];
for (let i = 0; i < +rounds; i++) {
  for (let j = 0; j < modes.length; j++) {
    global.gc?.();
    const mode = modes[(i + j) % modes.length];
    samples.push({ mode, ...measure(mode) });
  }
}
console.log(JSON.stringify({
  node: process.version, warmup, snapshotExportMs: saved.snapshotExportMs,
  snapshotBytes: saved.snapshot.length, earlierBytes: saved.earlier.length,
  tailOps, tailBytes: saved.tail.length, samples,
}, null, 2));
