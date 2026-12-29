import { describe, expect, test } from "vitest";
import {
  ContainerType,
  decodeChangeBlock,
  decodeFastUpdates,
  encodeChangeBlock,
  encodeChangeValue,
  decodeChangeValue,
  encodeDocument,
  encodeFastUpdatesBody,
  EncodeMode,
  encodePostcardValue,
  decodePostcardValue,
  encodeSstable,
  decodeSstable,
  type ChangeLoroValue,
  type DecodedChange,
  type EncodedLoroValue,
} from "../src/codec/index";
import { LoroDoc as JsLoroDoc, type JsonSchema, type JsonValue } from "../src/index";
import { ByteWriter } from "../src/codec/bytes";
import { LORO_XXHASH_SEED, xxhash32 } from "../src/codec/xxhash32";
import { getRuntimeCases } from "./support/test-utils";

function makeFastUpdate(
  changes: readonly DecodedChange[],
  keys: readonly string[] = ["m"],
  positions: readonly Uint8Array[] = [],
  peers?: readonly bigint[],
): Uint8Array {
  const blocks = changes.map((change) => {
    const peerSet = new Set<bigint>(peers ?? []);
    peerSet.add(change.id.peer);
    for (const dep of change.dependencies) peerSet.add(dep.peer);
    return encodeChangeBlock({
      peers: [...peerSet],
      keys: [...keys],
      containers: [],
      positions: [...positions],
      changes: [change],
    });
  });
  return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody(blocks));
}

function makeInvalidOwnPeerDepUpdate(
  peer: bigint,
  counter: number,
  badDepCounter: number,
): Uint8Array {
  const sentinelPeer = peer + 9999n;
  const block = encodeChangeBlock({
    peers: [peer, sentinelPeer],
    keys: ["m", "a"],
    containers: [],
    positions: [],
    changes: [
      mapInsertChange(
        peer,
        counter,
        "a",
        { type: "i64", value: 1n },
        [{ peer: sentinelPeer, counter: badDepCounter }],
        1,
      ),
    ],
  });
  // Replace the single u64 LE occurrence of sentinelPeer in the peer table with peer.
  const sentinelBytes = new Uint8Array(8);
  new DataView(sentinelBytes.buffer).setBigUint64(0, sentinelPeer, true);
  const peerBytes = new Uint8Array(8);
  new DataView(peerBytes.buffer).setBigUint64(0, peer, true);
  const patched = block.slice();
  let replaced = 0;
  for (let i = 0; i <= patched.length - 8; i += 1) {
    let match = true;
    for (let j = 0; j < 8; j += 1) {
      if (patched[i + j] !== sentinelBytes[j]) {
        match = false;
        break;
      }
    }
    if (match) {
      patched.set(peerBytes, i);
      replaced += 1;
    }
  }
  expect(replaced).toBe(1);
  return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody([patched]));
}

function mapInsertChange(
  peer: bigint,
  counter: number,
  key: string,
  value: ChangeLoroValue,
  deps: readonly { peer: bigint; counter: number }[] = [],
  lamport = 0,
  rootName = "m",
): DecodedChange {
  return {
    id: { peer, counter },
    dependencies: [...deps],
    lamport,
    timestamp: 0n,
    message: undefined,
    operations: [
      {
        container: { kind: "root", name: rootName, containerType: ContainerType.Map },
        counter,
        length: 1,
        content: { type: "map-insert", key, value },
      },
    ],
  };
}

function makeUncompressedNormalBlockSstable(rawLen: number): Uint8Array {
  const key = new Uint8Array([1, 2, 3, 4]);
  const rawBlock = new Uint8Array(rawLen);
  const blockChecksum = xxhash32(rawBlock, LORO_XXHASH_SEED);
  const blockOffset = 5;
  const metaOffset = blockOffset + rawBlock.length + 4;
  const metaWriter = new ByteWriter();
  metaWriter.writeU32LE(1); // block count
  metaWriter.writeU32LE(blockOffset);
  metaWriter.writeU16LE(key.length);
  metaWriter.writeBytes(key);
  metaWriter.writeU8(0); // normal block (bit 7 = 0), uncompressed (bit 0 = 0)
  metaWriter.writeU16LE(key.length);
  metaWriter.writeBytes(key);
  const metaWithoutChecksum = metaWriter.toUint8Array();
  metaWriter.writeU32LE(xxhash32(metaWithoutChecksum.subarray(4), LORO_XXHASH_SEED));
  const metaBytes = metaWriter.toUint8Array();

  const out = new ByteWriter();
  out.writeBytes(Uint8Array.of(0x4c, 0x4f, 0x52, 0x4f)); // LORO
  out.writeU8(0); // schema
  out.writeBytes(rawBlock);
  out.writeU32LE(blockChecksum);
  out.writeBytes(metaBytes);
  out.writeU32LE(metaOffset);
  return out.toUint8Array();
}

function makeNestedEmptyJsonArray(depth: number): JsonValue {
  let value: JsonValue = [];
  for (let i = 1; i < depth; i += 1) value = [value];
  return value;
}

function makeNestedChangeMap(depth: number): ChangeLoroValue {
  let value: ChangeLoroValue = { type: "i64", value: 42n };
  for (let i = 0; i < depth; i += 1) {
    value = { type: "map", value: [[0n, value]] };
  }
  return value;
}

function makeNestedPostcardMap(depth: number): EncodedLoroValue {
  let value: EncodedLoroValue = { type: "i64", value: 42n };
  for (let i = 0; i < depth; i += 1) {
    value = { type: "map", value: [["a", value]] };
  }
  return value;
}

for (const [name, engine] of getRuntimeCases()) {
  const { LoroDoc } = engine;

  describe(`${name} import validation & peer-id reuse parity (Milestone 5)`, () => {
    test("rejects conflicting reused op id in known history and accepts identical re-import", () => {
      const a = new LoroDoc();
      a.setPeerId(1);
      a.getMap("m").set("a", 1);
      a.commit();
      const ua = a.export({ mode: "update" });

      const b = new LoroDoc();
      b.setPeerId(1);
      b.getMap("m").set("a", 2);
      b.commit();
      const ub = b.export({ mode: "update" });

      // Identical re-import succeeds.
      expect(() => a.import(ua)).not.toThrow();
      expect(a.toJSON()).toEqual({ m: { a: 1 } });

      // Conflicting reuse throws UsedOpID without modifying state.
      expect(() => a.import(ub)).toThrow(
        "Every op id should be unique. ID 0@1 has been used. You should use a new PeerID to edit the content.",
      );
      expect(a.toJSON()).toEqual({ m: { a: 1 } });
    });

    test("rejects conflicting overlap with parked pending change", () => {
      const doc = new LoroDoc();
      const parked = makeFastUpdate(
        [
          mapInsertChange(
            1n,
            1,
            "x",
            { type: "i64", value: 1n },
            [{ peer: 9n, counter: 0 }],
            1,
          ),
        ],
        ["m", "x"],
      );
      doc.import(parked);

      const conflict = makeFastUpdate(
        [
          mapInsertChange(
            1n,
            1,
            "x",
            { type: "i64", value: 2n },
            [{ peer: 9n, counter: 0 }],
            1,
          ),
        ],
        ["m", "x"],
      );
      expect(() => doc.import(conflict)).toThrow(
        "Every op id should be unique. ID 1@1 has been used.",
      );
    });

    test("rejects intra-import conflicting op ids", () => {
      const doc = new LoroDoc();
      const blob = makeFastUpdate(
        [
          mapInsertChange(1n, 0, "a", { type: "i64", value: 1n }),
          mapInsertChange(1n, 0, "a", { type: "i64", value: 2n }),
        ],
        ["m", "a"],
      );
      expect(() => doc.import(blob)).toThrow(
        "Every op id should be unique. ID 0@1 has been used.",
      );
      expect(doc.toJSON()).toEqual({});
    });

    test("importBatch throws UsedOpID while keeping valid blob; importBatchDetailed reports per-blob outcome", () => {
      const d1 = new LoroDoc();
      d1.setPeerId(1);
      d1.getMap("m").set("a", 1);
      d1.commit();

      const d2 = new LoroDoc();
      d2.setPeerId(1);
      d2.getMap("m").set("a", 2);
      d2.commit();
      const u2 = d2.export({ mode: "update" });

      const dg = new LoroDoc();
      dg.setPeerId(2);
      dg.getMap("m").set("b", 1);
      dg.commit();
      const ug = dg.export({ mode: "update" });

      const target1 = new LoroDoc();
      target1.import(d1.export({ mode: "update" }));
      expect(() => target1.importBatch([u2, ug])).toThrow(
        "Every op id should be unique. ID 0@1 has been used.",
      );
      expect(target1.toJSON()).toEqual({ m: { a: 1, b: 1 } });

      const target2 = new LoroDoc();
      target2.import(d1.export({ mode: "update" }));
      const detail = target2.importBatchDetailed([u2, ug]);
      expect(detail.rollbackError).toBeNull();
      expect(detail.blobs[0]?.type).toBe("failed");
      expect(detail.blobs[1]?.type).toBe("imported");
      expect(target2.toJSON()).toEqual({ m: { a: 1, b: 1 } });
    });

    test("importJsonUpdates accepts lossy round-trip without false UsedOpID", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const map = doc.getMap("m");
      map.set("bin", Uint8Array.of(1, 2, 3, 255));
      map.set("big", 1e20);
      map.set("num", 1);
      doc.commit();

      const json = doc.exportJsonUpdates();
      expect(() => doc.importJsonUpdates(json)).not.toThrow();
    });

    test("blocks local writes when parked change holds or awaits peer counter", () => {
      const heldDoc = new LoroDoc();
      heldDoc.setPeerId(7);
      heldDoc.import(
        makeFastUpdate(
          [
            mapInsertChange(
              7n,
              0,
              "k",
              { type: "i64", value: 1n },
              [{ peer: 9n, counter: 0 }],
              1,
            ),
          ],
          ["m", "k"],
        ),
      );
      expect(() => {
        heldDoc.getMap("m").set("local", 1);
        heldDoc.commit();
      }).toThrow(
        "Concurrent ops with the same peer id is not allowed. PeerID: 7, LastCounter: 0, CurrentCounter: 0",
      );

      const awaitedDoc = new LoroDoc();
      awaitedDoc.setPeerId(7);
      awaitedDoc.import(
        makeFastUpdate(
          [
            mapInsertChange(
              8n,
              0,
              "k",
              { type: "i64", value: 1n },
              [{ peer: 7n, counter: 0 }],
              1,
            ),
          ],
          ["m", "k"],
        ),
      );
      expect(() => {
        awaitedDoc.getMap("m").set("local", 1);
        awaitedDoc.commit();
      }).toThrow(
        "Concurrent ops with the same peer id is not allowed. PeerID: 7, LastCounter: 0, CurrentCounter: 0",
      );
    });

    test("blocks detached editing same-peer write behind peer oplog head", () => {
      const doc = new LoroDoc();
      doc.setPeerId(7);
      doc.getMap("m").set("a", 1);
      doc.commit();
      doc.getMap("m").set("b", 2);
      doc.commit();

      doc.checkout([{ peer: "7", counter: 0 }]);
      doc.setDetachedEditing(true);
      doc.setPeerId(7);
      expect(() => {
        doc.getMap("m").set("c", 3);
        doc.commit();
      }).toThrow("Concurrent ops with the same peer id is not allowed. PeerID: 7");
    });

    test("rejects invalid own-peer deps", () => {
      const doc = new LoroDoc();
      const selfDep = makeInvalidOwnPeerDepUpdate(1n, 0, 0);
      expect(() => doc.import(selfDep)).toThrow(/depends on 0@1/u);

      const oldDepDoc = new LoroDoc();
      oldDepDoc.setPeerId(1);
      oldDepDoc.getMap("m").set("a", 1);
      oldDepDoc.commit();
      oldDepDoc.getMap("m").set("b", 2);
      oldDepDoc.commit();
      const oldOwnDep = makeInvalidOwnPeerDepUpdate(1n, 2, 0);
      expect(() => oldDepDoc.import(oldOwnDep)).toThrow(/depends on 0@1/u);
    });

    test("rejects skipped counters and missing causal predecessors while allowing transitive coverage", () => {
      const doc = new LoroDoc();
      const skip = makeFastUpdate(
        [mapInsertChange(1n, 1, "a", { type: "i64", value: 1n })],
        ["m", "a"],
      );
      expect(() => doc.import(skip)).toThrow(/skips counters/u);

      // Build doc with 0@1 and concurrent 0@2 (0@2 does NOT cover 0@1).
      const d = new LoroDoc();
      d.import(
        makeFastUpdate(
          [
            mapInsertChange(1n, 0, "a", { type: "i64", value: 1n }),
            mapInsertChange(2n, 0, "b", { type: "i64", value: 2n }),
          ],
          ["m", "a", "b"],
        ),
      );
      const missingPred = makeFastUpdate(
        [
          mapInsertChange(
            1n,
            1,
            "c",
            { type: "i64", value: 3n },
            [{ peer: 2n, counter: 0 }],
            1,
          ),
        ],
        ["m", "c"],
      );
      expect(() => d.import(missingPred)).toThrow(/causal history/u);

      // Transitive coverage: 0@2 depends on 0@1, and 1@1 depends only on 0@2.
      const t = new LoroDoc();
      t.import(
        makeFastUpdate(
          [
            mapInsertChange(1n, 0, "a", { type: "i64", value: 1n }),
            mapInsertChange(
              2n,
              0,
              "b",
              { type: "i64", value: 2n },
              [{ peer: 1n, counter: 0 }],
              1,
            ),
          ],
          ["m", "a", "b"],
        ),
      );
      const transitive = makeFastUpdate(
        [
          mapInsertChange(
            1n,
            1,
            "c",
            { type: "i64", value: 3n },
            [{ peer: 2n, counter: 0 }],
            2,
          ),
        ],
        ["m", "c"],
      );
      expect(() => t.import(transitive)).not.toThrow();
      expect(t.toJSON()).toEqual({ m: { a: 1, b: 2, c: 3 } });
    });

    test("rejects cyclic unapplied causal dependencies", () => {
      const doc = new LoroDoc();
      // `1@1` has counter > 0 so predecessor validation traverses into `0@2 -> 1@1`.
      const cyclic = makeFastUpdate(
        [
          mapInsertChange(
            1n,
            1,
            "a",
            { type: "i64", value: 1n },
            [{ peer: 2n, counter: 0 }],
            1,
          ),
          mapInsertChange(
            2n,
            0,
            "b",
            { type: "i64", value: 2n },
            [{ peer: 1n, counter: 1 }],
            1,
          ),
        ],
        ["m", "a", "b"],
      );
      expect(() => doc.import(cyclic)).toThrow(/cyclic|skips/u);
    });

    test("rejects container parent link cycles (#1450)", () => {
      const doc = new LoroDoc();
      const cyclicParent = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: {
                  kind: "normal",
                  peer: 1n,
                  counter: 1,
                  containerType: ContainerType.Map,
                },
                counter: 0,
                length: 1,
                content: {
                  type: "map-insert",
                  key: "child",
                  value: { type: "container-type", value: 0 }, // Map
                },
              },
              {
                container: {
                  kind: "normal",
                  peer: 1n,
                  counter: 0,
                  containerType: ContainerType.Map,
                },
                counter: 1,
                length: 1,
                content: {
                  type: "map-insert",
                  key: "child",
                  value: { type: "container-type", value: 0 }, // Map
                },
              },
            ],
          },
        ],
        ["child"],
      );
      expect(() => doc.import(cyclicParent)).toThrow(/cycle/u);
    });

    test("rejects invalid tree parent, delete target, self-parent cycle, and author-view cycle while allowing concurrent remote cycle", () => {
      const pos = new Uint8Array([1]);

      // Missing parent on create.
      const missingParent = new LoroDoc();
      const badCreate = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 0,
                length: 1,
                content: {
                  type: "tree-create",
                  subject: { peer: 1n, counter: 0 },
                  parent: { peer: 9n, counter: 0 },
                  position: pos,
                },
              },
            ],
          },
        ],
        ["t"],
        [pos],
      );
      expect(() => missingParent.import(badCreate)).toThrow(
        /not in the tree's causal history/u,
      );

      // Missing delete target.
      const missingDelete = new LoroDoc();
      const badDelete = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 0,
                length: 1,
                content: {
                  type: "tree-delete",
                  subject: { peer: 9n, counter: 0 },
                },
              },
            ],
          },
        ],
        ["t"],
      );
      expect(() => missingDelete.import(badDelete)).toThrow(
        /not in the tree's causal history/u,
      );

      // Self-parent cycle.
      const selfCycle = new LoroDoc();
      const selfMove = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 0,
                length: 1,
                content: {
                  type: "tree-create",
                  subject: { peer: 1n, counter: 0 },
                  parent: undefined,
                  position: pos,
                },
              },
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 1,
                length: 1,
                content: {
                  type: "tree-move",
                  subject: { peer: 1n, counter: 0 },
                  parent: { peer: 1n, counter: 0 },
                  position: pos,
                },
              },
            ],
          },
        ],
        ["t"],
        [pos],
      );
      expect(() => selfCycle.import(selfMove)).toThrow(/cycle/u);

      // Multi-hop author-view cycle: create A, create B under A, then move A under B.
      const multiCycle = new LoroDoc();
      const multiBad = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 0,
                length: 1,
                content: {
                  type: "tree-create",
                  subject: { peer: 1n, counter: 0 },
                  parent: undefined,
                  position: pos,
                },
              },
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 1,
                length: 1,
                content: {
                  type: "tree-create",
                  subject: { peer: 1n, counter: 1 },
                  parent: { peer: 1n, counter: 0 },
                  position: pos,
                },
              },
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Tree },
                counter: 2,
                length: 1,
                content: {
                  type: "tree-move",
                  subject: { peer: 1n, counter: 0 },
                  parent: { peer: 1n, counter: 1 },
                  position: pos,
                },
              },
            ],
          },
        ],
        ["t"],
        [pos],
      );
      expect(() => multiCycle.import(multiBad)).toThrow(/cycle/u);

      // Concurrent remote moves that would form a cycle remain valid and converge.
      const a = new LoroDoc();
      a.setPeerId(1);
      const tA = a.getTree("t");
      const n1 = tA.createNode();
      const n2 = tA.createNode();
      a.commit();
      const b = new LoroDoc();
      b.setPeerId(2);
      b.import(a.export({ mode: "update" }));
      tA.move(n1.id, n2.id);
      a.commit();
      b.getTree("t").move(n2.id, n1.id);
      b.commit();
      a.import(b.export({ mode: "update" }));
      b.import(a.export({ mode: "update" }));
      expect(a.toJSON()).toEqual(b.toJSON());
    });

    test("rejects unpaired StyleEnd anchors (#1261)", () => {
      // Counter 0 StyleEnd.
      const doc0 = new LoroDoc();
      const endAtZero = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Text },
                counter: 0,
                length: 1,
                content: { type: "text-mark-end" },
              },
            ],
          },
        ],
        ["t"],
      );
      expect(() => doc0.import(endAtZero)).toThrow(/style start anchor/u);

      // StyleEnd preceded by text-insert.
      const doc1 = new LoroDoc();
      const endAfterText = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Text },
                counter: 0,
                length: 1,
                content: { type: "text-insert", position: 0, value: "a" },
              },
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Text },
                counter: 1,
                length: 1,
                content: { type: "text-mark-end" },
              },
            ],
          },
        ],
        ["t"],
      );
      expect(() => doc1.import(endAfterText)).toThrow(/style start anchor/u);

      // StyleEnd preceded by text-mark on a DIFFERENT text container.
      const doc2 = new LoroDoc();
      const endWrongContainer = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: {
                  kind: "root",
                  name: "t1",
                  containerType: ContainerType.Text,
                },
                counter: 0,
                length: 1,
                content: { type: "text-insert", position: 0, value: "a" },
              },
              {
                container: {
                  kind: "root",
                  name: "t1",
                  containerType: ContainerType.Text,
                },
                counter: 1,
                length: 1,
                content: {
                  type: "text-mark",
                  start: 0,
                  end: 1,
                  key: "bold",
                  value: { type: "bool", value: true },
                  info: 0,
                },
              },
              {
                container: {
                  kind: "root",
                  name: "t2",
                  containerType: ContainerType.Text,
                },
                counter: 2,
                length: 1,
                content: { type: "text-mark-end" },
              },
            ],
          },
        ],
        ["t1", "t2", "bold"],
      );
      expect(() => doc2.import(endWrongContainer)).toThrow(/style start anchor/u);
    });

    test("enforces JSON value nesting depth 128 allowed / 129 rejected", () => {
      const makeSchema = (depth: number): JsonSchema => ({
        schema_version: 1,
        start_version: {},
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
                  key: "v",
                  value: makeNestedEmptyJsonArray(depth),
                },
              },
            ],
          },
        ],
      });

      const ok = new LoroDoc();
      expect(() => ok.importJsonUpdates(makeSchema(128))).not.toThrow();
      const bad = new LoroDoc();
      expect(() => bad.importJsonUpdates(makeSchema(129))).toThrow(/depth/iu);
    });
  });
}

describe("loro-js codec hardening (Milestone 5)", () => {
  test("binary ChangeLoroValue and PostcardValue remain iterative and unbounded past depth 128", () => {
    const deepChange = makeNestedChangeMap(200);
    const encodedChange = encodeChangeValue({ type: "loro-value", value: deepChange });
    const decodedChange = decodeChangeValue(encodedChange);
    expect(decodedChange.type).toBe("loro-value");

    const deepPostcard = makeNestedPostcardMap(200);
    const encodedPostcard = encodePostcardValue(deepPostcard);
    const decodedPostcard = decodePostcardValue(encodedPostcard);
    expect(decodedPostcard.type).toBe("map");
  });

  test("rejects uncompressed SSTable normal block exceeding 196607 bytes", () => {
    const sstable = makeUncompressedNormalBlockSstable(196_608);
    expect(() => decodeSstable(sstable)).toThrow(/limit/iu);
  });

  test("rejects zero-length deletion and operation length mismatch", () => {
    expect(() => {
      const zeroDelete = makeFastUpdate(
        [
          {
            id: { peer: 1n, counter: 0 },
            dependencies: [],
            lamport: 0,
            timestamp: 0n,
            message: undefined,
            operations: [
              {
                container: { kind: "root", name: "t", containerType: ContainerType.Text },
                counter: 0,
                length: 2,
                content: {
                  type: "text-delete",
                  position: 0,
                  length: 0n,
                  startId: { peer: 1n, counter: 0 },
                },
              },
            ],
          },
        ],
        ["t"],
      );
      for (const block of decodeFastUpdates(zeroDelete)) decodeChangeBlock(block);
    }).toThrow(/non-zero|zero|length/iu);

    const doc = new JsLoroDoc();
    doc.setPeerId(1);
    doc.getMap("m").set("a", 1);
    doc.commit();
    expect(doc.toJSON()).toEqual({ m: { a: 1 } });

    // Direct encode/decode check: row length mismatch in a change block.
    const mismatchBlock = encodeChangeBlock({
      peers: [1n],
      keys: ["t"],
      containers: [],
      positions: [],
      changes: [
        {
          id: { peer: 1n, counter: 0 },
          dependencies: [],
          lamport: 0,
          timestamp: 0n,
          message: undefined,
          operations: [
            {
              container: { kind: "root", name: "t", containerType: ContainerType.Text },
              counter: 0,
              length: 3,
              content: { type: "text-insert", position: 0, value: "ab" },
            },
          ],
        },
      ],
    });
    expect(() => decodeChangeBlock(mismatchBlock)).toThrow(/length/iu);

    // Confirm valid SSTable round-trip still works.
    expect(() =>
      decodeSstable(encodeSstable([{ key: Uint8Array.of(1), value: Uint8Array.of(2) }])),
    ).not.toThrow();
  });
});
