import { describe, expect, it } from "vitest";
import { CounterDiff, LoroDoc } from "../bundler/index";
import { nextTick, roundTripSnapshot } from "./helpers";

describe("counter", () => {
  it("increment", () => {
    const doc = new LoroDoc();
    const counter = doc.getCounter("counter");
    counter.increment(1);
    counter.increment(2);
    counter.decrement(1);
    expect(counter.value).toBe(2);
  });

  it("keeps the remainder in a live diff and honors changes to its increment", () => {
    const source = new LoroDoc();
    const counter = source.getCounter("n");
    const big = 2 ** 53;
    counter.increment(big);
    counter.increment(1);
    source.commit();

    const diff = source.diff([], source.frontiers());
    const target = new LoroDoc();
    target.applyDiff(diff);
    target.getCounter("n").decrement(big);
    expect(target.getCounter("n").value).toBe(1);

    const delta = diff[0][1] as CounterDiff;
    expect(delta).toEqual({ type: "counter", increment: big });
    Object.assign(delta, { increment: 7 });
    const edited = new LoroDoc();
    edited.applyDiff(diff);
    expect(edited.getCounter("n").value).toBe(7);
  });

  it("encode", async () => {
    const doc = new LoroDoc();
    const counter = doc.getCounter("counter");
    counter.increment(1);
    counter.increment(2);
    counter.decrement(4);

    const updates = doc.export({ mode: "update" });
    const json = doc.exportJsonUpdates();
    const doc2 = new LoroDoc();
    doc2.import(updates);
    expect(doc2.toJSON()).toStrictEqual(doc.toJSON());
    const doc3 = roundTripSnapshot(doc);
    expect(doc3.toJSON()).toStrictEqual(doc.toJSON());
    const doc4 = new LoroDoc();
    doc4.importJsonUpdates(json);
    expect(doc4.toJSON()).toStrictEqual(doc.toJSON());
  });
});

describe("counter event", () => {
  it("event", async () => {
    const doc = new LoroDoc();
    let triggered = false;
    doc.subscribe((e) => {
      triggered = true;
      const diff = e.events[0].diff as CounterDiff;
      expect(diff.type).toBe("counter");
      expect(diff.increment).toStrictEqual(-1);
    });
    const counter = doc.getCounter("counter");

    counter.increment(1);
    counter.increment(2);
    counter.decrement(4);
    doc.commit();
    await nextTick();
    expect(triggered).toBe(true);
  });
});
