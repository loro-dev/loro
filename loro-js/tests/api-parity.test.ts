import { describe, expect, test } from "vitest";
import { LoroDoc as JsLoroDoc, isValidContainerId } from "../src/index";
import { getRuntimeCases } from "./support/test-utils";

for (const [name, engine] of getRuntimeCases()) {
  const {
    LoroDoc,
    LoroMap,
    LoroText,
    VersionVector,
    decodeImportBlobMeta,
    redactJsonUpdates,
    isContainerId,
  } = engine;

  describe(`${name} API parity (Milestone 1)`, () => {
    test("validates container IDs and rejects invalid root names", () => {
      expect(isContainerId("cid:root-a:Map")).toBe(true);
      expect(isContainerId("cid:root-:Map")).toBe(false);
      expect(isContainerId("cid:root-a/b:Map")).toBe(false);
      expect(isContainerId("cid:root-a\0b:Map")).toBe(false);
      expect(isContainerId("cid:root-🤝:x:Map")).toBe(true);
      expect(isContainerId("not-a-cid")).toBe(false);

      const doc = new LoroDoc();
      expect(() => doc.getMap("")).toThrow(/root|container|name|empty/iu);
      expect(() => doc.getMap("a/b")).toThrow(/root|container|name|invalid/iu);
      expect(() => doc.getMap("a\0b")).toThrow(/root|container|name|invalid/iu);
      expect(() => doc.getMap("🤝:x")).toThrow(/root|container|name|invalid/iu);
      expect(doc.hasContainer("not-a-cid" as never)).toBe(false);
      expect(doc.hasContainer("cid:root-ghost:Map")).toBe(true);
      expect(doc.getShallowValue()).toEqual({});
    });

    test("preserves explicit zero entries and freed lifecycle guard on VersionVector", () => {
      const vv = new VersionVector(new Map([["1", 0]]));
      expect(vv.toJSON()).toEqual(new Map([["1", 0]]));
      expect(vv.length()).toBe(1);

      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "hi");
      const freed = new VersionVector();
      freed.free();
      expect(() => freed.length()).toThrow(/null pointer|freed/iu);
      expect(() => doc.export({ mode: "update", from: freed })).toThrow(
        /VersionVector|export/iu,
      );
      expect(() => doc.exportJsonUpdates(freed)).toThrow(
        /VersionVector|null pointer|freed/iu,
      );
      // Failed pre-commit VV validation must not commit pending local edits.
      expect(doc.getPendingTxnLength()).toBe(2);
      expect(() => doc.export({ mode: "bogus" } as never)).toThrow(/mode/iu);
    });

    test("tracks uncommitted ops in oplogVersion, oplogFrontiers, opCount, cmpWithFrontiers", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "abc");
      doc.commit();
      const first = doc.oplogFrontiers();

      doc.getText("t").insert(3, "de");
      expect(doc.oplogVersion().toJSON()).toEqual(new Map([["1", 5]]));
      expect(doc.oplogFrontiers()).toEqual([{ peer: "1", counter: 4 }]);
      expect(doc.opCount()).toBe(5);
      expect(doc.cmpWithFrontiers(first)).toBe(1);
      expect(doc.cmpWithFrontiers(doc.oplogFrontiers())).toBe(0);
    });

    test("preserves detached state on checkout of current frontiers and validates frontiersToVV", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "x");
      doc.commit();
      doc.checkout(doc.frontiers());
      expect(doc.isDetached()).toBe(false);
      doc.detach();
      doc.checkout(doc.frontiers());
      expect(doc.isDetached()).toBe(true);
      doc.checkoutToLatest();
      expect(doc.isDetached()).toBe(false);
      expect(() => doc.frontiersToVV([{ peer: "1", counter: 99 }])).toThrow(
        /Frontiers not found/i,
      );
    });

    test("setPeerId auto-commits while rejecting u64::MAX", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.setNextCommitMessage("kept");
      doc.getText("t").insert(0, "ab");
      expect(() => doc.setPeerId("18446744073709551615")).toThrow(
        /PeerID::MAX|MAX|peer/iu,
      );
      doc.setPeerId(2);
      expect(doc.peerIdStr).toBe("2");
      expect(doc.getPendingTxnLength()).toBe(0);
      expect(doc.getChangeAt({ peer: "1", counter: 0 }).message).toBe("kept");
    });

    test("fromSnapshot rejects update blobs", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "x");
      doc.commit();
      expect(() => LoroDoc.fromSnapshot(doc.export({ mode: "update" }))).toThrow(
        /mode|snapshot|decode/iu,
      );
    });

    test("travelChangeAncestors visits in reverse causal order, swallows throws, and checks shallow root", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "a");
      doc.commit({ message: "first" });
      const f1 = doc.frontiers();
      doc.getText("t").insert(1, "b");
      doc.commit({ message: "second" });
      const f2 = doc.frontiers();

      const seen: (string | undefined)[] = [];
      doc.travelChangeAncestors([...f2, ...f2], (meta) => {
        seen.push(meta.message);
        if (meta.message === "second") throw new Error("boom");
      });
      expect(seen).toEqual(["second", "second", "first"]);

      const shallow = LoroDoc.fromSnapshot(
        doc.export({ mode: "shallow-snapshot", frontiers: f2 }),
      );
      expect(() => shallow.travelChangeAncestors(f1, () => {})).toThrow(
        /TargetVersionNotIncluded|shallow|before/iu,
      );
    });

    test("getByPath handles LoroText indexing and rejects empty segments", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "hello");
      doc.getMap("m").set("obj", { nested: 1 });
      expect(doc.getByPath("t/0")).toBe("h");
      expect(doc.getByPath("t/4")).toBe("o");
      expect(doc.getByPath("t/5")).toBeUndefined();
      expect(doc.getByPath("t//0")).toBeUndefined();
      expect(doc.getByPath("m/obj/nested")).toBeUndefined();
    });

    test("getUncommittedOpsAsJson sets start_version and getOpsInChange avoids implicit commit", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getText("t").insert(0, "ab");
      doc.commit();
      doc.getText("t").insert(2, "cd");
      const uncommitted = doc.getUncommittedOpsAsJson();
      expect(uncommitted?.start_version).toEqual({ "1": 1 });
      const ops = doc.getOpsInChange({ peer: "1", counter: 0 });
      expect(doc.getPendingTxnLength()).toBe(2);
      expect(ops).toMatchObject([
        {
          counter: 0,
          container: { Root: { name: "t", container_type: "Text" } },
          content: {
            List: {
              Insert: { slice: { RawStr: { str: "ab", unicode_len: 2n } }, pos: 0n },
            },
          },
        },
      ]);
    });

    test("deleteRootContainer purges children, hides empty root, preserves writability and syncs", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const map = doc.getMap("m");
      const child = map.setContainer("child", new LoroText());
      child.insert(0, "secret");
      doc.commit();

      doc.deleteRootContainer(map.id);
      expect(map.isDeleted()).toBe(false);
      expect(child.isDeleted()).toBe(true);
      expect(() => child.insert(0, "nope")).toThrow(/deleted/iu);
      expect(doc.toJSON()).toEqual({});
      expect(doc.getShallowValue()).toEqual({ m: map.id });
      expect(doc.toContainerTree()).toEqual({});

      const restored = LoroDoc.fromSnapshot(doc.export({ mode: "snapshot" }));
      restored.setHideEmptyRootContainers(false);
      expect(restored.toJSON()).toEqual({});

      const peer = new LoroDoc();
      peer.setPeerId(2);
      peer.import(doc.export({ mode: "update" }));
      expect(peer.toJSON()).toEqual({ m: {} });

      map.set("back", 1);
      expect(doc.toJSON()).toEqual({ m: { back: 1 } });
      const reExported = LoroDoc.fromSnapshot(doc.export({ mode: "snapshot" }));
      expect(reExported.toJSON()).toEqual({ m: { back: 1 } });

      // Text with a both-expand mark keeps its anchors in snapshots.
      const textDoc = new LoroDoc();
      textDoc.setPeerId(1);
      textDoc.configTextStyle({ tag: { expand: "both" } });
      const t = textDoc.getText("t");
      t.insert(0, "abc");
      t.mark({ start: 0, end: 3 }, "tag", true);
      textDoc.commit();
      textDoc.deleteRootContainer(t.id);
      expect(textDoc.toJSON()).toEqual({});
      const textSnap = LoroDoc.fromSnapshot(textDoc.export({ mode: "snapshot" }));
      textSnap.setHideEmptyRootContainers(false);
      textSnap.getText("t").insert(0, "z");
      expect(textSnap.getText("t").toDelta()).toEqual([
        { insert: "z", attributes: { tag: true } },
      ]);
    });

    test("decodeImportBlobMeta uses checkChecksum=false by default and computes first/last timestamps", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.setRecordTimestamp(true);
      doc.setChangeMergeInterval(0);
      doc.getText("t").insert(0, "a");
      doc.commit({ timestamp: 200 });
      doc.getText("t").insert(1, "b");
      doc.commit({ timestamp: 1500 });
      const update = doc.export({ mode: "update" });
      const meta = decodeImportBlobMeta(update);
      expect(meta.startTimestamp).toBe(200);
      expect(meta.endTimestamp).toBe(1500);
    });

    test("redactJsonUpdates redacts counter ops and validates arguments", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      doc.getCounter("c").increment(5);
      doc.commit();
      const json = doc.exportJsonUpdates();
      const redacted = redactJsonUpdates(json, { "1": [0, 5] });
      expect(redacted.changes[0]?.ops[0]?.content).toMatchObject({
        type: "counter",
        value_type: "i64",
        value: 0,
      });
      expect(() => redactJsonUpdates(json, [] as never)).toThrow(/object|peer|range/iu);
      expect(() => redactJsonUpdates(json, { bad: [0, 1] })).toThrow(/peer|invalid/iu);
    });

    test("supports MovableList elemId APIs, list range reads, and getDeepValueWithID", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const ml = doc.getMovableList("ml");
      ml.push("a");
      ml.push("b");
      ml.push("c");
      const id1 = ml.getElemIdAt(1);
      expect(id1).toBeDefined();
      expect(ml.getElemIds()).toHaveLength(3);
      expect(ml.getIndexOfElemId(id1!)).toBe(1);
      expect(ml.getRangeValue(0, 2)).toEqual(["a", "b"]);
      expect(ml.getRangeDeepValueWithID(1, 3)).toEqual(["b", "c"]);

      const list = doc.getList("l");
      list.push(10);
      list.push(20);
      expect(list.getRangeValue(0, 1)).toEqual([10]);
      expect(list.getDeepValueWithID()).toEqual({ cid: list.id, value: [10, 20] });

      const map = doc.getMap("m");
      map.set("k", "v");
      expect(map.getDeepValueWithID()).toEqual({ cid: map.id, value: { k: "v" } });

      const text = doc.getText("t");
      text.insert(0, "hi");
      expect(text.getDeepValueWithID()).toEqual({ cid: text.id, value: "hi" });
      expect(doc.getTree("tr").getDeepValueWithID()).toEqual({
        cid: "cid:root-tr:Tree",
        value: [],
      });
    });

    test("supports toContainerTree, toContainerTreeSlice, and toContainerTreeJson", () => {
      const doc = new LoroDoc();
      doc.setPeerId(1);
      const text = doc.getText("t");
      text.insert(0, "hello");
      text.mark({ start: 0, end: 2 }, "bold", true);
      const list = doc.getList("l");
      list.push("a");
      list.push("b");
      list.push("c");
      const map = doc.getMap("m");
      map.set("__proto__", "safe");
      const counter = doc.getCounter("c");
      counter.increment(3);

      const tree = doc.toContainerTree({ text: "delta", roots: ["t", "l", "m", "c"] });
      expect(tree.t).toEqual({
        type: "Text",
        cid: text.id,
        value: [{ insert: "he", attributes: { bold: true } }, { insert: "llo" }],
      });
      expect(tree.c).toEqual({ type: "Counter", cid: counter.id, value: 3 });
      expect(Object.prototype.hasOwnProperty.call(tree.m!.value, "__proto__")).toBe(true);
      expect(list.toContainerTreeSlice(1, 3)).toEqual({
        cid: list.id,
        start: 1,
        totalLength: 3,
        items: [
          { type: "Value", value: "b" },
          { type: "Value", value: "c" },
        ],
      });
      expect(JSON.parse(doc.toContainerTreeJson({ roots: ["m"] }))).toEqual(
        doc.toContainerTree({ roots: ["m"] }),
      );
      map.set("bin", new Uint8Array([1, 2]));
      expect(() => doc.toContainerTreeJson({ roots: ["m"] })).toThrow(
        /binary|json|unsupported/iu,
      );
    });

    test("rejects detached subscribe and accepts non-finite numbers and JS Maps", () => {
      const detached = new LoroMap();
      expect(() => detached.subscribe(() => {})).toThrow("Document is not attached");

      const doc = new LoroDoc();
      doc.setPeerId(1);
      const map = doc.getMap("m");
      map.set("nan", Number.NaN);
      map.set("inf", Number.POSITIVE_INFINITY);
      map.set("ninf", Number.NEGATIVE_INFINITY);
      map.set("jsmap", new Map([["x", 1]]));
      const json = map.toJSON();
      expect(Number.isNaN(json.nan)).toBe(true);
      expect(json.inf).toBe(Number.POSITIVE_INFINITY);
      expect(json.ninf).toBe(Number.NEGATIVE_INFINITY);
      expect(json.jsmap).toEqual({ x: 1 });

      const c = doc.getCounter("c");
      c.increment(Number.NaN);
      expect(Number.isNaN(c.value)).toBe(true);

      const list = doc.getList("l");
      list.push(Number.POSITIVE_INFINITY);
      expect(list.get(0)).toBe(Number.POSITIVE_INFINITY);
    });
  });
}

describe("loro.js-only Milestone 1 guards", () => {
  test("exports isValidContainerId, exposes tryDeleteRootContainer, and rejects nested containers in plain values", () => {
    expect(isValidContainerId("cid:root-a:Map")).toBe(true);
    expect(isValidContainerId("cid:root-a/b:Map")).toBe(false);

    const doc = new JsLoroDoc();
    doc.setPeerId(1);
    const map = doc.getMap("m");
    expect(() => map.set("bad", { inner: new JsLoroDoc().getText("x") })).toThrow(
      /container/iu,
    );
    expect(() => doc.tryDeleteRootContainer("cid:0@1:Map")).toThrow(/root/iu);
  });
});
