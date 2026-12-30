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
} from "../src/index";
import { makeDoc } from "./support/test-utils";

/**
 * A peer writes to a child container before it hears that we deleted the child.
 * Undoing the deletion must show what the peer wrote. `loro-crdt` up to 1.21.4
 * drops it, so these cases run on `loro.js` only: see "Expected differences from
 * Rust" in `context/loro-js-undo.md`.
 *
 * The peer never sees our writes before the first sync, so its document says what
 * must remain once we have undone everything.
 */
const CHILDREN = {
  Counter: LoroCounter,
  List: LoroList,
  Map: LoroMap,
  MovableList: LoroMovableList,
  Text: LoroText,
  Tree: LoroTree,
} as const;
type Kind = keyof typeof CHILDREN;
const KINDS = Object.keys(CHILDREN) as Kind[];
const HOSTS = [
  "Map",
  "List",
  "MovableList",
  "mergeable",
  "node data",
  "Map in List",
  "List in Map",
  "MovableList in Map",
  "Tree in MovableList",
] as const;
type Host = (typeof HOSTS)[number];
const LOADS = ["snapshot", "update", "shallow-snapshot"] as const;

function newChild(kind: Kind): Container {
  return new (CHILDREN[kind] as new () => Container)();
}

/** Where `host` keeps its child, and how the child or what holds it goes away. */
function slot(doc: LoroDoc, host: Host) {
  const [map, list, movable] = [
    doc.getMap("map"),
    doc.getList("list"),
    doc.getMovableList("movable"),
  ];
  const tree = doc.getTree("tree");
  const lists = { List: list, MovableList: movable };
  switch (host) {
    case "Map":
      return {
        put: (child: Container) => map.setContainer("child", child),
        get: () => map.get("child") as Container,
        remove: () => map.delete("child"),
      };
    case "mergeable":
      return {
        put: (child: Container) => map[`ensureMergeable${child.kind() as Kind}`]("child"),
        get: () => map.get("child") as Container,
        remove: () => map.delete("child"),
      };
    case "node data":
      return {
        put: (child: Container) => tree.createNode().data.setContainer("child", child),
        get: () => tree.roots()[0]!.data.get("child") as Container,
        remove: () => tree.delete(tree.roots()[0]!.id),
      };
    case "Map in List":
      return {
        put: (child: Container) =>
          list.insertContainer(0, new LoroMap()).setContainer("child", child),
        get: () => (list.get(0) as LoroMap).get("child") as Container,
        remove: () => list.delete(0, 1),
      };
    case "Tree in MovableList":
      return {
        put: (child: Container) =>
          movable
            .insertContainer(0, new LoroTree())
            .createNode()
            .data.setContainer("child", child),
        get: () =>
          (movable.get(0) as LoroTree).roots()[0]!.data.get("child") as Container,
        remove: () => movable.delete(0, 1),
      };
    case "List in Map":
    case "MovableList in Map": {
      const inner = host === "List in Map" ? LoroList : LoroMovableList;
      return {
        put: (child: Container) =>
          map.setContainer("list", new inner()).insertContainer(0, child),
        get: () => (map.get("list") as LoroList).get(0) as Container,
        remove: () => map.delete("list"),
      };
    }
    default:
      return {
        put: (child: Container) => lists[host].insertContainer(0, child),
        get: () => lists[host].get(0) as Container,
        remove: () => lists[host].delete(0, 1),
      };
  }
}

function fill(child: Container): void {
  if (child instanceof LoroCounter) child.increment(5);
  else if (child instanceof LoroText) child.insert(0, "milk");
  else if (child instanceof LoroTree) {
    const first = child.createNode();
    first.data.set("title", "first");
    first.createNode().data.set("title", "below");
    child.createNode().data.set("title", "second");
  } else if (child instanceof LoroMap) {
    child.set("ours", 1);
    child.set("both", 1);
    child.set("theirs", 1);
  } else for (const value of ["a", "b", "c", "d"]) (child as LoroList).push(value);
}

/** What the peer writes: something new, and changes to what was there. */
function peerEdit(child: Container): void {
  if (child instanceof LoroCounter) child.increment(10);
  else if (child instanceof LoroText) {
    child.insert(child.length, ", eggs");
    child.mark({ start: 1, end: child.length }, "bold", true);
    child.delete(3, 1);
  } else if (child instanceof LoroTree) {
    const [first, second] = child.roots();
    second!.createNode().data.set("title", "peer");
    second!.data.setContainer("text", new LoroText()).insert(0, "peer");
    const below = first!.children()?.[0];
    if (below !== undefined) child.delete(below.id);
  } else if (child instanceof LoroMap) {
    child.setContainer("peer", new LoroList()).push("new");
    child.delete("theirs");
    child.set("both", 2);
  } else if (child instanceof LoroMovableList) {
    child.push("peer");
    child.set(1, "B");
    child.move(3, 0);
  } else {
    (child as LoroList).push("peer");
    (child as LoroList).delete(1, 1);
  }
}

/** Our writes, which an undo takes back. */
function ownEdit(child: Container): void {
  if (child instanceof LoroCounter) child.increment(2);
  else if (child instanceof LoroText) {
    child.insert(0, "our ");
    child.mark({ start: 0, end: 5 }, "italic", true);
    child.delete(1, 1);
  } else if (child instanceof LoroTree) {
    const [first, second] = child.roots();
    second!.data.set("ours", true);
    child.move(first!.id, second!.id);
    child.createNode().data.set("title", "ours");
  } else if (child instanceof LoroMap) {
    child.delete("ours");
    child.set("both", 3);
    child.setContainer("mine", new LoroText()).insert(0, "ours");
  } else if (child instanceof LoroMovableList) {
    child.insert(1, "ours");
    child.set(0, "A");
    child.move(4, 1);
    child.delete(3, 1);
  } else {
    (child as LoroList).insert(1, "ours");
    (child as LoroList).delete(0, 1);
  }
}

function deltas(child: Container): unknown {
  return child instanceof LoroText ? child.toDelta() : undefined;
}

/** The value of `doc` without ids of tree nodes, which a copy changes. */
function content(doc: LoroDoc): unknown {
  const strip = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(strip);
    if (typeof value !== "object" || value === null) return value;
    if ("meta" in value && "children" in value) {
      return { meta: strip(value.meta), children: strip(value.children) };
    }
    return Object.fromEntries(
      Object.entries(value)
        .sort(([left], [right]) => (left < right ? -1 : 1))
        .map(([key, inner]) => [key, strip(inner)]),
    );
  };
  const { map, list, movable, tree } = doc.toJSON() as Record<string, unknown>;
  return strip({
    map: map ?? {},
    list: list ?? [],
    movable: movable ?? [],
    tree: tree ?? [],
  });
}

function send(from: LoroDoc, to: LoroDoc): void {
  to.import(from.export({ mode: "update", from: to.version() }));
}

function sync(...docs: LoroDoc[]): void {
  for (const from of [...docs, ...docs]) {
    for (const to of docs) if (from !== to) send(from, to);
  }
  for (const doc of docs) expect(content(doc)).toEqual(content(docs[0]!));
}

/** Every peer loads the document that `write` makes. */
function load(mode: (typeof LOADS)[number], write: (doc: LoroDoc) => void) {
  const source = makeDoc(3);
  write(source);
  source.commit();
  const bytes = source.export(
    mode === "shallow-snapshot" ? { mode, frontiers: source.frontiers() } : { mode },
  );
  return [1, 2, 4].map((peer) => {
    const doc = makeDoc(peer);
    doc.import(bytes);
    return doc;
  }) as [LoroDoc, LoroDoc, LoroDoc];
}

const track = (doc: LoroDoc) => new UndoManager(doc, { mergeInterval: 0 });

describe.each(LOADS)("undo keeps what a peer wrote to a deleted child, %s", (mode) => {
  const docsWith = (host: Host, kind: Kind) =>
    load(mode, (doc) => fill(slot(doc, host).put(newChild(kind)) as Container));

  describe.each(HOSTS)("child of %s", (host) => {
    test.each(KINDS)("%s", (kind) => {
      const [a, b, late] = docsWith(host, kind);
      const undo = track(a);
      peerEdit(slot(b, host).get());
      b.commit();
      slot(a, host).remove();
      a.commit();
      const deleted = content(a);
      const [expected, styled] = [content(b), deltas(slot(b, host).get())];
      sync(a, b);
      expect(content(a)).toEqual(deleted);
      for (let round = 0; round < 3; round += 1) {
        expect(undo.undo()).toBe(true);
        expect(content(a)).toEqual(expected);
        expect(deltas(slot(a, host).get())).toEqual(styled);
        expect(undo.redo()).toBe(true);
        expect(content(a)).toEqual(deleted);
      }
      undo.undo();
      sync(a, b, late);
      expect(content(late)).toEqual(expected);

      // The peer writes to the copy while we delete that again.
      peerEdit(slot(b, host).get());
      b.commit();
      const more = content(b);
      undo.redo();
      sync(a, b);
      expect(content(a)).toEqual(deleted);
      expect(undo.undo()).toBe(true);
      expect(content(a)).toEqual(more);
      sync(a, b, late);
    });

    test.each(KINDS)("%s that the same step edited", (kind) => {
      for (const grouped of [false, true]) {
        const [a, b, late] = docsWith(host, kind);
        const undo = track(a);
        a.getMap("earlier").set("step", 1);
        a.commit();
        peerEdit(slot(b, host).get());
        b.commit();
        if (grouped) undo.groupStart();
        ownEdit(slot(a, host).get());
        if (grouped) a.commit();
        slot(a, host).remove();
        a.commit();
        if (grouped) undo.groupEnd();
        const deleted = content(a);
        const [expected, styled] = [content(b), deltas(slot(b, host).get())];
        sync(a, b);
        for (let round = 0; round < 2; round += 1) {
          expect(undo.undo()).toBe(true);
          expect(content(a)).toEqual(expected);
          expect(deltas(slot(a, host).get())).toEqual(styled);
          expect(undo.redo()).toBe(true);
          expect(content(a)).toEqual(deleted);
        }
        undo.undo();
        expect(undo.undo()).toBe(true);
        expect(content(a)).toEqual(expected);
        sync(a, b, late);
      }
    });

    test.each(KINDS)("%s that an earlier step edited", (kind) => {
      const [a, b, merged] = docsWith(host, kind);
      const undo = track(a);
      peerEdit(slot(b, host).get());
      b.commit();
      ownEdit(slot(a, host).get());
      a.commit();
      send(a, merged);
      slot(a, host).remove();
      a.commit();
      const deleted = content(a);
      const [expected, styled] = [content(b), deltas(slot(b, host).get())];
      send(b, merged);
      const both = content(merged);
      sync(a, b);
      for (let round = 0; round < 2; round += 1) {
        expect(undo.undo()).toBe(true);
        expect(content(a)).toEqual(both);
        expect(undo.undo()).toBe(true);
        expect(content(a)).toEqual(expected);
        expect(deltas(slot(a, host).get())).toEqual(styled);
        expect(undo.redo()).toBe(true);
        expect(content(a)).toEqual(both);
        expect(undo.redo()).toBe(true);
        expect(content(a)).toEqual(deleted);
      }
      undo.undo();
      undo.undo();
      sync(a, b, merged);
      expect(content(merged)).toEqual(expected);
    });

    test.each(KINDS)("%s that two peers edited, one while we were detached", (kind) => {
      const [a, b, c] = docsWith(host, kind);
      const undo = track(a);
      peerEdit(slot(b, host).get());
      b.commit();
      if (kind !== "Tree") peerEdit(slot(c, host).get());
      c.commit();
      ownEdit(slot(a, host).get());
      slot(a, host).remove();
      a.commit();
      const merged = makeDoc(8);
      for (const doc of [b, c]) merged.import(doc.export({ mode: "snapshot" }));
      const expected = content(merged);
      send(b, a);
      a.detach();
      send(c, a);
      a.attach();
      expect(undo.undo()).toBe(true);
      expect(content(a)).toEqual(expected);
      sync(a, b, c);
    });
  });

  // Both undo before they hear of the other's deletion. A key ends with one of the
  // two copies; a list keeps both, as it does when both restore a plain value.
  test.each(KINDS)("two peers undo their own deletion of the same %s", (kind) => {
    for (const host of ["Map", "List", "MovableList"] as const) {
      const [a, b, c] = docsWith(host, kind);
      const managers = [track(a), track(b)];
      peerEdit(slot(c, host).get());
      c.commit();
      const expected = content(c) as Record<string, unknown>;
      for (const doc of [a, b]) {
        slot(doc, host).remove();
        doc.commit();
        send(c, doc);
      }
      for (const undo of managers) expect(undo.undo()).toBe(true);
      sync(a, b, c);
      const name = { Map: "map", List: "list", MovableList: "movable" }[host];
      const shown = expected[name];
      expect(content(a)).toEqual({
        ...expected,
        [name]: Array.isArray(shown) ? [...shown, ...shown] : shown,
      });
    }
  });
});

describe("undo takes back our own writes in hidden containers and copies", () => {
  const edit = (map: LoroMap, kind: Kind, word: string): void => {
    const child = map[`ensureMergeable${kind}`]("child");
    if (child instanceof LoroText) child.insert(0, word);
    else if (child instanceof LoroCounter) child.increment(word.length);
    else if (child instanceof LoroTree) child.createNode().data.set("word", word);
    else if (child instanceof LoroMap) child.set(word, 1);
    else child.insert(0, word);
  };

  // Only the edits of the step tell what to take back: the child held nothing.
  test.each(KINDS)("in a %s that was empty before the step", (kind) => {
    for (const host of ["Map", "List", "MovableList"] as const) {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const parent = {
        Map: a.getMap("map"),
        List: a.getList("list"),
        MovableList: a.getMovableList("movable"),
      }[host];
      const child =
        parent instanceof LoroMap
          ? parent.setContainer("child", newChild(kind))
          : parent.insertContainer(0, newChild(kind));
      a.commit();
      send(a, b);
      const before = content(a);
      const undo = track(a);
      fill(child);
      if (parent instanceof LoroMap) parent.delete("child");
      else parent.delete(0, 1);
      a.commit();
      expect(undo.undo()).toBe(true);
      expect(content(a)).toEqual(before);
      sync(a, b);
    }
  });

  test.each(KINDS)("in a mergeable %s that the step shows and hides", (kind) => {
    for (const grouped of [false, true]) {
      const a = makeDoc(1);
      const b = makeDoc(2);
      const undo = track(a);
      const map = a.getMap("map");
      if (grouped) undo.groupStart();
      edit(map, kind, "ours");
      if (grouped) a.commit();
      map.delete("child");
      a.commit();
      if (grouped) undo.groupEnd();
      edit(b.getMap("map"), kind, "peer's");
      b.commit();
      const expected = content(b);
      send(b, a);
      undo.undo();
      expect(content(a)).toEqual(expected);
      sync(a, b);
    }
  });

  // The redo makes a copy of the map. The next one edits a child the copy lacks.
  test.each(KINDS)("and a redo puts them into the copy of the map with a %s", (kind) => {
    for (const host of ["Map", "List"] as const) {
      const a = makeDoc(1);
      const undo = track(a);
      const map =
        host === "Map"
          ? a.getMap("map").setContainer("map", new LoroMap())
          : a.getList("list").insertContainer(0, new LoroMap());
      map.set("key", 1);
      a.commit();
      edit(map, kind, "first");
      map.delete("child");
      a.commit();
      edit(map, kind, "second");
      a.commit();
      const last = content(a);
      for (let round = 0; round < 2; round += 1) {
        while (undo.canUndo()) undo.undo();
        while (undo.canRedo()) undo.redo();
        expect(content(a)).toEqual(last);
      }
    }
  });

  test.each(LOADS)(
    "a mergeable child hidden in the map that is copied, from %s",
    (mode) => {
      for (const kind of KINDS) {
        const [a] = load(mode, (doc) =>
          edit(
            doc.getMovableList("movable").insertContainer(0, new LoroMap()),
            kind,
            "old",
          ),
        );
        const before = content(a!);
        const undo = track(a!);
        (a!.getMovableList("movable").get(0) as LoroMap).delete("child");
        a!.commit();
        a!.getMovableList("movable").delete(0, 1);
        a!.commit();
        undo.undo();
        undo.undo();
        expect(content(a!)).toEqual(before);
      }
    },
  );

  test("a key of a copy goes to the peer's write that ours won over", () => {
    for (const mergeable of [false, true]) {
      const a = makeDoc(2);
      const b = makeDoc(1);
      const inner = a.getMap("map").setContainer("map", new LoroMap());
      inner.set("key", 1);
      a.commit();
      send(a, b);
      const undo = track(a);
      const theirs = b.getMap("map").get("map") as LoroMap;
      if (mergeable) edit(theirs, "MovableList", "peer's");
      else theirs.set("child", "peer's");
      b.commit();
      inner.set("child", "ours");
      a.commit();
      inner.delete("child");
      a.commit();
      a.getMap("map").delete("map");
      a.commit();
      const expected = content(b);
      send(b, a);
      while (undo.canUndo()) undo.undo();
      expect(content(a)).toEqual(expected);
      sync(a, b);
    }
  });

  test("a value that we set before deleting an item that a peer moved", () => {
    const a = makeDoc(1);
    const b = makeDoc(2);
    for (const item of ["one", "two"]) a.getMovableList("movable").push(item);
    a.commit();
    send(a, b);
    const undo = track(a);
    a.getMovableList("movable").set(1, "ours");
    a.getMovableList("movable").delete(1, 1);
    a.commit();
    b.getMovableList("movable").move(1, 0);
    b.commit();
    send(b, a);
    expect(undo.undo()).toBe(true);
    expect(a.getMovableList("movable").toArray()).toEqual(["two", "one"]);
    sync(a, b);
  });

  test("a node that was created below one that the same step deletes", () => {
    const a = makeDoc(1);
    const undo = track(a);
    const tree = a.getMovableList("movable").insertContainer(0, new LoroTree());
    const node = tree.createNode();
    node.data.set("name", "kept");
    a.commit();
    const before = content(a);
    node.createNode().data.set("name", "below");
    tree.delete(node.id);
    a.commit();
    a.getMovableList("movable").delete(0, 1);
    a.commit();
    undo.undo();
    undo.undo();
    expect(content(a)).toEqual(before);
  });
});
