import type { Id as CodecId } from "../codec/types";
import { LoroText, type TextStyle } from "./containers";
import type { SequenceIdRun } from "./sequence-index";
import type { ContainerID, Value } from "./types";
import {
  idLpKey,
  sameIdLp,
  type IdLp,
  type RelinquishedStyleEntry,
  type RestoreLog,
  type StepMode,
  type UndoAttributes,
  type UndoDiffBatch,
  type UndoTextStyleMark,
} from "./undo-diff";
import {
  resolveRemap,
  type ContainerView,
  type Ownership,
  type UndoHostDoc,
} from "./undo-ownership";
import { deepValuesEqual } from "./internal";

export interface TextStyleApplyHost {
  _applyRawUndoMark(
    text: LoroText,
    start: number,
    end: number,
    key: string,
    value: Value,
    expand?: "before" | "after" | "both" | "none",
  ): { readonly written: IdLp; readonly startId: CodecId } | undefined;
}

export class DeferredStyles {
  readonly #byCid: Map<ContainerID, UndoTextStyleMark[]>;

  constructor(byCid: Map<ContainerID, UndoTextStyleMark[]>) {
    this.#byCid = byCid;
  }

  get isEmpty(): boolean {
    return this.#byCid.size === 0;
  }

  applyBeforeEdit(
    doc: UndoHostDoc & TextStyleApplyHost,
    cid: ContainerID,
    restoreLog: RestoreLog,
  ): void {
    const marks = this.#byCid.get(cid);
    if (marks === undefined) return;
    this.#byCid.delete(cid);
    const container = doc.getContainerById(cid);
    if (!(container instanceof LoroText)) return;
    applyMarks(doc, cid, container, marks, restoreLog);
  }

  applyAllAlive(doc: UndoHostDoc & TextStyleApplyHost, restoreLog: RestoreLog): void {
    for (const [cid, marks] of [...this.#byCid]) {
      if (doc._containerPresence(cid) !== "alive") continue;
      this.#byCid.delete(cid);
      const container = doc.getContainerById(cid);
      if (!(container instanceof LoroText)) continue;
      applyMarks(doc, cid, container, marks, restoreLog);
    }
  }
}

export class StyleWrites {
  readonly visible: [ContainerID, UndoTextStyleMark[]][] = [];
  readonly deferred = new Map<ContainerID, UndoTextStyleMark[]>();
  readonly relinquished: RelinquishedStyleEntry[] = [];

  isEmpty(): boolean {
    return this.visible.length === 0 && this.deferred.size === 0;
  }

  applyVisible(
    doc: UndoHostDoc & TextStyleApplyHost,
    restoreLog: RestoreLog,
  ): DeferredStyles {
    for (const [cid, marks] of this.visible) {
      const container = doc.getContainerById(cid);
      if (!(container instanceof LoroText)) continue;
      applyMarks(doc, cid, container, marks, restoreLog);
    }
    return new DeferredStyles(this.deferred);
  }
}

function applyMarks(
  doc: UndoHostDoc & TextStyleApplyHost,
  cid: ContainerID,
  text: LoroText,
  marks: readonly UndoTextStyleMark[],
  restoreLog: RestoreLog,
): void {
  const len = text.length;
  for (const mark of marks) {
    const start = Math.max(0, Math.min(mark.start, len));
    const end = Math.max(start, Math.min(mark.end, len));
    if (start >= end) continue;
    const expand = mark.expand ?? doc._styleExpand(mark.key);
    const applied = doc._applyRawUndoMark(text, start, end, mark.key, mark.value, expand);
    if (applied !== undefined && mark.restoredFrom !== undefined) {
      restoreLog.entries.push({
        written: applied.written,
        valueRestoredFrom: mark.restoredFrom,
        targetKind: "text-style",
        cid,
        key: mark.key,
        styleStartId: applied.startId,
      });
    }
  }
}

const STYLE_EQ_OPTS = { isContainer: () => false };

interface OriginalStyle {
  readonly start: number;
  readonly end: number;
  readonly key: string;
  readonly written: Value;
  readonly restoredValue: Value;
  readonly restoredFrom?: IdLp;
}

/**
 * Snapshot of the styles a step wrote on a text container, used when re-inserting
 * deleted text or rebasing across later skipped marks (`undo/text_styles.rs`).
 */
export class MarkedText {
  readonly cid: ContainerID;
  readonly originals = new Map<string, OriginalStyle[]>();

  constructor(cid: ContainerID) {
    this.cid = cid;
  }

  capture(text: LoroText, ownership: Ownership): void {
    if (!text._hasAnyStyles()) return;
    const len = text.length;
    if (len === 0) return;
    text._visitVisibleStyleRuns(0, len, (start, end, histories) => {
      if (histories === undefined) return;
      for (const [key, history] of histories) {
        if (history.length === 0) continue;
        const winner = history[history.length - 1]!;
        const match = ownership.effectiveStyleOp(winner);
        if (match.kind !== "in-step" && match.kind !== "restored") continue;
        const restored = findSurvivingStyle(history, winner, match, ownership);
        const restoredValue = (restored?.value ?? null) as Value;
        const restoredFrom =
          restored === undefined
            ? undefined
            : { peer: restored.startId.peer, lamport: restored.lamport };
        let list = this.originals.get(key);
        if (list === undefined) {
          list = [];
          this.originals.set(key, list);
        }
        const prev = list.at(-1);
        if (
          prev !== undefined &&
          prev.end === start &&
          deepValuesEqual(prev.written, winner.value, STYLE_EQ_OPTS) &&
          deepValuesEqual(prev.restoredValue, restoredValue, STYLE_EQ_OPTS) &&
          sameIdLp(prev.restoredFrom, restoredFrom)
        ) {
          list[list.length - 1] = { ...prev, end };
        } else {
          list.push({
            start,
            end,
            key,
            written: winner.value as Value,
            restoredValue,
            ...(restoredFrom !== undefined ? { restoredFrom } : {}),
          });
        }
      }
    });
  }

  rebase(_later: UndoDiffBatch): void {
    // Style ownership is decided directly from LoroText._styleIndex on the live state.
  }
}

function resolveRelinquishedMatch(
  history: readonly TextStyle[],
  style: TextStyle,
  initialCutoff: number,
  ownership: Ownership,
):
  | { readonly kind: "in-step" }
  | { readonly kind: "restored"; readonly original: IdLp }
  | undefined {
  let cutoff = initialCutoff;
  const targetVal = style.value ?? null;
  for (;;) {
    let prior: TextStyle | undefined;
    for (let i = history.length - 1; i >= 0; i -= 1) {
      const op = history[i]!;
      if (op.startId.peer === style.startId.peer) {
        if (op.lamport >= cutoff) continue;
      } else if (!deepValuesEqual(op.value ?? null, targetVal, STYLE_EQ_OPTS)) {
        continue;
      }
      prior = op;
      break;
    }
    if (prior === undefined) return undefined;
    if (!deepValuesEqual(prior.value ?? null, targetVal, STYLE_EQ_OPTS)) {
      return undefined;
    }
    const pm = ownership.effectiveStyleOp(prior);
    if (pm.kind === "relinquished") {
      if (pm.cutoff >= cutoff) return undefined;
      cutoff = pm.cutoff;
      continue;
    }
    if (pm.kind === "in-step") {
      return {
        kind: "restored",
        original: { peer: prior.startId.peer, lamport: prior.lamport },
      };
    }
    if (pm.kind === "restored") return pm;
    return undefined;
  }
}

function findSurvivingStyle(
  history: readonly TextStyle[],
  winner: TextStyle,
  match:
    | { readonly kind: "in-step" }
    | { readonly kind: "restored"; readonly original: IdLp },
  ownership: Ownership,
): TextStyle | undefined {
  for (let i = history.length - 1; i >= 0; i -= 1) {
    const candidate = history[i]!;
    if (candidate.startId.peer !== winner.startId.peer) {
      return candidate;
    }
    if (match.kind === "restored" && candidate.lamport > match.original.lamport) {
      continue;
    }
    const candMatch = ownership.effectiveStyleOp(candidate);
    if (candMatch.kind === "in-step" || candMatch.kind === "restored") {
      continue;
    }
    return candidate;
  }
  return undefined;
}

function pushMergedMark(out: UndoTextStyleMark[], mark: UndoTextStyleMark): void {
  const prev = out.at(-1);
  if (
    prev !== undefined &&
    prev.key === mark.key &&
    prev.end === mark.start &&
    deepValuesEqual(prev.value, mark.value, STYLE_EQ_OPTS) &&
    // Keep adjacent ranges with DIFFERENT restoredFrom writers separate so
    // provenance stays exact (Rule 2).
    sameIdLp(prev.restoredFrom, mark.restoredFrom)
  ) {
    out[out.length - 1] = { ...prev, end: mark.end };
    return;
  }
  out.push(mark);
}

/**
 * Strips raw style attributes from `diff`'s retain items (inserts keep their
 * own attributes) and computes exact per-character, per-key `StyleWrites` from
 * `LoroText._styleIndex` (handling #1009 concurrent inserts inside style anchors
 * and #1229 collaborator overwrites).
 */
export function restyleTextDiffs(
  doc: UndoHostDoc,
  diff: UndoDiffBatch,
  view: ContainerView,
  ownership: Ownership,
  _markedTexts: ReadonlyMap<ContainerID, MarkedText>,
  rawStyleCids: ReadonlySet<ContainerID>,
  mode: StepMode,
): StyleWrites {
  const writes = new StyleWrites();
  const seenCids = new Set<ContainerID>();
  const relinquishedKeys = new Set<string>();

  const candidates: ContainerID[] = [];
  for (const [cid, d] of diff.entries) {
    if (d.type !== "text") continue;
    // Strip style attributes on retains; keep content inserts & deletes untouched.
    let hadRetainAttrs = false;
    const stripped = d.diff.map((item) => {
      if (item.retain !== undefined && item.attributes !== undefined) {
        hadRetainAttrs = true;
        return { retain: item.retain };
      }
      return item;
    });
    if (hadRetainAttrs) {
      // Drop trailing plain retains.
      while (stripped.length > 0 && stripped[stripped.length - 1]!.retain !== undefined) {
        stripped.pop();
      }
      if (stripped.length === 0) {
        diff.delete(cid);
      } else {
        diff.entries.set(cid, { type: "text", diff: stripped });
      }
    }
    if (!seenCids.has(cid)) {
      seenCids.add(cid);
      candidates.push(cid);
    }
  }
  for (const cid of rawStyleCids) {
    if (!seenCids.has(cid)) {
      seenCids.add(cid);
      candidates.push(cid);
    }
  }

  for (const rawCid of candidates) {
    const cid = resolveRemap(view.map, rawCid);
    const presence = doc._containerPresence(cid);
    if (presence === "gone") continue;
    const container = doc.getContainerById(cid);
    if (!(container instanceof LoroText)) continue;
    if (!container._hasAnyStyles()) continue;

    const candidateStyles: TextStyle[] = [];
    const seenStyleIds = new Set<string>();
    const addCandidate = (style: TextStyle | undefined): void => {
      if (style === undefined) return;
      const sk = `${style.startId.counter}@${style.startId.peer}`;
      if (seenStyleIds.has(sk)) return;
      seenStyleIds.add(sk);
      candidateStyles.push(style);
    };
    for (const style of container._stylesInLamportRange(
      ownership.step.peer,
      ownership.step.first,
      ownership.step.last,
    )) {
      addCandidate(style);
    }
    for (const { startId } of ownership.provenance.restoredStyleStartIds(cid)) {
      addCandidate(container._styleAt(startId));
    }
    for (const { startId } of ownership.provenance.relinquishedStyleStartIds(cid)) {
      addCandidate(container._styleAt(startId));
    }
    if (candidateStyles.length === 0) continue;

    const rawMarksByKey = new Map<string, UndoTextStyleMark[]>();
    for (const style of candidateStyles) {
      const baseMatch = ownership.effectiveStyleOp(style);
      if (baseMatch.kind === "outside") continue;
      const memberRuns = container._styleMemberRuns(style);
      if (memberRuns.length === 0) continue;
      const key = style.key;
      const winnerId: IdLp = {
        peer: style.startId.peer,
        lamport: style.lamport,
      };
      container._styleIndex.visitRunKeyHistories(
        memberRuns,
        key,
        (peer, start, end, history) => {
          if (history[history.length - 1] !== style) return;
          const match =
            baseMatch.kind === "relinquished"
              ? resolveRelinquishedMatch(history, style, baseMatch.cutoff, ownership)
              : baseMatch;
          if (match === undefined) return;
          const run: SequenceIdRun = {
            start: { peer, counter: start },
            length: end - start,
          };
          const visibleRanges = container._sequence.visibleMetricRangesForIdRuns(
            [run],
            "utf16",
          );
          if (visibleRanges.length === 0) return;
          const surviving = findSurvivingStyle(history, style, match, ownership);
          const targetValue = (surviving?.value ?? null) as Value;
          const restoredFrom =
            surviving === undefined
              ? undefined
              : { peer: surviving.startId.peer, lamport: surviving.lamport };

          // Equal-value mark: record relinquished provenance rather than writing a no-op mark.
          if (deepValuesEqual(style.value ?? null, targetValue, STYLE_EQ_OPTS)) {
            const relId = match.kind === "restored" ? match.original : winnerId;
            const rk = idLpKey(relId);
            if (!relinquishedKeys.has(rk)) {
              relinquishedKeys.add(rk);
              writes.relinquished.push({
                id: relId,
                firstLamport: ownership.step.first,
                cid,
                styleStartId: style.startId,
              });
            }
            return;
          }
          let list = rawMarksByKey.get(key);
          if (list === undefined) {
            list = [];
            rawMarksByKey.set(key, list);
          }
          for (const range of visibleRanges) {
            if (range.start >= range.end) continue;
            list.push({
              start: range.start,
              end: range.end,
              key,
              value: targetValue,
              ...(restoredFrom !== undefined ? { restoredFrom } : {}),
            });
          }
        },
      );
    }

    const allMarks: UndoTextStyleMark[] = [];
    for (const key of [...rawMarksByKey.keys()].sort()) {
      const sorted = rawMarksByKey.get(key)!.sort((a, b) => a.start - b.start);
      const merged: UndoTextStyleMark[] = [];
      for (const mark of sorted) pushMergedMark(merged, mark);
      for (const mark of merged) allMarks.push(mark);
    }
    if (allMarks.length === 0) continue;
    if (mode === "dry-run") {
      // Any style mark to emit means the step is alive.
      writes.visible.push([cid, allMarks]);
    } else if (presence === "hidden") {
      writes.deferred.set(cid, allMarks);
    } else {
      writes.visible.push([cid, allMarks]);
    }
  }

  return writes;
}

export function stripRetainAttrs(
  attrs: UndoAttributes | undefined,
): UndoAttributes | undefined {
  return attrs;
}
