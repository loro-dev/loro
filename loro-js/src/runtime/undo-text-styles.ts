import type { Id as CodecId } from "../codec/types";
import { LoroText, type TextStyle } from "./containers";
import type { SequenceIdRun } from "./sequence-index";
import type { ContainerID, CounterSpan, Value } from "./types";
import {
  idLpKey,
  sameIdLp,
  type IdLp,
  type RelinquishedStyleEntry,
  type RestoreLog,
  type StepMode,
  type UndoAttributes,
  type UndoDiffBatch,
  type UndoTextDeltaItem,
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
  readonly relinquished?: boolean;
}

interface WorkingStyleMark extends UndoTextStyleMark {
  readonly relinquished?: RelinquishedStyleEntry;
}

interface RetainedTextRange {
  readonly nowStart: number;
  readonly nowEnd: number;
  readonly oldStart: number;
}

interface CopyRun {
  readonly start: number;
  readonly end: number;
  readonly oldStart: number;
  readonly firstId: CodecId;
}

function isStyleActiveAtVersion(
  style: TextStyle,
  version: ReadonlyMap<bigint, number> | undefined,
): boolean {
  return (
    version === undefined ||
    style.startId.counter + 1 < (version.get(style.startId.peer) ?? 0)
  );
}

/**
 * Snapshot of the styles a step wrote on a text container, used when re-inserting
 * deleted text or rebasing across later skipped marks (`undo/text_styles.rs`).
 */
export class MarkedText {
  readonly cid: ContainerID;
  readonly originals = new Map<string, OriginalStyle[]>();
  retained: RetainedTextRange[] = [];

  constructor(cid: ContainerID) {
    this.cid = cid;
  }

  capture(text: LoroText, ownership: Ownership): void {
    if (!text._hasAnyStyles()) return;
    const styleVersion = text._styleVersion;
    const candidateStyles: TextStyle[] = [];
    const seenStyleIds = new Set<string>();
    const addCandidate = (style: TextStyle | undefined): void => {
      if (style === undefined || !isStyleActiveAtVersion(style, styleVersion)) return;
      const sk = `${style.startId.counter}@${style.startId.peer}`;
      if (seenStyleIds.has(sk)) return;
      seenStyleIds.add(sk);
      candidateStyles.push(style);
    };
    for (const style of text._stylesInLamportRange(
      ownership.step.peer,
      ownership.step.first,
      ownership.step.last,
    )) {
      addCandidate(style);
    }
    for (const { startId } of ownership.provenance.restoredStyleStartIds(this.cid)) {
      addCandidate(text._styleAt(startId));
    }
    for (const { startId } of ownership.provenance.relinquishedStyleStartIds(this.cid)) {
      addCandidate(text._styleAt(startId));
    }
    if (candidateStyles.length === 0) return;

    for (const style of candidateStyles) {
      const baseMatch = ownership.effectiveStyleOp(style);
      if (baseMatch.kind === "outside") continue;
      const memberRuns = text._styleMemberRuns(style);
      if (memberRuns.length === 0) continue;
      const key = style.key;
      text._styleIndex.visitRunKeyHistories(
        memberRuns,
        key,
        (peer, start, end, fullHistory) => {
          const history =
            styleVersion === undefined
              ? fullHistory
              : fullHistory.filter((op) => isStyleActiveAtVersion(op, styleVersion));
          if (history.length === 0 || history[history.length - 1] !== style) return;
          const match =
            baseMatch.kind === "relinquished"
              ? resolveRelinquishedMatch(history, style, baseMatch.cutoff, ownership)
              : baseMatch;
          if (match === undefined) return;
          const run: SequenceIdRun = {
            start: { peer, counter: start },
            length: end - start,
          };
          const visibleRanges = text._sequence.visibleMetricRangesForIdRuns(
            [run],
            "utf16",
          );
          if (visibleRanges.length === 0) return;
          const surviving = findSurvivingStyle(history, style, match, ownership);
          const restoredValue = (surviving?.value ?? null) as Value;
          const restoredFrom =
            surviving === undefined
              ? undefined
              : { peer: surviving.startId.peer, lamport: surviving.lamport };
          const relinquished = deepValuesEqual(
            style.value ?? null,
            restoredValue,
            STYLE_EQ_OPTS,
          );
          let list = this.originals.get(key);
          if (list === undefined) {
            list = [];
            this.originals.set(key, list);
          }
          for (const range of visibleRanges) {
            if (range.start >= range.end) continue;
            list.push({
              start: range.start,
              end: range.end,
              key,
              written: style.value as Value,
              restoredValue,
              ...(restoredFrom !== undefined ? { restoredFrom } : {}),
              ...(relinquished ? { relinquished: true } : {}),
            });
          }
        },
      );
    }

    for (const [key, list] of this.originals) {
      list.sort((a, b) => a.start - b.start);
      const merged: OriginalStyle[] = [];
      for (const entry of list) {
        const prev = merged.at(-1);
        if (
          prev !== undefined &&
          prev.end === entry.start &&
          prev.relinquished === entry.relinquished &&
          deepValuesEqual(prev.written, entry.written, STYLE_EQ_OPTS) &&
          deepValuesEqual(prev.restoredValue, entry.restoredValue, STYLE_EQ_OPTS) &&
          sameIdLp(prev.restoredFrom, entry.restoredFrom)
        ) {
          merged[merged.length - 1] = { ...prev, end: entry.end };
        } else {
          merged.push(entry);
        }
      }
      this.originals.set(key, merged);
    }
  }

  rebase(laterTextDiff: readonly UndoTextDeltaItem[] | undefined): void {
    if (laterTextDiff === undefined || laterTextDiff.length === 0) return;
    let old = 0;
    let now = 0;
    const next: RetainedTextRange[] = [];
    for (const item of laterTextDiff) {
      if (item.retain !== undefined && item.retain > 0) {
        next.push({ nowStart: now, nowEnd: now + item.retain, oldStart: old });
        old += item.retain;
        now += item.retain;
      } else if (item.delete !== undefined && item.delete > 0) {
        old += item.delete;
      } else if (item.insert !== undefined && item.insert.length > 0) {
        now += item.insert.length;
      }
    }
    next.push({ nowStart: now, nowEnd: Number.MAX_SAFE_INTEGER, oldStart: old });
    this.retained = next;
  }

  copies(
    text: LoroText,
    peer: bigint,
    spanEnd: number,
    start: number,
    end: number,
  ): CopyRun[] {
    const retained: readonly RetainedTextRange[] =
      this.retained.length > 0
        ? this.retained
        : [{ nowStart: 0, nowEnd: Number.MAX_SAFE_INTEGER, oldStart: 0 }];
    const out: CopyRun[] = [];
    text._visitNewerLocalRuns(start, end, peer, spanEnd, (rStart, rEnd, firstId) => {
      let low = 0;
      let high = retained.length;
      while (low < high) {
        const mid = (low + high) >>> 1;
        if (retained[mid]!.nowEnd <= rStart) low = mid + 1;
        else high = mid;
      }
      for (let i = low; i < retained.length; i += 1) {
        const t = retained[i]!;
        if (t.nowStart >= rEnd) break;
        const s = Math.max(rStart, t.nowStart);
        const e = Math.min(rEnd, t.nowEnd);
        if (s < e) {
          out.push({
            start: s,
            end: e,
            oldStart: t.oldStart + (s - t.nowStart),
            firstId,
          });
        }
      }
    });
    return out;
  }
}

function originalsIn(
  original: readonly OriginalStyle[],
  rStart: number,
  rEnd: number,
  oldStart: number,
  cid: ContainerID,
  relStyle: TextStyle | undefined,
  ownership: Ownership,
): WorkingStyleMark[] {
  let low = 0;
  let high = original.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (original[mid]!.end <= oldStart) low = mid + 1;
    else high = mid;
  }
  const oldEnd = oldStart + (rEnd - rStart);
  const out: WorkingStyleMark[] = [];
  for (let i = low; i < original.length; i += 1) {
    const entry = original[i]!;
    if (entry.start >= oldEnd) break;
    const s = rStart + Math.max(0, entry.start - oldStart);
    const e = rStart + (Math.min(entry.end, oldEnd) - oldStart);
    if (s >= e) continue;
    let relEntry: RelinquishedStyleEntry | undefined;
    if (entry.relinquished && relStyle !== undefined) {
      relEntry = {
        id: { peer: relStyle.startId.peer, lamport: relStyle.lamport },
        firstLamport: ownership.step.first,
        cid,
        styleStartId: relStyle.startId,
      };
    }
    out.push({
      start: s,
      end: e,
      key: entry.key,
      value: entry.restoredValue,
      ...(entry.restoredFrom !== undefined ? { restoredFrom: entry.restoredFrom } : {}),
      ...(relEntry !== undefined ? { relinquished: relEntry } : {}),
    });
  }
  return out;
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
  markedTexts: ReadonlyMap<ContainerID, MarkedText>,
  rawStyleCids: ReadonlySet<ContainerID>,
  mode: StepMode,
  stepSpan?: CounterSpan,
): StyleWrites {
  const writes = new StyleWrites();
  const seenCids = new Set<ContainerID>();
  const relinquishedKeys = new Set<string>();
  const styledRetainsByCid = new Map<
    ContainerID,
    { readonly start: number; readonly end: number; readonly attrs: UndoAttributes }[]
  >();

  const candidates: ContainerID[] = [];
  for (const [cid, d] of diff.entries) {
    if (d.type !== "text") continue;
    // Capture styled retains before stripping so Pass 2 can recover copies outside anchors.
    let pos = 0;
    let hadRetainAttrs = false;
    const styledRetains: {
      readonly start: number;
      readonly end: number;
      readonly attrs: UndoAttributes;
    }[] = [];
    const stripped = d.diff.map((item) => {
      if (item.retain !== undefined) {
        if (item.attributes !== undefined) {
          hadRetainAttrs = true;
          styledRetains.push({
            start: pos,
            end: pos + item.retain,
            attrs: item.attributes,
          });
          pos += item.retain;
          return { retain: item.retain };
        }
        pos += item.retain;
      } else if (item.insert !== undefined) {
        pos += item.insert.length;
      }
      return item;
    });
    if (styledRetains.length > 0) {
      styledRetainsByCid.set(cid, styledRetains);
    }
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
  for (const cid of markedTexts.keys()) {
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
    const markedText = markedTexts.get(rawCid) ?? markedTexts.get(cid);
    const hasMarkedOriginals =
      markedText !== undefined && markedText.originals.size > 0 && stepSpan !== undefined;
    if (!container._hasAnyStyles() && !hasMarkedOriginals) continue;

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
    if (candidateStyles.length === 0 && !hasMarkedOriginals) continue;

    const workingMarks: WorkingStyleMark[] = [];
    const styleByMark = new WeakMap<WorkingStyleMark, TextStyle>();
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
          const isRelinquished = deepValuesEqual(
            style.value ?? null,
            targetValue,
            STYLE_EQ_OPTS,
          );
          const relEntry: RelinquishedStyleEntry | undefined = isRelinquished
            ? {
                id: match.kind === "restored" ? match.original : winnerId,
                firstLamport: ownership.step.first,
                cid,
                styleStartId: style.startId,
              }
            : undefined;
          for (const range of visibleRanges) {
            if (range.start >= range.end) continue;
            const wm: WorkingStyleMark = {
              start: range.start,
              end: range.end,
              key,
              value: targetValue,
              ...(restoredFrom !== undefined ? { restoredFrom } : {}),
              ...(relEntry !== undefined ? { relinquished: relEntry } : {}),
            };
            styleByMark.set(wm, style);
            workingMarks.push(wm);
          }
        },
      );
    }

    let finalWorking: WorkingStyleMark[] = workingMarks;
    if (hasMarkedOriginals) {
      const nextWorking: WorkingStyleMark[] = [];
      // Pass 1: copies inside the step's current style anchors.
      for (const m of workingMarks) {
        const original = markedText.originals.get(m.key);
        const restoresOtherPeer =
          m.restoredFrom !== undefined && !ownership.ownsValue(m.restoredFrom);
        if (original === undefined || restoresOtherPeer) {
          nextWorking.push(m);
          continue;
        }
        const copies = markedText.copies(
          container,
          ownership.step.peer,
          stepSpan.end,
          m.start,
          m.end,
        );
        if (copies.length === 0) {
          nextWorking.push(m);
          continue;
        }
        const relStyle = styleByMark.get(m);
        let cursor = m.start;
        for (const c of copies) {
          if (cursor < c.start) {
            nextWorking.push({ ...m, start: cursor, end: c.start });
          }
          const replacements = originalsIn(
            original,
            c.start,
            c.end,
            c.oldStart,
            cid,
            relStyle,
            ownership,
          );
          for (const rep of replacements) {
            nextWorking.push(rep);
          }
          cursor = c.end;
        }
        if (cursor < m.end) {
          nextWorking.push({ ...m, start: cursor, end: m.end });
        }
      }

      // Pass 2: copies outside the step's current style anchors.
      const retains = styledRetainsByCid.get(rawCid);
      if (retains !== undefined) {
        for (const retain of retains) {
          for (const [key, diffVal] of Object.entries(retain.attrs)) {
            const original = markedText.originals.get(key);
            if (original === undefined) continue;
            const copies = markedText.copies(
              container,
              ownership.step.peer,
              stepSpan.end,
              retain.start,
              retain.end,
            );
            for (const c of copies) {
              const history = container._styleIndex.historyAt(c.firstId, key);
              const winner = history?.at(-1);
              if (winner !== undefined) {
                const wm = ownership.effectiveStyleOp(winner);
                if (
                  wm.kind === "in-step" ||
                  wm.kind === "restored" ||
                  !ownership.ownsValue({
                    peer: winner.startId.peer,
                    lamport: winner.lamport,
                  })
                ) {
                  continue;
                }
              }
              const currentVal = (winner?.value ?? null) as Value;
              if (deepValuesEqual(currentVal, diffVal ?? null, STYLE_EQ_OPTS)) continue;
              const replacements = originalsIn(
                original,
                c.start,
                c.end,
                c.oldStart,
                cid,
                winner,
                ownership,
              );
              for (const rep of replacements) {
                if (
                  !rep.relinquished &&
                  deepValuesEqual(rep.value, diffVal ?? null, STYLE_EQ_OPTS)
                ) {
                  nextWorking.push(rep);
                }
              }
            }
          }
        }
      }
      finalWorking = nextWorking;
    }

    const marksByKey = new Map<string, UndoTextStyleMark[]>();
    for (const m of finalWorking) {
      if (m.relinquished !== undefined) {
        const rk = idLpKey(m.relinquished.id);
        if (!relinquishedKeys.has(rk)) {
          relinquishedKeys.add(rk);
          writes.relinquished.push(m.relinquished);
        }
        continue;
      }
      let list = marksByKey.get(m.key);
      if (list === undefined) {
        list = [];
        marksByKey.set(m.key, list);
      }
      list.push({
        start: m.start,
        end: m.end,
        key: m.key,
        value: m.value,
        ...(m.restoredFrom !== undefined ? { restoredFrom: m.restoredFrom } : {}),
      });
    }

    const allMarks: UndoTextStyleMark[] = [];
    for (const key of [...marksByKey.keys()].sort()) {
      const sorted = marksByKey.get(key)!.sort((a, b) => a.start - b.start);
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
