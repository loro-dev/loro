import type { Id as CodecId } from "../codec/types";
import { LoroText, type Cursor, type LoroContainer } from "./containers";
import type { LoroDoc } from "./document";
import { parseContainerId } from "./ids";
import {
  ElementRemap,
  hasMissingMovableAnchor,
  MovableListInverse,
} from "./movable-list-undo";
import type {
  ContainerID,
  CounterSpan,
  PeerID,
  TreeID,
  UndoConfig,
  UndoItemValue,
  Value,
} from "./types";
import {
  hasTextMark,
  LocalInverse,
  StepInverse,
  UndoDiffBatch,
  type InternalUndoEvent,
  type UndoDiff,
  type SealedInverse,
  type TreePlacement,
  type IdLp,
} from "./undo-diff";
import {
  ContainerView,
  decideUndoStep,
  Ownership,
  ProvenancePair,
  resolveLiveRemap,
  resolveRemap,
  type DecideResult,
  type UndoHostDoc,
} from "./undo-ownership";
import {
  captureImportedMarks,
  importedMarks,
  MarkedText,
  markSources,
} from "./undo-text-styles";

const MAX_JUDGED_INVERSE_BYTES = 64 * 1024;
const MAX_REPLY_COMMITS = 4;

interface StackItem {
  span: CounterSpan;
  meta: UndoItemValue;
  inverse: StepInverse | undefined;
  readonly cids: Set<ContainerID>;
  readonly textStyleCids: Set<ContainerID>;
  markedTexts: Map<ContainerID, MarkedText> | undefined;
}

interface StackRow {
  readonly items: StackItem[];
  remoteDiff: UndoDiffBatch;
}

interface MissedStretch {
  readonly row: StackRow;
  readonly from: readonly CodecId[];
  readonly to: readonly CodecId[];
}

interface UndoGroup {
  startCounter: number;
  readonly affectedCids: Set<ContainerID>;
  hasItem: boolean;
}

interface UndoneStep {
  readonly kind: "undo" | "redo";
  readonly start: number;
  readonly peerChanges: number;
}

function emptyMeta(): UndoItemValue {
  return { value: null, cursors: [] };
}

function normalizeMeta(
  raw: { readonly value: Value; readonly cursors?: Cursor[] } | undefined,
): UndoItemValue {
  if (raw === undefined) return emptyMeta();
  return {
    value: raw.value,
    cursors: raw.cursors === undefined ? [] : [...raw.cursors],
  };
}

function sameFrontiers(a: readonly CodecId[], b: readonly CodecId[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i]!.peer !== b[i]!.peer || a[i]!.counter !== b[i]!.counter) return false;
  }
  return true;
}

function estimateValueBytes(root: unknown): number {
  let total = 0;
  const stack: unknown[] = [root];
  const seen = new Set<object>();
  while (stack.length > 0) {
    const v = stack.pop();
    if (v === null || v === undefined) continue;
    const t = typeof v;
    if (t === "string") {
      total += 24 + (v as string).length * 2;
      continue;
    }
    if (t !== "object") continue;
    const obj = v as object;
    if (ArrayBuffer.isView(obj)) {
      total += 40 + obj.byteLength;
      continue;
    }
    if (obj instanceof ArrayBuffer) {
      total += 40 + obj.byteLength;
      continue;
    }
    if (seen.has(obj)) continue;
    seen.add(obj);
    if (Array.isArray(obj)) {
      total += 40 + obj.length * 24;
      for (let i = obj.length - 1; i >= 0; i -= 1) {
        stack.push(obj[i]);
      }
      continue;
    }
    if (obj instanceof Map) {
      total += 64 + obj.size * 48;
      for (const [k, val] of obj) {
        total += typeof k === "string" ? k.length * 2 : 16;
        stack.push(val);
      }
      continue;
    }
    const entries = Object.entries(obj as Record<string, unknown>);
    total += 64 + entries.length * 48;
    for (const [k, val] of entries) {
      total += k.length * 2;
      stack.push(val);
    }
  }
  return total;
}

function estimateMetaBytes(meta: UndoItemValue): number {
  return 32 + meta.cursors.length * 48 + estimateValueBytes(meta.value);
}

function estimateItemBytes(item: StackItem): number {
  let total = 96 + estimateMetaBytes(item.meta);
  if (item.inverse !== undefined) total += item.inverse.estimatedBytes();
  total += item.cids.size * 32 + item.textStyleCids.size * 32;
  if (item.markedTexts !== undefined) total += item.markedTexts.size * 64;
  return total;
}

class UndoStack {
  readonly #rows: StackRow[] = [{ items: [], remoteDiff: new UndoDiffBatch() }];
  readonly missed: MissedStretch[] = [];
  /**
   * Containers that the items touch. Ids of items that are gone can stay until
   * the set has doubled, so keeping it costs amortized constant time per id.
   */
  readonly #touched = new Set<ContainerID>();
  #touchedLimit = 64;
  #size = 0;
  #cachedBytes: number | undefined;

  get length(): number {
    return this.#size;
  }

  get isEmpty(): boolean {
    return this.#size === 0;
  }

  get topItem(): StackItem | undefined {
    for (let r = this.#rows.length - 1; r >= 0; r -= 1) {
      const items = this.#rows[r]!.items;
      if (items.length > 0) return items.at(-1);
    }
    return undefined;
  }

  get firstItem(): StackItem | undefined {
    for (let r = 0; r < this.#rows.length; r += 1) {
      const items = this.#rows[r]!.items;
      if (items.length > 0) return items[0];
    }
    return undefined;
  }

  hasTrackedLocalMarks(): boolean {
    if (this.#rows.at(-1)?.remoteDiff.tracksLocalMarks) return true;
    return this.missed.some((m) => m.row.remoteDiff.tracksLocalMarks);
  }

  clear(): void {
    if (
      this.#size === 0 &&
      this.#rows.length === 1 &&
      this.#rows[0]!.items.length === 0 &&
      this.#rows[0]!.remoteDiff.isEmpty &&
      !this.#rows[0]!.remoteDiff.tracksLocalMarks &&
      this.missed.length === 0 &&
      this.#cachedBytes === 0
    ) {
      return;
    }
    this.#rows.length = 0;
    this.#rows.push({ items: [], remoteDiff: new UndoDiffBatch() });
    this.missed.length = 0;
    this.#touched.clear();
    this.#touchedLimit = 64;
    this.#size = 0;
    this.#cachedBytes = 0;
  }

  #noteTouched(item: {
    readonly cids: ReadonlySet<ContainerID>;
    readonly textStyleCids: ReadonlySet<ContainerID>;
    readonly meta: UndoItemValue;
  }): void {
    const note = ({ cids, textStyleCids, meta }: typeof item): void => {
      for (const cid of cids) this.#touched.add(cid);
      for (const cid of textStyleCids) this.#touched.add(cid);
      for (const cursor of meta.cursors) this.#touched.add(cursor.containerId());
    };
    note(item);
    if (this.#touched.size <= this.#touchedLimit) return;
    this.#touched.clear();
    for (const row of this.#rows) {
      for (const kept of row.items) note(kept);
    }
    this.#touchedLimit = Math.max(64, 2 * this.#touched.size);
  }

  /** Whether an item may touch `cid`, with its edits or a saved cursor. */
  touches(cid: ContainerID): boolean {
    return this.#touched.has(cid);
  }

  invalidateBytes(): void {
    this.#cachedBytes = undefined;
  }

  #invalidateBytes(): void {
    this.#cachedBytes = undefined;
  }

  #collapseTrailingEmpty(): void {
    while (this.#rows.length > 1 && this.#rows.at(-1)!.items.length === 0) {
      const popped = this.#rows.pop()!;
      if (!popped.remoteDiff.isEmpty || popped.remoteDiff.tracksLocalMarks) {
        this.#rows.at(-1)!.remoteDiff.composeStackChanges(popped.remoteDiff);
      }
    }
  }

  estimatedBytes(): number {
    if (this.#cachedBytes !== undefined) return this.#cachedBytes;
    let total = 32 + this.missed.length * 48;
    for (const row of this.#rows) {
      total += 32 + row.remoteDiff.estimatedBytes();
      for (const item of row.items) total += estimateItemBytes(item);
    }
    this.#cachedBytes = total;
    return total;
  }

  pushWithMergeCids(
    span: CounterSpan,
    meta: UndoItemValue,
    cids: Set<ContainerID>,
    textStyleCids: Set<ContainerID>,
    inverse: LocalInverse | undefined,
    shouldMerge: boolean,
    mergeGroup: UndoGroup | undefined,
  ): void {
    if (
      shouldMerge &&
      this.#tryMergeTop(span, cids, textStyleCids, inverse, mergeGroup)
    ) {
      return;
    }
    // The items of a row are older than its remote changes, which their undo
    // crosses. A new item is not, so it never joins a row that has some.
    const last = this.#rows.at(-1)!;
    const shouldStartNewRow = !last.remoteDiff.isEmpty;
    const item: StackItem = {
      span: { start: span.start, end: span.end },
      meta,
      inverse: StepInverse.of(inverse),
      cids,
      textStyleCids,
      markedTexts: undefined,
    };
    if (shouldStartNewRow) {
      this.#rows.push({
        items: [item],
        remoteDiff: last.remoteDiff.nextStackRow(),
      });
    } else {
      last.items.push(item);
    }
    this.#size += 1;
    this.#noteTouched(item);
    this.#invalidateBytes();
  }

  tryMergeTop(
    span: CounterSpan,
    cids: ReadonlySet<ContainerID>,
    textStyleCids: ReadonlySet<ContainerID>,
    inverse: LocalInverse | undefined,
    mergeGroup: UndoGroup | undefined,
  ): boolean {
    return this.#tryMergeTop(span, cids, textStyleCids, inverse, mergeGroup);
  }

  #tryMergeTop(
    span: CounterSpan,
    cids: ReadonlySet<ContainerID>,
    textStyleCids: ReadonlySet<ContainerID>,
    inverse: LocalInverse | undefined,
    mergeGroup: UndoGroup | undefined,
  ): boolean {
    const row = this.#rows.at(-1)!;
    const top = row.items.at(-1);
    if (top === undefined) return false;
    if (top.span.end !== span.start) return false;

    if (!row.remoteDiff.isEmpty) {
      // As in Rust, only an open group goes on after a peer's change to the
      // containers of a step, and only if it did not touch the group's own.
      if (mergeGroup === undefined) return false;
      for (const cid of row.remoteDiff.entries.keys()) {
        if (top.cids.has(cid) || cids.has(cid) || mergeGroup.affectedCids.has(cid)) {
          return false;
        }
      }
    }

    top.span = { start: top.span.start, end: span.end };
    top.inverse = top.inverse?.chain(inverse);
    for (const cid of cids) top.cids.add(cid);
    for (const cid of textStyleCids) top.textStyleCids.add(cid);
    this.#noteTouched({ cids, textStyleCids, meta: emptyMeta() });
    this.#invalidateBytes();
    return true;
  }

  pop():
    | { item: StackItem; remoteDiff: UndoDiffBatch; rowRemote: UndoDiffBatch }
    | undefined {
    this.#collapseTrailingEmpty();
    const row = this.#rows.at(-1)!;
    if (row.items.length === 0) {
      row.remoteDiff.clear();
      this.missed.length = 0;
      return undefined;
    }
    const item = row.items.pop()!;
    this.#size -= 1;
    const rowRemote = row.remoteDiff;
    const remoteCopy = rowRemote.clone();
    this.#invalidateBytes();
    return { item, remoteDiff: remoteCopy, rowRemote };
  }

  restorePopped(item: StackItem): void {
    const last = this.#rows.at(-1)!;
    last.items.push(item);
    this.#size += 1;
    this.#noteTouched(item);
    this.#invalidateBytes();
  }

  /**
   * The popped step of `row` is given up and its `edits` stay in the document,
   * so the steps before it are rebased over them, like over remote changes.
   */
  keepEditsOf(rowRemote: UndoDiffBatch, edits: UndoDiffBatch): void {
    const row = this.#rows.find((candidate) => candidate.remoteDiff === rowRemote);
    if (row === undefined) return;
    edits.composeStackChanges(rowRemote);
    row.remoteDiff = edits;
    this.#invalidateBytes();
  }

  sealMissedChanges(from: readonly CodecId[], to: readonly CodecId[]): void {
    if (this.#size === 0) return;
    this.#invalidateBytes();
    const row = this.#rows.at(-1)!;
    this.missed.push({
      row,
      from: from.map((d) => ({ ...d })),
      to: to.map((d) => ({ ...d })),
    });
    this.#rows.push({
      items: [],
      remoteDiff: row.remoteDiff.nextStackRow(),
    });
  }

  composeRemoteEvent(
    diff: UndoDiffBatch,
    source: "ready" | "skipped" | "import" = "ready",
    context?: {
      readonly doc: LoroDoc;
      readonly peer: bigint;
      readonly stateFrom: readonly CodecId[];
      readonly to: readonly CodecId[];
    },
  ): void {
    if (this.#size === 0 || diff.recordsNothing) return;
    const row = this.#rows.at(-1)!;
    const hasAnyMark = diff.order.some((cid) => {
      const d = diff.entries.get(cid);
      return d !== undefined && hasTextMark(d);
    });
    if (source === "skipped") {
      if (!row.remoteDiff.tracksLocalMarks && hasAnyMark) {
        row.remoteDiff.trackLocalMarks();
      }
      row.remoteDiff.recordChanges(
        diff,
        row.remoteDiff.tracksLocalMarks
          ? (_cid, d) =>
              d.type === "text" && hasTextMark(d)
                ? { type: "text", diff: markSources(d.diff, true) }
                : d
          : undefined,
      );
      this.#invalidateBytes();
      return;
    }
    if (source === "import" && context !== undefined) {
      if (!row.remoteDiff.tracksLocalMarks || !hasAnyMark) {
        row.remoteDiff.recordChanges(diff);
        this.#invalidateBytes();
        return;
      }
      const now = context.doc._frontiersCodec();
      if (!sameFrontiers(now, context.to) || context.doc.getPendingTxnLength() > 0) {
        this.sealMissedChanges(context.stateFrom, context.to);
        return;
      }
      row.remoteDiff.recordChanges(diff, (cid, d) => {
        if (d.type !== "text" || !hasTextMark(d)) return d;
        const c = context.doc.getContainerById(cid);
        return importedMarks(d, c instanceof LoroText ? c : undefined, context.peer);
      });
      this.#invalidateBytes();
      return;
    }
    row.remoteDiff.recordChanges(diff);
    this.#invalidateBytes();
  }

  transformBasedOnThisDelta(stepInverse: UndoDiffBatch): void {
    if (stepInverse.isEmpty) return;
    const topRow = this.#rows.at(-1);
    if (topRow === undefined) return;
    topRow.remoteDiff.transformRemoteOverStep(stepInverse);
    this.#invalidateBytes();
  }

  copyRecordedChanges(
    pairs: readonly (readonly [ContainerID, ContainerID])[],
    performing?: UndoDiffBatch,
  ): void {
    if (pairs.length === 0) return;
    for (const row of this.#rows) {
      row.remoteDiff.copyRecordedChanges(
        pairs,
        performing !== undefined && row.remoteDiff !== performing,
      );
    }
    this.#invalidateBytes();
  }

  /** Only stores `meta` when `span` starts at the top item's start (keeps first-commit meta on merge). */
  setMeta(meta: UndoItemValue, span: CounterSpan): void {
    const top = this.topItem;
    if (top !== undefined && top.span.start === span.start) {
      top.meta = meta;
      this.#noteTouched(top);
      this.#invalidateBytes();
    }
  }

  spanFrom(start: number): CounterSpan | undefined {
    for (let r = this.#rows.length - 1; r >= 0; r -= 1) {
      const items = this.#rows[r]!.items;
      for (let i = items.length - 1; i >= 0; i -= 1) {
        if (items[i]!.span.start === start) return { ...items[i]!.span };
      }
    }
    return undefined;
  }

  dropOldest(): StackItem | undefined {
    while (this.#rows.length > 1 && this.#rows[0]!.items.length === 0) {
      const droppedRow = this.#rows.shift()!;
      for (let i = this.missed.length - 1; i >= 0; i -= 1) {
        if (this.missed[i]!.row === droppedRow) this.missed.splice(i, 1);
      }
    }
    const row = this.#rows[0]!;
    if (row.items.length === 0) {
      row.remoteDiff.clear();
      this.missed.length = 0;
      return undefined;
    }
    const dropped = row.items.shift()!;
    this.#size -= 1;
    if (row.items.length === 0) {
      if (this.#rows.length > 1) {
        const droppedRow = this.#rows.shift()!;
        for (let i = this.missed.length - 1; i >= 0; i -= 1) {
          if (this.missed[i]!.row === droppedRow) this.missed.splice(i, 1);
        }
      } else {
        row.remoteDiff.clear();
        this.missed.length = 0;
      }
    }
    this.#invalidateBytes();
    return dropped;
  }

  dropDeadTopSteps(
    judge: (item: StackItem, later: UndoDiffBatch) => UndoDiffBatch | undefined,
  ): number {
    let skipped = 0;
    while (this.#size > 0) {
      this.#collapseTrailingEmpty();
      const row = this.#rows.at(-1)!;
      if (row.items.length === 0) break;
      const item = row.items.at(-1)!;
      const deadInverse = judge(item, row.remoteDiff);
      if (deadInverse === undefined) break;
      row.items.pop();
      this.#size -= 1;
      if (!deadInverse.isEmpty) {
        row.remoteDiff.transformRemoteOverStep(deadInverse);
      }
      if (row.items.length === 0) {
        if (this.#rows.length > 1) {
          const popped = this.#rows.pop()!;
          if (!popped.remoteDiff.isEmpty || popped.remoteDiff.tracksLocalMarks) {
            this.#rows.at(-1)!.remoteDiff.composeStackChanges(popped.remoteDiff);
          }
        } else {
          row.remoteDiff.clear();
          this.missed.length = 0;
        }
      }
      this.#invalidateBytes();
      skipped += 1;
    }
    return skipped;
  }

  trimToMaxSteps(maxSteps: number): boolean {
    const limit = Math.max(0, maxSteps);
    let dropped = false;
    while (this.#size > limit) {
      if (this.dropOldest() === undefined) break;
      dropped = true;
    }
    return dropped;
  }

  /** Where the oldest step starts. Steps are stacked in the order they were made. */
  get oldestCounter(): number | undefined {
    return this.#rows.find((row) => row.items.length > 0)?.items[0]!.span.start;
  }

  allSpans(): CounterSpan[] {
    const spans: CounterSpan[] = [];
    for (const row of this.#rows) {
      for (const item of row.items) spans.push(item.span);
    }
    return spans;
  }

  hasRemoteConflictWith(cids: ReadonlySet<ContainerID>): boolean {
    const row = this.#rows.at(-1);
    if (row === undefined || row.remoteDiff.isEmpty) return false;
    for (const cid of cids) {
      if (row.remoteDiff.entries.has(cid)) return true;
    }
    return false;
  }
}

let nextReplyToken = 1;

export class UndoManager {
  readonly #doc: LoroDoc;
  readonly #replyToken: number;
  #peer: PeerID;
  #nextCounter: number;
  #peerChanges = 0;
  /** The last step that threw, and the version of the document it threw on. */
  #failedStep: { readonly item: StackItem; readonly version: CodecId[] } | undefined;

  readonly #undo = new UndoStack();
  readonly #redo = new UndoStack();
  readonly #excludeOriginPrefixes = new Set<string>();
  readonly #containerRemap = new Map<ContainerID, ContainerID>();
  readonly #elementRemap = new ElementRemap();
  readonly #provenance = new ProvenancePair();

  #mergeInterval: number;
  #maxUndoSteps: number;
  #maxUndoBytes: number;
  #onPush: UndoConfig["onPush"];
  #onPop: UndoConfig["onPop"];

  #paused = false;
  #group: UndoGroup | undefined;
  #lastUndoTime = 0;
  #inSyncWith: readonly CodecId[] | undefined;
  #processingUndo = false;
  #processingInverses: (LocalInverse | undefined)[] | undefined;
  #processingStepEndCounter: number | undefined;
  #lastPoppedSelection: Cursor[] | undefined;
  #undoneStep: UndoneStep | undefined;
  #pendingReplies: InternalUndoEvent[] = [];
  #lastTextCopy = 0;
  #provenanceDirty = false;
  /** Provenance entries that the last scan kept. */
  #provenancePrunedTo = 32;
  #remapPrunedTo = 32;
  #destroyed = false;

  readonly #unsubscribeUndo: () => void;
  readonly #unsubscribePeer: () => void;

  constructor(doc: LoroDoc, config: UndoConfig = {}) {
    this.#doc = doc;
    this.#replyToken = nextReplyToken++;
    this.#peer = doc.peerIdStr;
    this.#nextCounter = doc._getCounterEnd(doc.peerId);
    const rawMerge = config.mergeInterval;
    this.#mergeInterval =
      rawMerge === undefined
        ? 1000
        : rawMerge === Infinity
          ? Infinity
          : !Number.isFinite(rawMerge)
            ? 0
            : Math.max(0, Math.trunc(rawMerge));
    const rawSteps = config.maxUndoSteps;
    this.#maxUndoSteps =
      rawSteps === undefined
        ? 100
        : rawSteps === Infinity
          ? Number.MAX_SAFE_INTEGER
          : !Number.isFinite(rawSteps)
            ? 0
            : Math.max(0, Math.trunc(rawSteps));
    const rawBytes = config.maxUndoBytes;
    this.#maxUndoBytes =
      rawBytes !== undefined && Number.isFinite(rawBytes) && rawBytes >= 0
        ? Math.trunc(rawBytes)
        : Infinity;
    this.#onPush = config.onPush;
    this.#onPop = config.onPop;
    for (const prefix of config.excludeOriginPrefixes ?? []) {
      this.#excludeOriginPrefixes.add(prefix);
    }
    this.#unsubscribeUndo = doc._subscribeUndoInternal((event) =>
      this.#onDocEvent(event),
    );
    this.#unsubscribePeer = doc._subscribePeerId((peer, nextCounter) =>
      this.#onPeerChange(peer, nextCounter),
    );
  }

  free(): void {
    this.destroy();
  }

  destroy(): void {
    if (this.#destroyed) return;
    this.#destroyed = true;
    this.#unsubscribeUndo();
    this.#unsubscribePeer();
    this.clear();
  }

  peer(): PeerID {
    return this.#peer;
  }

  undo(): boolean {
    return this.#perform(true);
  }

  redo(): boolean {
    return this.#perform(false);
  }

  groupStart(): void {
    if (this.#doc.isDetached() && !this.#doc.isDetachedEditingEnabled()) {
      throw new Error("Edit is not allowed when the doc is in the detached mode.");
    }
    if (this.#group !== undefined) {
      throw new Error("There is already an active undo group, call `group_end` first");
    }
    this.#doc.commit();
    this.#group = {
      startCounter: this.#doc._getCounterEnd(BigInt(this.#peer)),
      affectedCids: new Set(),
      hasItem: false,
    };
  }

  groupEnd(): void {
    if (this.#group === undefined) return;
    this.#doc.commit();
    this.#group = undefined;
  }

  canUndo(): boolean {
    return this.#undo.length > 0;
  }

  canRedo(): boolean {
    return this.#redo.length > 0;
  }

  topUndoValue(): unknown {
    return this.#undo.topItem?.meta.value;
  }

  topRedoValue(): unknown {
    return this.#redo.topItem?.meta.value;
  }

  setMaxUndoSteps(steps: number): void {
    if (!Number.isSafeInteger(steps) || steps < 0) {
      throw new RangeError("max undo steps must be a nonnegative integer");
    }
    this.#maxUndoSteps = steps;
    if (this.#undo.trimToMaxSteps(steps)) {
      this.#provenanceDirty = true;
      this.#reconcileTables();
    }
  }

  setMaxUndoBytes(maxBytes: number): void {
    if (maxBytes !== Infinity && (!Number.isSafeInteger(maxBytes) || maxBytes < 0)) {
      throw new RangeError("maxUndoBytes must be a non-negative integer");
    }
    this.#maxUndoBytes = maxBytes;
    this.#shrinkToFit();
  }

  usedBytes(): number {
    return (
      this.#undo.estimatedBytes() +
      this.#redo.estimatedBytes() +
      this.#provenance.estimatedBytes() +
      this.#elementRemap.estimatedBytes() +
      this.#containerRemap.size * 64
    );
  }

  setMergeInterval(interval: number): void {
    if (!Number.isFinite(interval) || interval < 0) {
      throw new RangeError("merge interval must be nonnegative");
    }
    this.#mergeInterval = interval;
  }

  addExcludeOriginPrefix(prefix: string): void {
    this.#excludeOriginPrefixes.add(prefix);
  }

  setOnPush(callback: UndoConfig["onPush"]): void {
    this.#onPush = callback;
  }

  setOnPop(callback: UndoConfig["onPop"]): void {
    this.#onPop = callback;
  }

  clear(): void {
    this.#undo.clear();
    this.#redo.clear();
    this.#containerRemap.clear();
    this.#elementRemap.clear();
    this.#provenance.clear();
    this.#lastPoppedSelection = undefined;
    this.#undoneStep = undefined;
    this.#lastTextCopy = 0;
    this.#provenanceDirty = false;
  }

  clearUndo(): void {
    this.#undo.clear();
    this.#provenanceDirty = true;
    this.#reconcileTables();
  }

  clearRedo(): void {
    this.#redo.clear();
    this.#provenanceDirty = true;
    this.#reconcileTables();
  }

  pause(): void {
    this.#paused = true;
  }

  resume(): void {
    this.#paused = false;
    this.#catchUp();
  }

  isPaused(): boolean {
    return this.#paused;
  }

  /** Number of merged contiguous counter ranges across both stacks (internal). */
  _trackedRangeCount(): number {
    const spans = [...this.#undo.allSpans(), ...this.#redo.allSpans()].filter(
      (s) => s.end > s.start,
    );
    if (spans.length === 0) return 0;
    spans.sort((a, b) => a.start - b.start || a.end - b.end);
    let count = 1;
    let curEnd = spans[0]!.end;
    for (let i = 1; i < spans.length; i += 1) {
      const s = spans[i]!;
      if (s.start <= curEnd) {
        if (s.end > curEnd) curEnd = s.end;
      } else {
        count += 1;
        curEnd = s.end;
      }
    }
    return count;
  }

  #stack(isUndo: boolean): UndoStack {
    return isUndo ? this.#undo : this.#redo;
  }

  #onPeerChange(peer: PeerID, nextCounter: number): void {
    this.#inSyncWith = undefined;
    this.#nextCounter = nextCounter;
    this.#peerChanges += 1;
    if (this.#group !== undefined) {
      this.#group = {
        startCounter: nextCounter,
        affectedCids: new Set(),
        hasItem: false,
      };
    }
    this.clear();
    this.#peer = peer;
  }

  #observe(stateFrom: readonly CodecId[], stateTo: readonly CodecId[]): void {
    if (this.#inSyncWith !== undefined && !sameFrontiers(this.#inSyncWith, stateFrom)) {
      if (
        !this.#doc._movedWithoutVisibleChange(this.#inSyncWith, stateFrom) &&
        this.#doc._isVersionAhead(stateFrom, this.#inSyncWith)
      ) {
        this.#undo.sealMissedChanges(this.#inSyncWith, stateFrom);
        this.#redo.sealMissedChanges(this.#inSyncWith, stateFrom);
      }
    }
    this.#inSyncWith = stateTo.map((d) => ({ ...d }));
  }

  #catchUp(): void {
    if (this.#doc.getPendingTxnLength() > 0) return;
    const isTracked = (): boolean =>
      this.#undo.hasTrackedLocalMarks() || this.#redo.hasTrackedLocalMarks();
    const read = (from: readonly CodecId[], to: readonly CodecId[]): UndoDiffBatch => {
      const tracked = isTracked();
      const peerBig = BigInt(this.#peer);
      const caught = this.#doc._diffUndoRange(from, to, {
        changesOnly: false,
        ...(tracked
          ? {
              onAtTo: (batch) => {
                captureImportedMarks(this.#doc, batch, peerBig);
              },
            }
          : {}),
      });
      return caught.diff;
    };
    const now = this.#doc._frontiersCodec();
    const nothingChanged =
      this.#inSyncWith !== undefined &&
      !sameFrontiers(this.#inSyncWith, now) &&
      this.#doc._movedWithoutVisibleChange(this.#inSyncWith, now);
    const ahead =
      this.#inSyncWith !== undefined &&
      !sameFrontiers(this.#inSyncWith, now) &&
      !nothingChanged &&
      this.#doc._isVersionAhead(now, this.#inSyncWith);

    const noted = [...this.#undo.missed, ...this.#redo.missed];
    const stretches: {
      readonly from: readonly CodecId[];
      readonly to: readonly CodecId[];
      readonly diff: UndoDiffBatch;
    }[] = [];
    for (const stretch of noted) {
      if (
        !stretches.some(
          (s) => sameFrontiers(s.from, stretch.from) && sameFrontiers(s.to, stretch.to),
        )
      ) {
        stretches.push({
          from: stretch.from,
          to: stretch.to,
          diff: read(stretch.from, stretch.to),
        });
      }
    }
    const newlyMissed = ahead ? read(this.#inSyncWith!, now) : undefined;
    for (const stretch of noted) {
      const found = stretches.find(
        (s) => sameFrontiers(s.from, stretch.from) && sameFrontiers(s.to, stretch.to),
      )!;
      stretch.row.remoteDiff.recordChanges(found.diff);
    }
    this.#undo.missed.length = 0;
    this.#redo.missed.length = 0;
    this.#undo.invalidateBytes();
    this.#redo.invalidateBytes();
    if (newlyMissed !== undefined) {
      this.#undo.composeRemoteEvent(newlyMissed, "ready");
      this.#redo.composeRemoteEvent(newlyMissed, "ready");
    }
    if (
      this.#inSyncWith === undefined ||
      sameFrontiers(this.#inSyncWith, now) ||
      ahead ||
      nothingChanged
    ) {
      this.#inSyncWith = now;
    }
  }

  #isExcluded(origin: string): boolean {
    if (origin.length === 0) return false;
    for (const prefix of this.#excludeOriginPrefixes) {
      if (origin.startsWith(prefix)) return true;
    }
    return false;
  }

  #isDisjointWithGroup(diff: UndoDiffBatch): boolean {
    if (this.#group === undefined) return true;
    for (const cid of diff.entries.keys()) {
      if (this.#group.affectedCids.has(cid)) return false;
    }
    return true;
  }

  /**
   * The changes that a step on a stack has to cross (Rust's
   * `UndoManagerInner::compose_remote_event`). The rest would only keep the next
   * local edit from merging into the step it belongs to.
   */
  #relevantChanges(changes: UndoDiffBatch): UndoDiffBatch {
    if (this.#undo.isEmpty && this.#redo.isEmpty) return changes;
    let copies: Set<ContainerID> | undefined;
    const isRelevant = (cid: ContainerID, diff: UndoDiff): boolean => {
      if (
        diff.type === "tree" ||
        this.#undo.touches(cid) ||
        this.#redo.touches(cid) ||
        this.#group?.affectedCids.has(cid) === true ||
        this.#containerRemap.has(cid) ||
        this.#lastPoppedSelection?.some((cursor) => cursor.containerId() === cid) === true
      ) {
        return true;
      }
      if (this.#containerRemap.size === 0) return false;
      copies ??= new Set(this.#containerRemap.values());
      return copies.has(cid);
    };
    return changes.filter(isRelevant);
  }

  #onDocEvent(event: InternalUndoEvent): void {
    if (event.by === "checkout") {
      if (this.#paused) {
        // Leave stacks intact; catchUp compares version on resume.
        return;
      }
      this.#inSyncWith = undefined;
      this.#group = undefined;
      this.#nextCounter = event.nextCounter;
      this.clear();
      return;
    }

    if (event.by === "import") {
      const disjoint = this.#isDisjointWithGroup(event.changesForUndo);
      this.#observe(event.stateFrom, event.to);
      const importContext = {
        doc: this.#doc,
        peer: BigInt(this.#peer),
        stateFrom: event.stateFrom,
        to: event.to,
      };
      const relevant = this.#relevantChanges(event.changesForUndo);
      this.#undo.composeRemoteEvent(relevant, "import", importContext);
      this.#redo.composeRemoteEvent(relevant, "import", importContext);
      if (!disjoint) {
        this.#group = undefined;
      }
      this.#shrinkToFit();
      return;
    }

    // Local commit.
    const peerBig = BigInt(this.#peer);
    const localHead = event.to.find((id) => id.peer === peerBig);
    const stateAfter = localHead !== undefined ? [localHead] : event.to;
    this.#observe(event.stateFrom, stateAfter);

    if (this.#processingUndo) {
      if (event.undoneBy === this.#replyToken) {
        this.#pendingReplies.push(event);
      } else {
        if (this.#processingInverses !== undefined) {
          this.#processingInverses.push(event.localInverse);
        }
        if (localHead !== undefined) {
          this.#processingStepEndCounter = localHead.counter + 1;
        }
      }
      return;
    }

    if (localHead === undefined) return;
    const latestCounter = localHead.counter + 1;
    if (this.#paused || this.#isExcluded(event.origin)) {
      this.#recordExcluded(event, latestCounter);
      return;
    }
    if (event.undoneBy === this.#replyToken) {
      this.#recordReply(event, latestCounter);
      return;
    }

    const spanStart = this.#nextCounter;
    if (spanStart >= latestCounter) {
      this.#nextCounter = latestCounter;
      return;
    }
    const span: CounterSpan = { start: spanStart, end: latestCounter };
    const affectedCids = new Set<ContainerID>(event.changesForUndo.order);
    const textStyleCids = new Set<ContainerID>();
    for (const [cid, d] of event.changesForUndo.entries) {
      if (
        d.type === "text" &&
        d.diff.some((it) => it.hasMark || it.attributes !== undefined)
      ) {
        textStyleCids.add(cid);
      }
    }
    const now = Date.now();
    const shouldMerge =
      this.#group !== undefined
        ? this.#group.hasItem
        : this.#mergeInterval > 0 &&
          this.#lastUndoTime > 0 &&
          now >= this.#lastUndoTime &&
          now - this.#lastUndoTime < this.#mergeInterval;

    this.#redo.clear();
    this.#lastPoppedSelection = undefined;
    this.#undoneStep = undefined;

    const prevLen = this.#undo.length;
    const mergeGroup = shouldMerge ? this.#group : undefined;
    const inverse =
      event.localInverse !== undefined &&
      event.localInverse.span.start === span.start &&
      event.localInverse.span.end === span.end
        ? event.localInverse
        : undefined;

    this.#undo.pushWithMergeCids(
      span,
      emptyMeta(),
      affectedCids,
      textStyleCids,
      inverse,
      shouldMerge,
      mergeGroup,
    );
    if (this.#undo.length > prevLen) {
      this.#lastUndoTime = now;
    }
    if (this.#group !== undefined) {
      for (const cid of affectedCids) this.#group.affectedCids.add(cid);
      this.#group.hasItem = true;
    }
    this.#nextCounter = latestCounter;

    // Item is ALREADY on the stack when onPush runs (so canUndo() is true inside onPush).
    try {
      if (this.#onPush !== undefined) {
        const meta = normalizeMeta(
          this.#onPush(true, { start: span.start, end: span.end }, event.publicEvent),
        );
        this.#undo.setMeta(meta, span);
      }
    } finally {
      this.#shrinkToFit();
    }
  }

  #recordExcluded(event: InternalUndoEvent, latestCounter: number): void {
    const relevant = this.#relevantChanges(event.changesForUndo);
    this.#undo.composeRemoteEvent(relevant, "skipped", undefined);
    this.#redo.composeRemoteEvent(relevant, "skipped", undefined);
    this.#shrinkToFit();
    this.#nextCounter = Math.max(this.#nextCounter, latestCounter);
  }

  #recordReply(event: InternalUndoEvent, latestCounter: number): void {
    const step = this.#undoneStep;
    const span: CounterSpan = { start: this.#nextCounter, end: latestCounter };
    const canJoin =
      step !== undefined &&
      step.peerChanges === this.#peerChanges &&
      span.start < span.end &&
      this.#stack(step.kind === "undo").topItem?.span.start === step.start;
    if (canJoin) {
      const targetStack = this.#stack(step.kind === "undo");
      const top = targetStack.topItem!;
      const group: UndoGroup = {
        startCounter: span.start,
        affectedCids: new Set([...top.cids, ...event.changesForUndo.order]),
        hasItem: true,
      };
      const cids = new Set<ContainerID>(event.changesForUndo.order);
      const styleCids = new Set<ContainerID>();
      const inv =
        event.localInverse !== undefined &&
        event.localInverse.span.start === span.start &&
        event.localInverse.span.end === span.end
          ? event.localInverse
          : undefined;
      if (targetStack.tryMergeTop(span, cids, styleCids, inv, group)) {
        this.#nextCounter = latestCounter;
        // Move positions on the opposite stack without letting reply values override them.
        const moved = new UndoDiffBatch();
        for (const [cid, d] of event.changesForUndo.entries) {
          if (d.type === "text" || d.type === "list") {
            moved.upsert(cid, d);
          }
        }
        this.#stack(step.kind !== "undo").composeRemoteEvent(moved, "ready");
        this.#shrinkToFit();
        return;
      }
    }
    this.#recordExcluded(event, latestCounter);
  }

  #skipDeadSteps(isUndo: boolean): void {
    if (this.#doc.isDetached()) return;
    if (this.#undo.missed.length > 0 || this.#redo.missed.length > 0) return;
    const now = this.#doc._frontiersCodec();
    if (this.#inSyncWith !== undefined && !sameFrontiers(this.#inSyncWith, now)) {
      return;
    }
    const peerBig = BigInt(this.#peer);
    const stack = this.#stack(isUndo);
    const skipped = stack.dropDeadTopSteps((item, later) =>
      this.#deadStepInverse(peerBig, item, later),
    );
    if (skipped > 0) {
      this.#provenanceDirty = true;
    }
  }

  #deadStepInverse(
    peerBig: bigint,
    item: StackItem,
    later: UndoDiffBatch,
  ): UndoDiffBatch | undefined {
    const inv = item.inverse;
    if (inv === undefined) return undefined;
    if (inv.estimatedBytes() > MAX_JUDGED_INVERSE_BYTES) return undefined;
    const spans = this.#doc._splitSpanBasedOnDeps(peerBig, item.span);
    if (spans.length !== 1) return undefined;
    const { span, deps } = spans[0]!;
    const sealed = inv.seal();
    if (
      sealed === undefined ||
      sealed.span.start !== span.start ||
      sealed.span.end !== span.end ||
      !sameFrontiers(sealed.deps, deps)
    ) {
      return undefined;
    }

    const host: UndoHostDoc = this.#doc;
    // Content the step puts back (inserts/counter) is always alive while container isn't Gone.
    for (const [cid, d] of sealed.diff.entries) {
      if (d.type === "text" && d.diff.some((it) => (it.insert?.length ?? 0) > 0)) {
        if (host._containerPresence(cid) !== "gone") return undefined;
      }
      if (d.type === "list" && d.diff.some((it) => (it.insert?.length ?? 0) > 0)) {
        if (host._containerPresence(cid) !== "gone") return undefined;
      }
      if (d.type === "counter" && !d.sum.isZero) {
        if (host._containerPresence(cid) !== "gone") return undefined;
      }
    }

    const stepOps = this.#doc._stepOps(peerBig, item.span);
    if (stepOps === undefined) return undefined;

    const diff = sealed.diff.clone();
    const view = new ContainerView(this.#containerRemap, peerBig, item.span);
    view.rebase(host, diff, later, "dry-run");
    const movableInverses = sealed.movable.map((r) => MovableListInverse.fromRecorded(r));
    const ownership = new Ownership(stepOps, this.#provenance, later);
    if (
      hasMissingMovableAnchor(host, movableInverses, view, this.#elementRemap, ownership)
    ) {
      return undefined;
    }

    const decided = decideUndoStep(
      host,
      diff,
      view,
      ownership,
      deps,
      sealed.mapDepsWriters,
      sealed.treePlacements,
      movableInverses,
      this.#elementRemap,
      new Map(),
      "dry-run",
      item.textStyleCids,
      item.span,
    );
    if (!decided.isCompletelyEmpty) return undefined;
    return sealed.diff;
  }

  #perform(isUndo: boolean): boolean {
    if (this.#paused) return false;
    this.#doc.commit();
    this.#catchUp();
    this.#skipDeadSteps(isUndo);

    const peerBig = BigInt(this.#peer);
    const endCounter = this.#doc._getCounterEnd(peerBig);
    const source = this.#stack(isUndo);
    const poppedEntry = source.pop();
    if (poppedEntry === undefined) return false;

    const { item, remoteDiff, rowRemote } = poppedEntry;
    const nextAffectedCids = new Set<ContainerID>(item.cids);
    const nextTextStyleCids = new Set<ContainerID>(item.textStyleCids);

    this.#processingUndo = true;
    this.#processingInverses = [];
    this.#processingStepEndCounter = undefined;
    this.#pendingReplies = [];

    let executed = false;
    let committed = false;
    let callbackError: { readonly error: unknown } | undefined;
    let appliedStepDiff: UndoDiffBatch | undefined;
    let newCopies: [ContainerID, ContainerID][] = [];
    let newCounter = endCounter;
    let poppedMeta: UndoItemValue | undefined;
    let nextPushSelection: Cursor[] | undefined;
    let pushedInfo: { span: CounterSpan; loopCursors: Cursor[] | undefined } | undefined;
    const opposite = this.#stack(!isUndo);

    try {
      const prepared = this.#prepareStep(peerBig, item, remoteDiff);
      if (prepared !== undefined) {
        const { decided, view, beforeDiff, stepDeps } = prepared;
        appliedStepDiff = beforeDiff;
        if (beforeDiff !== undefined) {
          for (const cid of beforeDiff.order) nextAffectedCids.add(cid);
          for (const cid of nextAffectedCids) {
            const resolved = resolveRemap(view.map, cid);
            if (resolved !== cid) nextAffectedCids.add(resolved);
          }
        }
        for (const [cid] of decided.styleWrites.visible) nextTextStyleCids.add(cid);
        for (const cid of decided.styleWrites.deferred.keys()) nextTextStyleCids.add(cid);
        for (const [cid, d] of decided.diff.entries) {
          if (
            d.type === "text" &&
            d.diff.some((it) => it.retain !== undefined && it.attributes !== undefined)
          ) {
            nextTextStyleCids.add(cid);
          }
        }

        const result = this.#doc._applyUndoStep(
          decided,
          view.map,
          this.#elementRemap,
          this.#replyToken,
          stepDeps,
        );
        committed = true;
        callbackError = result.callbackError;
        newCopies = result.newCopies;
        // For a container the step recreated, the inverse is its whole content:
        // nothing its earlier recorded changes are rebased over.
        for (const [original] of newCopies) appliedStepDiff?.delete(original);
        this.#provenance.recordLog(result.restoreLog);
        for (const [k, v] of view.map) {
          this.#containerRemap.set(k, v);
        }
        for (const [k, v] of newCopies) {
          this.#containerRemap.set(k, v);
        }
        this.#elementRemap.endStep(true);

        if (appliedStepDiff !== undefined) {
          source.transformBasedOnThisDelta(appliedStepDiff);
          for (const d of appliedStepDiff.entries.values()) {
            if (d.type === "text" && d.diff.some((it) => (it.insert?.length ?? 0) > 0)) {
              this.#lastTextCopy = Math.max(this.#lastTextCopy, endCounter);
              break;
            }
          }
        }
      }
      newCounter = this.#processingStepEndCounter ?? this.#doc._getCounterEnd(peerBig);
      this.#nextCounter = newCounter;
      this.#provenanceDirty = true;

      if (newCopies.length > 0) {
        source.copyRecordedChanges(newCopies, rowRemote);
        this.#stack(!isUndo).copyRecordedChanges(newCopies);
      }

      // Flush any subscriber replies captured during step delivery.
      const replies = this.#pendingReplies;
      this.#pendingReplies = [];

      // Transform cursors for onPop.
      const transformedCursors = item.meta.cursors.map((cursor) => {
        const cid = resolveLiveRemap(
          this.#doc,
          this.#containerRemap,
          peerBig,
          item.span,
          cursor.containerId(),
        );
        return this.#doc._transformUndoCursor(cursor, cid, remoteDiff);
      });
      poppedMeta = {
        value: item.meta.value,
        cursors: transformedCursors,
      };
      if (this.#onPop !== undefined) {
        const prevLoop = this.#lastPoppedSelection;
        nextPushSelection = prevLoop;
        this.#lastPoppedSelection = transformedCursors;
      }

      if (endCounter !== newCounter) {
        const pushedSpan: CounterSpan = { start: endCounter, end: newCounter };
        const loopCursors = isUndo && opposite.isEmpty ? undefined : nextPushSelection;
        const meta: UndoItemValue = {
          value: null,
          cursors: loopCursors === undefined ? [] : [...loopCursors],
        };
        const recorded = this.#chainProcessingInverses(endCounter, newCounter);
        opposite.pushWithMergeCids(
          pushedSpan,
          meta,
          nextAffectedCids,
          nextTextStyleCids,
          recorded,
          false,
          undefined,
        );
        this.#undoneStep = {
          kind: isUndo ? "redo" : "undo",
          start: pushedSpan.start,
          peerChanges: this.#peerChanges,
        };
        pushedInfo = { span: pushedSpan, loopCursors };
        executed = true;
      }

      this.#processingUndo = false;
      this.#processingInverses = undefined;
      this.#processingStepEndCounter = undefined;

      // Apply pending reply commits now that opposite stack item exists.
      for (let i = 0; i < Math.min(replies.length, MAX_REPLY_COMMITS); i += 1) {
        const r = replies[i]!;
        this.#recordReply(r, r.nextCounter);
      }
    } catch (error) {
      this.#processingUndo = false;
      this.#processingInverses = undefined;
      this.#processingStepEndCounter = undefined;
      this.#pendingReplies = [];
      if (!committed) {
        this.#elementRemap.endStep(false);
        // Unknown-container errors consume the step (context/unknown-containers.md).
        const isUnknownErr =
          error instanceof Error &&
          (error.message.includes("Unknown") ||
            error.message.includes("unknown container"));
        // Any other step is kept for a retry, as in Rust. If it fails again on
        // the same document it never succeeds there, and the steps before it
        // would be out of reach forever, so it is given up as well.
        const version = this.#doc._frontiersCodec();
        const failedBefore =
          this.#failedStep?.item === item &&
          sameFrontiers(this.#failedStep.version, version);
        if (isUnknownErr || failedBefore) {
          this.#failedStep = undefined;
          this.#giveUpStep(peerBig, source, item, rowRemote);
        } else {
          this.#failedStep = { item, version };
          source.restorePopped(item);
        }
      }
      this.#reconcileTables();
      throw error;
    }

    // Post-commit callbacks run outside rollback: once the undo committed and
    // moved onto the opposite stack, callback errors must preserve that transition.
    let firstPostError: { readonly error: unknown } | undefined = callbackError;
    try {
      if (this.#onPop !== undefined && poppedMeta !== undefined) {
        try {
          this.#onPop(isUndo, poppedMeta, { start: item.span.start, end: item.span.end });
        } catch (error) {
          firstPostError ??= { error };
        }
      }
      if (pushedInfo !== undefined && this.#onPush !== undefined) {
        try {
          const currentSpan = opposite.spanFrom(pushedInfo.span.start) ?? pushedInfo.span;
          const meta = normalizeMeta(
            this.#onPush(
              !isUndo,
              { start: currentSpan.start, end: currentSpan.end },
              undefined,
            ),
          );
          if (pushedInfo.loopCursors !== undefined) {
            opposite.setMeta(
              { value: meta.value, cursors: [...pushedInfo.loopCursors] },
              currentSpan,
            );
          } else {
            opposite.setMeta(meta, currentSpan);
          }
        } catch (error) {
          firstPostError ??= { error };
        }
      }
    } finally {
      this.#shrinkToFit();
      this.#reconcileTables();
    }
    if (firstPostError !== undefined) throw firstPostError.error;
    return executed;
  }

  /** Drops a popped step that cannot be undone. The document keeps its edits. */
  #giveUpStep(
    peer: bigint,
    source: UndoStack,
    item: StackItem,
    rowRemote: UndoDiffBatch,
  ): void {
    this.#provenanceDirty = true;
    if (source.isEmpty) return;
    try {
      const edits = new UndoDiffBatch();
      for (const { span, deps } of this.#doc._splitSpanBasedOnDeps(peer, item.span)) {
        const to: CodecId[] = [{ peer, counter: span.end - 1 }];
        edits.recordChanges(
          this.#doc._diffUndoRange(deps, to, { changesOnly: false }).diff,
        );
      }
      source.keepEditsOf(rowRemote, edits);
    } catch {
      // Without its edits the earlier steps would edit the wrong places.
      source.clear();
    }
  }

  #chainProcessingInverses(start: number, end: number): LocalInverse | undefined {
    const list = this.#processingInverses;
    if (list === undefined || list.length === 0) return undefined;
    let acc = list[0];
    if (acc === undefined) return undefined;
    for (let i = 1; i < list.length; i += 1) {
      acc = acc.chain(list[i]);
      if (acc === undefined) return undefined;
    }
    return acc.span.start === start && acc.span.end === end ? acc : undefined;
  }

  #prepareStep(
    peerBig: bigint,
    item: StackItem,
    remoteDiff: UndoDiffBatch,
  ):
    | {
        decided: DecideResult;
        view: ContainerView;
        beforeDiff: UndoDiffBatch | undefined;
        /** What each run of the step's ops was written on, oldest first. */
        stepDeps: readonly (readonly CodecId[])[];
      }
    | undefined {
    const stepOps = this.#doc._stepOps(peerBig, item.span);
    if (stepOps === undefined) return undefined;
    const spans = this.#doc._splitSpanBasedOnDeps(peerBig, item.span);
    if (spans.length === 0) return undefined;

    const ownership = new Ownership(stepOps, this.#provenance, remoteDiff);
    const view = new ContainerView(this.#containerRemap, peerBig, item.span);

    // Fast path: single-run recorded LocalInverse matching exact span & deps.
    let sealed: SealedInverse | undefined;
    if (spans.length === 1 && item.inverse !== undefined) {
      const candidate = item.inverse.seal();
      const { span, deps } = spans[0]!;
      if (
        candidate !== undefined &&
        candidate.span.start === span.start &&
        candidate.span.end === span.end &&
        sameFrontiers(candidate.deps, deps)
      ) {
        sealed = candidate;
      }
    }

    if (sealed !== undefined) {
      const diff = sealed.diff.clone();
      const beforeDiff = diff.clone();
      const followed = view.rebase(this.#doc, diff, remoteDiff, "full");
      if (followed.length > 0) ContainerView.ontoCopies(followed, beforeDiff);
      const movableInverses = sealed.movable.map((r) =>
        MovableListInverse.fromRecorded(r),
      );
      if (
        !hasMissingMovableAnchor(
          this.#doc,
          movableInverses,
          view,
          this.#elementRemap,
          ownership,
        )
      ) {
        const decided = decideUndoStep(
          this.#doc,
          diff,
          view,
          ownership,
          sealed.deps,
          sealed.mapDepsWriters,
          sealed.treePlacements,
          movableInverses,
          this.#elementRemap,
          new Map(),
          "full",
          item.textStyleCids,
          item.span,
        );
        return { decided, view, beforeDiff, stepDeps: [sealed.deps] };
      }
    }

    // Fallback: split-span checkout-diff inverse (oldest-first, matching Rust undo.rs).
    let accumulated = new UndoDiffBatch();
    accumulated.changesOnly = true;
    const allDepsWriters = new Map<ContainerID, Map<string, IdLp | undefined>>();
    const allTreePlacements = new Map<ContainerID, Map<TreeID, TreePlacement>>();
    const allMovable = new Map<ContainerID, MovableListInverse>();
    const markedTexts = new Map<ContainerID, MarkedText>();
    const mayHaveCopies =
      item.span.end <= this.#lastTextCopy || this.#containerRemap.size > 0;
    const extraStyleCids = new Set<ContainerID>(item.textStyleCids);
    for (const cid of item.cids) {
      const c = this.#doc.getContainerById(cid);
      if (c instanceof LoroText && c._hasAnyStyles()) {
        extraStyleCids.add(cid);
      }
    }
    const hasAnySkippedMarks =
      remoteDiff.tracksLocalMarks &&
      [...extraStyleCids].some((cid) => {
        const d = remoteDiff.entries.get(cid);
        return d !== undefined && hasTextMark(d);
      });

    for (let i = 0; i < spans.length; i += 1) {
      const { span, deps } = spans[i]!;
      const from: CodecId[] = [{ peer: peerBig, counter: span.end - 1 }];
      const captureAtStepEnd =
        (mayHaveCopies || hasAnySkippedMarks) && i === spans.length - 1
          ? () => {
              for (const cid of extraStyleCids) {
                const c = this.#doc.getContainerById(cid);
                if (c instanceof LoroText && c._hasAnyStyles()) {
                  const mt = new MarkedText(cid);
                  if (mayHaveCopies || mt.hasSkippedMarks(remoteDiff)) {
                    mt.capture(c, ownership);
                    if (mt.originals.size > 0) markedTexts.set(cid, mt);
                  }
                }
              }
            }
          : undefined;
      const checkoutRes = this.#doc._diffUndoRange(from, deps, {
        changesOnly: true,
        ...(captureAtStepEnd !== undefined ? { onAtFrom: captureAtStepEnd } : {}),
      });

      this.#selectChanges(checkoutRes.diff, checkoutRes.kept, view);

      // Track texts with styles in this span.
      for (const [cid, d] of checkoutRes.diff.entries) {
        if (d.type === "text") {
          const c = this.#doc.getContainerById(cid);
          if (c instanceof LoroText && c._hasAnyStyles()) {
            extraStyleCids.add(cid);
          }
        }
      }
      for (const [cid, map] of checkoutRes.mapDepsWriters) {
        let target = allDepsWriters.get(cid);
        if (target === undefined) {
          target = new Map();
          allDepsWriters.set(cid, target);
        }
        for (const [k, v] of map) target.set(k, v);
      }
      for (const [cid, map] of checkoutRes.treePlacementsAtDeps) {
        let target = allTreePlacements.get(cid);
        if (target === undefined) {
          target = new Map();
          allTreePlacements.set(cid, target);
        }
        for (const [tid, p] of map) target.set(tid, p);
      }
      for (const [cid, snap] of checkoutRes.movableSnapshots) {
        // Keep earliest before and latest after per list container.
        const existing = allMovable.get(cid);
        if (existing === undefined) {
          allMovable.set(
            cid,
            MovableListInverse.fromSnapshots(
              cid,
              snap.before.elements,
              snap.after.elements,
              snap.before.alive,
              snap.after.alive,
            ),
          );
        } else {
          // Keep earliest `before` (from span 0) and latest `after` (from current span i).
          allMovable.set(
            cid,
            new MovableListInverse(
              cid,
              existing.before,
              snap.after.elements.map((it) => ({
                id: it.id,
                position: it.position,
                valueWriter: it.valueWriter,
                value: it.value,
              })),
              undefined,
              existing.beforeAlive,
              snap.after.alive,
            ),
          );
        }
      }

      if (i > 0 && !accumulated.isEmpty) {
        const prevEnd: CodecId[] = [
          { peer: peerBig, counter: spans[i - 1]!.span.end - 1 },
        ];
        const bridge = this.#doc._diffUndoRange(prevEnd, deps, {
          changesOnly: false,
        });
        accumulated.transformInverse((cid) => bridge.diff.entries.get(cid));
      }
      checkoutRes.diff.composeInverse(accumulated);
      accumulated = checkoutRes.diff;
    }

    const beforeDiff = accumulated.clone();
    const followed = view.rebase(this.#doc, accumulated, remoteDiff, "full");
    if (followed.length > 0) ContainerView.ontoCopies(followed, beforeDiff);
    if (markedTexts.size > 0) {
      for (const mt of markedTexts.values()) {
        mt.rebase(this.#doc, remoteDiff, view, accumulated, mayHaveCopies);
      }
    }

    const earliestDeps = spans[0]!.deps;
    const decided = decideUndoStep(
      this.#doc,
      accumulated,
      view,
      ownership,
      earliestDeps,
      allDepsWriters,
      allTreePlacements,
      [...allMovable.values()],
      this.#elementRemap,
      markedTexts,
      "full",
      extraStyleCids,
      item.span,
    );
    return { decided, view, beforeDiff, stepDeps: spans.map(({ deps }) => deps) };
  }

  /**
   * A child that came back at the step's deps is in `diff` with its full
   * content. That content belongs only in a copy the step is about to make. A
   * container that is there now, because a peer's move brought it back or an
   * earlier undo copied it, receives only its actual change (`kept`). Call it
   * on the current document, never on the historical one (Rust's
   * `UndoCheckout::select_changes`).
   */
  #selectChanges(
    diff: UndoDiffBatch,
    kept: ReadonlyMap<ContainerID, UndoDiff | undefined>,
    view: ContainerView,
  ): void {
    for (const [cid, change] of kept) {
      view.cover(this.#doc, cid);
      if (this.#doc._needsCopy(resolveRemap(view.map, cid))) continue;
      if (change === undefined) diff.delete(cid);
      else diff.upsert(cid, change);
    }
  }

  #shrinkToFit(): void {
    if (this.#undo.trimToMaxSteps(this.#maxUndoSteps)) {
      this.#provenanceDirty = true;
    }
    if (!this.#processingUndo) {
      if (this.#undo.isEmpty) this.#undo.clear();
      if (this.#redo.isEmpty) this.#redo.clear();
    }
    if (this.#maxUndoBytes !== Infinity) {
      while (this.#undo.length > 0 && this.usedBytes() > this.#maxUndoBytes) {
        if (this.#undo.dropOldest() === undefined) break;
        this.#provenanceDirty = true;
      }
      while (this.#redo.length > 0 && this.usedBytes() > this.#maxUndoBytes) {
        if (this.#redo.dropOldest() === undefined) break;
        this.#provenanceDirty = true;
      }
    }
    this.#reconcileTables();
  }

  /**
   * Forgets copies older than every step on the stacks: only a step older than a
   * copy looks for it (Rust's `expire_copies_before`). The ID of a mergeable copy
   * does not tell its age, so it stays until the stacks are empty.
   */
  #expireCopiesBefore(counter: number): void {
    for (const [original, copy] of this.#containerRemap) {
      const id = parseContainerId(copy);
      if (id.kind === "normal" && id.counter < counter) {
        this.#containerRemap.delete(original);
      }
    }
  }

  #reconcileTables(): void {
    if (this.#processingUndo) return;
    if (this.#undo.isEmpty) this.#undo.clear();
    if (this.#redo.isEmpty) this.#redo.clear();
    if (!this.#provenanceDirty) return;
    this.#provenanceDirty = false;
    if (this.#undo.length === 0 && this.#redo.length === 0) {
      this.#containerRemap.clear();
      this.#elementRemap.clear();
      this.#provenance.clear();
      this.#provenancePrunedTo = 32;
      this.#remapPrunedTo = 32;
      return;
    }
    const earliestCounter = Math.min(
      this.#undo.oldestCounter ?? Infinity,
      this.#redo.oldestCounter ?? Infinity,
    );
    if (earliestCounter !== Infinity) {
      const earliestLamport = this.#doc._lamportOf(this.#peer, earliestCounter);
      if (Number.isFinite(earliestLamport) && earliestLamport > 0) {
        // A stale entry costs only memory, so a scan of all entries waits until
        // they have doubled: a long undo or redo then takes linear time. A byte
        // limit counts them, so it needs the exact set.
        if (
          this.#maxUndoBytes !== Infinity ||
          this.#provenance.size >= 2 * this.#provenancePrunedTo
        ) {
          this.#provenance.prune(earliestLamport);
          this.#provenancePrunedTo = Math.max(32, this.#provenance.size);
        }
        if (
          this.#maxUndoBytes !== Infinity ||
          this.#containerRemap.size >= 2 * this.#remapPrunedTo
        ) {
          this.#expireCopiesBefore(earliestCounter);
          this.#remapPrunedTo = Math.max(32, this.#containerRemap.size);
        }
        // Only expire element/container remaps created strictly before the earliest stacked item.
        this.#elementRemap.expireThrough(earliestLamport - 1);
      }
    }
  }
}

export type { LoroContainer };
