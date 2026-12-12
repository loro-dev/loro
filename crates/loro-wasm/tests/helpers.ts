import { expect, vi } from "vitest";
import {
  type ContainerID,
  type Cursor,
  type ImportStatus,
  LoroDoc,
  type LoroEventBatch,
  type MemoryLimitKind,
  type PeerID,
  type VersionVector,
} from "../bundler/index";

/** Asserts that `value` is defined and returns it narrowed to `T`. */
export function expectDefined<T>(
  value: T | undefined,
  message?: string,
): T {
  if (value === undefined) {
    throw new Error(message ?? "Expected value to be defined");
  }
  return value;
}

/** Creates a `LoroDoc` and optionally assigns its `peerId`. */
export function makeDoc(peerId?: number | bigint | PeerID): LoroDoc {
  const doc = new LoroDoc();
  if (peerId !== undefined) {
    doc.setPeerId(peerId);
  }
  return doc;
}

/** Creates a `LoroDoc` configured with the given rich-text style rules. */
export function makeStyledDoc(
  styles: Parameters<LoroDoc["configTextStyle"]>[0],
  peerId?: number | bigint | PeerID,
): LoroDoc {
  const doc = makeDoc(peerId);
  doc.configTextStyle(styles);
  return doc;
}

/** Creates `count` docs with sequential peer IDs starting at `startPeer`. */
export function makePeerDocs(count: number, startPeer = 1): LoroDoc[] {
  return Array.from({ length: count }, (_, i) => makeDoc(startPeer + i));
}

/** Exports updates from `from` (defaulting to changes after `to.oplogVersion()`) and imports them into `to`. */
export function applyUpdate(
  from: LoroDoc,
  to: LoroDoc,
  fromVersion: VersionVector | null = to.oplogVersion(),
): ImportStatus {
  return to.import(
    fromVersion === null
      ? from.export({ mode: "update" })
      : from.export({ mode: "update", from: fromVersion }),
  );
}

/** Exchanges incremental updates in both directions between two docs. */
export function syncDocs(a: LoroDoc, b: LoroDoc): void {
  applyUpdate(a, b);
  applyUpdate(b, a);
}

/** Syncs all docs to a common state via a two-pass star exchange. */
export function syncAll(docs: readonly LoroDoc[]): void {
  if (docs.length < 2) return;
  const hub = docs[0];
  for (let i = 1; i < docs.length; i++) {
    applyUpdate(docs[i], hub);
  }
  for (let i = 1; i < docs.length; i++) {
    applyUpdate(hub, docs[i]);
  }
}

/** Exports a snapshot from `doc` and imports it into a fresh `LoroDoc`. */
export function roundTripSnapshot(
  doc: LoroDoc,
  peerId?: number | bigint | PeerID,
): LoroDoc {
  const restored = makeDoc(peerId);
  restored.import(doc.export({ mode: "snapshot" }));
  return restored;
}

/** Yields to macrotasks (default 0 ms) so queued subscription callbacks flush. */
export function nextTick(ms = 0): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Decodes a base64 string into a `Uint8Array`. */
export function base64ToBytes(base64: string): Uint8Array {
  return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
}

/** Captures observable doc state and counters for atomicity/rollback checks. */
export function captureDocState(doc: LoroDoc) {
  return {
    value: doc.toJSON(),
    version: doc.version().toJSON(),
    oplogVersion: doc.oplogVersion().toJSON(),
    frontiers: doc.frontiers(),
    changes: doc.changeCount(),
    ops: doc.opCount(),
  };
}

/** Resolves a `Cursor` position on `doc`, throwing if missing. */
export function expectCursorPos(doc: LoroDoc, cursor: Cursor) {
  return expectDefined(doc.getCursorPos(cursor), "cursor pos missing");
}

/** Subscribes to `target` and records every emitted `LoroEventBatch`. */
export function trackEvents(target: {
  subscribe: (listener: (event: LoroEventBatch) => void) => () => void;
}) {
  const batches: LoroEventBatch[] = [];
  const unsubscribe = target.subscribe((event) => {
    batches.push(event);
  });
  return {
    batches,
    get count() {
      return batches.length;
    },
    get last(): LoroEventBatch | undefined {
      return batches[batches.length - 1];
    },
    unsubscribe,
  };
}

/** Asserts that `fn` throws a `MemoryLimitExceededError` of `expectedKind`. */
export function expectMemoryLimitError(
  fn: () => unknown,
  expectedKind: MemoryLimitKind = "GlobalBudget",
): Error & {
  code: string;
  kind: MemoryLimitKind;
  usedBytes: number;
  limitBytes: number;
} {
  let caught: unknown;
  try {
    fn();
  } catch (err) {
    caught = err;
  }
  expect(caught).toBeInstanceOf(Error);
  const err = caught as Error & {
    code?: unknown;
    kind?: unknown;
    usedBytes?: unknown;
    limitBytes?: unknown;
  };
  expect(err.name).toBe("MemoryLimitExceededError");
  expect(err.code).toBe("MemoryLimitExceeded");
  expect(err.kind).toBe(expectedKind);
  expect(typeof err.usedBytes).toBe("number");
  expect(typeof err.limitBytes).toBe("number");
  expect(err.usedBytes as number).toBeGreaterThan(err.limitBytes as number);
  return err as Error & {
    code: string;
    kind: MemoryLimitKind;
    usedBytes: number;
    limitBytes: number;
  };
}

/** Runs `fn` while verifying no `[LORO_INTERNAL_ERROR] Event not called` is logged. */
export async function expectNoInternalEventError(
  fn: () => void | Promise<void>,
): Promise<void> {
  const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
  try {
    await fn();
    expect(
      errorSpy.mock.calls.some((args) =>
        args.some((arg) =>
          String(arg).includes("[LORO_INTERNAL_ERROR] Event not called"),
        ),
      ),
    ).toBe(false);
  } finally {
    errorSpy.mockRestore();
  }
}

/** Rewrites every `Counter` container and op in `src`'s JSON export into `Unknown(unknownKind)`. */
export function rewriteCountersAsUnknown(src: LoroDoc, unknownKind = 9) {
  return JSON.parse(
    JSON.stringify(src.exportJsonUpdates())
      .replace(/(cid:\d+@\d+):Counter/g, `$1:Unknown(${unknownKind})`)
      .split('"type":"counter"')
      .join('"type":"unknown"'),
  );
}

/** Replays `build`'s ops into a new doc with `Counter` containers rewritten as `Unknown(9)`. */
export function forgeDocWithUnknownCounters(
  build: (doc: LoroDoc) => void,
  peerId: number | bigint | PeerID = 2,
): LoroDoc {
  const src = makeDoc(1);
  build(src);
  src.commit();
  const doc = makeDoc(peerId);
  doc.importJsonUpdates(rewriteCountersAsUnknown(src));
  return doc;
}

export interface JsonOpInput {
  container: ContainerID | string;
  content: unknown;
  counter: number;
}

export interface JsonChangeInput {
  id: string;
  timestamp?: number;
  deps?: string[];
  lamport?: number;
  msg?: string | null;
  ops: JsonOpInput[];
}

/** Builds a `JsonSchema` update payload with defaults for boilerplate change fields. */
export function makeJsonUpdateSchema(
  changes: JsonChangeInput[],
  options: {
    peers?: PeerID[] | undefined;
    startVersion?: Record<string, number> | Map<string, number>;
  } = {},
) {
  return {
    schema_version: 1,
    start_version:
      options.startVersion === undefined ? new Map() : options.startVersion,
    peers: "peers" in options ? options.peers : (["1"] as PeerID[]),
    changes: changes.map((change) => ({
      id: change.id,
      timestamp: change.timestamp ?? 0,
      deps: change.deps ?? [],
      lamport: change.lamport ?? 0,
      msg: "msg" in change ? change.msg : null,
      ops: change.ops,
    })),
  };
}

/** Verifies `doc` can still perform local edits and sync bidirectionally with a fresh peer. */
export function verifyDocStillUsable(
  doc: LoroDoc,
  localEdit: (d: LoroDoc) => void,
  remoteEdit: (d: LoroDoc) => void,
  remotePeerId: number | bigint | PeerID = 9,
): void {
  localEdit(doc);
  doc.commit();
  const remote = roundTripSnapshot(doc, remotePeerId);
  remoteEdit(remote);
  remote.commit();
  applyUpdate(remote, doc);
  expect(doc.toJSON()).toEqual(remote.toJSON());
}

/** Defines an enumerable getter on `target[key]` that throws `new Error(message)`. */
export function withThrowingGetter<T extends object>(
  target: T,
  key: PropertyKey,
  message: string,
): T {
  Object.defineProperty(target, key, {
    enumerable: true,
    get() {
      throw new Error(message);
    },
  });
  return target;
}
