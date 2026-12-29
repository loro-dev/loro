import { afterEach, describe, expect, test, vi } from "vitest";

import { PostcardWriter } from "../src/codec/postcard";
import { writePostcardValue } from "../src/codec/value";
import * as loroJs from "../src/index";
import { loadRustReference } from "./support/rust-reference";

const rust = loadRustReference();
const ENGINES = [
  ["loro.js", loroJs] as const,
  ...(rust === undefined ? [] : [["loro-crdt", rust] as const]),
];

afterEach(() => {
  vi.useRealTimers();
});

function buildDeeplyNestedEphemeralPayload(depth: number): Uint8Array {
  let value: { type: "null" } | { type: "list"; value: unknown[] } = { type: "null" };
  for (let i = 0; i < depth; i += 1) {
    value = { type: "list", value: [value] };
  }
  const writer = new PostcardWriter();
  writer.writeUsize(1);
  writer.writeString("deep");
  writer.writeOption(
    value as Parameters<typeof writePostcardValue>[1],
    writePostcardValue,
  );
  writer.writeI64(BigInt(Date.now()));
  return writer.toUint8Array();
}

function buildEphemeralPayload(
  key: string,
  val: number | null,
  timestamp: bigint,
): Uint8Array {
  const writer = new PostcardWriter();
  writer.writeUsize(1);
  writer.writeString(key);
  writer.writeOption(
    val === null ? undefined : { type: "i64" as const, value: BigInt(val) },
    writePostcardValue,
  );
  writer.writeI64(timestamp);
  return writer.toUint8Array();
}

describe.each(ENGINES)("EphemeralStore & Awareness parity (%s)", (_name, runtime) => {
  test("absent-key delete emits local update and tombstone without local subscribe event", () => {
    vi.useFakeTimers();
    const store = new runtime.EphemeralStoreWasm(100);
    const localUpdates: Uint8Array[] = [];
    const events: loroJs.EphemeralStoreEvent[] = [];
    store.subscribeLocalUpdates((bytes) => localUpdates.push(bytes));
    store.subscribe((e) => events.push(e));

    store.delete("ghost");
    expect(localUpdates).toHaveLength(1);
    expect(localUpdates[0]!.length).toBeGreaterThan(0);
    expect(events).toEqual([]);
    expect(store.isEmpty()).toBe(true);
    expect(store.hasEntries()).toBe(true);

    vi.advanceTimersByTime(150);
    store.removeOutdated();
    expect(store.hasEntries()).toBe(false);
    store.free();
  });

  test("saturates future i64::MAX timestamps without dropping entries", () => {
    const store = new runtime.EphemeralStoreWasm(10);
    const i64Max = (1n << 63n) - 1n;
    store.apply(buildEphemeralPayload("future", 42, i64Max));

    expect(store.get("future")).toBe(42);
    expect(store.isEmpty()).toBe(false);
    expect(store.encode("future").length).toBeGreaterThan(0);
    expect(store.encodeAll().length).toBeGreaterThan(0);
    store.removeOutdated();
    expect(store.get("future")).toBe(42);
    store.free();
  });

  test("rejects deeply nested (> 512) ephemeral values on decode", () => {
    const store = new runtime.EphemeralStoreWasm(30_000);
    const payload = buildDeeplyNestedEphemeralPayload(520);
    expect(() => store.apply(payload)).toThrow(/Failed to decode data/u);
    expect(store.getAllStates()).toEqual({});
    store.free();
  });

  test("AwarenessWasm.apply inserts absent self peer and ignores updates once present", () => {
    const a = new runtime.AwarenessWasm("1", 30_000);
    a.setLocalState({ v: 1 });
    const first = a.encode(["1"]);
    a.setLocalState({ v: 2 });
    const second = a.encode(["1"]);

    const selfCopy = new runtime.AwarenessWasm("1", 30_000);
    expect(selfCopy.apply(first)).toStrictEqual({ added: ["1"], updated: [] });
    expect(selfCopy.getState("1")).toEqual({ v: 1 });
    expect(selfCopy.apply(second)).toStrictEqual({ added: [], updated: [] });
    expect(selfCopy.getState("1")).toEqual({ v: 1 });
    a.free();
    selfCopy.free();
  });

  test("Awareness.setLocalState(null) followed by setLocalState(1) reports added", () => {
    const awareness = new runtime.Awareness("1", 30_000);
    const seen: { added: string[]; updated: string[]; origin: string }[] = [];
    awareness.addListener((update, origin) => {
      seen.push({ added: update.added, updated: update.updated, origin });
    });

    awareness.setLocalState(null);
    awareness.setLocalState(1);
    expect(seen).toEqual([
      { added: ["1"], updated: [], origin: "local" },
      { added: ["1"], updated: [], origin: "local" },
    ]);
    awareness.destroy();
  });

  test("AwarenessWasm rejects invalid payloads and deeply nested values", () => {
    const awareness = new runtime.AwarenessWasm("1", 30_000);
    expect(() => awareness.apply(Uint8Array.from([0xff, 0xff, 0xff, 0xff]))).toThrow(
      /Failed to decode awareness data/u,
    );
    const writer = new PostcardWriter();
    writer.writeUsize(1);
    writer.writeU64(2n);
    writer.writeI32(1);
    let value: { type: "null" } | { type: "list"; value: unknown[] } = { type: "null" };
    for (let i = 0; i < 520; i += 1) value = { type: "list", value: [value] };
    writePostcardValue(writer, value as Parameters<typeof writePostcardValue>[1]);
    expect(() => awareness.apply(writer.toUint8Array())).toThrow(
      /Failed to decode awareness data/u,
    );
    awareness.free();
  });

  test("EphemeralStore wrapper expires tombstones and cleans up timers on destroy", () => {
    vi.useFakeTimers();
    const store = new runtime.EphemeralStore(20);
    store.set("k", "v");
    store.delete("k");
    expect(store.getAllStates()).toEqual({});
    expect(store.inner.hasEntries()).toBe(true);
    vi.advanceTimersByTime(60);
    expect(store.inner.hasEntries()).toBe(false);
    expect(vi.getTimerCount()).toBe(0);
    store.destroy();
    expect(() => store.get("k")).toThrow(/EphemeralStore has been destroyed/u);
  });
});

describe("EphemeralStore FIFO reentrant delivery", () => {
  test("delivers nested updates in FIFO order", () => {
    const store = new loroJs.EphemeralStoreWasm(30_000);
    const seen: string[] = [];
    let nested = false;
    store.subscribe((event) => {
      const key = event.added[0] ?? event.updated[0] ?? "";
      seen.push(key);
      if (!nested && key === "a") {
        nested = true;
        store.set("b", 2);
        store.set("c", 3);
      }
    });
    store.set("a", 1);
    expect(seen).toEqual(["a", "b", "c"]);
    store.free();
  });
});

describe.skipIf(rust === undefined)("EphemeralStore & Awareness cross-wire", () => {
  test("loro.js and loro-crdt exchange EphemeralStore and Awareness bytes both ways", () => {
    const jsStore = new loroJs.EphemeralStoreWasm(30_000);
    const rsStore = new rust!.EphemeralStoreWasm(30_000);
    jsStore.set("from-js", { n: 1, bin: Uint8Array.from([1, 2, 3]) });
    rsStore.set("from-rs", { n: 2, bin: Uint8Array.from([4, 5, 6]) });

    rsStore.apply(jsStore.encodeAll());
    jsStore.apply(rsStore.encodeAll());
    expect(rsStore.get("from-js")).toEqual({ n: 1, bin: Uint8Array.from([1, 2, 3]) });
    expect(jsStore.get("from-rs")).toEqual({ n: 2, bin: Uint8Array.from([4, 5, 6]) });

    // Both stores ignore an update that is not newer than the entry they have, so
    // the delete needs a later millisecond than the set.
    const setAt = Date.now();
    while (Date.now() <= setAt);
    jsStore.delete("from-js");
    rsStore.apply(jsStore.encode("from-js"));
    expect(rsStore.get("from-js")).toBeUndefined();

    const jsAw = new loroJs.AwarenessWasm("1", 30_000);
    const rsAw = new rust!.AwarenessWasm("2", 30_000);
    jsAw.setLocalState({ user: "js" });
    rsAw.setLocalState({ user: "rs" });
    expect(rsAw.apply(jsAw.encodeAll())).toStrictEqual({ added: ["1"], updated: [] });
    expect(jsAw.apply(rsAw.encodeAll())).toStrictEqual({ added: ["2"], updated: [] });
    expect(rsAw.getState("1")).toEqual({ user: "js" });
    expect(jsAw.getState("2")).toEqual({ user: "rs" });

    jsStore.free();
    rsStore.free();
    jsAw.free();
    rsAw.free();
  });
});
