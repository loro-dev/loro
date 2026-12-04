// Run with node crates/loro-wasm/scripts/bench-text-backspace.cjs after a
// Node package build. An optional argument selects another built entrypoint.
const assert = require("node:assert/strict");
const path = require("node:path");
const { performance } = require("node:perf_hooks");
const { LoroDoc } = require(
  process.argv[2] ? path.resolve(process.argv[2]) : "../nodejs"
);

const pattern = "aé文😀";
const widths = Array.from(pattern, (c) => c.length).reverse();
const edits = 256;

function backspace(scalars, middle) {
  const input = pattern.repeat(scalars / widths.length);
  const doc = new LoroDoc();
  doc.setPeerId(1);
  const text = doc.getText("note");
  const start = performance.now();
  text.insert(0, input);
  doc.commit();
  const pasted = performance.now();
  const cursor = middle ? input.length / 2 : input.length;
  let pos = cursor;
  for (let i = 0; i < edits; i++) {
    const width = widths[i % widths.length];
    pos -= width;
    text.delete(pos, width);
    doc.commit();
  }
  const finished = performance.now();
  assert.equal(text.toString(), input.slice(0, pos) + input.slice(cursor));
  text.free();
  doc.free();
  return { pasteMs: pasted - start, editMs: finished - pasted };
}

backspace(1024, false); // warm up the bindings
for (const scalars of [1024, 65_536]) {
  for (const middle of [false, true]) {
    const { pasteMs, editMs } = backspace(scalars, middle);
    const position = middle ? "middle" : "end";
    console.log(
      `backspace ${scalars} ${position} ${edits} ${editMs.toFixed(4)} ms, paste ${pasteMs.toFixed(4)} ms`
    );
  }
}
