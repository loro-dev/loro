import { describe, expect, it } from "vitest";
import {
  LoroDoc,
  LoroMap,
  LoroList,
  LoroMovableList,
  LoroText,
  TextOp,
  LoroTree,
  isContainerId,
  redactJsonUpdates,
  Value,
  Container,
} from "../bundler/index";
import { isContainer } from "..";

it("json encoding", () => {
  const doc = new LoroDoc();
  const text = doc.getText("text");
  text.insert(0, "123");
  const map = doc.getMap("map");
  const list = doc.getList("list");
  const movableList = doc.getMovableList("movableList");
  const tree = doc.getTree("tree");
  const subMap = map.setContainer("subMap", new LoroMap());
  subMap.set("foo", "bar");
  list.push("foo");
  list.push("🦜");
  movableList.push("move list");
  movableList.push("🦜");
  movableList.move(1, 0);
  const root = tree.createNode(undefined);
  const child = tree.createNode(root.id);
  child.data.set("tree", "abc");
  text.mark({ start: 0, end: 3 }, "bold", true);
  const json = doc.exportJsonUpdates();
  // console.log(json.changes[0].ops);
  const doc2 = new LoroDoc();
  doc2.importJsonUpdates(json);
});

it("json decoding", () => {
  const v15Json = `{
    "schema_version": 1,
    "start_version": {},
    "peers": [
      "14944917281143706156"
    ],
    "changes": [
      {
        "id": "0@0",
        "timestamp": 0,
        "deps": [],
        "lamport": 0,
        "msg": null,
        "ops": [
          {
            "container": "cid:root-text:Text",
            "content": {
              "type": "insert",
              "pos": 0,
              "text": "123"
            },
            "counter": 0
          },
          {
            "container": "cid:root-map:Map",
            "content": {
              "type": "insert",
              "key": "subMap",
              "value": "🦜:cid:3@0:Map"
            },
            "counter": 3
          },
          {
            "container": "cid:3@0:Map",
            "content": {
              "type": "insert",
              "key": "foo",
              "value": "bar"
            },
            "counter": 4
          },
          {
            "container": "cid:root-list:List",
            "content": {
              "type": "insert",
              "pos": 0,
              "value": [
                "foo",
                "🦜"
              ]
            },
            "counter": 5
          },
          {
            "container": "cid:root-tree:Tree",
            "content": {
              "type": "move",
              "target": "7@0",
              "parent": null
            },
            "counter": 7
          },
          {
            "container": "cid:root-tree:Tree",
            "content": {
              "type": "move",
              "target": "8@0",
              "parent": "7@0"
            },
            "counter": 8
          },
          {
            "container": "cid:8@0:Map",
            "content": {
              "type": "insert",
              "key": "tree",
              "value": "abc"
            },
            "counter": 9
          },
          {
            "container": "cid:root-text:Text",
            "content": {
              "type": "mark",
              "start": 0,
              "end": 3,
              "style_key": "bold",
              "style_value": true,
              "info": 132
            },
            "counter": 10
          },
          {
            "container": "cid:root-text:Text",
            "content": {
              "type": "mark_end"
            },
            "counter": 11
          }
        ]
      }
    ]
  }`;
  const doc = new LoroDoc();
  doc.importJsonUpdates(v15Json);
  // console.log(doc.exportJsonUpdates());
});

it("preserves binary values across JSON update relay and subsequent binary update import", () => {
  const a = new LoroDoc();
  const b = new LoroDoc();
  a.getMap("m").set("payload", new Uint8Array([1, 2]));
  a.commit();
  const exported = a.exportJsonUpdates(undefined, undefined, false);
  expect(exported.changes[0].ops[0].content).toStrictEqual({
    type: "insert",
    key: "payload",
    value: "🦜:binary:AQI=",
  });
  b.importJsonUpdates(JSON.parse(JSON.stringify(exported)));
  expect(b.getMap("m").get("payload")).toStrictEqual(new Uint8Array([1, 2]));

  a.getMap("m").set("next", true);
  a.commit();
  b.import(a.export({ mode: "update" }));
  expect(b.toJSON()).toStrictEqual({
    m: {
      payload: new Uint8Array([1, 2]),
      next: true,
    },
  });
});

it("roundtrips empty, nested, style, mergeable, and direct Uint8Array JSON updates", () => {
  const a = new LoroDoc();
  a.configTextStyle({ binStyle: { expand: "after" } });
  a.getMap("m").set("empty", new Uint8Array([]));
  a.getMap("m").set("nested", { inner: [new Uint8Array([0, 255])] });
  a.getList("list").push(new Uint8Array([3, 4, 5]));
  const ml = a.getMovableList("ml");
  ml.push(new Uint8Array([6]));
  ml.set(0, new Uint8Array([7, 8]));
  const mt = a.getMap("m").ensureMergeableText("mt");
  mt.insert(0, "mergeable");
  const text = a.getText("text");
  text.insert(0, "styled");
  text.mark({ start: 0, end: 6 }, "binStyle", new Uint8Array([9, 10]));
  a.commit();

  for (const input of [
    a.exportJsonUpdates(),
    JSON.stringify(a.exportJsonUpdates()),
    JSON.parse(JSON.stringify(a.exportJsonUpdates(undefined, undefined, false))),
  ]) {
    const b = new LoroDoc();
    b.configTextStyle({ binStyle: { expand: "after" } });
    b.importJsonUpdates(input);
    expect(b.toJSON()).toStrictEqual(a.toJSON());
    expect(b.getText("text").toDelta()).toStrictEqual(text.toDelta());
    b.getMap("m").set("tail", 1);
    b.commit();

    const c = a.fork();
    c.import(b.export({ mode: "update" }));
    expect(c.toJSON()).toStrictEqual(b.toJSON());
  }

  // Also accept raw Uint8Array in a hand-constructed JS JsonSchema object.
  const direct = new LoroDoc();
  direct.importJsonUpdates({
    schema_version: 1,
    start_version: new Map(),
    peers: ["1"],
    changes: [
      {
        id: "0@0",
        timestamp: 0,
        deps: [],
        lamport: 0,
        msg: null,
        ops: [
          {
            container: "cid:root-m:Map",
            counter: 0,
            content: {
              type: "insert",
              key: "raw",
              value: new Uint8Array([42, 99]),
            },
          },
        ],
      },
    ],
  });
  expect(direct.getMap("m").get("raw")).toStrictEqual(new Uint8Array([42, 99]));

  // Reject malformed `🦜:binary:` payloads without poisoning the document.
  for (const bad of ["🦜:binary:abc", "🦜:binary:AB==", "🦜:binary:AQ!="]) {
    expect(() =>
      direct.importJsonUpdates(
        JSON.stringify({
          schema_version: 1,
          start_version: {},
          peers: ["2"],
          changes: [
            {
              id: "0@0",
              timestamp: 0,
              deps: [],
              lamport: 0,
              msg: null,
              ops: [
                {
                  container: "cid:root-m:Map",
                  counter: 0,
                  content: { type: "insert", key: "bad", value: bad },
                },
              ],
            },
          ],
        }),
      ),
    ).toThrow();
  }
  expect(direct.getMap("m").get("raw")).toStrictEqual(new Uint8Array([42, 99]));
});

it("export json update with undefined value should be null", () => {
  const doc = new LoroDoc();
  doc.getMap("map").set("key", undefined);
  const json = doc.exportJsonUpdates();
  expect(json.changes[0].ops[0].content).toStrictEqual({
    type: "insert",
    key: "key",
    value: null,
  });
});

it("test some type correctness", () => {
  const doc = new LoroDoc();
  doc.setPeerId(0);
  doc.getText("text").insert(0, "123");
  doc.commit();
  doc.getText("text").delete(2, 1);
  doc.getText("text").delete(1, 1);
  doc.getText("text").delete(0, 1);
  doc.commit();
  const updates = doc.exportJsonUpdates();
  expect(updates.start_version).toBeDefined();
  expect(updates.changes.length).toBe(1);
  expect(updates.changes[0].ops[0].content).toStrictEqual({
    type: "insert",
    pos: 0,
    text: "123",
  } as TextOp);
  expect(updates.changes[0].ops[1].content).toStrictEqual({
    type: "delete",
    pos: 2,
    len: -3,
    start_id: "0@0",
  } as TextOp);
});


describe("toJsonWithReplacer", () => {
  it("should work with basic values", () => {
    const doc = new LoroDoc();
    doc.getText("text").insert(0, "123");
    const json = doc.toJsonWithReplacer((key, value) => {
      return value;
    });

    expect(json).toStrictEqual({
      text: "123",
    });
  });

  it("should handle multiple container types", () => {
    const doc = new LoroDoc();
    doc.getText("text").insert(0, "Hello");
    doc.getMap("map").set("key", "value");
    doc.getList("list").push("item");

    const json = doc.toJsonWithReplacer((key, value) => value);

    expect(json).toStrictEqual({
      text: "Hello",
      map: { key: "value" },
      list: ["item"]
    });
  });

  it("should allow value transformation", () => {
    const doc = new LoroDoc();
    const text = doc.getText("text");
    text.insert(0, "Hello");
    text.mark({ start: 0, end: 2 }, "bold", true);

    const json = doc.toJsonWithReplacer((key, value) => {
      if (value instanceof LoroText) {
        return value.toDelta();
      }
      return value;
    });

    expect(json).toStrictEqual({
      text: [
        { insert: "He", attributes: { bold: true } },
        { insert: "llo" }
      ]
    });
  });

  it("should skip undefined values", () => {
    const doc = new LoroDoc();
    doc.getText("text").insert(0, "Hello");
    doc.getMap("map").set("visible", "yes");
    doc.getMap("map").set("hidden", "no");

    const json = doc.toJsonWithReplacer((key, value) => {
      if (key === "hidden") return undefined;
      return value;
    });

    expect(json).toStrictEqual({
      text: "Hello",
      map: {
        visible: "yes"
      }
    });
  });

  it("should handle nested containers", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("map");
    const subMap = map.setContainer("subMap", new LoroMap());
    subMap.set("foo", "bar");

    const list = doc.getList("list");
    list.push("item1");
    list.push("item2");

    const json = doc.toJsonWithReplacer((key, value) => {
      if (value instanceof LoroMap || value instanceof LoroList) {
        return value;
      }
      return value;
    });

    expect(json).toStrictEqual({
      map: {
        subMap: {
          foo: "bar"
        }
      },
      list: ["item1", "item2"]
    });
  });

  it("tree with replacer", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const tree = doc.getTree("tree");
    const root = tree.createNode();
    root.data.set("name", "root");
    const text = root.data.setContainer("content", new LoroText());
    text.insert(0, "Hello");

    // Test case 1: Return shallow value for tree nodes
    const json1 = doc.toJsonWithReplacer((key, value) => {
      if (value instanceof LoroTree) {
        return value.getShallowValue();
      }

      return value;
    });

    expect(json1).toEqual({
      tree: [{
        id: "0@1",
        parent: null,
        index: 0,
        fractional_index: "80",
        meta: {
          "content": "Hello",
          "name": "root",
        },
        children: []
      }]
    });

    // Test case 2: Custom handling of tree nodes and text
    const json2 = doc.toJsonWithReplacer((key, value) => {
      if (value instanceof LoroTree) {
        // Only return root node IDs
        return value.toJSON().map((node: any) => node.id);
      }
      if (value instanceof LoroText) {
        return value.toDelta();
      }
      return value;
    });

    expect(json2).toEqual({
      tree: ["0@1"]
    });

    // Test case 3: Transform tree node structure
    const json3 = doc.toJsonWithReplacer((_key, value) => {
      if (value instanceof LoroTree) {
        return value.toJSON().map((node: any) => ({
          nodeId: node.id,
          nodeData: node.meta
        }));
      }
      return value;
    });

    expect(json3).toEqual({
      tree: [{
        nodeId: "0@1",
        nodeData: {
          name: "root",
          content: "Hello"
        }
      }]
    });

    // Test case 4: Skip certain nodes based on condition
    const json4 = doc.toJsonWithReplacer((key, value) => {
      if (value instanceof LoroTree) {
        const nodes = value.toJSON();
        return nodes.filter((node: any) => node.meta.name !== "root");
      }
      return value;
    });

    expect(json4).toEqual({
      tree: []
    });
  });

  it("should be able to handle container in embedded object", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const map = doc.getMap("map");
    map.set("key", {
      type: "object",
      value: {
        type: "container",

      }
    });
    const users = map.setContainer("users", new LoroList());
    users.push({
      name: "John",
      age: 30
    });
    users.push({
      name: "Jane",
      age: 25
    });
    const json = doc.toJsonWithReplacer((key, value) => {
      if (isContainer(value)) {
        return {
          id: "ID:" + value.id,
          value: value.getShallowValue()
        }
      } else {
        return value
      }
    });
    expect(json).toMatchSnapshot()
  })

  it("should be able to avoid recursive dead loops", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const map = doc.getMap("map");
    map.set("key", {
      type: "object",
    });
    doc.getText("text").insert(0, "Hello");
    const json = doc.toJsonWithReplacer((key, value) => {
      if (isContainer(value)) {
        return {
          id: value.id,
          value: value.getShallowValue()
        }
      } else {
        return value
      }
    });
    expect(json).toMatchSnapshot()
  })

  it("keeps invalid cid-prefixed strings returned in nested values", () => {
    const doc = new LoroDoc();
    const list = doc.getList("history");
    const map = list.insertContainer(0, new LoroMap());
    const text = map.setContainer("output", new LoroText());
    const output = "cid:999@999:Map undefined\nsecond line";
    text.insert(0, output);
    doc.commit();

    expect(isContainerId(text.id)).toBe(true);
    expect(isContainerId(output)).toBe(false);

    function normalize(container: Container): Value {
      if (container instanceof LoroText) {
        return container.toJSON();
      }

      if (container instanceof LoroMap) {
        const result: Record<string, Value> = {};
        for (const key of container.keys()) {
          const value = container.get(key) as Value | Container;
          result[key] = isContainer(value) ? normalize(value) : value;
        }
        return result;
      }

      if (container instanceof LoroList || container instanceof LoroMovableList) {
        const result: Value[] = [];
        for (let index = 0; index < container.length; index++) {
          const value = container.get(index) as Value | Container;
          result.push(isContainer(value) ? normalize(value) : value);
        }
        return result;
      }

      return container.toJSON();
    }

    expect(doc.toJsonWithReplacer((_key, value) => (
      isContainer(value) ? normalize(value) : value
    ))).toStrictEqual({
      history: [{ output }],
    });
  });

  it("handles __proto__ consistently as an own data property across fast and fallback toJSON paths", () => {
    const cases: Array<{ label: string; value: Value }> = [
      { label: "scalar", value: 1 },
      { label: "object", value: { polluted: true, nested: 42 } },
    ];
    for (const { label, value } of cases) {
      const doc = new LoroDoc();
      const map = doc.getMap("m");
      map.set("__proto__", value);
      map.set("normal", "ok");
      doc.commit();

      const fastDocJson = doc.toJSON() as any;
      const fastMapJson = map.toJSON() as any;
      expect(Object.prototype.hasOwnProperty.call(fastDocJson.m, "__proto__"), `${label} fast doc`).toBe(true);
      expect(Object.prototype.hasOwnProperty.call(fastMapJson, "__proto__"), `${label} fast map`).toBe(true);
      expect(Object.getPrototypeOf(fastDocJson.m), `${label} fast doc proto`).toBe(Object.prototype);
      expect(Object.getPrototypeOf(fastMapJson), `${label} fast map proto`).toBe(Object.prototype);
      expect(Object.getOwnPropertyDescriptor(fastDocJson.m, "__proto__")?.value).toStrictEqual(value);
      expect(Object.getOwnPropertyDescriptor(fastMapJson, "__proto__")?.value).toStrictEqual(value);

      // Adding an unrelated Binary or non-finite Double forces the fallback builder;
      // observable __proto__ ownership, descriptor, and prototype must stay identical.
      for (const fallbackField of [new Uint8Array([1, 2, 3]), Number.NaN, Number.POSITIVE_INFINITY]) {
        const doc2 = new LoroDoc();
        const map2 = doc2.getMap("m");
        map2.set("__proto__", value);
        map2.set("normal", "ok");
        map2.set("trigger", fallbackField);
        doc2.commit();

        const fbDocJson = doc2.toJSON() as any;
        const fbMapJson = map2.toJSON() as any;
        expect(Object.prototype.hasOwnProperty.call(fbDocJson.m, "__proto__"), `${label} fb doc`).toBe(true);
        expect(Object.prototype.hasOwnProperty.call(fbMapJson, "__proto__"), `${label} fb map`).toBe(true);
        expect(Object.getPrototypeOf(fbDocJson.m), `${label} fb doc proto`).toBe(Object.prototype);
        expect(Object.getPrototypeOf(fbMapJson), `${label} fb map proto`).toBe(Object.prototype);
        expect(Object.getOwnPropertyDescriptor(fbDocJson.m, "__proto__")?.value).toStrictEqual(value);
        expect(Object.getOwnPropertyDescriptor(fbMapJson, "__proto__")?.value).toStrictEqual(value);
      }

      // Root container literally named "__proto__" must also be an own data property.
      const rootProtoDoc = new LoroDoc();
      rootProtoDoc.getMap("__proto__").set("k", 1);
      rootProtoDoc.getMap("other").set("bin", new Uint8Array([9]));
      rootProtoDoc.commit();
      const rootJson = rootProtoDoc.toJSON() as any;
      expect(Object.prototype.hasOwnProperty.call(rootJson, "__proto__")).toBe(true);
      expect(Object.getPrototypeOf(rootJson)).toBe(Object.prototype);
      expect(Object.getOwnPropertyDescriptor(rootJson, "__proto__")?.value).toStrictEqual({ k: 1 });
    }
  });

  it("preserves identical Map key order across hot, cold, fast, and fallback doc/container toJSON paths", () => {
    const doc = new LoroDoc();
    const root = doc.getMap("root");
    const nested = root.setContainer("nested", new LoroMap());
    for (const k of ["b", "d", "a", "z", "q", "n", "gone"]) {
      nested.set(k, k === "a" ? { x: 1, y: 2 } : k);
    }
    nested.delete("gone");
    doc.commit();

    const snapshot = doc.export({ mode: "snapshot" });
    const coldDoc = new LoroDoc();
    coldDoc.import(snapshot);

    const fbDoc = new LoroDoc();
    fbDoc.import(snapshot);
    fbDoc.getMap("bin").set("bytes", new Uint8Array([1, 2]));
    fbDoc.commit();

    const expectedKeys = Object.keys((doc.getDeepValueWithID() as any).root.value.nested.value);
    const hotDocJson = doc.toJSON() as any;
    const coldDocJson = coldDoc.toJSON() as any;
    const fbDocJson = fbDoc.toJSON() as any;
    for (const obj of [hotDocJson.root.nested, nested.toJSON() as any, coldDocJson.root.nested, fbDocJson.root.nested]) {
      expect(Object.keys(obj)).toStrictEqual(expectedKeys);
    }
    expect(Object.keys(hotDocJson.root.nested.a)).toStrictEqual(Object.keys(fbDocJson.root.nested.a));
    expect(JSON.stringify(hotDocJson.root.nested)).toBe(JSON.stringify(fbDocJson.root.nested));
  });

  it("matches getDeepValueWithID() key order on independent container toJSON() at exact capacity boundaries (hot, cold, and fallback)", () => {
    const fillMapWithChild = (m: LoroMap, withBinary: boolean) => {
      for (const k of ["b", "d", "a", "z", "q", "gone"]) {
        m.set(k, k);
      }
      m.delete("gone");
      m.set(withBinary ? "bin" : "n", withBinary ? new Uint8Array([1, 2]) : "n");
      m.setContainer("child", new LoroMap()).set("v", 1);
    };

    const doc = new LoroDoc();
    fillMapWithChild(doc.getMap("rootMap"), false);
    fillMapWithChild(doc.getMap("m7Fallback"), true);
    const m3 = doc.getMap("m3");
    m3.set("z", 1);
    m3.set("a", 2);
    m3.setContainer("child", new LoroMap()).set("y", 3);
    fillMapWithChild(doc.getList("list").insertContainer(0, new LoroMap()), false);
    fillMapWithChild(doc.getMovableList("movableList").insertContainer(0, new LoroMap()), false);
    fillMapWithChild(doc.getTree("tree").createNode().data, false);
    doc.commit();

    const cold = new LoroDoc();
    cold.import(doc.export({ mode: "snapshot" }));

    const deep = doc.getDeepValueWithID() as any;
    const expectedContainer7 = Object.keys(deep.rootMap.value);
    const expectedFallback7 = Object.keys(deep.m7Fallback.value);
    const expectedM3 = Object.keys(deep.m3.value);
    const expectedDoc7 = Object.keys((doc.toJSON() as any).rootMap);
    expect(expectedContainer7.length).toBe(7);
    expect(expectedFallback7.length).toBe(7);
    expect(expectedM3.length).toBe(3);

    for (const d of [doc, cold]) {
      const docJson = d.toJSON() as any;
      expect(Object.keys(docJson.rootMap)).toStrictEqual(expectedDoc7);
      expect(Object.keys(docJson.list[0])).toStrictEqual(expectedDoc7);
      expect(Object.keys(docJson.movableList[0])).toStrictEqual(expectedDoc7);
      expect(Object.keys(docJson.tree[0].meta)).toStrictEqual(expectedDoc7);

      expect(Object.keys(d.getMap("rootMap").toJSON() as any)).toStrictEqual(expectedContainer7);
      expect(Object.keys((d.getList("list").toJSON() as any)[0])).toStrictEqual(expectedContainer7);
      expect(Object.keys((d.getMovableList("movableList").toJSON() as any)[0])).toStrictEqual(expectedContainer7);
      expect(Object.keys((d.getTree("tree").toJSON() as any)[0].meta)).toStrictEqual(expectedContainer7);
      expect(Object.keys(d.getMap("m7Fallback").toJSON() as any)).toStrictEqual(expectedFallback7);
      expect(Object.keys(d.getMap("m3").toJSON() as any)).toStrictEqual(expectedM3);
    }
  });

  it("defines own properties on fallback even when Object.prototype properties are non-writable", () => {
    const origToStringDesc = Object.getOwnPropertyDescriptor(
      Object.prototype,
      "toString",
    )!;
    Object.defineProperty(Object.prototype, "toString", {
      ...origToStringDesc,
      writable: false,
    });
    try {
      const docFast = new LoroDoc();
      const mFast = docFast.getMap("m");
      mFast.set("toString", "kept");
      docFast.commit();

      const docFb = new LoroDoc();
      const mFb = docFb.getMap("m");
      mFb.set("toString", "kept");
      mFb.set("bin", new Uint8Array([1, 2, 3]));
      docFb.commit();

      const fastDocJson = docFast.toJSON() as any;
      const fastMapJson = mFast.toJSON() as any;
      const fbDocJson = docFb.toJSON() as any;
      const fbMapJson = mFb.toJSON() as any;

      expect(Object.prototype.hasOwnProperty.call(fastDocJson.m, "toString")).toBe(true);
      expect(Object.prototype.hasOwnProperty.call(fastMapJson, "toString")).toBe(true);
      expect(Object.prototype.hasOwnProperty.call(fbDocJson.m, "toString")).toBe(true);
      expect(Object.prototype.hasOwnProperty.call(fbMapJson, "toString")).toBe(true);
      expect(fbDocJson.m.toString).toBe("kept");
      expect(fbMapJson.toString).toBe("kept");
    } finally {
      Object.defineProperty(Object.prototype, "toString", origToStringDesc);
    }
  });

  it("propagates JS exceptions from toJSON fallback instead of trapping WASM", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("m");
    map.set("__proto__", 1);
    map.set("bin", new Uint8Array([7]));
    const list = doc.getList("l");
    list.push({ ["__proto__"]: 1, bin: new Uint8Array([8]) } as any);
    const ml = doc.getMovableList("ml");
    ml.push({ ["__proto__"]: 1, bin: new Uint8Array([9]) } as any);
    const tree = doc.getTree("t");
    const node = tree.createNode();
    node.data.set("__proto__", 1);
    node.data.set("bin", new Uint8Array([10]));
    doc.commit();

    const origDefineProperty = Object.defineProperty;
    (Object as any).defineProperty = function (
      target: any,
      prop: PropertyKey,
      descriptor: PropertyDescriptor,
    ) {
      if (prop === "__proto__") {
        throw new Error("define denied");
      }
      return origDefineProperty.call(Object, target, prop, descriptor);
    };
    try {
      expect(() => doc.toJSON()).toThrow("define denied");
      expect(() => map.toJSON()).toThrow("define denied");
      expect(() => list.toJSON()).toThrow("define denied");
      expect(() => ml.toJSON()).toThrow("define denied");
      expect(() => tree.toJSON()).toThrow("define denied");
    } finally {
      (Object as any).defineProperty = origDefineProperty;
    }

    // Instance stays usable after catching the JS exception.
    expect((doc.toJSON() as any).m.bin).toStrictEqual(new Uint8Array([7]));
    expect((map.toJSON() as any).bin).toStrictEqual(new Uint8Array([7]));
  });

  it("allows re-entrant doc reads from Object.defineProperty during toJSON fallback without deadlocking DocState", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("m");
    map.set("ordinary", "hello");
    map.set("bin", new Uint8Array([1, 2, 3]));
    doc.commit();

    const origDefineProperty = Object.defineProperty;
    let reentrantRead: unknown;
    (Object as any).defineProperty = function (
      target: any,
      prop: PropertyKey,
      descriptor: PropertyDescriptor,
    ) {
      if (prop === "ordinary") {
        reentrantRead = map.get("ordinary");
      }
      return origDefineProperty.call(Object, target, prop, descriptor);
    };
    try {
      const json = doc.toJSON() as any;
      expect(json.m.ordinary).toBe("hello");
      expect(json.m.bin).toStrictEqual(new Uint8Array([1, 2, 3]));
      expect(reentrantRead).toBe("hello");
    } finally {
      (Object as any).defineProperty = origDefineProperty;
    }
  });
});

describe("JS interop safety & JsonSchema undefined/edge inputs", () => {
  it("rejects sparse JS arrays without capacity-overflow panics", () => {
    const doc = new LoroDoc();
    const text = doc.getText("t");
    text.insert(0, "ok");
    doc.commit();

    const sparseRoots = new Array(200_000_000) as unknown as string[];
    expect(() => doc.toContainerTree({ roots: sparseRoots })).toThrow(
      /roots entries must be strings/,
    );
    expect(() => doc.toContainerTreeJson({ roots: sparseRoots })).toThrow(
      /roots entries must be strings/,
    );

    const sparseDelta = new Array(100_000_000) as any;
    expect(() => text.applyDelta(sparseDelta)).toThrow(/Expected an object/);

    expect(() =>
      doc.importJsonUpdates({
        schema_version: 1,
        start_version: new Map(),
        peers: null as any,
        changes: new Array(100_000_000) as any,
      }),
    ).toThrow(/Invalid change/);

    // Also test oversized JSON array length inside a change op value.
    expect(() =>
      doc.importJsonUpdates({
        schema_version: 1,
        start_version: new Map(),
        peers: undefined,
        changes: [
          {
            id: "0@1",
            timestamp: 0,
            deps: [],
            lamport: 0,
            msg: null,
            ops: [
              {
                container: "cid:root-list:List",
                counter: 0,
                content: {
                  type: "insert",
                  pos: 0,
                  value: new Array(200_000_000),
                },
              },
            ],
          },
        ],
      } as any),
    ).toThrow(/array length exceeds limit/);

    expect(text.toString()).toBe("ok");
    text.free();
    doc.free();
  });

  it("releases WasmRefCell borrows when JS getters or Proxies throw", () => {
    const doc = new LoroDoc();
    const text = doc.getText("t");
    text.insert(0, "hi");
    doc.commit();

    const throwingDelta: any = [];
    Object.defineProperty(throwingDelta, 0, {
      enumerable: true,
      get() {
        throw new Error("boom index");
      },
    });
    expect(() => text.applyDelta(throwingDelta)).toThrow("boom index");
    expect(text.toDelta()).toStrictEqual([{ insert: "hi" }]);

    const throwingAttrs = {};
    Object.defineProperty(throwingAttrs, "bold", {
      enumerable: true,
      get() {
        throw new Error("boom attr");
      },
    });
    expect(() =>
      text.applyDelta([{ insert: "x", attributes: throwingAttrs } as any]),
    ).toThrow("boom attr");
    text.push("!");
    expect(text.toString()).toBe("hi!");

    const throwingRoots: any[] = [undefined];
    Object.defineProperty(throwingRoots, 0, {
      enumerable: true,
      get() {
        throw new Error("boom root");
      },
    });
    expect(() => doc.toContainerTree({ roots: throwingRoots as any })).toThrow(
      "boom root",
    );
    expect(() =>
      doc.toContainerTreeJson({ roots: throwingRoots as any }),
    ).toThrow("boom root");

    const badSchema = {
      schema_version: 1,
      start_version: new Map(),
      peers: null,
      changes: [],
    } as any;
    Object.defineProperty(badSchema, "extra", {
      enumerable: true,
      get() {
        throw new Error("boom schema");
      },
    });
    expect(() => doc.importJsonUpdates(badSchema)).toThrow("boom schema");

    const badMapProxy = new Proxy(new Map(), {
      get(target, prop, receiver) {
        if (prop === "entries") {
          throw new Error("boom map entries");
        }
        return Reflect.get(target, prop, receiver);
      },
    });
    expect(() =>
      doc.importJsonUpdates({
        schema_version: 1,
        start_version: badMapProxy,
        peers: null,
        changes: [],
      } as any),
    ).toThrow("boom map entries");

    text.free();
    doc.free();
  });

  it("accepts JsonSchema JS objects with undefined fields and rejects non-ASCII fractional_index cleanly", () => {
    const doc = new LoroDoc();
    doc.configTextStyle({ bold: { expand: "after" } });
    doc.importJsonUpdates({
      schema_version: 1,
      start_version: new Map(),
      peers: undefined,
      changes: [
        {
          id: "0@1",
          timestamp: 0,
          deps: [],
          lamport: 0,
          msg: undefined,
          ops: [
            {
              container: "cid:root-tree:Tree",
              counter: 0,
              content: {
                type: "create",
                target: "0@1",
                parent: undefined,
                fractional_index: "80",
              },
            },
            {
              container: "cid:root-tree:Tree",
              counter: 1,
              content: {
                type: "move",
                target: "0@1",
                parent: undefined,
                fractional_index: undefined,
              },
            },
            {
              container: "cid:root-map:Map",
              counter: 2,
              content: {
                type: "insert",
                key: "empty",
                value: undefined,
              },
            },
            {
              container: "cid:root-text:Text",
              counter: 3,
              content: {
                type: "insert",
                pos: 0,
                text: "ab",
              },
            },
            {
              container: "cid:root-text:Text",
              counter: 5,
              content: {
                type: "mark",
                start: 0,
                end: 2,
                style_key: "bold",
                style_value: undefined,
                info: 1,
              },
            },
            {
              container: "cid:root-movable:MovableList",
              counter: 6,
              content: {
                type: "insert",
                pos: 0,
                value: [1],
              },
            },
            {
              container: "cid:root-movable:MovableList",
              counter: 7,
              content: {
                type: "set",
                elem_id: "L6@1",
                value: undefined,
              },
            },
          ],
        },
      ],
    } as any);

    expect(doc.getMap("map").get("empty")).toBeNull();
    expect(doc.getMovableList("movable").get(0)).toBeNull();
    expect(doc.getTree("tree").nodes().length).toBe(1);
    expect(doc.getText("text").toString()).toBe("ab");

    // Non-ASCII even-byte-length string in fractional_index must return Err, not trap WASM.
    expect(() =>
      doc.importJsonUpdates({
        schema_version: 1,
        start_version: new Map(),
        peers: undefined,
        changes: [
          {
            id: "0@2",
            timestamp: 0,
            deps: [],
            lamport: 0,
            msg: undefined,
            ops: [
              {
                container: "cid:root-tree:Tree",
                counter: 0,
                content: {
                  type: "create",
                  target: "0@2",
                  parent: undefined,
                  fractional_index: "aéb",
                },
              },
            ],
          },
        ],
      } as any),
    ).toThrow(/fractional index/);

    expect(doc.getTree("tree").nodes().length).toBe(1);
    doc.free();
  });

  it("does not invoke Number.prototype.toString while holding Rust locks", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("m");
    map.set("x", 1.5);
    map.set("i", 42);
    doc.commit();

    const orig = Number.prototype.toString;
    let called = false;
    Number.prototype.toString = function (...args: any[]) {
      called = true;
      map.set("reenter", 1);
      return orig.apply(this, args as any);
    };
    try {
      expect(doc.toJSON()).toStrictEqual({ m: { x: 1.5, i: 42 } });
      expect(JSON.parse(doc.toContainerTreeJson())).toStrictEqual(
        doc.toContainerTree(),
      );
      expect(called).toBe(false);
    } finally {
      Number.prototype.toString = orig;
    }

    map.set("after", 2);
    doc.commit();
    expect(doc.toJSON()).toStrictEqual({ m: { x: 1.5, i: 42, after: 2 } });
    map.free();
    doc.free();
  });

  it("preserves non-finite floats in exportJsonUpdates and exportJsonInIdSpan", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const m = doc.getMap("m");
    m.set("inf", Infinity);
    m.set("ninf", -Infinity);
    m.set("nan", NaN);
    m.set("neg0", -0);
    doc.commit();

    const exported = doc.exportJsonUpdates() as any;
    expect(exported.changes[0].msg).toBeNull();
    const exportedVals = Object.fromEntries(
      exported.changes[0].ops.map((op: any) => [
        op.content.key,
        op.content.value,
      ]),
    );
    expect(exportedVals.inf).toBe(Infinity);
    expect(exportedVals.ninf).toBe(-Infinity);
    expect(Number.isNaN(exportedVals.nan)).toBe(true);

    const spanChanges = doc.exportJsonInIdSpan({
      peer: "1",
      counter: 0,
      length: 4,
    }) as any[];
    expect(spanChanges).toHaveLength(1);
    expect(spanChanges[0].msg).toBeUndefined();
    const spanVals = Object.fromEntries(
      spanChanges[0].ops.map((op: any) => [op.content.key, op.content.value]),
    );
    expect(spanVals.inf).toBe(Infinity);
    expect(spanVals.ninf).toBe(-Infinity);
    expect(Number.isNaN(spanVals.nan)).toBe(true);
    doc.free();
  });

  it("preserves getOpsInChange Future/Unknown shapes and accepts Uint8Array in UnknownOp.data", () => {
    const schema = {
      schema_version: 1,
      start_version: new Map(),
      peers: ["1"],
      changes: [
        {
          id: "0@0",
          timestamp: 0,
          deps: [],
          lamport: 0,
          msg: null,
          ops: [
            {
              container: "cid:root-map:Map",
              counter: 0,
              content: {
                type: "insert",
                key: "secret",
                value: "redact-me",
              },
            },
            {
              container: "cid:root-unknown:Unknown(99)",
              counter: 1,
              content: {
                type: "unknown",
                prop: 7,
                value_type: "Unknown",
                value: { kind: 99, data: new Uint8Array([1, 2, 3]) },
              },
            },
            {
              container: "cid:root-unknown:Unknown(99)",
              counter: 2,
              content: {
                type: "unknown",
                prop: 8,
                value_type: "loro_value",
                value: { bin: new Uint8Array([4, 5]), nil: null },
              },
            },
          ],
        },
      ],
    } as any;

    // Non-overlapping range redacts the map op while preserving UnknownOp Uint8Array data.
    const redacted = redactJsonUpdates(schema, { "1": [0, 1] }) as any;
    expect(redacted.changes[0].ops[0].content.value).toBeNull();
    expect(redacted.changes[0].ops[1].content.value).toStrictEqual({
      kind: 99,
      data: [1, 2, 3],
    });
    expect(() => redactJsonUpdates(schema, { "1": [1, 2] })).toThrow(
      /unknown operation type/,
    );

    const doc = new LoroDoc();
    doc.importJsonUpdates(schema);
    const ops = doc.getOpsInChange({ peer: "1", counter: 0 }) as any[];
    expect(ops).toHaveLength(3);

    const unknownOwned = ops[1].content.Unknown.value;
    expect(unknownOwned instanceof Map).toBe(false);
    expect(unknownOwned).toStrictEqual({
      value_type: "Unknown",
      value: { kind: 99, data: [1, 2, 3] },
    });

    const loroValOwned = ops[2].content.Unknown.value;
    expect(loroValOwned instanceof Map).toBe(false);
    expect(loroValOwned.value_type).toBe("loro_value");
    expect(loroValOwned.value instanceof Map).toBe(true);
    expect(loroValOwned.value.get("bin")).toBe("🦜:binary:BAU=");
    expect(loroValOwned.value.get("nil")).toBeUndefined();
    doc.free();
  });

  it("releases WasmRefCell borrows when applyDiff or redactJsonUpdates throws", () => {
    const doc = new LoroDoc();
    const map = doc.getMap("m");
    map.set("k", "v");
    doc.commit();

    const throwingMapDiff = {};
    Object.defineProperty(throwingMapDiff, "bad", {
      enumerable: true,
      get() {
        throw new Error("boom diff map");
      },
    });
    expect(() =>
      doc.applyDiff([[map.id, { type: "map", updated: throwingMapDiff }]]),
    ).toThrow("boom diff map");

    const throwingListArr: any[] = [];
    Object.defineProperty(throwingListArr, 0, {
      enumerable: true,
      get() {
        throw new Error("boom diff list");
      },
    });
    const list = doc.getList("l");
    expect(() =>
      doc.applyDiff([
        [list.id, { type: "list", diff: [{ insert: throwingListArr }] }],
      ]),
    ).toThrow("boom diff list");

    const exported = doc.exportJsonUpdates();
    const throwingRange = {};
    Object.defineProperty(throwingRange, "1", {
      enumerable: true,
      get() {
        throw new Error("boom version range");
      },
    });
    expect(() =>
      redactJsonUpdates(exported, throwingRange as any),
    ).toThrow("boom version range");

    list.free();
    map.free();
    doc.free();
  });

  it("rejects out-of-safe-range i64 on exportJsonUpdates/exportJsonInIdSpan and accepts safe edges and -0 in JsonSchema", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const safeJson = JSON.stringify({
      schema_version: 1,
      start_version: {},
      peers: ["1"],
      changes: [
        {
          id: "0@0",
          timestamp: 100,
          deps: [],
          lamport: 0,
          msg: null,
          ops: [
            {
              container: "cid:root-m:Map",
              counter: 0,
              content: { type: "insert", key: "max", value: 9007199254740991 },
            },
            {
              container: "cid:root-m:Map",
              counter: 1,
              content: { type: "insert", key: "min", value: -9007199254740991 },
            },
          ],
        },
      ],
    });
    doc.importJsonUpdates(safeJson);
    const exportedSafe = doc.exportJsonUpdates();
    expect((exportedSafe.changes[0].ops[0].content as any).value).toBe(9007199254740991);
    expect((exportedSafe.changes[0].ops[1].content as any).value).toBe(-9007199254740991);
    const spanSafe = doc.exportJsonInIdSpan({ peer: "1", counter: 0, length: 2 });
    expect((spanSafe[0].ops[0].content as any).value).toBe(9007199254740991);

    for (const unsafeVal of ["9007199254740993", "-9007199254740993"]) {
      const unsafeDoc = new LoroDoc();
      const rawJson = `{"schema_version":1,"start_version":{},"peers":["1"],"changes":[{"id":"0@0","timestamp":0,"deps":[],"lamport":0,"msg":null,"ops":[{"container":"cid:root-m:Map","counter":0,"content":{"type":"insert","key":"big","value":${unsafeVal}}}]}]}`;
      unsafeDoc.importJsonUpdates(rawJson);
      expect(() => unsafeDoc.exportJsonUpdates()).toThrow(
        /can't be represented as a JavaScript number/,
      );
      expect(() =>
        unsafeDoc.exportJsonInIdSpan({ peer: "1", counter: 0, length: 1 }),
      ).toThrow(/can't be represented as a JavaScript number/);
      unsafeDoc.free();
    }

    const negZeroDoc = new LoroDoc();
    const negZeroSchema = {
      schema_version: 1,
      start_version: {},
      peers: ["1"],
      changes: [
        {
          id: "0@0",
          timestamp: -0,
          deps: [],
          lamport: -0,
          msg: null,
          ops: [
            {
              container: "cid:root-t:Text",
              counter: -0,
              content: { type: "insert", pos: -0, text: "hi" },
            },
          ],
        },
      ],
    };
    negZeroDoc.importJsonUpdates(negZeroSchema as any);
    expect(negZeroDoc.toJSON().t).toBe("hi");
    const redacted = redactJsonUpdates(negZeroSchema as any, { "1": [0, 2] });
    expect((redacted.changes[0].ops[0].content as any).text).toBe("\uFFFD\uFFFD");
    negZeroDoc.free();
    doc.free();
  });

  it("keeps BigInt types for usize/isize fields in getOpsInChange", () => {
    const doc = new LoroDoc();
    doc.setPeerId("1");
    const text = doc.getText("text");
    text.insert(0, "hello");
    doc.commit();
    text.delete(1, 2);
    doc.commit();

    const ops = doc.getOpsInChange({ peer: "1", counter: 0 }) as any[];
    const insertOp = ops.find((op) => op.content?.List?.Insert);
    const deleteOp = ops.find((op) => op.content?.List?.Delete);
    expect(typeof insertOp.content.List.Insert.pos).toBe("bigint");
    expect(insertOp.content.List.Insert.pos).toBe(0n);
    expect(typeof insertOp.content.List.Insert.slice.RawStr.unicode_len).toBe("bigint");
    expect(insertOp.content.List.Insert.slice.RawStr.unicode_len).toBe(5n);

    expect(typeof deleteOp.content.List.Delete.span.pos).toBe("bigint");
    expect(deleteOp.content.List.Delete.span.pos).toBe(1n);
    expect(typeof deleteOp.content.List.Delete.span.signed_len).toBe("bigint");
    expect(deleteOp.content.List.Delete.span.signed_len).toBe(2n);

    text.free();
    doc.free();
  });

  it("releases WasmRefCell borrows when applyDiff throws in outer array, text attributes, or tree diff", () => {
    const doc = new LoroDoc();
    const text = doc.getText("t");
    const tree = doc.getTree("tr");

    const throwingOuter: any[] = [];
    Object.defineProperty(throwingOuter, 0, {
      enumerable: true,
      get() {
        throw new Error("boom outer diff");
      },
    });
    expect(() => doc.applyDiff(throwingOuter)).toThrow("boom outer diff");
    doc.commit();

    const throwingAttr = {};
    Object.defineProperty(throwingAttr, "bold", {
      enumerable: true,
      get() {
        throw new Error("boom text attr");
      },
    });
    expect(() =>
      doc.applyDiff([
        [text.id, { type: "text", diff: [{ insert: "hi", attributes: throwingAttr }] }],
      ]),
    ).toThrow("boom text attr");
    doc.commit();

    const throwingTreeArr: any[] = [];
    Object.defineProperty(throwingTreeArr, 0, {
      enumerable: true,
      get() {
        throw new Error("boom tree diff");
      },
    });
    expect(() =>
      doc.applyDiff([[tree.id, { type: "tree", diff: throwingTreeArr }]]),
    ).toThrow("boom tree diff");
    doc.commit();

    tree.free();
    text.free();
    doc.free();
  });

  it("rejects objects with own Symbol properties in importJsonUpdates", () => {
    const doc = new LoroDoc();
    const sym = Symbol("k");
    const withSymbol = {
      schema_version: 1,
      start_version: { [sym]: 1 },
      peers: ["1"],
      changes: [],
    };
    expect(() => doc.importJsonUpdates(withSymbol as any)).toThrow(
      /symbol properties are not supported/,
    );
    doc.free();
  });
});
