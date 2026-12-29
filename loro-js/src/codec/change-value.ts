import { ByteReader, ByteWriter } from "./bytes";
import { containerTypeFromRawByte, validateContainerType } from "./container-id";
import { LoroDecodeError, LoroEncodeError, decodeAssert } from "./errors";
import { I32_MAX, I32_MIN, assertEncodeInt } from "./internal";
import { readSleb128, readUleb128, writeSleb128, writeUleb128 } from "./leb128";

const textDecoder = new TextDecoder("utf-8", { fatal: true });
const textEncoder = new TextEncoder();
const MAX_COLLECTION_LENGTH = 10_000_000;

export type ChangeLoroValue =
  | { readonly type: "null" }
  | { readonly type: "bool"; readonly value: boolean }
  | { readonly type: "i64"; readonly value: bigint }
  | { readonly type: "double"; readonly value: number }
  | { readonly type: "string"; readonly value: string }
  | { readonly type: "binary"; readonly value: Uint8Array }
  | { readonly type: "list"; readonly value: readonly ChangeLoroValue[] }
  | {
      readonly type: "map";
      readonly value: readonly (readonly [bigint, ChangeLoroValue])[];
    }
  | { readonly type: "container-type"; readonly value: number };

export type ChangeValue =
  | { readonly type: "null" }
  | { readonly type: "bool"; readonly value: boolean }
  | { readonly type: "i64"; readonly value: bigint }
  | { readonly type: "double"; readonly value: number }
  | { readonly type: "string"; readonly value: string }
  | { readonly type: "binary"; readonly value: Uint8Array }
  | { readonly type: "container-index"; readonly value: bigint }
  | { readonly type: "delete-once" }
  | { readonly type: "delete-sequence" }
  | { readonly type: "delta-int"; readonly value: number }
  | { readonly type: "loro-value"; readonly value: ChangeLoroValue }
  | {
      readonly type: "mark-start";
      readonly info: number;
      readonly length: bigint;
      readonly keyIndex: bigint;
      readonly value: ChangeLoroValue;
    }
  | {
      readonly type: "tree-move";
      readonly targetIndex: bigint;
      readonly parentIsNull: boolean;
      readonly position: bigint;
      readonly parentIndex: bigint | undefined;
    }
  | {
      readonly type: "list-move";
      readonly from: bigint;
      readonly fromPeerIndex: bigint;
      readonly lamport: bigint;
    }
  | {
      readonly type: "list-set";
      readonly peerIndex: bigint;
      readonly lamport: number;
      readonly value: ChangeLoroValue;
    }
  | {
      readonly type: "raw-tree-move";
      readonly subjectPeerIndex: bigint;
      readonly subjectCounter: number;
      readonly positionIndex: bigint;
      readonly parentIsNull: boolean;
      readonly parentPeerIndex: bigint;
      readonly parentCounter: number;
    }
  | { readonly type: "future"; readonly tag: number; readonly data: Uint8Array };

export interface EncodedChangeValueContent {
  readonly tag: number;
  readonly bytes: Uint8Array;
}

export function decodeChangeValue(bytes: Uint8Array): ChangeValue {
  const reader = new ByteReader(bytes);
  const tag = reader.readU8();
  const [value, remaining] = decodeChangeValueContent(tag, bytes.subarray(1));
  decodeAssert(remaining.length === 0, "trailing change value bytes");
  return value;
}

export function decodeChangeValueContent(
  tag: number,
  bytes: Uint8Array,
): [ChangeValue, Uint8Array] {
  const reader = new ByteReader(bytes);
  const kind = tag & 0x7f;
  let value: ChangeValue;
  switch (kind) {
    case 0:
      value = { type: "null" };
      break;
    case 1:
      value = { type: "bool", value: true };
      break;
    case 2:
      value = { type: "bool", value: false };
      break;
    case 3:
      value = { type: "i64", value: readSleb128(reader) };
      break;
    case 4:
      value = { type: "double", value: readF64BE(reader) };
      break;
    case 5:
      value = { type: "string", value: readUtf8(reader) };
      break;
    case 6:
      value = { type: "binary", value: readLengthPrefixedBytes(reader) };
      break;
    case 7:
      value = { type: "container-index", value: readUleb128(reader) };
      break;
    case 8:
      value = { type: "delete-once" };
      break;
    case 9:
      value = { type: "delete-sequence" };
      break;
    case 10: {
      const integer = readSleb128(reader);
      decodeAssert(
        integer >= -0x8000_0000n && integer <= 0x7fff_ffffn,
        "change delta integer is out of range",
      );
      value = { type: "delta-int", value: Number(integer) };
      break;
    }
    case 11:
      value = { type: "loro-value", value: readChangeLoroValue(reader) };
      break;
    case 12:
      value = {
        type: "mark-start",
        info: reader.readU8(),
        length: readUleb128(reader),
        keyIndex: readUleb128(reader),
        value: readChangeLoroValue(reader),
      };
      break;
    case 13: {
      const targetIndex = readUleb128(reader);
      const parentIsNull = reader.readU8() !== 0;
      const position = readUleb128(reader);
      value = {
        type: "tree-move",
        targetIndex,
        parentIsNull,
        position,
        parentIndex: parentIsNull ? undefined : readUleb128(reader),
      };
      break;
    }
    case 14:
      value = {
        type: "list-move",
        from: readUleb128(reader),
        fromPeerIndex: readUleb128(reader),
        lamport: readUleb128(reader),
      };
      break;
    case 15: {
      const peerIndex = readUleb128(reader);
      const lamport = readUleb128(reader);
      decodeAssert(lamport <= 0xffff_ffffn, "list-set lamport is out of range");
      value = {
        type: "list-set",
        peerIndex,
        lamport: Number(lamport),
        value: readChangeLoroValue(reader),
      };
      break;
    }
    case 16: {
      const subjectPeerIndex = readUleb128(reader);
      const subjectCounter = readNonnegativeI32(reader, "tree subject counter");
      const positionIndex = readUleb128(reader);
      const parentIsNull = reader.readU8() !== 0;
      const parentPeerIndex = parentIsNull ? 0n : readUleb128(reader);
      const parentCounter = parentIsNull
        ? 0
        : readNonnegativeI32(reader, "tree parent counter");
      value = {
        type: "raw-tree-move",
        subjectPeerIndex,
        subjectCounter,
        positionIndex,
        parentIsNull,
        parentPeerIndex,
        parentCounter,
      };
      break;
    }
    default:
      value = { type: "future", tag, data: readLengthPrefixedBytes(reader) };
  }
  return [value, bytes.subarray(reader.position)];
}

export function encodeChangeValue(value: ChangeValue): Uint8Array {
  const encoded = encodeChangeValueContent(value);
  const writer = new ByteWriter(encoded.bytes.length + 1);
  writer.writeU8(encoded.tag);
  writer.writeBytes(encoded.bytes);
  return writer.toUint8Array();
}

export function encodeChangeValueContent(value: ChangeValue): EncodedChangeValueContent {
  const writer = new ByteWriter();
  let tag: number;
  switch (value.type) {
    case "null":
      tag = 0;
      break;
    case "bool":
      tag = value.value ? 1 : 2;
      break;
    case "i64":
      tag = 3;
      writeSleb128(writer, value.value);
      break;
    case "double":
      tag = 4;
      writeF64BE(writer, value.value);
      break;
    case "string":
      tag = 5;
      writeUtf8(writer, value.value);
      break;
    case "binary":
      tag = 6;
      writeLengthPrefixedBytes(writer, value.value);
      break;
    case "container-index":
      tag = 7;
      writeUleb128(writer, value.value);
      break;
    case "delete-once":
      tag = 8;
      break;
    case "delete-sequence":
      tag = 9;
      break;
    case "delta-int":
      tag = 10;
      assertEncodeInt(value.value, I32_MIN, I32_MAX, "delta integer");
      writeSleb128(writer, value.value);
      break;
    case "loro-value":
      tag = 11;
      writeChangeLoroValue(writer, value.value);
      break;
    case "mark-start":
      tag = 12;
      writer.writeU8(value.info);
      writeUleb128(writer, value.length);
      writeUleb128(writer, value.keyIndex);
      writeChangeLoroValue(writer, value.value);
      break;
    case "tree-move":
      tag = 13;
      writeUleb128(writer, value.targetIndex);
      writer.writeU8(value.parentIsNull ? 1 : 0);
      writeUleb128(writer, value.position);
      if (!value.parentIsNull) {
        if (value.parentIndex === undefined) {
          throw new LoroEncodeError("tree move lacks its parent index");
        }
        writeUleb128(writer, value.parentIndex);
      }
      break;
    case "list-move":
      tag = 14;
      writeUleb128(writer, value.from);
      writeUleb128(writer, value.fromPeerIndex);
      writeUleb128(writer, value.lamport);
      break;
    case "list-set":
      tag = 15;
      writeUleb128(writer, value.peerIndex);
      writeUleb128(writer, value.lamport);
      writeChangeLoroValue(writer, value.value);
      break;
    case "raw-tree-move":
      tag = 16;
      writeUleb128(writer, value.subjectPeerIndex);
      writeUleb128(
        writer,
        assertEncodeInt(value.subjectCounter, 0, I32_MAX, "tree subject counter"),
      );
      writeUleb128(writer, value.positionIndex);
      writer.writeU8(value.parentIsNull ? 1 : 0);
      if (!value.parentIsNull) {
        writeUleb128(writer, value.parentPeerIndex);
        writeUleb128(
          writer,
          assertEncodeInt(value.parentCounter, 0, I32_MAX, "tree parent counter"),
        );
      }
      break;
    case "future":
      tag = value.tag;
      if (!Number.isSafeInteger(tag) || tag < 0 || tag > 0xff || (tag & 0x7f) <= 16) {
        throw new LoroEncodeError(`invalid future change value tag: ${tag}`);
      }
      writeLengthPrefixedBytes(writer, value.data);
  }
  return { tag, bytes: writer.toUint8Array() };
}

// Decoded byte-sized integers (common in number lists) share immutable values.
const SMALL_I64_VALUES: readonly ChangeLoroValue[] = Array.from(
  { length: 256 },
  (_, value) => Object.freeze({ type: "i64", value: BigInt(value) }) as ChangeLoroValue,
);

export function readChangeLoroValue(reader: ByteReader): ChangeLoroValue {
  type Frame =
    | {
        readonly kind: "list";
        readonly remaining: number;
        readonly items: ChangeLoroValue[];
      }
    | {
        readonly kind: "map";
        remaining: number;
        readonly entries: [bigint, ChangeLoroValue][];
        pendingKey: bigint | undefined;
      };
  const stack: Frame[] = [];
  let remainingSlots = reader.remaining;
  for (;;) {
    const kind = reader.readU8();
    let value: ChangeLoroValue | undefined;
    switch (kind) {
      case 0:
        value = { type: "null" };
        break;
      case 1:
        value = { type: "bool", value: true };
        break;
      case 2:
        value = { type: "bool", value: false };
        break;
      case 3: {
        const num = readSleb128(reader);
        value =
          num >= 0n && num < 256n
            ? SMALL_I64_VALUES[Number(num)]!
            : { type: "i64", value: num };
        break;
      }
      case 4:
        value = { type: "double", value: readF64BE(reader) };
        break;
      case 5:
        value = { type: "string", value: readUtf8(reader) };
        break;
      case 6:
        value = { type: "binary", value: readLengthPrefixedBytes(reader) };
        break;
      case 7: {
        const length = readCollectionLength(reader);
        decodeAssert(
          length <= reader.remaining && length <= remainingSlots,
          "change LoroValue list length exceeds input",
        );
        remainingSlots -= length;
        if (length === 0) {
          value = { type: "list", value: [] };
        } else {
          stack.push({
            kind: "list",
            remaining: length,
            items: [],
          });
        }
        break;
      }
      case 8: {
        const length = readCollectionLength(reader);
        decodeAssert(
          length <= Math.floor(reader.remaining / 2) && length * 2 <= remainingSlots,
          "change LoroValue map length exceeds input",
        );
        remainingSlots -= length * 2;
        if (length === 0) {
          value = { type: "map", value: [] };
        } else {
          const firstKey = readUleb128(reader);
          stack.push({
            kind: "map",
            remaining: length,
            entries: [],
            pendingKey: firstKey,
          });
        }
        break;
      }
      case 9: {
        const rawType = reader.readU8();
        validateContainerType(containerTypeFromRawByte(rawType));
        value = { type: "container-type", value: rawType };
        break;
      }
      default:
        throw new LoroDecodeError("invalid change LoroValue kind", reader.position - 1);
    }
    while (value !== undefined) {
      const top = stack.at(-1);
      if (top === undefined) return value;
      if (top.kind === "list") {
        top.items.push(value);
        if (top.items.length < top.remaining) {
          value = undefined;
          break;
        }
        stack.pop();
        value = { type: "list", value: top.items };
      } else {
        top.entries.push([top.pendingKey!, value]);
        top.remaining -= 1;
        if (top.remaining > 0) {
          top.pendingKey = readUleb128(reader);
          value = undefined;
          break;
        }
        stack.pop();
        value = { type: "map", value: top.entries };
      }
    }
  }
}

export function writeChangeLoroValue(writer: ByteWriter, root: ChangeLoroValue): void {
  type Task =
    | { readonly kind: "value"; readonly value: ChangeLoroValue }
    | { readonly kind: "key"; readonly keyIndex: bigint };
  const stack: Task[] = [{ kind: "value", value: root }];
  while (stack.length > 0) {
    const task = stack.pop()!;
    if (task.kind === "key") {
      writeUleb128(writer, task.keyIndex);
      continue;
    }
    const { value } = task;
    switch (value.type) {
      case "null":
        writer.writeU8(0);
        break;
      case "bool":
        writer.writeU8(value.value ? 1 : 2);
        break;
      case "i64":
        writer.writeU8(3);
        writeSleb128(writer, value.value);
        break;
      case "double":
        writer.writeU8(4);
        writeF64BE(writer, value.value);
        break;
      case "string":
        writer.writeU8(5);
        writeUtf8(writer, value.value);
        break;
      case "binary":
        writer.writeU8(6);
        writeLengthPrefixedBytes(writer, value.value);
        break;
      case "list": {
        writer.writeU8(7);
        assertCollectionLength(value.value.length);
        writeUleb128(writer, value.value.length);
        for (let index = value.value.length - 1; index >= 0; index -= 1) {
          stack.push({ kind: "value", value: value.value[index]! });
        }
        break;
      }
      case "map": {
        writer.writeU8(8);
        assertCollectionLength(value.value.length);
        writeUleb128(writer, value.value.length);
        for (let index = value.value.length - 1; index >= 0; index -= 1) {
          const [keyIndex, item] = value.value[index]!;
          stack.push({ kind: "value", value: item });
          stack.push({ kind: "key", keyIndex });
        }
        break;
      }
      case "container-type":
        writer.writeU8(9);
        writer.writeU8(value.value);
        break;
    }
  }
}

function readCollectionLength(reader: ByteReader): number {
  const value = readUleb128(reader, BigInt(MAX_COLLECTION_LENGTH));
  return Number(value);
}

function readNonnegativeI32(reader: ByteReader, label: string): number {
  const value = readUleb128(reader, 0x7fff_ffffn);
  decodeAssert(value <= 0x7fff_ffffn, `${label} is out of range`);
  return Number(value);
}

function readUtf8(reader: ByteReader): string {
  const offset = reader.position;
  const bytes = readLengthPrefixedBytes(reader);
  try {
    return textDecoder.decode(bytes);
  } catch {
    throw new LoroDecodeError("invalid UTF-8 change value", offset);
  }
}

function writeUtf8(writer: ByteWriter, value: string): void {
  writeLengthPrefixedBytes(writer, textEncoder.encode(value));
}

function readLengthPrefixedBytes(reader: ByteReader): Uint8Array {
  const length = readUleb128(reader, 0x7fff_ffffn);
  return reader.readBytes(Number(length));
}

function writeLengthPrefixedBytes(writer: ByteWriter, value: Uint8Array): void {
  writeUleb128(writer, value.length);
  writer.writeBytes(value);
}

function readF64BE(reader: ByteReader): number {
  const bytes = reader.readBytes(8);
  return new DataView(bytes.buffer, bytes.byteOffset, 8).getFloat64(0, false);
}

function writeF64BE(writer: ByteWriter, value: number): void {
  const bytes = new Uint8Array(8);
  new DataView(bytes.buffer).setFloat64(0, value, false);
  writer.writeBytes(bytes);
}

function assertCollectionLength(length: number): void {
  if (!Number.isSafeInteger(length) || length < 0 || length > MAX_COLLECTION_LENGTH) {
    throw new LoroEncodeError(`change value collection is too large: ${length}`);
  }
}
