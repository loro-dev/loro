import { describe, expect, it } from "vitest";
import { LoroDoc } from "../bundler/index";
import {
  applyUpdate,
  makeDoc,
  makeJsonUpdateSchema,
  verifyDocStillUsable,
} from "./helpers";

// Two docs that shared a peer id wrote different ops under the same ids. Importing
// one into the other used to trap the WASM instance ("RuntimeError: unreachable")
// or scramble the text. It must throw and leave the doc unchanged and usable.
// See loro-dev/loro#1118 and context/import-peer-id-reuse.md.

function history(): LoroDoc {
  const doc = makeDoc(7);
  doc.getMap("m").set("k", 0);
  doc.getText("t").insert(0, "a");
  doc.commit(); // 7@0, 7@1
  return doc;
}

function conflicting(text: string): LoroDoc {
  const doc = makeDoc(7);
  doc.getText("t").insert(0, text);
  doc.commit();
  return doc;
}

function expectRejected(doc: LoroDoc, bytes: Uint8Array) {
  const value = doc.toJSON();
  const version = doc.version().toJSON();
  expect(() => doc.import(bytes)).toThrow(/has been used/);
  expect(doc.toJSON()).toEqual(value);
  expect(doc.version().toJSON()).toEqual(version);

  // Still usable: local edits and legitimate remote updates apply.
  verifyDocStillUsable(
    doc,
    (d) => d.getText("after").insert(0, "local"),
    (r) => r.getMap("remote").set("k", "v"),
    1000,
  );
}

describe("importing history that reuses local op ids", () => {
  it("throws instead of trapping (issue repro)", () => {
    const other = conflicting("xyz"); // 7@0..=2
    expectRejected(history(), other.export({ mode: "update" }));
    expectRejected(history(), other.export({ mode: "snapshot" }));
  });

  it("throws instead of scrambling the text", () => {
    const doc = makeDoc(7);
    doc.getText("t").insert(0, "hello");
    doc.commit();
    expectRejected(doc, conflicting("hellO world").export({ mode: "update" }));
    expect(doc.getText("t").toString()).toBe("hello");
  });

  it("throws when the import brings no new op but differs from known ops", () => {
    const doc = makeDoc(7);
    doc.getText("t").insert(0, "abc");
    doc.commit();
    const base = doc.frontiers();
    doc.getText("t").insert(3, "de");
    doc.commit();

    const fork = doc.forkAt(base);
    fork.setPeerId(7);
    fork.getText("t").insert(1, "XY");
    fork.commit();
    expectRejected(doc, fork.export({ mode: "update" }));
    expect(doc.getText("t").toString()).toBe("abcde");
  });

  it("throws when an update conflicts with one waiting for the same dep", () => {
    const dep = makeDoc(1);
    dep.getText("t").insert(0, "x");
    dep.commit();
    const depUpdate = dep.export({ mode: "update" });
    const writer = (text: string) => {
      const doc = dep.fork();
      doc.setPeerId(7);
      doc.getText("t").insert(1, text);
      doc.commit();
      return doc.export({ mode: "update", from: dep.version() });
    };
    const [a, b] = [writer("A"), writer("B")];

    const doc = new LoroDoc();
    doc.import(a);
    doc.import(a); // Delivering the same update again is fine.
    expect(() => doc.import(b)).toThrow(/has been used/);
    expect(doc.import(depUpdate).pending).toBeNull();
    expect(doc.getText("t").toString()).toBe("xA");
  });

  it("throws on a local write over a parked id and recovers with the dep", () => {
    const dep = makeDoc(1);
    dep.getText("t").insert(0, "x");
    dep.commit();
    const depUpdate = dep.export({ mode: "update" });
    const writer = dep.fork();
    writer.setPeerId(7);
    writer.getText("t").insert(1, "ab");
    writer.commit();
    const update = writer.export({ mode: "update", from: dep.version() });

    const doc = makeDoc(7);
    expect(doc.import(update).pending).not.toBeNull();
    expect(() => doc.getMap("m").set("k", 1)).toThrow(
      /Concurrent ops with the same peer id/,
    );
    doc.commit();

    expect(doc.import(depUpdate).pending).toBeNull();
    expect(doc.getText("t").toString()).toBe("xab");
    doc.getMap("m").set("k", 1);
    doc.commit();
    expect(doc.getMap("m").get("k")).toBe(1);
  });

  it("throws from attach and checkoutToLatest instead of trapping", () => {
    const doc = new LoroDoc();
    doc.getText("t").insert(0, "a");
    doc.commit();
    doc.detach();
    // A list insert past the end: a detached import does not check it.
    doc.importJsonUpdates(
      makeJsonUpdateSchema(
        [
          {
            id: "0@0",
            ops: [
              {
                container: "cid:root-l:List",
                counter: 0,
                content: { type: "insert", pos: 5, value: [0] },
              },
            ],
          },
        ],
        { peers: ["3"], startVersion: {} },
      ) as any,
    );
    const before = doc.frontiers();
    expect(() => doc.attach()).toThrow();
    expect(() => doc.checkoutToLatest()).toThrow();
    expect(doc.isDetached()).toBe(true);
    expect(doc.frontiers()).toEqual(before);
    expect(doc.getText("t").toString()).toBe("a");
    doc.checkout(before);
    expect(doc.export({ mode: "update" }).length).toBeGreaterThan(0);
    // A snapshot holds the latest state, which cannot be built: it throws.
    expect(() => doc.export({ mode: "snapshot" })).toThrow();
  });

    it("still accepts re-imports of what the doc already has", () => {
    const doc = history();
    const updates = doc.export({ mode: "update" });
    const snapshot = doc.export({ mode: "snapshot" });
    const version = doc.version().toJSON();
    for (const bytes of [updates, snapshot, updates]) {
      const status = doc.import(bytes);
      expect(status.success.size).toBe(0);
      expect(status.pending).toBeNull();
    }
    expect(doc.version().toJSON()).toEqual(version);
  });

  it("still accepts overlapping re-imports of the same history", () => {
    const source = makeDoc(1);
    const text = source.getText("t");
    text.insert(0, "hello world");
    source.commit();
    const target = new LoroDoc();
    applyUpdate(source, target, null);
    text.delete(0, 6);
    text.insert(0, "hi ");
    source.commit();
    applyUpdate(source, target, null);
    target.import(source.export({ mode: "snapshot" }));
    expect(target.toJSON()).toEqual(source.toJSON());
  });
});
