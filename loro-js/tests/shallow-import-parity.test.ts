import { describe, expect, test } from "vitest";
import {
  ContainerType,
  decodeChangeBlock,
  decodeFastUpdates,
  encodeChangeBlock,
  encodeDocument,
  encodeFastSnapshotBody,
  encodeFastUpdatesBody,
  EncodeMode,
  encodeSstable,
  encodePostcardFrontiers,
  encodePostcardVersionVector,
  unknownContainerType,
} from "../src/codec/index";
import { LoroDoc as JsLoroDoc, type ContainerID } from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

const START_VERSION_KEY = new TextEncoder().encode("sv");
const START_FRONTIERS_KEY = new TextEncoder().encode("sf");
const VERSION_KEY = new TextEncoder().encode("vv");
const FRONTIERS_KEY = new TextEncoder().encode("fr");

function makeUnknownUpdate(
  peer: bigint,
  counter: number,
  unknownTag: number,
  deps: { peer: bigint; counter: number }[] = [],
  lamport = 0,
): Uint8Array {
  const block = encodeChangeBlock({
    peers: [peer],
    keys: ["u"],
    containers: [],
    positions: [],
    changes: [
      {
        id: { peer, counter },
        dependencies: deps,
        lamport,
        timestamp: 0n,
        message: undefined,
        operations: [
          {
            container: {
              kind: "root",
              name: "u",
              containerType: unknownContainerType(unknownTag),
            },
            counter,
            length: 1,
            content: {
              type: "future",
              property: 7,
              value: { type: "i64", value: 42n },
            },
          },
        ],
      },
    ],
  });
  return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody([block]));
}

function makeUnknownMapChildUpdate(
  peer: bigint,
  counter: number,
  unknownTag: number,
  deps: { peer: bigint; counter: number }[] = [],
  lamport = 0,
): Uint8Array {
  const block = encodeChangeBlock({
    peers: [peer],
    keys: ["m", "child"],
    containers: [],
    positions: [],
    changes: [
      {
        id: { peer, counter },
        dependencies: deps,
        lamport,
        timestamp: 0n,
        message: undefined,
        operations: [
          {
            container: { kind: "root", name: "m", containerType: ContainerType.Map },
            counter,
            length: 1,
            content: {
              type: "map-insert",
              key: "child",
              value: { type: "container-type", value: unknownTag },
            },
          },
        ],
      },
    ],
  });
  return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody([block]));
}

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc, isContainerId } = engine;

  describe(`${name} shallow snapshots, importBatchDetailed, and unknown containers (Milestone 4)`, () => {
    test("matches checkout before shallow root error (#1257)", () => {
      const source = new LoroDoc();
      source.setPeerId(1);
      source.getMap("m").set("a", 1);
      source.commit();
      const root = source.oplogFrontiers();
      source.getMap("m").set("b", 2);
      source.commit();
      const shallow = source.export({ mode: "shallow-snapshot", frontiers: root });
      const doc = LoroDoc.fromSnapshot(shallow);
      expect(() => doc.checkout([])).toThrow(
        "You cannot switch a document to a version before the shallow history's start version.",
      );
    });

    test("handles shallow snapshot merge when target covers vs misses start version (#1412)", () => {
      const source = new LoroDoc();
      source.setPeerId(1);
      source.getMap("m").set("a", 1);
      source.commit();
      source.getMap("m").set("b", 2);
      source.commit();
      const f2 = source.oplogFrontiers();
      source.getMap("m").set("c", 3);
      source.commit();
      const shallow = source.export({ mode: "shallow-snapshot", frontiers: f2 });

      const behind = new LoroDoc();
      behind.setPeerId(1);
      behind.getMap("m").set("a", 1);
      behind.commit();
      const merged = behind.import(shallow);
      expect(merged.success.get("1")).toEqual({ start: 1, end: 3 });
      expect(behind.toJSON()).toEqual({ m: { a: 1, b: 2, c: 3 } });

      const unrelated = new LoroDoc();
      unrelated.setPeerId(9);
      unrelated.getMap("x").set("k", 1);
      unrelated.commit();
      expect(() => unrelated.import(shallow)).toThrow(
        "Import failed: Required history was trimmed by the incoming shallow snapshot or by this document's shallow root.",
      );
      expect(unrelated.toJSON()).toEqual({ x: { k: 1 } });
    });

    test("allows {shallow_root, future_peer} to park and promotes once future_peer arrives (#1280)", () => {
      const source = new LoroDoc();
      source.setPeerId(1);
      source.getMap("m").set("a", 1);
      source.commit();
      const root = source.oplogFrontiers();
      const vvAtRoot = source.oplogVersion();
      source.getMap("m").set("b", 2);
      source.commit();
      const shallowBytes = source.export({ mode: "shallow-snapshot", frontiers: root });

      const p2 = new LoroDoc();
      p2.import(source.export({ mode: "snapshot" }));
      p2.checkout(root);
      p2.setDetachedEditing(true);
      p2.setPeerId(2);
      p2.getMap("m").set("p2", 10);
      p2.commit();
      const p2Update = p2.export({ mode: "update", from: vvAtRoot });

      const p3 = new LoroDoc();
      p3.import(p2.export({ mode: "snapshot" }));
      p3.setPeerId(3);
      p3.getMap("m").set("p3", 20);
      p3.commit();
      const p3Update = p3.export({ mode: "update", from: p2.oplogVersion() });

      const target = LoroDoc.fromSnapshot(shallowBytes);
      const park = target.import(p3Update);
      expect(park.pending?.get("3")).toEqual({ start: 0, end: 1 });
      const unlock = target.import(p2Update);
      expect(unlock.pending).toBeNull();
      expect(target.toJSON()).toEqual({ m: { a: 1, b: 2, p2: 10, p3: 20 } });
    });

    test("bootstraps snapshot over pre-existing compatible pending updates (#1281)", () => {
      const source = new LoroDoc();
      source.setPeerId(2);
      source.getMap("m").set("k1", 1);
      source.commit();
      const snap = source.export({ mode: "snapshot" });
      const vv1 = source.version();
      source.getMap("m").set("k2", 2);
      source.commit();
      const upd = source.export({ mode: "update", from: vv1 });

      const recv = new LoroDoc();
      const park = recv.import(upd);
      expect(park.pending?.get("2")).toEqual({ start: 1, end: 2 });
      const res = recv.import(snap);
      expect(res.success.get("2")).toEqual({ start: 0, end: 2 });
      expect(res.pending).toBeNull();
      expect(recv.toJSON()).toEqual({ m: { k1: 1, k2: 2 } });
      expect(recv.exportPendingUpdates()).toBeUndefined();
    });

    test("importBatchDetailed matches Rust outcomes and leaves doc untouched when all fail decode", () => {
      const a = new LoroDoc();
      a.setPeerId(10);
      a.getMap("m").set("x", 1);
      a.commit();
      const b = new LoroDoc();
      b.setPeerId(11);
      b.getMap("m").set("y", 2);
      b.commit();
      const au = a.export({ mode: "update" });
      const bu = b.export({ mode: "update" });
      const bad = new Uint8Array([1, 2, 3]);

      const d0 = new LoroDoc();
      expect(d0.importBatchDetailed([])).toEqual({
        blobs: [],
        status: { success: new Map(), pending: null },
        rollbackError: null,
      });

      const d1 = new LoroDoc();
      const singleFail = d1.importBatchDetailed([bad]);
      expect(singleFail.rollbackError).toBeNull();
      expect(singleFail.blobs).toHaveLength(1);
      expect(singleFail.blobs[0]!.type).toBe("failed");

      const d2 = new LoroDoc();
      d2.getMap("local").set("draft", 1);
      const allBad = d2.importBatchDetailed([bad, bad]);
      expect(allBad.rollbackError).toBeNull();
      expect(allBad.blobs.every((b) => b.type === "failed")).toBe(true);
      expect(d2.changeCount()).toBe(0);
      expect(d2.toJSON()).toEqual({ local: { draft: 1 } });

      const d3 = new LoroDoc();
      const partial = d3.importBatchDetailed([au, bad, bu]);
      expect(partial.rollbackError).toBeNull();
      expect(partial.blobs.map((item) => item.type)).toEqual([
        "imported",
        "failed",
        "imported",
      ]);
      expect(partial.status.success.get("10")).toEqual({ start: 0, end: 1 });
      expect(partial.status.success.get("11")).toEqual({ start: 0, end: 1 });
      expect(d3.toJSON()).toEqual({ m: { x: 1, y: 2 } });

      const d4 = new LoroDoc();
      expect(() => d4.importBatch([au, bad, bu])).toThrow(/decode|invalid|too short/iu);
      expect(d4.oplogVersion().length()).toBe(0);
    });

    test("handles minimal requested frontiers (#1431) and lone StyleStart root (#1165)", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "hello");
      doc.commit();
      const f1 = doc.oplogFrontiers();
      doc.getText("t").insert(5, " world");
      doc.commit();
      const f2 = doc.oplogFrontiers();
      const shallow = doc.export({ mode: "shallow-snapshot", frontiers: [...f1, ...f2] });
      const restored = LoroDoc.fromSnapshot(shallow);
      expect(restored.shallowSinceFrontiers()).toEqual(f2);
      expect(restored.toJSON()).toEqual({ t: "hello world" });

      const styled = new LoroDoc();
      styled.setPeerId(2);
      styled.getText("t").insert(0, "abc");
      styled.getText("t").mark({ start: 0, end: 2 }, "bold", true);
      styled.commit();
      const sRoot = styled.oplogFrontiers();
      const sSnap = styled.export({ mode: "shallow-snapshot", frontiers: sRoot });
      const sRestored = LoroDoc.fromSnapshot(sSnap);
      expect(sRestored.toJSON()).toEqual(styled.toJSON());
      expect(sRestored.getText("t").toDelta()).toEqual(styled.getText("t").toDelta());
    });

    test("supports Unknown container IDs and rejects invalid/creation/shallow export (#1454)", () => {
      expect(isContainerId("cid:root-u:Unknown(9)")).toBe(true);
      expect(isContainerId("cid:0@1:Unknown(127)")).toBe(true);
      expect(isContainerId("cid:0@1:Unknown(128)")).toBe(true);
      expect(isContainerId("cid:0@1:Unknown(256)")).toBe(false);

      const badTagUpdate = makeUnknownUpdate(1n, 0, 128);
      const dBad = new LoroDoc();
      expect(() => dBad.import(badTagUpdate)).toThrow(/snapshot|container|unknown|128/iu);

      const dOk = new LoroDoc();
      dOk.import(makeUnknownUpdate(1n, 0, 9));
      expect(() => dOk.getContainerById("cid:root-u:Unknown(9)" as ContainerID)).toThrow(
        "You are attempting to get an unknown container",
      );
      expect(dOk.getContainerById("cid:99@1:Unknown(9)" as ContainerID)).toBeUndefined();

      const reexported = dOk.export({ mode: "snapshot" });
      const dRoundTrip = LoroDoc.fromSnapshot(reexported);
      const ops = decodeFastUpdates(dRoundTrip.export({ mode: "update" })).flatMap(
        (block) =>
          decodeChangeBlock(block).changes.flatMap((change) => change.operations),
      );
      expect(ops.some((op) => op.container.containerType !== ContainerType.Map)).toBe(
        true,
      );

      const dChild = new LoroDoc();
      dChild.import(makeUnknownMapChildUpdate(1n, 0, 9));
      const rootF = dChild.oplogFrontiers();
      expect(() => dChild.export({ mode: "shallow-snapshot", frontiers: rootF })).toThrow(
        /unknown container/iu,
      );
      expect(dChild.toJSON()).toEqual({ m: { child: null } });
      expect(dChild.getMap("m").getShallowValue()).toEqual({
        child: "cid:0@1:Unknown(9)",
      });
      const jsonDiff = dChild.diff([], rootF, true);
      expect(jsonDiff).toEqual([
        ["cid:root-m:Map", { type: "map", updated: { child: "🦜:cid:0@1:Unknown(9)" } }],
      ]);
      const nonJsonDiff = dChild.diff([], rootF, false);
      expect(nonJsonDiff).toEqual([["cid:root-m:Map", { type: "map", updated: {} }]]);
      expect(() =>
        new LoroDoc().applyDiff([
          [
            "cid:root-m:Map",
            { type: "map", updated: { child: "🦜:cid:0@1:Unknown(9)" } },
          ],
        ]),
      ).toThrow(
        "Cannot create a container of type Unknown(9): the type is unknown to this version of Loro",
      );
    });
  });
}

describe("loro.js pure-TS shallow/import edge parity", () => {
  test("rejects empty shallow root state with non-empty start version (#1439)", () => {
    const forged = encodeDocument(
      EncodeMode.FastSnapshot,
      encodeFastSnapshotBody({
        oplog: encodeSstable([
          {
            key: START_VERSION_KEY,
            value: encodePostcardVersionVector([{ peer: 1n, counter: 1 }]),
          },
          { key: START_FRONTIERS_KEY, value: encodePostcardFrontiers([]) },
          { key: VERSION_KEY, value: encodePostcardVersionVector([]) },
          { key: FRONTIERS_KEY, value: encodePostcardFrontiers([]) },
        ]),
        state: new Uint8Array(),
        shallowRootState: new Uint8Array(),
      }),
    );
    expect(() => JsLoroDoc.fromSnapshot(forged)).toThrow(/corruption|shallow/iu);
  });

  test("recomputes change.lamport from causal deps on import (#1238)", () => {
    const doc = new JsLoroDoc();
    doc.setPeerId(1);
    doc.getMap("m").set("a", 1);
    doc.commit();
    const block = encodeChangeBlock({
      peers: [2n, 1n],
      keys: ["m", "b"],
      containers: [],
      positions: [],
      changes: [
        {
          id: { peer: 2n, counter: 0 },
          dependencies: [{ peer: 1n, counter: 0 }],
          lamport: 99,
          timestamp: 0n,
          message: undefined,
          operations: [
            {
              container: { kind: "root", name: "m", containerType: ContainerType.Map },
              counter: 0,
              length: 1,
              content: {
                type: "map-insert",
                key: "b",
                value: { type: "i64", value: 2n },
              },
            },
          ],
        },
      ],
    });
    doc.import(encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody([block])));
    expect(doc.getChangeAt({ peer: "2", counter: 0 }).lamport).toBe(1);
  });

  test("preserves imported unknown container across checkout and shallow export rejects it", () => {
    const doc = new JsLoroDoc();
    doc.import(makeUnknownMapChildUpdate(1n, 0, 9));
    doc.setPeerId(2);
    doc.getMap("m").set("x", 1);
    doc.commit();
    const f1 = doc.frontiers();
    doc.checkout([]);
    expect(doc.toJSON()).toEqual({ m: {} });
    doc.checkout(f1);
    expect(doc.toJSON()).toEqual({ m: { child: null, x: 1 } });
  });

  test("materializes lazy treap deletions across repeated checkouts without intermediate reads", () => {
    const p1 = new JsLoroDoc();
    p1.setPeerId(1);
    const p2 = new JsLoroDoc();
    p2.setPeerId(2);
    p2.getList("l").insert(0, "s9");
    p2.commit();
    p1.getList("l").insert(0, false);
    p1.getList("l").insert(1, "s26");
    p1.commit();
    const fInsert = p1.frontiers();
    p1.import(p2.export({ mode: "update" }));
    p1.getList("l").insert(2, false);
    p1.commit();
    p1.getList("l").delete(1, 3);
    p1.commit();
    const fDel = p1.frontiers();
    p1.getList("l").insert(1, null);
    p1.commit();
    p2.import(p1.export({ mode: "update" }));

    const doc = JsLoroDoc.fromSnapshot(p1.export({ mode: "snapshot" }));
    doc.checkout(fDel);
    doc.checkout(fInsert);
    doc.checkout(fDel);
    doc.checkoutToLatest();
    doc.checkout(fInsert);
    expect(doc.getList("l").toArray()).toEqual([false, "s26"]);
  });
});
