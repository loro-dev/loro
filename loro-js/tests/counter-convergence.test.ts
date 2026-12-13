import { describe, expect, test } from "vitest";
import { LoroCounter, LoroDoc, UndoManager } from "../src/index";
import {
  ContainerType,
  decodeFastSnapshot,
  decodeSstable,
  decodeStateSnapshotStore,
  encodeFastSnapshot,
  encodeSstable,
  encodeStateSnapshotStore,
} from "../src/codec";
import { makeDoc, makePeers, exchangeUpdates } from "./support/test-utils";
import { loadRustReference } from "./support/rust-reference";

const big = 2 ** 53;

function add(doc: LoroDoc, delta: number): void {
  doc.getCounter("n").increment(delta);
  doc.commit();
}

function checkLowBit(doc: LoroDoc, sign = 1): void {
  expect(doc.getCounter("n").value).toBe(sign * big);
  add(doc, -sign * big);
  expect(doc.getCounter("n").value).toBe(sign);
}

describe("counter convergence", () => {
  test.each([
    [big, 1, -big, 1],
    [0.2, 0.1, 0.3, 0.6],
    [Number.MAX_VALUE, Number.MIN_VALUE, -Number.MAX_VALUE, Number.MIN_VALUE],
  ])("concurrent additions to %s", (base, l, r, expected) => {
    const [a, b] = makePeers(1, 2);
    add(a, base);
    exchangeUpdates(a, b);
    const start = a.frontiers();
    add(a, l);
    add(b, r);
    const left = a.frontiers();
    const right = b.frontiers();
    const fromA = a.export({ mode: "update" });
    const fromB = b.export({ mode: "update" });
    for (const [doc, data] of [
      [a, fromB],
      [b, fromA],
    ] as const) {
      doc.import(data);
      doc.import(data);
      expect(doc.getCounter("n").value).toBe(expected);
      doc.checkout(left);
      expect(doc.getCounter("n").value).toBe(base + l);
      doc.checkout(right);
      expect(doc.getCounter("n").value).toBe(base + r);
      doc.checkout(start);
      expect(doc.getCounter("n").value).toBe(base);
      doc.checkoutToLatest();
      expect(doc.getCounter("n").value).toBe(expected);
    }
  });

  test("retreat, undo, redo and direct diff preserve a low bit", () => {
    const doc = makeDoc(1);
    add(doc, 1);
    const one = doc.frontiers();
    add(doc, big);
    doc.checkout(one);
    expect(doc.getCounter("n").value).toBe(1);
    doc.checkoutToLatest();
    checkLowBit(doc.fork());
    const mirror = makeDoc(2);
    mirror.applyDiff(doc.diff([], doc.frontiers()));
    checkLowBit(mirror);

    const source = makeDoc(3);
    const undo = new UndoManager(source, { mergeInterval: 0 });
    const c = source.getCounter("n");
    c.increment(big);
    c.increment(1);
    source.commit();
    undo.undo();
    expect(c.value).toBe(0);
    undo.redo();
    checkLowBit(source.fork());
    source.revertTo([]);
    expect(c.value).toBe(0);
  });

  test("a detached counter is copied as ordinary increments", () => {
    const detached = new LoroCounter();
    detached.increment(big);
    detached.increment(1);
    const source = makeDoc(1);
    const child = source.getMap("m").setContainer("child", detached);
    child.decrement(big);
    expect(child.value).toBe(1);
  });

  test("finite overflow is reversible after reloading", () => {
    const source = makeDoc(1);
    add(source, Number.MIN_VALUE);
    add(source, Number.MAX_VALUE);
    add(source, Number.MAX_VALUE);
    const mirror = makeDoc(2);
    mirror.applyDiff(source.diff([], source.frontiers()));
    add(mirror, -Number.MAX_VALUE);
    add(mirror, -Number.MAX_VALUE);
    expect(mirror.getCounter("n").value).toBe(Number.MIN_VALUE);
    const doc = new LoroDoc();
    doc.import(source.export({ mode: "snapshot" }));
    expect(doc.getCounter("n").value).toBe(Infinity);
    add(doc, -Number.MAX_VALUE);
    add(doc, -Number.MAX_VALUE);
    expect(doc.getCounter("n").value).toBe(Number.MIN_VALUE);
  });

  test.each([1, -1])("shallow root and overlay, sign %s", (sign) => {
    const doc = makeDoc(1);
    add(doc, sign * big);
    add(doc, sign);
    const root = doc.frontiers();
    add(doc, -2 * sign);
    const copy = makeDoc(2);
    copy.import(doc.export({ mode: "shallow-snapshot", frontiers: root }));
    copy.checkout(root);
    checkLowBit(copy.forkAt(root), sign);
    copy.checkoutToLatest();
    add(copy, -sign * big);
    expect(copy.getCounter("n").value).toBe(-sign);
  });

  test("legacy snapshots migrate using history, including importBatch", () => {
    const source = makeDoc(1);
    add(source, big);
    add(source, 1);
    const snapshot = decodeFastSnapshot(source.export({ mode: "snapshot" }));
    const entries = decodeSstable(snapshot.oplog);
    expect(
      entries.some(({ key }) => key.length === 2 && key[0] === 0x63 && key[1] === 0x73),
    ).toBe(true);
    const legacy = encodeFastSnapshot({
      ...snapshot,
      oplog: encodeSstable(
        entries.filter(
          ({ key }) => !(key.length === 2 && key[0] === 0x63 && key[1] === 0x73),
        ),
      ),
    });
    for (const batch of [false, true]) {
      const copy = makeDoc(2);
      if (batch) copy.importBatch([legacy]);
      else copy.import(legacy);
      checkLowBit(copy);
    }
  });

  test("re-export rewrites legacy rounded values before a lazy counter is read", () => {
    const source = makeDoc(1);
    add(source, big);
    add(source, 1);
    add(source, -big);
    const snapshot = decodeFastSnapshot(source.export({ mode: "snapshot" }));
    const store = decodeStateSnapshotStore(snapshot.state);
    if (store.kind !== "sstable") throw new Error("missing counter state");
    // The old running sum rounded big + 1 to big, then cancelled it to zero.
    const legacy = encodeFastSnapshot({
      ...snapshot,
      oplog: encodeSstable(
        decodeSstable(snapshot.oplog).filter(
          ({ key }) => !(key.length === 2 && key[0] === 0x63 && key[1] === 0x73),
        ),
      ),
      state: encodeStateSnapshotStore({
        ...store,
        containers: store.containers.map(({ id, wrapper }) => ({
          id,
          wrapper: { ...wrapper, state: { kind: ContainerType.Counter, bits: 0n } },
        })),
      }),
    });
    const relay = makeDoc(2);
    relay.import(legacy);
    const forwarded = relay.export({ mode: "snapshot" });
    expect(relay.getCounter("n").value).toBe(1);
    const copy = makeDoc(3);
    copy.import(forwarded);
    expect(copy.getCounter("n").value).toBe(1);

    // A subsequent edit takes precedence over the recovered checkpoint.
    add(relay, 2);
    const edited = makeDoc(4);
    edited.import(relay.export({ mode: "snapshot" }));
    expect(edited.getCounter("n").value).toBe(3);
  });

  test("deferred re-export keeps the low bit without reading the counter", () => {
    const source = makeDoc(1);
    add(source, big);
    add(source, 1);
    const relay = makeDoc(2);
    relay.import(source.export({ mode: "snapshot" }));
    relay.getMap("m").set("x", 1);
    const copy = makeDoc(3);
    copy.import(relay.export({ mode: "snapshot" }));
    checkLowBit(copy);
    add(relay, -big);
    const next = makeDoc(4);
    next.import(relay.export({ mode: "snapshot" }));
    expect(next.getCounter("n").value).toBe(1);
  });
});

const rust = loadRustReference();
test.skipIf(rust === undefined)(
  "Rust and TypeScript exchange exact snapshots in both directions",
  () => {
    for (const [Sender, Receiver] of [
      [LoroDoc, rust!.LoroDoc],
      [rust!.LoroDoc, LoroDoc],
    ] as const) {
      for (const sign of [-1, 1]) {
        const source = new Sender();
        source.setPeerId(1);
        add(source, sign * big);
        add(source, sign);
        for (const mode of ["snapshot", "shallow-snapshot"] as const) {
          const blob = source.export(
            mode === "snapshot" ? { mode } : { mode, frontiers: source.frontiers() },
          );
          const copy = new Receiver();
          copy.import(blob);
          expect(copy.toJSON()).toEqual(source.toJSON());
          const relay = new Sender();
          relay.import(copy.export({ mode: "snapshot" }));
          checkLowBit(copy, sign);
          checkLowBit(relay, sign);
        }
      }
    }
  },
);
