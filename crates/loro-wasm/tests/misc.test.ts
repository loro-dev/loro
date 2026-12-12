import { assert, describe, expect, expectTypeOf, it } from "vitest";
import {
  LoroDoc,
  LoroList,
  LoroMap,
  LoroText,
  VersionVector,
} from "../bundler/index";
import {
  applyUpdate,
  expectCursorPos,
  makeDoc,
  nextTick,
} from "./helpers";

function expectErrorWithCasting(action: () => unknown, matcher: RegExp) {
  expect(() => {
    try {
      action();
    } catch (err) {
      if (err instanceof Error) {
        throw err;
      }
      throw new Error(String(err));
    }
  }).toThrowError(matcher);
}

describe("transaction", () => {
  it("transaction", async () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    let count = 0;
    const sub = loro.subscribe(() => {
      count += 1;
      sub();
    });
    expect(count).toBe(0);
    text.insert(0, "hello world");
    expect(count).toBe(0);
    text.insert(0, "hello world");
    expect(count).toStrictEqual(0);
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(1);
  });

  it("transaction origin", async () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    let count = 0;
    const sub = loro.subscribe((event) => {
      count += 1;
      sub();
      expect(event.origin).toStrictEqual("origin");
    });

    expect(count).toStrictEqual(0);
    text.insert(0, "hello world");
    expect(count).toStrictEqual(0);
    text.insert(0, "hello world");
    expect(count).toStrictEqual(0);
    loro.commit({ origin: "origin" });
    await nextTick(1);
    expect(count).toStrictEqual(1);
  });
});

describe("subscribe", () => {
  it.skip("subscribe_lock", async () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    const list = loro.getList("list");
    let count = 0;
    let i = 1;
    const sub = loro.subscribe(() => {
      if (i > 0) {
        list.insert(0, i);
        loro.commit();
        i--;
      }

      count += 1;
    });

    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);

    expect(count).toStrictEqual(2);
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(3);
    sub();
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(3);
  });

  it("subscribe_lock2", async () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    let count = 0;
    const sub = loro.subscribe(() => {
      count += 1;
      sub();
    });
    expect(count).toStrictEqual(0);
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);

    expect(count).toStrictEqual(1);
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);

    expect(count).toStrictEqual(1);
  });

  it("subscribe", async () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    let count = 0;
    const sub = loro.subscribe(() => {
      count += 1;
    });
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(1);
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(2);
    sub();
    text.insert(0, "hello world");
    loro.commit();
    await nextTick(1);
    expect(count).toStrictEqual(2);
  });
});

describe("sync", () => {
  it("two insert at beginning", async () => {
    const a = new LoroDoc();
    const b = new LoroDoc();
    let a_version: undefined | VersionVector = undefined;
    let b_version: undefined | VersionVector = undefined;
    a.subscribe((e) => {
      if (e.by == "local") {
        const exported = a.export({ mode: "update", from: a_version });
        b.import(exported);
        a_version = a.version();
      }
    });
    b.subscribe((e) => {
      if (e.by == "local") {
        const exported = b.export({ mode: "update", from: b_version });
        a.import(exported);
        b_version = b.version();
      }
    });
    const aText = a.getText("text");
    const bText = b.getText("text");
    aText.insert(0, "abc");
    a.commit();
    await nextTick(1);

    expect(aText.toString()).toStrictEqual(bText.toString());
  });

  it("sync", () => {
    const loro = new LoroDoc();
    const text = loro.getText("text");
    text.insert(0, "hello world");

    const loro_bk = new LoroDoc();
    applyUpdate(loro, loro_bk, null);
    expect(loro_bk.toJSON()).toStrictEqual(loro.toJSON());
    const text_bk = loro_bk.getText("text");
    expect(text_bk.toString()).toStrictEqual("hello world");
    text_bk.insert(0, "a ");

    applyUpdate(loro_bk, loro, null);
    expect(text.toString()).toStrictEqual("a hello world");
    const map = loro.getMap("map");
    map.set("key", "value");
  });
});

describe("LoroMap value conversion", () => {
  it("should throw when setting objects with symbol keys", () => {
    const loro = new LoroDoc<{ map: LoroMap }>();
    const map = loro.getMap("map");

    const symbolKey = Symbol("test");
    const valueWithSymbolKey = { [symbolKey]: "value" };

    expectErrorWithCasting(
      () => map.set("key", valueWithSymbolKey as any),
      /Object keys must be strings/,
    );
  });

  it("should throw when nested objects contain symbol keys", () => {
    const loro = new LoroDoc<{ map: LoroMap }>();
    const map = loro.getMap("map");

    const symbolKey = Symbol("nested");
    const nestedValue = { outer: { [symbolKey]: 42 } };

    expectErrorWithCasting(
      () => map.set("key", nestedValue as any),
      /Object keys must be strings/,
    );
  });

  it("coerces undefined map values to null via conversion", () => {
    const loro = new LoroDoc<{ map: LoroMap }>();
    const map = loro.getMap("map");

    map.set("key", undefined as any);

    expect(map.toJSON()).toStrictEqual({ key: null });
  });
});

describe("LoroList value conversion", () => {
  it("coerces undefined list entries to null", () => {
    const loro = new LoroDoc<{ list: LoroList }>();
    const list = loro.getList("list");

    list.insert(0, undefined as any);

    expect(list.toJSON()).toStrictEqual([null]);
  });

  it("should throw when inserting objects with symbol keys", () => {
    const loro = new LoroDoc<{ list: LoroList }>();
    const list = loro.getList("list");

    const symbolKey = Symbol("invalid");
    const valueWithSymbolKey = { [symbolKey]: "value" };

    expectErrorWithCasting(
      () => list.insert(0, valueWithSymbolKey as any),
      /Object keys must be strings/,
    );
  });
});

describe("wasm", () => {
  const loro = new LoroDoc();
  const a = loro.getText("ha");
  a.insert(0, "hello world");
  a.delete(6, 5);
  a.insert(6, "everyone");
  loro.commit();

  const b = loro.getMap("ha");
  b.set("ab", 123);
  loro.commit();

  const bText = b.setContainer("hh", new LoroText());
  loro.commit();

  it("map get", () => {
    expect(b.get("ab")).toStrictEqual(123);
  });

  it("getValueDeep", () => {
    bText.insert(0, "hello world Text");
    expect(b.toJSON()).toStrictEqual({ ab: 123, hh: "hello world Text" });
  });

  it("get container by id", () => {
    const id = b.id;
    const b2 = loro.getContainerById(id) as LoroMap;
    expect(b2.toJSON()).toStrictEqual(b.toJSON());
    expect(b2.id).toStrictEqual(id);
    b2.set("0", 12);

    expect(b2.toJSON()).toStrictEqual(b.toJSON());
  });
});

describe("type", () => {
  it("test map type", () => {
    const loro = new LoroDoc<{ map: LoroMap<{ name: "he" }> }>();
    const map = loro.getMap("map");
    const v = map.get("name");
    expectTypeOf(v).toEqualTypeOf<"he">();
  });

  it("test recursive map type", () => {
    const loro = new LoroDoc<{
      map: LoroMap<{ map: LoroMap<{ name: "he" }> }>;
    }>();
    const map = loro.getMap("map");
    map.setContainer("map", new LoroMap());

    const subMap = map.get("map");
    const name = subMap.get("name");
    expectTypeOf(name).toEqualTypeOf<"he">();
  });

  it("works for list type", () => {
    const loro = new LoroDoc<{ list: LoroList<string> }>();
    const list = loro.getList("list");
    list.insert(0, "123");
    const v0 = list.get(0);
    expectTypeOf(v0).toEqualTypeOf<string>();
  });

  it("test binary type", () => {
    const loro = new LoroDoc<{ list: LoroList<Uint8Array> }>();
    const list = loro.getList("list");
    list.insert(0, new Uint8Array(10));
    const v0 = list.get(0);
    expectTypeOf(v0).toEqualTypeOf<Uint8Array>();
  });
});

describe("list stable position", () => {
  it("basic tests", () => {
    const loro = new LoroDoc();
    const list = loro.getList("list");
    list.insert(0, "a");
    const pos0 = list.getCursor(0);
    list.insert(1, "b");
    const ans0 = expectCursorPos(loro, pos0!);
    expect(ans0.offset).toEqual(0);
    expect(ans0.side).toEqual(0);
    expect(ans0.update).toBeUndefined();
    list.insert(0, "c");
    const ans1 = expectCursorPos(loro, pos0!);
    expect(ans1.offset).toEqual(1);
    expect(ans1.side).toEqual(0);
    expect(ans1.update).toBeUndefined();
    list.delete(1, 1);
    const ans2 = expectCursorPos(loro, pos0!);
    expect(ans2.offset).toEqual(1);
    expect(ans2.side).toEqual(-1);
    expect(ans2.update).toBeDefined();
  });
});

describe("to json", () => {
  it("to shallow json", async () => {
    const loro = new LoroDoc();
    const keys = ["text", "map", "list", "tree", "movable_list"] as const;
    loro.getText("text");
    loro.getMap("map");
    loro.getList("list");
    loro.getTree("tree");
    loro.getMovableList("movable_list");
    const value = loro.getShallowValue();
    for (const key of keys) {
      assert(Object.keys(value).includes(key));
    }
  });
});

it("fork at", () => {
  const doc = makeDoc("0");
  doc.getText("text").insert(0, "Hello, world!");
  const newDoc = doc.forkAt([{ peer: "0", counter: 5 }]);
  newDoc.setPeerId("1");
  newDoc.getText("text").insert(6, " Alice!");
  // ┌───────────────┐     ┌───────────────┐
  // │    Hello,     │◀─┬──│     world!    │
  // └───────────────┘  │  └───────────────┘
  //                    │
  //                    │  ┌───────────────┐
  //                    └──│     Alice!    │
  //                       └───────────────┘
  doc.checkoutToLatest();
  applyUpdate(newDoc, doc, null);
  expect(doc.getText("text").toString()).toEqual("Hello, world! Alice!");
});

it("fork at invalid frontiers should throw", () => {
  const doc = makeDoc("0");
  doc.getText("text").insert(0, "Hello, world!");
  expectErrorWithCasting(() => {
    doc.forkAt([{ peer: "9", counter: 9 }]);
  }, /Cannot find|frontiers/i);
});
