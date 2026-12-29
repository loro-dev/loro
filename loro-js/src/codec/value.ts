import { readPostcardContainerId, writePostcardContainerId } from "./container-id";
import { decodeAssert } from "./errors";
import { decodePostcard, encodePostcard } from "./internal";
import { PostcardReader, PostcardWriter } from "./postcard";
import type { EncodedLoroValue } from "./types";

export function readPostcardValue(
  reader: PostcardReader,
  maxDepth?: number,
): EncodedLoroValue {
  type Frame =
    | {
        readonly kind: "list";
        readonly total: number;
        readonly items: EncodedLoroValue[];
        readonly depth: number;
      }
    | {
        readonly kind: "map";
        remaining: number;
        readonly entries: [string, EncodedLoroValue][];
        pendingKey: string;
        readonly depth: number;
      };
  const stack: Frame[] = [];
  let currentDepth = 0;
  for (;;) {
    if (maxDepth !== undefined) {
      decodeAssert(
        currentDepth <= maxDepth,
        "postcard LoroValue is too deep",
        reader.input.position,
      );
    }
    const tag = reader.readU32();
    let value: EncodedLoroValue | undefined;
    switch (tag) {
      case 0:
        value = { type: "null" };
        break;
      case 1:
        value = { type: "bool", value: reader.readBool() };
        break;
      case 2:
        value = { type: "double", value: reader.readF64() };
        break;
      case 3:
        value = { type: "i64", value: reader.readI64() };
        break;
      case 4:
        value = { type: "string", value: reader.readString() };
        break;
      case 5: {
        const length = reader.readUsize();
        decodeAssert(
          length <= reader.input.remaining,
          "postcard LoroValue list length exceeds remaining input",
          reader.input.position,
        );
        if (maxDepth !== undefined) {
          decodeAssert(
            currentDepth + 1 <= maxDepth,
            "postcard LoroValue is too deep",
            reader.input.position,
          );
        }
        if (length === 0) {
          value = { type: "list", value: [] };
        } else {
          stack.push({
            kind: "list",
            total: length,
            items: [],
            depth: currentDepth,
          });
          currentDepth += 1;
        }
        break;
      }
      case 6: {
        const length = reader.readUsize();
        decodeAssert(
          length <= Math.floor(reader.input.remaining / 2),
          "postcard LoroValue map length exceeds remaining input",
          reader.input.position,
        );
        if (maxDepth !== undefined) {
          decodeAssert(
            currentDepth + 1 <= maxDepth,
            "postcard LoroValue is too deep",
            reader.input.position,
          );
        }
        if (length === 0) {
          value = { type: "map", value: [] };
        } else {
          stack.push({
            kind: "map",
            remaining: length,
            entries: [],
            pendingKey: reader.readString(),
            depth: currentDepth,
          });
          currentDepth += 1;
        }
        break;
      }
      case 7:
        value = { type: "container", value: readPostcardContainerId(reader) };
        break;
      case 8:
        value = { type: "binary", value: reader.readBytes() };
        break;
      default:
        decodeAssert(
          false,
          "invalid postcard LoroValue discriminant",
          reader.input.position,
        );
    }
    while (value !== undefined) {
      const top = stack.at(-1);
      if (top === undefined) return value;
      if (top.kind === "list") {
        top.items.push(value);
        if (top.items.length < top.total) {
          currentDepth = top.depth + 1;
          value = undefined;
          break;
        }
        stack.pop();
        currentDepth = top.depth;
        value = { type: "list", value: top.items };
      } else {
        top.entries.push([top.pendingKey, value]);
        top.remaining -= 1;
        if (top.remaining > 0) {
          top.pendingKey = reader.readString();
          currentDepth = top.depth + 1;
          value = undefined;
          break;
        }
        stack.pop();
        currentDepth = top.depth;
        value = { type: "map", value: top.entries };
      }
    }
  }
}

export function writePostcardValue(
  writer: PostcardWriter,
  root: EncodedLoroValue,
  maxDepth?: number,
): void {
  type Task =
    | { readonly kind: "value"; readonly value: EncodedLoroValue; readonly depth: number }
    | { readonly kind: "key"; readonly key: string };
  const stack: Task[] = [{ kind: "value", value: root, depth: 0 }];
  while (stack.length > 0) {
    const task = stack.pop()!;
    if (task.kind === "key") {
      writer.writeString(task.key);
      continue;
    }
    const { value, depth } = task;
    if (maxDepth !== undefined && depth > maxDepth) {
      throw new RangeError("postcard LoroValue is too deep");
    }
    switch (value.type) {
      case "null":
        writer.writeU32(0);
        break;
      case "bool":
        writer.writeU32(1);
        writer.writeBool(value.value);
        break;
      case "double":
        writer.writeU32(2);
        writer.writeF64(value.value);
        break;
      case "i64":
        writer.writeU32(3);
        writer.writeI64(value.value);
        break;
      case "string":
        writer.writeU32(4);
        writer.writeString(value.value);
        break;
      case "list":
        if (maxDepth !== undefined && depth + 1 > maxDepth) {
          throw new RangeError("postcard LoroValue is too deep");
        }
        writer.writeU32(5);
        writer.writeUsize(value.value.length);
        for (let index = value.value.length - 1; index >= 0; index -= 1) {
          stack.push({ kind: "value", value: value.value[index]!, depth: depth + 1 });
        }
        break;
      case "map":
        if (maxDepth !== undefined && depth + 1 > maxDepth) {
          throw new RangeError("postcard LoroValue is too deep");
        }
        writer.writeU32(6);
        writer.writeUsize(value.value.length);
        for (let index = value.value.length - 1; index >= 0; index -= 1) {
          const [key, item] = value.value[index]!;
          stack.push({ kind: "value", value: item, depth: depth + 1 });
          stack.push({ kind: "key", key });
        }
        break;
      case "container":
        writer.writeU32(7);
        writePostcardContainerId(writer, value.value);
        break;
      case "binary":
        writer.writeU32(8);
        writer.writeBytes(value.value);
        break;
    }
  }
}

function readValueList(
  reader: PostcardReader,
  lengthErr: string,
  maxDepth?: number,
): EncodedLoroValue[] {
  const length = reader.readUsize();
  decodeAssert(length <= reader.input.remaining, lengthErr, reader.input.position);
  const values: EncodedLoroValue[] = [];
  for (let index = 0; index < length; index += 1) {
    values.push(readPostcardValue(reader, maxDepth));
  }
  return values;
}

function writeValueList(
  writer: PostcardWriter,
  values: readonly EncodedLoroValue[],
  maxDepth?: number,
): void {
  writer.writeUsize(values.length);
  for (const value of values) {
    writePostcardValue(writer, value, maxDepth);
  }
}

function readValueMap(
  reader: PostcardReader,
  lengthErr: string,
  maxDepth?: number,
): [string, EncodedLoroValue][] {
  const length = reader.readUsize();
  decodeAssert(
    length <= Math.floor(reader.input.remaining / 2),
    lengthErr,
    reader.input.position,
  );
  const entries: [string, EncodedLoroValue][] = [];
  for (let index = 0; index < length; index += 1) {
    entries.push([reader.readString(), readPostcardValue(reader, maxDepth)]);
  }
  return entries;
}

function writeValueMap(
  writer: PostcardWriter,
  entries: readonly (readonly [string, EncodedLoroValue])[],
  maxDepth?: number,
): void {
  writer.writeUsize(entries.length);
  for (const [key, value] of entries) {
    writer.writeString(key);
    writePostcardValue(writer, value, maxDepth);
  }
}

export function decodePostcardValue(bytes: Uint8Array): EncodedLoroValue {
  return decodePostcard(bytes, (reader) => readPostcardValue(reader));
}

export function encodePostcardValue(value: EncodedLoroValue): Uint8Array {
  return encodePostcard(value, (writer, item) => writePostcardValue(writer, item));
}

export function readPostcardValues(reader: PostcardReader): EncodedLoroValue[] {
  return readValueList(
    reader,
    "postcard LoroValue vector length exceeds remaining input",
  );
}

export function writePostcardValues(
  writer: PostcardWriter,
  values: readonly EncodedLoroValue[],
): void {
  writeValueList(writer, values);
}

export function decodePostcardValues(bytes: Uint8Array): EncodedLoroValue[] {
  return decodePostcard(bytes, readPostcardValues);
}

export function encodePostcardValues(values: readonly EncodedLoroValue[]): Uint8Array {
  return encodePostcard(values, writePostcardValues);
}

export function readPostcardValueMap(
  reader: PostcardReader,
): [string, EncodedLoroValue][] {
  return readValueMap(reader, "postcard LoroValue map length exceeds remaining input");
}

export function writePostcardValueMap(
  writer: PostcardWriter,
  entries: readonly (readonly [string, EncodedLoroValue])[],
): void {
  writeValueMap(writer, entries);
}

export function decodePostcardValueMap(bytes: Uint8Array): [string, EncodedLoroValue][] {
  return decodePostcard(bytes, readPostcardValueMap);
}

export function encodePostcardValueMap(
  entries: readonly (readonly [string, EncodedLoroValue])[],
): Uint8Array {
  return encodePostcard(entries, writePostcardValueMap);
}
