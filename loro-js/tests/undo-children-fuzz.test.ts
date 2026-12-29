import { describe, expect, test } from "vitest";
import {
  LoroCounter,
  LoroDoc,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
  UndoManager,
  type Container,
  type ContainerType,
} from "../src/index";
import { makeDoc } from "./support/test-utils";

/**
 * Random undo and redo over child containers in every kind of parent. It needs
 * no reference runtime:
 *
 * - `undo()` and `redo()` never throw.
 * - Op ids are unique, and a tree node's id is the id of the op that creates it.
 * - Peers that exchange everything, or load it, show the same document.
 * - Without a peer, each undo or redo leads to a state the document had before.
 * - `revertTo()`, and applying a diff, lead to the content of the target version.
 * - Leaving the version and coming back changes no content. If nothing else was
 *   shown in between, it leaves the stacks alone too.
 *
 * `FUZZ_UNDO_SEEDS=<from>,<count>` runs other seeds than the pinned ones.
 */
const HOSTS = ["MovableList", "List", "Map", "node data", "mergeable", "any"] as const;
type Host = (typeof HOSTS)[number];
type Random = [number, number, number, number, number];
type Step =
  | { kind: "edit"; edits: Random[]; as: "one commit" | "one group" | "own steps" }
  | { kind: "peer"; edits: Random[] }
  | { kind: "sync" | "undo" | "redo" }
  /** Goes to the version after an earlier step; `to` picks the step. */
  | { kind: "revert" | "apply" | "visit"; to: number }
  | { kind: "detach" };

const SMALL_SEEDS = 16;
/** Seeds that failed while this suite was written. */
const PINNED: Partial<Record<Host, number[]>> = {
  MovableList: [13, 28, 89, 147, 220, 323],
  Map: [100, 118, 197, 258, 323, 586],
  List: [323, 561],
  mergeable: [36, 79, 150, 241, 341, 567, 1000005, 1020108, 1030120, 1040011],
  "node data": [5, 36, 1000130, 1020007, 1040021],
  any: [84, 153, 403, 1020023],
};

function generator(seed: number): (limit: number) => number {
  let state = (seed * 2_654_435_761) >>> 0;
  return (limit) => {
    state = (state + 0x6d2b79f5) | 0;
    let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
    mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
    return ((mixed ^ (mixed >>> 14)) >>> 0) % limit;
  };
}

function script(
  seed: number,
  withPeer: boolean,
  travels: boolean,
): { base: Random[]; steps: Step[] } {
  const next = generator(seed);
  const random = (): Random => [0, 0, 0, 0, 0].map(() => next(1 << 20)) as Random;
  const many = (length: number): Random[] => Array.from({ length }, random);
  const base = many(4 + next(8));
  const steps: Step[] = [];
  for (let left = 6 + next(12); left > 0; left -= 1) {
    const roll = next(100);
    if (roll < 42) {
      const edits = many(1 + next(4));
      // Half of the time the last edit removes something, often a host.
      if (next(2) === 1) edits.at(-1)![0] = 8 + (edits.at(-1)![0] % 2);
      const as = (["one commit", "one group", "own steps"] as const)[next(3)]!;
      steps.push({ kind: "edit", edits, as });
    } else if (withPeer && roll < 58) {
      steps.push({ kind: "peer", edits: many(1 + next(3)) });
    } else if (withPeer && roll < 68) {
      steps.push({ kind: "sync" });
    } else {
      steps.push({ kind: roll < 88 ? "undo" : "redo" });
    }
  }
  for (const kind of ["undo", "undo", "undo", "redo", "undo"] as const) {
    steps.push({ kind });
  }
  if (!travels) return { base, steps };
  const kinds = ["revert", "revert", "revert", "apply", "visit", "detach"] as const;
  const travelled = steps.flatMap((step): Step[] => {
    if (next(3) > 0) return [step];
    const kind = kinds[next(kinds.length)]!;
    return [step, kind === "detach" ? { kind } : { kind, to: next(1 << 20) }];
  });
  return { base, steps: travelled };
}

const CHILDREN = {
  Counter: LoroCounter,
  List: LoroList,
  Map: LoroMap,
  MovableList: LoroMovableList,
  Text: LoroText,
  Tree: LoroTree,
} as const;
/** Trees and movable lists are the likeliest children. */
const CHILD_KINDS: (keyof typeof CHILDREN)[] = [
  "Tree",
  "Tree",
  "Tree",
  "MovableList",
  "MovableList",
  "MovableList",
  "Text",
  "List",
  "Map",
  "Counter",
];
const WORDS = ["a", "bc", "def", "é", "xy"];

interface Place {
  readonly container: Container;
  readonly depth: number;
}

/** Every container that is visible now, in document order. */
function places(doc: LoroDoc, host: Host): Place[] {
  const all: Place[] = [];
  const walk = (value: unknown, depth: number): void => {
    if (typeof value !== "object" || value === null || !("kind" in value)) return;
    const container = value as Container;
    all.push({ container, depth });
    let children: unknown[] = [];
    if (container instanceof LoroTree) {
      children = container.getNodes({ withDeleted: false }).map((node) => node.data);
    } else if (container instanceof LoroMap) {
      children = container
        .keys()
        .sort()
        .map((key) => container.get(key));
    } else if (container instanceof LoroList) {
      children = container.toArray();
    }
    for (const child of children) walk(child, depth + 1);
  };
  const roots: Record<Host, Container[]> = {
    MovableList: [doc.getMovableList("movable")],
    List: [doc.getList("list")],
    Map: [doc.getMap("map")],
    mergeable: [doc.getMap("map")],
    "node data": [doc.getTree("tree")],
    any: [
      doc.getMovableList("movable"),
      doc.getList("list"),
      doc.getMap("map"),
      doc.getTree("tree"),
    ],
  };
  for (const root of roots[host]) walk(root, 0);
  return all;
}

function fill(child: Container, value: number, shape: number): void {
  if (child instanceof LoroTree) {
    const node = child.createNode();
    node.data.set("v", value % 50);
    if (shape % 2 === 1) node.createNode().data.set("v", shape % 50);
    if (shape % 3 === 0) child.createNode(undefined, 0).data.set("w", 1);
  } else if (child instanceof LoroList) {
    child.push(value % 50);
    if (shape % 2 === 1) child.push(shape % 50);
    if (shape % 3 === 0) child.push(7);
  } else if (child instanceof LoroText) {
    child.insert(0, WORDS[value % 5]! + WORDS[shape % 5]!);
  } else if (child instanceof LoroCounter) {
    child.increment(1 + (value % 5));
  } else {
    (child as LoroMap).set("v", value % 50);
  }
}

function attach(
  parent: Container,
  host: Host,
  value: number,
  z: number,
  q: number,
): void {
  const kind = CHILD_KINDS[z % 10]!;
  const Child = CHILDREN[kind] as new () => Container;
  const fresh = new Child();
  let child: Container;
  if (parent instanceof LoroTree) {
    child = parent.createNode().data.setContainer("c", fresh);
  } else if (parent instanceof LoroMap) {
    child =
      host === "mergeable"
        ? parent[`ensureMergeable${kind}`](`g${value % 2}`)
        : parent.setContainer(`k${value % 3}`, fresh);
  } else {
    const list = parent as LoroList;
    child = list.insertContainer(q % (list.length + 1), fresh);
  }
  fill(child, value, q);
}

function edit(doc: LoroDoc, host: Host, [x, y, z, value, q]: Random): void {
  const all = places(doc, host);
  const action = x % 10;
  if (action < 3) {
    const parents = all.filter(
      ({ container, depth }) =>
        depth < 4 && !["Text", "Counter"].includes(container.kind() as ContainerType),
    );
    attach(parents[y % parents.length]!.container, host, value, z, q);
    return;
  }
  // Edits go to the last containers, which are deep; deletions go anywhere.
  const { container } =
    all[action < 8 ? all.length - 1 - (y % Math.min(all.length, 6)) : y % all.length]!;
  if (container instanceof LoroTree) {
    const nodes = container.getNodes({ withDeleted: false });
    const node = nodes[q % nodes.length];
    if (node === undefined || z % 5 === 0) {
      const parent = value % 2 === 1 ? node?.id : undefined;
      container.createNode(parent).data.set("v", value % 50);
    } else if (z % 5 === 1) {
      container.delete(node.id);
    } else if (z % 5 === 2) {
      node.data.set("v", value % 50);
    } else {
      const parent = z % 5 === 3 ? undefined : nodes[value % nodes.length]!;
      let above = parent;
      while (above !== undefined && above.id !== node.id) above = above.parent();
      if (above === undefined) container.move(node.id, parent?.id, 0);
    }
  } else if (container instanceof LoroList) {
    const { length } = container;
    if (length === 0 || z % 6 < 2) container.insert(q % (length + 1), value % 50);
    else if (z % 6 < 4) container.delete(q % length, 1);
    else if (!(container instanceof LoroMovableList)) {
      container.insert(q % (length + 1), value % 50);
    } else if (z % 6 === 4) container.move(q % length, value % length);
    else container.set(q % length, value % 50);
  } else if (container instanceof LoroMap) {
    const keys = container.keys().sort();
    if (keys.length > 0 && z % 3 === 0) container.delete(keys[q % keys.length]!);
    else container.set(`k${q % 3}`, value % 50);
  } else if (container instanceof LoroText) {
    const { length } = container;
    if (length > 0 && z % 3 === 0) container.delete(q % length, 1);
    else if (length > 0 && z % 3 === 1 && value % 2 === 1) {
      container.mark({ start: 0, end: 1 + (q % length) }, "bold", true);
    } else container.insert(q % (length + 1), WORDS[value % 5]!);
  } else {
    (container as LoroCounter).increment(1 + (value % 7));
  }
}

/** The content of `doc`, without the places and ids of nodes that a copy changes. */
function content(doc: LoroDoc): string {
  const strip = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(strip);
    if (typeof value !== "object" || value === null) return value;
    const entries = Object.entries(value);
    const shown =
      "fractional_index" in value
        ? entries.filter(([key]) => key === "meta" || key === "children")
        : entries.sort(([left], [right]) => (left < right ? -1 : 1));
    return Object.fromEntries(shown.map(([key, inner]) => [key, strip(inner)]));
  };
  const roots = Object.entries(strip(doc.toJSON()) as Record<string, object>);
  // A root that nothing is in shows as soon as it is asked for.
  return JSON.stringify(
    roots
      .filter(([, value]) => Object.keys(value).length > 0)
      .sort(([left], [right]) => (left < right ? -1 : 1)),
  );
}

function historyFaults(doc: LoroDoc): string[] {
  const faults: string[] = [];
  const seen = new Set<string>();
  const { changes, peers } = doc.exportJsonUpdates();
  const full = (id: string): string => {
    const [counter, peer] = id.split("@");
    return `${counter}@${peers?.[Number(peer)] ?? peer}`;
  };
  for (const change of changes) {
    for (const op of change.ops) {
      const id = `${op.counter}@${full(change.id).split("@")[1]}`;
      if (seen.has(id)) faults.push(`two ops ${id}`);
      seen.add(id);
      const written = op.content as { type: string; target?: string };
      if (written.type === "create" && full(written.target!) !== id) {
        faults.push(`op ${id} creates ${full(written.target!)}`);
      }
    }
  }
  return faults;
}

function send(from: LoroDoc, to: LoroDoc): void {
  to.import(from.export({ mode: "update", from: to.version() }));
}

function run(
  seed: number,
  host: Host,
  { withPeer, travels }: { withPeer: boolean; travels: boolean },
  mode: "snapshot" | "update",
) {
  const { base, steps } = script(seed, withPeer, travels);
  const source = makeDoc(3);
  for (const random of base) {
    edit(source, host, random);
    source.commit();
  }
  const [a, b] = [makeDoc(1), makeDoc(2)];
  a.import(source.export({ mode }));
  b.import(source.export({ mode }));
  const undo = new UndoManager(a, { mergeInterval: 0 });
  const states = new Set([content(a)]);
  const versions = [{ frontiers: a.frontiers(), shown: content(a) }];
  const commit = (): void => {
    a.commit();
    states.add(content(a));
  };
  for (const [index, step] of steps.entries()) {
    if (step.kind === "edit") {
      if (step.as === "one group") undo.groupStart();
      for (const random of step.edits) {
        edit(a, host, random);
        if (step.as !== "one commit") commit();
      }
      if (step.as === "one commit") commit();
      if (step.as === "one group") undo.groupEnd();
    } else if (step.kind === "peer") {
      for (const random of step.edits) {
        edit(b, host, random);
        b.commit();
      }
    } else if (step.kind === "sync") {
      send(b, a);
      send(a, b);
    } else if (step.kind === "revert" || step.kind === "apply") {
      const { frontiers, shown } = versions[step.to % versions.length]!;
      if (step.kind === "revert") a.revertTo(frontiers);
      // Without `fullState`, the state that a diff has for a mergeable child
      // is added to what the child held when it was hidden.
      else a.applyDiff(a.diff(a.frontiers(), frontiers), { fullState: true });
      commit();
      if (content(a) !== shown) {
        throw new Error(`${step.kind} at step ${index}: ${content(a)} is not ${shown}`);
      }
    } else if (step.kind === "visit" || step.kind === "detach") {
      const before = [content(a), undo.canUndo(), undo.canRedo()];
      if (step.kind === "detach") a.detach();
      else a.checkout(versions[step.to % versions.length]!.frontiers);
      const quiet = step.kind === "detach";
      a.attach();
      const after = [content(a), undo.canUndo(), undo.canRedo()];
      const same = quiet ? before.join() === after.join() : before[0] === after[0];
      if (!same)
        throw new Error(
          `${step.kind} at step ${index}: ${before.join()} to ${after.join()}`,
        );
    } else {
      // A step that changes nothing visible is used up: go on to one that does.
      const before = content(a);
      do {
        undo[step.kind]();
      } while (
        content(a) === before &&
        (step.kind === "undo" ? undo.canUndo() : undo.canRedo())
      );
      if (!withPeer && !states.has(content(a))) {
        throw new Error(`${step.kind} at step ${index} made a new state: ${content(a)}`);
      }
    }
    versions.push({ frontiers: a.frontiers(), shown: content(a) });
  }

  expect(historyFaults(a)).toEqual([]);
  a.import(b.export({ mode: "update" }));
  b.import(a.export({ mode: "update" }));
  expect(content(b)).toBe(content(a));
  for (const load of ["snapshot", "update"] as const) {
    const replica = makeDoc(9);
    replica.import(a.export({ mode: load }));
    expect(content(replica)).toBe(content(a));
  }
}

const [firstSeed, seedCount] = (process.env["FUZZ_UNDO_SEEDS"] ?? "").split(",");

describe.each([
  { withPeer: false, travels: false },
  { withPeer: true, travels: false },
  { withPeer: false, travels: true },
  { withPeer: true, travels: true },
])("random undo of child containers, %o", (shape) => {
  test.each(HOSTS)("in %s", (host) => {
    const seeds = firstSeed
      ? Array.from({ length: Number(seedCount ?? 1) }, (_, i) => Number(firstSeed) + i)
      : [...Array(SMALL_SEEDS).keys(), ...(PINNED[host] ?? [])];
    const failures: string[] = [];
    for (const seed of seeds) {
      for (const mode of ["snapshot", "update"] as const) {
        try {
          run(seed, host, shape, mode);
        } catch (error) {
          failures.push(`seed ${seed}, loaded from ${mode}: ${String(error)}`);
        }
      }
    }
    expect(failures).toEqual([]);
  });
});
