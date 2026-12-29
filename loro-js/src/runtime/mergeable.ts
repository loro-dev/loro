import {
  containerTypeFromRawByte,
  containerTypeToRawByte,
  encodeContainerId,
  isValidWireRootContainerName,
} from "../codec/container-id";
import {
  ContainerType,
  type ContainerId,
  type ContainerType as CodecContainerType,
} from "../codec/types";

const textEncoder = new TextEncoder();
const MERGEABLE_PREFIX = "🤝:";
const MARKER_MAGIC = Uint8Array.of(0, 0x4c, 0x4d, 1);
const MARKER_DOMAIN = textEncoder.encode("loro.mergeable.marker.v1");
export const MAX_MERGEABLE_ANCESTOR_NAME_BYTES = 1 << 20;

export function newMergeableContainerId(
  parent: ContainerId,
  key: string,
  containerType: CodecContainerType,
): ContainerId {
  if (!canBeMergeableParent(parent)) {
    throw new TypeError("mergeable child parent must be a valid map container");
  }
  const existingPayload = mergeablePayloadForParent(parent);
  const parentPayload =
    existingPayload !== undefined
      ? existingPayload
      : parent.kind === "root"
        ? `$${escapeSegment(parent.name)}`
        : `@${parent.peer.toString(36)}:${signedBase36(parent.counter)}`;
  return {
    kind: "root",
    name: `${MERGEABLE_PREFIX}${parentPayload}>${escapeSegment(key)}`,
    containerType,
  };
}

export function mergeableMarker(
  parent: ContainerId,
  key: string,
  containerType: CodecContainerType,
): Uint8Array {
  const rawType = containerTypeToRawByte(containerType);
  const input = [
    ...MARKER_DOMAIN,
    ...lengthPrefixed(encodeContainerId(parent)),
    ...lengthPrefixed(textEncoder.encode(key)),
    rawType,
  ];
  const digest = crc32(Uint8Array.from(input)) & 0x00ff_ffff;
  return Uint8Array.of(
    ...MARKER_MAGIC,
    rawType,
    (digest >>> 16) & 0xff,
    (digest >>> 8) & 0xff,
    digest & 0xff,
  );
}

export function parseMergeableMarker(
  parent: ContainerId,
  key: string,
  value: unknown,
): CodecContainerType | undefined {
  if (!(value instanceof Uint8Array) || value.length !== 8) return undefined;
  if (!MARKER_MAGIC.every((byte, index) => value[index] === byte)) return undefined;
  const type = containerTypeFromRawByte(value[4]!);
  if (typeof type !== "string") return undefined;
  const expected = mergeableMarker(parent, key, type);
  if (!expected.every((byte, index) => value[index] === byte)) return undefined;
  return canBeMergeableParent(parent) ? type : undefined;
}

export function isMergeableContainerId(id: ContainerId): boolean {
  if (id.kind !== "root" || !id.name.startsWith(MERGEABLE_PREFIX)) return false;
  return validateMergeablePayload(id.name.slice(MERGEABLE_PREFIX.length));
}

export function parseMergeableContainerId(
  id: ContainerId,
): { parent: ContainerId; key: string; containerType: CodecContainerType } | undefined {
  if (id.kind !== "root" || !id.name.startsWith(MERGEABLE_PREFIX)) return undefined;
  const payload = id.name.slice(MERGEABLE_PREFIX.length);
  if (!validateMergeablePayload(payload)) return undefined;
  const separator = findLastMergeableSeparator(payload);
  if (separator === undefined) return undefined;
  const parentPayload = payload.slice(0, separator);
  const key = decodeMergeableSegment(payload.slice(separator + 1));
  if (key === undefined) return undefined;
  let parent: ContainerId | undefined;
  if (findLastMergeableSeparator(parentPayload) !== undefined) {
    parent = {
      kind: "root",
      name: `${MERGEABLE_PREFIX}${parentPayload}`,
      containerType: ContainerType.Map,
    };
  } else {
    const parentSegment = decodeMergeableSegment(parentPayload);
    if (parentSegment !== undefined) parent = parseMergeableBaseParent(parentSegment);
  }
  if (parent === undefined) return undefined;
  return { parent, key, containerType: id.containerType };
}

function mergeablePayloadForParent(parent: ContainerId): string | undefined {
  if (
    parent.kind !== "root" ||
    parent.containerType !== ContainerType.Map ||
    !parent.name.startsWith(MERGEABLE_PREFIX)
  ) {
    return undefined;
  }
  const payload = parent.name.slice(MERGEABLE_PREFIX.length);
  return validateMergeablePayload(payload) ? payload : undefined;
}

function canBeMergeableParent(parent: ContainerId): boolean {
  if (parent.containerType !== ContainerType.Map) return false;
  if (parent.kind === "normal") return true;
  if (parent.name.startsWith(MERGEABLE_PREFIX)) {
    const payload = parent.name.slice(MERGEABLE_PREFIX.length);
    return (
      validateMergeablePayload(payload) &&
      mergeableAncestorNameBytes(payload) + utf8ByteLength(parent.name) <=
        MAX_MERGEABLE_ANCESTOR_NAME_BYTES
    );
  }
  return isValidWireRootContainerName(parent.name);
}

function validateMergeablePayload(payload: string): boolean {
  const separator = findFirstMergeableSeparator(payload);
  if (separator === undefined) return false;
  if (!validateMergeableBaseParent(payload.slice(0, separator))) return false;
  if (!scanMergeableEscaped(payload.slice(separator + 1), true)) return false;
  return mergeableAncestorNameBytes(payload) <= MAX_MERGEABLE_ANCESTOR_NAME_BYTES;
}

function mergeableAncestorNameBytes(payload: string): number {
  const prefixBytes = utf8ByteLength(MERGEABLE_PREFIX);
  let total = 0;
  let seenFirst = false;
  scanMergeableSeparators(payload, (index) => {
    if (seenFirst) {
      total += prefixBytes + utf8ByteLength(payload.slice(0, index));
      if (total > MAX_MERGEABLE_ANCESTOR_NAME_BYTES) return false;
    } else {
      seenFirst = true;
    }
    return true;
  });
  return total;
}

function validateMergeableBaseParent(segment: string): boolean {
  if (segment.startsWith("$")) {
    const name = segment.slice(1);
    if (name.length === 0 || name.startsWith(MERGEABLE_PREFIX)) return false;
    return scanMergeableEscaped(name, false);
  }
  if (segment.startsWith("@")) {
    const rest = segment.slice(1);
    const colon = rest.indexOf(":");
    if (colon === -1) return false;
    return (
      parseU64Base36(rest.slice(0, colon)) !== undefined &&
      parseI32Base36(rest.slice(colon + 1)) !== undefined
    );
  }
  return false;
}

function parseMergeableBaseParent(segment: string): ContainerId | undefined {
  if (segment.startsWith("$")) {
    const name = segment.slice(1);
    if (!isValidWireRootContainerName(name) || name.startsWith(MERGEABLE_PREFIX)) {
      return undefined;
    }
    return { kind: "root", name, containerType: ContainerType.Map };
  }
  if (segment.startsWith("@")) {
    const rest = segment.slice(1);
    const colon = rest.indexOf(":");
    if (colon === -1) return undefined;
    const peer = parseU64Base36(rest.slice(0, colon));
    const counter = parseI32Base36(rest.slice(colon + 1));
    if (peer === undefined || counter === undefined) return undefined;
    return { kind: "normal", peer, counter, containerType: ContainerType.Map };
  }
  return undefined;
}

function scanMergeableSeparators(
  payload: string,
  onSep: (index: number) => boolean,
): boolean {
  let escaped = false;
  for (let index = 0; index < payload.length; index += 1) {
    const ch = payload[index]!;
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === "\\") {
      escaped = true;
    } else if (ch === ">" && !onSep(index)) {
      return true;
    }
  }
  return !escaped;
}

function findFirstMergeableSeparator(payload: string): number | undefined {
  let first: number | undefined;
  scanMergeableSeparators(payload, (index) => {
    first = index;
    return false;
  });
  return first;
}

function findLastMergeableSeparator(payload: string): number | undefined {
  let last: number | undefined;
  const ok = scanMergeableSeparators(payload, (index) => {
    last = index;
    return true;
  });
  return ok ? last : undefined;
}

function scanMergeableEscaped(
  value: string,
  allowSlashNulEscapes: boolean,
  onChar?: (ch: string) => void,
): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const ch = value[index]!;
    if (ch === "\\") {
      index += 1;
      if (index >= value.length) return false;
      const next = value[index]!;
      let decoded: string;
      if (next === "\\") decoded = "\\";
      else if (next === ">") decoded = ">";
      else if (next === "s" && allowSlashNulEscapes) decoded = "/";
      else if (next === "0" && allowSlashNulEscapes) decoded = "\0";
      else return false;
      onChar?.(decoded);
    } else if (ch === "/" || ch === "\0") {
      return false;
    } else {
      onChar?.(ch);
    }
  }
  return true;
}

function decodeMergeableSegment(segment: string): string | undefined {
  let out = "";
  const ok = scanMergeableEscaped(segment, true, (ch) => {
    out += ch;
  });
  return ok ? out : undefined;
}

const U64_MAX = 0xffff_ffff_ffff_ffffn;

function parseU64Base36(s: string): bigint | undefined {
  if (s.length === 0 || (s.length > 1 && s.startsWith("0"))) return undefined;
  let value = 0n;
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i);
    let digit: number;
    if (code >= 0x30 && code <= 0x39) digit = code - 0x30;
    else if (code >= 0x61 && code <= 0x7a) digit = code - 0x61 + 10;
    else return undefined;
    value = value * 36n + BigInt(digit);
    if (value > U64_MAX) return undefined;
  }
  return value;
}

function parseI32Base36(s: string): number | undefined {
  if (s.startsWith("-")) {
    const value = parseU64Base36(s.slice(1));
    if (value === undefined || value === 0n || value > 0x8000_0000n) return undefined;
    return -Number(value);
  }
  const value = parseU64Base36(s);
  if (value === undefined || value > 0x7fff_ffffn) return undefined;
  return Number(value);
}

function utf8ByteLength(value: string): number {
  return textEncoder.encode(value).byteLength;
}

function escapeSegment(value: string): string {
  let output = "";
  for (const character of value) {
    if (character === "\\") output += "\\\\";
    else if (character === ">") output += "\\>";
    else if (character === "/") output += "\\s";
    else if (character === "\0") output += "\\0";
    else output += character;
  }
  return output;
}

function signedBase36(value: number): string {
  return value < 0 ? `-${(-value).toString(36)}` : value.toString(36);
}

function lengthPrefixed(value: Uint8Array): number[] {
  const output: number[] = [];
  let length = value.length;
  do {
    let byte = length & 0x7f;
    length = Math.floor(length / 0x80);
    if (length > 0) byte |= 0x80;
    output.push(byte);
  } while (length > 0);
  output.push(...value);
  return output;
}

function crc32(bytes: Uint8Array): number {
  let crc = 0xffff_ffff;
  for (const byte of bytes) {
    crc = (crc ^ byte) >>> 0;
    for (let bit = 0; bit < 8; bit += 1) {
      const mask = -(crc & 1);
      crc = ((crc >>> 1) ^ (0xedb8_8320 & mask)) >>> 0;
    }
  }
  return ~crc >>> 0;
}
