import type { LoroText } from "./containers";
import type { TextUpdateOptions } from "./types";

const UTF8_ENCODER = new TextEncoder();

interface DiffHandler {
  insert(oldIndex: number, newIndex: number, newLen: number): void;
  delete(oldIndex: number, oldLen: number): void;
}

class OffsetVec {
  readonly #offset: number;
  readonly #data: Uint32Array;

  constructor(maxD: number) {
    this.#offset = maxD;
    this.#data = new Uint32Array(maxD << 1);
  }

  get(index: number): number {
    return this.#data[index + this.#offset]!;
  }

  set(index: number, value: number): void {
    this.#data[index + this.#offset] = value;
  }

  get length(): number {
    return this.#data.length;
  }
}

function commonPrefix(
  oldArr: readonly number[],
  oldStart: number,
  oldEnd: number,
  newArr: readonly number[],
  newStart: number,
  newEnd: number,
): number {
  const limit = Math.min(oldEnd - oldStart, newEnd - newStart);
  let i = 0;
  while (i < limit && oldArr[oldStart + i] === newArr[newStart + i]) {
    i += 1;
  }
  return i;
}

function commonSuffixLen(
  oldArr: readonly number[],
  oldStart: number,
  oldEnd: number,
  newArr: readonly number[],
  newStart: number,
  newEnd: number,
): number {
  const limit = Math.min(oldEnd - oldStart, newEnd - newStart);
  let i = 0;
  while (i < limit && oldArr[oldEnd - 1 - i] === newArr[newEnd - 1 - i]) {
    i += 1;
  }
  return i;
}

function nowMs(): number {
  return typeof performance !== "undefined" ? performance.now() : Date.now();
}

function checkTimeout(timeoutMs: number | undefined, startTime: number): void {
  if (timeoutMs !== undefined && nowMs() - startTime > timeoutMs) {
    throw new Error("Timeout");
  }
}

function findMiddleSnake(
  timeoutMs: number | undefined,
  startTime: number,
  oldArr: readonly number[],
  oldStart: number,
  oldEnd: number,
  newArr: readonly number[],
  newStart: number,
  newEnd: number,
  vf: OffsetVec,
  vb: OffsetVec,
): { xStart: number; yStart: number } | undefined {
  const n = oldEnd - oldStart;
  const m = newEnd - newStart;
  const delta = n - m;
  const odd = (delta & 1) !== 0;
  vf.set(1, 0);
  vb.set(1, 0);
  const dMax = Math.ceil((n + m) / 2) + 1;

  for (let d = 0; d < dMax; d += 1) {
    for (let k = d; k >= -d; k -= 2) {
      let x =
        k === -d || (k !== d && vf.get(k - 1) < vf.get(k + 1))
          ? vf.get(k + 1)
          : vf.get(k - 1) + 1;
      const y = x - k;
      const x0 = x;
      const y0 = y;
      if (x < n && y < m) {
        x += commonPrefix(oldArr, oldStart + x, oldEnd, newArr, newStart + y, newEnd);
      }
      vf.set(k, x);
      if (odd && Math.abs(k - delta) <= d - 1 && vf.get(k) + vb.get(delta - k) >= n) {
        return { xStart: x0 + oldStart, yStart: y0 + newStart };
      }
      checkTimeout(timeoutMs, startTime);
    }

    for (let k = d; k >= -d; k -= 2) {
      let x =
        k === -d || (k !== d && vb.get(k - 1) < vb.get(k + 1))
          ? vb.get(k + 1)
          : vb.get(k - 1) + 1;
      let y = x - k;
      if (x < n && y < m) {
        const advance = commonSuffixLen(
          oldArr,
          oldStart,
          oldStart + n - x,
          newArr,
          newStart,
          newStart + m - y,
        );
        x += advance;
        y += advance;
      }
      vb.set(k, x);
      if (!odd && Math.abs(k - delta) <= d && vb.get(k) + vf.get(delta - k) >= n) {
        return { xStart: n - x + oldStart, yStart: m - y + newStart };
      }
      checkTimeout(timeoutMs, startTime);
    }
  }
  return undefined;
}

const DIR_LEFT = 0;
const DIR_UP = 1;
const DIR_UP_LEFT = 2;

/**
 * Takes entries of equal cost in the order of Rust's `std::collections::BinaryHeap`.
 * That order decides between diffs of equal cost, such as whether a replacement
 * inserts or deletes first, and so which styles the new text gets.
 */
class MinHeap {
  readonly #costs: number[] = [];
  readonly #points: number[] = [];
  readonly #dirs: number[] = [];

  get size(): number {
    return this.#costs.length;
  }

  push(point: number, cost: number, dir: number): void {
    this.#costs.push(cost);
    this.#points.push(point);
    this.#dirs.push(dir);
    this.#siftUp(this.#costs.length - 1);
  }

  #siftUp(index: number): void {
    let i = index;
    while (i > 0) {
      const parent = (i - 1) >> 1;
      if (this.#costs[parent]! <= this.#costs[i]!) break;
      this.#swap(parent, i);
      i = parent;
    }
  }

  pop(): [number, number, number] {
    const point = this.#points[0]!;
    const cost = this.#costs[0]!;
    const dir = this.#dirs[0]!;
    const lastP = this.#points.pop()!;
    const lastC = this.#costs.pop()!;
    const lastD = this.#dirs.pop()!;
    if (this.#costs.length > 0) {
      this.#points[0] = lastP;
      this.#costs[0] = lastC;
      this.#dirs[0] = lastD;
      // Walk the hole to the bottom along the cheaper child, the right one on a
      // tie, then sift up.
      const len = this.#costs.length;
      let i = 0;
      let child = 1;
      while (child < len) {
        if (child + 1 < len && this.#costs[child + 1]! <= this.#costs[child]!) child += 1;
        this.#swap(i, child);
        i = child;
        child = i * 2 + 1;
      }
      this.#siftUp(i);
    }
    return [point, cost, dir];
  }

  #swap(a: number, b: number): void {
    const tc = this.#costs[a]!;
    this.#costs[a] = this.#costs[b]!;
    this.#costs[b] = tc;
    const tp = this.#points[a]!;
    this.#points[a] = this.#points[b]!;
    this.#points[b] = tp;
    const td = this.#dirs[a]!;
    this.#dirs[a] = this.#dirs[b]!;
    this.#dirs[b] = td;
  }
}

function djDiff(
  handler: DiffHandler,
  oldArr: readonly number[],
  oldStart: number,
  oldEnd: number,
  newArr: readonly number[],
  newStart: number,
  newEnd: number,
  maxTryCount: number,
): boolean {
  const prefix = commonPrefix(oldArr, oldStart, oldEnd, newArr, newStart, newEnd);
  const oStart = oldStart + prefix;
  const nStart = newStart + prefix;
  const suffix = commonSuffixLen(oldArr, oStart, oldEnd, newArr, nStart, newEnd);
  const oLen = oldEnd - suffix - oStart;
  const nLen = newEnd - suffix - nStart;
  if (oLen >= 0xffff || nLen >= 0xffff) return false;

  if (oLen === 0) {
    if (nLen === 0) return true;
    handler.insert(oStart, nStart, nLen);
    return true;
  }
  if (nLen === 0) {
    handler.delete(oStart, oLen);
    return true;
  }

  const visited = new Map<number, number>();
  const q = new MinHeap();
  q.push(0, 0, DIR_UP_LEFT);
  const goal = (oLen << 16) | nLen;

  while (q.size > 0) {
    const [point, cost, from] = q.pop();
    if (visited.has(point)) continue;
    visited.set(point, from);
    if (point === goal) break;
    if (visited.size + q.size > maxTryCount) return false;

    const x = point >>> 16;
    const y = point & 0xffff;
    if (x < oLen) {
      const next = ((x + 1) << 16) | y;
      if (!visited.has(next)) {
        q.push(next, cost + 1 + (from !== DIR_LEFT ? 8 : 0), DIR_LEFT);
      }
    }
    if (y < nLen) {
      const next = (x << 16) | (y + 1);
      if (!visited.has(next)) {
        q.push(next, cost + 1 + (from !== DIR_UP ? 8 : 0), DIR_UP);
      }
    }
    if (x < oLen && y < nLen && oldArr[oStart + x] === newArr[nStart + y]) {
      const next = ((x + 1) << 16) | (y + 1);
      if (!visited.has(next)) {
        q.push(next, from === DIR_UP_LEFT ? cost : cost + 1, DIR_UP_LEFT);
      }
    }
  }

  let cx = oLen;
  let cy = nLen;
  const path: [number, number][] = [];
  while (cx > 0 || cy > 0) {
    const dir = visited.get((cx << 16) | cy)!;
    const last = path[path.length - 1];
    if (last !== undefined && last[0] === dir) {
      last[1] += 1;
    } else {
      path.push([dir, 1]);
    }
    if (dir === DIR_LEFT) cx -= 1;
    else if (dir === DIR_UP) cy -= 1;
    else {
      cx -= 1;
      cy -= 1;
    }
  }
  path.reverse();

  let oldIndex = prefix;
  let newIndex = prefix;
  for (const [dir, count] of path) {
    if (dir === DIR_LEFT) {
      handler.delete(oldStart + oldIndex, count);
      oldIndex += count;
    } else if (dir === DIR_UP) {
      handler.insert(oldStart + oldIndex, newStart + newIndex, count);
      newIndex += count;
    } else {
      oldIndex += count;
      newIndex += count;
    }
  }
  return true;
}

function conquer(
  handler: DiffHandler,
  shouldUseDj: boolean,
  timeoutMs: number | undefined,
  startTime: number,
  oldArr: readonly number[],
  oldStart: number,
  oldEnd: number,
  newArr: readonly number[],
  newStart: number,
  newEnd: number,
  vf: OffsetVec,
  vb: OffsetVec,
): void {
  const prefix = commonPrefix(oldArr, oldStart, oldEnd, newArr, newStart, newEnd);
  let oStart = oldStart + prefix;
  let nStart = newStart + prefix;
  const suffix = commonSuffixLen(oldArr, oStart, oldEnd, newArr, nStart, newEnd);
  const oEnd = oldEnd - suffix;
  const nEnd = newEnd - suffix;

  if (oStart < oEnd || nStart < nEnd) {
    const lenOld = oEnd - oStart;
    const lenNew = nEnd - nStart;
    if (shouldUseDj && Math.max(lenOld, 1) * Math.max(lenNew, 1) < 128 * 128) {
      if (djDiff(handler, oldArr, oStart, oEnd, newArr, nStart, nEnd, 10_000)) {
        return;
      }
    }
    if (nStart >= nEnd) {
      handler.delete(oStart, oEnd - oStart);
    } else if (oStart >= oEnd) {
      handler.insert(oStart, nStart, nEnd - nStart);
    } else {
      const mid = findMiddleSnake(
        timeoutMs,
        startTime,
        oldArr,
        oStart,
        oEnd,
        newArr,
        nStart,
        nEnd,
        vf,
        vb,
      );
      if (mid !== undefined) {
        conquer(
          handler,
          shouldUseDj,
          timeoutMs,
          startTime,
          oldArr,
          oStart,
          mid.xStart,
          newArr,
          nStart,
          mid.yStart,
          vf,
          vb,
        );
        conquer(
          handler,
          shouldUseDj,
          timeoutMs,
          startTime,
          oldArr,
          mid.xStart,
          oEnd,
          newArr,
          mid.yStart,
          nEnd,
          vf,
          vb,
        );
      } else {
        handler.delete(oStart, oEnd - oStart);
        handler.insert(oStart, nStart, nEnd - nStart);
      }
    }
  }
}

function runDiff(
  handler: DiffHandler,
  options: TextUpdateOptions | undefined,
  oldArr: readonly number[],
  newArr: readonly number[],
): void {
  const timeoutMs = options?.timeoutMs;
  const useRefinedDiff = options?.useRefinedDiff ?? true;
  const maxD = Math.ceil((oldArr.length + newArr.length) / 2) + 1;
  const vf = new OffsetVec(maxD);
  const vb = new OffsetVec(maxD);
  const startTime = timeoutMs !== undefined ? nowMs() : 0;
  conquer(
    handler,
    useRefinedDiff,
    timeoutMs,
    startTime,
    oldArr,
    0,
    oldArr.length,
    newArr,
    0,
    newArr.length,
    vf,
    vb,
  );
}

function toCodePoints(text: string): number[] {
  const out: number[] = [];
  for (let i = 0; i < text.length; ) {
    const cp = text.codePointAt(i)!;
    out.push(cp);
    i += cp > 0xffff ? 2 : 1;
  }
  return out;
}

function codePointsToString(cps: readonly number[], start: number, end: number): string {
  const chunks: string[] = [];
  const step = 4096;
  for (let i = start; i < end; i += step) {
    chunks.push(String.fromCodePoint(...cps.slice(i, Math.min(end, i + step))));
  }
  return chunks.join("");
}

function changedRegion(
  oldText: string,
  newText: string,
): { start: number; oldMid: string; newMid: string } {
  const oldBytes = UTF8_ENCODER.encode(oldText);
  const newBytes = UTF8_ENCODER.encode(newText);
  const limit = Math.min(oldBytes.length, newBytes.length);
  let prefix = 0;
  while (prefix < limit && oldBytes[prefix] === newBytes[prefix]) prefix += 1;
  while (prefix > 0 && (oldBytes[prefix]! & 0xc0) === 0x80) prefix -= 1;

  // Walk UTF-16 code points matching prefix bytes.
  let utf16Prefix = 0;
  let byteCount = 0;
  while (byteCount < prefix && utf16Prefix < oldText.length) {
    const cp = oldText.codePointAt(utf16Prefix)!;
    byteCount += cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
    utf16Prefix += cp > 0xffff ? 2 : 1;
  }

  let suffix = 0;
  const maxSuffix = Math.min(oldBytes.length - prefix, newBytes.length - prefix);
  while (
    suffix < maxSuffix &&
    oldBytes[oldBytes.length - 1 - suffix] === newBytes[newBytes.length - 1 - suffix]
  ) {
    suffix += 1;
  }
  while (suffix > 0 && (oldBytes[oldBytes.length - suffix]! & 0xc0) === 0x80) {
    suffix -= 1;
  }

  let utf16OldEnd = oldText.length;
  let utf16NewEnd = newText.length;
  let suffixBytes = 0;
  while (suffixBytes < suffix && utf16OldEnd > utf16Prefix) {
    const prev =
      utf16OldEnd >= 2 &&
      (oldText.charCodeAt(utf16OldEnd - 1) & 0xfc00) === 0xdc00 &&
      (oldText.charCodeAt(utf16OldEnd - 2) & 0xfc00) === 0xd800
        ? 2
        : 1;
    const cp = oldText.codePointAt(utf16OldEnd - prev)!;
    suffixBytes += cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
    utf16OldEnd -= prev;
    utf16NewEnd -= prev;
  }
  return {
    start: utf16Prefix,
    oldMid: oldText.slice(utf16Prefix, utf16OldEnd),
    newMid: newText.slice(utf16Prefix, utf16NewEnd),
  };
}

class DiffCursor {
  readonly #text: LoroText;
  #lastOldIndex = 0;
  #currentUtf16: number;
  #firstError: unknown;
  #hasError = false;

  constructor(text: LoroText, initialUtf16: number) {
    this.#text = text;
    this.#currentUtf16 = initialUtf16;
  }

  advanceTo(oldIndex: number, skippedUtf16: (from: number, to: number) => number): void {
    if (oldIndex > this.#lastOldIndex) {
      this.#currentUtf16 += skippedUtf16(this.#lastOldIndex, oldIndex);
      this.#lastOldIndex = oldIndex;
    }
  }

  insert(
    oldIndex: number,
    skippedUtf16: (from: number, to: number) => number,
    str: string,
  ): void {
    this.advanceTo(oldIndex, skippedUtf16);
    if (!this.#hasError) {
      try {
        this.#text.insert(this.#currentUtf16, str);
      } catch (error) {
        this.#firstError = error;
        this.#hasError = true;
      }
    }
    this.#currentUtf16 += str.length;
  }

  delete(
    oldIndex: number,
    oldLen: number,
    skippedUtf16: (from: number, to: number) => number,
    deletedUtf16Len: number,
  ): void {
    this.advanceTo(oldIndex, skippedUtf16);
    if (!this.#hasError) {
      try {
        this.#text.delete(this.#currentUtf16, deletedUtf16Len);
      } catch (error) {
        this.#firstError = error;
        this.#hasError = true;
      }
    }
    this.#lastOldIndex = oldIndex + oldLen;
  }

  finish(): void {
    if (this.#hasError) throw this.#firstError;
  }
}

function splitLinesInclusive(text: string): string[] {
  if (text.length === 0) return [];
  const lines: string[] = [];
  let start = 0;
  while (start < text.length) {
    const nl = text.indexOf("\n", start);
    if (nl === -1) {
      lines.push(text.slice(start));
      break;
    }
    lines.push(text.slice(start, nl + 1));
    start = nl + 1;
  }
  return lines;
}

export function updateTextMyers(
  text: LoroText,
  target: string,
  options?: TextUpdateOptions,
): void {
  const { start, oldMid, newMid } = changedRegion(text.toString(), target);
  if (oldMid.length === 0 && newMid.length === 0) return;
  const oldCps = toCodePoints(oldMid);
  const newCps = toCodePoints(newMid);
  const oldPrefixUtf16 = new Int32Array(oldCps.length + 1);
  for (let i = 0; i < oldCps.length; i += 1) {
    oldPrefixUtf16[i + 1] = oldPrefixUtf16[i]! + (oldCps[i]! > 0xffff ? 2 : 1);
  }
  const cursor = new DiffCursor(text, start);
  const skipped = (a: number, b: number) => oldPrefixUtf16[b]! - oldPrefixUtf16[a]!;
  runDiff(
    {
      insert(oldIndex, newIndex, newLen) {
        cursor.insert(
          oldIndex,
          skipped,
          codePointsToString(newCps, newIndex, newIndex + newLen),
        );
      },
      delete(oldIndex, oldLen) {
        cursor.delete(
          oldIndex,
          oldLen,
          skipped,
          oldPrefixUtf16[oldIndex + oldLen]! - oldPrefixUtf16[oldIndex]!,
        );
      },
    },
    options,
    oldCps,
    newCps,
  );
  cursor.finish();
}

export function updateTextByLineMyers(
  text: LoroText,
  target: string,
  options?: TextUpdateOptions,
): void {
  const oldText = text.toString();
  const lines: string[] = [];
  const lookup = new Map<string, number>();
  const intern = (s: string): number[] =>
    splitLinesInclusive(s).map((line) => {
      const existing = lookup.get(line);
      if (existing !== undefined) return existing;
      const idx = lines.length;
      lines.push(line);
      lookup.set(line, idx);
      return idx;
    });
  const oldArr = intern(oldText);
  const newArr = intern(target);
  const oldPrefixUtf16 = new Int32Array(oldArr.length + 1);
  for (let i = 0; i < oldArr.length; i += 1) {
    oldPrefixUtf16[i + 1] = oldPrefixUtf16[i]! + lines[oldArr[i]!]!.length;
  }
  const cursor = new DiffCursor(text, 0);
  const skipped = (a: number, b: number) => oldPrefixUtf16[b]! - oldPrefixUtf16[a]!;
  runDiff(
    {
      insert(oldIndex, newIndex, newLen) {
        let s = "";
        for (let i = newIndex; i < newIndex + newLen; i += 1) s += lines[newArr[i]!]!;
        cursor.insert(oldIndex, skipped, s);
      },
      delete(oldIndex, oldLen) {
        cursor.delete(
          oldIndex,
          oldLen,
          skipped,
          oldPrefixUtf16[oldIndex + oldLen]! - oldPrefixUtf16[oldIndex]!,
        );
      },
    },
    options,
    oldArr,
    newArr,
  );
  cursor.finish();
}
