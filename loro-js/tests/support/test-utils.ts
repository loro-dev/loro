import { readFileSync } from "node:fs";

import { expect, vi } from "vitest";

import {
  decodeFastSnapshot,
  decodePostcardVersionVector,
  decodeSstable,
  encodeFastSnapshot,
  encodePostcardVersionVector,
  encodeSstable,
} from "../../src/codec/index";
import * as loroJs from "../../src/index";
import { LoroDoc, type Delta, type Frontiers, type PeerIdInput } from "../../src/index";
import { loadRustReference, type RustReference } from "./rust-reference";

export function makeDoc(peer: PeerIdInput): LoroDoc {
  const doc = new LoroDoc();
  doc.setPeerId(peer);
  return doc;
}

export function makePeers<const T extends readonly PeerIdInput[]>(
  ...peers: T
): { [K in keyof T]: LoroDoc } {
  return peers.map((peer) => makeDoc(peer)) as { [K in keyof T]: LoroDoc };
}

export function exchangeUpdates(from: LoroDoc, to: LoroDoc): void {
  to.import(from.export({ mode: "update", from: to.oplogVersion() }));
}

export function syncDocs(left: LoroDoc, right: LoroDoc): void {
  exchangeUpdates(left, right);
  exchangeUpdates(right, left);
}

export function createFixtureLoader(metaUrl: string): {
  bytes: (relativePath: string) => Uint8Array;
  json: <T = unknown>(relativePath: string) => T;
} {
  return {
    bytes: (relativePath) => new Uint8Array(readFileSync(new URL(relativePath, metaUrl))),
    json: <T = unknown>(relativePath: string) =>
      JSON.parse(readFileSync(new URL(relativePath, metaUrl), "utf8")) as T,
  };
}

export function decodeBase64(value: string): Uint8Array {
  return new Uint8Array(Buffer.from(value, "base64"));
}

export function xorshift32(seed: number): () => number {
  let state = seed | 0;
  return () => {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    return state >>> 0;
  };
}

export function lcg32(seed: number): (limit?: number) => number {
  let state = seed;
  return (limit) => {
    state = (state * 1_103_515_245 + 12_345) % 2_147_483_648;
    return limit === undefined ? state : state % limit;
  };
}

export function applyTextDelta(text: string, delta: readonly Delta<string>[]): string {
  let output = "";
  let cursor = 0;
  for (const item of delta) {
    if ("retain" in item) {
      output += text.slice(cursor, cursor + item.retain);
      cursor += item.retain;
    } else if ("delete" in item) {
      cursor += item.delete;
    } else {
      output += item.insert;
    }
  }
  return output + text.slice(cursor);
}

export function applyListDelta<T>(
  items: readonly T[],
  delta: readonly Delta<readonly T[]>[],
  mapInserted?: (value: T) => T,
): T[] {
  const next: T[] = [];
  let index = 0;
  for (const item of delta) {
    if ("retain" in item) {
      next.push(...items.slice(index, index + item.retain));
      index += item.retain;
    } else if ("delete" in item) {
      index += item.delete;
    } else {
      for (const value of item.insert) {
        next.push(mapInserted ? mapInserted(value) : value);
      }
    }
  }
  next.push(...items.slice(index));
  return next;
}

export function getRuntimeCases(): [string, RustReference][] {
  const rust = loadRustReference();
  const cases: [string, RustReference][] = [["loro.js", loroJs]];
  if (rust !== undefined) cases.push(["loro-crdt", rust]);
  return cases;
}

export function corruptSnapshotVv(bytes: Uint8Array, delta = 1): Uint8Array {
  const snapshot = decodeFastSnapshot(bytes);
  const oplog = decodeSstable(snapshot.oplog).map((entry) => {
    if (entry.key.length !== 2 || entry.key[0] !== 0x76 || entry.key[1] !== 0x76) {
      return entry;
    }
    const version = decodePostcardVersionVector(entry.value).map((id) => ({
      ...id,
      counter: id.counter + delta,
    }));
    return { ...entry, value: encodePostcardVersionVector(version) };
  });
  return encodeFastSnapshot({
    ...snapshot,
    oplog: encodeSstable(oplog, { compression: "none" }),
  });
}

export interface DocObservation {
  readonly value: unknown;
  readonly version: [string, number][];
  readonly frontiers: Frontiers;
  readonly changes: number;
  readonly ops: number;
  readonly shallow: string;
}

export function observeDoc(doc: LoroDoc): DocObservation {
  return {
    value: doc.toJSON(),
    version: [...doc.oplogVersion().toJSON()].sort(([left], [right]) =>
      left.localeCompare(right),
    ),
    frontiers: doc.oplogFrontiers(),
    changes: doc.changeCount(),
    ops: doc.opCount(),
    shallow: JSON.stringify(doc.getShallowValue()),
  };
}

export function assertDocUsable(doc: LoroDoc, listName = "list", withMove = false): void {
  const list = doc.getMovableList(listName);
  const length = list.length;
  list.push("local");
  if (withMove) list.move(0, list.length - 1);
  doc.commit();
  expect(list.length).toBe(length + 1);
  const remote = makeDoc(9);
  remote.import(doc.export({ mode: "snapshot" }));
  remote.getMovableList(listName).push("remote");
  remote.commit();
  exchangeUpdates(remote, doc);
  expect(doc.toJSON()).toEqual(remote.toJSON());
}

export function failOnce<T extends object>(
  target: T,
  method: keyof T,
  failAtCall: number,
  errorMessage = "injected",
): () => void {
  const original = target[method] as (...args: unknown[]) => unknown;
  let calls = 0;
  const spy = vi.spyOn(target, method as never).mockImplementation(function (
    this: unknown,
    ...args: unknown[]
  ) {
    calls += 1;
    if (calls === failAtCall) throw new Error(errorMessage);
    return original.apply(this, args);
  } as never);
  return () => spy.mockRestore();
}

export function shrinkArray<T>(
  items: readonly T[],
  stillFails: (candidate: T[]) => boolean,
): T[] {
  let current = [...items];
  let chunk = Math.max(1, Math.floor(current.length / 2));
  while (chunk >= 1 && current.length > 0) {
    let shrunk = false;
    for (let start = 0; start < current.length; start += chunk) {
      const candidate = [...current.slice(0, start), ...current.slice(start + chunk)];
      if (stillFails(candidate)) {
        current = candidate;
        shrunk = true;
        break;
      }
    }
    if (!shrunk) {
      if (chunk === 1) break;
      chunk = Math.floor(chunk / 2);
    }
  }
  return current;
}
