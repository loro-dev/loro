import { describe, expect, it } from "vitest";
import { LoroDoc, type PeerID } from "../bundler/index";
import {
  applyUpdate,
  base64ToBytes,
  makeDoc,
  makeJsonUpdateSchema,
  roundTripSnapshot,
  trackEvents,
  verifyDocStillUsable,
} from "./helpers";

// A tree create/move whose parent node is not in the op's causal history used to be
// applied on the import fast path. With a subscriber the event computation then
// panicked inside the doc locks, which traps the WASM instance ("RuntimeError:
// unreachable") and leaves the doc dead. Such imports must throw a readable error and
// leave the doc unchanged and usable. See context/tree-parent-validation.md.

/** Peer 1 creates the root node `0@1` of tree "tree". */
function base(): LoroDoc {
  const doc = makeDoc(1);
  doc.getTree("tree").createNode();
  doc.commit();
  return doc;
}

function victim(subscribed: boolean): { doc: LoroDoc; events: () => number } {
  const doc = roundTripSnapshot(base(), 3);
  const tracker = subscribed ? trackEvents(doc) : undefined;
  return { doc, events: () => tracker?.count ?? 0 };
}

const TREE = "cid:root-tree:Tree";

function forged(
  peers: PeerID[],
  id: string,
  content: unknown,
  counter: number,
) {
  return JSON.stringify(
    makeJsonUpdateSchema(
      [
        {
          id,
          deps: ["0@0"],
          lamport: 1,
          ops: [{ container: TREE, content, counter }],
        },
      ],
      { peers, startVersion: {} },
    ),
  );
}

/** Peer 1 extends its own head with a create under a parent that never existed. */
const SAME_PEER_JSON = forged(
  ["1", "4242"],
  "1@0",
  { type: "create", target: "1@0", parent: "999999@1", fractional_index: "80" },
  1,
);
/** The same change from a new peer. */
const NEW_PEER_JSON = forged(
  ["1", "2", "4242"],
  "0@1",
  { type: "create", target: "0@1", parent: "999999@2", fractional_index: "80" },
  0,
);
/** Peer 1 moves its root node under the unknown parent. */
const MOVE_JSON = forged(
  ["1", "4242"],
  "1@0",
  { type: "move", target: "0@0", parent: "999999@1", fractional_index: "80" },
  1,
);
/** Peer 1 deletes a node that never existed. */
const DELETE_JSON = forged(
  ["1", "4242"],
  "1@0",
  { type: "delete", target: "999999@1" },
  1,
);

// Binary forms of the changes above, exported by a build that accepted them: the
// fixed build cannot produce them through its public API.
const SAME_PEER_UPDATE =
  "bG9ybwAAAAAAAAAAAAAAAK6zV9IABFUBAQEBARkCAQAAAAAAAACSEAAAAAAAAAABAQAAAAAABQEAAAEABgEEAQMAAAUEdHJlZQkBAgIBAAMBAYAOAQQCAQACAQACARACAQEACAABAAABv4Q9";
const NEW_PEER_UPDATE =
  "bG9ybwAAAAAAAAAAAAAAAFQzRM4ABF8AAQEBASMDAgAAAAAAAACSEAAAAAAAAAEAAAAAAAAAAQEBAQIBAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgEAAgEAAgEQAgEBAAgAAAAAAb+EPQ==";
const MOVE_UPDATE =
  "bG9ybwAAAAAAAAAAAAAAAGeuUC4ABFUBAQEBARkCAQAAAAAAAACSEAAAAAAAAAABAQAAAAAABQEAAAEABgEEAQMAAAUEdHJlZQkBAgIBAAMBAYAOAQQCAQACAQACARACAQEACAAAAAABv4Q9";
const SAME_PEER_SNAPSHOT =
  "bG9ybwAAAAAAAAAAAAAAACjg3kIAA5wAAABMT1JPAAACAAIBGAIBAAAAAAAAAJIQAAAAAAAAAQEAAAAAAAUBAAABAAYBBAEDAAAFBHRyZWUJAQICAQADAQGADgEEAgQAAgQAAgQQAgQBAAwAAAABAAEAAAG/hD0AAgBmcgEBAgACAHZ2AQEEAABYAGAAAwAUw9z+AQAAAAUAAAAMAAAAAAAAAAABAAAAAAACAHZ2lijVh3kAAACMAAAATE9STwAEIk0YYECCTAAAAPkFAAIBAAR0cmVlBAAAAAkEAAEAAAAUAEEABgCDIQBBAwEAAR4AcAAAAAQCAgE6ABIFBwAFBgDwBAkBAgIBAAMBAYAAAAANACEAAwAAAAAAsBcRCAEAAAAFAAAADQAAAQAAAAAAAAAAAAAAAQYAgwR0cmVlcZYma2QAAAAAAAAA";

async function expectRejected(
  subscribed: boolean,
  run: (doc: LoroDoc) => void,
) {
  const { doc, events } = victim(subscribed);
  const value = doc.toJSON();
  const vv = doc.oplogVersion().toJSON();
  let error: unknown;
  try {
    run(doc);
  } catch (e) {
    error = e;
  }
  // LoroError reaches JS as its message.
  expect(error).toBeDefined();
  expect(String(error)).toMatch(/Decode error/);
  expect(String(error)).not.toMatch(/unreachable/);
  expect(doc.toJSON()).toEqual(value);
  expect(doc.oplogVersion().toJSON()).toEqual(vv);
  await Promise.resolve();
  expect(events()).toBe(0);

  // Still usable: reads, local edits, export, and a valid remote update.
  const tree = doc.getTree("tree");
  expect(tree.getNodes().length).toBe(1);
  let localId: ReturnType<typeof tree.createNode>["id"];
  doc.export({ mode: "snapshot" });
  doc.export({ mode: "update" });
  verifyDocStillUsable(
    doc,
    () => {
      const local = tree.createNode(tree.roots()[0].id);
      localId = local.id;
      expect(tree.has(local.id)).toBe(true);
    },
    (remote) => {
      remote.getTree("tree").createNode(localId);
    },
  );
}

describe("tree ops naming a parent outside their causal history", () => {
  for (const subscribed of [true, false]) {
    const label = subscribed ? "subscribed" : "unsubscribed";

    it(`throws on a binary update, ${label}`, async () => {
      for (const update of [SAME_PEER_UPDATE, NEW_PEER_UPDATE, MOVE_UPDATE]) {
        await expectRejected(subscribed, (doc) =>
          doc.import(base64ToBytes(update)),
        );
      }
    });

    it(`throws on JSON updates, ${label}`, async () => {
      for (const json of [
        SAME_PEER_JSON,
        NEW_PEER_JSON,
        MOVE_JSON,
        DELETE_JSON,
      ]) {
        await expectRejected(subscribed, (doc) => doc.importJsonUpdates(json));
      }
    });

    it(`throws on a snapshot, ${label}`, async () => {
      await expectRejected(subscribed, (doc) =>
        doc.import(base64ToBytes(SAME_PEER_SNAPSHOT)),
      );
    });
  }

  it("still accepts a parent created earlier in the same change and by another peer", () => {
    const peer1 = base();
    const peer2 = roundTripSnapshot(peer1, 2);
    const tree2 = peer2.getTree("tree");
    const a = tree2.createNode(tree2.roots()[0].id);
    const b = tree2.createNode(a.id);
    peer2.commit();

    const { doc } = victim(true);
    applyUpdate(peer2, doc);
    const tree = doc.getTree("tree");
    const c = tree.createNode(b.id);
    doc.commit();
    applyUpdate(doc, peer2);
    expect(tree.has(c.id)).toBe(true);
    expect(peer2.toJSON()).toEqual(doc.toJSON());
  });
});

it("accepts concurrent tree moves in both delivery orders", () => {
  const left = base();
  const tree = left.getTree("tree");
  const a = tree.roots()[0].id;
  const b = tree.createNode().id;
  left.commit();
  const from = left.oplogVersion();
  const right = new LoroDoc();
  right.setPeerId(2);
  right.import(left.export({ mode: "snapshot" }));

  tree.move(a, b);
  right.getTree("tree").move(b, a);
  const leftUpdate = left.export({ mode: "update", from });
  const rightUpdate = right.export({ mode: "update", from });
  left.import(rightUpdate);
  right.import(leftUpdate);
  expect(tree.roots().map((node) => node.id)).toEqual([b]);
  expect(right.toJSON()).toEqual(left.toJSON());
});
