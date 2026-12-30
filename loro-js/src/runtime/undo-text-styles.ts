import type { Id as CodecId } from "../codec/types";
import { LoroText, type LoroContainer, type TextStyle } from "./containers";
import type { SequenceIdRun } from "./sequence-index";
import type { ContainerID, CounterSpan, PeerID, Value } from "./types";
import {
  hasTextMark,
  idLpKey,
  sameIdLp,
  type IdLp,
  type RelinquishedStyleEntry,
  type RestoreLog,
  type StepMode,
  type UndoAttributes,
  type UndoDiff,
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
    /** `cid`, or the copy of it that the step made. */
    text: LoroText,
    restoreLog: RestoreLog,
  ): void {
    const marks = this.#byCid.get(cid);
    if (marks === undefined) return;
    this.#byCid.delete(cid);
    applyMarks(doc, text.id, text, marks, restoreLog);
  }

  applyRest(
    doc: UndoHostDoc & TextStyleApplyHost,
    containerFor: (cid: ContainerID) => LoroContainer | undefined,
    canEdit: (container: LoroContainer) => boolean,
    restoreLog: RestoreLog,
  ): void {
    for (const [cid, marks] of [...this.#byCid]) {
      const container = containerFor(cid);
      if (!(container instanceof LoroText)) continue;
      if (!canEdit(container)) continue;
      this.#byCid.delete(cid);
      applyMarks(doc, container.id, container, marks, restoreLog);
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

function hasAttrs(attrs: UndoAttributes | undefined): attrs is UndoAttributes {
  if (attrs === undefined) return false;
  for (const _ in attrs) return true;
  return false;
}

interface OriginalStyle {
  readonly start: number;
  readonly end: number;
  readonly key: string;
  readonly written: Value;
  readonly restoredValue: Value;
  readonly restoredFrom?: IdLp;
  readonly relinquished?: boolean;
}

interface OriginalReplacement {
  readonly written: Value;
  readonly mark: WorkingStyleMark;
}

interface WorkingStyleMark extends UndoTextStyleMark {
  readonly relinquished?: RelinquishedStyleEntry;
}

interface RetainedTextRange {
  readonly nowStart: number;
  readonly nowEnd: number;
  readonly oldStart: number;
  readonly local?: UndoAttributes;
}

interface CopyRun {
  readonly start: number;
  readonly end: number;
  readonly oldStart: number;
  readonly firstId: CodecId;
  readonly local?: UndoAttributes;
  readonly histories: ReadonlyMap<string, readonly TextStyle[]> | undefined;
}

interface KeepEntry {
  readonly start: number;
  readonly end: number;
  readonly key: string;
  readonly hasUnchanged: boolean;
  readonly unchanged?: Value;
}

interface KeepRule {
  readonly key: string;
  readonly hasUnchanged: boolean;
  readonly unchanged?: Value;
}

interface KeepInterval {
  readonly start: number;
  readonly end: number;
  readonly rules: readonly KeepRule[];
}

interface TextRange {
  readonly start: number;
  readonly end: number;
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

function activeStyleWinner(
  history: readonly TextStyle[] | undefined,
  version: ReadonlyMap<bigint, number> | undefined,
): TextStyle | undefined {
  if (history === undefined || history.length === 0) return undefined;
  if (version === undefined) return history[history.length - 1];
  for (let i = history.length - 1; i >= 0; i -= 1) {
    const op = history[i]!;
    if (isStyleActiveAtVersion(op, version)) return op;
  }
  return undefined;
}

/**
 * Tags retained style keys on a private stack delta:
 * - `true`: skipped local write
 * - `false`: observed remote winner
 * - `null`: undecided (defer to normal ownership rules)
 * - omitted key (when local won an import): preserve any prior `true`.
 * Runs in AFTER-event text coordinates (advance `pos` on retain and insert, not delete).
 */
export function markSources(
  delta: readonly UndoTextDeltaItem[],
  local: boolean,
  current?: { readonly text: LoroText; readonly peer: bigint },
): UndoTextDeltaItem[] {
  const out: UndoTextDeltaItem[] = [];
  let pos = 0;
  for (const item of delta) {
    if (item.retain !== undefined) {
      const end = pos + item.retain;
      if (!hasAttrs(item.attributes)) {
        out.push({ retain: item.retain });
        pos = end;
        continue;
      }
      const baseAttr: Record<string, Value> = {};
      for (const key of Object.keys(item.attributes)) {
        baseAttr[key] = local ? true : null;
      }
      if (current !== undefined && end <= current.text.length) {
        const styleVersion = current.text._styleVersion;
        current.text._visitStyleRunsInRange(pos, end, (s, e, histories) => {
          const remote: Record<string, Value> = {};
          for (const key of Object.keys(baseAttr)) {
            const winner = activeStyleWinner(histories?.get(key), styleVersion);
            if (winner === undefined) {
              remote[key] = baseAttr[key]!;
            } else if (winner.startId.peer !== current.peer) {
              remote[key] = false;
            }
          }
          out.push(
            hasAttrs(remote) ? { retain: e - s, attributes: remote } : { retain: e - s },
          );
          pos = e;
        });
      }
      if (pos < end) {
        out.push({ retain: end - pos, attributes: baseAttr });
        pos = end;
      }
    } else if (item.delete !== undefined) {
      out.push({ delete: item.delete });
    } else if (item.insert !== undefined) {
      out.push(
        item.attributes !== undefined
          ? { insert: item.insert, attributes: { ...item.attributes } }
          : { insert: item.insert },
      );
      pos += item.insert.length;
    }
  }
  return out;
}

export function importedMarks(
  diff: UndoDiff,
  text: LoroText | undefined,
  localPeer: bigint,
): UndoDiff {
  if (diff.type !== "text" || !hasTextMark(diff)) return diff;
  const current =
    text !== undefined && text._hasAnyStyles() ? { text, peer: localPeer } : undefined;
  return { type: "text", diff: markSources(diff.diff, false, current) };
}

export function captureImportedMarks(
  doc: UndoHostDoc,
  batch: UndoDiffBatch,
  localPeer: bigint,
): void {
  for (const [cid, diff] of batch.entries) {
    if (diff.type !== "text" || !hasTextMark(diff)) continue;
    const c = doc.getContainerById(cid);
    batch.entries.set(
      cid,
      importedMarks(diff, c instanceof LoroText ? c : undefined, localPeer),
    );
  }
}

/** Styled retains in BEFORE-step coordinates (advance `pos` on retain and delete, not insert). */
function styledRetains(
  diff: readonly UndoTextDeltaItem[],
): { readonly start: number; readonly end: number; readonly attrs: UndoAttributes }[] {
  const out: {
    readonly start: number;
    readonly end: number;
    readonly attrs: UndoAttributes;
  }[] = [];
  let pos = 0;
  for (const item of diff) {
    if (item.retain !== undefined) {
      const start = pos;
      pos += item.retain;
      if (hasAttrs(item.attributes)) {
        out.push({ start, end: pos, attrs: item.attributes });
      }
    } else if (item.delete !== undefined) {
      pos += item.delete;
    }
  }
  return out;
}

function styledRanges(diff: readonly UndoTextDeltaItem[]): TextRange[] {
  const ans: TextRange[] = [];
  for (const { start, end } of styledRetains(diff)) {
    const prev = ans.at(-1);
    if (prev !== undefined && prev.end === start) {
      ans[ans.length - 1] = { start: prev.start, end };
    } else {
      ans.push({ start, end });
    }
  }
  return ans;
}

function buildKeepIntervals(entries: readonly KeepEntry[]): KeepInterval[] {
  if (entries.length === 0) return [];
  const events: {
    readonly pos: number;
    readonly kind: 0 | 1;
    readonly entry: KeepEntry;
  }[] = [];
  for (const entry of entries) {
    if (entry.start >= entry.end) continue;
    events.push({ pos: entry.start, kind: 1, entry });
    events.push({ pos: entry.end, kind: 0, entry });
  }
  if (events.length === 0) return [];
  events.sort((a, b) => a.pos - b.pos || a.kind - b.kind);

  const active = new Set<KeepEntry>();
  const intervals: KeepInterval[] = [];
  let i = 0;
  while (i < events.length) {
    const pos = events[i]!.pos;
    while (i < events.length && events[i]!.pos === pos) {
      const ev = events[i]!;
      if (ev.kind === 0) active.delete(ev.entry);
      else active.add(ev.entry);
      i += 1;
    }
    if (i >= events.length || active.size === 0) continue;
    const nextPos = events[i]!.pos;
    if (nextPos <= pos) continue;

    const unconditional = new Set<string>();
    const conditional: KeepRule[] = [];
    for (const entry of active) {
      if (!entry.hasUnchanged) {
        unconditional.add(entry.key);
      } else {
        conditional.push({
          key: entry.key,
          hasUnchanged: true,
          unchanged: entry.unchanged,
        });
      }
    }
    const rules: KeepRule[] = [];
    for (const key of unconditional) {
      rules.push({ key, hasUnchanged: false });
    }
    for (const rule of conditional) {
      if (!unconditional.has(rule.key)) rules.push(rule);
    }
    intervals.push({ start: pos, end: nextPos, rules });
  }
  return intervals;
}

function sameUndoAttrs(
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
    if (!deepValuesEqual(a[key], b[key], STYLE_EQ_OPTS)) return false;
  }
  return true;
}

function pushCleanTextItem(out: UndoTextDeltaItem[], item: UndoTextDeltaItem): void {
  const prev = out.at(-1);
  if (
    item.retain !== undefined &&
    prev !== undefined &&
    prev.retain !== undefined &&
    sameUndoAttrs(prev.attributes, item.attributes)
  ) {
    out[out.length - 1] =
      prev.attributes !== undefined
        ? { retain: prev.retain + item.retain, attributes: prev.attributes }
        : { retain: prev.retain + item.retain };
    return;
  }
  out.push(item);
}

/**
 * Returns `diff` with the matching keys of `intervals` removed from its retains.
 * `intervals` are sorted, disjoint BEFORE-step event ranges (advance `pos` on
 * retain and delete, not insert).
 */
function withoutKeptKeys(
  diff: readonly UndoTextDeltaItem[],
  intervals: readonly KeepInterval[],
): UndoTextDeltaItem[] {
  if (intervals.length === 0) return [...diff];
  const ans: UndoTextDeltaItem[] = [];
  let idx = 0;
  let pos = 0;
  for (const item of diff) {
    if (item.insert !== undefined) {
      pushCleanTextItem(ans, item);
      continue;
    }
    if (item.delete !== undefined) {
      pushCleanTextItem(ans, item);
      pos += item.delete;
      continue;
    }
    const len = item.retain ?? 0;
    const end = pos + len;
    while (pos < end) {
      while (idx < intervals.length && intervals[idx]!.end <= pos) {
        idx += 1;
      }
      const cur = idx < intervals.length ? intervals[idx] : undefined;
      if (cur !== undefined && cur.start <= pos) {
        const n = Math.min(cur.end, end) - pos;
        if (hasAttrs(item.attributes)) {
          let filtered: Record<string, Value> | undefined;
          let droppedAny = false;
          for (const [k, v] of Object.entries(item.attributes)) {
            const drop = cur.rules.some(
              (rule) =>
                rule.key === k &&
                (!rule.hasUnchanged ||
                  deepValuesEqual(rule.unchanged ?? null, v ?? null, STYLE_EQ_OPTS)),
            );
            if (drop) {
              droppedAny = true;
            } else {
              filtered ??= {};
              filtered[k] = v;
            }
          }
          if (!droppedAny) {
            pushCleanTextItem(ans, { retain: n, attributes: { ...item.attributes } });
          } else if (filtered !== undefined) {
            pushCleanTextItem(ans, { retain: n, attributes: filtered });
          } else {
            pushCleanTextItem(ans, { retain: n });
          }
        } else {
          pushCleanTextItem(ans, { retain: n });
        }
        pos += n;
      } else {
        const n = (cur === undefined ? end : Math.min(cur.start, end)) - pos;
        pushCleanTextItem(
          ans,
          hasAttrs(item.attributes)
            ? { retain: n, attributes: { ...item.attributes } }
            : { retain: n },
        );
        pos += n;
      }
    }
  }
  while (ans.length > 0) {
    const last = ans[ans.length - 1]!;
    if (last.retain !== undefined && !hasAttrs(last.attributes)) ans.pop();
    else break;
  }
  return ans;
}

/** Insertions outside the undo history, in today's UTF-16 event positions. */
function computeLaterInsertions(later: UndoDiff | undefined): TextRange[] {
  if (later?.type !== "text") return [];
  const inserted: TextRange[] = [];
  let pos = 0;
  for (const item of later.diff) {
    if (item.retain !== undefined) {
      pos += item.retain;
    } else if (item.insert !== undefined && item.insert.length > 0) {
      inserted.push({ start: pos, end: pos + item.insert.length });
      pos += item.insert.length;
    }
  }
  return inserted;
}

function intersectRanges(
  ranges: readonly TextRange[],
  filter: readonly TextRange[],
): TextRange[] {
  if (ranges.length === 0 || filter.length === 0) return [];
  const out: TextRange[] = [];
  let fi = 0;
  for (const r of ranges) {
    while (fi < filter.length && filter[fi]!.end <= r.start) fi += 1;
    for (let j = fi; j < filter.length && filter[j]!.start < r.end; j += 1) {
      const f = filter[j]!;
      const start = Math.max(r.start, f.start);
      const end = Math.min(r.end, f.end);
      if (start < end) out.push({ start, end });
    }
  }
  return out;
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
          if (match.kind === "outside") return;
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

  hasSkippedMarks(later: UndoDiffBatch | undefined): boolean {
    if (later === undefined || !later.tracksLocalMarks) return false;
    const diff = later.entries.get(this.cid);
    return diff !== undefined && hasTextMark(diff);
  }

  #keepLaterMarks(
    attr: UndoAttributes,
    oldStart: number,
    oldEnd: number,
    nowStart: number,
    keepEntries: KeepEntry[],
  ): void {
    const keys = Object.keys(attr);
    let pos = oldStart;
    while (pos < oldEnd) {
      let end = oldEnd;
      const keepKeys: string[] = [];
      for (const key of keys) {
        const entries = this.originals.get(key);
        if (entries !== undefined && entries.length > 0) {
          let low = 0;
          let high = entries.length;
          while (low < high) {
            const mid = (low + high) >>> 1;
            if (entries[mid]!.end <= pos) low = mid + 1;
            else high = mid;
          }
          const mark = low < entries.length ? entries[low] : undefined;
          if (mark !== undefined) {
            if (mark.start <= pos) {
              end = Math.min(end, mark.end);
              continue;
            }
            end = Math.min(end, mark.start);
          }
        }
        keepKeys.push(key);
      }
      if (keepKeys.length > 0) {
        const s = nowStart + (pos - oldStart);
        const e = nowStart + (end - oldStart);
        for (const key of keepKeys) {
          keepEntries.push({ start: s, end: e, key, hasUnchanged: false });
        }
      }
      pos = end;
    }
  }

  rebase(
    doc: UndoHostDoc,
    later: UndoDiffBatch,
    view: ContainerView,
    inverse: UndoDiffBatch,
    mayHaveCopies: boolean,
  ): void {
    if (this.originals.size === 0) return;
    const target = resolveRemap(view.map, this.cid);
    const laterDiff = later.entries.get(target);
    if (laterDiff?.type !== "text" || laterDiff.diff.length === 0) return;

    const keepEntries: KeepEntry[] = [];
    const next: RetainedTextRange[] = [];
    let old = 0;
    let now = 0;
    for (const item of laterDiff.diff) {
      if (item.retain !== undefined && item.retain > 0) {
        if (hasAttrs(item.attributes)) {
          this.#keepLaterMarks(item.attributes, old, old + item.retain, now, keepEntries);
        }
        if (mayHaveCopies) {
          next.push({
            nowStart: now,
            nowEnd: now + item.retain,
            oldStart: old,
            ...(later.tracksLocalMarks && hasAttrs(item.attributes)
              ? { local: { ...item.attributes } }
              : {}),
          });
        }
        old += item.retain;
        now += item.retain;
      } else if (item.delete !== undefined && item.delete > 0) {
        old += item.delete;
      } else if (item.insert !== undefined && item.insert.length > 0) {
        now += item.insert.length;
      }
    }
    if (keepEntries.length > 0) {
      const invEntry = inverse.entries.get(this.cid);
      if (invEntry?.type === "text") {
        const cleaned = withoutKeptKeys(invEntry.diff, buildKeepIntervals(keepEntries));
        if (cleaned.length === 0) inverse.delete(this.cid);
        else inverse.entries.set(this.cid, { type: "text", diff: cleaned });
      }
    }
    if (!mayHaveCopies) {
      this.originals.clear();
      return;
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
    text._visitNewerLocalRuns(
      start,
      end,
      peer,
      spanEnd,
      (rStart, rEnd, firstId, histories) => {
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
              ...(t.local !== undefined ? { local: t.local } : {}),
              histories,
            });
          }
        }
      },
    );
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
): OriginalReplacement[] {
  let low = 0;
  let high = original.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (original[mid]!.end <= oldStart) low = mid + 1;
    else high = mid;
  }
  const oldEnd = oldStart + (rEnd - rStart);
  const out: OriginalReplacement[] = [];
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
      written: entry.written,
      mark: {
        start: s,
        end: e,
        key: entry.key,
        value: entry.restoredValue,
        ...(entry.restoredFrom !== undefined ? { restoredFrom: entry.restoredFrom } : {}),
        ...(relEntry !== undefined ? { relinquished: relEntry } : {}),
      },
    });
  }
  return out;
}

/**
 * What a mark that an equal-valued undo gave up stands for on one run: the
 * earlier writer of the same value. `outside` names that writer, if there is
 * one; it, not the physical mark, says whether a step may change the run.
 */
function resolveRelinquishedMatch(
  history: readonly TextStyle[],
  style: TextStyle,
  initialCutoff: number,
  ownership: Ownership,
):
  | { readonly kind: "restored"; readonly original: IdLp }
  | { readonly kind: "outside"; readonly prior: TextStyle | undefined } {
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
    if (
      prior === undefined ||
      !deepValuesEqual(prior.value ?? null, targetVal, STYLE_EQ_OPTS)
    ) {
      return { kind: "outside", prior: undefined };
    }
    const pm = ownership.effectiveStyleOp(prior);
    if (pm.kind === "relinquished") {
      if (pm.cutoff >= cutoff) return { kind: "outside", prior };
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
    return { kind: "outside", prior };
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
 * Splits `[start, end)` (a contiguous counter run of `peer`) into sub-runs that
 * are NOT copies (`lamport <= originalLamport`) and those that ARE newer local
 * copies (`lamport > originalLamport`).
 */
function splitByCopyLamport(
  doc: UndoHostDoc,
  peer: bigint,
  start: number,
  end: number,
  originalLamport: number,
): { readonly oldRun?: SequenceIdRun; readonly copyRun?: SequenceIdRun } {
  if (start >= end) return {};
  const peerStr = String(peer) as PeerID;
  if (doc._lamportOf(peerStr, start) > originalLamport) {
    return { copyRun: { start: { peer, counter: start }, length: end - start } };
  }
  if (doc._lamportOf(peerStr, end - 1) <= originalLamport) {
    return { oldRun: { start: { peer, counter: start }, length: end - start } };
  }
  let low = start + 1;
  let high = end - 1;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (doc._lamportOf(peerStr, mid) <= originalLamport) low = mid + 1;
    else high = mid;
  }
  return {
    oldRun: { start: { peer, counter: start }, length: low - start },
    copyRun: { start: { peer, counter: low }, length: end - low },
  };
}

/**
 * Applies ownership decisions to `diff`'s retain style attributes (dropping only
 * keys handled by `StyleWrites`, owned by collaborators, or unchanged local ops,
 * matching Rust `undo/text_styles.rs` + `richtext_state.rs::Decider`) and computes
 * exact per-character, per-key `StyleWrites`.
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
  const styledByCid = new Map<ContainerID, TextRange[]>();
  const candidates: ContainerID[] = [];

  for (const [cid, d] of diff.entries) {
    if (d.type !== "text") continue;
    const styled = styledRanges(d.diff);
    if (styled.length === 0) continue;
    styledByCid.set(cid, styled);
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
    view.cover(doc, rawCid);
    const cid = resolveRemap(view.map, rawCid);
    const presence = doc._containerPresence(cid);
    if (presence === "gone" && mode === "dry-run") continue;
    const container = doc.getContainerById(cid);
    if (!(container instanceof LoroText)) continue;
    const markedText = markedTexts.get(rawCid) ?? markedTexts.get(cid);
    const hasMarkedOriginals =
      markedText !== undefined && markedText.originals.size > 0 && stepSpan !== undefined;
    const styled = styledByCid.get(rawCid) ?? [];
    if (!container._hasAnyStyles() && !hasMarkedOriginals) continue;

    const laterDiff = ownership.later?.entries.get(cid);
    const laterInsertions = computeLaterInsertions(laterDiff);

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
    if (candidateStyles.length === 0 && !hasMarkedOriginals && styled.length === 0) {
      continue;
    }

    const planKeepEntries: KeepEntry[] = [];
    const workingMarks: WorkingStyleMark[] = [];
    const styleByMark = new WeakMap<WorkingStyleMark, TextStyle>();

    // Step A: style ops belonging to (or restored by) this step.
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
          if (match.kind === "outside") return;

          const visibleRanges: TextRange[] = [];
          if (match.kind === "restored" && peer === match.original.peer) {
            const { oldRun, copyRun } = splitByCopyLamport(
              doc,
              peer,
              start,
              end,
              match.original.lamport,
            );
            if (oldRun !== undefined) {
              for (const r of container._sequence.visibleMetricRangesForIdRuns(
                [oldRun],
                "utf16",
              )) {
                visibleRanges.push(r);
              }
            }
            if (copyRun !== undefined && laterInsertions.length > 0) {
              const copyVis = container._sequence.visibleMetricRangesForIdRuns(
                [copyRun],
                "utf16",
              );
              for (const r of intersectRanges(copyVis, laterInsertions)) {
                visibleRanges.push(r);
              }
            }
          } else {
            const run: SequenceIdRun = {
              start: { peer, counter: start },
              length: end - start,
            };
            for (const r of container._sequence.visibleMetricRangesForIdRuns(
              [run],
              "utf16",
            )) {
              visibleRanges.push(r);
            }
          }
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
            planKeepEntries.push({
              start: range.start,
              end: range.end,
              key,
              hasUnchanged: false,
            });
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

    // Step B: check collaborator ownership & unchanged own writes on styled retains.
    if (styled.length > 0 && container._hasAnyStyles()) {
      for (const range of styled) {
        container._visitStyleRunsInRange(range.start, range.end, (s, e, histories) => {
          if (histories === undefined) return;
          for (const [key, history] of histories) {
            const winner = history[history.length - 1];
            if (winner === undefined) continue;
            const baseMatch = ownership.effectiveStyleOp(winner);
            const relinquished =
              baseMatch.kind === "relinquished"
                ? resolveRelinquishedMatch(history, winner, baseMatch.cutoff, ownership)
                : undefined;
            const match = relinquished ?? baseMatch;
            const priorWriter =
              relinquished?.kind === "outside" ? relinquished.prior : undefined;
            if (match.kind !== "outside") {
              // Handled in Step A (or skipped as copy for Pass 2).
              continue;
            }
            const writer = priorWriter ?? winner;
            const winnerId: IdLp = {
              peer: writer.startId.peer,
              lamport: writer.lamport,
            };
            if (!ownership.ownsValue(winnerId)) {
              planKeepEntries.push({ start: s, end: e, key, hasUnchanged: false });
            } else {
              planKeepEntries.push({
                start: s,
                end: e,
                key,
                hasUnchanged: true,
                unchanged: (winner.value ?? null) as Value,
              });
            }
          }
        });
      }
    }

    // Step C: apply ownership keep decisions to the positional diff first.
    if (planKeepEntries.length > 0) {
      const entry = diff.entries.get(rawCid);
      if (entry?.type === "text") {
        const cleaned = withoutKeptKeys(entry.diff, buildKeepIntervals(planKeepEntries));
        if (cleaned.length === 0) diff.delete(rawCid);
        else diff.entries.set(rawCid, { type: "text", diff: cleaned });
      }
    }

    // Step D: restore reinserted-character styles (Pass 1 inside anchors, Pass 2 outside).
    let finalWorking: WorkingStyleMark[] = workingMarks;
    if (hasMarkedOriginals) {
      const nextWorking: WorkingStyleMark[] = [];
      // Pass 1: copies inside the step's current style anchors.
      for (const m of workingMarks) {
        const original = markedText.originals.get(m.key);
        const restoresOtherPeer =
          m.restoredFrom !== undefined && !ownership.ownsValue(m.restoredFrom);
        if (original === undefined) {
          nextWorking.push(m);
          continue;
        }
        if (markedText.retained.length === 0) {
          if (restoresOtherPeer) {
            nextWorking.push(m);
            continue;
          }
          let low = 0;
          let high = original.length;
          while (low < high) {
            const mid = (low + high) >>> 1;
            if (original[mid]!.end <= m.start) low = mid + 1;
            else high = mid;
          }
          const first = low < original.length ? original[low] : undefined;
          if (
            first !== undefined &&
            first.start <= m.start &&
            m.end <= first.end &&
            sameIdLp(first.restoredFrom, m.restoredFrom)
          ) {
            nextWorking.push(m);
            continue;
          }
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
          const keepRemote = c.local?.[m.key] === false;
          const sources = originalsIn(
            original,
            c.start,
            c.end,
            c.oldStart,
            cid,
            relStyle,
            ownership,
          );
          if (
            !keepRemote &&
            (restoresOtherPeer ||
              (sources.length > 0 &&
                sources[0]!.mark.start === c.start &&
                sources[0]!.mark.end === c.end &&
                sameIdLp(sources[0]!.mark.restoredFrom, m.restoredFrom)))
          ) {
            continue;
          }
          if (cursor < c.start) {
            nextWorking.push({ ...m, start: cursor, end: c.start });
          }
          if (!keepRemote) {
            for (const rep of sources) {
              nextWorking.push(rep.mark);
            }
          }
          cursor = c.end;
        }
        if (cursor < m.end) {
          nextWorking.push({ ...m, start: cursor, end: m.end });
        }
      }

      // Pass 2: copies outside the step's current style anchors.
      const curTextEntry = diff.entries.get(rawCid);
      if (curTextEntry?.type === "text") {
        const pass2Keep: KeepEntry[] = [];
        for (const retain of styledRetains(curTextEntry.diff)) {
          const copies = markedText.copies(
            container,
            ownership.step.peer,
            stepSpan.end,
            retain.start,
            retain.end,
          );
          if (copies.length === 0) continue;
          for (const c of copies) {
            for (const [key, diffVal] of Object.entries(retain.attrs)) {
              const original = markedText.originals.get(key);
              if (original === undefined) continue;
              const winner = c.histories?.get(key)?.at(-1);
              if (winner !== undefined) {
                const winnerId: IdLp = {
                  peer: winner.startId.peer,
                  lamport: winner.lamport,
                };
                if (ownership.step.contains(winnerId) || !ownership.ownsValue(winnerId)) {
                  continue;
                }
              }
              const currentVal = (winner?.value ?? null) as Value;
              const localSource = c.local?.[key];
              if (localSource === true) {
                // Paused or excluded local mark follows the positional rule.
                continue;
              }
              if (localSource === false) {
                // An observed collaborator still owns this key even if its value matches.
                pass2Keep.push({
                  start: c.start,
                  end: c.end,
                  key,
                  hasUnchanged: false,
                });
                continue;
              }
              pass2Keep.push({
                start: c.start,
                end: c.end,
                key,
                hasUnchanged: false,
              });
              if (!deepValuesEqual(diffVal ?? null, currentVal, STYLE_EQ_OPTS)) {
                for (const { written, mark } of originalsIn(
                  original,
                  c.start,
                  c.end,
                  c.oldStart,
                  cid,
                  winner,
                  ownership,
                )) {
                  if (
                    deepValuesEqual(written, currentVal, STYLE_EQ_OPTS) &&
                    deepValuesEqual(mark.value, diffVal ?? null, STYLE_EQ_OPTS)
                  ) {
                    nextWorking.push(mark);
                  }
                }
              }
            }
          }
        }
        if (pass2Keep.length > 0) {
          const cleaned = withoutKeptKeys(
            curTextEntry.diff,
            buildKeepIntervals(pass2Keep),
          );
          if (cleaned.length === 0) diff.delete(rawCid);
          else diff.entries.set(rawCid, { type: "text", diff: cleaned });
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
      writes.visible.push([cid, allMarks]);
    } else if (presence !== "alive") {
      writes.deferred.set(cid, allMarks);
    } else {
      writes.visible.push([cid, allMarks]);
    }
  }

  return writes;
}
