import { LoroContainer, LoroMovableList, type RuntimeValue } from "./containers";
import type {
  MovableElement,
  MovableElementId,
  MovableUndoElement,
} from "./movable-list";
import { runtimeValuesEqual } from "./movable-list";
import type { ContainerID } from "./types";
import {
  compareIdLp,
  sameIdLp,
  type IdLp,
  type MovableUndoAnchorItem,
  type MovableUndoSnapshot,
  type RecordedMovableRecord,
  type RestoreLog,
  type StepMode,
  type UndoContainerSnapshot,
  type UndoDiffBatch,
} from "./undo-diff";
import {
  resolveRemap,
  type ContainerView,
  type LoserMovableMoveTarget,
  type LoserMovableValueTarget,
  type Ownership,
  type UndoHostDoc,
} from "./undo-ownership";

export interface MovableApplyHost {
  _applyMovableRestore(
    list: LoroMovableList,
    index: number,
    value: unknown,
    isSet: boolean,
    snapshot?: UndoContainerSnapshot,
    containerRemap?: Map<ContainerID, LoroContainer>,
    diffEntries?: ReadonlyMap<ContainerID, unknown>,
    populatedChildren?: Set<ContainerID>,
    newCopies?: [ContainerID, ContainerID][],
    recreatedMovableLists?: {
      readonly orig: LoroMovableList;
      readonly attached: LoroMovableList;
    }[],
  ): IdLp | undefined;
  _applyMovableMove(list: LoroMovableList, from: number, to: number): IdLp | undefined;
  _applyMovableDelete(list: LoroMovableList, index: number): void;
}

function elemKey(id: MovableElementId): string {
  return `${id.lamport}@${id.peer}`;
}

function sameElemId(a: MovableElementId, b: MovableElementId): boolean {
  return a.peer === b.peer && a.lamport === b.lamport;
}

function targetKey(cid: ContainerID, id: MovableElementId): string {
  return `${cid}\0${id.lamport}@${id.peer}`;
}

/**
 * Lazy per-manager map of recreated movable-list elements (`original -> copy`),
 * with a transaction journal rolled back if a step fails (`undo/movable_list.rs`).
 */
export class ElementRemap {
  readonly #ids = new Map<ContainerID, Map<string, MovableElementId>>();
  #journal: { cid: ContainerID; oldKey: string; prev: MovableElementId | undefined }[] =
    [];

  get isEmpty(): boolean {
    return this.#ids.size === 0;
  }

  clear(): void {
    this.#ids.clear();
    this.#journal = [];
  }

  endStep(ok: boolean): boolean {
    if (ok) {
      const added = this.#journal.length > 0;
      this.#journal = [];
      return added;
    }
    for (let i = this.#journal.length - 1; i >= 0; i -= 1) {
      const { cid, oldKey, prev } = this.#journal[i]!;
      const table = this.#ids.get(cid);
      if (table === undefined) continue;
      if (prev !== undefined) {
        table.set(oldKey, prev);
      } else {
        table.delete(oldKey);
        if (table.size === 0) this.#ids.delete(cid);
      }
    }
    this.#journal = [];
    return false;
  }

  insert(listCid: ContainerID, oldId: MovableElementId, newId: MovableElementId): void {
    if (sameElemId(oldId, newId)) return;
    let table = this.#ids.get(listCid);
    if (table === undefined) {
      table = new Map();
      this.#ids.set(listCid, table);
    }
    const oldKey = elemKey(oldId);
    const prev = table.get(oldKey);
    table.set(oldKey, newId);
    this.#journal.push({ cid: listCid, oldKey, prev });
  }

  /**
   * Resolves `id` in `listCid` lazily: follows `original -> copy` ONLY while
   * the copy is strictly newer than the step AND the original is NOT currently
   * visible in the list (prevents aliasing a revived original with its copy,
   * loro-dev/loro#1234).
   */
  resolve(
    doc: UndoHostDoc,
    ownership: Ownership,
    listCid: ContainerID,
    containers: ReadonlyMap<ContainerID, ContainerID>,
    id: MovableElementId,
  ): MovableElementId {
    if (this.#ids.size === 0) return id;
    let curCid = listCid;
    let curId = id;
    const seenCid = new Set<ContainerID>();
    while (!seenCid.has(curCid)) {
      seenCid.add(curCid);
      const table = this.#ids.get(curCid);
      if (table !== undefined) {
        const listContainer = !doc._isContainerDeletedUncached(curCid)
          ? doc.getContainerById(curCid)
          : undefined;
        const list = listContainer instanceof LoroMovableList ? listContainer : undefined;
        const seenElem = new Set<string>();
        while (true) {
          const k = elemKey(curId);
          if (seenElem.has(k)) break;
          seenElem.add(k);
          const next = table.get(k);
          if (next === undefined) break;
          if (!ownership.step.isBefore({ peer: next.peer, lamport: next.lamport })) {
            return curId;
          }
          if (list !== undefined) {
            const elem = list._state.element(curId.peer, curId.lamport);
            if (elem !== undefined && list._state.isVisible(elem)) {
              return curId;
            }
          }
          curId = next;
        }
      }
      const nextCid = containers.get(curCid);
      if (nextCid === undefined) return curId;
      curCid = nextCid;
    }
    return curId;
  }

  expireThrough(lamport: number): void {
    for (const [cid, table] of [...this.#ids]) {
      for (const [k, copy] of [...table]) {
        if (copy.lamport <= lamport) table.delete(k);
      }
      if (table.size === 0) this.#ids.delete(cid);
    }
    this.#journal = [];
  }

  estimatedBytes(): number {
    let total = 32 + this.#journal.length * 48;
    for (const table of this.#ids.values()) {
      total += 32 + table.size * 64;
    }
    return total;
  }
}

interface SnapshotElement {
  readonly id: MovableElementId;
  readonly position: IdLp;
  readonly valueWriter: IdLp;
  readonly value: unknown;
  readonly snapshot?: UndoContainerSnapshot;
}

export class MovableListInverse {
  constructor(
    readonly cid: ContainerID,
    readonly before: readonly SnapshotElement[],
    readonly after: readonly SnapshotElement[],
    readonly targets: ReadonlySet<string> | undefined,
    readonly beforeAlive: boolean,
    readonly afterAlive: boolean,
    readonly recordedNeighbors?: ReadonlyMap<
      string,
      {
        readonly left?: MovableElementId | undefined;
        readonly right?: MovableElementId | undefined;
      }
    >,
  ) {}

  static fromSnapshots(
    cid: ContainerID,
    before: readonly MovableUndoElement[],
    after: readonly MovableUndoElement[],
    beforeAlive = true,
    afterAlive = true,
  ): MovableListInverse {
    const mapElem = (e: MovableUndoElement): SnapshotElement => ({
      id: e.id,
      position: e.position,
      valueWriter: e.valueWriter,
      value: e.value,
    });
    return new MovableListInverse(
      cid,
      before.map(mapElem),
      after.map(mapElem),
      undefined,
      beforeAlive,
      afterAlive,
    );
  }

  static fromRecorded(record: RecordedMovableRecord): MovableListInverse {
    const op = record.op;
    const targets = new Set<string>([elemKey(op.elementId)]);
    const neighbors = new Map<
      string,
      {
        readonly left?: MovableElementId | undefined;
        readonly right?: MovableElementId | undefined;
      }
    >();
    switch (op.kind) {
      case "insert": {
        return new MovableListInverse(
          record.cid,
          [],
          [
            {
              id: op.elementId,
              position: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              valueWriter: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              value: op.value,
            },
          ],
          targets,
          true,
          true,
        );
      }
      case "delete": {
        neighbors.set(elemKey(op.elementId), {
          left: op.leftNeighbor,
          right: op.rightNeighbor,
        });
        return new MovableListInverse(
          record.cid,
          [
            {
              id: op.elementId,
              position: op.prevPos,
              valueWriter: op.prevValueWriter,
              value: op.value,
              ...(op.snapshot !== undefined ? { snapshot: op.snapshot } : {}),
            },
          ],
          [],
          targets,
          true,
          true,
          neighbors,
        );
      }
      case "move": {
        neighbors.set(elemKey(op.elementId), {
          left: op.leftNeighbor,
          right: op.rightNeighbor,
        });
        return new MovableListInverse(
          record.cid,
          [
            {
              id: op.elementId,
              position: op.prevPos,
              valueWriter: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              value: op.value,
            },
          ],
          [
            {
              id: op.elementId,
              position: op.newPos,
              valueWriter: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              value: op.value,
            },
          ],
          targets,
          true,
          true,
          neighbors,
        );
      }
      case "set": {
        return new MovableListInverse(
          record.cid,
          [
            {
              id: op.elementId,
              position: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              valueWriter: op.prevValueWriter,
              value: op.prevValue,
              ...(op.snapshot !== undefined ? { snapshot: op.snapshot } : {}),
            },
          ],
          [
            {
              id: op.elementId,
              position: { peer: op.elementId.peer, lamport: op.elementId.lamport },
              valueWriter: op.newValueWriter,
              value: undefined,
            },
          ],
          targets,
          true,
          true,
        );
      }
    }
  }

  static fromUndoSnapshot(
    cid: ContainerID,
    before: MovableUndoSnapshot,
    after: MovableUndoSnapshot,
  ): MovableListInverse {
    const mapItem = (item: MovableUndoAnchorItem): SnapshotElement => ({
      id: { peer: item.peer, lamport: item.lamport },
      position: item.position,
      valueWriter: item.valueWriter,
      value: item.value,
    });
    return new MovableListInverse(
      cid,
      before.elements.map(mapItem),
      after.elements.map(mapItem),
      undefined,
      before.alive,
      after.alive,
    );
  }

  #isTarget(id: MovableElementId): boolean {
    return this.targets === undefined || this.targets.has(elemKey(id));
  }

  /** Registers targets eligible for Rule 3 losing concurrent `Set` / `Move` ops. */
  wantLosingListOps(
    doc: UndoHostDoc,
    view: ContainerView,
    elementRemap: ElementRemap,
    ownership: Ownership,
    valueTargets: Map<string, LoserMovableValueTarget>,
    moveTargets: Map<string, LoserMovableMoveTarget>,
  ): void {
    const targetCid = resolveRemap(view.map, this.cid);
    const container = doc.getContainerById(targetCid);
    if (!(container instanceof LoroMovableList)) return;
    if (doc._isContainerDeletedUncached(targetCid)) return;

    const afterMap = new Map(this.after.map((e) => [elemKey(e.id), e]));
    for (const old of this.before) {
      if (!this.#isTarget(old.id)) continue;
      const prev = afterMap.get(elemKey(old.id));
      const resolvedId = elementRemap.resolve(doc, ownership, this.cid, view.map, old.id);
      const liveElem = container._state.element(resolvedId.peer, resolvedId.lamport);
      const isVisible = liveElem !== undefined && container._state.isVisible(liveElem);

      if (prev === undefined) {
        if (!isVisible) {
          valueTargets.set(targetKey(this.cid, old.id), {
            cid: this.cid,
            elementId: old.id,
            depsWriter: old.valueWriter,
            bestLoser: undefined,
          });
        }
        continue;
      }
      if (!isVisible) continue;

      if (!sameIdLp(prev.valueWriter, old.valueWriter)) {
        const valWinner: IdLp = liveElem.valueWriter;
        if (ownership.ownsValue(valWinner)) {
          // A peer's concurrent set names the original element, also when this
          // step writes a copy that an earlier undo made of it.
          valueTargets.set(targetKey(this.cid, old.id), {
            cid: this.cid,
            elementId: old.id,
            winner: valWinner,
            depsWriter: old.valueWriter,
            bestLoser: undefined,
          });
        }
      }
      if (!sameIdLp(prev.position, old.position)) {
        const posWinner: IdLp = container._state.positionWriterOf(liveElem);
        if (ownership.ownsPosition(posWinner)) {
          for (const [cid, elementId] of [
            [this.cid, old.id],
            [targetCid, resolvedId],
          ] as const) {
            moveTargets.set(targetKey(cid, elementId), {
              cid,
              elementId,
              winner: posWinner,
              depsWriter: old.position,
              bestLoser: undefined,
            });
          }
        }
      }
    }
  }
}

export function coverMovableRemaps(
  doc: UndoHostDoc,
  view: ContainerView,
  inverses: readonly MovableListInverse[],
): void {
  if (view.followsNothing()) return;
  for (const inv of inverses) {
    view.cover(doc, inv.cid);
    for (const e of inv.before) {
      if (e.value instanceof LoroContainer) view.cover(doc, e.value.id);
    }
    for (const e of inv.after) {
      if (e.value instanceof LoroContainer) view.cover(doc, e.value.id);
    }
  }
}

type PlannedOp =
  | { readonly kind: "delete"; readonly id: MovableElementId }
  | {
      readonly kind: "insert";
      readonly origId: MovableElementId;
      readonly value: unknown;
      readonly left?: MovableElementId;
      readonly right?: MovableElementId;
      readonly restoredValueFrom?: IdLp;
      readonly restoredPosFrom?: IdLp;
      readonly snapshot?: UndoContainerSnapshot;
    }
  | {
      readonly kind: "move";
      readonly id: MovableElementId;
      readonly left?: MovableElementId;
      readonly right?: MovableElementId;
      readonly restoredPosFrom?: IdLp;
      readonly losingPosId?: { readonly peer: bigint; readonly counter: number };
    }
  | {
      readonly kind: "set";
      readonly id: MovableElementId;
      readonly value: unknown;
      readonly restoredValueFrom?: IdLp;
      readonly snapshot?: UndoContainerSnapshot;
    };

export class MovableListPlan {
  constructor(
    readonly sourceCid: ContainerID,
    readonly targetCid: ContainerID,
    readonly ops: readonly PlannedOp[],
    readonly ownership: Ownership,
    readonly containerMap: ReadonlyMap<ContainerID, ContainerID>,
  ) {}

  writesNothing(): boolean {
    return this.ops.length === 0;
  }

  apply(
    doc: UndoHostDoc & MovableApplyHost,
    elementRemap: ElementRemap,
    containerRemap: Map<ContainerID, LoroContainer>,
    restoreLog: RestoreLog,
    diffEntries?: ReadonlyMap<ContainerID, unknown>,
    populatedChildren?: Set<ContainerID>,
    newCopies?: [ContainerID, ContainerID][],
    recreatedMovableLists?: {
      readonly orig: LoroMovableList;
      readonly attached: LoroMovableList;
    }[],
  ): void {
    if (this.ops.length === 0) return;
    const container = doc.getContainerById(this.targetCid);
    if (!(container instanceof LoroMovableList)) return;
    if (doc._containerPresence(this.targetCid) === "gone") return;

    const createdInPlan = new Map<string, MovableElementId>();
    const liveElement = (id: MovableElementId): MovableElement | undefined => {
      const localCreated = createdInPlan.get(elemKey(id));
      if (localCreated !== undefined) {
        const elem = container._state.element(localCreated.peer, localCreated.lamport);
        if (elem !== undefined && container._state.isVisible(elem)) return elem;
      }
      const resolved = elementRemap.resolve(
        doc,
        this.ownership,
        this.sourceCid,
        this.containerMap,
        id,
      );
      const elem = container._state.element(resolved.peer, resolved.lamport);
      return elem !== undefined && container._state.isVisible(elem) ? elem : undefined;
    };

    const liveIndex = (id: MovableElementId): number | undefined => {
      const elem = liveElement(id);
      return elem === undefined ? undefined : container._state.indexOf(elem);
    };

    for (const op of this.ops) {
      if (op.kind === "delete") {
        const idx = liveIndex(op.id);
        if (idx !== undefined) {
          doc._applyMovableDelete(container, idx);
        }
        continue;
      }

      if (op.kind === "insert") {
        let gap = 0;
        if (op.left !== undefined) {
          const leftIdx = liveIndex(op.left);
          if (leftIdx !== undefined) gap = leftIdx + 1;
          else if (op.right !== undefined) gap = liveIndex(op.right) ?? container.length;
        } else if (op.right !== undefined) {
          gap = liveIndex(op.right) ?? 0;
        }
        gap = Math.max(0, Math.min(gap, container.length));
        let value = op.value;
        if (value instanceof LoroContainer) {
          const mapped = containerRemap.get(value.id);
          if (mapped !== undefined) value = mapped;
        }
        const written = doc._applyMovableRestore(
          container,
          gap,
          value,
          false,
          op.snapshot,
          containerRemap,
          diffEntries,
          populatedChildren,
          newCopies,
          recreatedMovableLists,
        );
        const created = container._state.elementAt(gap);
        if (created !== undefined) {
          const newId = { peer: created.peer, lamport: created.lamport };
          createdInPlan.set(elemKey(op.origId), newId);
          const resolvedOrig = elementRemap.resolve(
            doc,
            this.ownership,
            this.sourceCid,
            this.containerMap,
            op.origId,
          );
          elementRemap.insert(this.sourceCid, resolvedOrig, newId);
        }
        if (written !== undefined) {
          if (op.restoredValueFrom !== undefined || op.restoredPosFrom !== undefined) {
            restoreLog.entries.push({
              written,
              ...(op.restoredValueFrom !== undefined
                ? { valueRestoredFrom: op.restoredValueFrom }
                : {}),
              ...(op.restoredPosFrom !== undefined
                ? { posRestoredFrom: op.restoredPosFrom }
                : {}),
              targetKind: "movable-value",
              cid: this.targetCid,
              elemId: op.origId,
            });
          }
        }
        continue;
      }

      if (op.kind === "move") {
        const from = liveIndex(op.id);
        if (from === undefined) continue;
        let left = op.left;
        let right = op.right;
        if (op.losingPosId !== undefined) {
          const neighbors = container._state.liveNeighborsAtPosition(op.losingPosId);
          if (neighbors !== undefined) {
            left = neighbors.left;
            right = neighbors.right;
          }
        }
        let gap = 0;
        if (left !== undefined) {
          const leftIdx = liveIndex(left);
          if (leftIdx !== undefined) gap = leftIdx + 1;
          else if (right !== undefined) gap = liveIndex(right) ?? container.length;
        } else if (right !== undefined) {
          gap = liveIndex(right) ?? 0;
        }
        const to = Math.max(
          0,
          Math.min(gap - (from < gap ? 1 : 0), container.length - 1),
        );
        if (to === from && op.losingPosId === undefined) continue;
        if (to === from) continue;
        const written = doc._applyMovableMove(container, from, to);
        if (written !== undefined && op.restoredPosFrom !== undefined) {
          restoreLog.entries.push({
            written,
            posRestoredFrom: op.restoredPosFrom,
            targetKind: "movable-pos",
            cid: this.targetCid,
            elemId: op.id,
          });
        }
        continue;
      }

      if (op.kind === "set") {
        const elem = liveElement(op.id);
        if (elem === undefined) continue;
        const idx = container._state.indexOf(elem);
        if (idx === undefined) continue;
        let value = op.value;
        if (value instanceof LoroContainer) {
          const mapped = containerRemap.get(value.id);
          if (mapped !== undefined) value = mapped;
        }
        const written = doc._applyMovableRestore(
          container,
          idx,
          value,
          true,
          op.snapshot,
          containerRemap,
          diffEntries,
          populatedChildren,
          newCopies,
          recreatedMovableLists,
        );
        if (written !== undefined && op.restoredValueFrom !== undefined) {
          restoreLog.entries.push({
            written,
            valueRestoredFrom: op.restoredValueFrom,
            targetKind: "movable-value",
            cid: this.targetCid,
            elemId: op.id,
          });
        }
      }
    }
  }
}

type LosingMove = LoserMovableMoveTarget["bestLoser"];

function latestMove(a: LosingMove, b: LosingMove): LosingMove {
  if (a === undefined || b === undefined) return a ?? b;
  return compareIdLp(a.writer, b.writer) >= 0 ? a : b;
}

export function prepareMovableLists(
  doc: UndoHostDoc,
  diff: UndoDiffBatch,
  inverses: readonly MovableListInverse[],
  view: ContainerView,
  elementRemap: ElementRemap,
  ownership: Ownership,
  valueTargets: ReadonlyMap<string, LoserMovableValueTarget>,
  moveTargets: ReadonlyMap<string, LoserMovableMoveTarget>,
  mode: StepMode,
): MovableListPlan[] {
  const plans: MovableListPlan[] = [];
  for (const inv of inverses) {
    const targetCid = resolveRemap(view.map, inv.cid);
    const container = doc.getContainerById(targetCid);
    if (!(container instanceof LoroMovableList)) continue;
    if (doc._containerPresence(targetCid) === "gone") continue;
    if (!inv.beforeAlive || !inv.afterAlive) continue;
    // Remove the raw list delta from `diff` so the movable-list plan is the sole writer.
    diff.delete(inv.cid);
    if (inv.cid !== targetCid) diff.delete(targetCid);

    const resolveElem = (id: MovableElementId): MovableElementId =>
      elementRemap.resolve(doc, ownership, inv.cid, view.map, id);

    const liveElem = (id: MovableElementId): MovableElement | undefined => {
      const resolved = resolveElem(id);
      const elem = container._state.element(resolved.peer, resolved.lamport);
      return elem !== undefined && container._state.isVisible(elem) ? elem : undefined;
    };

    const beforeMap = new Map(inv.before.map((e) => [elemKey(e.id), e]));
    const afterMap = new Map(inv.after.map((e) => [elemKey(e.id), e]));
    const ops: PlannedOp[] = [];

    // 1. Delete elements that were inserted in this step (in `after` but not `before`).
    // Insertion undo always removes the inserted identity even if another peer moved it.
    for (const item of inv.after) {
      if (beforeMap.has(elemKey(item.id))) continue;
      const elem = liveElem(item.id);
      if (elem === undefined) continue;
      ops.push({ kind: "delete", id: item.id });
    }

    // 2. Restore deleted elements & reposition moved elements from `before`.
    const repositioned = new Set<string>();
    for (const item of inv.before) {
      const prev = afterMap.get(elemKey(item.id));
      const elem = liveElem(item.id);
      if (prev === undefined && elem === undefined) {
        repositioned.add(elemKey(item.id));
      } else if (
        prev !== undefined &&
        elem !== undefined &&
        !sameIdLp(prev.position, item.position)
      ) {
        const posWriter = container._state.positionWriterOf(elem);
        if (ownership.ownsPosition(posWriter)) {
          repositioned.add(elemKey(item.id));
        }
      }
    }

    // Compute left/right anchor neighbors for snapshot-based inverses.
    const rightAnchors: (MovableElementId | undefined)[] = new Array(inv.before.length);
    let nextLive: MovableElementId | undefined;
    for (let i = inv.before.length - 1; i >= 0; i -= 1) {
      rightAnchors[i] = nextLive;
      const e = inv.before[i]!;
      if (!repositioned.has(elemKey(e.id)) && liveElem(e.id) !== undefined) {
        nextLive = e.id;
      }
    }

    let leftLive: MovableElementId | undefined;
    for (let i = 0; i < inv.before.length; i += 1) {
      const e = inv.before[i]!;
      const k = elemKey(e.id);
      const prev = afterMap.get(k);
      const recordedNb = inv.recordedNeighbors?.get(k);
      const left = recordedNb?.left ?? leftLive;
      const right = recordedNb?.right ?? rightAnchors[i];

      if (repositioned.has(k)) {
        if (prev === undefined) {
          const losingVal =
            mode === "full"
              ? valueTargets.get(targetKey(inv.cid, e.id))?.bestLoser
              : undefined;
          if (losingVal !== undefined) {
            const child =
              losingVal.childId !== undefined
                ? doc.getContainerById(losingVal.childId)
                : undefined;
            const snap =
              child instanceof LoroContainer
                ? doc._captureContainerSnapshot(child)
                : undefined;
            ops.push({
              kind: "insert",
              origId: e.id,
              value: child ?? losingVal.value,
              ...(left !== undefined ? { left } : {}),
              ...(right !== undefined ? { right } : {}),
              restoredValueFrom: losingVal.writer,
              restoredPosFrom: e.position,
              ...(snap !== undefined ? { snapshot: snap } : {}),
            });
          } else {
            ops.push({
              kind: "insert",
              origId: e.id,
              value: e.value,
              ...(left !== undefined ? { left } : {}),
              ...(right !== undefined ? { right } : {}),
              restoredValueFrom: e.valueWriter,
              restoredPosFrom: e.position,
              ...(e.snapshot !== undefined ? { snapshot: e.snapshot } : {}),
            });
          }
        } else {
          const resolvedId = resolveElem(e.id);
          const losingMove =
            mode === "full"
              ? latestMove(
                  moveTargets.get(targetKey(inv.cid, e.id))?.bestLoser,
                  moveTargets.get(targetKey(targetCid, resolvedId))?.bestLoser,
                )
              : undefined;
          const losingNeighbors =
            losingMove !== undefined
              ? container._state.liveNeighborsAtPosition(losingMove.posId)
              : undefined;
          if (losingMove !== undefined && losingNeighbors !== undefined) {
            ops.push({
              kind: "move",
              id: e.id,
              ...(losingNeighbors.left !== undefined
                ? { left: losingNeighbors.left }
                : {}),
              ...(losingNeighbors.right !== undefined
                ? { right: losingNeighbors.right }
                : {}),
              restoredPosFrom: losingMove.writer,
              losingPosId: losingMove.posId,
            });
          } else {
            ops.push({
              kind: "move",
              id: e.id,
              ...(left !== undefined ? { left } : {}),
              ...(right !== undefined ? { right } : {}),
              restoredPosFrom: e.position,
            });
          }
        }
      }

      // 3. Value restoration (Rule 1 + Rule 3).
      if (prev !== undefined && !sameIdLp(prev.valueWriter, e.valueWriter)) {
        const elem = liveElem(e.id);
        if (elem !== undefined) {
          const valWriter = elem.valueWriter;
          if (ownership.ownsValue(valWriter)) {
            const losingVal =
              mode === "full"
                ? valueTargets.get(targetKey(inv.cid, e.id))?.bestLoser
                : undefined;
            if (losingVal !== undefined) {
              const child =
                losingVal.childId !== undefined
                  ? doc.getContainerById(losingVal.childId)
                  : undefined;
              const snap =
                child instanceof LoroContainer
                  ? doc._captureContainerSnapshot(child)
                  : undefined;
              ops.push({
                kind: "set",
                id: e.id,
                value: child ?? losingVal.value,
                restoredValueFrom: losingVal.writer,
                ...(snap !== undefined ? { snapshot: snap } : {}),
              });
            } else {
              ops.push({
                kind: "set",
                id: e.id,
                value: e.value,
                restoredValueFrom: e.valueWriter,
                ...(e.snapshot !== undefined ? { snapshot: e.snapshot } : {}),
              });
            }
          }
        }
      }

      if (repositioned.has(k) || liveElem(e.id) !== undefined) leftLive = e.id;
    }

    plans.push(new MovableListPlan(inv.cid, targetCid, ops, ownership, view.map));
  }
  return plans;
}

export function hasMissingMovableAnchor(
  doc: UndoHostDoc,
  inverses: readonly MovableListInverse[],
  view: ContainerView,
  elementRemap: ElementRemap,
  ownership: Ownership,
): boolean {
  for (const inv of inverses) {
    if (inv.recordedNeighbors === undefined || inv.recordedNeighbors.size === 0) continue;
    const targetCid = resolveRemap(view.map, inv.cid);
    const container = doc.getContainerById(targetCid);
    if (!(container instanceof LoroMovableList)) continue;
    if (doc._containerPresence(targetCid) === "gone") continue;
    for (const nb of inv.recordedNeighbors.values()) {
      for (const anchor of [nb.left, nb.right]) {
        if (anchor === undefined) continue;
        const resolved = elementRemap.resolve(doc, ownership, inv.cid, view.map, anchor);
        const elem = container._state.element(resolved.peer, resolved.lamport);
        if (elem === undefined || !container._state.isVisible(elem)) return true;
      }
    }
  }
  return false;
}

/**
 * Records element aliases when a nested MovableList child container is
 * recreated. Returns false, and records nothing, if the copy does not have the
 * values of `sourceElements`.
 */
export function recordRecreatedListAliases(
  elementRemap: ElementRemap,
  sourceCid: ContainerID,
  sourceElements: readonly MovableUndoElement[],
  targetList: LoroMovableList,
  containers: ReadonlyMap<ContainerID, LoroContainer>,
): boolean {
  const current = targetList._state.visibleElements();
  if (
    sourceElements.length !== current.length ||
    !sourceElements.every((e, i) => {
      let value: RuntimeValue = e.value;
      while (value instanceof LoroContainer && containers.has(value.id)) {
        value = containers.get(value.id)!;
      }
      return runtimeValuesEqual(value, current[i]!.value);
    })
  ) {
    return false;
  }
  sourceElements.forEach((e, i) => {
    const target = current[i]!;
    if (!sameElemId(e.id, target)) {
      elementRemap.insert(sourceCid, e.id, {
        peer: target.peer,
        lamport: target.lamport,
      });
    }
  });
  return true;
}
