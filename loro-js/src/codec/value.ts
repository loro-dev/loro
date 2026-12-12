import { readPostcardContainerId, writePostcardContainerId } from "./container-id";
import { decodeAssert } from "./errors";
import { decodePostcard, encodePostcard } from "./internal";
import { PostcardReader, PostcardWriter } from "./postcard";
import type { EncodedLoroValue } from "./types";

const MAX_VALUE_DEPTH = 1024;

export function readPostcardValue(reader: PostcardReader, depth = 0): EncodedLoroValue {
  decodeAssert(
    depth <= MAX_VALUE_DEPTH,
    "postcard LoroValue is too deep",
    reader.input.position,
  );
  const tag = reader.readU32();
  switch (tag) {
    case 0:
      return { type: "null" };
    case 1:
      return { type: "bool", value: reader.readBool() };
    case 2:
      return { type: "double", value: reader.readF64() };
    case 3:
      return { type: "i64", value: reader.readI64() };
    case 4:
      return { type: "string", value: reader.readString() };
    case 5:
      return {
        type: "list",
        value: readValueList(
          reader,
          depth + 1,
          "postcard LoroValue list length exceeds remaining input",
        ),
      };
    case 6:
      return {
        type: "map",
        value: readValueMap(
          reader,
          depth + 1,
          "postcard LoroValue map length exceeds remaining input",
        ),
      };
    case 7:
      return { type: "container", value: readPostcardContainerId(reader) };
    case 8:
      return { type: "binary", value: reader.readBytes() };
    default:
      decodeAssert(
        false,
        "invalid postcard LoroValue discriminant",
        reader.input.position,
      );
  }
}

export function writePostcardValue(
  writer: PostcardWriter,
  value: EncodedLoroValue,
  depth = 0,
): void {
  if (depth > MAX_VALUE_DEPTH) {
    throw new RangeError("postcard LoroValue is too deep");
  }
  switch (value.type) {
    case "null":
      writer.writeU32(0);
      return;
    case "bool":
      writer.writeU32(1);
      writer.writeBool(value.value);
      return;
    case "double":
      writer.writeU32(2);
      writer.writeF64(value.value);
      return;
    case "i64":
      writer.writeU32(3);
      writer.writeI64(value.value);
      return;
    case "string":
      writer.writeU32(4);
      writer.writeString(value.value);
      return;
    case "list":
      writer.writeU32(5);
      writeValueList(writer, value.value, depth + 1);
      return;
    case "map":
      writer.writeU32(6);
      writeValueMap(writer, value.value, depth + 1);
      return;
    case "container":
      writer.writeU32(7);
      writePostcardContainerId(writer, value.value);
      return;
    case "binary":
      writer.writeU32(8);
      writer.writeBytes(value.value);
  }
}

function readValueList(
  reader: PostcardReader,
  depth: number,
  lengthErr: string,
): EncodedLoroValue[] {
  const length = reader.readUsize();
  decodeAssert(length <= reader.input.remaining, lengthErr, reader.input.position);
  const values: EncodedLoroValue[] = [];
  for (let index = 0; index < length; index += 1) {
    values.push(readPostcardValue(reader, depth));
  }
  return values;
}

function writeValueList(
  writer: PostcardWriter,
  values: readonly EncodedLoroValue[],
  depth: number,
): void {
  writer.writeUsize(values.length);
  for (const value of values) {
    writePostcardValue(writer, value, depth);
  }
}

function readValueMap(
  reader: PostcardReader,
  depth: number,
  lengthErr: string,
): [string, EncodedLoroValue][] {
  const length = reader.readUsize();
  decodeAssert(
    length <= Math.floor(reader.input.remaining / 2),
    lengthErr,
    reader.input.position,
  );
  const entries: [string, EncodedLoroValue][] = [];
  for (let index = 0; index < length; index += 1) {
    entries.push([reader.readString(), readPostcardValue(reader, depth)]);
  }
  return entries;
}

function writeValueMap(
  writer: PostcardWriter,
  entries: readonly (readonly [string, EncodedLoroValue])[],
  depth: number,
): void {
  writer.writeUsize(entries.length);
  for (const [key, value] of entries) {
    writer.writeString(key);
    writePostcardValue(writer, value, depth);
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
    0,
    "postcard LoroValue vector length exceeds remaining input",
  );
}

export function writePostcardValues(
  writer: PostcardWriter,
  values: readonly EncodedLoroValue[],
): void {
  writeValueList(writer, values, 0);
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
  return readValueMap(reader, 0, "postcard LoroValue map length exceeds remaining input");
}

export function writePostcardValueMap(
  writer: PostcardWriter,
  entries: readonly (readonly [string, EncodedLoroValue])[],
): void {
  writeValueMap(writer, entries, 0);
}

export function decodePostcardValueMap(bytes: Uint8Array): [string, EncodedLoroValue][] {
  return decodePostcard(bytes, readPostcardValueMap);
}

export function encodePostcardValueMap(
  entries: readonly (readonly [string, EncodedLoroValue])[],
): Uint8Array {
  return encodePostcard(entries, writePostcardValueMap);
}
