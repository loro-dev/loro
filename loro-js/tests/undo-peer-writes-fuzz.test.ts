import { describe, expect, test } from "vitest";
import * as js from "../src/index";
import type {
  Container,
  LoroCounter,
  LoroDoc,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
} from "../src/index";
import { loadRustReference } from "./support/rust-reference";

/**
 * Peers write into containers that we delete at the same time. Undo takes back our
 * writes and nothing else. The peers never hear of ours, so what must remain is
 * known exactly:
 *
 * - After each `undo()`, the document has the content of all peers' writes merged
 *   into our document as it was after one of our earlier steps.
 * - After all of them, it has the content of the peers' documents.
 * - `redo()` leads back to the same contents.
 *
 * Where a merge has no single answer, the comparison or the edits leave it out:
 * items and characters are compared without their order, since restored content
 * can land on either side of a peer's insertion. We and the peers delete different
 * values and nodes, since an undo restores what both deleted. Only we move nodes, and
 * we only move what no peer deletes, since a peer's losing move or deletion is not
 * replayed. For the same reason a key is deleted either by us or by the peers. We never
 * delete a key that the same step added or that is not there: such a step changes
 * nothing, so its undo does not bring back a peer's write that the deletion wins over
 * (nor does Rust 1.21.4).
 *
 * Some steps have an import between their commits, so that an undo has to combine the
 * parts. The text it brings is not compared. The key `k3`, which peers leave alone,
 * often goes back to what it was before the step.
 *
 * `FUZZ_UNDO_SEEDS=<from>,<count>` runs other seeds than the pinned ones.
 */
interface Kinds {
  Counter: LoroCounter;
  List: LoroList;
  Map: LoroMap;
  MovableList: LoroMovableList;
  Text: LoroText;
  Tree: LoroTree;
}
type Kind = keyof Kinds;
const KINDS: Kind[] = ["Counter", "List", "Map", "MovableList", "Text", "Tree"];
type Engine = typeof js;
/** The implementation that runs now. */
let engine: Engine = js;

const is = <K extends Kind>(value: unknown, kind: K): value is Kinds[K] =>
  typeof value === "object" &&
  value !== null &&
  "kind" in value &&
  (value as Container).kind() === kind;
const isList = (value: unknown): value is LoroList =>
  is(value, "List") || is(value, "MovableList");

function makeDoc(peer: number): LoroDoc {
  const doc = new engine.LoroDoc();
  doc.setPeerId(peer);
  return doc;
}

const SEEDS = 60;
/** Seeds that failed while this suite was written. */
const PINNED = [
  227, 541, 1020, 1273, 1411, 1910, 1936, 2240, 2391, 100641, 100962, 301230, 402078,
  704212, 2000011, 2010004, 2020030, 2020174,
];

type Next = (limit: number) => number;

function generator(seed: number): Next {
  let state = (seed * 2_654_435_761) >>> 0;
  return (limit) => {
    state = (state + 0x6d2b79f5) | 0;
    let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
    mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
    return ((mixed ^ (mixed >>> 14)) >>> 0) % limit;
  };
}

/** Every container that is visible now, in document order. */
function places(doc: LoroDoc): Container[] {
  const all: Container[] = [];
  const walk = (value: unknown): void => {
    if (typeof value !== "object" || value === null || !("kind" in value)) return;
    const container = value as Container;
    all.push(container);
    if (is(container, "Tree")) {
      for (const node of container.getNodes({ withDeleted: false })) walk(node.data);
    } else if (is(container, "Map")) {
      for (const key of container.keys().sort()) walk(container.get(key));
    } else if (isList(container)) container.toArray().forEach(walk);
  };
  walk(doc.getMap("map"));
  walk(doc.getList("list"));
  walk(doc.getMovableList("movable"));
  walk(doc.getTree("tree"));
  return all;
}

/** The map keys that our current step added. */
const added = new Set<string>();
let serial = 0;
/** A value that only one write has. `ours` says who may delete it. */
const fresh = (ours: boolean): string => `${ours ? "o" : "p"}${(serial += 1)}`;
const isOurs = (value: unknown): boolean =>
  typeof value !== "string" || value.startsWith("o");
const OUR_LETTERS = "abcdefgh";
const PEER_LETTERS = "stuvwxyz";

function put(parent: Container, next: Next): Container | undefined {
  const kind = KINDS[next(KINDS.length)]!;
  const child = new (engine[`Loro${kind}`] as new () => Container)();
  if (is(parent, "Tree")) {
    return parent.createNode().data.setContainer("child", child);
  }
  if (is(parent, "Map")) {
    if (next(4) > 0) {
      const at = `k${next(3)}`;
      if (parent.get(at) === undefined) added.add(`${parent.id} ${at}`);
      return parent.setContainer(at, child);
    }
    const key = `mergeable ${kind}`;
    return parent[`ensureMergeable${kind}`](key);
  }
  if (!isList(parent)) return undefined;
  return parent.insertContainer(next(parent.length + 1), child);
}

/** One edit of a random container, which it returns. `ours` says who makes it. */
function edit(doc: LoroDoc, next: Next, ours: boolean, onlyRoots = false): Container {
  const roots = ["map", "list", "movable"].map((name) => `cid:root-${name}:`);
  const all = places(doc).filter(
    ({ id }) => !onlyRoots || roots.some((root) => id.startsWith(root)),
  );
  const recent = all.length - 1 - next(Math.min(all.length, 8));
  const target = all[next(3) > 0 ? recent : next(all.length)]!;
  if (next(4) === 0) {
    const child = put(target, next);
    if (child !== undefined) {
      write(child, next, ours);
      return target;
    }
  }
  write(target, next, ours);
  return target;
}

function write(target: Container, next: Next, ours: boolean): void {
  if (is(target, "Counter")) {
    target.increment(1 + next(9));
  } else if (is(target, "Text")) {
    const letters = ours ? OUR_LETTERS : PEER_LETTERS;
    const text = target.toString();
    const deletable = text
      .split("")
      .flatMap((char, index) => (letters.includes(char) ? [index] : []));
    if (deletable.length > 0 && next(3) === 0) {
      target.delete(deletable[next(deletable.length)]!, 1);
    } else {
      const inserted = letters[next(8)]! + (ours ? PEER_LETTERS : OUR_LETTERS)[next(8)]!;
      target.insert(next(text.length + 1), inserted);
    }
  } else if (is(target, "Map")) {
    const key = `k${next(3)}`;
    const old = target.get(key);
    if (next(3) > 0 || (key === "k2") === ours) {
      if (ours && old === undefined) added.add(`${target.id} ${key}`);
      target.set(key, fresh(ours));
    } else if (old !== undefined && isOurs(old) === ours) {
      if (!added.has(`${target.id} ${key}`)) target.delete(key);
    }
  } else if (is(target, "Tree")) {
    const nodes = target.getNodes({ withDeleted: false });
    const node = nodes[next(Math.max(nodes.length, 1))];
    const action = next(5);
    if (node === undefined || action === 0) {
      target.createNode(node?.id).data.set("title", fresh(next(2) === 0));
    } else if (action === 1) {
      // Below a node that we may delete, a peer's deletion has nothing to do.
      if (isOurs(node.data.get("title")) === ours) target.delete(node.id);
    } else if (action === 2 && ours && isOurs(node.data.get("title"))) {
      const parent = nodes[next(nodes.length)]!;
      let above: typeof node | undefined = parent;
      while (above !== undefined && above.id !== node.id) above = above.parent();
      const safe = parent.id === node.id || isOurs(parent.data.get("title"));
      if (above === undefined && safe) target.move(node.id, parent.id);
    } else node.data.set(`k${next(3)}`, fresh(ours));
  } else {
    const list = target as LoroList;
    const deletable = list
      .toArray()
      .flatMap((value, index) => (isOurs(value) === ours ? [index] : []));
    const action = next(6);
    if (deletable.length > 0 && action < 2) {
      list.delete(deletable[next(deletable.length)]!, 1);
    } else if (list.length > 0 && action > 3 && is(list, "MovableList")) {
      const index = next(list.length);
      if (action === 4) {
        if (!ours || isOurs(list.get(index))) list.move(index, next(list.length));
      }
      // Only plain values: who may delete an item goes by its value.
      else if (isOurs(list.get(index)) === ours && typeof list.get(index) === "string") {
        list.set(index, fresh(ours));
      }
    } else list.insert(next(list.length + 1), fresh(next(2) === 0));
  }
}

/** The content of `doc` without the order of items, or ids of nodes. */
function content(doc: LoroDoc): string {
  const sorted = (values: readonly unknown[]): unknown[] =>
    values
      .map((value) => [JSON.stringify(value), value] as const)
      .sort(([left], [right]) => (left < right ? -1 : 1))
      .map(([, value]) => value);
  const strip = (value: unknown): unknown => {
    if (is(value, "Text")) return value.toString().split("").sort().join("");
    if (is(value, "Counter")) return value.value;
    if (is(value, "Tree")) {
      const nodes = (all: ReturnType<LoroTree["roots"]> | undefined): unknown[] =>
        sorted(
          (all ?? []).map((node) => ({
            ...(strip(node.data) as object),
            "<": nodes(node.children()),
          })),
        );
      return nodes(value.roots());
    }
    if (is(value, "Map")) {
      const keys = value.keys().sort();
      return Object.fromEntries(keys.map((key) => [key, strip(value.get(key))]));
    }
    return isList(value) ? sorted(value.toArray().map(strip)) : value;
  };
  return JSON.stringify([
    strip(doc.getMap("map")),
    strip(doc.getList("list")),
    strip(doc.getMovableList("movable")),
    strip(doc.getTree("tree")),
  ]).replaceAll('"', "");
}

/** Sets the key `k3` of some map to something new, or back to `before`. */
function flip(doc: LoroDoc, next: Next, before: Map<string, unknown>): void {
  const maps = places(doc).filter((place): place is LoroMap => is(place, "Map"));
  // Usually the same few maps, so that a step changes one of them several times.
  const map = maps[next(Math.min(maps.length, 2))]!;
  const old = map.get("k3");
  if (!before.has(map.id)) before.set(map.id, old);
  const start = before.get(map.id);
  const action = next(6);
  if (action < 3 && old !== start && typeof start !== "object") {
    if (start === undefined) map.delete("k3");
    else map.set("k3", start as string);
  } else if (action === 3 && old !== undefined) map.delete("k3");
  else if (action === 4) write(map.setContainer("k3", new engine.LoroMap()), next, true);
  else map.set("k3", fresh(true));
}

function send(from: LoroDoc, to: LoroDoc): void {
  to.import(from.export({ mode: "update", from: to.version() }));
}

type Mode = "snapshot" | "update" | "shallow-snapshot";

interface Outcome {
  /** What the document showed after each `undo()` that changed something. */
  readonly shown: string[];
  /** Whether a peer wrote to a container that we had deleted when we heard of it. */
  readonly peerWroteToDeleted: boolean;
}

/**
 * Runs a seed without the edits in `drop`. `onlyRoots` keeps the peers out of child
 * containers. `check` is off for the reference: it only tells what `undo()` shows.
 */
function run(
  seed: number,
  mode: Mode,
  drop: ReadonlySet<number>,
  { onlyRoots = false, check = true } = {},
): Outcome {
  const next = generator(seed);
  let edits = 0;
  /** Dropping an edit leaves the other random numbers as they are. */
  const maybe = (make: (next: Next) => void): void => {
    const index = edits;
    edits += 1;
    if (!drop.has(index)) make(generator(seed * 1009 + index));
  };
  serial = 0;
  const source = makeDoc(3);
  for (let count = 6 + next(12); count > 0; count -= 1) {
    maybe((random) => edit(source, random, random(2) === 0));
    source.commit();
  }
  const bytes = source.export(
    mode === "shallow-snapshot" ? { mode, frontiers: source.frontiers() } : { mode },
  );
  const open = (peer: number, load: Uint8Array): LoroDoc => {
    const doc = makeDoc(peer);
    doc.import(load);
    return doc;
  };
  const [ours, one, two] = [open(5, bytes), open(1 + next(2) * 8, bytes), open(7, bytes)];
  /** Makes the imports within a step. The others never hear from it directly. */
  const aside = open(11, bytes);
  /** Apart from `next`, which says what the rest of the seed does. */
  const split = generator(seed * 31 + 7);
  let peerWroteToDeleted = false;
  let unheard: {
    readonly id: string;
    readonly peer: `${number}`;
    readonly at: number;
  }[] = [];
  const hear = (from: LoroDoc): void => {
    send(from, ours);
    const version = ours.version().toJSON();
    const isUnheard = ({ peer, at }: (typeof unheard)[number]): boolean =>
      (version.get(peer) ?? 0) <= at;
    const visible = new Set<string>(places(ours).map(({ id }) => id));
    peerWroteToDeleted ||= unheard.some((it) => !isUnheard(it) && !visible.has(it.id));
    unheard = unheard.filter(isUnheard);
  };
  const undo = new engine.UndoManager(ours, { mergeInterval: 0 });
  /** Our document after each step. */
  const kept = [ours.export({ mode: "update", from: source.version() })];
  for (let count = 3 + next(7); count > 0; count -= 1) {
    for (const peer of [one, two]) {
      for (let left = next(3); left > 0; left -= 1) {
        maybe((random) => {
          const at = peer.version().toJSON().get(peer.peerIdStr) ?? 0;
          const { id } = edit(peer, random, false, onlyRoots);
          unheard.push({ id, peer: peer.peerIdStr, at });
        });
      }
      peer.commit();
    }
    if (next(3) === 0) send(one, two);
    if (next(3) === 0) send(two, one);
    if (next(3) === 0) hear(next(2) === 0 ? one : two);
    added.clear();
    const grouped = next(3) === 0;
    if (grouped) undo.groupStart();
    const before = new Map<string, unknown>();
    for (let left = 1 + next(4); left > 0; left -= 1) {
      maybe((random) => edit(ours, random, true));
      if (!grouped) continue;
      ours.commit();
      if (split(2) === 0) continue;
      for (let flips = 1 + split(3); flips > 0; flips -= 1) {
        flip(ours, split, before);
        ours.commit();
      }
      aside.getText("aside").insert(0, "x");
      aside.commit();
      send(aside, ours);
    }
    // Every other step ends by deleting something that holds containers.
    const deletes = next(2) === 0;
    maybe((random) => {
      if (!deletes) return;
      const slots = places(ours).flatMap((container) => {
        const isHeld = (value: unknown): boolean =>
          typeof value === "object" && value !== null;
        if (is(container, "Map")) {
          const keys = container.keys().filter((key) => isHeld(container.get(key)));
          return keys
            .filter((key) => key !== "k2" && !added.has(`${container.id} ${key}`))
            .map((key) => (): void => container.delete(key));
        }
        if (!isList(container)) return [];
        return container
          .toArray()
          .flatMap((value, index) =>
            isHeld(value) ? [(): void => container.delete(index, 1)] : [],
          );
      });
      slots[random(Math.max(slots.length, 1))]?.();
    });
    ours.commit();
    if (grouped) undo.groupEnd();
    kept.push(ours.export({ mode: "update", from: source.version() }));
  }
  send(one, two);
  send(two, one);
  hear(one);
  const theirs = one.export({ mode: "update", from: source.version() });
  const expected = kept.map((load) => {
    const doc = open(9, bytes);
    doc.import(load);
    doc.import(theirs);
    return content(doc);
  });
  expect(expected[0]).toBe(content(one));

  if (!check) {
    const shown = [content(ours)];
    while (undo.canUndo()) {
      undo.undo();
      const now = content(ours);
      if (now !== shown.at(-1)) shown.push(now);
    }
    return { shown, peerWroteToDeleted };
  }

  const go = (kind: "undo" | "redo"): void => {
    const step = kind === "undo" ? -1 : 1;
    const last = kind === "undo" ? 0 : kept.length - 1;
    let at = last === 0 ? kept.length - 1 : 0;
    while (kind === "undo" ? undo.canUndo() : undo.canRedo()) {
      undo[kind]();
      const shown = content(ours);
      const from = at;
      // A call can pass over steps that a peer left without an effect.
      while (at !== last && expected[at] !== shown) at += step;
      if (expected[at] !== shown) {
        const wanted = expected[from === last ? last : from + step];
        throw new Error(`${kind} from ${from}: ${shown}\nis not ${wanted}`);
      }
    }
    if (content(ours) !== expected[last]) {
      throw new Error(`all ${kind}: ${content(ours)}\nis not ${expected[last]}`);
    }
  };
  for (const kind of ["undo", "redo", "undo"] as const) go(kind);

  send(ours, one);
  const replica = open(9, ours.export({ mode: "snapshot" }));
  for (const doc of [one, replica]) expect(content(doc)).toEqual(content(ours));
  return { shown: [], peerWroteToDeleted };
}

/** The error of a seed, if it has one, with as few edits as still fail. */
function failure(seed: number, mode: Mode): string | undefined {
  const attempt = (drop: ReadonlySet<number>): string | undefined => {
    try {
      run(seed, mode, drop);
      return undefined;
    } catch (error) {
      return String(error);
    }
  };
  const drop = new Set<number>();
  let shown = attempt(drop);
  if (shown === undefined) return undefined;
  for (let edit = 0; edit < 120; edit += 1) {
    drop.add(edit);
    const smaller = attempt(drop);
    if (smaller === undefined) drop.delete(edit);
    else shown = smaller;
  }
  return `seed ${seed} without [${[...drop].join()}]: ${shown}`;
}

const [firstSeed, seedCount] = (process.env["FUZZ_UNDO_SEEDS"] ?? "").split(",");

describe("random undo keeps what peers write to what we delete", () => {
  test.each(["snapshot", "update", "shallow-snapshot"] as const)(
    "from %s",
    { timeout: 60_000 },
    (mode) => {
      const seeds = firstSeed
        ? Array.from({ length: Number(seedCount ?? 1) }, (_, i) => Number(firstSeed) + i)
        : [...Array(SEEDS).keys(), ...PINNED];
      const failures: string[] = [];
      for (const seed of seeds) {
        const found = failure(seed, mode);
        if (found !== undefined) failures.push(found);
      }
      expect(failures).toEqual([]);
    },
  );
});

/**
 * What a peer wrote to a container that we had deleted is the one thing that
 * `loro.js` shows after an undo and `loro-crdt` does not, on purpose. A seed in which
 * that happens has no answer in `loro-crdt`. Every other seed must agree step by step,
 * except for the listed ones. All that do not are checked as above instead.
 */
const rust = loadRustReference();
describe.skipIf(rust === undefined)("random undo compared with loro-crdt", () => {
  /** Undo in Rust 1.21.4 leaves containers of ours empty (32, 61, 88) or throws (39, 101). */
  const RUST_FAILS = [32, 39, 61, 88, 101];

  test("agrees unless a peer wrote to what we deleted", { timeout: 60_000 }, () => {
    const failures: string[] = [];
    let compared = 0;
    const seeds = firstSeed
      ? Array.from({ length: Number(seedCount ?? 1) }, (_, i) => Number(firstSeed) + i)
      : Array.from({ length: 110 }, (_, i) => i);
    for (const seed of seeds) {
      const options = { onlyRoots: true, check: false };
      const ours = run(seed, "update", new Set(), options);
      if (ours.peerWroteToDeleted || RUST_FAILS.includes(seed)) {
        run(seed, "update", new Set(), { onlyRoots: true });
        continue;
      }
      compared += 1;
      try {
        engine = rust as Engine;
        const theirs = run(seed, "update", new Set(), options);
        const at = ours.shown.findIndex((shown, index) => shown !== theirs.shown[index]);
        if (at >= 0 || ours.shown.length !== theirs.shown.length) {
          failures.push(`seed ${seed}: ${ours.shown[at]}\nin Rust ${theirs.shown[at]}`);
        }
      } catch (error) {
        failures.push(`seed ${seed}: Rust throws ${String(error)}`);
      } finally {
        engine = js;
      }
    }
    expect(failures).toEqual([]);
    expect(compared).toBeGreaterThan(seeds.length / 2);
  });
});
