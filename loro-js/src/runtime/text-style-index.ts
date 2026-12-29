import {
  compareLamportPeer,
  getOrCreate,
  lowerBound,
  normalizeIdRuns,
  sameOptionalId,
} from "./internal";
import { OrderedIndex } from "./ordered-index";
import { appendIdRun, upsertSegmentRange } from "./sequence-deletion-index";
import type { SequenceId, SequenceIdRun } from "./sequence-index";

export interface IndexedTextStyleMeta<Value = unknown> {
  readonly startId: SequenceId;
  readonly lamport: number;
  readonly info: number;
  readonly value: Value;
}

export interface TextStyleTransition<Meta> {
  readonly run: SequenceIdRun;
  readonly before: Meta | undefined;
  readonly after: Meta | undefined;
  readonly intermediateChanged?: boolean;
}

interface StyleSegment<Meta> {
  start: number;
  end: number;
  readonly histories: Map<string, Meta[]>;
  latestMetas: ReadonlyMap<string, Meta> | undefined;
}

interface SegmentLookup<Meta> {
  readonly start: number;
  readonly end: number;
  readonly segment: StyleSegment<Meta> | undefined;
}

export class TextStyleIndex<Meta extends IndexedTextStyleMeta> {
  readonly #segmentsByPeer = new Map<bigint, OrderedIndex<StyleSegment<Meta>>>();
  readonly #emptyMetas: ReadonlyMap<string, Meta> = new Map();

  get isEmpty(): boolean {
    return this.#segmentsByPeer.size === 0;
  }

  add(runs: readonly SequenceIdRun[], key: string, meta: Meta): void {
    for (const run of normalizePositiveRuns(runs)) {
      upsertSegmentRange(
        this.#segments(run.start.peer),
        run.start.counter,
        run.start.counter + run.length,
        createStyleSegment<Meta>,
        splitStyleSegment,
        (segment) => {
          this.#insertMeta(segment, key, meta);
        },
      );
    }
  }

  historyAt(id: SequenceId, key: string): readonly Meta[] | undefined {
    return this.#segmentAt(id)?.histories.get(key);
  }

  /** Every style that covers an element, by key, oldest first. */
  membershipAt(id: SequenceId): ReadonlyMap<string, readonly Meta[]> | undefined {
    return this.#segmentAt(id)?.histories;
  }

  /** Adds every style of `histories` to a run. */
  addMembership(
    runs: readonly SequenceIdRun[],
    histories: ReadonlyMap<string, readonly Meta[]>,
  ): void {
    for (const [key, history] of histories) {
      for (const meta of history) this.add(runs, key, meta);
    }
  }

  /**
   * Whether every element of the runs resolves `key` to a style whose value
   * satisfies `matches`. An element without a style for the key does not match.
   */
  everyWinner(
    runs: readonly SequenceIdRun[],
    key: string,
    version: ReadonlyMap<bigint, number> | undefined,
    matches: (meta: Meta) => boolean,
  ): boolean {
    return this.#scanRunSegments(
      runs,
      (_peer, _start, _end, segment) => {
        const meta = latestIncluded(segment.histories.get(key), version);
        return meta !== undefined && matches(meta);
      },
      () => false,
    );
  }

  /** Whether some element of the runs has any style for `key`, even an unmark. */
  someHasKey(
    runs: readonly SequenceIdRun[],
    key: string,
    version: ReadonlyMap<bigint, number> | undefined,
  ): boolean {
    let found = false;
    this.#scanRunSegments(runs, (_peer, _start, _end, segment) => {
      if (latestIncluded(segment.histories.get(key), version) !== undefined) {
        found = true;
        return false;
      }
    });
    return found;
  }

  /** Visits each style segment overlapping `runs` that has any history for `key`. */
  visitRunKeyHistories(
    runs: readonly SequenceIdRun[],
    key: string,
    visit: (peer: bigint, start: number, end: number, history: readonly Meta[]) => void,
  ): void {
    this.#scanRunSegments(runs, (peer, start, end, segment) => {
      const history = segment.histories.get(key);
      if (history !== undefined && history.length > 0) {
        visit(peer, start, end, history);
      }
    });
  }

  /**
   * Sub-runs where `meta` now resolves `key` and changed the resolved value:
   * the elements whose attribute an applied style changes.
   */
  winningRuns(
    runs: readonly SequenceIdRun[],
    key: string,
    meta: Meta,
    version: ReadonlyMap<bigint, number> | undefined,
    valuesEqual: (left: Meta["value"] | null, right: Meta["value"] | null) => boolean,
  ): SequenceIdRun[] {
    const output: { start: SequenceId; length: number }[] = [];
    this.#scanRunSegments(runs, (peer, start, end, segment) => {
      const history = segment.histories.get(key);
      if (latestIncluded(history, version) !== meta) return;
      const previous = latestIncluded(history, version, meta);
      if (valuesEqual(previous?.value ?? null, meta.value)) return;
      appendIdRun(output, peer, start, end - start);
    });
    return output;
  }

  metasAt(
    id: SequenceId,
    version?: ReadonlyMap<bigint, number>,
  ): ReadonlyMap<string, Meta> {
    return this.#resolvedMetas(this.#segmentAt(id), version);
  }

  resolver(
    version?: ReadonlyMap<bigint, number>,
  ): (id: SequenceId) => ReadonlyMap<string, Meta> {
    const lastByPeer = new Map<bigint, SegmentLookup<Meta>>();
    const resolved = new Map<StyleSegment<Meta>, ReadonlyMap<string, Meta>>();
    return (id) => {
      let lookup = lastByPeer.get(id.peer);
      if (lookup === undefined || id.counter < lookup.start || id.counter >= lookup.end) {
        lookup = this.#lookupAt(id);
        lastByPeer.set(id.peer, lookup);
      }
      const segment = lookup.segment;
      if (segment === undefined || version === undefined) {
        return this.#resolvedMetas(segment, version);
      }
      const cached = resolved.get(segment);
      if (cached !== undefined) return cached;
      const metas = this.#resolvedMetas(segment, version);
      resolved.set(segment, metas);
      return metas;
    };
  }

  transitions(
    runs: readonly SequenceIdRun[],
    key: string,
    beforeVersion: ReadonlyMap<bigint, number> | undefined,
    afterVersion: ReadonlyMap<bigint, number> | undefined,
    valuesEqual?: (left: Meta["value"] | null, right: Meta["value"] | null) => boolean,
  ): TextStyleTransition<Meta>[] {
    const transitions: TextStyleTransition<Meta>[] = [];
    this.#scanRunSegments(runs, (peer, start, end, segment) => {
      const history = segment.histories.get(key);
      const beforeIdx = latestIncludedIndex(history, beforeVersion);
      const afterIdx = latestIncludedIndex(history, afterVersion);
      const before = beforeIdx >= 0 ? history![beforeIdx] : undefined;
      const after = afterIdx >= 0 ? history![afterIdx] : undefined;
      const length = end - start;
      if (before === after || length === 0) return;
      let intermediateChanged = false;
      if (
        valuesEqual !== undefined &&
        history !== undefined &&
        valuesEqual(before?.value ?? null, after?.value ?? null)
      ) {
        const lo = Math.min(beforeIdx, afterIdx);
        const hi = Math.max(beforeIdx, afterIdx);
        const checkVer = afterIdx > beforeIdx ? afterVersion : beforeVersion;
        for (let i = lo + 1; i < hi; i += 1) {
          const mid = history[i]!;
          if (
            isIncludedAtVersion(mid, checkVer) &&
            !valuesEqual(before?.value ?? null, mid.value ?? null)
          ) {
            intermediateChanged = true;
            break;
          }
        }
      }
      const previous = transitions.at(-1);
      if (
        previous !== undefined &&
        previous.before === before &&
        previous.after === after &&
        Boolean(previous.intermediateChanged) === intermediateChanged &&
        previous.run.start.peer === peer &&
        previous.run.start.counter + previous.run.length === start
      ) {
        transitions[transitions.length - 1] = {
          run: { start: previous.run.start, length: previous.run.length + length },
          before,
          after,
          ...(intermediateChanged ? { intermediateChanged: true } : {}),
        };
      } else {
        transitions.push({
          run: { start: { peer, counter: start }, length },
          before,
          after,
          ...(intermediateChanged ? { intermediateChanged: true } : {}),
        });
      }
    });
    return transitions;
  }

  reset(): void {
    this.#segmentsByPeer.clear();
  }

  #segments(peer: bigint): OrderedIndex<StyleSegment<Meta>> {
    return getOrCreate(
      this.#segmentsByPeer,
      peer,
      () => new OrderedIndex((left, right) => left.start - right.start),
    );
  }

  #segmentAt(id: SequenceId): StyleSegment<Meta> | undefined {
    return this.#lookupAt(id).segment;
  }

  #lookupAt(id: SequenceId): SegmentLookup<Meta> {
    const segments = this.#segmentsByPeer.get(id.peer);
    if (segments === undefined) {
      return {
        start: Number.MIN_SAFE_INTEGER,
        end: Number.MAX_SAFE_INTEGER,
        segment: undefined,
      };
    }
    const nextIndex = segments._lowerBoundBy(
      (segment) => segment.start - (id.counter + 1),
    );
    const previous = segments.at(nextIndex - 1);
    if (previous !== undefined && id.counter < previous.end) {
      return { start: previous.start, end: previous.end, segment: previous };
    }
    return {
      start: previous?.end ?? Number.MIN_SAFE_INTEGER,
      end: segments.at(nextIndex)?.start ?? Number.MAX_SAFE_INTEGER,
      segment: undefined,
    };
  }

  #scanRunSegments(
    runs: readonly SequenceIdRun[],
    onSegment: (
      peer: bigint,
      start: number,
      end: number,
      segment: StyleSegment<Meta>,
    ) => boolean | void,
    onGap?: () => boolean | void,
  ): boolean {
    for (const run of normalizePositiveRuns(runs)) {
      const segments = this.#segmentsByPeer.get(run.start.peer);
      const end = run.start.counter + run.length;
      if (segments === undefined) {
        if (onGap?.() === false) return false;
        continue;
      }
      let cursor = run.start.counter;
      const first = Math.max(
        0,
        segments._lowerBoundBy((segment) => segment.start - cursor) - 1,
      );
      for (let index = first; index < segments.size; index += 1) {
        const segment = segments.at(index)!;
        if (segment.start >= end) break;
        if (segment.end <= run.start.counter) continue;
        if (onGap !== undefined && segment.start > cursor && onGap() === false) {
          return false;
        }
        const overlapStart = Math.max(run.start.counter, segment.start);
        const overlapEnd = Math.min(end, segment.end);
        if (overlapStart < overlapEnd) {
          if (onSegment(run.start.peer, overlapStart, overlapEnd, segment) === false) {
            return false;
          }
          cursor = overlapEnd;
        }
      }
      if (onGap !== undefined && cursor < end && onGap() === false) {
        return false;
      }
    }
    return true;
  }

  #insertMeta(segment: StyleSegment<Meta>, key: string, meta: Meta): void {
    const history = getOrCreate(segment.histories, key, () => []);
    const index = lowerBound(
      history.length,
      (middle) =>
        compareLamportPeer(
          history[middle]!.lamport,
          history[middle]!.startId.peer,
          meta.lamport,
          meta.startId.peer,
        ) < 0,
    );
    if (sameOptionalId(history[index]?.startId, meta.startId)) return;
    history.splice(index, 0, meta);
    segment.latestMetas = undefined;
  }

  #resolvedMetas(
    segment: StyleSegment<Meta> | undefined,
    version: ReadonlyMap<bigint, number> | undefined,
  ): ReadonlyMap<string, Meta> {
    if (segment === undefined) return this.#emptyMetas;
    if (version === undefined) return this.#latestMetas(segment);
    const metas = new Map<string, Meta>();
    for (const [key, history] of segment.histories) {
      const meta = latestIncluded(history, version);
      if (meta !== undefined) metas.set(key, meta);
    }
    return metas;
  }

  #latestMetas(segment: StyleSegment<Meta>): ReadonlyMap<string, Meta> {
    if (segment.latestMetas !== undefined) return segment.latestMetas;
    const metas = new Map<string, Meta>();
    for (const [key, history] of segment.histories) {
      const meta = history.at(-1);
      if (meta !== undefined) metas.set(key, meta);
    }
    segment.latestMetas = metas;
    return metas;
  }
}

function createStyleSegment<Meta>(start: number, end: number): StyleSegment<Meta> {
  return {
    start,
    end,
    histories: new Map<string, Meta[]>(),
    latestMetas: undefined,
  };
}

function splitStyleSegment<Meta>(
  segment: StyleSegment<Meta>,
  counter: number,
): StyleSegment<Meta> {
  return {
    start: counter,
    end: segment.end,
    histories: cloneHistories(segment.histories),
    latestMetas: segment.latestMetas,
  };
}

function cloneHistories<Meta>(
  histories: ReadonlyMap<string, readonly Meta[]>,
): Map<string, Meta[]> {
  return new Map([...histories].map(([key, history]) => [key, [...history]]));
}

function normalizePositiveRuns(runs: readonly SequenceIdRun[]): SequenceIdRun[] {
  return normalizeIdRuns(
    runs.some((run) => run.length <= 0) ? runs.filter((run) => run.length > 0) : runs,
  );
}

function isIncludedAtVersion<Meta extends IndexedTextStyleMeta>(
  meta: Meta,
  version: ReadonlyMap<bigint, number> | undefined,
): boolean {
  return (
    version === undefined ||
    meta.startId.counter + 1 < (version.get(meta.startId.peer) ?? 0)
  );
}

function latestIncludedIndex<Meta extends IndexedTextStyleMeta>(
  history: readonly Meta[] | undefined,
  version: ReadonlyMap<bigint, number> | undefined,
  excluded?: Meta,
): number {
  if (history === undefined) return -1;
  for (let index = history.length - 1; index >= 0; index -= 1) {
    const meta = history[index]!;
    if (meta === excluded) continue;
    if (isIncludedAtVersion(meta, version)) return index;
  }
  return -1;
}

/**
 * The winning style of a history at a version, optionally ignoring one style.
 * A style applies once its end anchor (the op after `startId`) is included.
 */
function latestIncluded<Meta extends IndexedTextStyleMeta>(
  history: readonly Meta[] | undefined,
  version: ReadonlyMap<bigint, number> | undefined,
  excluded?: Meta,
): Meta | undefined {
  const index = latestIncludedIndex(history, version, excluded);
  return index >= 0 ? history![index] : undefined;
}
