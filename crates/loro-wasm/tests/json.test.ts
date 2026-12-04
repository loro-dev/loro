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

  it("preserves identical Object.keys order across fast and fallback toJSON paths", () => {
    const docFast = new LoroDoc();
    const mFast = docFast.getMap("m");
    mFast.set("b", 1);
    mFast.set("a", { x: 1, y: 2 });
    mFast.set("d", 3);
    docFast.commit();

    const docFallback = new LoroDoc();
    const mFallback = docFallback.getMap("m");
    mFallback.set("b", 1);
    mFallback.set("a", { x: 1, y: 2 });
    mFallback.set("d", 3);
    docFallback.getMap("binRoot").set("bin", new Uint8Array([1]));
    docFallback.commit();

    const fastDocKeys = Object.keys((docFast.toJSON() as any).m);
    const fbDocKeys = Object.keys((docFallback.toJSON() as any).m);
    const fastMapKeys = Object.keys(mFast.toJSON() as any);
    expect(fastDocKeys).toStrictEqual(fbDocKeys);
    expect(fastMapKeys).toStrictEqual(fbDocKeys);
    expect(fastDocKeys).toStrictEqual(["b", "d", "a"]);

    const fastNestedKeys = Object.keys((docFast.toJSON() as any).m.a);
    const fbNestedKeys = Object.keys((docFallback.toJSON() as any).m.a);
    expect(fastNestedKeys).toStrictEqual(fbNestedKeys);
  });

  it("preserves identical nested Map key order across hot, cold, fast, and fallback paths after deletes", () => {
    const doc = new LoroDoc();
    const root = doc.getMap("root");
    const nested = root.setContainer("nested", new LoroMap());
    for (const k of ["b", "d", "a", "z", "q", "n", "gone"]) {
      nested.set(k, k);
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

    const hotFastKeys = Object.keys((doc.toJSON() as any).root.nested);
    const hotMapKeys = Object.keys(nested.toJSON() as any);
    const coldFastKeys = Object.keys((coldDoc.toJSON() as any).root.nested);
    const fallbackKeys = Object.keys((fbDoc.toJSON() as any).root.nested);
    expect(hotFastKeys).toStrictEqual(hotMapKeys);
    expect(hotFastKeys).toStrictEqual(coldFastKeys);
    expect(hotFastKeys).toStrictEqual(fallbackKeys);
    expect(JSON.stringify((doc.toJSON() as any).root.nested)).toBe(
      JSON.stringify((fbDoc.toJSON() as any).root.nested),
    );
  });

  it("preserves main's independent container toJSON() key order with child containers across Map, List, MovableList, and Tree meta", () => {
    const fillMapWithChild = (m: LoroMap) => {
      for (const k of ["b", "d", "a", "z", "q", "n", "gone"]) {
        m.set(k, k);
      }
      m.delete("gone");
      const child = m.setContainer("child", new LoroMap());
      child.set("v", 1);
    };

    const doc = new LoroDoc();
    const rootMap = doc.getMap("rootMap");
    fillMapWithChild(rootMap);
    const list = doc.getList("list");
    const listMap = list.insertContainer(0, new LoroMap());
    fillMapWithChild(listMap);
    const movableList = doc.getMovableList("movableList");
    const mlMap = movableList.insertContainer(0, new LoroMap());
    fillMapWithChild(mlMap);
    const tree = doc.getTree("tree");
    const node = tree.createNode();
    fillMapWithChild(node.data);
    doc.commit();

    const expectedContainerOrder = ["b", "q", "a", "z", "d", "child", "n"];
    const expectedDocOrder = ["n", "b", "d", "z", "child", "q", "a"];

    expect(Object.keys(rootMap.toJSON() as any)).toStrictEqual(expectedContainerOrder);
    expect(Object.keys((list.toJSON() as any)[0])).toStrictEqual(expectedContainerOrder);
    expect(Object.keys((movableList.toJSON() as any)[0])).toStrictEqual(expectedContainerOrder);
    expect(Object.keys((tree.toJSON() as any)[0].meta)).toStrictEqual(expectedContainerOrder);

    const hotDocJson = doc.toJSON() as any;
    expect(Object.keys(hotDocJson.rootMap)).toStrictEqual(expectedDocOrder);
    expect(Object.keys(hotDocJson.list[0])).toStrictEqual(expectedDocOrder);
    expect(Object.keys(hotDocJson.movableList[0])).toStrictEqual(expectedDocOrder);
    expect(Object.keys(hotDocJson.tree[0].meta)).toStrictEqual(expectedDocOrder);

    // Cold snapshot doc.toJSON() must keep the exact same order as hot doc.toJSON(),
    // and cold container toJSON() must keep the exact same order as hot container toJSON().
    const snap = doc.export({ mode: "snapshot" });
    const cold = new LoroDoc();
    cold.import(snap);
    const coldDocJson = cold.toJSON() as any;
    expect(Object.keys(coldDocJson.rootMap)).toStrictEqual(expectedDocOrder);
    expect(Object.keys(coldDocJson.list[0])).toStrictEqual(expectedDocOrder);
    expect(Object.keys(coldDocJson.movableList[0])).toStrictEqual(expectedDocOrder);
    expect(Object.keys(coldDocJson.tree[0].meta)).toStrictEqual(expectedDocOrder);
    expect(Object.keys(cold.getMap("rootMap").toJSON() as any)).toStrictEqual(
      expectedContainerOrder,
    );
    expect(Object.keys((cold.getList("list").toJSON() as any)[0])).toStrictEqual(
      expectedContainerOrder,
    );
    expect(Object.keys((cold.getMovableList("movableList").toJSON() as any)[0])).toStrictEqual(
      expectedContainerOrder,
    );
    expect(Object.keys((cold.getTree("tree").toJSON() as any)[0].meta)).toStrictEqual(
      expectedContainerOrder,
    );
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

  it("preserves deep-value key order on independent container toJSON in fallback and at len=3 boundary (hot and cold)", () => {
    const doc = new LoroDoc();
    // 7-key map with Binary (forces fallback) + child container -> hits len=7 boundary
    const m7 = doc.getMap("m7");
    for (const k of ["b", "d", "a", "z", "q", "gone"]) m7.set(k, k);
    m7.delete("gone");
    m7.set("bin", new Uint8Array([1, 2]));
    m7.setContainer("child", new LoroMap()).set("x", 1);

    // 3-key map with child container -> hits len=3 boundary
    const m3 = doc.getMap("m3");
    m3.set("z", 1);
    m3.set("a", 2);
    m3.setContainer("child", new LoroMap()).set("y", 3);
    doc.commit();

    const cold = new LoroDoc();
    cold.import(doc.export({ mode: "snapshot" }));

    const deepWithId = doc.getDeepValueWithID() as any;
    const expectedM7 = Object.keys(deepWithId.m7.value);
    const expectedM3 = Object.keys(deepWithId.m3.value);
    expect(expectedM7.length).toBe(7);
    expect(expectedM3.length).toBe(3);
    for (const d of [doc, cold]) {
      expect(Object.keys(d.getMap("m7").toJSON() as any)).toStrictEqual(expectedM7);
      expect(Object.keys(d.getMap("m3").toJSON() as any)).toStrictEqual(expectedM3);
    }
  });
});
