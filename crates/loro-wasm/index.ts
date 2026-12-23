export * from "loro-wasm";
export type * from "loro-wasm";
import {
  AwarenessWasm,
  EphemeralStoreWasm,
  PeerID,
  Container,
  ContainerID,
  ContainerType,
  LoroCounter,
  LoroDoc,
  LoroList,
  LoroMap,
  LoroText,
  LoroTree,
  OpId,
  Value,
  AwarenessListener,
  EphemeralListener,
  EphemeralLocalListener,
  UndoManager,
  callPendingEvents,
  isValidContainerId,
} from "loro-wasm";

/**
 * @deprecated Please use LoroDoc
 */
export class Loro extends LoroDoc {}

const CONTAINER_TYPES = [
  "Map",
  "Text",
  "List",
  "Tree",
  "MovableList",
  "Counter",
];

export function isContainerId(s: string): s is ContainerID {
  return typeof s === "string" && s.startsWith("cid:") && isValidContainerId(s);
}

/**  Whether the value is a container.
 *
 * # Example
 *
 * ```ts
 * const doc = new LoroDoc();
 * const map = doc.getMap("map");
 * const list = doc.getList("list");
 * const text = doc.getText("text");
 * isContainer(map); // true
 * isContainer(list); // true
 * isContainer(text); // true
 * isContainer(123); // false
 * isContainer("123"); // false
 * isContainer({}); // false
 * ```
 */
export function isContainer(value: any): value is Container {
  if (typeof value !== "object" || value == null) {
    return false;
  }

  const p = Object.getPrototypeOf(value);
  if (p == null || typeof p !== "object" || typeof p["kind"] !== "function") {
    return false;
  }

  return CONTAINER_TYPES.includes(value.kind());
}

/**  Get the type of a value that may be a container.
 *
 * # Example
 *
 * ```ts
 * const doc = new LoroDoc();
 * const map = doc.getMap("map");
 * const list = doc.getList("list");
 * const text = doc.getText("text");
 * getType(map); // "Map"
 * getType(list); // "List"
 * getType(text); // "Text"
 * getType(123); // "Json"
 * getType("123"); // "Json"
 * getType({}); // "Json"
 * ```
 */
export function getType<T>(
  value: T,
): T extends LoroText
  ? "Text"
  : T extends LoroMap<any>
    ? "Map"
    : T extends LoroTree<any>
      ? "Tree"
      : T extends LoroList<any>
        ? "List"
        : T extends LoroCounter
          ? "Counter"
          : "Json" {
  if (isContainer(value)) {
    return value.kind() as unknown as any;
  }

  return "Json" as any;
}

export function newContainerID(id: OpId, type: ContainerType): ContainerID {
  return `cid:${id.counter}@${id.peer}:${type}`;
}

export function newRootContainerID(
  name: string,
  type: ContainerType,
): ContainerID {
  return `cid:root-${name}:${type}`;
}

declare global {
  interface SymbolConstructor {
    readonly dispose: unique symbol;
  }
}

const SYMBOL_DISPOSE: typeof Symbol.dispose =
  (Symbol as { dispose?: typeof Symbol.dispose }).dispose ??
  (Symbol.for("Symbol.dispose") as typeof Symbol.dispose);

type PeriodicHandleState<T> =
  | {
      readonly alive: true;
      readonly inner: T;
      timer: ReturnType<typeof setInterval> | undefined;
    }
  | { readonly alive: false };

class ManagedPeriodicHandle<T extends { free(): void }> {
  private state: PeriodicHandleState<T>;
  private readonly name: string;
  private readonly intervalMs: number;
  private readonly isIdle: (inner: T) => boolean;
  private readonly onTick: (inner: T) => void;

  constructor(options: {
    readonly name: string;
    readonly inner: T;
    readonly intervalMs: number;
    readonly isIdle: (inner: T) => boolean;
    readonly onTick: (inner: T) => void;
  }) {
    this.name = options.name;
    this.intervalMs = options.intervalMs;
    this.isIdle = options.isIdle;
    this.onTick = options.onTick;
    this.state = { alive: true, inner: options.inner, timer: undefined };
  }

  require(): T {
    if (!this.state.alive) {
      throw new Error(`${this.name} has been destroyed`);
    }
    return this.state.inner;
  }

  mutate<R>(fn: (inner: T) => R): R {
    const inner = this.require();
    try {
      return fn(inner);
    } finally {
      this.ensureTimer();
    }
  }

  destroy(onBeforeFree?: () => void): void {
    if (!this.state.alive) return;
    const { inner, timer } = this.state;
    // Transition state and clear the timer before callbacks or freeing `inner`
    // so reentrant destroy/mutations from listeners are safe and idempotent.
    this.state = { alive: false };
    if (timer !== undefined) clearInterval(timer);
    try {
      onBeforeFree?.();
    } finally {
      if ((inner as { __wbg_ptr?: number }).__wbg_ptr !== 0) {
        inner.free();
      }
    }
  }

  private ensureTimer(): void {
    const state = this.state;
    if (!state.alive || state.timer !== undefined || this.isIdle(state.inner)) {
      return;
    }
    const timer = setInterval(() => {
      const current = this.state;
      if (!current.alive) {
        clearInterval(timer);
        return;
      }
      try {
        this.onTick(current.inner);
      } finally {
        if (!this.state.alive || this.isIdle(this.state.inner)) {
          clearInterval(timer);
          if (this.state.alive && this.state.timer === timer) {
            this.state.timer = undefined;
          }
        }
      }
    }, this.intervalMs);
    state.timer = timer;
  }
}

/**
 * @deprecated Please use `EphemeralStore` instead.
 *
 * Awareness is a structure that allows to track the ephemeral state of the peers.
 *
 * If we don't receive a state update from a peer within the timeout, we will remove their state.
 * The timeout is in milliseconds. This can be used to handle the offline state of a peer.
 */
export class Awareness<T extends Value = Value> {
  private readonly handle: ManagedPeriodicHandle<AwarenessWasm<T>>;
  private readonly peer: PeerID;
  private readonly listeners: Set<AwarenessListener> = new Set();

  constructor(peer: PeerID, timeout: number = 30000) {
    this.peer = peer;
    this.handle = new ManagedPeriodicHandle({
      name: "Awareness",
      inner: new AwarenessWasm(peer, timeout),
      intervalMs: timeout / 2,
      isIdle: (inner) => inner.isEmpty(),
      onTick: (inner) => {
        const removed = inner.removeOutdated();
        if (removed.length > 0) {
          this.listeners.forEach((listener) => {
            listener({ updated: [], added: [], removed }, "timeout");
          });
        }
      },
    });
  }

  get inner(): AwarenessWasm<T> {
    return this.handle.require();
  }

  apply(bytes: Uint8Array, origin = "remote") {
    this.handle.mutate((inner) => {
      const { updated, added } = inner.apply(bytes);
      this.listeners.forEach((listener) => {
        listener({ updated, added, removed: [] }, origin);
      });
    });
  }

  setLocalState(state: T) {
    this.handle.mutate((inner) => {
      const wasEmpty = inner.getState(this.peer) == null;
      inner.setLocalState(state);
      const peer = inner.peer();
      this.listeners.forEach((listener) => {
        listener(
          wasEmpty
            ? { updated: [], added: [peer], removed: [] }
            : { updated: [peer], added: [], removed: [] },
          "local",
        );
      });
    });
  }

  getLocalState(): T | undefined {
    return this.inner.getState(this.peer);
  }

  getAllStates(): Record<PeerID, T> {
    return this.inner.getAllStates();
  }

  encode(peers: PeerID[]): Uint8Array {
    return this.inner.encode(peers);
  }

  encodeAll(): Uint8Array {
    return this.inner.encodeAll();
  }

  addListener(listener: AwarenessListener) {
    this.handle.require();
    this.listeners.add(listener);
  }

  removeListener(listener: AwarenessListener) {
    this.listeners.delete(listener);
  }

  peers(): PeerID[] {
    return this.inner.peers();
  }

  destroy() {
    this.handle.destroy(() => {
      this.listeners.clear();
    });
  }

  free() {
    this.destroy();
  }

  [SYMBOL_DISPOSE]() {
    this.destroy();
  }
}

/**
 * EphemeralStore tracks ephemeral key-value state across peers.
 *
 * - Use it for lightweight presence/state like cursors, selections, and UI hints.
 * - Conflict resolution is timestamp-based LWW (Last-Write-Wins) per key.
 * - Timeout unit: milliseconds.
 * - After timeout: keys are considered expired. They are omitted from
 *   `encode(key)`, `encodeAll()` and `getAllStates()`. A periodic cleanup runs
 *   while the store is non-empty and removes expired keys; when removals happen
 *   subscribers receive an event with `by: "timeout"` and the `removed` keys.
 *
 * See: https://loro.dev/docs/tutorial/ephemeral
 *
 * @param timeout Inactivity timeout in milliseconds (default: 30000). If a key
 * doesn't receive updates within this duration, it will expire and be removed
 * on the next cleanup tick.
 *
 * @example
 * ```ts
 * const store = new EphemeralStore();
 * const store2 = new EphemeralStore();
 * // Subscribe to local updates and forward over the wire
 * store.subscribeLocalUpdates((data) => {
 *   store2.apply(data);
 * });
 * // Subscribe to all updates (including removals by timeout)
 * store2.subscribe((event) => {
 *   console.log("event:", event);
 * });
 * // Set a value
 * store.set("key", "value");
 * // Encode the value
 * const encoded = store.encode("key");
 * // Apply the encoded value
 * store2.apply(encoded);
 * ```
 */
export class EphemeralStore<
  T extends Record<string, Value> = Record<string, Value>,
> {
  private readonly handle: ManagedPeriodicHandle<EphemeralStoreWasm>;

  constructor(timeout: number = 30000) {
    this.handle = new ManagedPeriodicHandle({
      name: "EphemeralStore",
      inner: new EphemeralStoreWasm(timeout),
      intervalMs: timeout / 2,
      isIdle: (inner) => !inner.hasEntries(),
      onTick: (inner) => inner.removeOutdated(),
    });
  }

  get inner(): EphemeralStoreWasm {
    return this.handle.require();
  }

  apply(bytes: Uint8Array) {
    this.handle.mutate((inner) => inner.apply(bytes));
  }

  set<K extends keyof T>(key: K, value: T[K]) {
    this.handle.mutate((inner) => inner.set(key as string, value));
  }

  delete<K extends keyof T>(key: K) {
    this.handle.mutate((inner) => inner.delete(key as string));
  }

  get<K extends keyof T>(key: K): T[K] | undefined {
    return this.inner.get(key as string);
  }

  getAllStates(): Partial<T> {
    return this.inner.getAllStates();
  }

  encode<K extends keyof T>(key: K): Uint8Array {
    return this.inner.encode(key as string);
  }

  encodeAll(): Uint8Array {
    return this.inner.encodeAll();
  }

  keys(): string[] {
    return this.inner.keys();
  }

  destroy() {
    this.handle.destroy();
  }

  free() {
    this.destroy();
  }

  [SYMBOL_DISPOSE]() {
    this.destroy();
  }

  subscribe(listener: EphemeralListener) {
    return this.inner.subscribe(listener);
  }

  subscribeLocalUpdates(listener: EphemeralLocalListener) {
    return this.inner.subscribeLocalUpdates(listener);
  }
}

LoroDoc.prototype.toJsonWithReplacer = function (
  replacer: (
    key: string | number,
    value: Value | Container,
  ) => Value | Container | undefined,
) {
  const processed = new Set<string>();
  const doc = this;
  const m = (key: string | number, value: Value): Value | undefined => {
    if (typeof value === "string") {
      if (value.startsWith("cid:") && isContainerId(value) && !processed.has(value)) {
        processed.add(value);
        const container = doc.getContainerById(value);
        if (container == null) {
          throw new Error(`ContainerID not found: ${value}`);
        }

        const ans = replacer(key, container);
        if (ans === container) {
          const ans = container.getShallowValue();
          if (typeof ans === "object") {
            return run(ans as any);
          }

          return ans;
        }

        if (isContainer(ans)) {
          throw new Error(
            "Using new container is not allowed in toJsonWithReplacer",
          );
        }

        if (typeof ans === "object" && ans != null) {
          return run(ans as any);
        }

        return ans;
      }
    }

    if (typeof value === "object" && value != null) {
      return run(value as Record<string, Value>);
    }

    const ans = replacer(key, value);
    if (isContainer(ans)) {
      throw new Error(
        "Using new container is not allowed in toJsonWithReplacer",
      );
    }

    return ans;
  };

  const run = (layer: Record<string, Value> | Value[]): Value => {
    if (Array.isArray(layer)) {
      return layer
        .map((item, index) => {
          return m(index, item);
        })
        .filter((item): item is NonNullable<typeof item> => item !== undefined);
    }

    const result: Record<string, Value> = {};
    for (const [key, value] of Object.entries(layer)) {
      const ans = m(key, value);
      if (ans !== undefined) {
        result[key] = ans;
      }
    }

    return result;
  };

  const layer = doc.getShallowValue();
  return run(layer);
};

export function idStrToId(idStr: `${number}@${PeerID}`): OpId {
  const [counter, peer] = idStr.split("@");
  return {
    counter: parseInt(counter),
    peer: peer as PeerID,
  };
}

const CALL_PENDING_EVENTS_WRAPPED = Symbol("loro.callPendingEventsWrapped");

let pendingFlagBox: { active: boolean } | undefined;
function flushPendingEvents() {
  if (pendingFlagBox === undefined) {
    pendingFlagBox = (LoroDoc as any)._pendingFlagBox();
  }
  if (pendingFlagBox!.active) {
    callPendingEvents();
  }
}

function decorateMethod(prototype: object, method: PropertyKey) {
  const descriptor = Object.getOwnPropertyDescriptor(prototype, method);
  if (!descriptor || typeof descriptor.value !== "function") {
    return;
  }

  const original = descriptor.value as (...args: unknown[]) => unknown;
  if ((original as any)[CALL_PENDING_EVENTS_WRAPPED]) {
    return;
  }

  const wrapped = function (
    this: unknown,
    a?: unknown,
    b?: unknown,
    c?: unknown,
  ) {
    let result;
    try {
      switch (arguments.length) {
        case 0:
          result = original.call(this);
          break;
        case 1:
          result = original.call(this, a);
          break;
        case 2:
          result = original.call(this, a, b);
          break;
        case 3:
          result = original.call(this, a, b, c);
          break;
        default:
          result = Reflect.apply(original, this, arguments);
      }
      return result;
    } finally {
      if (result && typeof (result as Promise<unknown>).then === "function") {
        (result as Promise<unknown>).finally(() => {
          flushPendingEvents();
        });
      } else {
        flushPendingEvents();
      }
    }
  };

  (wrapped as any)[CALL_PENDING_EVENTS_WRAPPED] = true;

  Object.defineProperty(prototype, method, {
    ...descriptor,
    value: wrapped,
  });
}

// Fast-path wrappers for hot WASM methods that otherwise pay extra FFI/serde overhead.
{
  const origCommit = LoroDoc.prototype.commit;
  const fastCommit = function (this: LoroDoc, options?: any) {
    try {
      if (options == null) {
        (this as any)._commitNoOpts();
      } else {
        origCommit.call(this, options);
      }
    } finally {
      flushPendingEvents();
    }
  };
  (fastCommit as any)[CALL_PENDING_EVENTS_WRAPPED] = true;
  LoroDoc.prototype.commit = fastCommit as any;

  const origTextInsert = LoroText.prototype.insert;
  LoroText.prototype.insert = function (this: LoroText, index: number, content: string) {
    if (typeof content === "string" && content.length === 1) {
      const code = content.charCodeAt(0);
      if (code < 0xd800 || code > 0xdfff) {
        return (this as any)._insertCodeUnit(index, code);
      }
    }
    return origTextInsert.call(this, index, content);
  };

  const BIGINT_ZERO = typeof BigInt === "function" ? BigInt(0) : null;
  const BIGINT_U32_MAX =
    typeof BigInt === "function" ? BigInt(0xffffffff) : null;

  function toFastU32(v: unknown): number {
    if (typeof v === "number") {
      return Number.isInteger(v) && v >= 0 && v <= 0xffffffff ? v : -1;
    }
    if (
      typeof v === "bigint" &&
      BIGINT_ZERO !== null &&
      BIGINT_U32_MAX !== null &&
      v >= BIGINT_ZERO &&
      v <= BIGINT_U32_MAX
    ) {
      return Number(v);
    }
    return -1;
  }

  function buildFallbackRange(
    range: Record<string, unknown>,
    startRaw: unknown,
  ): Record<string, unknown> {
    const synthetic: Record<string, unknown> = Object.create(null);
    if (startRaw !== undefined || "start" in range) {
      synthetic.start = startRaw;
    } else {
      const endRaw = range.end;
      if (endRaw !== undefined || "end" in range) {
        synthetic.end = endRaw;
      }
    }
    return synthetic;
  }

  function callWithFastRange(
    target: LoroText,
    range: { start: number; end: number },
    key: string,
    value: Value | undefined,
    hasValue: boolean,
    origMethod: Function,
  ) {
    if (range != null && typeof range === "object" && typeof key === "string") {
      const startRaw = (range as any).start;
      const start = toFastU32(startRaw);
      if (start >= 0) {
        const endRaw = (range as any).end;
        const end = toFastU32(endRaw);
        if (end >= 0) {
          return hasValue
            ? (target as any)._markRange(start, end, key, value)
            : (target as any)._unmarkRange(start, end, key);
        }
        const synthetic: Record<string, unknown> = Object.create(null);
        synthetic.start = start;
        if (endRaw !== undefined || "end" in range) {
          synthetic.end = endRaw;
        }
        return hasValue
          ? origMethod.call(target, synthetic, key, value)
          : origMethod.call(target, synthetic, key);
      }
      const fallback = buildFallbackRange(range as any, startRaw);
      return hasValue
        ? origMethod.call(target, fallback, key, value)
        : origMethod.call(target, fallback, key);
    }
    return hasValue
      ? origMethod.call(target, range, key, value)
      : origMethod.call(target, range, key);
  }

  const origTextMark = LoroText.prototype.mark;
  LoroText.prototype.mark = function (
    this: LoroText,
    range: { start: number; end: number },
    key: string,
    value: Value,
  ) {
    return callWithFastRange(this, range, key, value, true, origTextMark);
  };

  const origTextUnmark = LoroText.prototype.unmark;
  LoroText.prototype.unmark = function (
    this: LoroText,
    range: { start: number; end: number },
    key: string,
  ) {
    return callWithFastRange(this, range, key, undefined, false, origTextUnmark);
  };
}

function decorateMethods(prototype: object, methods: PropertyKey[]) {
  for (const method of methods) {
    decorateMethod(prototype, method);
  }
}

decorateMethods(LoroDoc.prototype, [
  "setDetachedEditing",
  "attach",
  "detach",
  "fork",
  "forkAt",
  "checkoutToLatest",
  "checkout",
  "commit",
  "tryCommit",
  "getCursorPos",
  "revertTo",
  "export",
  "exportJsonUpdates",
  "exportJsonInIdSpan",
  "importJsonUpdates",
  "import",
  "importUpdateBatch",
  "importBatch",
  "importBatchDetailed",
  "travelChangeAncestors",
  "getChangedContainersIn",
  "diff",
  "applyDiff",
  "setPeerId",
  "compactChangeStore",
]);

decorateMethods(EphemeralStoreWasm.prototype, [
  "set",
  "delete",
  "apply",
  "removeOutdated",
]);

decorateMethods(UndoManager.prototype, ["undo", "redo"]);
