import { getOrCreate, normalizeIdRuns } from "./internal";
import { OrderedIndex } from "./ordered-index";
import type { SequenceId, SequenceIdRun } from "./sequence-index";

interface DeletionMapping {
  readonly targetPeer: bigint;
  readonly targetStart: number;
  readonly deletePeer: bigint;
  readonly deleteStart: number;
  readonly length: number;
  readonly direction: 1 | -1;
}

interface TargetSegment {
  start: number;
  end: number;
  readonly mappings: DeletionMapping[];
}

interface OperationRun extends DeletionMapping {
  readonly serial: number;
}

export class SequenceDeletionIndex {
  readonly #targetsByPeer = new Map<bigint, OrderedIndex<TargetSegment>>();
  readonly #operationsByPeer = new Map<bigint, OrderedIndex<OperationRun>>();
  #serial = 0;

  add(
    targetStart: SequenceId,
    length: number,
    deleteStart: SequenceId,
    direction: 1 | -1,
  ): void {
    if (length <= 0) return;
    const mapping: DeletionMapping = {
      targetPeer: targetStart.peer,
      targetStart: targetStart.counter,
      deletePeer: deleteStart.peer,
      deleteStart: deleteStart.counter,
      length,
      direction,
    };
    upsertSegmentRange(
      this.#targets(targetStart.peer),
      targetStart.counter,
      targetStart.counter + length,
      (start, end) => ({ start, end, mappings: [] }),
      splitTargetSegment,
      (segment) => {
        addMapping(segment.mappings, mapping);
      },
    );
    this.#operations(deleteStart.peer).add({ ...mapping, serial: this.#serial++ });
  }

  deletionIdsAt(target: SequenceId): SequenceId[] {
    const segment = this.#targetSegmentAt(target);
    return segment === undefined
      ? []
      : segment.mappings.map((mapping) => deletionIdAt(mapping, target.counter));
  }

  someDeletion(target: SequenceId, predicate: (id: SequenceId) => boolean): boolean {
    const segment = this.#targetSegmentAt(target);
    return (
      segment?.mappings.some((mapping) =>
        predicate(deletionIdAt(mapping, target.counter)),
      ) ?? false
    );
  }

  everyDeletion(target: SequenceId, predicate: (id: SequenceId) => boolean): boolean {
    const segment = this.#targetSegmentAt(target);
    return (
      segment?.mappings.every((mapping) =>
        predicate(deletionIdAt(mapping, target.counter)),
      ) ?? true
    );
  }

  targetRunsDeletedBy(peer: bigint, start: number, end: number): SequenceIdRun[] {
    if (start >= end) return [];
    const operations = this.#operationsByPeer.get(peer);
    if (operations === undefined) return [];
    const selected: SequenceIdRun[] = [];
    const first = Math.max(
      0,
      operations._lowerBoundBy((operation) => operation.deleteStart - start) - 1,
    );
    for (let index = first; index < operations.size; index += 1) {
      const operation = operations.at(index)!;
      if (operation.deleteStart >= end) break;
      const overlapStart = Math.max(start, operation.deleteStart);
      const overlapEnd = Math.min(end, operation.deleteStart + operation.length);
      if (overlapStart >= overlapEnd) continue;
      const targetCounter =
        operation.direction === 1
          ? operation.targetStart + overlapStart - operation.deleteStart
          : operation.targetStart +
            operation.length -
            (overlapEnd - operation.deleteStart);
      selected.push({
        start: { peer: operation.targetPeer, counter: targetCounter },
        length: overlapEnd - overlapStart,
      });
    }
    return normalizeIdRuns(selected);
  }

  hasDeletionAt(
    runs: readonly SequenceIdRun[],
    version: { get(peer: bigint): number | undefined },
  ): boolean {
    for (const run of runs) {
      const targets = this.#targetsByPeer.get(run.start.peer);
      if (targets === undefined) continue;
      const start = run.start.counter;
      const end = start + run.length;
      let index = Math.max(
        0,
        targets._lowerBoundBy((segment) => segment.start - (start + 1)) - 1,
      );
      for (; index < targets.size; index += 1) {
        const segment = targets.at(index)!;
        if (segment.start >= end) break;
        const overlapStart = Math.max(start, segment.start);
        const overlapEnd = Math.min(end, segment.end);
        if (overlapStart >= overlapEnd) continue;
        for (const mapping of segment.mappings) {
          const minimumCounter =
            mapping.direction === 1
              ? deleteCounterAt(mapping, overlapStart)
              : deleteCounterAt(mapping, overlapEnd - 1);
          if (minimumCounter < (version.get(mapping.deletePeer) ?? 0)) return true;
        }
      }
    }
    return false;
  }

  reset(): void {
    this.#targetsByPeer.clear();
    this.#operationsByPeer.clear();
    this.#serial = 0;
  }

  #targets(peer: bigint): OrderedIndex<TargetSegment> {
    return getOrCreate(
      this.#targetsByPeer,
      peer,
      () => new OrderedIndex((left, right) => left.start - right.start),
    );
  }

  #operations(peer: bigint): OrderedIndex<OperationRun> {
    return getOrCreate(
      this.#operationsByPeer,
      peer,
      () =>
        new OrderedIndex(
          (left, right) =>
            left.deleteStart - right.deleteStart || left.serial - right.serial,
        ),
    );
  }

  #targetSegmentAt(target: SequenceId): TargetSegment | undefined {
    const targets = this.#targetsByPeer.get(target.peer);
    if (targets === undefined) return undefined;
    const index =
      targets._lowerBoundBy((segment) => segment.start - (target.counter + 1)) - 1;
    const segment = targets.at(index);
    return segment !== undefined && target.counter < segment.end ? segment : undefined;
  }
}

export function ensureSegmentBoundary<T extends { start: number; end: number }>(
  segments: OrderedIndex<T>,
  counter: number,
  split: (segment: T, counter: number) => T,
): void {
  const index = segments._lowerBoundBy((segment) => segment.start - counter);
  if (segments.at(index)?.start === counter) return;
  const previous = segments.at(index - 1);
  if (previous === undefined || counter >= previous.end) return;
  segments.delete(previous);
  const right = split(previous, counter);
  previous.end = counter;
  segments.add(previous);
  segments.add(right);
}

export function upsertSegmentRange<T extends { start: number; end: number }>(
  segments: OrderedIndex<T>,
  start: number,
  end: number,
  create: (start: number, end: number) => T,
  split: (segment: T, counter: number) => T,
  apply: (segment: T) => void,
): void {
  ensureSegmentBoundary(segments, start, split);
  ensureSegmentBoundary(segments, end, split);
  const existing: T[] = [];
  segments.forEachFrom(create(start, start), (segment) => {
    if (segment.start >= end) return false;
    existing.push(segment);
  });
  let cursor = start;
  for (const segment of existing) {
    if (cursor < segment.start) {
      const gap = create(cursor, segment.start);
      apply(gap);
      segments.add(gap);
    }
    apply(segment);
    cursor = segment.end;
  }
  if (cursor < end) {
    const gap = create(cursor, end);
    apply(gap);
    segments.add(gap);
  }
}

export function appendIdRun(
  output: { start: SequenceId; length: number }[],
  peer: bigint,
  counter: number,
  length: number,
): void {
  if (length <= 0) return;
  const previous = output[output.length - 1];
  if (
    previous !== undefined &&
    previous.start.peer === peer &&
    previous.start.counter + previous.length === counter
  ) {
    previous.length += length;
  } else {
    output.push({ start: { peer, counter }, length });
  }
}

function splitTargetSegment(segment: TargetSegment, counter: number): TargetSegment {
  return {
    start: counter,
    end: segment.end,
    mappings: [...segment.mappings],
  };
}

function addMapping(mappings: DeletionMapping[], mapping: DeletionMapping): void {
  if (
    mappings.some(
      (current) =>
        current.deletePeer === mapping.deletePeer &&
        current.deleteStart === mapping.deleteStart &&
        current.targetPeer === mapping.targetPeer &&
        current.targetStart === mapping.targetStart,
    )
  ) {
    return;
  }
  mappings.push(mapping);
}

function deletionIdAt(mapping: DeletionMapping, targetCounter: number): SequenceId {
  return {
    peer: mapping.deletePeer,
    counter: deleteCounterAt(mapping, targetCounter),
  };
}

function deleteCounterAt(mapping: DeletionMapping, targetCounter: number): number {
  const offset = targetCounter - mapping.targetStart;
  return (
    mapping.deleteStart + (mapping.direction === 1 ? offset : mapping.length - 1 - offset)
  );
}
