/* eslint-disable no-console */

import { performance } from "node:perf_hooks";

import { decodeImportBlobMeta, LoroDoc, LoroText } from "../dist/index.js";

const positionalArguments = process.argv.slice(2).filter((argument) => argument !== "--");
const sizes = (positionalArguments[0] ?? "1000,2000,4000,8000").split(",").map(Number);

function measure(name, size, callback) {
  globalThis.gc?.();
  const start = performance.now();
  const result = callback();
  const milliseconds = performance.now() - start;
  console.log(JSON.stringify({ name, size, milliseconds, result }));
}

function makeDoc(peer) {
  const doc = new LoroDoc();
  if (peer !== undefined) doc.setPeerId(peer);
  return doc;
}

function makeTextDoc(peer, content) {
  const doc = makeDoc(peer);
  const text = doc.getText("text");
  text.insert(0, content);
  doc.commit();
  return { doc, text };
}

function withSubscribed(doc, run) {
  const unsubscribe = doc.subscribe(() => {});
  try {
    run();
  } finally {
    unsubscribe();
  }
}

function measureCheckoutPair(prefix, size, doc, frontiers, readValue, suffix = "") {
  measure(`${prefix}-retreat${suffix}`, size, () => {
    doc.checkout(frontiers);
    return readValue();
  });
  measure(`${prefix}-restore${suffix}`, size, () => {
    doc.checkoutToLatest();
    return readValue();
  });
}

function measureConcurrentMovableSwitch(
  name,
  size,
  baseDoc,
  leftPeer,
  rightPeer,
  editLeft,
  editRight,
) {
  const left = baseDoc.fork();
  left.setPeerId(leftPeer);
  editLeft(left.getMovableList("movable"));
  left.commit();
  const leftFrontiers = left.frontiers();
  const right = baseDoc.fork();
  right.setPeerId(rightPeer);
  editRight(right.getMovableList("movable"));
  right.commit();
  const rightFrontiers = right.frontiers();
  left.import(right.export({ mode: "update" }));
  const run = (measureName) => {
    left.checkout(leftFrontiers);
    measure(measureName, size, () => {
      left.checkout(rightFrontiers);
      return left.getMovableList("movable").length;
    });
  };
  run(name);
  withSubscribed(left, () => run(`${name}-subscribed`));
}

for (const size of sizes) {
  const iterText = new LoroText();
  iterText._sequence.insertAtPhysical(
    0,
    Array.from({ length: size }, (_, index) => ({
      id: { peer: BigInt((index & 1) + 1), counter: index >>> 1 },
      lamport: index,
      value: "x",
      deleted: false,
      originLeft: undefined,
      originRight: undefined,
    })),
  );
  measure("text-iter-first-run", size, () => {
    let chunks = 0;
    iterText.iter(() => {
      chunks += 1;
      return false;
    });
    return chunks;
  });
  measure("text-to-string", size, () => iterText.toString().length);
  measure("text-slice-middle", size, () => {
    const edge = size >>> 2;
    return iterText.slice(edge, size - edge).length;
  });

  const causalDoc = new LoroDoc();
  const causalSequence = causalDoc.getList("causal")._sequence;
  causalSequence.insertAtPhysical(
    0,
    Array.from({ length: size }, (_, counter) => ({
      id: { peer: 99n, counter },
      deleted: false,
      value: counter,
    })),
  );
  measure("sequence-visible-id-runs-1000", size, () => {
    let checksum = 0;
    for (let index = 0; index < 1_000; index += 1) {
      const runs = causalSequence.visibleIdRuns(0, size);
      checksum += runs.length + runs[0].length;
    }
    return checksum;
  });
  measure("sequence-causal-view-tail-cold", size, () => {
    const view = causalSequence.causalView(new Map([[99n, size - 1]]));
    return view.length;
  });
  const excludedCausalVersion = new Map([[99n, 0]]);
  let excludedCausalView;
  measure("sequence-causal-view-cold", size, () => {
    excludedCausalView = causalSequence.causalView(excludedCausalVersion);
    return excludedCausalView.length;
  });
  measure("sequence-causal-view-repeat-1000", size, () => {
    let checksum = 0;
    for (let index = 0; index < 1_000; index += 1) {
      const view = causalSequence.causalView(new Map([[99n, 0]]));
      if (view !== excludedCausalView) throw new Error("causal view cache missed");
      checksum += view.length;
    }
    return checksum;
  });
  const alternatingCausalVersions = [
    new Map([[99n, Math.floor(size / 3)]]),
    new Map([[99n, Math.floor((size * 2) / 3)]]),
  ];
  const alternatingCausalViews = alternatingCausalVersions.map((version) =>
    causalSequence.causalView(version),
  );
  measure("sequence-causal-view-alternate-1000", size, () => {
    let checksum = 0;
    for (let index = 0; index < 1_000; index += 1) {
      const selected = index & 1;
      const view = causalSequence.causalView(alternatingCausalVersions[selected]);
      if (view !== alternatingCausalViews[selected]) {
        throw new Error("alternating causal view cache missed");
      }
      checksum += view.length;
    }
    return checksum;
  });

  measure("list-middle-insert", size, () => {
    const doc = makeDoc(1);
    const list = doc.getList("list");
    for (let index = 0; index < size; index += 1) {
      list.insert(list.length >>> 1, index);
    }
    return list.length;
  });

  let mapDoc;
  measure("map-reverse-insert", size, () => {
    mapDoc = makeDoc(1);
    const map = mapDoc.getMap("map");
    for (let index = size - 1; index >= 0; index -= 1) {
      map.set(String(index).padStart(8, "0"), index);
    }
    return map.size;
  });
  measure("map-jsonpath-key-lookup-1000", size, () => {
    let checksum = 0;
    const path = `$.map["${String(size - 1).padStart(8, "0")}"]`;
    for (let index = 0; index < 1_000; index += 1) {
      checksum += mapDoc.JSONPath(path)[0];
    }
    return checksum;
  });
  mapDoc = undefined;

  let rootsDoc;
  measure("root-map-create", size, () => {
    rootsDoc = new LoroDoc();
    for (let index = 0; index < size; index += 1) {
      rootsDoc.getMap(`root-${index}`);
    }
    return size;
  });
  measure("root-jsonpath-key-lookup-1000", size, () => {
    let found = 0;
    const path = `$["root-${size - 1}"]`;
    for (let index = 0; index < 1_000; index += 1) {
      if (rootsDoc.JSONPath(path).length === 1) found += 1;
    }
    return found;
  });
  measure("container-unsubscribed-unrelated-commit", size, () => {
    rootsDoc.getMap(`root-${size - 1}`).set("baseline", true);
    rootsDoc.commit();
    return 1;
  });
  const rootSubscriptions = Array.from({ length: size }, (_, index) =>
    rootsDoc.getMap(`root-${index}`).subscribe(() => {}),
  );
  rootsDoc.getMap(`root-${size - 1}`).set("warmup", true);
  rootsDoc.commit();
  measure("container-subscriber-unrelated-commit", size, () => {
    rootsDoc.getMap(`root-${size - 1}`).set("changed", true);
    rootsDoc.commit();
    return 1;
  });
  for (const unsubscribe of rootSubscriptions) unsubscribe();
  rootsDoc = undefined;

  let frontierDoc;
  measure("version-import-independent-peers", size, () => {
    frontierDoc = new LoroDoc();
    frontierDoc.importJsonUpdates({
      schema_version: 1,
      start_version: {},
      peers: null,
      changes: Array.from({ length: size }, (_, index) => {
        const peer = String(index + 1);
        return {
          id: `0@${peer}`,
          timestamp: 0,
          deps: [],
          lamport: 0,
          msg: null,
          ops: [
            {
              container: "cid:root-map:Map",
              counter: 0,
              content: { type: "insert", key: peer, value: index },
            },
          ],
        };
      }),
    });
    return frontierDoc.changeCount();
  });
  measure("version-frontiers-independent-peers", size, () => {
    return frontierDoc.vvToFrontiers(frontierDoc.oplogVersion()).length;
  });
  const frontierSnapshot = frontierDoc.export({ mode: "snapshot" });
  measure("snapshot-metadata-independent-peers", size, () => {
    return decodeImportBlobMeta(frontierSnapshot).partialEndVersionVector.length();
  });
  frontierDoc = undefined;

  let treeDoc;
  measure("tree-root-append", size, () => {
    treeDoc = makeDoc(1);
    const tree = treeDoc.getTree("tree");
    for (let index = 0; index < size; index += 1) tree.createNode();
    return tree.roots().length;
  });
  measure("tree-root-path-lookup-1000", size, () => {
    let found = 0;
    const path = `tree/${size - 1}`;
    for (let index = 0; index < 1_000; index += 1) {
      if (treeDoc.getByPath(path) !== undefined) found += 1;
    }
    return found;
  });
  measure("tree-root-jsonpath-lookup-1000", size, () => {
    let found = 0;
    const path = `$.tree[${size - 1}]`;
    for (let index = 0; index < 1_000; index += 1) {
      if (treeDoc.JSONPath(path).length === 1) found += 1;
    }
    return found;
  });
  measure("tree-root-to-json", size, () => treeDoc.getTree("tree").toJSON().length);
  treeDoc = undefined;

  const { doc: editDoc, text: editText } = makeTextDoc(1, "x".repeat(size));
  const editFrontiers = editDoc.frontiers();
  measure("text-single-edit", size, () => {
    editText.insert(editText.length >>> 1, "y");
    editDoc.commit();
    return editText.length;
  });
  withSubscribed(editDoc, () => {
    measure("text-single-edit-subscribed", size, () => {
      editText.insert(editText.length >>> 1, "z");
      editDoc.commit();
      return editText.length;
    });
  });
  measureCheckoutPair("text-tail", size, editDoc, editFrontiers, () => editText.length);

  const versionedInsertDoc = makeDoc(35);
  const versionedInsertText = versionedInsertDoc.getText("text");
  const beforeFullInsert = versionedInsertDoc.frontiers();
  versionedInsertText.insert(0, "x".repeat(size));
  versionedInsertDoc.commit();
  const measureInsertCheckout = (suffix = "") =>
    measureCheckoutPair(
      "text-full-range-insert",
      size,
      versionedInsertDoc,
      beforeFullInsert,
      () => versionedInsertText.length,
      suffix,
    );
  measureInsertCheckout();
  withSubscribed(versionedInsertDoc, () => measureInsertCheckout("-subscribed"));

  for (const [name, peer, subscribed] of [
    ["text-id-span-delete", 6, false],
    ["text-id-span-delete-subscribed", 26, true],
  ]) {
    const { doc, text } = makeTextDoc(peer, "x".repeat(size));
    const run = () =>
      measure(name, size, () => {
        text.delete(0, size);
        doc.commit();
        return text.length;
      });
    if (subscribed) withSubscribed(doc, run);
    else run();
  }

  const { doc: versionedDeleteDoc, text: versionedDeleteText } = makeTextDoc(
    36,
    "x".repeat(size),
  );
  const beforeFullDelete = versionedDeleteDoc.frontiers();
  versionedDeleteText.delete(0, size);
  versionedDeleteDoc.commit();
  const measureDeleteCheckout = (suffix = "") =>
    measureCheckoutPair(
      "text-full-range-delete",
      size,
      versionedDeleteDoc,
      beforeFullDelete,
      () => versionedDeleteText.length,
      suffix,
    );
  measureDeleteCheckout();
  withSubscribed(versionedDeleteDoc, () => measureDeleteCheckout("-subscribed"));

  const { doc: deleteMarkDoc, text: deleteMarkText } = makeTextDoc(37, "x".repeat(size));
  const beforeDeleteMark = deleteMarkDoc.frontiers();
  deleteMarkText.mark({ start: 0, end: size }, "bold", true);
  deleteMarkText.delete(0, size);
  deleteMarkDoc.commit();
  deleteMarkDoc.checkout(beforeDeleteMark);
  withSubscribed(deleteMarkDoc, () => {
    measure("text-full-range-delete-mark-forward-subscribed", size, () => {
      deleteMarkDoc.checkoutToLatest();
      return deleteMarkText.length;
    });
  });

  const { text: scalarDeleteText } = makeTextDoc(7, "x".repeat(size));
  const scalarDeleteElements = scalarDeleteText._sequence.all();
  measure("text-id-span-delete-scalar-reference", size, () => {
    for (let index = 0; index < scalarDeleteElements.length; index += 1) {
      const element = scalarDeleteElements[index];
      scalarDeleteText._sequence.setDeleted(element, true);
      scalarDeleteText._sequence.addDeletion(element, { peer: 8n, counter: index });
    }
    return scalarDeleteText.length;
  });

  const cursorDoc = makeDoc(16);
  const cursorText = cursorDoc.getText("text");
  cursorText.insert(0, "x".repeat(size));
  const deletedCursor = cursorText.getCursor(0);
  if (deletedCursor === undefined) throw new Error("cursor benchmark requires size > 0");
  cursorText.delete(0, Math.max(0, size - 1));
  cursorDoc.commit();
  measure("cursor-deleted-gap-lookup-1000", size, () => {
    let checksum = 0;
    for (let index = 0; index < 1_000; index += 1) {
      checksum += cursorDoc.getCursorPos(deletedCursor)?.offset ?? 0;
    }
    return checksum;
  });

  const { doc: fullMarkDoc, text: fullMarkText } = makeTextDoc(24, "x".repeat(size));
  const beforeFullMark = fullMarkDoc.frontiers();
  measure("text-full-range-mark", size, () => {
    fullMarkText.mark({ start: 0, end: size }, "bold", true);
    fullMarkDoc.commit();
    return fullMarkText.length;
  });
  const { doc: subscribedMarkDoc, text: subscribedMarkText } = makeTextDoc(
    27,
    "x".repeat(size),
  );
  withSubscribed(subscribedMarkDoc, () => {
    measure("text-full-range-mark-subscribed", size, () => {
      subscribedMarkText.mark({ start: 0, end: size }, "bold", true);
      subscribedMarkDoc.commit();
      return subscribedMarkText.length;
    });
  });
  measureCheckoutPair(
    "text-full-range-mark",
    size,
    fullMarkDoc,
    beforeFullMark,
    () => fullMarkText.length,
  );
  fullMarkDoc.checkout(beforeFullMark);
  withSubscribed(fullMarkDoc, () => {
    measure("text-full-range-mark-restore-subscribed", size, () => {
      fullMarkDoc.checkoutToLatest();
      return fullMarkText.length;
    });
  });

  const { doc: markDoc, text: markText } = makeTextDoc(4, "x".repeat(size));
  const beforeMark = markDoc.frontiers();
  markText.mark({ start: size >>> 1, end: (size >>> 1) + 1 }, "bold", true);
  markDoc.commit();
  measureCheckoutPair("text-mark-tail", size, markDoc, beforeMark, () => markText.length);

  const { doc: markHistoryDoc, text: markHistoryText } = makeTextDoc(14, "x");
  let beforeLastMark;
  for (let index = 0; index < size; index += 1) {
    if (index === size - 1) beforeLastMark = markHistoryDoc.frontiers();
    markHistoryText.mark({ start: 0, end: 1 }, "bold", (index & 1) === 0);
    markHistoryDoc.commit();
  }
  measureCheckoutPair(
    "text-repeated-mark-tail",
    size,
    markHistoryDoc,
    beforeLastMark,
    () => markHistoryText.length,
  );

  const movableDoc = makeDoc(5);
  const movable = movableDoc.getMovableList("list");
  for (let index = 0; index < size; index += 1) movable.push(index);
  movableDoc.commit();
  const beforeMove = movableDoc.frontiers();
  movable.move(0, movable.length - 1);
  movableDoc.commit();
  measureCheckoutPair("movable-tail", size, movableDoc, beforeMove, () => movable.length);

  const movableValueDoc = makeDoc(15);
  const movableValue = movableValueDoc.getMovableList("list");
  movableValue.push(-1);
  movableValueDoc.commit();
  let beforeLastSet;
  for (let index = 0; index < size; index += 1) {
    if (index === size - 1) beforeLastSet = movableValueDoc.frontiers();
    movableValue.set(0, index);
    movableValueDoc.commit();
  }
  measureCheckoutPair(
    "movable-repeated-set-tail",
    size,
    movableValueDoc,
    beforeLastSet,
    () => movableValue.get(0),
  );

  const { doc: importSource } = makeTextDoc(2, "x".repeat(size));
  const importTarget = new LoroDoc();
  importTarget.import(importSource.export({ mode: "update" }));
  const importVersion = importTarget.oplogVersion();
  importSource.getText("text").insert(size >>> 1, "y");
  importSource.commit();
  const tailTextUpdate = importSource.export({
    mode: "update",
    from: importVersion,
  });
  withSubscribed(importTarget, () => {
    measure("text-tail-import-subscribed", size, () => {
      importTarget.import(tailTextUpdate);
      return importTarget.getText("text").length;
    });
  });

  // A concurrent character that Fugue orders after a sibling's whole run of
  // 64 * size characters. Peer 1's character first builds the origin index.
  const concurrentUpdate = (peer, text) =>
    makeTextDoc(peer, text).doc.export({ mode: "update" });
  const concurrentTarget = new LoroDoc();
  concurrentTarget.import(concurrentUpdate(2, "x".repeat(size * 64)));
  concurrentTarget.import(concurrentUpdate(1, "y"));
  const concurrentTail = concurrentUpdate(3, "z");
  measure("text-concurrent-insert-after-long-run", size, () => {
    concurrentTarget.import(concurrentTail);
    return concurrentTarget.getText("text").length;
  });

  // Checking out across size / 4 scattered inserts: the transition checks each
  // op's elements, once per container rather than one tree walk per op.
  const { doc: scatteredDoc, text: scatteredText } = makeTextDoc(4, "x".repeat(size));
  const scatteredBase = scatteredDoc.frontiers();
  let scatteredSeed = 1;
  for (let index = 0; index < size >>> 2; index += 1) {
    scatteredSeed = (scatteredSeed * 1_103_515_245 + 12_345) >>> 0;
    scatteredText.insert(scatteredSeed % scatteredText.length, "y");
    if (index % 16 === 0) scatteredDoc.commit();
  }
  scatteredDoc.commit();
  measure("text-scattered-edits-checkout", size, () => {
    scatteredDoc.checkout(scatteredBase);
    scatteredDoc.checkoutToLatest();
    return scatteredText.length;
  });

  const { doc: checkoutTextDoc } = makeTextDoc(3, "x".repeat(size));
  const checkoutTextFrontiers = checkoutTextDoc.frontiers();
  checkoutTextDoc.getText("text").insert(size >>> 1, "y");
  checkoutTextDoc.commit();
  const measureTailCheckout = (measureName) => {
    checkoutTextDoc.checkout(checkoutTextFrontiers);
    measure(measureName, size, () => {
      checkoutTextDoc.checkoutToLatest();
      return checkoutTextDoc.getText("text").length;
    });
  };
  measureTailCheckout("text-tail-checkout");
  withSubscribed(checkoutTextDoc, () =>
    measureTailCheckout("text-tail-checkout-subscribed"),
  );

  measure("text-subscribed-batch", size, () => {
    const doc = makeDoc(1);
    doc.subscribe(() => {});
    const text = doc.getText("text");
    for (let index = 0; index < size; index += 1) {
      text.insert(text.length >>> 1, "x");
    }
    doc.commit();
    return text.length;
  });

  let historyDoc;
  let tailFrontiers;
  let tailVersion;
  measure("history-commit", size, () => {
    historyDoc = makeDoc(1);
    const counter = historyDoc.getCounter("counter");
    for (let index = 0; index < size; index += 1) {
      if (index === size - 1) {
        tailFrontiers = historyDoc.frontiers();
        tailVersion = historyDoc.oplogVersion();
      }
      counter.increment(1);
      historyDoc.commit({ message: String(index) });
    }
    return historyDoc.changeCount();
  });
  let tailUpdate;
  measure("history-tail-export", size, () => {
    tailUpdate = historyDoc.export({ mode: "update", from: tailVersion });
    return tailUpdate.byteLength;
  });
  measure(
    "history-tail-span-export",
    size,
    () =>
      historyDoc.export({
        mode: "updates-in-range",
        spans: [{ id: { peer: "1", counter: size - 1 }, len: 1 }],
      }).byteLength,
  );
  const tailTarget = historyDoc.forkAt(tailFrontiers);
  measure("history-tail-import", size, () => {
    tailTarget.import(tailUpdate);
    return tailTarget.oplogVersion().get("1");
  });
  const checkoutTarget = historyDoc.fork();
  measure("history-tail-retreat", size, () => {
    checkoutTarget.checkout(tailFrontiers);
    return checkoutTarget.version().get("1");
  });
  measure("history-tail-checkout", size, () => {
    checkoutTarget.checkoutToLatest();
    return checkoutTarget.version().get("1");
  });
  measure("history-tail-diff", size, () => {
    return historyDoc.diff(tailFrontiers, historyDoc.frontiers(), false).length;
  });
  measure("history-get-all-changes", size, () => {
    let changes = 0;
    for (const peerChanges of historyDoc.getAllChanges().values()) {
      changes += peerChanges.length;
    }
    return changes;
  });
  const singleOperationUpdates = Array.from({ length: size }, (_, counter) =>
    historyDoc.export({
      mode: "updates-in-range",
      spans: [{ id: { peer: "1", counter }, len: 1 }],
    }),
  );
  measure("history-update-batch-import", size, () => {
    const target = new LoroDoc();
    target.importBatch(singleOperationUpdates.reverse());
    return target.opCount();
  });
  measure("history-indexed-queries", size, () => {
    let checksum = 0;
    for (let index = 0; index < size; index += 1) {
      checksum += historyDoc.version().length();
      checksum += historyDoc.frontiers().length;
      checksum += historyDoc.getChangeAt({ peer: "1", counter: index }).length;
    }
    return checksum;
  });

  const movableBase = historyDoc.fork();
  const movableBaseList = movableBase.getMovableList("movable");
  for (const value of ["a", "b", "c", "d"]) movableBaseList.push(value);
  movableBase.commit();
  measureConcurrentMovableSwitch(
    "history-concurrent-movable-switch",
    size,
    movableBase,
    2,
    3,
    (list) => list.move(0, 3),
    (list) => list.move(3, 0),
  );
  measureConcurrentMovableSwitch(
    "history-concurrent-movable-mixed-switch",
    size,
    movableBase,
    4,
    5,
    (list) => {
      list.move(0, 3);
      list.insert(1, "left");
    },
    (list) => {
      list.move(3, 0);
      list.delete(2, 1);
    },
  );

  const lookupRoot = historyDoc.getMap("lookup");
  const preserved = lookupRoot.ensureMergeableText("preserved");
  preserved.insert(0, "x");
  historyDoc.commit();
  lookupRoot.delete("preserved");
  historyDoc.commit();
  measure("history-container-id-lookup-1000", size, () => {
    let found = 0;
    for (let index = 0; index < 1_000; index += 1) {
      if (historyDoc.hasContainer(preserved.id)) found += 1;
    }
    return found;
  });
}
