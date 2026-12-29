import type { Id as CodecId } from "../codec/types";
import type { LoroContainer } from "./containers";
import type { CounterSum } from "./counter";
import { compareWriters, deepValuesEqual } from "./internal";
import type {
  ContainerID,
  CounterSpan,
  Delta,
  LoroEventBatch,
  PeerID,
  TreeID,
  Value,
} from "./types";

/** Logical operation identifier `(peer, lamport)`. */
export interface IdLp {
  readonly peer: bigint;
  readonly lamport: number;
}

export function idLpKey(id: IdLp): string {
  return `${id.lamport}@${id.peer}`;
}

export function sameIdLp(a: IdLp | undefined, b: IdLp | undefined): boolean {
  if (a === b) return true;
  if (a === undefined || b === undefined) return false;
  return a.peer === b.peer && a.lamport === b.lamport;
}

export function compareIdLp(a: IdLp, b: IdLp): number {
  return compareWriters(a, b);
}

/**
 * The ops of one undo/redo step: a counter span of one peer whose lamports
 * strictly increase with its counters.
 */
export class StepOps {
  constructor(
    readonly peer: bigint,
    readonly first: number,
    readonly last: number,
  ) {}

  contains(op: IdLp): boolean {
    return op.peer === this.peer && this.first <= op.lamport && op.lamport <= this.last;
  }

  /** Whether `op`, a later op of this peer, came after all of the step's ops. */
  isBefore(op: IdLp): boolean {
    return op.peer === this.peer && this.last < op.lamport;
  }

  isOwnPeer(peer: bigint): boolean {
    return peer === this.peer;
  }

  /** Whether an op with `lamport` is too late to have lost to an op of the step. */
  endsBefore(lamport: number): boolean {
    return this.last < lamport;
  }
}

export type UndoPresence = "alive" | "hidden" | "gone";
export type UndoRecovery = "retained" | "copy";
export type StepMode = "full" | "dry-run";

export type UndoAttributes = Readonly<Record<string, Value>>;

export interface UndoTextDeltaItem {
  readonly retain?: number;
  readonly delete?: number;
  readonly insert?: string;
  readonly attributes?: UndoAttributes;
  readonly hasMark?: boolean;
}

export interface UndoListDeltaItem {
  readonly retain?: number;
  readonly delete?: number;
  readonly insert?: readonly unknown[];
  readonly fromMove?: boolean;
}

/** Snapshot of a non-mergeable child container for recreation during undo/redo. */
export type UndoContainerSnapshot = {
  /** The container it was taken from, so that older steps can follow the copy. */
  readonly id: ContainerID;
} & (
  | {
      readonly kind: "Map";
      readonly entries: readonly (readonly [string, unknown])[];
    }
  | {
      readonly kind: "Text";
      readonly delta: readonly Delta<string>[];
    }
  | {
      readonly kind: "Counter";
      readonly increments: readonly number[];
    }
  | {
      readonly kind: "List";
      readonly items: readonly unknown[];
    }
  | {
      readonly kind: "MovableList";
      readonly items: readonly unknown[];
      readonly elementIds?: readonly {
        readonly peer: bigint;
        readonly lamport: number;
      }[];
    }
  | {
      readonly kind: "Tree";
      readonly nodes: readonly {
        readonly target: TreeID;
        readonly parent: TreeID | undefined;
        readonly fractionalIndex: string;
        readonly meta: readonly (readonly [string, unknown])[];
      }[];
    }
);

export interface UndoMapEntry {
  /** `undefined` when deleted (unless `value` is literally undefined). */
  readonly value: unknown;
  readonly deleted: boolean;
  readonly writer?: IdLp;
  readonly childId?: ContainerID;
  readonly isMergeable?: boolean;
  readonly snapshot?: UndoContainerSnapshot;
}

export interface TreePlacement {
  readonly parent: TreeID | undefined;
  readonly index: number;
  readonly fractionalIndex: string;
  readonly placedBy?: IdLp;
  readonly deleted: boolean;
}

export type UndoTreeDiffItem =
  | {
      readonly action: "create";
      readonly target: TreeID;
      readonly parent: TreeID | undefined;
      readonly index: number;
      readonly fractionalIndex: string;
      readonly placedBy?: IdLp;
      readonly metaSnapshot?: UndoContainerSnapshot;
    }
  | {
      readonly action: "move";
      readonly target: TreeID;
      readonly parent: TreeID | undefined;
      readonly index: number;
      readonly fractionalIndex: string;
      readonly placedBy?: IdLp;
    }
  | {
      readonly action: "delete";
      readonly target: TreeID;
      readonly oldParent: TreeID | undefined;
      readonly oldIndex: number;
      readonly placedBy?: IdLp;
    };

export type UndoDiff =
  | { readonly type: "text"; readonly diff: UndoTextDeltaItem[] }
  | {
      readonly type: "list";
      readonly diff: UndoListDeltaItem[];
      readonly isMovable?: boolean;
    }
  | { readonly type: "map"; readonly updated: Map<string, UndoMapEntry> }
  | { readonly type: "counter"; readonly sum: CounterSum }
  | { readonly type: "tree"; readonly diff: UndoTreeDiffItem[] };

export interface UndoTextStyleMark {
  readonly start: number;
  readonly end: number;
  readonly key: string;
  readonly value: Value;
  readonly restoredFrom?: IdLp;
  readonly expand?: "before" | "after" | "both" | "none";
}

export interface MovableUndoAnchorItem {
  readonly peer: bigint;
  readonly lamport: number;
  readonly position: IdLp;
  readonly valueWriter: IdLp;
  readonly value: unknown;
}

export interface MovableUndoSnapshot {
  readonly alive: boolean;
  readonly elements: readonly MovableUndoAnchorItem[];
}

export type RecordedMovableOp =
  | {
      readonly kind: "insert";
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly index: number;
      readonly value: unknown;
    }
  | {
      readonly kind: "delete";
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly index: number;
      readonly value: unknown;
      readonly prevPos: IdLp;
      readonly prevValueWriter: IdLp;
      readonly leftNeighbor?: { readonly peer: bigint; readonly lamport: number };
      readonly rightNeighbor?: { readonly peer: bigint; readonly lamport: number };
      readonly snapshot?: UndoContainerSnapshot;
    }
  | {
      readonly kind: "move";
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly fromIndex: number;
      readonly toIndex: number;
      readonly prevPos: IdLp;
      readonly newPos: IdLp;
      readonly leftNeighbor?: { readonly peer: bigint; readonly lamport: number };
      readonly rightNeighbor?: { readonly peer: bigint; readonly lamport: number };
      readonly value: unknown;
    }
  | {
      readonly kind: "set";
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly index: number;
      readonly prevValue: unknown;
      readonly prevValueWriter: IdLp;
      readonly newValueWriter: IdLp;
      readonly snapshot?: UndoContainerSnapshot;
    };

export interface RecordedMovableRecord {
  readonly cid: ContainerID;
  readonly op: RecordedMovableOp;
}

export interface RestoreLogEntry {
  readonly written: IdLp;
  readonly valueRestoredFrom?: IdLp;
  readonly posRestoredFrom?: IdLp;
  readonly targetKind: "map" | "movable-value" | "movable-pos" | "tree" | "text-style";
  readonly cid: ContainerID;
  readonly key?: string;
  readonly elemId?: { readonly peer: bigint; readonly lamport: number };
  readonly treeId?: TreeID;
  readonly styleStartId?: CodecId;
}

export interface RelinquishedStyleEntry {
  readonly id: IdLp;
  readonly firstLamport: number;
  readonly cid: ContainerID;
  readonly styleStartId: CodecId;
}

export interface RestoreLog {
  readonly entries: RestoreLogEntry[];
  readonly relinquished: RelinquishedStyleEntry[];
}

export function emptyRestoreLog(): RestoreLog {
  return { entries: [], relinquished: [] };
}

export function isUndoDiffEmpty(diff: UndoDiff): boolean {
  switch (diff.type) {
    case "text":
    case "list":
    case "tree":
      return diff.diff.length === 0;
    case "map":
      return diff.updated.size === 0;
    case "counter":
      return diff.sum.isZero;
  }
}

function sameAttrs(
  a: UndoAttributes | undefined,
  b: UndoAttributes | undefined,
): boolean {
  if (a === b) return true;
  if (a === undefined || b === undefined) return false;
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (!Object.prototype.hasOwnProperty.call(b, key)) return false;
    if (!deepValuesEqual(a[key], b[key], { isContainer: () => false })) return false;
  }
  return true;
}

function hasAttrs(attrs: UndoAttributes | undefined): attrs is UndoAttributes {
  if (attrs === undefined) return false;
  for (const _ in attrs) return true;
  return false;
}

function composeAttrs(
  base: UndoAttributes | undefined,
  overlay: UndoAttributes | undefined,
): UndoAttributes | undefined {
  if (!hasAttrs(base)) return hasAttrs(overlay) ? { ...overlay } : undefined;
  if (!hasAttrs(overlay)) return { ...base };
  return { ...base, ...overlay };
}

function transformAttrs(
  ours: UndoAttributes | undefined,
  theirs: UndoAttributes | undefined,
  leftPriority: boolean,
): UndoAttributes | undefined {
  if (!hasAttrs(ours)) return undefined;
  if (!hasAttrs(theirs) || leftPriority) return { ...ours };
  let out: Record<string, Value> | undefined;
  for (const [key, value] of Object.entries(ours)) {
    if (Object.prototype.hasOwnProperty.call(theirs, key)) continue;
    if (out === undefined) out = {};
    out[key] = value;
  }
  return out;
}

function textItemLen(item: UndoTextDeltaItem): number {
  if (item.retain !== undefined) return item.retain;
  if (item.delete !== undefined) return item.delete;
  return item.insert?.length ?? 0;
}

function sliceTextItem(
  item: UndoTextDeltaItem,
  offset: number,
  length: number,
): UndoTextDeltaItem {
  if (item.retain !== undefined) {
    return item.attributes !== undefined
      ? {
          retain: length,
          attributes: item.attributes,
          ...(item.hasMark ? { hasMark: true } : {}),
        }
      : { retain: length };
  }
  if (item.delete !== undefined) return { delete: length };
  const slice = (item.insert ?? "").slice(offset, offset + length);
  return item.attributes !== undefined
    ? { insert: slice, attributes: item.attributes }
    : { insert: slice };
}

/**
 * Appends `item` in the canonical form: at one position, inserts come before
 * the delete, as in Rust's `DeltaRope`, whose `Replace` item holds both. The
 * order is a contract, not cosmetics: `transformTextDelta` consumes `theirs`
 * item by item, so with the delete first, an insert of ours at the end of the
 * replaced range would be placed before their replacement instead of after it.
 */
function pushTextItem(out: UndoTextDeltaItem[], item: UndoTextDeltaItem): void {
  const len = textItemLen(item);
  if (len <= 0) return;
  if (item.insert !== undefined && out.at(-1)?.delete !== undefined) {
    const deleted = out.pop()!;
    pushTextItem(out, item);
    out.push(deleted);
    return;
  }
  const normalized: UndoTextDeltaItem =
    item.attributes !== undefined && !hasAttrs(item.attributes)
      ? item.retain !== undefined
        ? { retain: item.retain }
        : { insert: item.insert ?? "" }
      : item;
  const last = out.at(-1);
  if (last === undefined) {
    out.push(normalized);
    return;
  }
  if (
    last.retain !== undefined &&
    normalized.retain !== undefined &&
    sameAttrs(last.attributes, normalized.attributes)
  ) {
    out[out.length - 1] =
      last.attributes !== undefined
        ? {
            retain: last.retain + normalized.retain,
            attributes: last.attributes,
            ...(last.hasMark || normalized.hasMark ? { hasMark: true } : {}),
          }
        : { retain: last.retain + normalized.retain };
    return;
  }
  if (last.delete !== undefined && normalized.delete !== undefined) {
    out[out.length - 1] = { delete: last.delete + normalized.delete };
    return;
  }
  if (
    last.insert !== undefined &&
    normalized.insert !== undefined &&
    sameAttrs(last.attributes, normalized.attributes)
  ) {
    out[out.length - 1] =
      last.attributes !== undefined
        ? { insert: last.insert + normalized.insert, attributes: last.attributes }
        : { insert: last.insert + normalized.insert };
    return;
  }
  out.push(normalized);
}

function trimTrailingTextRetains(out: UndoTextDeltaItem[]): UndoTextDeltaItem[] {
  while (out.length > 0) {
    const last = out[out.length - 1]!;
    if (last.retain !== undefined && !hasAttrs(last.attributes)) out.pop();
    else break;
  }
  return out;
}

export function composeTextDelta(
  a: readonly UndoTextDeltaItem[],
  b: readonly UndoTextDeltaItem[],
): UndoTextDeltaItem[] {
  const out: UndoTextDeltaItem[] = [];
  let ia = 0;
  let oa = 0;
  let ib = 0;
  let ob = 0;
  while (ia < a.length || ib < b.length) {
    const itemB = ib < b.length ? b[ib]! : undefined;
    if (itemB !== undefined && itemB.insert !== undefined) {
      pushTextItem(out, sliceTextItem(itemB, ob, itemB.insert.length - ob));
      ib += 1;
      ob = 0;
      continue;
    }
    const itemA = ia < a.length ? a[ia]! : undefined;
    if (itemA !== undefined && itemA.delete !== undefined) {
      pushTextItem(out, sliceTextItem(itemA, oa, itemA.delete - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    if (itemA === undefined) {
      if (itemB !== undefined) {
        pushTextItem(out, sliceTextItem(itemB, ob, textItemLen(itemB) - ob));
        ib += 1;
        ob = 0;
      }
      continue;
    }
    if (itemB === undefined) {
      pushTextItem(out, sliceTextItem(itemA, oa, textItemLen(itemA) - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    const lenA = textItemLen(itemA) - oa;
    const lenB = textItemLen(itemB) - ob;
    const take = Math.min(lenA, lenB);
    if (itemA.insert !== undefined && itemB.delete !== undefined) {
      // Cancel inserted characters immediately deleted by b.
    } else if (itemA.insert !== undefined && itemB.retain !== undefined) {
      const attrs = composeAttrs(itemA.attributes, itemB.attributes);
      pushTextItem(
        out,
        attrs !== undefined
          ? { insert: itemA.insert.slice(oa, oa + take), attributes: attrs }
          : { insert: itemA.insert.slice(oa, oa + take) },
      );
    } else if (itemA.retain !== undefined && itemB.delete !== undefined) {
      pushTextItem(out, { delete: take });
    } else if (itemA.retain !== undefined && itemB.retain !== undefined) {
      const attrs = composeAttrs(itemA.attributes, itemB.attributes);
      pushTextItem(
        out,
        attrs !== undefined
          ? {
              retain: take,
              attributes: attrs,
              ...(itemA.hasMark || itemB.hasMark ? { hasMark: true } : {}),
            }
          : { retain: take },
      );
    }
    if (take === lenA) {
      ia += 1;
      oa = 0;
    } else {
      oa += take;
    }
    if (take === lenB) {
      ib += 1;
      ob = 0;
    } else {
      ob += take;
    }
  }
  return trimTrailingTextRetains(out);
}

export function transformTextDelta(
  ours: readonly UndoTextDeltaItem[],
  theirs: readonly UndoTextDeltaItem[],
  leftPriority: boolean,
): UndoTextDeltaItem[] {
  const out: UndoTextDeltaItem[] = [];
  let ia = 0;
  let oa = 0;
  let ib = 0;
  let ob = 0;
  while (ia < ours.length) {
    const a = ours[ia]!;
    const b = ib < theirs.length ? theirs[ib]! : undefined;
    if (
      a.insert !== undefined &&
      (leftPriority || b === undefined || b.insert === undefined)
    ) {
      pushTextItem(out, sliceTextItem(a, oa, a.insert.length - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    if (b !== undefined && b.insert !== undefined) {
      const lenB = b.insert.length - ob;
      pushTextItem(out, { retain: lenB });
      ib += 1;
      ob = 0;
      continue;
    }
    if (b === undefined) {
      pushTextItem(out, sliceTextItem(a, oa, textItemLen(a) - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    const lenA = textItemLen(a) - oa;
    const lenB = textItemLen(b) - ob;
    const take = Math.min(lenA, lenB);
    if (a.delete !== undefined && b.delete !== undefined) {
      // Both deleted the same range; cancel.
    } else if (a.delete !== undefined && b.retain !== undefined) {
      pushTextItem(out, { delete: take });
    } else if (a.retain !== undefined && b.delete !== undefined) {
      // Range deleted by theirs; drop our retain.
    } else if (a.retain !== undefined && b.retain !== undefined) {
      const attrs = transformAttrs(a.attributes, b.attributes, leftPriority);
      pushTextItem(
        out,
        attrs !== undefined ? { retain: take, attributes: attrs } : { retain: take },
      );
    }
    if (take === lenA) {
      ia += 1;
      oa = 0;
    } else {
      oa += take;
    }
    if (take === lenB) {
      ib += 1;
      ob = 0;
    } else {
      ob += take;
    }
  }
  return trimTrailingTextRetains(out);
}

function listItemLen(item: UndoListDeltaItem): number {
  if (item.retain !== undefined) return item.retain;
  if (item.delete !== undefined) return item.delete;
  return item.insert?.length ?? 0;
}

function sliceListItem(
  item: UndoListDeltaItem,
  offset: number,
  length: number,
): UndoListDeltaItem {
  if (item.retain !== undefined) return { retain: length };
  if (item.delete !== undefined) return { delete: length };
  const slice = (item.insert ?? []).slice(offset, offset + length);
  return item.fromMove ? { insert: slice, fromMove: true } : { insert: slice };
}

/** The list counterpart of `pushTextItem`, with the same canonical order. */
function pushListItem(out: UndoListDeltaItem[], item: UndoListDeltaItem): void {
  const len = listItemLen(item);
  if (len <= 0) return;
  if (item.insert !== undefined && out.at(-1)?.delete !== undefined) {
    const deleted = out.pop()!;
    pushListItem(out, item);
    out.push(deleted);
    return;
  }
  const last = out.at(-1);
  if (last === undefined) {
    out.push(item);
    return;
  }
  if (last.retain !== undefined && item.retain !== undefined) {
    out[out.length - 1] = { retain: last.retain + item.retain };
    return;
  }
  if (last.delete !== undefined && item.delete !== undefined) {
    out[out.length - 1] = { delete: last.delete + item.delete };
    return;
  }
  if (
    last.insert !== undefined &&
    item.insert !== undefined &&
    Boolean(last.fromMove) === Boolean(item.fromMove)
  ) {
    out[out.length - 1] = last.fromMove
      ? { insert: [...last.insert, ...item.insert], fromMove: true }
      : { insert: [...last.insert, ...item.insert] };
    return;
  }
  out.push(item);
}

function trimTrailingListRetains(out: UndoListDeltaItem[]): UndoListDeltaItem[] {
  while (out.length > 0 && out[out.length - 1]!.retain !== undefined) {
    out.pop();
  }
  return out;
}

export function composeListDelta(
  a: readonly UndoListDeltaItem[],
  b: readonly UndoListDeltaItem[],
): UndoListDeltaItem[] {
  const out: UndoListDeltaItem[] = [];
  let ia = 0;
  let oa = 0;
  let ib = 0;
  let ob = 0;
  while (ia < a.length || ib < b.length) {
    const itemB = ib < b.length ? b[ib]! : undefined;
    if (itemB !== undefined && itemB.insert !== undefined) {
      pushListItem(out, sliceListItem(itemB, ob, itemB.insert.length - ob));
      ib += 1;
      ob = 0;
      continue;
    }
    const itemA = ia < a.length ? a[ia]! : undefined;
    if (itemA !== undefined && itemA.delete !== undefined) {
      pushListItem(out, sliceListItem(itemA, oa, itemA.delete - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    if (itemA === undefined) {
      if (itemB !== undefined) {
        pushListItem(out, sliceListItem(itemB, ob, listItemLen(itemB) - ob));
        ib += 1;
        ob = 0;
      }
      continue;
    }
    if (itemB === undefined) {
      pushListItem(out, sliceListItem(itemA, oa, listItemLen(itemA) - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    const lenA = listItemLen(itemA) - oa;
    const lenB = listItemLen(itemB) - ob;
    const take = Math.min(lenA, lenB);
    if (itemA.insert !== undefined && itemB.delete !== undefined) {
      // Cancel inserted items deleted by b.
    } else if (itemA.insert !== undefined && itemB.retain !== undefined) {
      pushListItem(out, sliceListItem(itemA, oa, take));
    } else if (itemA.retain !== undefined && itemB.delete !== undefined) {
      pushListItem(out, { delete: take });
    } else if (itemA.retain !== undefined && itemB.retain !== undefined) {
      pushListItem(out, { retain: take });
    }
    if (take === lenA) {
      ia += 1;
      oa = 0;
    } else {
      oa += take;
    }
    if (take === lenB) {
      ib += 1;
      ob = 0;
    } else {
      ob += take;
    }
  }
  return trimTrailingListRetains(out);
}

export function transformListDelta(
  ours: readonly UndoListDeltaItem[],
  theirs: readonly UndoListDeltaItem[],
  leftPriority: boolean,
): UndoListDeltaItem[] {
  const out: UndoListDeltaItem[] = [];
  let ia = 0;
  let oa = 0;
  let ib = 0;
  let ob = 0;
  while (ia < ours.length) {
    const a = ours[ia]!;
    const b = ib < theirs.length ? theirs[ib]! : undefined;
    if (
      a.insert !== undefined &&
      (leftPriority || b === undefined || b.insert === undefined)
    ) {
      pushListItem(out, sliceListItem(a, oa, a.insert.length - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    if (b !== undefined && b.insert !== undefined) {
      pushListItem(out, { retain: b.insert.length - ob });
      ib += 1;
      ob = 0;
      continue;
    }
    if (b === undefined) {
      pushListItem(out, sliceListItem(a, oa, listItemLen(a) - oa));
      ia += 1;
      oa = 0;
      continue;
    }
    const lenA = listItemLen(a) - oa;
    const lenB = listItemLen(b) - ob;
    const take = Math.min(lenA, lenB);
    if (a.delete !== undefined && b.delete !== undefined) {
      // Cancel overlapping deletes.
    } else if (a.delete !== undefined && b.retain !== undefined) {
      pushListItem(out, { delete: take });
    } else if (a.retain !== undefined && b.delete !== undefined) {
      // Drop retained range deleted by theirs.
    } else if (a.retain !== undefined && b.retain !== undefined) {
      pushListItem(out, { retain: take });
    }
    if (take === lenA) {
      ia += 1;
      oa = 0;
    } else {
      oa += take;
    }
    if (take === lenB) {
      ib += 1;
      ob = 0;
    } else {
      ob += take;
    }
  }
  return trimTrailingListRetains(out);
}

export function transformCursorThroughDiff(
  diff: UndoDiff,
  pos: number,
  leftPriority: boolean,
): number {
  if (diff.type !== "text" && diff.type !== "list") return pos;
  let index = 0;
  let offset = 0;
  for (const item of diff.diff) {
    if (item.retain !== undefined) {
      if (pos < index + item.retain) return Math.max(0, pos + offset);
      index += item.retain;
    } else if (item.insert !== undefined) {
      const len = item.insert.length;
      if (index < pos || (index === pos && !leftPriority)) {
        offset += len;
      }
      if (index > pos) break;
    } else if (item.delete !== undefined) {
      if (pos <= index) break;
      if (pos >= index + item.delete) {
        offset -= item.delete;
      } else {
        return Math.max(0, index + offset);
      }
      index += item.delete;
    }
  }
  return Math.max(0, pos + offset);
}

export function cloneUndoDiff(diff: UndoDiff): UndoDiff {
  switch (diff.type) {
    case "text":
      return {
        type: "text",
        diff: diff.diff.map((item) => ({
          ...item,
          ...(item.attributes !== undefined
            ? { attributes: { ...item.attributes } }
            : {}),
        })),
      };
    case "list":
      return {
        type: "list",
        ...(diff.isMovable ? { isMovable: true } : {}),
        diff: diff.diff.map((item) => ({
          ...item,
          ...(item.insert !== undefined ? { insert: [...item.insert] } : {}),
        })),
      };
    case "map":
      return {
        type: "map",
        updated: new Map([...diff.updated].map(([k, v]) => [k, { ...v }])),
      };
    case "counter":
      return { type: "counter", sum: diff.sum };
    case "tree":
      return {
        type: "tree",
        diff: diff.diff.map((item) => ({ ...item })),
      };
  }
}

export function composeUndoDiff(current: UndoDiff, next: UndoDiff): UndoDiff {
  if (current.type === "text" && next.type === "text") {
    return { type: "text", diff: composeTextDelta(current.diff, next.diff) };
  }
  if (current.type === "list" && next.type === "list") {
    return {
      type: "list",
      ...(current.isMovable || next.isMovable ? { isMovable: true } : {}),
      diff: composeListDelta(current.diff, next.diff),
    };
  }
  if (current.type === "map" && next.type === "map") {
    const updated = new Map(current.updated);
    for (const [k, v] of next.updated) {
      const prev = updated.get(k);
      if (
        prev?.writer !== undefined &&
        v.writer !== undefined &&
        compareIdLp(prev.writer, v.writer) > 0
      ) {
        continue;
      }
      updated.set(k, v);
    }
    return { type: "map", updated };
  }
  if (current.type === "counter" && next.type === "counter") {
    return { type: "counter", sum: current.sum.merge(next.sum, 1) };
  }
  if (current.type === "tree" && next.type === "tree") {
    return { type: "tree", diff: [...current.diff, ...next.diff] };
  }
  return cloneUndoDiff(next);
}

/** Inverse-sequence composition: later inverse map writes always overwrite earlier ones. */
export function composeInverseUndoDiff(current: UndoDiff, next: UndoDiff): UndoDiff {
  if (current.type === "map" && next.type === "map") {
    const updated = new Map(current.updated);
    for (const [k, v] of next.updated) updated.set(k, v);
    return { type: "map", updated };
  }
  return composeUndoDiff(current, next);
}

export function transformUndoDiff(
  ours: UndoDiff,
  theirs: UndoDiff,
  leftPriority: boolean,
): UndoDiff {
  if (ours.type === "text" && theirs.type === "text") {
    return {
      type: "text",
      diff: transformTextDelta(ours.diff, theirs.diff, leftPriority),
    };
  }
  if (ours.type === "list" && theirs.type === "list") {
    return {
      type: "list",
      ...(ours.isMovable ? { isMovable: true } : {}),
      diff: transformListDelta(ours.diff, theirs.diff, leftPriority),
    };
  }
  if (ours.type === "map" && theirs.type === "map") {
    if (leftPriority) return ours;
    const updated = new Map(ours.updated);
    for (const key of theirs.updated.keys()) {
      updated.delete(key);
    }
    return { type: "map", updated };
  }
  return ours;
}

export function undoDiffHasMark(diff: UndoDiff): boolean {
  if (diff.type !== "text") return false;
  return diff.diff.some(
    (item) =>
      item.hasMark === true || (item.retain !== undefined && hasAttrs(item.attributes)),
  );
}

export function publicDeltaToUndoTextDelta(
  delta: readonly Delta<string>[],
): UndoTextDeltaItem[] {
  const out: UndoTextDeltaItem[] = [];
  for (const item of delta) {
    if ("retain" in item) {
      const attrs = item.attributes as UndoAttributes | undefined;
      pushTextItem(
        out,
        hasAttrs(attrs)
          ? { retain: item.retain, attributes: { ...attrs }, hasMark: true }
          : { retain: item.retain },
      );
    } else if ("delete" in item) {
      pushTextItem(out, { delete: item.delete });
    } else if ("insert" in item) {
      const attrs = item.attributes as UndoAttributes | undefined;
      pushTextItem(
        out,
        hasAttrs(attrs)
          ? { insert: item.insert, attributes: { ...attrs } }
          : { insert: item.insert },
      );
    }
  }
  return trimTrailingTextRetains(out);
}

export function publicDeltaToUndoListDelta(
  delta: readonly Delta<unknown[]>[],
): UndoListDeltaItem[] {
  const out: UndoListDeltaItem[] = [];
  for (const item of delta) {
    if ("retain" in item) pushListItem(out, { retain: item.retain });
    else if ("delete" in item) pushListItem(out, { delete: item.delete });
    else if ("insert" in item) pushListItem(out, { insert: [...item.insert] });
  }
  return trimTrailingListRetains(out);
}

export function estimateValueBytes(value: unknown): number {
  if (value === null || value === undefined) return 8;
  if (typeof value === "boolean") return 4;
  if (typeof value === "number" || typeof value === "bigint") return 8;
  if (typeof value === "string") return 24 + value.length * 2;
  if (value instanceof Uint8Array) return 32 + value.byteLength;
  if (Array.isArray(value)) {
    let total = 32;
    for (const item of value) total += estimateValueBytes(item);
    return total;
  }
  if (typeof value === "object") {
    const maybeContainer = value as Partial<LoroContainer>;
    if (
      typeof maybeContainer.id === "string" &&
      typeof maybeContainer.kind === "function"
    ) {
      return 32 + maybeContainer.id.length * 2;
    }
    let total = 48;
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      total += 16 + k.length * 2 + estimateValueBytes(v);
    }
    return total;
  }
  return 16;
}

export function estimateUndoDiffBytes(diff: UndoDiff): number {
  switch (diff.type) {
    case "text": {
      let total = 32;
      for (const item of diff.diff) {
        total += 24 + (item.insert?.length ?? 0) * 2;
        if (item.attributes !== undefined) total += estimateValueBytes(item.attributes);
      }
      return total;
    }
    case "list": {
      let total = 32;
      for (const item of diff.diff) {
        total += 24;
        if (item.insert !== undefined) {
          for (const v of item.insert) total += estimateValueBytes(v);
        }
      }
      return total;
    }
    case "map": {
      let total = 48;
      for (const [k, entry] of diff.updated) {
        total += 32 + k.length * 2 + estimateValueBytes(entry.value);
        if (entry.snapshot !== undefined) total += estimateSnapshotBytes(entry.snapshot);
      }
      return total;
    }
    case "counter":
      return 24;
    case "tree":
      return 32 + diff.diff.length * 64;
  }
}

function estimateSnapshotBytes(snapshot: UndoContainerSnapshot): number {
  switch (snapshot.kind) {
    case "Map": {
      let total = 32;
      for (const [k, v] of snapshot.entries)
        total += 16 + k.length * 2 + estimateValueBytes(v);
      return total;
    }
    case "Text":
      return 32 + estimateValueBytes(snapshot.delta);
    case "Counter":
      return 32 + snapshot.increments.length * 8;
    case "List":
    case "MovableList":
      return 32 + estimateValueBytes(snapshot.items);
    case "Tree":
      return 32 + snapshot.nodes.length * 96;
  }
}

export function hasTextMark(diff: UndoDiff): boolean {
  return (
    diff.type === "text" &&
    diff.diff.some((it) => it.retain !== undefined && hasAttrs(it.attributes))
  );
}

export function priorMarks(diff: UndoDiff): UndoDiff | undefined {
  if (diff.type !== "text" || !hasTextMark(diff)) return undefined;
  const next: UndoTextDeltaItem[] = diff.diff.map((item) => {
    if (item.retain === undefined || !hasAttrs(item.attributes)) return item;
    const attrs: Record<string, Value> = {};
    for (const key of Object.keys(item.attributes)) {
      attrs[key] = null;
    }
    return {
      retain: item.retain,
      attributes: attrs,
      ...(item.hasMark ? { hasMark: true } : {}),
    };
  });
  return { type: "text", diff: next };
}

export class UndoDiffBatch {
  readonly entries = new Map<ContainerID, UndoDiff>();
  order: ContainerID[] = [];
  changesOnly = false;
  beforeHidden: Map<ContainerID, UndoDiff | undefined> | undefined;
  tracksLocalMarks = false;
  /**
   * Containers that came back without any edit of their own. The return still
   * ends the interval in which only the hidden original received edits.
   */
  returned: Set<ContainerID> | undefined;
  /** Containers with an entry that only a hidden original received. */
  originalOnly: Set<ContainerID> | undefined;

  get isEmpty(): boolean {
    return this.entries.size === 0;
  }

  /** Nothing to record on a stack row, not even a container that came back. */
  get recordsNothing(): boolean {
    return this.entries.size === 0 && this.returned === undefined;
  }

  get size(): number {
    return this.entries.size;
  }

  clear(): void {
    this.entries.clear();
    this.order = [];
    this.changesOnly = false;
    this.beforeHidden = undefined;
    this.tracksLocalMarks = false;
    this.returned = undefined;
    this.originalOnly = undefined;
  }

  clone(): UndoDiffBatch {
    const out = new UndoDiffBatch();
    out.changesOnly = this.changesOnly;
    out.tracksLocalMarks = this.tracksLocalMarks;
    for (const cid of this.order) {
      const diff = this.entries.get(cid);
      if (diff !== undefined) {
        out.entries.set(cid, cloneUndoDiff(diff));
        out.order.push(cid);
      }
    }
    if (this.beforeHidden !== undefined) {
      out.beforeHidden = new Map();
      for (const [cid, diff] of this.beforeHidden) {
        out.beforeHidden.set(cid, diff === undefined ? undefined : cloneUndoDiff(diff));
      }
    }
    return out;
  }

  /** The entries that `keep` accepts, sharing their diffs with this batch. */
  filter(keep: (cid: ContainerID, diff: UndoDiff) => boolean): UndoDiffBatch {
    const dropped = this.order.filter((cid) => !keep(cid, this.entries.get(cid)!));
    if (dropped.length === 0) return this;
    const out = new UndoDiffBatch();
    out.changesOnly = this.changesOnly;
    out.tracksLocalMarks = this.tracksLocalMarks;
    out.beforeHidden = this.beforeHidden;
    out.returned = this.returned;
    out.originalOnly = this.originalOnly;
    for (const [cid, diff] of this.entries) out.upsert(cid, diff);
    for (const cid of dropped) out.entries.delete(cid);
    out.order = out.order.filter((cid) => out.entries.has(cid));
    return out;
  }

  upsert(cid: ContainerID, diff: UndoDiff): void {
    if (!this.entries.has(cid)) {
      this.order.push(cid);
    }
    this.entries.set(cid, diff);
  }

  delete(cid: ContainerID): UndoDiff | undefined {
    const existing = this.entries.get(cid);
    if (existing === undefined) return undefined;
    this.entries.delete(cid);
    const idx = this.order.indexOf(cid);
    if (idx >= 0) this.order.splice(idx, 1);
    return existing;
  }

  /**
   * Notes whether only the hidden original of `cid` receives the change about
   * to be recorded. The first such change saves what the container received
   * before it, which is what a copy made by an undo starts with. A visible
   * change means the original came back, so there is no prefix to keep.
   */
  recordVisibility(cid: ContainerID, originalOnly: boolean): void {
    if (!originalOnly) {
      this.beforeHidden?.delete(cid);
      return;
    }
    this.beforeHidden ??= new Map();
    if (this.beforeHidden.has(cid)) return;
    const existing = this.entries.get(cid);
    this.beforeHidden.set(
      cid,
      existing === undefined ? undefined : cloneUndoDiff(existing),
    );
  }

  nextStackRow(): UndoDiffBatch {
    const next = new UndoDiffBatch();
    next.tracksLocalMarks = this.tracksLocalMarks;
    return next;
  }

  trackLocalMarks(): void {
    if (this.tracksLocalMarks) return;
    this.tracksLocalMarks = true;
    for (const [cid, diff] of this.entries) {
      const marked = priorMarks(diff);
      if (marked !== undefined) this.entries.set(cid, marked);
    }
    if (this.beforeHidden !== undefined) {
      for (const [cid, diff] of this.beforeHidden) {
        if (diff === undefined) continue;
        const marked = priorMarks(diff);
        if (marked !== undefined) this.beforeHidden.set(cid, marked);
      }
    }
  }

  composeStackChanges(other: UndoDiffBatch): void {
    if (this.tracksLocalMarks || other.tracksLocalMarks) {
      this.trackLocalMarks();
      other.trackLocalMarks();
    }
    this.compose(other);
  }

  recordChanges(
    changes: UndoDiffBatch,
    transform?: (cid: ContainerID, diff: UndoDiff) => UndoDiff,
  ): void {
    for (const cid of changes.returned ?? []) this.recordVisibility(cid, false);
    for (const [cid, diff] of changes) {
      if (isUndoDiffEmpty(diff)) continue;
      this.recordVisibility(cid, changes.originalOnly?.has(cid) ?? false);
      const next = transform === undefined ? diff : transform(cid, diff);
      const existing = this.entries.get(cid);
      if (existing === undefined) {
        this.upsert(cid, cloneUndoDiff(next));
      } else {
        this.entries.set(cid, composeUndoDiff(existing, next));
      }
    }
  }

  /** Compose `other` (applied after `this`) into `this`. */
  compose(other: UndoDiffBatch): void {
    if (this.beforeHidden !== undefined || other.beforeHidden !== undefined) {
      for (const cid of other.order) {
        const prefix = other.beforeHidden?.get(cid);
        if (other.beforeHidden === undefined || !other.beforeHidden.has(cid)) {
          this.recordVisibility(cid, false);
        } else if (prefix === undefined) {
          this.recordVisibility(cid, true);
        } else {
          const prev = this.entries.get(cid);
          const combined =
            prev === undefined ? cloneUndoDiff(prefix) : composeUndoDiff(prev, prefix);
          this.beforeHidden ??= new Map();
          this.beforeHidden.set(cid, combined);
        }
      }
    }
    if (other.tracksLocalMarks) this.tracksLocalMarks = true;
    for (const cid of other.order) {
      const next = other.entries.get(cid);
      if (next === undefined) continue;
      const prev = this.entries.get(cid);
      if (prev === undefined) {
        this.upsert(cid, cloneUndoDiff(next));
      } else {
        this.entries.set(cid, composeUndoDiff(prev, next));
      }
    }
  }

  /** Compose sequential inverses: later inverse map writes always win. */
  composeInverse(other: UndoDiffBatch): void {
    if (other.entries.size === 0) return;
    for (const cid of other.order) {
      const next = other.entries.get(cid);
      if (next === undefined) continue;
      const prev = this.entries.get(cid);
      if (prev === undefined) {
        this.upsert(cid, cloneUndoDiff(next));
      } else {
        this.entries.set(cid, composeInverseUndoDiff(prev, next));
      }
    }
  }

  /**
   * Rebase this inverse over later changes:
   * - map keys: `leftPriority = false` (later write wins -> drop conflicting key from inverse)
   * - text/list/tree: `leftPriority = true` (inverse takes priority)
   */
  transformInverse(
    lookup: (cid: ContainerID, diff: UndoDiff) => UndoDiff | undefined,
  ): void {
    for (const [cid, diff] of this.entries) {
      const other = lookup(cid, diff);
      if (other === undefined) continue;
      const leftPriority = diff.type !== "map";
      this.entries.set(cid, transformUndoDiff(diff, other, leftPriority));
    }
  }

  /**
   * Rebase a stack row's `remoteDiff` over an applied/dropped step inverse:
   * - map keys: `leftPriority = true` (remote map keys stay)
   * - text/list/tree: `leftPriority = false`
   */
  transformRemoteOverStep(step: UndoDiffBatch): void {
    for (const [cid, diff] of this.entries) {
      const other = step.entries.get(cid);
      if (other === undefined) continue;
      const leftPriority = diff.type === "map";
      this.entries.set(cid, transformUndoDiff(diff, other, leftPriority));
    }
  }

  /** Changes recorded for `target`, accounting for hidden movable-list child prefixes. */
  changesForTarget(
    target: ContainerID,
    needsMovableCopy: () => boolean,
  ): UndoDiff | undefined {
    if (this.beforeHidden?.has(target) && needsMovableCopy()) {
      return this.beforeHidden.get(target);
    }
    return this.entries.get(target);
  }

  /**
   * Gives each new copy the changes its content already includes. The row of
   * the step that made the copy ends at the deletion, so there the copy lacks
   * the edits that only the hidden original received. An older row of the same
   * stack (`beforeDeletion`) precedes the deletion, so the copy has them all.
   */
  copyRecordedChanges(
    pairs: readonly (readonly [ContainerID, ContainerID])[],
    beforeDeletion: boolean,
  ): void {
    for (const [original, copy] of pairs) {
      if (original === copy || this.entries.has(copy)) continue;
      const diff = this.changesForTarget(original, () => !beforeDeletion);
      if (diff !== undefined) {
        this.upsert(copy, cloneUndoDiff(diff));
      }
    }
  }

  hasMixedTextEdits(): boolean {
    for (const diff of this.entries.values()) {
      if (diff.type !== "text") continue;
      let inserts = false;
      let deletes = false;
      for (const item of diff.diff) {
        if (item.insert !== undefined && item.insert.length > 0) inserts = true;
        if (item.delete !== undefined && item.delete > 0) deletes = true;
        if (inserts && deletes) return true;
      }
    }
    return false;
  }

  estimatedBytes(): number {
    let total = 48 + this.order.length * 16;
    for (const [cid, diff] of this.entries) {
      total += 24 + cid.length * 2 + estimateUndoDiffBytes(diff);
    }
    if (this.beforeHidden !== undefined) {
      for (const [cid, diff] of this.beforeHidden) {
        total +=
          24 + cid.length * 2 + (diff === undefined ? 0 : estimateUndoDiffBytes(diff));
      }
    }
    return total;
  }

  *[Symbol.iterator](): IterableIterator<[ContainerID, UndoDiff]> {
    for (const cid of this.order) {
      const diff = this.entries.get(cid);
      if (diff !== undefined) yield [cid, diff];
    }
  }
}

export interface SealedInverse {
  readonly peer: bigint;
  readonly span: CounterSpan;
  readonly deps: readonly CodecId[];
  readonly diff: UndoDiffBatch;
  readonly movable: readonly RecordedMovableRecord[];
  readonly treePlacements: ReadonlyMap<ContainerID, ReadonlyMap<TreeID, TreePlacement>>;
  readonly mapDepsWriters: ReadonlyMap<
    ContainerID,
    ReadonlyMap<string, IdLp | undefined>
  >;
}

/** Stands for a child container in `LocalInverse.mapValuesAfter`; equals no value. */
export const CHILD_CONTAINER = Symbol("child container");

interface InversePart {
  readonly inverse: LocalInverse;
  readonly commits: number;
}

/**
 * The recorded inverse of a step that one or more commits were merged into.
 *
 * Combining two inverses copies both, so adding each commit to one inverse would
 * take quadratic time. Neighbours are combined only when they stand for equally
 * many commits: a step of n commits keeps O(log n) parts and copies each entry
 * O(log n) times. Instances are immutable; a commit's inverse is shared between
 * undo managers.
 */
export class StepInverse {
  readonly #parts: readonly InversePart[];

  private constructor(parts: readonly InversePart[]) {
    this.#parts = parts;
  }

  static of(inverse: LocalInverse | undefined): StepInverse | undefined {
    return inverse?.valid ? new StepInverse([{ inverse, commits: 1 }]) : undefined;
  }

  /** This step followed by `next`, or `undefined` if undo has to check out. */
  chain(next: LocalInverse | undefined): StepInverse | undefined {
    if (next === undefined || !this.#parts.at(-1)!.inverse.canChain(next)) {
      return undefined;
    }
    // Movable lists that two commits edited cannot be combined.
    if (
      next.movable.length > 0 &&
      this.#parts.some(({ inverse }) => inverse.movable.length > 0)
    ) {
      return undefined;
    }
    const parts = [...this.#parts];
    let last = { inverse: next, commits: 1 };
    while (parts.length > 0 && parts.at(-1)!.commits <= last.commits) {
      const before = parts.pop()!;
      const inverse = before.inverse.chain(last.inverse);
      if (inverse === undefined) return undefined;
      last = { inverse, commits: before.commits + last.commits };
    }
    parts.push(last);
    return new StepInverse(parts);
  }

  /** The inverse of the whole step. */
  seal(): SealedInverse | undefined {
    let whole = this.#parts.at(-1)!.inverse;
    for (let index = this.#parts.length - 2; index >= 0; index -= 1) {
      const combined = this.#parts[index]!.inverse.chain(whole);
      if (combined === undefined) return undefined;
      whole = combined;
    }
    return whole.seal();
  }

  estimatedBytes(): number {
    return this.#parts.reduce((sum, { inverse }) => sum + inverse.estimatedBytes(), 0);
  }
}

/** Single-run recorded inverse built on local commits for fast undo & dead-step skipping. */
export class LocalInverse {
  peer: bigint;
  span: CounterSpan;
  deps: readonly CodecId[];
  diff: UndoDiffBatch;
  movable: RecordedMovableRecord[];
  treePlacements: Map<ContainerID, Map<TreeID, TreePlacement>>;
  mapDepsWriters: Map<ContainerID, Map<string, IdLp | undefined>>;
  /**
   * What each key that had a write before the step holds after it: `undefined`
   * for nothing, `CHILD_CONTAINER` for any container.
   */
  mapValuesAfter: Map<ContainerID, Map<string, unknown>>;
  #valid = true;

  constructor(
    peer: bigint,
    span: CounterSpan,
    deps: readonly CodecId[],
    diff: UndoDiffBatch,
    movable: RecordedMovableRecord[] = [],
    treePlacements: Map<ContainerID, Map<TreeID, TreePlacement>> = new Map(),
    mapDepsWriters: Map<ContainerID, Map<string, IdLp | undefined>> = new Map(),
    mapValuesAfter: Map<ContainerID, Map<string, unknown>> = new Map(),
  ) {
    this.peer = peer;
    this.span = { start: span.start, end: span.end };
    this.deps = deps.map((d) => ({ ...d }));
    this.diff = diff;
    this.diff.changesOnly = true;
    this.movable = movable;
    this.treePlacements = treePlacements;
    this.mapDepsWriters = mapDepsWriters;
    this.mapValuesAfter = mapValuesAfter;
  }

  get valid(): boolean {
    return this.#valid;
  }

  invalidate(): void {
    this.#valid = false;
  }

  /** Whether `next` ran right after `this`, and on nothing else. */
  canChain(next: LocalInverse): boolean {
    if (!this.#valid || !next.#valid) return false;
    if (this.peer !== next.peer || this.span.end !== next.span.start) return false;
    if (next.deps.length !== 1) return false;
    const dep = next.deps[0]!;
    return dep.peer === this.peer && dep.counter === this.span.end - 1;
  }

  /** The inverse of `this` followed by `next`. See `StepInverse` for many of them. */
  chain(next: LocalInverse | undefined): LocalInverse | undefined {
    if (next === undefined || !this.canChain(next)) return undefined;

    // Combine inverses in reverse execution order: next's inverse runs first, then this's.
    const combinedDiff = next.diff.clone();
    combinedDiff.composeInverse(this.diff);
    combinedDiff.changesOnly = true;
    if (combinedDiff.hasMixedTextEdits()) return undefined;
    // Chaining multiple movable-list records is conservative; skip to checkout fallback if overlapping.
    if (this.movable.length > 0 && next.movable.length > 0) return undefined;

    const treePlacements = new Map<ContainerID, Map<TreeID, TreePlacement>>();
    for (const [cid, map] of next.treePlacements) {
      treePlacements.set(cid, new Map(map));
    }
    for (const [cid, map] of this.treePlacements) {
      let target = treePlacements.get(cid);
      if (target === undefined) {
        target = new Map();
        treePlacements.set(cid, target);
      }
      for (const [tid, placement] of map) {
        // Keep earliest pre-step placement (from `this`).
        target.set(tid, placement);
      }
    }

    const mapDepsWriters = new Map<ContainerID, Map<string, IdLp | undefined>>();
    for (const [cid, map] of next.mapDepsWriters) {
      mapDepsWriters.set(cid, new Map(map));
    }
    for (const [cid, map] of this.mapDepsWriters) {
      let target = mapDepsWriters.get(cid);
      if (target === undefined) {
        target = new Map();
        mapDepsWriters.set(cid, target);
      }
      for (const [key, writer] of map) {
        target.set(key, writer);
      }
    }

    const mapValuesAfter = new Map<ContainerID, Map<string, unknown>>();
    for (const values of [this.mapValuesAfter, next.mapValuesAfter]) {
      for (const [cid, map] of values) {
        mapValuesAfter.set(cid, new Map([...(mapValuesAfter.get(cid) ?? []), ...map]));
      }
    }

    return new LocalInverse(
      this.peer,
      { start: this.span.start, end: next.span.end },
      this.deps,
      combinedDiff,
      [...next.movable, ...this.movable],
      treePlacements,
      mapDepsWriters,
      mapValuesAfter,
    );
  }

  seal(): SealedInverse | undefined {
    if (!this.#valid) return undefined;
    const diff = this.diff.clone();
    this.#dropUnchangedMapEntries(diff);
    // As at a checkout, containers the step created do not exist before it: taking
    // them away undoes their content too.
    const created = (cid: ContainerID): boolean => this.#created(cid);
    for (const cid of [...diff.entries.keys()].filter(created)) diff.delete(cid);
    return {
      peer: this.peer,
      span: { ...this.span },
      deps: this.deps,
      diff,
      movable: this.movable.filter(({ cid }) => !this.#created(cid)),
      treePlacements: this.treePlacements,
      mapDepsWriters: this.mapDepsWriters,
    };
  }

  #created(cid: ContainerID): boolean {
    const match = /^cid:(\d+)@(\d+):/.exec(cid);
    if (match === null || BigInt(match[2]!) !== this.peer) return false;
    const counter = Number(match[1]);
    return counter >= this.span.start && counter < this.span.end;
  }

  /**
   * Leaves out keys that hold the same value before and after the whole step,
   * as a checkout does (Rust's `prune_unchanged_map_entries`). A key without any
   * write before the step always stays, even if it is absent after it too: its
   * undo lets a concurrent write that lost to the step come back.
   */
  #dropUnchangedMapEntries(diff: UndoDiffBatch): void {
    for (const [cid, values] of this.mapValuesAfter) {
      const change = diff.entries.get(cid);
      if (change?.type !== "map") continue;
      const updated = new Map(change.updated);
      for (const [key, after] of values) {
        const entry = updated.get(key);
        if (
          entry !== undefined &&
          this.mapDepsWriters.get(cid)?.get(key) !== undefined &&
          deepValuesEqual(entry.value, after, { isContainer: () => false })
        ) {
          updated.delete(key);
        }
      }
      if (updated.size === change.updated.size) continue;
      if (updated.size === 0) diff.delete(cid);
      else diff.upsert(cid, { type: "map", updated });
    }
  }

  estimatedBytes(): number {
    let total = 64 + this.diff.estimatedBytes() + this.movable.length * 96;
    for (const map of this.treePlacements.values()) total += map.size * 64;
    for (const map of this.mapDepsWriters.values()) total += map.size * 48;
    for (const map of this.mapValuesAfter.values()) total += map.size * 48;
    return total;
  }
}

export interface InternalUndoEvent {
  readonly by: "local" | "import" | "checkout";
  readonly origin: string;
  readonly stateFrom: readonly CodecId[];
  readonly to: readonly CodecId[];
  readonly changesForUndo: UndoDiffBatch;
  readonly publicEvent: LoroEventBatch | undefined;
  readonly localInverse: LocalInverse | undefined;
  readonly undoneBy: number | undefined;
  readonly nextCounter: number;
  readonly peer: PeerID;
}
