import { bytesEqual, compareBytes } from "../codec/bytes";
import { compareIds, internIndex, unicodeScalarLength } from "../codec/internal";
import type { Id as CodecId } from "../codec/types";

export { compareBytes, compareIds, internIndex, unicodeScalarLength };

export interface SequenceIdRunLike {
  readonly start: CodecId;
  readonly length: number;
}

export interface WriterLike {
  readonly lamport: number;
  readonly peer: bigint;
}

export function compareLamportPeer(
  leftLamport: number,
  leftPeer: bigint,
  rightLamport: number,
  rightPeer: bigint,
): number {
  if (leftLamport !== rightLamport) {
    return leftLamport < rightLamport ? -1 : 1;
  }
  if (leftPeer < rightPeer) return -1;
  if (leftPeer > rightPeer) return 1;
  return 0;
}

export function compareWriters(left: WriterLike, right: WriterLike): number {
  return compareLamportPeer(left.lamport, left.peer, right.lamport, right.peer);
}

export function sameOptionalId(
  left: CodecId | undefined,
  right: CodecId | undefined,
): boolean {
  if (left === right) return true;
  if (left === undefined || right === undefined) return false;
  return left.peer === right.peer && left.counter === right.counter;
}

export function lowerBound(length: number, goRight: (index: number) => boolean): number {
  let lo = 0;
  let hi = length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (goRight(mid)) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

export function getOrCreate<K, V>(map: Map<K, V>, key: K, create: () => V): V {
  let value = map.get(key);
  if (value === undefined) {
    value = create();
    map.set(key, value);
  }
  return value;
}

export function diffCommonPrefixSuffix<T>(
  current: readonly T[],
  wanted: readonly T[],
  equals: (left: T, right: T) => boolean,
): { readonly prefix: number; readonly suffix: number } {
  let prefix = 0;
  while (
    prefix < current.length &&
    prefix < wanted.length &&
    equals(current[prefix] as T, wanted[prefix] as T)
  ) {
    prefix += 1;
  }
  let suffix = 0;
  while (
    suffix < current.length - prefix &&
    suffix < wanted.length - prefix &&
    equals(
      current[current.length - 1 - suffix] as T,
      wanted[wanted.length - 1 - suffix] as T,
    )
  ) {
    suffix += 1;
  }
  return { prefix, suffix };
}

export function diffUnicodeScalars(
  current: string,
  wanted: string,
): {
  readonly start: number;
  readonly removed: number;
  readonly inserted: string;
} {
  const currentChars = Array.from(current);
  const wantedChars = Array.from(wanted);
  const { prefix, suffix } = diffCommonPrefixSuffix(
    currentChars,
    wantedChars,
    (left, right) => left === right,
  );
  const start = prefix === 0 ? 0 : currentChars.slice(0, prefix).join("").length;
  const removed =
    prefix + suffix === currentChars.length
      ? 0
      : currentChars.slice(prefix, currentChars.length - suffix).join("").length;
  const inserted = wantedChars.slice(prefix, wantedChars.length - suffix).join("");
  return { start, removed, inserted };
}

export function normalizeIdRuns(
  runs: readonly SequenceIdRunLike[],
): { start: CodecId; length: number }[] {
  const sorted = [...runs].sort((left, right) => compareIds(left.start, right.start));
  const output: { start: CodecId; length: number }[] = [];
  for (const run of sorted) {
    const previous = output[output.length - 1];
    if (
      previous !== undefined &&
      previous.start.peer === run.start.peer &&
      run.start.counter <= previous.start.counter + previous.length
    ) {
      previous.length =
        Math.max(
          previous.start.counter + previous.length,
          run.start.counter + run.length,
        ) - previous.start.counter;
    } else {
      output.push({ start: { ...run.start }, length: run.length });
    }
  }
  return output;
}

export interface ValuesEqualOptions {
  readonly isContainer: (value: unknown) => boolean;
  readonly containerEqual?: (left: unknown, right: unknown) => boolean;
  readonly undefinedAsNull?: boolean;
  readonly compareMaps?: boolean;
}

export function deepValuesEqual(
  rawLeft: unknown,
  rawRight: unknown,
  options: ValuesEqualOptions,
): boolean {
  const left = options.undefinedAsNull && rawLeft === undefined ? null : rawLeft;
  const right = options.undefinedAsNull && rawRight === undefined ? null : rawRight;
  if (left === right) return true;
  if (
    left === null ||
    right === null ||
    typeof left !== "object" ||
    typeof right !== "object"
  ) {
    return false;
  }
  if (options.isContainer(left) || options.isContainer(right)) {
    return (
      options.isContainer(left) &&
      options.isContainer(right) &&
      options.containerEqual !== undefined &&
      options.containerEqual(left, right)
    );
  }
  if (left instanceof Uint8Array || right instanceof Uint8Array) {
    return (
      left instanceof Uint8Array && right instanceof Uint8Array && bytesEqual(left, right)
    );
  }
  if (Array.isArray(left) || Array.isArray(right)) {
    if (!Array.isArray(left) || !Array.isArray(right)) return false;
    if (left.length !== right.length) return false;
    for (let index = 0; index < left.length; index += 1) {
      if (!deepValuesEqual(left[index], right[index], options)) return false;
    }
    return true;
  }
  if (options.compareMaps && (left instanceof Map || right instanceof Map)) {
    if (!(left instanceof Map) || !(right instanceof Map)) return false;
    if (left.size !== right.size) return false;
    for (const [key, value] of left) {
      if (!right.has(key) || !deepValuesEqual(value, right.get(key), options)) {
        return false;
      }
    }
    return true;
  }
  const leftObj = left as Record<string, unknown>;
  const rightObj = right as Record<string, unknown>;
  const leftKeys = Object.keys(leftObj);
  if (leftKeys.length !== Object.keys(rightObj).length) return false;
  for (const key of leftKeys) {
    if (
      !Object.hasOwn(rightObj, key) ||
      !deepValuesEqual(leftObj[key], rightObj[key], options)
    ) {
      return false;
    }
  }
  return true;
}

export function appendAll<T>(target: T[], source: readonly T[]): void {
  for (const item of source) {
    target.push(item);
  }
}
