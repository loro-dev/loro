import { bytesToHex } from "../codec/bytes";
import {
  isContainer,
  LoroContainer,
  LoroCounter,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
  type Container,
  type RuntimeValue,
} from "./containers";
import { formatTreeId } from "./ids";
import type {
  ContainerID,
  ContainerNode,
  ContainerTreeNode,
  ContainerTreeOptions,
  ContainerTreeSlice,
  ContainerTreeTextFormat,
  DocumentContainerTreeOptions,
  TreeNodeSnapshot,
  Value,
} from "./types";

const MAX_CONTAINER_TREE_DEPTH = 256;
const U32_MAX = 0xffff_ffff;

function setOwnProperty(
  target: Record<string, unknown>,
  key: string,
  value: unknown,
): void {
  Object.defineProperty(target, key, {
    value,
    enumerable: true,
    writable: true,
    configurable: true,
  });
}

function parseContainerTreeOptions(
  options: unknown,
  isDocument: boolean,
): { text: ContainerTreeTextFormat; roots?: readonly string[] } {
  if (options === undefined) return { text: "plain" };
  if (typeof options !== "object" || options === null || Array.isArray(options)) {
    throw new Error("Invalid toContainerTree options");
  }
  const obj = options as Record<string, unknown>;
  for (const key of Object.keys(obj)) {
    if (key !== "text" && !(isDocument && key === "roots")) {
      throw new Error(`Unknown toContainerTree option: ${key}`);
    }
  }
  let text: ContainerTreeTextFormat = "plain";
  if (obj.text !== undefined) {
    if (obj.text !== "plain" && obj.text !== "delta") {
      throw new Error('Invalid toContainerTree options: text must be "plain" or "delta"');
    }
    text = obj.text;
  }
  if (!isDocument || obj.roots === undefined) {
    return { text };
  }
  if (!Array.isArray(obj.roots)) {
    throw new Error("Invalid toContainerTree options: roots must be an array");
  }
  const roots: string[] = [];
  for (const entry of obj.roots) {
    if (typeof entry !== "string") {
      throw new Error("Invalid toContainerTree options: roots entries must be strings");
    }
    roots.push(entry);
  }
  return { text, roots };
}

function checkDepth(depth: number): void {
  if (depth > MAX_CONTAINER_TREE_DEPTH) {
    throw new Error(
      `Container tree nesting depth exceeds maximum (${MAX_CONTAINER_TREE_DEPTH})`,
    );
  }
}

function readOpaqueValue(value: RuntimeValue | undefined, depth: number): Value {
  checkDepth(depth);
  if (value === undefined || value === null) return null;
  if (
    typeof value === "string" ||
    typeof value === "boolean" ||
    typeof value === "number"
  ) {
    return value;
  }
  if (value instanceof Uint8Array) return value.slice();
  if (Array.isArray(value)) {
    return value.map((item) => readOpaqueValue(item, depth + 1));
  }
  if (typeof value === "object") {
    const out: Record<string, Value> = {};
    for (const [key, item] of Object.entries(value)) {
      setOwnProperty(out, key, readOpaqueValue(item as RuntimeValue, depth + 1));
    }
    return out;
  }
  throw new Error(`Unsupported opaque value type: ${typeof value}`);
}

function readValueOrContainer(
  value: RuntimeValue | undefined,
  delta: boolean,
  depth: number,
): ContainerTreeNode {
  if (value instanceof LoroContainer) {
    return readContainerNode(value as Container, delta, depth);
  }
  return { type: "Value", value: readOpaqueValue(value, depth) };
}

function readContainerNode(
  container: Container,
  delta: boolean,
  depth: number,
): ContainerNode {
  checkDepth(depth);
  if (container instanceof LoroMap) {
    container._ensureHydrated();
    const value: Record<string, ContainerTreeNode> = {};
    for (const key of container.keys()) {
      const entry = container._entries.get(key);
      if (entry === undefined || entry.deleted) continue;
      setOwnProperty(value, key, readValueOrContainer(entry.value, delta, depth + 1));
    }
    return { type: "Map", cid: container.id, value };
  }
  if (container instanceof LoroList || container instanceof LoroMovableList) {
    const raw =
      container instanceof LoroMovableList
        ? container._rawValues()
        : container._visibleElements().map((element) => element.value);
    const items = raw.map((item) => readValueOrContainer(item, delta, depth + 1));
    return {
      type: container instanceof LoroMovableList ? "MovableList" : "List",
      cid: container.id,
      value: items,
    };
  }
  if (container instanceof LoroText) {
    return {
      type: "Text",
      cid: container.id,
      value: delta ? container.toDelta() : container.toString(),
    } as ContainerNode;
  }
  if (container instanceof LoroTree) {
    container._ensureHydrated();
    const buildChildren = (
      parentId: { peer: bigint; counter: number } | undefined,
      nodeDepth: number,
    ): TreeNodeSnapshot[] => {
      checkDepth(nodeDepth);
      const children = container._childrenOf(parentId);
      return children.map((record, index) => ({
        id: formatTreeId(record.id),
        parent: parentId === undefined ? null : formatTreeId(parentId),
        index,
        fractional_index: bytesToHex(record.position).toUpperCase(),
        meta: readContainerNode(record.data, delta, nodeDepth + 1) as Extract<
          ContainerNode,
          { type: "Map" }
        >,
        children: buildChildren(record.id, nodeDepth + 1),
      }));
    };
    return {
      type: "Tree",
      cid: container.id,
      value: buildChildren(undefined, depth + 1),
    } as ContainerNode;
  }
  if (container instanceof LoroCounter) {
    return {
      type: "Counter",
      cid: container.id,
      value: container.value,
    };
  }
  throw new Error("Unsupported container type");
}

function assertAttached(container: LoroContainer, method: string): void {
  if (container._doc === undefined) {
    throw new Error(`${method} requires an attached container`);
  }
}

export function containerToTree(
  container: Container,
  options?: ContainerTreeOptions,
): ContainerNode {
  const parsed = parseContainerTreeOptions(options, false);
  assertAttached(container, "toContainerTree");
  return readContainerNode(container, parsed.text === "delta", 0);
}

export function containerToTreeSlice(
  container: LoroList | LoroMovableList,
  start: number,
  end: number,
  options?: ContainerTreeOptions,
): ContainerTreeSlice {
  if (
    !Number.isInteger(start) ||
    start < 0 ||
    start > U32_MAX ||
    !Number.isInteger(end) ||
    end < 0 ||
    end > U32_MAX
  ) {
    throw new RangeError("Slice bounds must be nonnegative u32 integers");
  }
  const parsed = parseContainerTreeOptions(options, false);
  assertAttached(container, "toContainerTreeSlice");
  const raw =
    container instanceof LoroMovableList
      ? container._rawValues()
      : container._visibleElements().map((element) => element.value);
  const totalLength = raw.length;
  const clampedStart = Math.min(start, totalLength);
  const clampedEnd = Math.min(end, totalLength);
  const items =
    clampedStart >= clampedEnd
      ? []
      : raw
          .slice(clampedStart, clampedEnd)
          .map((item) => readValueOrContainer(item, parsed.text === "delta", 1));
  return {
    cid: container.id,
    start: clampedStart,
    totalLength,
    items,
  };
}

export function documentToContainerTree(
  roots: ReadonlyMap<ContainerID, LoroContainer>,
  hideEmptyRoots: boolean,
  options?: DocumentContainerTreeOptions,
): Record<string, ContainerNode> {
  const parsed = parseContainerTreeOptions(options, true);
  const delta = parsed.text === "delta";
  const output: Record<string, ContainerNode> = {};
  const byName = new Map<string, LoroContainer>();
  for (const container of roots.values()) {
    const id = container._codecId;
    if (id?.kind === "root") byName.set(id.name, container);
  }
  const selected =
    parsed.roots === undefined
      ? [...byName.entries()]
      : parsed.roots.flatMap((name) => {
          const container = byName.get(name);
          return container === undefined ? [] : [[name, container] as const];
        });
  for (const [name, container] of selected) {
    if (!isContainer(container)) continue;
    const node = readContainerNode(container as Container, delta, 1);
    if (hideEmptyRoots && isEmptyContainerNode(node)) continue;
    setOwnProperty(output, name, node);
  }
  return output;
}

function isEmptyContainerNode(node: ContainerNode): boolean {
  switch (node.type) {
    case "Map":
      return Object.keys(node.value).length === 0;
    case "List":
    case "MovableList":
    case "Tree":
      return node.value.length === 0;
    case "Text":
      return typeof node.value === "string"
        ? node.value.length === 0
        : node.value.length === 0;
    case "Counter":
      return node.value === 0;
  }
}

function validateJsonSerializable(value: unknown, depth: number): void {
  checkDepth(depth);
  if (
    value === null ||
    value === undefined ||
    typeof value === "string" ||
    typeof value === "boolean"
  ) {
    return;
  }
  if (typeof value === "number") {
    if (!Number.isFinite(value)) {
      throw new Error("toContainerTreeJson does not support non-finite numbers");
    }
    return;
  }
  if (value instanceof Uint8Array) {
    throw new Error("toContainerTreeJson does not support binary values");
  }
  if (Array.isArray(value)) {
    for (const item of value) validateJsonSerializable(item, depth + 1);
    return;
  }
  if (typeof value === "object") {
    for (const key of Object.keys(value)) {
      validateJsonSerializable((value as Record<string, unknown>)[key], depth + 1);
    }
    return;
  }
  throw new Error(`toContainerTreeJson does not support value type ${typeof value}`);
}

export function documentToContainerTreeJson(
  roots: ReadonlyMap<ContainerID, LoroContainer>,
  hideEmptyRoots: boolean,
  options?: DocumentContainerTreeOptions,
): string {
  const tree = documentToContainerTree(roots, hideEmptyRoots, options);
  validateJsonSerializable(tree, 0);
  return JSON.stringify(tree);
}
