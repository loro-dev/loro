import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
    Awareness,
    EphemeralStore,
    EphemeralStoreWasm,
    EphemeralListener,
    setDebug,
    EphemeralStoreEvent,
} from "../bundler/index";

afterEach(() => {
    vi.useRealTimers();
});

describe("EphemeralStore", () => {
    it("set and get", () => {
        const store = new EphemeralStoreWasm(30_000);
        store.set("key1", { foo: "bar" });
        expect(store.get("key1")).toEqual({ foo: "bar" });
        expect(store.getAllStates()).toEqual({ "key1": { foo: "bar" } });
    });

    it("sync", () => {
        const store = new EphemeralStoreWasm(30_000);
        store.set("key1", { foo: "bar" });
        let changed: EphemeralStoreEvent = { by: "local", added: [], updated: [], removed: [] };

        const storeB = new EphemeralStoreWasm(30_000);
        storeB.subscribe((e) => {
            changed = e;
        });
        storeB.apply(store.encode("key1"));

        expect(changed).toStrictEqual({ by: "import", added: ["key1"], updated: [], removed: [] });
        expect(storeB.get("key1")).toEqual({ foo: "bar" });
        expect(storeB.getAllStates()).toEqual({ "key1": { foo: "bar" } });
    });

    it("should remove outdated", () => {
        vi.useFakeTimers();
        setDebug();
        let outdated: string[] = [];
        const store = new EphemeralStoreWasm(5);
        store.subscribe((e) => {
            if (e.removed.length > 0) {
                outdated = e.removed;
            }
        });
        store.set("key1", { foo: "bar" });
        vi.advanceTimersByTime(10);
        store.removeOutdated();
        expect(outdated).toEqual(["key1"]);
        expect(store.getAllStates()).toEqual({});
        store.free();
    });

    it("wrapped", () => {
        vi.useFakeTimers();
        const store = new EphemeralStore(10);
        let i = 0;
        const listener = ((e) => {
            if (i === 0) {
                expect(e).toStrictEqual({
                    by: "local",
                    removed: [],
                    updated: [],
                    added: ["key1"],
                });
            }
            if (i === 1) {
                expect(e).toStrictEqual({
                    by: "import",
                    removed: [],
                    updated: [],
                    added: ["key2"],
                });
            }
            if (i >= 2) {
                expect(e.by).toBe("timeout");
                for (const r of e.removed) {
                    expect(["key1", "key2"]).toContain(r);
                }
            }

            i += 1;
        }) as EphemeralListener;
        store.subscribe(listener);
        store.set("key1", "123");
        const b = new EphemeralStore(10);
        b.set("key2", "223");
        const bytes = b.encode("key2");
        store.apply(bytes);
        expect(store.getAllStates()).toEqual({ "key1": "123", "key2": "223" });
        vi.advanceTimersByTime(20);
        expect(store.getAllStates()).toEqual({});
        expect(i).toBeGreaterThanOrEqual(3);
        store.destroy();
        b.destroy();
    });

    it("consistency", () => {
        const a = new EphemeralStoreWasm(10);
        const b = new EphemeralStoreWasm(10);
        a.set("key1", 0);
        const oldBytes = a.encode("key1");
        a.set("key1", 1);
        const newBytes = a.encode("key1");
        b.apply(newBytes);
        b.apply(oldBytes);
        expect(a.get("key1")).toBe(1);
        expect(b.get("key1")).toBe(1);
    });

    it("encode binary", () => {
        const a = new EphemeralStoreWasm(10);
        const b = new EphemeralStoreWasm(10);
        a.set("key1", {
            a: Uint8Array.from([1, 2, 3, 4]),
            b: Uint8Array.from([5, 6, 7, 8]),
        });
        const bytes = a.encodeAll();
        b.apply(bytes);
        expect(b.get("key1")).toEqual({
            a: Uint8Array.from([1, 2, 3, 4]),
            b: Uint8Array.from([5, 6, 7, 8]),
        });
    });

    it("generic type", () => {
        // Define a type to test type inference
        const store = new EphemeralStore<{ foo: string, bar: number }>(10);
        // This should compile correctly
        store.set("foo", "bar");
        store.set("bar", 1);

        // Verify runtime values are correct
        expect(store.get("foo")).toBe("bar");
        expect(store.get("bar")).toBe(1);

        // Type inference for get should work too
        const foo: string | undefined = store.get("foo");
        const bar: number | undefined = store.get("bar");
        expect(foo).toBe("bar");
        expect(bar).toBe(1);

        // @ts-expect-error - This should fail type checking as "foo" expects string
        store.set("foo", 123);
        // @ts-expect-error - This should fail type checking as "bar" expects number
        store.set("bar", "string");
        // @ts-expect-error - This should fail type checking as "baz" is not in the type
        store.set("baz", "value");
    });

    it("subscribe", () => {
        const store = new EphemeralStore(10);
        let callTimes = 0;
        store.subscribe((_update) => {
            store.getAllStates();
            callTimes += 1;
        })
        store.set("a", 1);
        store.set("b", 2);
        store.set("c", 3);
        expect(callTimes).toBe(3);
    });

    it("subscribe nest", () => {
        const store = new EphemeralStore(10);
        let callTimes = 0;
        store.subscribe((_update) => {
            store.getAllStates();
            if (callTimes === 0) {
                store.set("a", 2);
            }
            callTimes += 1;
        })
        store.set("a", 1);
        store.set("b", 2);
        store.set("c", 3);
        expect(callTimes).toBe(4);
        expect(store.getAllStates()).toEqual({ "a": 2, "b": 2, "c": 3 });
    });

    it("expires deletion tombstones, throws after destroy, and handles Symbol.dispose", () => {
        vi.useFakeTimers();
        const store = new EphemeralStore(20);
        store.set("k", "v");
        expect(store.inner.hasEntries()).toBe(true);

        // Deleting the last live key leaves a tombstone; timer must keep running until it expires.
        store.delete("k");
        expect(store.getAllStates()).toEqual({});
        expect(store.inner.hasEntries()).toBe(true);

        vi.advanceTimersByTime(60);
        expect(store.inner.hasEntries()).toBe(false);
        expect(vi.getTimerCount()).toBe(0);

        // Deleting directly on an empty store also starts cleanup and expires the tombstone.
        store.delete("ghost");
        expect(store.inner.hasEntries()).toBe(true);
        vi.advanceTimersByTime(60);
        expect(store.inner.hasEntries()).toBe(false);
        expect(vi.getTimerCount()).toBe(0);

        // destroy() frees inner WASM memory and is idempotent.
        store.subscribe(() => {
            store.getAllStates();
        });
        store.destroy();
        store.destroy();
        expect(() => store.inner).toThrow(/EphemeralStore has been destroyed/);
        expect(() => store.get("k")).toThrow(/EphemeralStore has been destroyed/);
        expect(() => store.set("k", "v")).toThrow(/EphemeralStore has been destroyed/);
        expect(() => store.getAllStates()).toThrow(/EphemeralStore has been destroyed/);

        const disposable = new EphemeralStore(20);
        disposable.set("x", 1);
        disposable[Symbol.dispose]();
        expect(() => disposable.get("x")).toThrow(/EphemeralStore has been destroyed/);
        expect(vi.getTimerCount()).toBe(0);
    });

    it("arms and stops cleanup timers even when listeners throw", () => {
        // EphemeralStore listeners run via WASM's pending event queue and surface
        // exceptions asynchronously through `unhandledRejection`. Run in an
        // isolated subprocess so we can assert both rejections and timer teardown.
        const result = spawnSync(
            process.execPath,
            [
                "-e",
                `
                const assert = require("node:assert/strict");
                const { EphemeralStore } = require("./nodejs/index.js");
                const errors = [];
                process.on("unhandledRejection", (err) => errors.push(String(err)));

                const store = new EphemeralStore(40);
                store.subscribe((e) => {
                    if (e.by === "local") throw new Error("local boom");
                    if (e.by === "timeout" && e.removed.length > 0) throw new Error("timeout boom");
                });
                store.set("k", 1);
                assert.equal(store.inner.hasEntries(), true);

                setTimeout(() => {
                    assert.equal(store.inner.hasEntries(), false);
                    assert.ok(errors.some((e) => e.includes("local boom")), "missing local boom: " + errors);
                    assert.ok(errors.some((e) => e.includes("timeout boom")), "missing timeout boom: " + errors);
                    store.destroy();
                }, 150);
                `,
            ],
            { cwd: fileURLToPath(new URL("..", import.meta.url)), encoding: "utf8" },
        );
        expect(result.status, result.stderr).toBe(0);

        vi.useFakeTimers();
        const awareness = new Awareness("1", 20);
        try {
            awareness.addListener((_, origin) => {
                if (origin === "local") throw new Error("awareness local boom");
                if (origin === "timeout") throw new Error("awareness timeout boom");
            });
            expect(() => awareness.setLocalState({ v: 1 })).toThrow("awareness local boom");
            expect(vi.getTimerCount()).toBe(1);

            vi.advanceTimersByTime(20);
            expect(() => vi.advanceTimersByTime(10)).toThrow("awareness timeout boom");
            expect(awareness.inner.isEmpty()).toBe(true);
            expect(vi.getTimerCount()).toBe(0);
        } finally {
            awareness[Symbol.dispose]();
        }
        expect(() => awareness.getLocalState()).toThrow(/Awareness has been destroyed/);
        expect(() => awareness.setLocalState({ v: 2 })).toThrow(/Awareness has been destroyed/);
    });
});
describe("destroy during notification", () => {
    it.each(["set", "delete", "apply", "local update"])("%s may destroy the store", (op) => {
        const store = new EphemeralStore(30000);
        const other = new EphemeralStore(30000);
        try {
            if (op === "delete") store.set("key", 1);
            let calls = 0;
            const dispose = () => { calls++; store.destroy(); };
            if (op === "local update") store.subscribeLocalUpdates(dispose);
            else store.subscribe(dispose);
            if (op === "apply") {
                other.set("key", 1);
                store.apply(other.encodeAll());
            } else if (op === "delete") store.delete("key");
            else store.set("key", 1);
            expect(calls).toBe(1);
        } finally {
            store.destroy();
            other.destroy();
        }
    });

    it.each(["local", "apply"])("%s may destroy awareness", (op) => {
        const a = new Awareness("1");
        const b = new Awareness("2");
        try {
            let calls = 0;
            a.addListener(() => { calls++; a.destroy(); });
            if (op === "local") a.setLocalState(1);
            else {
                b.setLocalState(1);
                a.apply(b.encodeAll());
            }
            expect(calls).toBe(1);
        } finally {
            a.destroy();
            b.destroy();
        }
    });

    it("can destroy either wrapper during a cleanup tick", () => {
        vi.useFakeTimers();
        const store = new EphemeralStore(20);
        const local = new Awareness("1", 20);
        const remote = new Awareness("2", 20);
        try {
            const expired = new Set<string>();
            store.subscribe(event => {
                if (event.by === "timeout" && event.removed.length) {
                    expired.add("store");
                    store.destroy();
                }
            });
            local.addListener((_, origin) => {
                if (origin === "timeout") {
                    expired.add("awareness");
                    local.destroy();
                }
            });
            store.set("k", 1);
            remote.setLocalState(1);
            local.apply(remote.encodeAll());
            vi.advanceTimersByTime(100);
            expect(expired).toEqual(new Set(["store", "awareness"]));
            expect(() => store.get("k")).toThrow(/EphemeralStore has been destroyed/);
            expect(() => local.getLocalState()).toThrow(/Awareness has been destroyed/);
        } finally {
            store.destroy();
            local.destroy();
            remote.destroy();
        }
        expect(vi.getTimerCount()).toBe(0);
    });
});
