import { PostcardReader, PostcardWriter } from "../codec/postcard";
import type { EncodedLoroValue } from "../codec/types";
import { readPostcardValue, writePostcardValue } from "../codec/value";
import {
  formatContainerId,
  isContainerId,
  parseContainerId,
  parsePeerId,
  peerIdToString,
} from "./ids";
import type { PeerID, PeerIdInput, Value } from "./types";

declare global {
  interface SymbolConstructor {
    readonly dispose: unique symbol;
  }
}

type PeriodicHandleState<T> =
  | {
      readonly alive: true;
      readonly inner: T;
      timer: ReturnType<typeof setInterval> | undefined;
    }
  | { readonly alive: false };

class ManagedPeriodicHandle<T extends { free(): void }> {
  #state: PeriodicHandleState<T>;
  readonly #name: string;
  readonly #intervalMs: number;
  readonly #isIdle: (inner: T) => boolean;
  readonly #onTick: (inner: T) => void;

  constructor(options: {
    readonly name: string;
    readonly inner: T;
    readonly intervalMs: number;
    readonly isIdle: (inner: T) => boolean;
    readonly onTick: (inner: T) => void;
  }) {
    this.#name = options.name;
    this.#intervalMs = options.intervalMs;
    this.#isIdle = options.isIdle;
    this.#onTick = options.onTick;
    this.#state = { alive: true, inner: options.inner, timer: undefined };
  }

  require(): T {
    if (!this.#state.alive) {
      throw new Error(`${this.#name} has been destroyed`);
    }
    return this.#state.inner;
  }

  mutate<R>(fn: (inner: T) => R): R {
    const inner = this.require();
    try {
      return fn(inner);
    } finally {
      this.#ensureTimer();
    }
  }

  destroy(onBeforeFree?: () => void): void {
    if (!this.#state.alive) return;
    const { inner, timer } = this.#state;
    // Transition state and clear the timer before callbacks or freeing `inner`
    // so reentrant destroy/mutations from listeners are safe and idempotent.
    this.#state = { alive: false };
    if (timer !== undefined) clearInterval(timer);
    try {
      onBeforeFree?.();
    } finally {
      inner.free();
    }
  }

  #ensureTimer(): void {
    const state = this.#state;
    if (!state.alive || state.timer !== undefined || this.#isIdle(state.inner)) {
      return;
    }
    const timer = setInterval(() => {
      const current = this.#state;
      if (!current.alive) {
        clearInterval(timer);
        return;
      }
      try {
        this.#onTick(current.inner);
      } finally {
        if (!this.#state.alive || this.#isIdle(this.#state.inner)) {
          clearInterval(timer);
          if (this.#state.alive && this.#state.timer === timer) {
            this.#state.timer = undefined;
          }
        }
      }
    }, this.#intervalMs);
    state.timer = timer;
  }
}

export type AwarenessListener = (
  update: { updated: PeerID[]; added: PeerID[]; removed: PeerID[] },
  origin: string,
) => void;

export interface EphemeralStoreEvent {
  readonly by: "local" | "import" | "timeout";
  readonly added: string[];
  readonly updated: string[];
  readonly removed: string[];
}

export type EphemeralListener = (event: EphemeralStoreEvent) => void;
export type EphemeralLocalListener = (bytes: Uint8Array) => void;

interface AwarenessState {
  readonly value: EncodedLoroValue;
  readonly counter: number;
  readonly timestamp: number;
}

interface EncodedAwarenessState {
  readonly peer: bigint;
  readonly counter: number;
  readonly value: EncodedLoroValue;
}

/** The low-level awareness class exported by `loro-crdt`. */
export class AwarenessWasm<T extends Value = Value> {
  readonly #peer: bigint;
  readonly #timeout: number;
  readonly #states = new Map<bigint, AwarenessState>();

  constructor(peer: PeerIdInput, timeout: number) {
    this.#peer = parsePeerId(peer);
    this.#timeout = assertTimeout(timeout);
  }

  free(): void {
    this.#states.clear();
  }

  encode(peers: readonly PeerIdInput[]): Uint8Array {
    const now = Date.now();
    const states: EncodedAwarenessState[] = [];
    for (const peerInput of peers) {
      const peer = parsePeerId(peerInput);
      const state = this.#states.get(peer);
      if (state === undefined || isNumberExpired(now, state.timestamp, this.#timeout)) {
        continue;
      }
      states.push({ peer, counter: state.counter, value: state.value });
    }
    return encodeAwarenessStates(states);
  }

  encodeAll(): Uint8Array {
    return this.encode(this.peers());
  }

  apply(bytes: Uint8Array): { updated: PeerID[]; added: PeerID[] } {
    let decoded: EncodedAwarenessState[];
    try {
      decoded = decodeAwarenessStates(bytes);
    } catch (error) {
      throw new Error(`Failed to decode awareness data: ${errorMessage(error)}`);
    }

    const now = Date.now();
    const updated: PeerID[] = [];
    const added: PeerID[] = [];
    for (const state of decoded) {
      const current = this.#states.get(state.peer);
      if (
        current !== undefined &&
        (current.counter >= state.counter || state.peer === this.#peer)
      ) {
        continue;
      }
      this.#states.set(state.peer, {
        value: state.value,
        counter: state.counter,
        timestamp: now,
      });
      (current === undefined ? added : updated).push(peerIdToString(state.peer));
    }
    return { updated, added };
  }

  setLocalState(value: T): void {
    const encoded = valueToEncoded(value);
    const current = this.#states.get(this.#peer);
    const nextState: AwarenessState = {
      value: encoded,
      counter: (current?.counter ?? 0) + 1,
      timestamp: Date.now(),
    };
    // Validate encoding before publishing so failures cannot poison #states.
    encodeAwarenessStates([
      { peer: this.#peer, counter: nextState.counter, value: encoded },
    ]);
    this.#states.set(this.#peer, nextState);
  }

  peer(): PeerID {
    return peerIdToString(this.#peer);
  }

  getAllStates(): Record<PeerID, T> {
    return Object.fromEntries(
      [...this.#states].map(([peer, state]) => [
        peerIdToString(peer),
        encodedToValue(state.value) as T,
      ]),
    ) as Record<PeerID, T>;
  }

  getState(peer: PeerIdInput): T | undefined {
    const state = this.#states.get(parsePeerId(peer));
    return state === undefined ? undefined : (encodedToValue(state.value) as T);
  }

  getTimestamp(peer: PeerIdInput): number | undefined {
    return this.#states.get(parsePeerId(peer))?.timestamp;
  }

  removeOutdated(): PeerID[] {
    const now = Date.now();
    const removed: PeerID[] = [];
    for (const peer of this.orderedPeers()) {
      const state = this.#states.get(peer)!;
      if (!isNumberExpired(now, state.timestamp, this.#timeout)) continue;
      this.#states.delete(peer);
      removed.push(peerIdToString(peer));
    }
    return removed;
  }

  length(): number {
    return this.#states.size;
  }

  isEmpty(): boolean {
    return this.#states.size === 0;
  }

  hasEntries(): boolean {
    return this.#states.size > 0;
  }

  peers(): PeerID[] {
    return this.orderedPeers().map(peerIdToString);
  }

  private orderedPeers(): bigint[] {
    const peers = [...this.#states.keys()];
    const local = peers.indexOf(this.#peer);
    if (local > 0) {
      peers.splice(local, 1);
      peers.unshift(this.#peer);
    }
    return peers;
  }
}

/** @deprecated Use `EphemeralStore` for new code. */
export class Awareness<T extends Value = Value> {
  readonly #handle: ManagedPeriodicHandle<AwarenessWasm<T>>;
  readonly #peer: PeerID;
  readonly #listeners = new Set<AwarenessListener>();

  constructor(peer: PeerIdInput, timeout = 30_000) {
    const inner = new AwarenessWasm<T>(peer, timeout);
    this.#peer = inner.peer();
    this.#handle = new ManagedPeriodicHandle({
      name: "Awareness",
      inner,
      intervalMs: timeout / 2,
      isIdle: (wasm) => wasm.isEmpty(),
      onTick: (wasm) => {
        const removed = wasm.removeOutdated();
        if (removed.length > 0) {
          for (const listener of this.#listeners) {
            listener({ updated: [], added: [], removed }, "timeout");
          }
        }
      },
    });
  }

  get inner(): AwarenessWasm<T> {
    return this.#handle.require();
  }

  apply(bytes: Uint8Array, origin = "remote"): void {
    this.#handle.mutate((inner) => {
      const { updated, added } = inner.apply(bytes);
      for (const listener of this.#listeners) {
        listener({ updated, added, removed: [] }, origin);
      }
    });
  }

  setLocalState(state: T): void {
    this.#handle.mutate((inner) => {
      const wasEmpty = inner.getState(this.#peer) == null;
      inner.setLocalState(state);
      const peer = inner.peer();
      for (const listener of this.#listeners) {
        listener(
          wasEmpty
            ? { updated: [], added: [peer], removed: [] }
            : { updated: [peer], added: [], removed: [] },
          "local",
        );
      }
    });
  }

  getLocalState(): T | undefined {
    return this.inner.getState(this.#peer);
  }

  getAllStates(): Record<PeerID, T> {
    return this.inner.getAllStates();
  }

  encode(peers: readonly PeerIdInput[]): Uint8Array {
    return this.inner.encode(peers);
  }

  encodeAll(): Uint8Array {
    return this.inner.encodeAll();
  }

  addListener(listener: AwarenessListener): void {
    this.#handle.require();
    this.#listeners.add(listener);
  }

  removeListener(listener: AwarenessListener): void {
    this.#listeners.delete(listener);
  }

  peers(): PeerID[] {
    return this.inner.peers();
  }

  destroy(): void {
    this.#handle.destroy(() => {
      this.#listeners.clear();
    });
  }

  free(): void {
    this.destroy();
  }

  [Symbol.dispose](): void {
    this.destroy();
  }
}

interface EphemeralState {
  readonly value: EncodedLoroValue | undefined;
  readonly timestamp: bigint;
}

interface EncodedEphemeralState extends EphemeralState {
  readonly key: string;
}

const EPHEMERAL_VALUE_MAX_DEPTH = 512;

function isBigIntExpired(now: bigint, ts: bigint, timeout: bigint): boolean {
  return (now > ts ? now - ts : 0n) > timeout;
}

function isNumberExpired(now: number, ts: number, timeout: number): boolean {
  return (now > ts ? now - ts : 0) > timeout;
}

class ListenerQueue<T> {
  readonly #listeners = new Set<(value: T) => void>();
  readonly #pending: T[] = [];
  #emitting = false;

  subscribe(listener: (value: T) => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  clear(): void {
    this.#listeners.clear();
    this.#pending.length = 0;
  }

  emit(value: T): void {
    if (this.#emitting) {
      this.#pending.push(value);
      return;
    }

    this.#emitting = true;
    const pending = [value];
    let index = 0;
    try {
      while (index < pending.length) {
        const current = pending[index++]!;
        for (const listener of [...this.#listeners]) {
          if (this.#listeners.has(listener)) listener(current);
        }
        if (this.#pending.length > 0) pending.push(...this.#pending.splice(0));
      }
    } finally {
      this.#emitting = false;
      this.#pending.length = 0;
    }
  }
}

/** The low-level ephemeral key-value store exported by `loro-crdt`. */
export class EphemeralStoreWasm<T extends Value = Value> {
  readonly #timeout: bigint;
  readonly #states = new Map<string, EphemeralState>();
  readonly #events = new ListenerQueue<EphemeralStoreEvent>();
  readonly #localUpdates = new ListenerQueue<Uint8Array>();

  constructor(timeout: number) {
    this.#timeout = BigInt(Math.trunc(assertTimeout(timeout)));
  }

  free(): void {
    this.#events.clear();
    this.#localUpdates.clear();
    this.#states.clear();
  }

  set(key: string, value: T): void {
    this.setLocal(key, valueToEncoded(value));
  }

  delete(key: string): void {
    this.setLocal(key, undefined);
  }

  get(key: string): T | undefined {
    const value = this.#states.get(key)?.value;
    return value === undefined ? undefined : (encodedToValue(value) as T);
  }

  getAllStates(): Record<string, T> {
    return Object.fromEntries(
      [...this.#states]
        .filter(
          (entry): entry is [string, EphemeralState & { value: EncodedLoroValue }] =>
            entry[1].value !== undefined,
        )
        .map(([key, state]) => [key, encodedToValue(state.value)]),
    ) as Record<string, T>;
  }

  subscribeLocalUpdates(listener: EphemeralLocalListener): () => void {
    return this.#localUpdates.subscribe(listener);
  }

  subscribe(listener: EphemeralListener): () => void {
    return this.#events.subscribe(listener);
  }

  encode(key: string): Uint8Array {
    const state = this.#states.get(key);
    if (state === undefined) return encodeEphemeralStates([]);
    if (isBigIntExpired(BigInt(Date.now()), state.timestamp, this.#timeout)) {
      return new Uint8Array();
    }
    return encodeEphemeralStates([{ key, ...state }]);
  }

  encodeAll(): Uint8Array {
    const now = BigInt(Date.now());
    return encodeEphemeralStates(
      [...this.#states]
        .filter(([, state]) => !isBigIntExpired(now, state.timestamp, this.#timeout))
        .map(([key, state]) => ({ key, ...state })),
    );
  }

  apply(bytes: Uint8Array): void {
    let decoded: EncodedEphemeralState[];
    try {
      decoded = decodeEphemeralStates(bytes);
    } catch (error) {
      throw new Error(`Failed to decode data: ${errorMessage(error)}`);
    }

    const added: string[] = [];
    const updated: string[] = [];
    const removed: string[] = [];
    const now = BigInt(Date.now());
    for (const state of decoded) {
      if (isBigIntExpired(now, state.timestamp, this.#timeout)) continue;
      const old = this.#states.get(state.key);
      if (old !== undefined && old.timestamp >= state.timestamp) continue;
      this.#states.set(state.key, { value: state.value, timestamp: state.timestamp });
      if (old !== undefined && state.value !== undefined) updated.push(state.key);
      else if (old === undefined && state.value !== undefined) added.push(state.key);
      else if (old !== undefined && state.value === undefined) removed.push(state.key);
    }
    this.#events.emit({ by: "import", added, updated, removed });
  }

  removeOutdated(): void {
    const now = BigInt(Date.now());
    const removed: string[] = [];
    for (const [key, state] of this.#states) {
      if (!isBigIntExpired(now, state.timestamp, this.#timeout)) continue;
      this.#states.delete(key);
      if (state.value !== undefined) removed.push(key);
    }
    this.#events.emit({ by: "timeout", added: [], updated: [], removed });
  }

  isEmpty(): boolean {
    for (const state of this.#states.values()) {
      if (state.value !== undefined) return false;
    }
    return true;
  }

  hasEntries(): boolean {
    return this.#states.size > 0;
  }

  keys(): string[] {
    return [...this.#states]
      .filter(([, state]) => state.value !== undefined)
      .map(([key]) => key);
  }

  private setLocal(key: string, value: EncodedLoroValue | undefined): void {
    const nextState: EphemeralState = { value, timestamp: BigInt(Date.now()) };
    // Encode before mutating #states so failures never corrupt store state.
    const bytes = encodeEphemeralStates([{ key, ...nextState }]);
    const old = this.#states.get(key);
    this.#states.set(key, nextState);
    this.#localUpdates.emit(bytes);

    const isDelete = value === undefined;
    if (old !== undefined) {
      this.#events.emit({
        by: "local",
        added: [],
        updated: !isDelete ? [key] : [],
        removed: isDelete ? [key] : [],
      });
    } else if (!isDelete) {
      this.#events.emit({
        by: "local",
        added: [key],
        updated: [],
        removed: [],
      });
    }
  }
}

/** A typed, automatically expiring wrapper around `EphemeralStoreWasm`. */
export class EphemeralStore<T extends Record<string, Value> = Record<string, Value>> {
  readonly #handle: ManagedPeriodicHandle<EphemeralStoreWasm>;

  constructor(timeout = 30_000) {
    this.#handle = new ManagedPeriodicHandle({
      name: "EphemeralStore",
      inner: new EphemeralStoreWasm(timeout),
      intervalMs: timeout / 2,
      isIdle: (inner) => !inner.hasEntries(),
      onTick: (inner) => {
        inner.removeOutdated();
      },
    });
  }

  get inner(): EphemeralStoreWasm {
    return this.#handle.require();
  }

  apply(bytes: Uint8Array): void {
    this.#handle.mutate((inner) => inner.apply(bytes));
  }

  set<K extends keyof T>(key: K, value: T[K]): void {
    this.#handle.mutate((inner) => inner.set(key as string, value));
  }

  delete<K extends keyof T>(key: K): void {
    this.#handle.mutate((inner) => inner.delete(key as string));
  }

  get<K extends keyof T>(key: K): T[K] | undefined {
    return this.inner.get(key as string) as T[K] | undefined;
  }

  getAllStates(): Partial<T> {
    return this.inner.getAllStates() as Partial<T>;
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

  destroy(): void {
    this.#handle.destroy();
  }

  free(): void {
    this.destroy();
  }

  [Symbol.dispose](): void {
    this.destroy();
  }

  subscribe(listener: EphemeralListener): () => void {
    return this.inner.subscribe(listener);
  }

  subscribeLocalUpdates(listener: EphemeralLocalListener): () => void {
    return this.inner.subscribeLocalUpdates(listener);
  }
}

function encodeAwarenessStates(states: readonly EncodedAwarenessState[]): Uint8Array {
  const writer = new PostcardWriter();
  writer.writeUsize(states.length);
  for (const state of states) {
    writer.writeU64(state.peer);
    writer.writeI32(state.counter);
    writePostcardValue(writer, state.value);
  }
  return writer.toUint8Array();
}

function decodeAwarenessStates(bytes: Uint8Array): EncodedAwarenessState[] {
  const reader = new PostcardReader(bytes);
  const states = reader.readArray((input) => ({
    peer: input.readU64(),
    counter: input.readI32(),
    value: readPostcardValue(input, EPHEMERAL_VALUE_MAX_DEPTH),
  }));
  reader.assertEnd();
  return states;
}

function encodeEphemeralStates(states: readonly EncodedEphemeralState[]): Uint8Array {
  const writer = new PostcardWriter();
  writer.writeUsize(states.length);
  for (const state of states) {
    writer.writeString(state.key);
    writer.writeOption(state.value, (w, v) => writePostcardValue(w, v));
    writer.writeI64(state.timestamp);
  }
  return writer.toUint8Array();
}

function decodeEphemeralStates(bytes: Uint8Array): EncodedEphemeralState[] {
  const reader = new PostcardReader(bytes);
  const states = reader.readArray((input) => ({
    key: input.readString(),
    value: input.readOption((r) => readPostcardValue(r, EPHEMERAL_VALUE_MAX_DEPTH)),
    timestamp: input.readI64(),
  }));
  reader.assertEnd();
  return states;
}

function encodePrimitiveOrLeaf(value: unknown): EncodedLoroValue | undefined {
  if (value === null || value === undefined) return { type: "null" };
  if (typeof value === "boolean") return { type: "bool", value };
  if (typeof value === "number") {
    return Number.isInteger(value) && value >= -(2 ** 53) && value <= 2 ** 53
      ? { type: "i64", value: BigInt(value) }
      : { type: "double", value };
  }
  if (typeof value === "string") {
    return isContainerId(value)
      ? { type: "container", value: parseContainerId(value) }
      : { type: "string", value };
  }
  if (value instanceof Uint8Array) return { type: "binary", value: value.slice() };
  if (typeof value === "object") return undefined;
  throw new TypeError(`unsupported LoroValue type: ${typeof value}`);
}

function valueToEncoded(root: unknown): EncodedLoroValue {
  type Frame =
    | {
        readonly kind: "list";
        readonly source: object;
        readonly items: readonly unknown[];
        readonly out: EncodedLoroValue[];
        index: number;
      }
    | {
        readonly kind: "map";
        readonly source: object;
        readonly entries: readonly (readonly [string, unknown])[];
        readonly out: [string, EncodedLoroValue][];
        index: number;
      };
  const ancestors = new Set<object>();
  const stack: Frame[] = [];
  let pending: unknown = root;
  for (;;) {
    let encoded = encodePrimitiveOrLeaf(pending);
    if (encoded === undefined) {
      const obj = pending as object;
      if (ancestors.has(obj)) {
        throw new RangeError("LoroValue contains a circular reference");
      }
      if (Array.isArray(obj)) {
        if (obj.length === 0) {
          encoded = { type: "list", value: [] };
        } else {
          ancestors.add(obj);
          stack.push({ kind: "list", source: obj, items: obj, out: [], index: 0 });
          pending = obj[0];
          continue;
        }
      } else if (obj instanceof Map) {
        const entries: [string, unknown][] = [];
        for (const [key, item] of obj) {
          if (typeof key !== "string") throw new TypeError("Map keys must be strings");
          entries.push([key, item]);
        }
        if (entries.length === 0) {
          encoded = { type: "map", value: [] };
        } else {
          ancestors.add(obj);
          stack.push({ kind: "map", source: obj, entries, out: [], index: 0 });
          pending = entries[0]![1];
          continue;
        }
      } else {
        const entries = Object.entries(obj as Record<string, unknown>);
        if (entries.length === 0) {
          encoded = { type: "map", value: [] };
        } else {
          ancestors.add(obj);
          stack.push({ kind: "map", source: obj, entries, out: [], index: 0 });
          pending = entries[0]![1];
          continue;
        }
      }
    }
    while (encoded !== undefined) {
      const top = stack.at(-1);
      if (top === undefined) return encoded;
      if (top.kind === "list") {
        top.out.push(encoded);
        top.index += 1;
        if (top.index < top.items.length) {
          pending = top.items[top.index];
          encoded = undefined;
          break;
        }
        stack.pop();
        ancestors.delete(top.source);
        encoded = { type: "list", value: top.out };
      } else {
        const key = top.entries[top.index]![0];
        top.out.push([key, encoded]);
        top.index += 1;
        if (top.index < top.entries.length) {
          pending = top.entries[top.index]![1];
          encoded = undefined;
          break;
        }
        stack.pop();
        ancestors.delete(top.source);
        encoded = { type: "map", value: top.out };
      }
    }
  }
}

function encodedToValue(root: EncodedLoroValue): Value {
  type Frame =
    | {
        readonly kind: "list";
        readonly items: readonly EncodedLoroValue[];
        readonly out: Value[];
        index: number;
      }
    | {
        readonly kind: "map";
        readonly entries: readonly (readonly [string, EncodedLoroValue])[];
        readonly out: [string, Value][];
        index: number;
      };
  const stack: Frame[] = [];
  let pending: EncodedLoroValue = root;
  for (;;) {
    let decoded: Value | undefined;
    switch (pending.type) {
      case "null":
        decoded = null;
        break;
      case "bool":
      case "double":
      case "string":
        decoded = pending.value;
        break;
      case "i64":
        decoded = Number(pending.value);
        break;
      case "binary":
        decoded = pending.value.slice();
        break;
      case "container":
        decoded = formatContainerId(pending.value);
        break;
      case "list":
        if (pending.value.length === 0) {
          decoded = [];
        } else {
          stack.push({ kind: "list", items: pending.value, out: [], index: 0 });
          pending = pending.value[0]!;
          continue;
        }
        break;
      case "map":
        if (pending.value.length === 0) {
          decoded = {};
        } else {
          stack.push({ kind: "map", entries: pending.value, out: [], index: 0 });
          pending = pending.value[0]![1];
          continue;
        }
        break;
    }
    while (decoded !== undefined) {
      const top = stack.at(-1);
      if (top === undefined) return decoded;
      if (top.kind === "list") {
        top.out.push(decoded);
        top.index += 1;
        if (top.index < top.items.length) {
          pending = top.items[top.index]!;
          decoded = undefined;
          break;
        }
        stack.pop();
        decoded = top.out;
      } else {
        const key = top.entries[top.index]![0];
        top.out.push([key, decoded]);
        top.index += 1;
        if (top.index < top.entries.length) {
          pending = top.entries[top.index]![1];
          decoded = undefined;
          break;
        }
        stack.pop();
        decoded = Object.fromEntries(top.out);
      }
    }
  }
}

function assertTimeout(timeout: number): number {
  if (!Number.isFinite(timeout)) throw new TypeError("timeout must be finite");
  return timeout;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
