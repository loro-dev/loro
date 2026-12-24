import { runInNewContext } from "node:vm";
import { describe, expect, it, vi } from "vitest";
import * as bundler from "../bundler/index";
import * as nodejs from "../nodejs/index";

for (const [name, makeDoc, api, other] of [
  ["bundler", () => new bundler.LoroDoc(), bundler, nodejs],
  ["nodejs", () => new nodejs.LoroDoc(), nodejs, bundler],
] as const) {
  const { VersionVector, decodeImportBlobMeta } = api;

  describe(`${name} version vector exports (#1452)`, () => {
    it("rejects invalid, freed and foreign wrappers before committing", () => {
      const doc = makeDoc();
      const text = doc.getText("text");
      const freed = doc.version();
      freed.free();
      const live = doc.version();
      const foreign = new other.VersionVector(null);
      let reads = 0;
      const plain = {
        get __wbg_ptr() {
          reads++;
          return undefined;
        },
      };
      const revoked = Proxy.revocable(live, {});
      revoked.revoke();
      let descriptors = 0;
      const interrupted = new Proxy(live, {
        getOwnPropertyDescriptor(target, key) {
          if (++descriptors % 2 === 0) throw new Error("unavailable");
          return Reflect.getOwnPropertyDescriptor(target, key);
        },
      });
      text.insert(0, "abc");
      const pending = doc.getPendingTxnLength();
      expect(pending).toBeGreaterThan(0);
      for (const value of [
        plain,
        Object.create(VersionVector.prototype),
        Object.create(live),
        Object.create(
          VersionVector.prototype,
          Object.getOwnPropertyDescriptors(live),
        ),
        new Proxy(freed, {}),
        new Proxy(foreign, {}),
        interrupted,
        revoked.proxy,
        text,
        freed,
        foreign,
      ]) {
        const from = value as bundler.VersionVector;
        expect(() => doc.export({ mode: "update", from })).toThrow(
          /live VersionVector/,
        );
        expect(() => doc.exportJsonUpdates(from)).toThrow(/live VersionVector/);
        expect(() => doc.exportJsonUpdates(live, from)).toThrow(
          /live VersionVector/,
        );
      }
      expect(reads).toBe(0);
      expect(doc.getPendingTxnLength()).toBe(pending);
      const copy = makeDoc();
      const transferred = VersionVector.decode(foreign.encode());
      copy.import(doc.export({ mode: "update", from: transferred }));
      expect(copy.toJSON()).toEqual({ text: "abc" });
      // Even when the forwarding check throws, a later alias remains usable.
      expect(doc.exportJsonUpdates(new Proxy(live, {})).changes).toHaveLength(
        1,
      );
      transferred.free();
      foreign.free();
      live.free();
      copy.free();
      doc.free();
    });

    it("accepts live vectors through transparent and reactive proxies", () => {
      const doc = makeDoc();
      doc.setPeerId(1);
      const text = doc.getText("text");
      text.insert(0, "abc");
      doc.commit();
      const start = doc.version();
      text.insert(3, "d");
      doc.commit();
      const end = doc.oplogVersion();

      // A reactive proxy can wrap object-valued property reads again.
      const reactive = <T extends object>(value: T): T =>
        new Proxy(value, {
          get(target, key, receiver) {
            const result = Reflect.get(target, key, receiver);
            return result !== null && typeof result === "object"
              ? reactive(result)
              : result;
          },
        });
      for (const from of [
        new Proxy(start, {}),
        reactive(new Proxy(start, {})),
      ]) {
        const to = reactive(end);
        expect(doc.export({ mode: "update", from })).toEqual(
          doc.export({ mode: "update", from: start }),
        );
        expect(doc.exportJsonUpdates(from, to)).toEqual(
          doc.exportJsonUpdates(start, end),
        );
        expect(doc.exportJsonUpdates(from, from).changes).toHaveLength(0);
        const copy = new VersionVector(from);
        expect(copy.compare(start)).toBe(0);
        copy.free();
      }
      const proxied = reactive(start);
      Object.seal(start);
      start.setEnd({ peer: "1", counter: 1 });
      expect(
        doc.exportJsonUpdates(proxied, end).changes[0].ops[0].counter,
      ).toBe(1);
      const finalizers = Reflect.get(globalThis, "FinalizationRegistry")
        .prototype as { unregister(token: object): boolean };
      const unregister = vi.spyOn(finalizers, "unregister");
      try {
        proxied.free();
        expect(unregister.mock.calls.some(([token]) => token === start)).toBe(
          true,
        );
      } finally {
        unregister.mockRestore();
      }
      expect(() => doc.exportJsonUpdates(proxied)).toThrow(
        /live VersionVector/,
      );
      end.free();
      doc.free();
    });

    it("releases a vector through a proxy that wraps method calls", () => {
      const doc = makeDoc();
      const original = Object.seal(doc.version());
      const from = new Proxy(original, {
        get(target, key, receiver) {
          const value = Reflect.get(target, key, receiver);
          return typeof value === "function"
            ? (...args: unknown[]) => Reflect.apply(value, receiver, args)
            : value;
        },
      });
      doc.getText("text").insert(0, "abc");
      expect(doc.export({ mode: "update", from })).toEqual(
        doc.export({ mode: "update" }),
      );
      expect(doc.exportJsonUpdates(from).changes).toHaveLength(1);
      from.free();
      expect(() => doc.exportJsonUpdates(original)).toThrow(
        /live VersionVector/,
      );
      expect(() => doc.export({ mode: "update", from })).toThrow(
        /live VersionVector/,
      );
      doc.free();
    });

    it("keeps the subclass prototype on the registered wrapper", () => {
      const Base: typeof bundler.VersionVector = VersionVector;
      class Bookmark extends Base {
        label() {
          return this.get("1");
        }
      }
      const doc = makeDoc();
      const bookmark = new Bookmark(new Map([["1", 1]]));
      expect(bookmark).toBeInstanceOf(Bookmark);
      expect(bookmark).toBeInstanceOf(VersionVector);
      expect(bookmark.label()).toBe(1);
      const proxy = new Proxy(bookmark, {});
      expect(doc.exportJsonUpdates(bookmark, proxy).changes).toHaveLength(0);
      bookmark.free();
      doc.free();
    });

    it("keeps the current export stable when a pre-commit callback edits a vector", () => {
      const doc = makeDoc();
      doc.setPeerId(1);
      const start = doc.version();
      const end = new VersionVector(new Map([["1", 3]]));
      const unsubscribe = doc.subscribePreCommit(() => {
        start.setEnd({ peer: "1", counter: 2 });
      });
      doc.getText("text").insert(0, "abc");
      const first = doc.exportJsonUpdates(start, end);
      const second = doc.exportJsonUpdates(start, end);
      expect(first.changes[0].ops[0].counter).toBe(0);
      expect(second.changes[0].ops[0].counter).toBe(2);
      unsubscribe();
      start.free();
      end.free();
      doc.free();
    });

    it("registers every vector factory and keeps wrappers reusable", () => {
      const doc = makeDoc();
      doc.setPeerId(1);
      const text = doc.getText("text");
      text.insert(0, "abc");
      doc.commit();
      const initial = doc.version();
      const meta = decodeImportBlobMeta(doc.export({ mode: "update" }), true);
      const starts = [
        initial,
        doc.oplogVersion(),
        doc.frontiersToVV(doc.frontiers()),
        new VersionVector(initial),
        new VersionVector(initial.toJSON()),
        new VersionVector(runInNewContext('new Map([["1", 3]])')),
        new VersionVector(initial.encode()),
        VersionVector.parseJSON(initial.toJSON()),
        VersionVector.decode(initial.encode()),
        meta.partialEndVersionVector,
      ];
      text.insert(3, "d");
      doc.commit();
      const end = doc.oplogVersion();
      const update = doc.export({ mode: "update", from: initial });
      const range = doc.exportJsonUpdates(initial, end, false);
      expect(range.changes[0].ops[0].counter).toBe(3);
      for (const from of starts) {
        expect(from).toBeInstanceOf(VersionVector);
        expect(doc.export({ mode: "update", from })).toEqual(update);
        expect(doc.exportJsonUpdates(from, end, false)).toEqual(range);
        expect(doc.exportJsonUpdates(from, from).changes).toHaveLength(0);
        expect(from.get("1")).toBe(3);
        from.free();
      }
      for (const from of [
        new VersionVector(null),
        new VersionVector(undefined),
        doc.shallowSinceVV(),
        meta.partialStartVersionVector,
      ]) {
        expect(doc.export({ mode: "update", from })).toEqual(
          doc.export({ mode: "update" }),
        );
        expect(doc.exportJsonUpdates(from, end)).toEqual(
          doc.exportJsonUpdates(),
        );
        from.free();
      }
      end.free();
      doc.free();
    });

    it("reads the current value after each mutation", () => {
      const doc = makeDoc();
      doc.setPeerId(1);
      doc.getText("text").insert(0, "abcd");
      doc.commit();
      const from = doc.version();
      const check = (counter: number) => {
        const expected = new VersionVector(
          counter ? new Map([["1", counter]]) : null,
        );
        expect(doc.exportJsonUpdates(from)).toEqual(
          doc.exportJsonUpdates(expected),
        );
        expect(doc.exportJsonUpdates(undefined, from)).toEqual(
          doc.exportJsonUpdates(undefined, expected),
        );
        expect(doc.export({ mode: "update", from })).toEqual(
          doc.export({ mode: "update", from: expected }),
        );
        expected.free();
      };
      from.setEnd({ peer: "1", counter: 1 });
      check(1);
      from.setLast({ peer: "1", counter: 2 });
      check(3);
      from.remove("1");
      check(0);
      from.free();
      doc.free();
    });
  });
}
