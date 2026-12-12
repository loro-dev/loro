import { LoroEncodeError, decodeAssert } from "./errors";
import { PostcardReader, PostcardWriter } from "./postcard";
import type { Id } from "./types";

export const I32_MIN = -0x8000_0000;
export const I32_MAX = 0x7fff_ffff;
export const U32_MAX = 0xffff_ffff;
export const U64_MAX = 0xffff_ffff_ffff_ffffn;

export function assertEncodeInt(
  value: number,
  min: number,
  max: number,
  label: string,
): number {
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw new LoroEncodeError(`${label} is out of range: ${value}`);
  }
  return value;
}

export function assertEncodeU64(value: bigint, label: string): void {
  if (value < 0n || value > U64_MAX) {
    throw new LoroEncodeError(`${label} is out of range: ${value}`);
  }
}

export function checkedDecodeInt(
  value: number,
  min: number,
  max: number,
  message: string,
): number {
  decodeAssert(Number.isSafeInteger(value) && value >= min && value <= max, message);
  return value;
}

export function bigintToIndex(value: bigint, max: number, label: string): number {
  decodeAssert(
    max >= 0 && value >= 0n && value <= BigInt(max),
    `${label} is out of range`,
  );
  return Number(value);
}

export function decodePostcard<T>(
  bytes: Uint8Array,
  read: (reader: PostcardReader) => T,
): T {
  const reader = new PostcardReader(bytes);
  const value = read(reader);
  reader.assertEnd();
  return value;
}

export function encodePostcard<T>(
  value: T,
  write: (writer: PostcardWriter, value: T) => void,
): Uint8Array {
  const writer = new PostcardWriter();
  write(writer, value);
  return writer.toUint8Array();
}

export function compareIds(left: Id, right: Id): number {
  if (left.peer < right.peer) return -1;
  if (left.peer > right.peer) return 1;
  return left.counter - right.counter;
}

export function unicodeScalarLength(value: string): number {
  let length = 0;
  for (let index = 0; index < value.length; index += 1) {
    const codeUnit = value.charCodeAt(index);
    if (
      codeUnit >= 0xd800 &&
      codeUnit <= 0xdbff &&
      index + 1 < value.length &&
      value.charCodeAt(index + 1) >= 0xdc00 &&
      value.charCodeAt(index + 1) <= 0xdfff
    ) {
      index += 1;
    }
    length += 1;
  }
  return length;
}

export function internIndex<T>(values: T[], indices: Map<T, number>, value: T): number {
  const current = indices.get(value);
  if (current !== undefined) return current;
  const index = values.length;
  values.push(value);
  indices.set(value, index);
  return index;
}
