import { describe, expect, test } from "vitest";
import * as js from "../src/index";
import { loadRustReference } from "./support/rust-reference";

/**
 * Random undo and redo of map keys, compared with `loro-crdt` after every call. A step
 * has several commits, often with an import of unrelated edits between them, and few
 * values, so that keys often go back to what they were. The first values are another
 * peer's.
 *
 * `FUZZ_UNDO_SEEDS=<from>,<count>` runs other seeds.
 */
type Engine = typeof js;
type Commit = readonly [key: string, value: string | undefined, imports: boolean];
type Step = "undo" | readonly Commit[];

const rust = loadRustReference() as unknown as Engine | undefined;

function script(seed: number): Step[] {
  let state = (seed * 2_654_435_761) >>> 0;
  const next = (limit: number): number => {
    state = (state + 0x6d2b79f5) | 0;
    let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
    mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
    return ((mixed ^ (mixed >>> 14)) >>> 0) % limit;
  };
  const commit = (): Commit => [
    ["a", "b"][next(2)]!,
    ["1", "2", "3", undefined][next(4)],
    next(3) > 0,
  ];
  return Array.from({ length: 2 + next(3) }, () =>
    next(6) === 0 ? "undo" : Array.from({ length: 1 + next(4) }, commit),
  );
}

/** What the map shows after each step, and after each `undo()` and `redo()`. */
function run({ LoroDoc, UndoManager }: Engine, steps: readonly Step[]): string[] {
  const makeDoc = (peer: number): js.LoroDoc => {
    const doc = new LoroDoc();
    doc.setPeerId(peer);
    return doc;
  };
  const [source, aside, doc] = [makeDoc(3), makeDoc(4), makeDoc(1)];
  source.getMap("map").set("a", "1");
  source.commit();
  doc.import(source.export({ mode: "update" }));
  const undo = new UndoManager(doc, { mergeInterval: 0 });
  const map = doc.getMap("map");
  const log: string[] = [];
  const show = (what: string): void => {
    log.push(`${what} a=${String(map.get("a"))} b=${String(map.get("b"))}`);
  };
  for (const step of steps) {
    if (step === "undo") undo.undo();
    else {
      undo.groupStart();
      for (const [key, value, imports] of step) {
        if (imports) {
          aside.getText("aside").insert(0, "x");
          aside.commit();
          doc.import(aside.export({ mode: "update", from: doc.version() }));
        }
        if (value === undefined) map.delete(key);
        else map.set(key, value);
        doc.commit();
      }
      undo.groupEnd();
    }
    show("step");
  }
  for (const kind of ["undo", "redo", "undo"] as const) {
    while (kind === "undo" ? undo.canUndo() : undo.canRedo()) {
      const done = undo[kind]();
      show(`${kind} ${done}`);
    }
  }
  return log;
}

describe.skipIf(rust === undefined)("random undo of map keys", () => {
  test("shows the same as loro-crdt", { timeout: 60_000 }, () => {
    const [from, count] = (process.env["FUZZ_UNDO_SEEDS"] ?? "0,400").split(",");
    for (let index = 0; index < Number(count ?? 1); index += 1) {
      const seed = Number(from) + index;
      const steps = script(seed);
      expect({ seed, log: run(js, steps) }).toEqual({ seed, log: run(rust!, steps) });
    }
  });
});
