import { bytesToHex } from "../codec/bytes";
import type { Id as CodecId } from "../codec/types";
import {
  LoroContainer,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
  type TextStyle,
} from "./containers";
import { formatTreeId, parseContainerId } from "./ids";
import { deepValuesEqual } from "./internal";
import { isMergeableContainerId } from "./mergeable";
import type { ContainerID, CounterSpan, PeerID, TreeID } from "./types";
import {
  compareIdLp,
  idLpKey,
  sameIdLp,
  StepOps,
  type IdLp,
  type RelinquishedStyleEntry,
  type RestoreLog,
  type StepMode,
  type TreePlacement,
  type UndoDiffBatch,
  type UndoMapEntry,
  type UndoPresence,
  type UndoTreeDiffItem,
} from "./undo-diff";
import type {
  ElementRemap,
  MovableListInverse,
  MovableListPlan,
} from "./movable-list-undo";
import type { MarkedText, StyleWrites } from "./undo-text-styles";
import { prepareMovableLists, coverMovableRemaps } from "./movable-list-undo";
import { restyleTextDiffs } from "./undo-text-styles";

/** Minimal host interface satisfied by `LoroDoc` (breaks circular runtime imports). */
export interface UndoHostDoc {
  getContainerById(id: ContainerID): LoroContainer | undefined;
  _isContainerDeletedUncached(cid: ContainerID): boolean;
  _containerPresence(cid: ContainerID): UndoPresence;
  _containerParentCid(cid: ContainerID): ContainerID | undefined;
  _forEachOtherPeerOpAfterDeps(
    deps: readonly CodecId[],
    peer: bigint,
    maxLamport: number,
    visit: (op: UndoHistoryOp) => void,
  ): void;
  _treePlacementAt(tree: LoroTree, nodeId: TreeID): TreePlacement | undefined;
  _treeStyleExpand(key: string): "before" | "after" | "both" | "none" | undefined;
  _styleExpand(key: string): "before" | "after" | "both" | "none";
  _isContainerUnknown(cid: ContainerID): boolean;
  _lamportOf(peer: PeerID, counter: number): number;
}

export type UndoHistoryOp =
  | {
      readonly kind: "map-set";
      readonly cid: ContainerID;
      readonly key: string;
      readonly writer: IdLp;
      readonly value: unknown;
      readonly deleted: boolean;
      readonly childId?: ContainerID;
    }
  | {
      readonly kind: "movable-set";
      readonly cid: ContainerID;
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly writer: IdLp;
      readonly value: unknown;
      readonly childId?: ContainerID;
    }
  | {
      readonly kind: "movable-move";
      readonly cid: ContainerID;
      readonly elementId: { readonly peer: bigint; readonly lamport: number };
      readonly writer: IdLp;
      readonly posId: CodecId;
    };

export function isDeadUncached(doc: UndoHostDoc, cid: ContainerID): boolean {
  return doc._isContainerDeletedUncached(cid);
}

export function resolveRemap(
  remap: ReadonlyMap<ContainerID, ContainerID>,
  id: ContainerID,
): ContainerID {
  let cur = id;
  const seen = new Set<ContainerID>();
  while (true) {
    const next = remap.get(cur);
    if (next === undefined || seen.has(next)) return cur;
    seen.add(cur);
    cur = next;
  }
}

export function resolveLiveRemap(
  doc: UndoHostDoc,
  stored: ReadonlyMap<ContainerID, ContainerID>,
  peer: bigint,
  span: CounterSpan,
  id: ContainerID,
): ContainerID {
  if (!stored.has(id)) return id;
  const view = new ContainerView(stored, peer, span);
  view.cover(doc, id);
  return resolveRemap(view.map, id);
}

/**
 * Lazy per-step view of `original -> copy` container remaps (`undo/remap.rs`).
 * Follows an entry only when the copy is newer than the step, the original is
 * currently dead (checked without the dead-container cache), and the holder
 * chain leads to the copy.
 */
export class ContainerView {
  readonly map = new Map<ContainerID, ContainerID>();

  constructor(
    readonly stored: ReadonlyMap<ContainerID, ContainerID>,
    readonly peer: bigint,
    readonly span: CounterSpan,
  ) {}

  followsNothing(): boolean {
    return this.stored.size === 0;
  }

  cover(doc: UndoHostDoc, id: ContainerID): void {
    if (!this.stored.has(id) || this.map.has(id)) return;
    const pending: ContainerID[] = [id];
    const visited = new Set<ContainerID>([id]);
    while (true) {
      const top = pending[pending.length - 1]!;
      const holder = doc._containerParentCid(top);
      if (
        holder === undefined ||
        !this.stored.has(holder) ||
        this.map.has(holder) ||
        visited.has(holder)
      ) {
        break;
      }
      visited.add(holder);
      pending.push(holder);
    }
    while (pending.length > 0) {
      let cur = pending.pop()!;
      const chainSeen = new Set<ContainerID>();
      while (true) {
        const next = this.stored.get(cur);
        if (
          next === undefined ||
          this.map.has(cur) ||
          chainSeen.has(next) ||
          !this.#follows(doc, cur, next)
        ) {
          break;
        }
        chainSeen.add(next);
        this.map.set(cur, next);
        cur = next;
      }
    }
  }

  /** `cover` for a container that the step edits. */
  coverEdited(doc: UndoHostDoc, cid: ContainerID): void {
    if (this.stored.size === 0) return;
    this.cover(doc, cid);
    // A hidden mergeable child was not copied with the map that holds it. The step
    // finds its place in the copy through that map (`_applyUndoStep`).
    const seen = new Set<ContainerID>([cid]);
    let id = cid;
    while (isMergeableContainerId(parseContainerId(id))) {
      const holder = doc._containerParentCid(id);
      if (holder === undefined || seen.has(holder)) return;
      seen.add(holder);
      this.cover(doc, holder);
      id = holder;
    }
  }

  #follows(doc: UndoHostDoc, original: ContainerID, copy: ContainerID): boolean {
    const newer = isContainerNewerThanStep(copy, this.peer, this.span);
    return (
      newer && isDeadUncached(doc, original) && this.#holderLeadsTo(doc, original, copy)
    );
  }

  #holderLeadsTo(doc: UndoHostDoc, original: ContainerID, copy: ContainerID): boolean {
    const origHolder = doc._containerParentCid(original);
    const copyHolder = doc._containerParentCid(copy);
    if (origHolder === undefined || copyHolder === undefined) return true;
    if (origHolder === copyHolder) return true;
    let holder = origHolder;
    const seen = new Set<ContainerID>();
    while (true) {
      const next = this.map.get(holder);
      if (next === undefined || seen.has(next)) return false;
      if (next === copyHolder) return true;
      seen.add(next);
      holder = next;
    }
  }

  coverDiff(doc: UndoHostDoc, diff: UndoDiffBatch): void {
    if (this.stored.size === 0) return;
    for (const [cid, d] of diff.entries) {
      this.coverEdited(doc, cid);
      if (d.type === "map") {
        for (const entry of d.updated.values()) {
          if (entry.childId !== undefined) this.cover(doc, entry.childId);
          else if (entry.value instanceof LoroContainer) this.cover(doc, entry.value.id);
        }
      } else if (d.type === "list") {
        for (const item of d.diff) {
          if (item.insert !== undefined) {
            for (const v of item.insert) {
              if (v instanceof LoroContainer) this.cover(doc, v.id);
            }
          }
        }
      } else if (d.type === "tree") {
        for (const item of d.diff) {
          this.cover(doc, treeMetaCid(item.target));
          if (
            (item.action === "create" || item.action === "move") &&
            item.parent !== undefined
          ) {
            this.cover(doc, treeMetaCid(item.parent));
          }
        }
      }
    }
  }

  rebase(
    doc: UndoHostDoc,
    inverse: UndoDiffBatch,
    later: UndoDiffBatch | undefined,
    mode: StepMode,
  ): [ContainerID, ContainerID][] {
    this.coverDiff(doc, inverse);
    const followed: [ContainerID, ContainerID][] = [];
    inverse.transformInverse((id, diff) => {
      const target = resolveRemap(this.map, id);
      if (target !== id) {
        followed.push([id, target]);
      }
      if (mode === "dry-run" && diff.type === "map") {
        return undefined;
      }
      return later?.entries.get(target);
    });
    return followed;
  }

  static ontoCopies(
    followed: readonly (readonly [ContainerID, ContainerID])[],
    inverse: UndoDiffBatch,
  ): void {
    for (const [original, copy] of followed) {
      if (inverse.entries.has(copy)) continue;
      const diff = inverse.delete(original);
      if (diff !== undefined) {
        inverse.upsert(copy, diff);
      }
    }
  }
}

export function treeMetaCid(nodeId: TreeID): ContainerID {
  return `cid:${nodeId}:Map`;
}

/** The node whose data map is `cid`. */
export function treeNodeOfMeta(cid: ContainerID): TreeID {
  return cid.slice("cid:".length, cid.lastIndexOf(":")) as TreeID;
}

function isContainerNewerThanStep(
  cid: ContainerID,
  peer: bigint,
  span: CounterSpan,
): boolean {
  if (!cid.startsWith("cid:")) return true;
  const secondColon = cid.indexOf(":", 4);
  if (secondColon < 0) return true;
  const idPart = cid.slice(4, secondColon);
  const at = idPart.indexOf("@");
  if (at < 0) {
    // Root container has no creation counter.
    return true;
  }
  const counter = Number(idPart.slice(0, at));
  const idPeer = BigInt(idPart.slice(at + 1));
  return idPeer === peer && counter > span.end - 1;
}

/**
 * Provenance map tracking which original `IdLp` an undo/redo op restored.
 * Follows restoration chains lazily for Rules 1 and 4 of `undo/ownership.rs`.
 */
export class ProvenanceCore {
  /** `idLpKey(writtenOp)` -> `restoredFromOp`. */
  readonly #restored = new Map<
    string,
    { readonly written: IdLp; readonly target: IdLp }
  >();

  get isEmpty(): boolean {
    return this.#restored.size === 0;
  }

  get size(): number {
    return this.#restored.size;
  }

  clear(): void {
    this.#restored.clear();
  }

  record(written: IdLp, target: IdLp): void {
    if (sameIdLp(written, target)) return;
    this.#restored.set(idLpKey(written), { written, target });
  }

  /**
   * Resolves the original effective op of `winner`, stopping if a node lies inside `step`.
   * - If the chain hits an op inside `step`, returns `true` (Rule 4: redo of undo's restoring op).
   * - Otherwise follows to the root writer and returns `step.isOwnPeer(root.peer)` (Rule 1).
   */
  isOwnEffectiveOp(step: StepOps, winner: IdLp): boolean {
    let cur = winner;
    const seen = new Set<string>();
    while (true) {
      if (step.contains(cur)) return true;
      const k = idLpKey(cur);
      if (seen.has(k)) return step.isOwnPeer(cur.peer);
      seen.add(k);
      const entry = this.#restored.get(k);
      if (entry === undefined) return step.isOwnPeer(cur.peer);
      cur = entry.target;
    }
  }

  /** Whether `op` is itself a recorded restore op in this provenance table. */
  hasLiveRestore(op: IdLp): boolean {
    return this.#restored.has(idLpKey(op));
  }

  /**
   * Walks `op`'s restore chain, stopping at the first write inside `step`
   * (matching Rust `ProvenanceCore::effective_op`).
   */
  effectiveOpForStep(step: StepOps, op: IdLp): IdLp {
    let cur = op;
    const seen = new Set<string>();
    while (!step.contains(cur)) {
      const k = idLpKey(cur);
      if (seen.has(k)) break;
      seen.add(k);
      const entry = this.#restored.get(k);
      if (entry === undefined) break;
      cur = entry.target;
    }
    return cur;
  }

  /** Whether `op` is a live target restored by some later op of this peer. */
  hasRestoreOf(op: IdLp): boolean {
    for (const entry of this.#restored.values()) {
      if (sameIdLp(entry.target, op)) return true;
    }
    return false;
  }

  /** Follows restoration chain to the root op. */
  effectiveOp(op: IdLp): IdLp {
    let cur = op;
    const seen = new Set<string>();
    while (true) {
      const k = idLpKey(cur);
      if (seen.has(k)) return cur;
      seen.add(k);
      const entry = this.#restored.get(k);
      if (entry === undefined) return cur;
      cur = entry.target;
    }
  }

  /**
   * Drops provenance entries whose written op lamport is strictly below `earliest`
   * AND that cannot be reached from any newer entry.
   */
  prune(earliestLamport: number): void {
    if (earliestLamport === Infinity) {
      this.#restored.clear();
      return;
    }
    if (this.#restored.size < 64) return;
    // Keep any entry written at/after earliestLamport, plus any ancestor it points to.
    const needed = new Set<string>();
    for (const [k, entry] of this.#restored) {
      if (entry.written.lamport < earliestLamport) continue;
      let curKey: string | undefined = k;
      while (curKey !== undefined && !needed.has(curKey)) {
        needed.add(curKey);
        const curEntry = this.#restored.get(curKey);
        curKey = curEntry === undefined ? undefined : idLpKey(curEntry.target);
      }
    }
    for (const k of this.#restored.keys()) {
      if (!needed.has(k)) this.#restored.delete(k);
    }
  }

  estimatedBytes(): number {
    return this.#restored.size * 64;
  }
}

export class ProvenancePair {
  readonly values = new ProvenanceCore();
  readonly positions = new ProvenanceCore();
  /** Marks relinquished as equal-value duplicates (`idLpKey(op)` -> lamport + cutoff). */
  readonly relinquished = new Map<
    string,
    { readonly lamport: number; readonly firstLamport: number }
  >();
  /** Restored text-style start anchors per container for indexed undo style queries. */
  readonly #restoredStylesByCid = new Map<
    ContainerID,
    { readonly startId: CodecId; readonly written: IdLp }[]
  >();
  /** Relinquished text-style start anchors per container for indexed undo style queries. */
  readonly #relinquishedStylesByCid = new Map<
    ContainerID,
    { readonly startId: CodecId; readonly id: IdLp; readonly firstLamport: number }[]
  >();

  clear(): void {
    this.values.clear();
    this.positions.clear();
    this.relinquished.clear();
    this.#restoredStylesByCid.clear();
    this.#relinquishedStylesByCid.clear();
  }

  recordLog(log: RestoreLog): void {
    for (const entry of log.entries) {
      if (entry.valueRestoredFrom !== undefined) {
        this.values.record(entry.written, entry.valueRestoredFrom);
        if (entry.targetKind === "text-style" && entry.styleStartId !== undefined) {
          let list = this.#restoredStylesByCid.get(entry.cid);
          if (list === undefined) {
            list = [];
            this.#restoredStylesByCid.set(entry.cid, list);
          }
          list.push({ startId: entry.styleStartId, written: entry.written });
        }
      }
      if (entry.posRestoredFrom !== undefined) {
        this.positions.record(entry.written, entry.posRestoredFrom);
      }
    }
    for (const rel of log.relinquished) {
      this.relinquished.set(idLpKey(rel.id), {
        lamport: rel.id.lamport,
        firstLamport: rel.firstLamport,
      });
      let list = this.#relinquishedStylesByCid.get(rel.cid);
      if (list === undefined) {
        list = [];
        this.#relinquishedStylesByCid.set(rel.cid, list);
      }
      list.push({
        startId: rel.styleStartId,
        id: rel.id,
        firstLamport: rel.firstLamport,
      });
    }
  }

  restoredStyleStartIds(
    cid: ContainerID,
  ): readonly { readonly startId: CodecId; readonly written: IdLp }[] {
    return this.#restoredStylesByCid.get(cid) ?? [];
  }

  relinquishedStyleStartIds(cid: ContainerID): readonly {
    readonly startId: CodecId;
    readonly id: IdLp;
    readonly firstLamport: number;
  }[] {
    return this.#relinquishedStylesByCid.get(cid) ?? [];
  }

  get size(): number {
    return this.values.size + this.positions.size + this.relinquished.size;
  }

  prune(earliestLamport: number): void {
    this.values.prune(earliestLamport);
    this.positions.prune(earliestLamport);
    if (earliestLamport === Infinity) {
      this.relinquished.clear();
      this.#restoredStylesByCid.clear();
      this.#relinquishedStylesByCid.clear();
    } else {
      if (this.relinquished.size >= 64) {
        for (const [k, entry] of this.relinquished) {
          if (entry.lamport < earliestLamport) this.relinquished.delete(k);
        }
      }
      for (const [cid, list] of this.#restoredStylesByCid) {
        if (list.length === 0) {
          this.#restoredStylesByCid.delete(cid);
          continue;
        }
        const kept = list.filter(
          (entry) =>
            entry.written.lamport >= earliestLamport ||
            this.values.hasLiveRestore(entry.written),
        );
        if (kept.length === 0) this.#restoredStylesByCid.delete(cid);
        else if (kept.length !== list.length) this.#restoredStylesByCid.set(cid, kept);
      }
      for (const [cid, list] of this.#relinquishedStylesByCid) {
        if (list.length === 0) {
          this.#relinquishedStylesByCid.delete(cid);
          continue;
        }
        const kept = list.filter((entry) => this.relinquished.has(idLpKey(entry.id)));
        if (kept.length === 0) this.#relinquishedStylesByCid.delete(cid);
        else if (kept.length !== list.length) {
          this.#relinquishedStylesByCid.set(cid, kept);
        }
      }
    }
  }

  estimatedBytes(): number {
    let styleBytes = 0;
    for (const [cid, list] of this.#restoredStylesByCid) {
      styleBytes += 32 + cid.length * 2 + list.length * 48;
    }
    for (const [cid, list] of this.#relinquishedStylesByCid) {
      styleBytes += 32 + cid.length * 2 + list.length * 48;
    }
    return (
      this.values.estimatedBytes() +
      this.positions.estimatedBytes() +
      this.relinquished.size * 40 +
      styleBytes
    );
  }
}

export type StyleStepMatch =
  | { readonly kind: "outside" }
  | { readonly kind: "in-step" }
  | { readonly kind: "restored"; readonly original: IdLp }
  | { readonly kind: "relinquished"; readonly cutoff: number };

export class Ownership {
  constructor(
    readonly step: StepOps,
    readonly provenance: ProvenancePair,
    readonly later?: UndoDiffBatch,
  ) {}

  ownsValue(winner: IdLp): boolean {
    return this.provenance.values.isOwnEffectiveOp(this.step, winner);
  }

  /** Whether the step itself, an undo, wrote `winner` to put a peer's value back. */
  gaveValueToPeer(winner: IdLp): boolean {
    const { values } = this.provenance;
    const own = values.effectiveOpForStep(this.step, winner);
    return this.step.contains(own) && !this.step.isOwnPeer(values.effectiveOp(own).peer);
  }

  ownsPosition(winner: IdLp): boolean {
    return this.provenance.positions.isOwnEffectiveOp(this.step, winner);
  }

  /**
   * Determines whether a covering style op `winner` belongs to `this.step`
   * (stopping at the first write inside `this.step`, matching Rust
   * `Ownership::effective_style_op`), was relinquished, or is outside.
   */
  effectiveStyleOp(style: TextStyle): StyleStepMatch {
    const id: IdLp = { peer: style.startId.peer, lamport: style.lamport };
    if (!this.step.isBefore(id)) {
      if (!this.step.contains(id)) return { kind: "outside" };
      if (this.provenance.values.hasLiveRestore(id)) {
        return { kind: "restored", original: id };
      }
      return { kind: "in-step" };
    }
    const source = this.provenance.values.effectiveOpForStep(this.step, id);
    if (this.step.contains(source)) {
      return { kind: "restored", original: source };
    }
    const rel = this.provenance.relinquished.get(idLpKey(source));
    if (rel !== undefined) {
      return { kind: "relinquished", cutoff: rel.firstLamport };
    }
    return { kind: "outside" };
  }
}

export interface LoserMapTarget {
  /** The container that the step's diff names, and the one it writes to. */
  readonly entryCid: ContainerID;
  readonly cid: ContainerID;
  readonly key: string;
  readonly winner: IdLp;
  readonly depsWriter: IdLp | undefined;
  /** The key is not set now, nor was it before the step. */
  readonly onlyForLoser: boolean;
  bestLoser:
    | {
        readonly writer: IdLp;
        readonly value: unknown;
        readonly deleted: boolean;
        readonly childId?: ContainerID;
      }
    | undefined;
}

export interface LoserMovableValueTarget {
  readonly cid: ContainerID;
  readonly elementId: { readonly peer: bigint; readonly lamport: number };
  readonly winner?: IdLp;
  readonly depsWriter: IdLp | undefined;
  bestLoser:
    | {
        readonly writer: IdLp;
        readonly value: unknown;
        readonly childId?: ContainerID;
      }
    | undefined;
}

export interface LoserMovableMoveTarget {
  readonly cid: ContainerID;
  readonly elementId: { readonly peer: bigint; readonly lamport: number };
  readonly winner: IdLp;
  readonly depsWriter: IdLp | undefined;
  bestLoser:
    | {
        readonly writer: IdLp;
        readonly posId: CodecId;
      }
    | undefined;
}

export interface TreeRestoreInfo {
  readonly target: TreeID;
  readonly placedBy: IdLp | undefined;
}

export interface DecideResult {
  readonly diff: UndoDiffBatch;
  readonly movablePlans: MovableListPlan[];
  readonly styleWrites: StyleWrites;
  readonly mapRestores: Map<string, IdLp>;
  readonly treeRestores: Map<ContainerID, Map<TreeID, IdLp | undefined>>;
  readonly relinquishedStyleOps: RelinquishedStyleEntry[];
  readonly isCompletelyEmpty: boolean;
}

function mapRestoreKey(cid: ContainerID, key: string): string {
  return `${cid}\0${key}`;
}

/**
 * What the original that `copy` was made from last says, or one before it. An op
 * that came after the copy does not count: `copy` never had it.
 */
function lastInOriginals(
  doc: UndoHostDoc,
  view: ContainerView,
  original: ContainerID,
  copy: ContainerID,
  read: (container: LoroContainer) => IdLp | undefined,
): IdLp | undefined {
  const chain: ContainerID[] = [];
  for (
    let id: ContainerID | undefined = original;
    id !== undefined && id !== copy && !chain.includes(id);
    id = view.map.get(id)
  ) {
    chain.push(id);
  }
  const made = parseContainerId(copy);
  const madeAt =
    made.kind === "normal"
      ? doc._lamportOf(String(made.peer) as PeerID, made.counter)
      : Infinity;
  for (const id of chain.reverse()) {
    const container = doc.getContainerById(id);
    const found = container === undefined ? undefined : read(container);
    if (found !== undefined && found.lamport < madeAt) return found;
  }
  return undefined;
}

export function keepOwnedMapKeys(
  doc: UndoHostDoc,
  diff: UndoDiffBatch,
  ownership: Ownership,
  depsWriters: ReadonlyMap<ContainerID, ReadonlyMap<string, IdLp | undefined>>,
  view: ContainerView,
  loserTargets: Map<string, LoserMapTarget>,
  mapRestores: Map<string, IdLp>,
  mode: StepMode,
): void {
  const toDelete: ContainerID[] = [];
  for (const [cid, d] of diff.entries) {
    if (d.type !== "map") continue;
    const targetCid = resolveRemap(view.map, cid);
    const container = doc.getContainerById(targetCid);
    if (container === undefined || !(container instanceof LoroMap)) {
      if (doc._containerPresence(targetCid) === "gone") {
        toDelete.push(cid);
      }
      continue;
    }
    // A map that is hidden or deleted still has its winners. The step brings it,
    // or a copy of what it holds now, back with them, and the entries here are the
    // changes this step made to it, never a full state (context/undo-tree-revive.md).
    if (mode === "dry-run" && doc._containerPresence(targetCid) === "gone") continue;
    const depsForCid = depsWriters.get(cid) ?? depsWriters.get(targetCid);
    for (const [key, entry] of [...d.updated]) {
      let winner = container._entries.get(key)?.writer;
      let onlyForLoser = false;
      if (winner === undefined) {
        // A copy leaves out the keys that were deleted: the original knows by whom.
        winner =
          cid === targetCid
            ? undefined
            : lastInOriginals(doc, view, cid, targetCid, (original) =>
                original instanceof LoroMap
                  ? original._entries.get(key)?.writer
                  : undefined,
              );
        if (winner === undefined) {
          // Never set there: nothing to revert if we are deleting it.
          if (entry.deleted) d.updated.delete(key);
          continue;
        }
        onlyForLoser = entry.deleted;
      }
      if (!ownership.ownsValue(winner)) {
        d.updated.delete(key);
        continue;
      }
      const depsWriter = entry.writer ?? depsForCid?.get(key);
      if (depsWriter !== undefined) {
        mapRestores.set(mapRestoreKey(targetCid, key), depsWriter);
      }
      const target: LoserMapTarget = {
        entryCid: cid,
        cid: targetCid,
        key,
        winner,
        depsWriter,
        onlyForLoser,
        bestLoser: undefined,
      };
      // A peer's losing write names the original, or the copy once it has that.
      for (const named of new Set([cid, targetCid])) {
        loserTargets.set(mapRestoreKey(named, key), target);
      }
    }
    if (d.updated.size === 0) {
      toDelete.push(cid);
    }
  }
  for (const cid of toDelete) diff.delete(cid);
}

export function keepOwnedTreePositions(
  doc: UndoHostDoc,
  diff: UndoDiffBatch,
  ownership: Ownership,
  treePlacementsAtDeps: ReadonlyMap<ContainerID, ReadonlyMap<TreeID, TreePlacement>>,
  view: ContainerView,
  treeRestores: Map<ContainerID, Map<TreeID, IdLp | undefined>>,
  mode: StepMode,
): void {
  const toDelete: ContainerID[] = [];
  for (const [cid, d] of diff.entries) {
    if (d.type !== "tree") continue;
    const targetCid = resolveRemap(view.map, cid);
    const container = doc.getContainerById(targetCid);
    if (container === undefined || !(container instanceof LoroTree)) {
      if (doc._containerPresence(targetCid) === "gone") {
        toDelete.push(cid);
      }
      continue;
    }
    // The nodes of a copy stand for the original's nodes that the step names.
    const nodeNow = (node: TreeID): TreeID =>
      treeNodeOfMeta(resolveRemap(view.map, treeMetaCid(node)));
    // As for maps, the winners in a tree that the step copies decide.
    if (mode === "dry-run" && doc._containerPresence(targetCid) === "gone") continue;
    const kept: UndoTreeDiffItem[] = [];
    const depsForTree =
      treePlacementsAtDeps.get(cid) ?? treePlacementsAtDeps.get(targetCid);
    let restoreMap = treeRestores.get(targetCid);
    // The items apply in order, so each is judged against the tree that the kept
    // ones before it leave: undoing "create a node, then delete it" revives the
    // node and has to delete it again.
    interface Placed {
      readonly deleted: boolean;
      readonly parent: TreeID | undefined;
      readonly position: string;
    }
    const placed = new Map<TreeID, Placed>();
    const placementNow = (node: TreeID): Placed | undefined => {
      const known = placed.get(node);
      if (known !== undefined) return known;
      let record = container._nodes.get(node);
      if (record === undefined) {
        // A copy made while the node was deleted does not have it. It comes
        // back from the original, with the nodes below it.
        const original = doc.getContainerById(treeMetaCid(node))?.parent();
        if (original instanceof LoroTree) record = original._nodes.get(node);
      }
      return record === undefined
        ? undefined
        : {
            deleted: record.deleted,
            parent:
              record.parent === undefined
                ? undefined
                : nodeNow(formatTreeId(record.parent)),
            position: bytesToHex(record.position),
          };
    };
    const isBelow = (node: TreeID, ancestor: TreeID): boolean => {
      let current: TreeID | undefined = node;
      const seen = new Set<TreeID>();
      while (current === undefined || !seen.has(current)) {
        if (current === undefined) return false;
        seen.add(current);
        if (current === ancestor) return true;
        const now = placementNow(current);
        if (now === undefined || now.deleted) return false;
        current = now.parent;
      }
      return false;
    };
    // Deleted itself, or below a deleted node.
    const isHidden = (node: TreeID): boolean => {
      let current: TreeID | undefined = node;
      const seen = new Set<TreeID>();
      while (current === undefined || !seen.has(current)) {
        if (current === undefined) return false;
        seen.add(current);
        const now = placementNow(current);
        if (now === undefined || now.deleted) return true;
        current = now.parent;
      }
      return true;
    };
    // A node's winner is read once: its later items follow its first one.
    const owned = new Map<TreeID, boolean>();
    for (const named of d.diff) {
      const item: UndoTreeDiffItem =
        view.map.size === 0
          ? named
          : named.action === "delete"
            ? { ...named, target: nodeNow(named.target) }
            : {
                ...named,
                target: nodeNow(named.target),
                parent: named.parent === undefined ? undefined : nodeNow(named.parent),
              };
      let isOwned = owned.get(item.target);
      if (isOwned === undefined) {
        // A copy leaves out the nodes that were deleted: the original knows by whom.
        const writer =
          container._nodes.get(item.target)?.writer ??
          (cid === targetCid
            ? undefined
            : lastInOriginals(doc, view, cid, targetCid, (original) => {
                if (!(original instanceof LoroTree)) return undefined;
                return (
                  original._nodes.get(item.target) ?? original._nodes.get(named.target)
                )?.writer;
              }));
        isOwned =
          writer === undefined ||
          ownership.ownsPosition({ peer: writer.peer, lamport: writer.lamport });
        owned.set(item.target, isOwned);
      }
      if (!isOwned) continue;
      const now = placementNow(item.target);
      let next: Placed;
      if (item.action === "delete") {
        if (now === undefined || now.deleted) continue;
        if (mode === "full" && isHidden(item.target)) continue;
        next = { deleted: true, parent: undefined, position: "" };
      } else {
        next = {
          deleted: false,
          parent: item.parent,
          position: item.fractionalIndex.toLowerCase(),
        };
        if (
          now !== undefined &&
          !now.deleted &&
          now.parent === next.parent &&
          now.position === next.position
        ) {
          continue;
        }
        // A peer deleted the parent (or something above it), or moved it below
        // this node. Placing the node there would hide it or close a cycle, so
        // it stays where it is. Only the real run drops the item: like Rust, a
        // step that comes to nothing this way is used up instead of skipped.
        if (
          mode === "full" &&
          item.parent !== undefined &&
          (isHidden(item.parent) || isBelow(item.parent, item.target))
        ) {
          continue;
        }
      }

      kept.push(item);
      placed.set(item.target, next);
      const placedBy = item.placedBy ?? depsForTree?.get(named.target)?.placedBy;
      if (restoreMap === undefined) {
        restoreMap = new Map();
        treeRestores.set(targetCid, restoreMap);
      }
      restoreMap.set(item.target, placedBy);
    }
    if (kept.length === 0) {
      toDelete.push(cid);
    } else {
      diff.entries.set(cid, { type: "tree", diff: kept });
    }
  }
  for (const cid of toDelete) diff.delete(cid);
}

export function runLoserScan(
  doc: UndoHostDoc,
  deps: readonly CodecId[],
  ownership: Ownership,
  mapTargets: Map<string, LoserMapTarget>,
  movableValueTargets: Map<string, LoserMovableValueTarget>,
  movableMoveTargets: Map<string, LoserMovableMoveTarget>,
): void {
  if (
    mapTargets.size === 0 &&
    movableValueTargets.size === 0 &&
    movableMoveTargets.size === 0
  ) {
    return;
  }
  doc._forEachOtherPeerOpAfterDeps(
    deps,
    ownership.step.peer,
    ownership.step.last,
    (op) => {
      if (op.kind === "map-set") {
        const target = mapTargets.get(mapRestoreKey(op.cid, op.key));
        if (target === undefined) return;
        if (target.winner !== undefined && compareIdLp(op.writer, target.winner) >= 0) {
          return;
        }
        if (
          target.depsWriter !== undefined &&
          compareIdLp(op.writer, target.depsWriter) <= 0
        ) {
          return;
        }
        if (
          target.bestLoser !== undefined &&
          compareIdLp(op.writer, target.bestLoser.writer) <= 0
        ) {
          return;
        }
        target.bestLoser = {
          writer: op.writer,
          value: op.value,
          deleted: op.deleted,
          ...(op.childId !== undefined ? { childId: op.childId } : {}),
        };
      } else if (op.kind === "movable-set") {
        const key = `${op.cid}\0${op.elementId.lamport}@${op.elementId.peer}`;
        const target = movableValueTargets.get(key);
        if (target === undefined) return;
        if (target.winner !== undefined && compareIdLp(op.writer, target.winner) >= 0) {
          return;
        }
        if (
          target.depsWriter !== undefined &&
          compareIdLp(op.writer, target.depsWriter) <= 0
        ) {
          return;
        }
        if (
          target.bestLoser !== undefined &&
          compareIdLp(op.writer, target.bestLoser.writer) <= 0
        ) {
          return;
        }
        target.bestLoser = {
          writer: op.writer,
          value: op.value,
          ...(op.childId !== undefined ? { childId: op.childId } : {}),
        };
      } else if (op.kind === "movable-move") {
        const key = `${op.cid}\0${op.elementId.lamport}@${op.elementId.peer}`;
        const target = movableMoveTargets.get(key);
        if (target === undefined) return;
        if (target.winner !== undefined && compareIdLp(op.writer, target.winner) >= 0) {
          return;
        }
        if (
          target.depsWriter !== undefined &&
          compareIdLp(op.writer, target.depsWriter) <= 0
        ) {
          return;
        }
        if (
          target.bestLoser !== undefined &&
          compareIdLp(op.writer, target.bestLoser.writer) <= 0
        ) {
          return;
        }
        target.bestLoser = {
          writer: op.writer,
          posId: op.posId,
        };
      }
    },
  );
}

/**
 * Single collaboration stage enforcing Rules 1 and 3 across map keys, tree
 * node positions, movable-list values & positions, and text styles.
 */
export function decideUndoStep(
  doc: UndoHostDoc,
  diff: UndoDiffBatch,
  view: ContainerView,
  ownership: Ownership,
  deps: readonly CodecId[],
  depsWriters: ReadonlyMap<ContainerID, ReadonlyMap<string, IdLp | undefined>>,
  treePlacementsAtDeps: ReadonlyMap<ContainerID, ReadonlyMap<TreeID, TreePlacement>>,
  movableInverses: readonly MovableListInverse[],
  elementRemap: ElementRemap,
  markedTexts: ReadonlyMap<ContainerID, MarkedText>,
  mode: StepMode,
  rawStyleCids: ReadonlySet<ContainerID>,
  stepSpan?: CounterSpan,
): DecideResult {
  const loserMapTargets = new Map<string, LoserMapTarget>();
  const mapRestores = new Map<string, IdLp>();
  const treeRestores = new Map<ContainerID, Map<TreeID, IdLp | undefined>>();

  // Drop entries targeting gone containers for non-map/non-tree types if dry-run.
  if (mode === "dry-run") {
    for (const [cid, d] of [...diff.entries]) {
      const targetCid = resolveRemap(view.map, cid);
      if (d.type === "text" || d.type === "list" || d.type === "counter") {
        if (doc._containerPresence(targetCid) === "gone") {
          diff.delete(cid);
        }
      }
    }
  }

  // Rule 1 for maps & tree positions.
  keepOwnedMapKeys(
    doc,
    diff,
    ownership,
    depsWriters,
    view,
    loserMapTargets,
    mapRestores,
    mode,
  );
  keepOwnedTreePositions(
    doc,
    diff,
    ownership,
    treePlacementsAtDeps,
    view,
    treeRestores,
    mode,
  );

  // Rule 1 & Rule 3 prep for movable lists.
  coverMovableRemaps(doc, view, movableInverses);
  const movableValueTargets = new Map<string, LoserMovableValueTarget>();
  const movableMoveTargets = new Map<string, LoserMovableMoveTarget>();
  if (mode === "full") {
    for (const inv of movableInverses) {
      inv.wantLosingListOps(
        doc,
        view,
        elementRemap,
        ownership,
        movableValueTargets,
        movableMoveTargets,
      );
    }
  }

  // Single-pass Rule 3 loser scan across other peers' ops after deps.
  if (mode === "full") {
    runLoserScan(
      doc,
      deps,
      ownership,
      loserMapTargets,
      movableValueTargets,
      movableMoveTargets,
    );
  }

  // Apply losing map winners (and update provenance target to loser's writer).
  for (const target of new Set(loserMapTargets.values())) {
    const d = diff.entries.get(target.entryCid);
    if (d === undefined || d.type !== "map") continue;
    // Writing an equal value again matters only if an undo gave the key to a peer:
    // the step then takes it back. As in Rust, the key is otherwise left alone.
    if (
      d.updated.get(target.key)?.unchanged === true &&
      !ownership.gaveValueToPeer(target.winner)
    ) {
      d.updated.delete(target.key);
      continue;
    }
    if (target.bestLoser === undefined) {
      if (target.onlyForLoser) d.updated.delete(target.key);
      continue;
    }
    const loser = target.bestLoser;
    const newEntry: UndoMapEntry = {
      value: loser.deleted ? undefined : loser.value,
      deleted: loser.deleted,
      writer: loser.writer,
      ...(loser.childId !== undefined ? { childId: loser.childId } : {}),
    };
    d.updated.set(target.key, newEntry);
    mapRestores.set(mapRestoreKey(target.cid, target.key), loser.writer);
  }

  // Apply losing movable-list values & moves and build executable plans.
  const movablePlans = prepareMovableLists(
    doc,
    diff,
    movableInverses,
    view,
    elementRemap,
    ownership,
    movableValueTargets,
    movableMoveTargets,
    mode,
  );

  // Strip empty text/list/counter entries.
  for (const [cid, d] of [...diff.entries]) {
    if (d.type === "text" && d.diff.length === 0) diff.delete(cid);
    else if (d.type === "list" && d.diff.length === 0) diff.delete(cid);
    else if (d.type === "counter" && d.sum.isZero) diff.delete(cid);
    else if (d.type === "map" && d.updated.size === 0) diff.delete(cid);
    else if (d.type === "tree" && d.diff.length === 0) diff.delete(cid);
  }

  // Text styles (Rules 1, 2, 3 from LoroText._styleIndex).
  const styleWrites = restyleTextDiffs(
    doc,
    diff,
    view,
    ownership,
    markedTexts,
    rawStyleCids,
    mode,
    stepSpan,
  );

  // Check if any entry still writes anything.
  const hasMovableWrites = movablePlans.some((p) => !p.writesNothing());
  let hasDiffWrites = false;
  for (const [cid, d] of diff.entries) {
    const targetCid = resolveRemap(view.map, cid);
    if (doc._containerPresence(targetCid) === "gone") continue;
    if (d.type === "text") {
      if (
        d.diff.some(
          (item) =>
            (item.insert?.length ?? 0) > 0 ||
            (item.delete ?? 0) > 0 ||
            (item.retain !== undefined &&
              item.attributes !== undefined &&
              Object.keys(item.attributes).length > 0),
        )
      ) {
        hasDiffWrites = true;
        break;
      }
    } else if (d.type === "list") {
      if (
        d.diff.some((item) => (item.insert?.length ?? 0) > 0 || (item.delete ?? 0) > 0)
      ) {
        hasDiffWrites = true;
        break;
      }
    } else if (d.type === "map") {
      if (d.updated.size > 0) {
        hasDiffWrites = true;
        break;
      }
    } else if (d.type === "counter") {
      if (!d.sum.isZero) {
        hasDiffWrites = true;
        break;
      }
    } else if (d.type === "tree") {
      if (d.diff.length > 0) {
        hasDiffWrites = true;
        break;
      }
    }
  }

  const isCompletelyEmpty = !hasDiffWrites && !hasMovableWrites && styleWrites.isEmpty();

  return {
    diff,
    movablePlans,
    styleWrites,
    mapRestores,
    treeRestores,
    relinquishedStyleOps: styleWrites.relinquished,
    isCompletelyEmpty,
  };
}

export function sameTreeId(a: TreeID | undefined, b: TreeID | undefined): boolean {
  return a === b;
}

export function valuesAreEqual(a: unknown, b: unknown): boolean {
  return deepValuesEqual(a, b, {
    isContainer: (v) => v instanceof LoroContainer,
  });
}

export function treeIdFromParts(peer: bigint, counter: number): TreeID {
  return formatTreeId({ peer, counter });
}

export function ensureTextContainer(
  doc: UndoHostDoc,
  cid: ContainerID,
): LoroText | undefined {
  const c = doc.getContainerById(cid);
  return c instanceof LoroText ? c : undefined;
}

export function ensureMovableListContainer(
  doc: UndoHostDoc,
  cid: ContainerID,
): LoroMovableList | undefined {
  const c = doc.getContainerById(cid);
  return c instanceof LoroMovableList ? c : undefined;
}
