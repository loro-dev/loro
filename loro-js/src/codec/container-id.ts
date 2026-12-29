import { ByteReader, ByteWriter } from "./bytes";
import { LoroDecodeError, LoroEncodeError } from "./errors";
import { assertId } from "./id";
import { assertEncodeInt, decodePostcard, encodePostcard } from "./internal";
import { readUlebNumber, writeUleb128 } from "./leb128";
import { PostcardReader, PostcardWriter } from "./postcard";
import {
  ContainerType,
  type ContainerId,
  type ContainerType as ContainerTypeValue,
  type KnownContainerType,
  type UnknownContainerType,
} from "./types";

const textDecoder = new TextDecoder("utf-8", { fatal: true });
const textEncoder = new TextEncoder();

const RAW_CONTAINER_TYPES: readonly KnownContainerType[] = [
  ContainerType.Map,
  ContainerType.List,
  ContainerType.Text,
  ContainerType.Tree,
  ContainerType.MovableList,
  ContainerType.Counter,
];

const HISTORICAL_CONTAINER_TYPES: readonly KnownContainerType[] = [
  ContainerType.Text,
  ContainerType.Map,
  ContainerType.List,
  ContainerType.MovableList,
  ContainerType.Tree,
  ContainerType.Counter,
];

function containerTypeToTableByte(
  table: readonly KnownContainerType[],
  type: ContainerTypeValue,
): number {
  if (typeof type !== "string") {
    return assertEncodeInt(type.value, 0, 0xff, "unknown container type");
  }
  const index = table.indexOf(type);
  if (index === -1) {
    throw new LoroEncodeError(`unknown container type ${type}`);
  }
  return index;
}

function containerTypeFromTableByte(
  table: readonly KnownContainerType[],
  value: number,
): ContainerTypeValue {
  return table[value] ?? { kind: "unknown", value };
}

export function validateContainerType(type: ContainerTypeValue): void {
  if (typeof type !== "string") {
    if (type.value >= 128 || type.value < RAW_CONTAINER_TYPES.length) {
      throw new LoroDecodeError(
        `Container type Unknown(${type.value}) cannot be preserved in a snapshot`,
      );
    }
  }
}

export function unknownContainerType(value: number): UnknownContainerType {
  assertEncodeInt(value, 0, 0xff, "unknown container type");
  return { kind: "unknown", value };
}

export function containerTypeToRawByte(type: ContainerTypeValue): number {
  return containerTypeToTableByte(RAW_CONTAINER_TYPES, type);
}

export function containerTypeFromRawByte(value: number): ContainerTypeValue {
  return containerTypeFromTableByte(RAW_CONTAINER_TYPES, value);
}

export function containerTypeToHistoricalByte(type: ContainerTypeValue): number {
  return containerTypeToTableByte(HISTORICAL_CONTAINER_TYPES, type);
}

export function containerTypeFromHistoricalByte(value: number): ContainerTypeValue {
  return containerTypeFromTableByte(HISTORICAL_CONTAINER_TYPES, value);
}

export function isValidWireRootContainerName(name: string): boolean {
  return name.length > 0 && !name.includes("/") && !name.includes("\0");
}

export function decodeContainerId(bytes: Uint8Array): ContainerId {
  if (bytes.length === 0) {
    throw new LoroDecodeError("container ID is empty");
  }
  const reader = new ByteReader(bytes);
  const first = reader.readU8();
  const containerType = containerTypeFromRawByte(first & 0x7f);
  if ((first & 0x80) !== 0) {
    const nameOffset = reader.position;
    const length = readUlebNumber(reader, 0x7fff_ffff);
    let name: string;
    try {
      name = textDecoder.decode(reader.readBytes(length));
    } catch (error) {
      if (error instanceof LoroDecodeError) {
        throw error;
      }
      throw new LoroDecodeError("invalid UTF-8 container name", nameOffset);
    }
    reader.assertEnd("trailing root container ID bytes");
    if (!isValidWireRootContainerName(name)) {
      throw new LoroDecodeError("invalid root container name", nameOffset);
    }
    return { kind: "root", name, containerType };
  }
  if (reader.remaining !== 12) {
    throw new LoroDecodeError("invalid normal container ID length", reader.position);
  }
  const peer = reader.readU64LE();
  const counter = reader.readU32LE() | 0;
  reader.assertEnd("trailing normal container ID bytes");
  return { kind: "normal", peer, counter, containerType };
}

export function encodeContainerId(id: ContainerId): Uint8Array {
  const rawType = containerTypeToRawByte(id.containerType);
  if (rawType > 0x7f) {
    throw new LoroEncodeError(`raw container type is out of range: ${rawType}`);
  }
  const writer = new ByteWriter();
  if (id.kind === "root") {
    const name = textEncoder.encode(id.name);
    writer.writeU8(rawType | 0x80);
    writeUleb128(writer, name.length);
    writer.writeBytes(name);
    return writer.toUint8Array();
  }
  assertId(id);
  writer.writeU8(rawType);
  writer.writeU64LE(id.peer);
  writer.writeU32LE(id.counter >>> 0);
  return writer.toUint8Array();
}

export function readPostcardContainerId(reader: PostcardReader): ContainerId {
  const tag = reader.readU32();
  if (tag === 0) {
    const nameOffset = reader.input.position;
    const name = reader.readString();
    if (!isValidWireRootContainerName(name)) {
      throw new LoroDecodeError("invalid root container name", nameOffset);
    }
    const containerType = containerTypeFromHistoricalByte(reader.readU8());
    validateContainerType(containerType);
    return {
      kind: "root",
      name,
      containerType,
    };
  }
  if (tag === 1) {
    const peer = reader.readU64();
    const counter = reader.readI32();
    const containerType = containerTypeFromHistoricalByte(reader.readU8());
    validateContainerType(containerType);
    return {
      kind: "normal",
      peer,
      counter,
      containerType,
    };
  }
  throw new LoroDecodeError("invalid postcard ContainerID tag", reader.input.position);
}

export function writePostcardContainerId(writer: PostcardWriter, id: ContainerId): void {
  if (id.kind === "root") {
    writer.writeU32(0);
    writer.writeString(id.name);
  } else {
    assertId(id);
    writer.writeU32(1);
    writer.writeU64(id.peer);
    writer.writeI32(id.counter);
  }
  writer.writeU8(containerTypeToHistoricalByte(id.containerType));
}

export function decodePostcardContainerId(bytes: Uint8Array): ContainerId {
  return decodePostcard(bytes, readPostcardContainerId);
}

export function encodePostcardContainerId(id: ContainerId): Uint8Array {
  return encodePostcard(id, writePostcardContainerId);
}

export function readPostcardOptionalContainerId(
  reader: PostcardReader,
): ContainerId | undefined {
  const tag = reader.readU32();
  if (tag === 0) {
    return undefined;
  }
  if (tag === 1) {
    return readPostcardContainerId(reader);
  }
  throw new LoroDecodeError(
    "invalid postcard Option<ContainerID> tag",
    reader.input.position,
  );
}

export function writePostcardOptionalContainerId(
  writer: PostcardWriter,
  id: ContainerId | undefined,
): void {
  if (id === undefined) {
    writer.writeU32(0);
    return;
  }
  writer.writeU32(1);
  writePostcardContainerId(writer, id);
}

export function decodePostcardOptionalContainerId(
  bytes: Uint8Array,
): ContainerId | undefined {
  return decodePostcard(bytes, readPostcardOptionalContainerId);
}

export function encodePostcardOptionalContainerId(
  id: ContainerId | undefined,
): Uint8Array {
  return encodePostcard(id, writePostcardOptionalContainerId);
}

export function isKnownContainerType(
  type: ContainerTypeValue,
): type is KnownContainerType {
  return typeof type === "string";
}
