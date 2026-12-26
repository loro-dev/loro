import { describe, expect, it } from "vitest";
import {
  decodeImportBlobMeta,
  LoroDoc,
  LoroMap,
  OpId,
  VersionVector,
} from "../bundler/index";
import { applyUpdate, makeDoc } from "./helpers";

function expectBlobMeta(
  bytes: Uint8Array,
  expected: {
    mode: "update" | "snapshot";
    changeNum?: number;
    endPeer0?: number | undefined;
    endPeer1?: number;
    startPeer0Undefined?: boolean;
  },
) {
  const meta = decodeImportBlobMeta(bytes, false);
  expect(meta.mode).toBe(expected.mode);
  if (expected.changeNum !== undefined) {
    expect(meta.changeNum).toBe(expected.changeNum);
  }
  if (expected.startPeer0Undefined) {
    expect(meta.partialStartVersionVector.get("0")).toBeUndefined();
    expect(meta.partialStartVersionVector.get("1")).toBeFalsy();
  } else {
    expect(meta.partialStartVersionVector.get("0")).toBeFalsy();
  }
  if ("endPeer0" in expected) {
    expect(meta.partialEndVersionVector.get("0")).toBe(expected.endPeer0);
  }
  if (expected.endPeer1 !== undefined) {
    expect(meta.partialEndVersionVector.get("1")).toBe(expected.endPeer1);
  }
  expect(meta.startTimestamp).toBe(0);
  if (expected.changeNum !== undefined) {
    expect(meta.endTimestamp).toBe(0);
    expect(meta.startFrontiers).toStrictEqual([]);
  }
  return meta;
}

describe("VersionVector.encode", () => {
  it("produces the same bytes after replay and full snapshot import", () => {
    const source = makeDoc(5);
    source.getMap("m").set("k", 1);
    const base = source.export({ mode: "snapshot" });
    const from = source.version();
    source.setPeerId(1);
    source.getMap("m").set("v", 2);

    const replay = makeDoc();
    replay.import(base);
    replay.import(source.export({ mode: "update", from }));
    const restored = makeDoc();
    restored.import(source.export({ mode: "snapshot" }));

    expect(replay.version().compare(restored.version())).toBe(0);
    expect(replay.version().encode()).toEqual(restored.version().encode());
    expect(replay.version().encode()).toEqual(Uint8Array.of(2, 1, 2, 5, 2));
  });
});

describe("Frontiers", () => {
  it("two clients", () => {
    const doc = makeDoc(0);
    const text = doc.getText("text");
    text.insert(0, "0");
    doc.commit();

    const v0 = doc.frontiers();
    const docB = makeDoc(1);
    applyUpdate(doc, docB, null);
    expect(docB.cmpWithFrontiers(v0)).toBe(0);
    text.insert(1, "0");
    doc.commit();
    expect(docB.cmpWithFrontiers(doc.frontiers())).toBe(-1);
    const textB = docB.getText("text");
    textB.insert(0, "0");
    docB.commit();
    expect(docB.cmpWithFrontiers(doc.frontiers())).toBe(-1);
    applyUpdate(doc, docB, null);
    expect(docB.cmpWithFrontiers(doc.frontiers())).toBe(1);
    applyUpdate(docB, doc, null);
    expect(docB.cmpWithFrontiers(doc.frontiers())).toBe(0);
  });

  it("cmp frontiers", () => {
    const doc1 = makeDoc(1);
    const doc2 = makeDoc(2n);

    doc1.getText("text").insert(0, "01234");
    applyUpdate(doc1, doc2, null);
    doc2.getText("text").insert(0, "56789");
    applyUpdate(doc2, doc1, null);
    doc1.getText("text").insert(0, "01234");
    doc1.commit();

    expect(() => {
      doc1.cmpFrontiers(
        [{ peer: "1", counter: 1 }],
        [
          {
            peer: "2",
            counter: 10,
          },
        ],
      );
    }).toThrow();
    expect(doc1.cmpFrontiers([], [{ peer: "1", counter: 1 }])).toBe(-1);
    expect(doc1.cmpFrontiers([], [])).toBe(0);
    expect(
      doc1.cmpFrontiers(
        [{ peer: "1", counter: 4 }],
        [
          {
            peer: "2",
            counter: 3,
          },
        ],
      ),
    ).toBe(-1);
    expect(
      doc1.cmpFrontiers(
        [{ peer: "1", counter: 5 }],
        [
          {
            peer: "2",
            counter: 3,
          },
        ],
      ),
    ).toBe(1);
  });
});

it("peer id repr should be consistent", () => {
  const doc = new LoroDoc();
  const id = doc.peerIdStr;
  doc.getText("text").insert(0, "hello");
  doc.commit();
  const f = doc.frontiers();
  expect(f[0].peer).toBe(id);
  const child = new LoroMap();
  const map = doc.getList("list").insertContainer(0, child);
  const mapId = map.id;
  const peerIdInContainerId = mapId.split(":")[1].split("@")[1];
  expect(peerIdInContainerId).toBe(id);
  doc.commit();
  expect(doc.version().get(id)).toBe(6);
  expect(doc.version().toJSON().get(id)).toBe(6);
  const m = doc.getMap(mapId);
  m.set("0", 1);
  expect(map.get("0")).toBe(1);
});

describe("Version", () => {
  const a = makeDoc(0n);
  const b = makeDoc(1n);
  a.getText("text").insert(0, "ha");
  b.getText("text").insert(0, "yo");
  applyUpdate(b, a, null);
  a.getText("text").insert(0, "k");
  a.commit();

  it("version vector to frontiers", () => {
    {
      const vv = new Map();
      vv.set("0", 3);
      vv.set("1", 2);
      expect(a.version().toJSON()).toStrictEqual(vv);
      expect(a.version().toJSON()).toStrictEqual(vv);
      expect(a.vvToFrontiers(new VersionVector(vv))).toStrictEqual(
        a.frontiers(),
      );
      const v = a.version();
      const temp = a.vvToFrontiers(v);
      expect(temp).toStrictEqual(a.frontiers());
      expect(a.frontiers()).toStrictEqual([
        { peer: "0", counter: 2 },
      ] as OpId[]);
    }
  });

  it("get changes", () => {
    const changes = a.getAllChanges();
    expect(typeof changes.get("0")?.[0].peer == "string").toBeTruthy();
    expect(changes.size).toBe(2);
    expect(changes.get("0")?.length).toBe(2);
    expect(changes.get("0")?.[0].length).toBe(2);
    expect(changes.get("0")?.[1].lamport).toBe(2);
    expect(changes.get("0")?.[1].deps).toStrictEqual([
      { peer: "0", counter: 1 },
      { peer: "1", counter: 1 },
    ]);
    expect(changes.get("1")?.length).toBe(1);
  });

  it("get ops inside changes", () => {
    const change = a.getOpsInChange({ peer: "0", counter: 2 });
    expect(change.length).toBe(1);
  });
});

it("get import blob metadata on outdated-format", () => {
  const doc0 = makeDoc(0n);
  const text = doc0.getText("text");
  text.insert(0, "0");
  doc0.commit();
  expectBlobMeta(doc0.export({ mode: "update" }), {
    mode: "update",
    changeNum: 1,
    endPeer0: 1,
  });

  const doc1 = makeDoc(1);
  doc1.getText("text").insert(0, "123");
  applyUpdate(doc0, doc1, null);
  expectBlobMeta(doc1.export({ mode: "update" }), {
    mode: "update",
    changeNum: 2,
    endPeer0: 1,
    endPeer1: 3,
  });
  expectBlobMeta(doc1.export({ mode: "snapshot" }), {
    mode: "snapshot",
    changeNum: 2,
    endPeer0: 1,
    endPeer1: 3,
  });
  expectBlobMeta(doc1.export({ mode: "update", from: doc0.oplogVersion() }), {
    mode: "update",
    changeNum: 1,
    startPeer0Undefined: true,
    endPeer0: undefined,
    endPeer1: 3,
  });
});

it("get import blob metadata on new format", () => {
  const doc = makeDoc(0n);
  const text = doc.getText("text");
  text.insert(0, "01234");
  doc.commit();
  expectBlobMeta(doc.export({ mode: "snapshot" }), {
    mode: "snapshot",
    endPeer0: 5,
  });
  expectBlobMeta(doc.export({ mode: "update" }), {
    mode: "update",
  });
});
