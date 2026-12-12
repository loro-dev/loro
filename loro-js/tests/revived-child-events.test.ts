import { describe, expect, test } from "vitest";

import { LoroDoc, LoroList, LoroText } from "../src/index";
import type { ContainerID, Delta, LoroEventBatch } from "../src/index";
import {
  applyListDelta,
  applyTextDelta,
  exchangeUpdates,
  makeDoc,
  makePeers,
} from "./support/test-utils";

// A child container that an event attaches starts from empty for a listener,
// so, as in Rust's DocState::apply_diff, its event must carry its whole state
// ("revival") rather than a delta against the state it had while hidden.

function merged(...docs: LoroDoc[]): LoroDoc {
  const doc = new LoroDoc();
  for (const source of docs) exchangeUpdates(source, doc);
  return doc;
}

function eventsOf(batches: readonly LoroEventBatch[]): unknown[] {
  return batches.flatMap((batch) =>
    batch.events.map((event) => [
      event.target,
      JSON.parse(JSON.stringify(event.diff)) as unknown,
    ]),
  );
}

describe("events for child containers attached by a checkout", () => {
  // The expected events are exactly what loro-crdt emits.
  test("carry the full state of a map child set back from null", () => {
    const p1 = makeDoc(1);
    const text = p1.getMap("map").setContainer("key", new LoroText());
    text.insert(0, "😀");
    p1.getMap("map").set("key", null);
    p1.commit();
    const doc = merged(p1);
    const batches: LoroEventBatch[] = [];
    doc.subscribe((batch) => batches.push(batch));
    doc.checkout([{ peer: "1", counter: 1 }]);
    expect(doc.toJSON()).toEqual({ map: { key: "😀" } });
    expect(eventsOf(batches)).toEqual([
      ["cid:root-map:Map", { type: "map", updated: { key: "😀" } }],
      [text.id, { type: "text", diff: [{ insert: "😀" }] }],
    ]);
  });

  test("carry the full state of a list child whose element is restored", () => {
    const p1 = makeDoc(1);
    const child = p1.getList("list").insertContainer(0, new LoroList());
    p1.commit();
    child.insert(0, 5);
    p1.commit();
    p1.getList("list").delete(0, 1);
    p1.commit();
    const doc = merged(p1);
    const batches: LoroEventBatch[] = [];
    doc.subscribe((batch) => batches.push(batch));
    doc.checkout([{ peer: "1", counter: 1 }]);
    expect(doc.toJSON()).toEqual({ list: [[5]] });
    expect(eventsOf(batches)).toEqual([
      ["cid:root-list:List", { type: "list", diff: [{ insert: [[5]] }] }],
      [child.id, { type: "list", diff: [{ insert: [5] }] }],
    ]);
  });

  test("replace a delta against the hidden state with the full state", () => {
    const [p1, p2] = makePeers(1, 2);
    const text = p1.getMap("map").setContainer("key", new LoroText());
    p1.commit();
    exchangeUpdates(p1, p2);
    // Edited concurrently with the key being overwritten.
    (p2.getContainerById(text.id) as LoroText).insert(0, "ab");
    p2.commit();
    p1.getMap("map").set("key", "scalar");
    p1.commit();
    const doc = merged(p1, p2);
    expect(doc.toJSON()).toEqual({ map: { key: "scalar" } });
    const batches: LoroEventBatch[] = [];
    doc.subscribe((batch) => batches.push(batch));
    doc.checkout([
      { peer: "1", counter: 0 },
      { peer: "2", counter: 1 },
    ]);
    expect(doc.toJSON()).toEqual({ map: { key: "ab" } });
    // Before, the text event deleted "ab" from a child the listener had just
    // created empty.
    expect(eventsOf(batches)).toEqual([
      ["cid:root-map:Map", { type: "map", updated: { key: "ab" } }],
      [text.id, { type: "text", diff: [{ insert: "ab" }] }],
    ]);
  });

  test("revive a list child that a whole-value list diff deletes and re-inserts", () => {
    const [p1, p2, p3] = makePeers(1, 2, 3);
    p1.getList("list").insert(0, "s");
    p1.commit();
    exchangeUpdates(p1, p2);
    const text = p2.getList("list").insertContainer(1, new LoroText());
    text.insert(0, "a");
    p2.commit();
    exchangeUpdates(p1, p3);
    exchangeUpdates(p2, p3);
    const version = p3.frontiers();
    p1.getList("list").insert(1, true);
    p1.commit();
    exchangeUpdates(p1, p3);
    p3.checkout(version);
    // Imported while detached, so checkoutToLatest replays and diffs values.
    p2.getList("list").push(false);
    p2.commit();
    exchangeUpdates(p2, p3);

    const batches: LoroEventBatch[] = [];
    p3.subscribe((batch) => batches.push(batch));
    const model = new Map<ContainerID, unknown[] | string>([
      ["cid:root-list:List", ["s", { child: text.id }]],
      [text.id, "a"],
    ]);
    p3.checkoutToLatest();
    // Apply the events the way a listener does: an inserted child restarts
    // from empty.
    for (const event of batches.flatMap((batch) => batch.events)) {
      if (event.diff.type === "text") {
        model.set(
          event.target,
          applyTextDelta(model.get(event.target) as string, event.diff.diff),
        );
      } else if (event.diff.type === "list") {
        model.set(
          event.target,
          applyListDelta(
            (model.get(event.target) ?? []) as unknown[],
            event.diff.diff as Delta<readonly unknown[]>[],
            (value) => {
              if (value instanceof LoroText) {
                model.set(value.id, "");
                return { child: value.id };
              }
              return value;
            },
          ),
        );
      }
    }
    const list = model.get("cid:root-list:List") as unknown[];
    const resolved = list.map((value) =>
      typeof value === "object" && value !== null && "child" in value
        ? model.get((value as { child: ContainerID }).child)
        : value,
    );
    expect(p3.toJSON()).toEqual({ list: ["s", true, "a", false] });
    expect(resolved).toEqual(["s", true, "a", false]);
  });
});
