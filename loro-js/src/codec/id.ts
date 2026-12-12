import { ByteReader, ByteWriter } from "./bytes";
import { LoroDecodeError } from "./errors";
import {
  I32_MAX,
  I32_MIN,
  assertEncodeInt,
  assertEncodeU64,
  decodePostcard,
  encodePostcard,
} from "./internal";
import { PostcardReader, PostcardWriter } from "./postcard";
import type { Id } from "./types";

export function decodeChangeBlockKey(bytes: Uint8Array): Id {
  if (bytes.length !== 12) {
    throw new LoroDecodeError("invalid change block key length");
  }
  const reader = new ByteReader(bytes);
  const peer = reader.readU64BE();
  const counter = reader.readU32BE() | 0;
  reader.assertEnd("trailing change block key bytes");
  return { peer, counter };
}

export function encodeChangeBlockKey(id: Id): Uint8Array {
  assertId(id);
  const writer = new ByteWriter(12);
  writer.writeU64BE(id.peer);
  writer.writeU32BE(id.counter >>> 0);
  return writer.toUint8Array();
}

export function readPostcardId(reader: PostcardReader): Id {
  return {
    peer: reader.readU64(),
    counter: reader.readI32(),
  };
}

export function writePostcardId(writer: PostcardWriter, id: Id): void {
  assertId(id);
  writer.writeU64(id.peer);
  writer.writeI32(id.counter);
}

export function decodePostcardId(bytes: Uint8Array): Id {
  return decodePostcard(bytes, readPostcardId);
}

export function encodePostcardId(id: Id): Uint8Array {
  return encodePostcard(id, writePostcardId);
}

export function assertId(id: Id): void {
  assertEncodeU64(id.peer, "peer ID");
  assertEncodeInt(id.counter, I32_MIN, I32_MAX, "ID counter");
}
