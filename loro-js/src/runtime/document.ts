import packageMetadata from "../../package.json" with { type: "json" };

import { bytesEqual, bytesToHex, compareBytes, hexToBytes } from "../codec/bytes";
import {
  decodeChangeBlock,
  encodeChangeBlock,
  type DecodedChange,
  type DecodedOperation,
  type DecodedOperationContent,
} from "../codec/change-block-codec";
import type { ChangeLoroValue, ChangeValue } from "../codec/change-value";
import {
  containerTypeFromRawByte,
  containerTypeToRawByte,
  validateContainerType,
} from "../codec/container-id";
import {
  decodeDocument,
  decodeFastSnapshotBody,
  decodeFastUpdatesBody,
  encodeDocument,
  encodeFastSnapshotBody,
  encodeFastUpdatesBody,
  EncodeMode,
  type FastSnapshotBody,
  type ParsedDocument,
} from "../codec/document";
import { decodeChangeBlockKey, encodeChangeBlockKey } from "../codec/id";
import { decodeSstable, encodeSstable, type SstableEntry } from "../codec/sstable";
import {
  decodeLazyStateSnapshotStore,
  decodeStateSnapshotStore,
  encodeStateSnapshotStore,
  getLazyStateSnapshotContainer,
  rewriteLazyStateSnapshotStore,
  type ContainerStateSnapshot,
  type LazyStateSnapshotStore,
  type MapStateMetadata,
  type StateSnapshotContainerEntry,
  type StateSnapshotStore,
} from "../codec/state-snapshot";
import {
  ContainerType as CodecContainerType,
  type ContainerId as CodecContainerId,
  type EncodedLoroValue,
  type Id as CodecId,
} from "../codec/types";
import {
  decodePostcardFrontiers,
  decodePostcardVersionVector,
  encodePostcardFrontiers,
  encodePostcardVersionVector,
} from "../codec/version";
import {
  cloneRuntimeValue,
  containerDeepValueWithId,
  Cursor,
  isContainer,
  LoroContainer,
  LoroCounter,
  LoroList,
  LoroMap,
  LoroMovableList,
  LoroText,
  LoroTree,
  LoroTreeNode,
  LoroUnknown,
  runtimeValueToJson,
  unknownContainerCreationError,
  type Container,
  type CausalVersion,
  type LastWriter,
  type MapRecord,
  type RuntimeValue,
  type SequenceElement,
  type TextElement,
  type TextStyle,
  type TreeNodeRecord,
} from "./containers";
import { CounterSum, counterDelta, counterDiff, counterDiffSum } from "./counter";
import { COUNTER_SUMS_KEY, SnapshotCounters } from "./counter-snapshot";
import { TreeMoves } from "./tree-moves";
import { SequenceEventDiff } from "./event-diff";
import {
  sameMovableListStates,
  type MovableElement,
  type MovableListEvents,
  type MovableTransitionOp,
} from "./movable-list";
import { documentToContainerTree, documentToContainerTreeJson } from "./container-tree";
import {
  checkRootContainerName,
  codecTypeToPublic,
  containerIdsEqual,
  formatContainerId,
  formatOpId,
  formatTreeId,
  idsEqual,
  isContainerId,
  parseContainerId,
  parseOpId,
  parsePeerId,
  parseTreeId,
  peerIdToString,
  publicTypeToCodec,
} from "./ids";
import {
  compileJsonPathEventMatcher,
  evaluateJsonPath,
  LORO_JSONPATH_DOC_ROOT,
  type JsonPathDocRoot,
} from "./jsonpath";
import {
  appendAll,
  compareIds,
  compareWriters,
  deepValuesEqual,
  diffCommonPrefixSuffix,
  diffUnicodeScalars,
  getOrCreate,
  internIndex,
  lowerBound,
  sameOptionalId,
  unicodeScalarLength,
} from "./internal";
import {
  isMergeableContainerId,
  mergeableMarker,
  newMergeableContainerId,
  parseMergeableContainerId,
  parseMergeableMarker,
} from "./mergeable";
import { OrderedIndex } from "./ordered-index";
import type { MovableUndoElement } from "./movable-list";
import {
  recordRecreatedListAliases,
  type ElementRemap,
  type MovableListPlan,
} from "./movable-list-undo";
import type { SequenceIdRun } from "./sequence-index";
import {
  emptyRestoreLog,
  CHILD_CONTAINER,
  LocalInverse,
  composeUndoDiff,
  publicDeltaToUndoListDelta,
  publicDeltaToUndoTextDelta,
  StepOps,
  transformCursorThroughDiff,
  UndoDiffBatch,
  type IdLp,
  type InternalUndoEvent,
  type RecordedMovableRecord,
  type RestoreLog,
  type TreePlacement as UndoTreePlacement,
  type UndoContainerSnapshot,
  type UndoDiff,
  type UndoMapEntry,
  type UndoPresence,
  type UndoTreeDiffItem,
} from "./undo-diff";
import {
  treeMetaCid,
  treeNodeOfMeta,
  type DecideResult,
  type UndoHistoryOp,
} from "./undo-ownership";
import type {
  Change,
  CommitOptions,
  ContainerID,
  ContainerType,
  CounterSpan,
  Delta,
  Diff,
  DocumentContainerTree,
  DocumentContainerTreeOptions,
  ExportMode,
  Frontiers,
  IdSpan,
  ImportBatchDetail,
  ImportBlobMetadata,
  ImportBlobOutcome,
  ImportStatus,
  JsonChange,
  JsonContainerID,
  JsonDiff,
  ApplyDiffOptions,
  JsonIdLp,
  JsonOp,
  JsonOpContent,
  JsonSchema,
  JsonValue,
  LoroEvent,
  LoroEventBatch,
  OpId,
  Path,
  PeerID,
  PeerIdInput,
  Side,
  Subscription,
  TextStyleConfig,
  TextStyleExpand,
  TreeID,
  TreeDiffItem,
  Value,
  VersionVectorDiff,
} from "./types";
import { VersionVector, type VersionVectorInput } from "./version-vector";

const VERSION_KEY = Uint8Array.of(0x76, 0x76);
const FRONTIERS_KEY = Uint8Array.of(0x66, 0x72);
const START_VERSION_KEY = Uint8Array.of(0x73, 0x76);
const START_FRONTIERS_KEY = Uint8Array.of(0x73, 0x66);
let fallbackPeer = 1n;

interface HistoryRecord {
  readonly change: DecodedChange;
  keys: readonly string[];
  keyIndices?: Map<string, number>;
}

interface IntegrationResult {
  readonly added: HistoryRecord[];
  readonly pending: HistoryRecord[];
  readonly hasDepsBeforeShallowRoot?: boolean;
}

interface DecodedImportData {
  readonly mode: EncodeMode;
  readonly records: HistoryRecord[];
  readonly snapshot?: FastSnapshotBody;
  readonly oplogEntries?: readonly SstableEntry[];
  readonly startVersion?: VersionVector;
  readonly startFrontiers?: CodecId[];
  readonly endVersion?: VersionVector;
  readonly changeCount: number;
  readonly shallowPrefix: number;
}

interface DeferredSnapshotHistory {
  readonly entries: readonly SstableEntry[];
  readonly validatedBlocks: Map<SstableEntry, readonly HistoryRecord[]>;
  readonly endVersion: VersionVector;
  readonly frontiers: readonly CodecId[];
  readonly operationCount: number;
}

interface DeferredSnapshotState {
  readonly counters: SnapshotCounters;
  readonly store: Extract<LazyStateSnapshotStore, { readonly kind: "sstable" }>;
  // The version of the encoded state.
  readonly version: VersionVector;
  readonly hydratedContainers: Set<string>;
  readonly hydratingContainers: Set<string>;
  readonly containerDepths: Map<string, bigint>;
  readonly dirtyContainers: Set<string>;
  readonly deletedContainers: Map<string, CodecContainerId>;
}

interface IndexedHistoryOperation {
  readonly record: HistoryRecord;
  readonly operation: DecodedOperation;
  readonly writer: LastWriter;
}

interface IndexedSubjectHistory {
  readonly byWriter: OrderedIndex<IndexedHistoryOperation>;
  readonly byPeer: Map<bigint, IndexedHistoryOperation[]>;
}

/** Ordered from least to most restrictive; see `#containerRecovery`. */
enum ContainerRecovery {
  Live,
  Mergeable,
  Tree,
  Movable,
  Recreated,
}

interface UndoHistoryRead {
  /** Containers whose diff is their whole content, because they came back. */
  readonly full: Set<ContainerID>;
  /** Called while the state is at the end of the range. */
  readonly onAtTo: () => void;
  /** Actual change of each container whose public diff is its full content. */
  readonly kept: Map<ContainerID, Diff | undefined>;
  /** Changes of containers that are hidden at the end of the range. */
  readonly hidden: Map<
    ContainerID,
    { readonly diff: Diff; readonly originalOnly: boolean }
  >;
}

interface EventRecording {
  readonly beforeValues: Map<string, unknown>;
  readonly eventStates: Map<string, PendingEventState>;
}

type SnapshotSequenceState =
  // The snapshot state of `version` is installed. It has no history for the
  // operations of `version`; operations applied since then are indexed.
  | { readonly kind: "hydrated"; readonly version: VersionVector }
  // loro.js cannot replay this container's history to its snapshot state
  // (#completeSnapshotSequence). `state` is that state at `version`; every
  // transition rebuilds the container from it (#rebuildFromSnapshotState).
  // `applied` covers the operations whose elements, deletions, and styles
  // the installed state has; a transition that only crosses those toggles
  // them by id (#planSnapshotStates).
  | {
      readonly kind: "unreplayable";
      readonly state: ContainerStateSnapshot;
      readonly version: VersionVector;
      readonly applied: VersionVector;
    };

interface SnapshotStatePlan {
  // Toggled by id, with events in the transition's recording.
  readonly recorded: Set<string>;
  // Toggled by id, with whole-container events.
  readonly toggled: Set<string>;
  // Rebuilt from the snapshot state, with whole-container events.
  readonly rebuilt: Set<string>;
}

interface ContainerHistoryIndex {
  readonly revision: number;
  readonly records: Map<string, HistoryRecord[]>;
}

interface PendingChange extends EventRecording {
  readonly id: CodecId;
  readonly dependencies: CodecId[];
  readonly lamport: number;
  readonly from: CodecId[];
  readonly operations: DecodedOperation[];
  operationLength: number;
  readonly causalVersion: Map<bigint, number>;
  readonly keys: string[];
  readonly keyIndices: Map<string, number>;
  readonly changedContainers: Set<string>;
  readonly beforeValues: Map<string, unknown>;
  readonly eventStates: Map<string, PendingEventState>;
  readonly undoRecorder: PendingUndoRecorder | undefined;
}

interface PendingUndoRecorder {
  valid: boolean;
  readonly mapPrev: Map<
    string,
    {
      readonly key: string;
      readonly entry: UndoMapEntry;
      readonly prevWriter: IdLp | undefined;
    }
  >;
  readonly treePrev: Map<string, Map<string, UndoTreePlacement>>;
  readonly movableOps: RecordedMovableRecord[];
  movableCount: number;
  readonly textTouches: Set<string>;
  hasMark: boolean;
  hasChildDelete: boolean;
  hasMergeable: boolean;
  hasMixedText: boolean;
  readonly textKind: Map<string, "insert" | "delete" | "mixed">;
  readonly listKind: Map<string, "insert" | "delete">;
  /** Runs that each text or list lost, in the order they were deleted. */
  readonly deletions: Map<string, DeletedRun[]>;
}

/**
 * Whether `content` deletes only what the commit it belongs to inserted. The
 * commit is then still a plain insertion, of less or of nothing.
 */
function deletesOwnInsertion(
  content: DecodedOperationContent,
  { id }: PendingChange,
): boolean {
  return (
    (content.type === "text-delete" || content.type === "list-delete") &&
    content.startId.peer === id.peer &&
    content.startId.counter >= id.counter
  );
}

/** A commit that deletes more scattered runs than this is undone by a checkout. */
const MAX_RECORDED_DELETION_RUNS = 64;

/**
 * What a commit deleted at one place. List items are kept in two stacks, so a
 * run that grows by one deletion at a time, at either end, takes linear time.
 */
type DeletedRun =
  | { position: number; text: string }
  | { position: number; readonly front: unknown[]; readonly back: unknown[] };

function deletedRun(position: number, deleted: string | unknown[]): DeletedRun {
  return typeof deleted === "string"
    ? { position, text: deleted }
    : { position, front: [], back: deleted };
}

/** Adds what a deletion next to `run` removed. False if it was not next to it. */
function extendDeletedRun(
  run: DeletedRun,
  position: number,
  deleted: string | unknown[],
): boolean {
  const after = position === run.position;
  if (!after && position + deleted.length !== run.position) return false;
  if ("text" in run) {
    run.text = after ? run.text + (deleted as string) : (deleted as string) + run.text;
  } else if (after) {
    for (const value of deleted) run.back.push(value);
  } else {
    for (let index = deleted.length - 1; index >= 0; index -= 1) {
      run.front.push(deleted[index]);
    }
  }
  run.position = position;
  return true;
}

type PendingEventState =
  | { readonly kind: "sequence"; readonly diff: SequenceEventDiff }
  | {
      readonly kind: "map";
      readonly originals: Map<
        string,
        {
          readonly present: boolean;
          readonly visible: boolean;
          readonly value: unknown;
        }
      >;
    }
  | { readonly kind: "counter"; readonly before: CounterSum }
  | {
      readonly kind: "tree";
      readonly originals: Map<TreeID, TreeEventNode | undefined>;
    };

interface ContainerBlueprint {
  readonly kind: ContainerType;
  readonly value: unknown;
}

interface MutableCommitOptions {
  origin?: string;
  timestamp?: number;
  message?: string;
}

export class LoroDoc<T extends Record<string, Container> = Record<string, Container>> {
  #peer = generatePeerId();
  #history = new Map<string, HistoryRecord>();
  #historyOrder = new OrderedIndex<HistoryRecord>(compareHistoryRecords);
  #historyByPeer = new Map<bigint, HistoryRecord[]>();
  #historyEndByPeer = new Map<bigint, number>();
  #historyOperationCount = 0;
  #sortedHistoryCache: HistoryRecord[] | undefined;
  #historyFrontiers = new Map<string, CodecId>();
  #dependencyVersionCache = new WeakMap<DecodedChange, ReadonlyMap<bigint, number>>();
  #mapOperationHistory = new Map<string, Map<string, IndexedSubjectHistory>>();
  #containersWithOperations = new Set<string>();
  #parentEdges = new Map<string, CodecContainerId>();
  #containerKeys = new WeakMap<CodecContainerId, string>();
  #pendingHistory = new Map<string, HistoryRecord>();
  #deferredSnapshotHistory: DeferredSnapshotHistory | undefined;
  #deferredSnapshotState: DeferredSnapshotState | undefined;
  // Text, List, and MovableList containers whose state came from a snapshot.
  // It has no tombstones or style, value, and move history, so a version
  // transition first rebuilds each touched one from its own history; see
  // #prepareSnapshotTransition and context/loro-js-performance.md.
  #snapshotSequences = new Map<string, SnapshotSequenceState>();
  // Incremented whenever retained history changes; invalidates
  // #containerHistoryIndex.
  #historyRevision = 0;
  #containerHistoryIndex: ContainerHistoryIndex | undefined;
  #containers = new Map<string, LoroContainer>();
  #roots = new Map<ContainerID, LoroContainer>();
  #deletedRootContainers = new Set<ContainerID>();
  #purgeScope: Set<ContainerID> | undefined;
  #pending: PendingChange | undefined;
  #nextCounter = 0;
  #recordTimestamp = false;
  #changeMergeInterval = 1000n;
  #nextCommitOptions: CommitOptions = {};
  #subscribers = new Set<(event: LoroEventBatch) => void>();
  #undoSubscribers = new Set<(event: InternalUndoEvent) => void>();
  #peerIdSubscribers = new Set<(peer: PeerID, nextCounter: number) => void>();
  #unreportedMoves: {
    readonly from: readonly CodecId[];
    readonly to: readonly CodecId[];
  }[] = [];
  #activeUndoReplyToken: number | undefined;
  #changesOnlyTreeApply = false;
  #localUpdateSubscribers = new Set<(bytes: Uint8Array) => void>();
  #containerSubscribers = new Map<string, Set<(event: LoroEventBatch) => void>>();
  #firstCommitSubscribers = new Set<(event: { peer: PeerID }) => void>();
  #preCommitSubscribers = new Set<
    (event: { changeMeta: Change; origin: string; modifier: ChangeModifier }) => void
  >();
  #seenCommittedPeers = new Set<bigint>();
  #committing = false;
  #emitting = false;
  #emitQueue: (() => void)[] = [];
  #preCommitRecord: HistoryRecord | undefined;
  #detached = false;
  #detachedEditing = false;
  #checkoutVersion: VersionVector | undefined;
  #hideEmptyRoots = false;
  #shallowStartVersion = new VersionVector();
  #shallowRootVersion = new VersionVector();
  #shallowRootFrontiers: CodecId[] = [];
  #shallowRootStore: StateSnapshotStore | undefined;
  // Containers whose full state a `fullState` applyDiff aligns (see
  // #alignFullState); undefined outside such a call.
  #fullStateTargets: Set<LoroContainer> | undefined;
  // Metadata maps of tree nodes revived/re-placed by `create` items during
  // applyDiff (and any kept child containers they hold, #1212, #1311).
  #revivedMetaTargets: Set<LoroContainer> | undefined;
  // Set while revertTo computes its diff: a re-activated mergeable child then
  // contributes its actual change instead of its full state.
  #changesOnlyDiff = false;
  // Set while undo checkout diff runs: revived tree nodes keep their retained
  // metadata maps and descendants in place, so do not expand their full state.
  #skipRevivedTreeSubtree = false;
  /** What the current `_diffUndoRange` read collects next to the public diffs. */
  #undoHistoryRead: UndoHistoryRead | undefined;
  // Root store entries by container key, built by the import merge or on first
  // lookup.
  #shallowRootEntries: Map<string, StateSnapshotContainerEntry> | undefined;
  // Root-time map entries and tree nodes of a shallow doc, indexed per
  // container on first lookup.
  #shallowRootIndexes = new WeakMap<StateSnapshotStore, ShallowRootIndex>();
  /**
   * Undo log of in-place history mutations while an import runs, so a failed
   * import can be rolled back; see `#atomically`. `null` while importing into a
   * pristine document, which a failure simply empties again.
   */
  #importUndo: (() => void)[] | null | undefined;
  /** Whether the running import has started to change container state. */
  #importTouchedState = false;
  #textStyles = new Map<string, TextStyleExpand>([
    ["bold", "after"],
    ["italic", "after"],
    ["underline", "after"],
    ["link", "none"],
    ["highlight", "none"],
    ["comment", "none"],
    ["code", "none"],
  ]);
  #defaultTextStyle: TextStyleExpand | undefined;

  static fromSnapshot(snapshot: Uint8Array): LoroDoc {
    const parsed = decodeDocument(snapshot, { checkChecksum: false });
    if (parsed.mode !== EncodeMode.FastSnapshot) {
      throw new TypeError("Invalid encode mode: expected a FastSnapshot");
    }
    const doc = new LoroDoc();
    doc.import(snapshot);
    return doc;
  }

  free(): void {}

  get peerId(): bigint {
    return this.#peer;
  }

  get peerIdStr(): PeerID {
    return peerIdToString(this.#peer);
  }

  setPeerId(peer: PeerIdInput): void {
    const parsed = parsePeerId(peer);
    if (parsed === 0xffff_ffff_ffff_ffffn) {
      throw new RangeError("Invalid peer id: PeerID::MAX is reserved");
    }
    const savedOptions = this.#nextCommitOptions;
    this.#commit({}, true);
    this.#nextCommitOptions = savedOptions;
    this.#peer = parsed;
    this.#nextCounter = this.oplogVersion().get(this.#peer) ?? 0;
    const peerStr = peerIdToString(this.#peer);
    for (const listener of [...this.#peerIdSubscribers]) {
      listener(peerStr, this.#nextCounter);
    }
  }

  setRecordTimestamp(enabled: boolean): void {
    this.#recordTimestamp = enabled;
  }

  setChangeMergeInterval(interval: number): void {
    this.#changeMergeInterval = numberToI64(interval);
  }
  setDetachedEditing(enabled: boolean): void {
    this.#detachedEditing = enabled;
    if (enabled && this.#detached) {
      this.#commit({}, true);
      this.#renewPeerId();
    }
  }
  isDetachedEditingEnabled(): boolean {
    return this.#detachedEditing;
  }
  configTextStyle(styles: Readonly<Record<string, TextStyleConfig>>): void {
    this.#textStyles.clear();
    for (const [key, style] of Object.entries(styles)) {
      if (key.includes(":")) throw new TypeError("text style keys cannot contain ':'");
      assertTextStyleExpand(style.expand);
      this.#textStyles.set(key, style.expand);
    }
  }
  configDefaultTextStyle(style: TextStyleConfig | undefined): void {
    if (style === undefined) {
      this.#defaultTextStyle = undefined;
      return;
    }
    assertTextStyleExpand(style.expand);
    this.#defaultTextStyle = style.expand;
  }

  getMap<Key extends keyof T | ContainerID>(
    name: Key,
  ): T[Key] extends LoroMap ? T[Key] : LoroMap {
    return this.#getContainer(name as string, "Map") as never;
  }

  getList<Key extends keyof T | ContainerID>(
    name: Key,
  ): T[Key] extends LoroList ? T[Key] : LoroList {
    return this.#getContainer(name as string, "List") as never;
  }

  getMovableList<Key extends keyof T | ContainerID>(
    name: Key,
  ): T[Key] extends LoroMovableList ? T[Key] : LoroMovableList {
    return this.#getContainer(name as string, "MovableList") as never;
  }

  getText(name: string): LoroText {
    return this.#getContainer(name, "Text") as LoroText;
  }

  getTree<Key extends keyof T | ContainerID>(
    name: Key,
  ): T[Key] extends LoroTree ? T[Key] : LoroTree {
    return this.#getContainer(name as string, "Tree") as never;
  }

  getCounter(name: string): LoroCounter {
    return this.#getContainer(name, "Counter") as LoroCounter;
  }

  getContainerById(id: ContainerID): Container | undefined {
    const parsed = parseContainerId(id);
    if (typeof parsed.containerType !== "string") {
      if (!this.hasContainer(id)) return undefined;
      throw new Error("You are attempting to get an unknown container");
    }
    if (parsed.kind === "root" && !isMergeableContainerId(parsed)) {
      return this.#getOrCreateContainer(parsed) as Container;
    }
    let container = this.#containers.get(formatContainerId(parsed));
    if (
      container === undefined &&
      getLazyStateSnapshotContainer(
        this.#deferredSnapshotState?.store ?? { kind: "absent" },
        parsed,
      ) !== undefined
    ) {
      container = this.#getOrCreateContainer(parsed);
    }
    if (
      container !== undefined &&
      isMergeableContainerId(parsed) &&
      this._isContainerDeleted(container) &&
      !this.#containerHasOperations(parsed)
    ) {
      return undefined;
    }
    return container as Container | undefined;
  }

  hasContainer(id: ContainerID): boolean {
    if (typeof id !== "string") return false;
    let parsed: CodecContainerId;
    try {
      parsed = parseContainerId(id);
    } catch {
      return false;
    }
    if (parsed.kind === "root" && !isMergeableContainerId(parsed)) {
      return true;
    }
    const formatted = formatContainerId(parsed);
    const container = this.#containers.get(formatted);
    if (
      container === undefined &&
      getLazyStateSnapshotContainer(
        this.#deferredSnapshotState?.store ?? { kind: "absent" },
        parsed,
      ) !== undefined
    ) {
      return true;
    }
    if (container === undefined) return false;
    if (
      isMergeableContainerId(parsed) &&
      this._isContainerDeleted(container) &&
      !this.#containerHasOperations(parsed)
    ) {
      return false;
    }
    return true;
  }

  #containerHasOperations(id: CodecContainerId): boolean {
    this.#materializeDeferredHistory();
    return this.#containersWithOperations.has(formatContainerId(id));
  }

  deleteRootContainer(id: ContainerID): void {
    if (typeof id !== "string") return;
    let parsed: CodecContainerId;
    try {
      parsed = parseContainerId(id);
    } catch {
      return;
    }
    if (parsed.kind !== "root") return;
    try {
      this.tryDeleteRootContainer(id);
    } catch (error) {
      if (
        error instanceof Error &&
        error.message.startsWith("delete_root_container: no such container ")
      ) {
        return;
      }
      // Lenient wrapper matches Rust delete_root_container (does not throw on purge failure).
    }
  }

  tryDeleteRootContainer(id: ContainerID): void {
    const parsed = parseContainerId(id);
    if (parsed.kind !== "root") {
      throw new TypeError(`delete_root_container expects a root container, got ${id}`);
    }
    if (this.#detached && !this.#detachedEditing) {
      throw new Error("cannot edit a detached document; call attach() first");
    }
    const formatted = formatContainerId(parsed);
    const isMergeable = isMergeableContainerId(parsed);
    if (isMergeable) {
      const exists =
        this.#containers.has(formatted) ||
        getLazyStateSnapshotContainer(
          this.#deferredSnapshotState?.store ?? { kind: "absent" },
          parsed,
        ) !== undefined ||
        this.#containerHasOperations(parsed);
      if (!exists) {
        throw new Error(`delete_root_container: no such container ${id}`);
      }
    }
    const newlyDeleted = !this.#deletedRootContainers.has(formatted);
    const hadRoot = this.#roots.get(formatted);
    this.#deletedRootContainers.add(formatted);
    try {
      this.#withTxnScopeRollback(() => {
        const root = this.#getOrCreateContainer(parsed);
        const targets = this.#containerAndDescendants(root);
        const scope = new Set<ContainerID>(targets.map((c) => c.id));
        const previousScope = this.#purgeScope;
        this.#purgeScope = scope;
        try {
          for (const container of targets) {
            this.#clearContainerForPurge(container);
          }
        } finally {
          this.#purgeScope = previousScope;
        }
        if (this.#isClearedForSnapshot(root)) {
          this.#markDeferredDeleted(formatted, parsed);
        }
      });
    } catch (error) {
      if (newlyDeleted) this.#deletedRootContainers.delete(formatted);
      if (!isMergeable && hadRoot === undefined) this.#roots.delete(formatted);
      throw error;
    }
  }

  #withTxnScopeRollback<R>(fn: () => R): R {
    const savedDeletedRoots = new Set(this.#deletedRootContainers);
    const savedRoots = new Map(this.#roots);
    const savedContainerKeys = new Set(this.#containers.keys());
    const savedBaseVersion = this.#checkoutVersion?.clone() ?? this.#historyVersion();
    const priorPending = this.#pending;
    const savedPending =
      priorPending !== undefined && priorPending.operations.length > 0
        ? {
            keys: priorPending.keys.slice(),
            operations: priorPending.operations.map(clonePendingOperation),
            operationLength: priorPending.operationLength,
          }
        : undefined;
    try {
      return fn();
    } catch (error) {
      this.#pending = undefined;
      this.#deletedRootContainers.clear();
      for (const cid of savedDeletedRoots) this.#deletedRootContainers.add(cid);
      this.#roots.clear();
      for (const [cid, container] of savedRoots) this.#roots.set(cid, container);
      for (const key of this.#containers.keys()) {
        if (!savedContainerKeys.has(key)) this.#containers.delete(key);
      }
      this.#rebuildFromHistory(savedBaseVersion);
      if (savedPending !== undefined) {
        const restored = this.#ensurePending();
        for (const key of savedPending.keys) {
          if (!restored.keyIndices.has(key)) {
            restored.keyIndices.set(key, restored.keys.length);
            restored.keys.push(key);
          }
        }
        const recordEvents = this.#hasEventSubscribers();
        for (const op of savedPending.operations) {
          const container = this.#getOrCreateContainer(op.container);
          this.#captureUndoBeforeOp(restored, container, op);
          restored.operations.push(op);
          restored.operationLength += op.length;
          restored.changedContainers.add(container.id);
          restored.causalVersion.set(
            restored.id.peer,
            Math.max(restored.causalVersion.get(restored.id.peer) ?? 0, op.counter),
          );
          const finishEvent = this.#prepareEvent(
            restored,
            container,
            op,
            restored.id,
            restored.causalVersion,
          );
          this.#applyOperation(
            op,
            restored.keys,
            restored.id,
            restored.lamport,
            restored.causalVersion,
            container,
            container instanceof LoroMovableList && recordEvents
              ? this.#movableEvents(restored, container)
              : undefined,
            true,
            recordEvents ? restored : undefined,
          );
          this.#markDeferredDirty(container.id);
          finishEvent?.();
        }
        if (restored.operationLength !== savedPending.operationLength) {
          throw new Error("rollback restored pending operation length mismatch");
        }
      }
      throw error;
    }
  }

  #orderMergeableRemovals(
    diffBatch: readonly (readonly [ContainerID, Diff | JsonDiff])[],
  ): number[] {
    return this.#orderBeforeHiding(
      diffBatch.map(([id, edit]) => [
        id,
        edit?.type === "map"
          ? Object.entries(edit.updated ?? {}).map(
              ([key, value]) => [key, diffContainerId(value)] as const,
            )
          : [],
      ]),
    );
  }

  /**
   * Finish edits in a mergeable subtree before a map hides it (#1255, #1361),
   * and those below a tree node before the tree deletes it.
   * Each entry has its target and, for a map, the child that each edited key gets.
   */
  #orderBeforeHiding(
    edits: readonly (readonly [
      ContainerID,
      readonly (readonly [string, ContainerID | undefined])[],
      /** The metadata of the tree nodes that the entry hides. */
      (readonly ContainerID[])?,
    ])[],
    /** Receives the entries that hide something. */
    hiding?: Set<number>,
  ): number[] {
    const count = edits.length;
    if (count <= 1) return count === 1 ? [0] : [];
    const removals = new Map<ContainerID, number>();
    for (let i = 0; i < count; i += 1) {
      const [target, keys, nodes] = edits[i]!;
      for (const node of nodes ?? []) removals.set(node, i);
      if (keys.length === 0) continue;
      const existing = this.#containers.get(target);
      if (!(existing instanceof LoroMap)) continue;
      for (const [key, incomingId] of keys) {
        const record = existing._entries.get(key);
        if (record === undefined || record.deleted || !isContainer(record.value)) {
          continue;
        }
        const old = record.value;
        if (old._codecId === undefined || !isMergeableContainerId(old._codecId)) {
          continue;
        }
        let resolvedNew: ContainerID | undefined;
        if (incomingId !== undefined) {
          const parsedIncoming = parseContainerId(incomingId);
          resolvedNew = isMergeableContainerId(parsedIncoming)
            ? formatContainerId(
                newMergeableContainerId(
                  existing._codecId!,
                  key,
                  parsedIncoming.containerType,
                ),
              )
            : incomingId;
        }
        if (resolvedNew !== old.id) {
          removals.set(old.id, i);
        }
      }
    }
    if (removals.size === 0) {
      return Array.from({ length: count }, (_, i) => i);
    }
    for (const index of removals.values()) hiding?.add(index);
    const descendants: number[][] = Array.from({ length: count }, () => []);
    const pendingRemovals = new Int32Array(count);
    for (let i = 0; i < count; i += 1) {
      let current = this.#containers.get(edits[i]![0]);
      const seen = new Set<string>();
      while (current !== undefined && !seen.has(current.id)) {
        seen.add(current.id);
        const parentIdx = removals.get(current.id);
        if (parentIdx !== undefined && parentIdx !== i) {
          descendants[parentIdx]!.push(i);
          pendingRemovals[i]! += 1;
        }
        current = current.parent();
      }
    }
    // Max-heap reverse Kahn sort matches Rust's order_mergeable_removals.
    const ready: number[] = [];
    for (let i = 0; i < count; i += 1) {
      if (pendingRemovals[i] === 0) ready.push(i);
    }
    const order: number[] = [];
    while (ready.length > 0) {
      ready.sort((a, b) => a - b);
      const idx = ready.pop()!;
      order.push(idx);
      for (const child of descendants[idx]!) {
        pendingRemovals[child]! -= 1;
        if (pendingRemovals[child] === 0) ready.push(child);
      }
    }
    if (order.length !== count) {
      return Array.from({ length: count }, (_, i) => i);
    }
    order.reverse();
    return order;
  }

  #containerAndDescendants(root: LoroContainer): LoroContainer[] {
    const visited = new Set<ContainerID>();
    const result: LoroContainer[] = [];
    const queue: LoroContainer[] = [root];
    let visitedMap = false;
    while (queue.length > 0) {
      const current = queue.shift()!;
      if (visited.has(current.id)) continue;
      visited.add(current.id);
      this._ensureContainerHydrated(current);
      result.push(current);
      if (current instanceof LoroMap) {
        visitedMap = true;
        for (const record of current._entries.values()) {
          if (!record.deleted && record.value instanceof LoroContainer) {
            queue.push(record.value);
          }
        }
      } else if (current instanceof LoroMovableList) {
        for (const element of current._state.visibleElements()) {
          if (element.value instanceof LoroContainer) queue.push(element.value);
        }
      } else if (current instanceof LoroList) {
        for (const element of current._sequence.visible()) {
          if (element.value instanceof LoroContainer) queue.push(element.value);
        }
      } else if (current instanceof LoroTree) {
        for (const record of current._nodes.values()) {
          queue.push(record.data);
        }
      }
    }
    if (visitedMap) {
      // Include stored mergeable containers whose ID names a visited map as parent.
      const extra: LoroContainer[] = [];
      for (const candidate of this.#containers.values()) {
        if (visited.has(candidate.id)) continue;
        const cid = candidate._codecId;
        if (cid === undefined || !isMergeableContainerId(cid)) continue;
        const parent = candidate.parent();
        if (parent !== undefined && visited.has(parent.id)) {
          extra.push(candidate);
        }
      }
      for (const child of extra) {
        for (const nested of this.#containerAndDescendants(child)) {
          if (!visited.has(nested.id)) {
            visited.add(nested.id);
            result.push(nested);
          }
        }
      }
    }
    return result;
  }

  #clearContainerForPurge(container: LoroContainer): void {
    if (container instanceof LoroMap) {
      for (const key of container.keys()) container.delete(key);
    } else if (container instanceof LoroMovableList) {
      if (container.length > 0) container.delete(0, container.length);
    } else if (container instanceof LoroList) {
      if (container.length > 0) container.delete(0, container.length);
    } else if (container instanceof LoroText) {
      if (container.length > 0) container.delete(0, container.length);
    } else if (container instanceof LoroCounter) {
      if (container.value !== 0) container.increment(-container.value);
    } else if (container instanceof LoroTree) {
      // Delete descendants before parents.
      const order = container._subtreeRecords(container._childrenOf(undefined));
      for (let i = order.length - 1; i >= 0; i -= 1) {
        const record = order[i]!;
        if (!record.deleted) container.delete(formatTreeId(record.id));
      }
    }
  }

  #isClearedForSnapshot(container: LoroContainer): boolean {
    if (container instanceof LoroText) {
      return container.length === 0 && container._sequence.totalZeroWidth === 0;
    }
    if (container instanceof LoroMap) return container.size === 0;
    if (container instanceof LoroMovableList || container instanceof LoroList) {
      return container.length === 0;
    }
    if (container instanceof LoroCounter) return container.value === 0;
    if (container instanceof LoroTree) return container.roots().length === 0;
    return false;
  }

  #isClearedForVisibility(container: LoroContainer): boolean {
    if (container instanceof LoroText) return container.length === 0;
    return this.#isClearedForSnapshot(container);
  }

  #isRootHidden(cid: ContainerID, container = this.#roots.get(cid)): boolean {
    if (!this.#deletedRootContainers.has(cid)) return false;
    return container === undefined || this.#isClearedForVisibility(container);
  }

  #visibleRoots(): Map<ContainerID, LoroContainer> {
    const visible = new Map<ContainerID, LoroContainer>();
    for (const [cid, container] of this.#roots) {
      if (!this.#isRootHidden(cid, container)) visible.set(cid, container);
    }
    return visible;
  }

  #rootByName(name: string): LoroContainer | undefined {
    let found: LoroContainer | undefined;
    for (const [cid, container] of this.#roots) {
      if (this.#isRootHidden(cid, container)) continue;
      if (container._codecId?.kind === "root" && container._codecId.name === name) {
        found = container;
      }
    }
    return found;
  }

  #rootsByName(): Map<string, LoroContainer> {
    const out = new Map<string, LoroContainer>();
    for (const [cid, container] of this.#roots) {
      if (this.#isRootHidden(cid, container)) continue;
      if (container._codecId?.kind === "root") {
        out.set(container._codecId.name, container);
      }
    }
    return out;
  }

  setHideEmptyRootContainers(hide: boolean): void {
    this.#hideEmptyRoots = hide;
  }

  commit(options: CommitOptions = {}): void {
    this.#commit(options, false);
  }

  tryCommit(options: CommitOptions = {}): void {
    this.commit(options);
  }

  #commit(
    options: CommitOptions,
    preserveOptionsOnEmpty: boolean,
    replyTokenForSubscribers?: number,
    captureCallbackErrors = false,
  ): { readonly error: unknown } | undefined {
    if (this.#committing) return;
    const pending = this.#pending;
    if (pending === undefined || pending.operations.length === 0) {
      if (!preserveOptionsOnEmpty) this.#nextCommitOptions = {};
      return;
    }
    const mergedOptions: MutableCommitOptions = {
      ...this.#nextCommitOptions,
      ...options,
    };
    this.#nextCommitOptions = {};

    const isFirstCommit = !this.#seenCommittedPeers.has(pending.id.peer);
    if (isFirstCommit) this.#seenCommittedPeers.add(pending.id.peer);
    let firstError: unknown;
    let hasError = false;
    const capture = (fn: () => void): void => {
      try {
        fn();
      } catch (error) {
        if (!hasError) {
          firstError = error;
          hasError = true;
        }
      }
    };
    let localUpdateBytes: Uint8Array | undefined;
    let eventPayload:
      | {
          readonly origin: string;
          readonly from: readonly CodecId[];
          readonly to: readonly CodecId[];
          readonly changed: ReadonlySet<string>;
          readonly beforeValues: ReadonlyMap<string, unknown>;
          readonly preparedDiffs: ReadonlyMap<string, Diff>;
          readonly localInverse: LocalInverse | undefined;
          readonly undoneBy: number | undefined;
        }
      | undefined;

    this.#committing = true;
    try {
      const latestTimestamp = this.#greatestTimestampAt(pending.dependencies);
      const resolveTimestamp = (): bigint =>
        maxBigInt(
          latestTimestamp,
          numberToI64(
            mergedOptions.timestamp ?? (this.#recordTimestamp ? Date.now() / 1000 : 0),
          ),
        );
      const provisional: DecodedChange = {
        id: pending.id,
        dependencies: pending.dependencies,
        lamport: pending.lamport,
        timestamp: resolveTimestamp(),
        message: mergedOptions.message,
        operations: pending.operations,
      };
      const modifier = new ChangeModifier(mergedOptions);
      this.#preCommitRecord = { change: provisional, keys: pending.keys };
      try {
        for (const listener of [...this.#preCommitSubscribers]) {
          capture(() =>
            listener({
              changeMeta: publicChange(provisional),
              origin: mergedOptions.origin ?? "",
              modifier,
            }),
          );
        }
      } finally {
        this.#preCommitRecord = undefined;
      }

      const atomLength = pending.operationLength;
      const change: DecodedChange = {
        id: pending.id,
        dependencies: pending.dependencies,
        lamport: pending.lamport,
        timestamp: resolveTimestamp(),
        message: mergedOptions.message,
        operations: pending.operations,
      };
      this.#pending = undefined;
      const committedRecord: HistoryRecord = { change, keys: pending.keys };
      const previous = this.#mergeablePreviousRecord(change, this.#changeMergeInterval);
      let updateRecord = committedRecord;
      if (previous === undefined) {
        this.#setHistoryRecord(idKey(change.id), committedRecord, committedRecord);
      } else {
        const previousLength = changeLength(previous.change);
        updateRecord = appendHistoryRecord(previous, committedRecord, previousLength);
        this.#appendMergedHistoryRecord(previous, updateRecord, previousLength);
      }
      this.#nextCounter = change.id.counter + atomLength;
      if (this.#detached) {
        const checkoutVersion = this.#checkoutVersion ?? new VersionVector();
        checkoutVersion.set(change.id.peer, change.id.counter + atomLength);
        this.#checkoutVersion = checkoutVersion;
      }

      if (this.#localUpdateSubscribers.size > 0) {
        localUpdateBytes = this.#encodeUpdates([updateRecord]);
      }
      if (this.#hasEventSubscribers()) {
        const preparedDiffs = this.#recordedEventDiffs(pending);
        const localInverse =
          this.#undoSubscribers.size > 0
            ? this.#finalizePendingLocalInverse(pending, preparedDiffs)
            : undefined;
        eventPayload = {
          origin: mergedOptions.origin ?? "",
          from: pending.from,
          to: this.#frontiersCodec(),
          changed: pending.changedContainers,
          beforeValues: pending.beforeValues,
          preparedDiffs,
          localInverse,
          undoneBy: this.#activeUndoReplyToken,
        };
      }
    } finally {
      // Release committing guard before delivering post-commit callbacks (#1456).
      this.#committing = false;
    }

    if (isFirstCommit) {
      const peer = peerIdToString(pending.id.peer);
      for (const listener of [...this.#firstCommitSubscribers]) {
        capture(() => listener({ peer }));
      }
    }
    if (eventPayload !== undefined) {
      capture(() =>
        this.#emit(
          "local",
          eventPayload.origin,
          eventPayload.from,
          eventPayload.to,
          eventPayload.changed,
          eventPayload.beforeValues,
          eventPayload.preparedDiffs,
          eventPayload.localInverse,
          eventPayload.undoneBy,
          replyTokenForSubscribers,
        ),
      );
    }
    if (localUpdateBytes !== undefined) {
      for (const listener of [...this.#localUpdateSubscribers]) {
        capture(() => listener(localUpdateBytes.slice()));
      }
    }
    if (hasError) {
      if (captureCallbackErrors) return { error: firstError };
      throw firstError;
    }
    return undefined;
  }

  getPendingTxnLength(): number {
    return this.#pending?.operationLength ?? 0;
  }

  setNextCommitMessage(message: string): void {
    this.#nextCommitOptions = { ...this.#nextCommitOptions, message };
  }

  setNextCommitOrigin(origin: string): void {
    this.#nextCommitOptions = { ...this.#nextCommitOptions, origin };
  }

  setNextCommitTimestamp(timestamp: number): void {
    this.#nextCommitOptions = { ...this.#nextCommitOptions, timestamp };
  }

  setNextCommitOptions(options: CommitOptions): void {
    this.#nextCommitOptions = { ...options };
  }

  clearNextCommitOptions(): void {
    this.#nextCommitOptions = {};
  }

  export(mode: ExportMode): Uint8Array {
    if (typeof mode !== "object" || mode === null) {
      throw new TypeError("export mode must be an object");
    }
    if (mode.mode === "update") {
      if (mode.from !== undefined) {
        if (!(mode.from instanceof VersionVector)) {
          throw new TypeError("export update 'from' must be a VersionVector");
        }
        mode.from.length();
      }
      const from = mode.from ?? new VersionVector();
      this.#commit({}, true);
      const effectiveFrom = from.clone();
      effectiveFrom.merge(this.#shallowStartVersion);
      if (
        this.#deferredSnapshotHistory !== undefined &&
        effectiveFrom.compare(this.#shallowStartVersion) === 0
      ) {
        return this.#encodeDeferredUpdates();
      }
      const records = this.#recordsInVersionRange(effectiveFrom, this.#historyVersion());
      return this.#encodeUpdates(records);
    }
    if (mode.mode === "updates-in-range") {
      this.#commit({}, true);
      const records = this.#recordsInSpans(mode.spans);
      return this.#encodeUpdates(records);
    }
    if (mode.mode === "shallow-snapshot") {
      this.#commit({}, true);
      return this.#encodeShallowSnapshot(mode.frontiers);
    }
    if (mode.mode === "snapshot") {
      this.#commit({}, true);
      return this.#encodeSnapshot();
    }
    throw new TypeError(
      `unsupported export mode: ${String((mode as { mode?: unknown }).mode)}`,
    );
  }

  /**
   * Export remote updates received through import APIs and waiting for missing causal
   * dependencies.
   *
   * These are not uncommitted local operations. Ordinary snapshot and update exports
   * exclude remote pending updates. Returns `undefined` when none remain.
   *
   * Restore a snapshot first, then pass these bytes to ordinary `import()`. The
   * restored updates still wait until their real dependencies arrive; this cannot
   * reconstruct predecessors the document never received. Repeated imports are safe.
   *
   * This method is read-only: it does not consume pending updates, commit local
   * edits, or advance the applied version vector or frontiers. Ordinary snapshot
   * export can commit local edits.
   *
   * Persist snapshot and pending bytes as one consistent checkpoint. Coordinate
   * their collection and persistence with document mutations: the two export calls
   * are not an atomic API. Replace the previous checkpoint only after both exports
   * succeed. If either throws, keep the previous checkpoint; an error is not an empty
   * result. When a successful replacement has `pending: undefined`, remove the old
   * pending sidecar as part of that replacement instead of retaining stale bytes.
   *
   * This is a persistence primitive. Its result does not prove the document is
   * synced and does not authorize advancing a sync cursor or received checkpoint.
   *
   * @example
   * ```ts
   * import { LoroDoc } from "loro.js";
   *
   * const source = new LoroDoc();
   * source.setPeerId("1");
   * source.getText("text").insert(0, "base|");
   * const baseSnapshot = source.export({ mode: "snapshot" });
   * const beforeA = source.oplogVersion();
   * source.getText("text").insert(5, "A");
   * const a = source.export({ mode: "update", from: beforeA });
   * const beforeB = source.oplogVersion();
   * source.getText("text").insert(6, "B");
   * const b = source.export({ mode: "update", from: beforeB });
   *
   * const doc = new LoroDoc();
   * doc.import(baseSnapshot);
   * doc.import(b); // A is missing, so B stays pending.
   * // Coordinate checkpoint collection and storage with document mutations.
   * let savedCheckpoint = {
   *   snapshot: doc.export({ mode: "snapshot" }),
   *   pending: doc.exportPendingUpdates(),
   * };
   *
   * const restored = new LoroDoc();
   * restored.import(savedCheckpoint.snapshot);
   * if (savedCheckpoint.pending !== undefined) restored.import(savedCheckpoint.pending);
   * console.assert(restored.getText("text").toString() === "base|");
   * restored.import(a);
   * console.assert(restored.getText("text").toString() === "base|AB");
   *
   * savedCheckpoint = {
   *   snapshot: restored.export({ mode: "snapshot" }),
   *   pending: restored.exportPendingUpdates(),
   * };
   * console.assert(savedCheckpoint.pending === undefined);
   * // After both exports succeed, replace the checkpoint and remove its old pending sidecar.
   * ```
   */
  exportPendingUpdates(): Uint8Array | undefined {
    if (this.#pendingHistory.size === 0) return undefined;
    const covered = this.#historyVersion();
    const records: HistoryRecord[] = [];
    const pending = [...this.#pendingHistory.values()].sort(
      (left, right) =>
        compareIds(left.change.id, right.change.id) ||
        changeLength(right.change) - changeLength(left.change),
    );
    for (const record of pending) {
      const { change } = record;
      const end = change.id.counter + changeLength(change);
      const start = Math.max(change.id.counter, covered.get(change.id.peer) ?? 0);
      if (start >= end) continue;
      records.push({
        ...record,
        change: slicePendingChange(change, start - change.id.counter),
      });
      covered.set(change.id.peer, end);
    }
    if (records.length === 0) return undefined;
    return this.#encodeUpdates(
      records.sort(compareHistoryRecords).map(compactPendingRecordKeys),
    );
  }

  exportJsonUpdates(
    start?: VersionVectorInput,
    end?: VersionVectorInput,
    withPeerCompression = true,
  ): JsonSchema {
    if (start instanceof VersionVector) start.length();
    if (end instanceof VersionVector) end.length();
    const startVersion = new VersionVector(start);
    const hasEnd = end !== undefined && end !== null;
    const explicitEnd = hasEnd ? new VersionVector(end) : undefined;
    this.#commit({}, true);
    const endVersion = explicitEnd ?? this.#historyVersion();
    const records = this.#recordsInVersionRange(startVersion, endVersion);
    const startFrontiers = this.#frontiersForVersion(startVersion);
    return historyRecordsToJsonSchema(records, startFrontiers, withPeerCompression);
  }

  exportJsonInIdSpan(span: IdSpan): JsonChange[] {
    this.#commit({}, true);
    const records = this.#recordsInSpans([
      { id: { peer: span.peer, counter: span.counter }, len: span.length },
    ]);
    return historyRecordsToJsonSchema(records, [], false, false).changes;
  }

  importJsonUpdates(input: JsonSchema | string): ImportStatus {
    const parsed = typeof input === "string" ? (JSON.parse(input) as JsonSchema) : input;
    if (parsed.schema_version !== 1) {
      throw new TypeError(
        `unsupported JSON schema version ${String(parsed.schema_version)}`,
      );
    }
    const records = jsonSchemaToHistoryRecords(parsed);
    this.#commit({}, true);
    const { status, emit } = this.#atomically(() =>
      this.#importBlob(this.#encodeUpdates(records), true),
    );
    emit();
    return status;
  }

  import(bytes: Uint8Array): ImportStatus {
    this.#commit({}, true);
    const { status, emit } = this.#atomically(() => this.#importBlob(bytes));
    emit();
    return status;
  }

  #importBlob(
    bytes: Uint8Array,
    jsonLossy = false,
  ): { status: ImportStatus; emit: () => void } {
    const before = this.#frontiersCodec();
    const beforeVersion = this.#historyVersion();
    const parsed = decodeDocument(bytes);
    if (
      this.#deferredSnapshotHistory !== undefined &&
      parsed.mode !== EncodeMode.FastUpdates
    ) {
      this.#materializeDeferredHistory();
    }
    const imported: HistoryRecord[] = [];
    let integration: IntegrationResult = { added: [], pending: [] };
    let beforeValues = new Map<string, unknown>();
    let preparedDiffs = new Map<string, Diff>();
    let deferredChanged: Set<string> | undefined;
    let deferredStatus: ImportStatus | undefined;
    if (parsed.mode === EncodeMode.FastUpdates) {
      for (const blockBytes of decodeFastUpdatesBody(parsed.body)) {
        appendAll(imported, decodeHistoryRecordBlock(blockBytes));
      }
      const checked = this.#checkAndTrimIncoming(imported, jsonLossy);
      this.#validateParentLinksNoCycle(checked);
      this.#assertImportsNotOutdated(checked);
      integration = this.#integrateHistory(checked);
      if (integration.hasDepsBeforeShallowRoot) {
        throw new Error(OUTDATED_IMPORT_ERROR);
      }
      this.#validateImportedOps(integration.added);
      const { added } = integration;
      if (added.length === 0 && !this.#detached) {
        this.#materializePendingRoots(checked, integration.pending);
      }
      if (added.length > 0 && !this.#detached) {
        ({ beforeValues, preparedDiffs } = this.#applySnapshotImportRecords(
          added,
          beforeVersion,
        ));
      }
    } else {
      const snapshot = decodeFastSnapshotBody(parsed.body);
      const oplogEntries = decodeSstable(snapshot.oplog.slice());
      const {
        startVersion: encodedStartVersion,
        startFrontiers: encodedStartFrontiers,
        endVersion: encodedEndVersion,
        endFrontiers: encodedEndFrontiers,
      } = parseOplogSstable(oplogEntries, { decodeEndFrontiers: true });

      const initializeFromSnapshot =
        !this.#detached &&
        this.#history.size === 0 &&
        this.#deferredSnapshotHistory === undefined &&
        this.#shallowRootStore === undefined;
      const isShallowSnapshot = snapshot.shallowRootState.length > 0;
      if (
        !isShallowSnapshot &&
        ((encodedStartVersion !== undefined && encodedStartVersion.length() > 0) ||
          (encodedStartFrontiers !== undefined && encodedStartFrontiers.length > 0))
      ) {
        throw new Error("Decode data corruption: shallow snapshot root state is missing");
      }
      if (
        !initializeFromSnapshot &&
        encodedStartVersion !== undefined &&
        !versionIncludes(beforeVersion, encodedStartVersion)
      ) {
        throw new Error(OUTDATED_IMPORT_ERROR);
      }
      const savedPending =
        initializeFromSnapshot && this.#pendingHistory.size > 0
          ? [...this.#pendingHistory.values()]
          : undefined;
      if (savedPending !== undefined) {
        this.#pendingHistory.clear();
      }
      let shallowRoot =
        initializeFromSnapshot && isShallowSnapshot
          ? decodeShallowRootMetadata(
              snapshot.shallowRootState.slice(),
              encodedStartVersion,
              encodedStartFrontiers,
              true,
            )
          : undefined;
      if (shallowRoot !== undefined) {
        if (
          snapshot.state.length === 0 &&
          (shallowRoot.rootStore.kind !== "sstable" ||
            shallowRoot.rootStore.frontiers === undefined)
        ) {
          throw new Error("decode_snapshot: shallow root frontiers are missing");
        }
        validateShallowSnapshotMetadata(
          oplogEntries,
          shallowRoot.startVersion,
          shallowRoot.rootFrontiers,
        );
      }
      const canonicalStartMetadata =
        shallowRoot !== undefined
          ? encodedStartVersion !== undefined && encodedStartFrontiers !== undefined
          : !isShallowSnapshot &&
            encodedStartVersion === undefined &&
            encodedStartFrontiers === undefined;

      const canUseLazyState =
        initializeFromSnapshot &&
        savedPending === undefined &&
        !this.#detached &&
        !isShallowSnapshot &&
        canonicalStartMetadata &&
        encodedEndVersion !== undefined &&
        encodedEndFrontiers !== undefined &&
        !this.#hasEventSubscribers();
      const lazyCounters = new SnapshotCounters();
      const lazyStateStore = canUseLazyState
        ? decodeLazyStateSnapshotStore(
            snapshot.state.slice(),
            undefined,
            ({ id, wrapper }) => lazyCounters.set(id, wrapper.state),
          )
        : undefined;
      let stateStore = !initializeFromSnapshot
        ? undefined
        : lazyStateStore?.kind === "sstable"
          ? undefined
          : decodeStateSnapshotStore(snapshot.state);
      if (initializeFromSnapshot) {
        const rootCounters = new SnapshotCounters(shallowRoot?.rootStore);
        const counters =
          stateStore === undefined ? lazyCounters : new SnapshotCounters(stateStore);
        counters.read(oplogEntries, rootCounters, shallowRoot?.rootVersion, function* () {
          for (const entry of oplogEntries) {
            if (entry.key.length === 12) {
              for (const record of readValidatedChangeBlock(entry)) yield record.change;
            }
          }
        });
        if (shallowRoot !== undefined) {
          shallowRoot = {
            ...shallowRoot,
            rootStore: rootCounters.restore(shallowRoot.rootStore),
          };
        }
        if (stateStore !== undefined) stateStore = counters.restore(stateStore);
      }
      const rootStore = shallowRoot?.rootStore;
      const rootEntries =
        rootStore !== undefined && stateStore?.kind === "sstable"
          ? stateStoreEntriesByKey(rootStore)
          : undefined;
      const hydratedStore =
        stateStore === undefined
          ? undefined
          : rootStore === undefined
            ? stateStore
            : mergeStateSnapshotStores(rootStore, stateStore, rootEntries);
      if (
        shallowRoot !== undefined &&
        encodedEndVersion !== undefined &&
        !versionIncludes(encodedEndVersion, shallowRoot.rootVersion)
      ) {
        throw new Error("shallow snapshot root version exceeds its end version");
      }
      const canDeferHistory =
        initializeFromSnapshot &&
        savedPending === undefined &&
        !this.#detached &&
        canonicalStartMetadata &&
        encodedEndVersion !== undefined &&
        encodedEndFrontiers !== undefined &&
        (lazyStateStore?.kind === "sstable" ||
          (stateStore?.kind === "sstable" && hydratedStore?.kind === "sstable"));

      if (canDeferHistory) {
        const endVersion = encodedEndVersion!;
        const endFrontiers = encodedEndFrontiers!;
        const validatedBlocks = this.#validateDeferredFrontierBlocks(
          oplogEntries,
          endVersion,
          endFrontiers,
        );
        this.#installShallowRoot(shallowRoot, rootEntries);
        if (lazyStateStore?.kind === "sstable") {
          this.#deferredSnapshotState = {
            store: lazyStateStore,
            version: endVersion,
            counters: lazyCounters,
            hydratedContainers: new Set(),
            hydratingContainers: new Set(),
            containerDepths: new Map(),
            dirtyContainers: new Set(),
            deletedContainers: new Map(),
          };
          deferredChanged = new Set(lazyStateStore.roots.map(formatContainerId));
          for (const root of lazyStateStore.roots) this.#getOrCreateContainer(root);
        } else {
          if (hydratedStore?.kind !== "sstable") {
            throw new Error("deferred snapshot state must be an SSTable");
          }
          deferredChanged = new Set(
            hydratedStore.containers.map(({ id }) => formatContainerId(id)),
          );
          if (this.#hasEventSubscribers()) {
            beforeValues = this.#captureContainerEventValues(deferredChanged);
          }
          this.#hydrateState(hydratedStore, endVersion);
        }
        this.#deferredSnapshotHistory = {
          entries: oplogEntries,
          validatedBlocks,
          endVersion,
          frontiers: endFrontiers.map((id) => ({ ...id })),
          operationCount: versionDistance(
            shallowRoot?.startVersion ?? this.#shallowStartVersion,
            endVersion,
          ),
        };
        this.#historyFrontiers = new Map(
          endFrontiers.map((id) => [idKey(id), { ...id }] as const),
        );
        for (const { peer } of endVersion._codecEntriesUnsorted()) {
          this.#seenCommittedPeers.add(peer);
        }
        deferredStatus = importStatusBetweenVersions(
          beforeVersion,
          shallowRoot?.startVersion ?? this.#shallowStartVersion,
          endVersion,
        );
      } else {
        for (const entry of oplogEntries) {
          if (entry.key.length === 12)
            appendAll(imported, readValidatedChangeBlock(entry));
        }
        this.#installShallowRoot(shallowRoot, rootEntries);
        if (!initializeFromSnapshot) {
          const checked = this.#checkAndTrimIncoming(imported, jsonLossy);
          this.#validateParentLinksNoCycle(checked);
          this.#assertImportsNotOutdated(checked);
          imported.length = 0;
          appendAll(imported, checked);
        }
        integration = this.#integrateHistory(imported, 0n, !initializeFromSnapshot);
        if (integration.hasDepsBeforeShallowRoot) {
          throw new Error(OUTDATED_IMPORT_ERROR);
        }
        // Like Rust, a snapshot that initializes an empty document is not
        // validated op by op.
        if (!initializeFromSnapshot) this.#validateImportedOps(integration.added);
        if (!this.#detached && initializeFromSnapshot) {
          if (this.#hasEventSubscribers()) {
            beforeValues = this.#captureEventValues(integration.added);
          }
          // Containers that only exist in the snapshot's state (for example
          // the shallow root) changed as well.
          for (const store of [rootStore, hydratedStore]) {
            if (store?.kind !== "sstable") continue;
            deferredChanged ??= changedContainerIds(integration.added);
            for (const { id } of store.containers)
              deferredChanged.add(formatContainerId(id));
          }
          if (rootStore !== undefined && stateStore!.kind === "empty") {
            this.#rebuildFromHistory();
          } else {
            this.#hydrateState(hydratedStore!, this.#historyVersion());
          }
          if (savedPending !== undefined) {
            const snapshotVersion = this.#historyVersion();
            const checkedPending = this.#checkAndTrimIncoming(savedPending, jsonLossy);
            this.#validateParentLinksNoCycle(checkedPending);
            this.#assertImportsNotOutdated(checkedPending);
            const pendingIntegration = this.#integrateHistory(checkedPending);
            if (pendingIntegration.hasDepsBeforeShallowRoot) {
              throw new Error(OUTDATED_IMPORT_ERROR);
            }
            this.#validateImportedOps(pendingIntegration.added);
            if (pendingIntegration.added.length === 0) {
              this.#materializePendingRoots(checkedPending, pendingIntegration.pending);
            } else {
              this.#prepareSnapshotImport(pendingIntegration.added, snapshotVersion);
              this.#applyRecords(pendingIntegration.added);
              for (const id of changedContainerIds(pendingIntegration.added)) {
                deferredChanged?.add(id);
              }
            }
            integration = {
              added: [...integration.added, ...pendingIntegration.added],
              pending: pendingIntegration.pending,
            };
          }
        } else if (!this.#detached && integration.added.length === 0) {
          this.#materializePendingRoots(imported, integration.pending);
        } else if (!this.#detached && integration.added.length > 0) {
          ({ beforeValues, preparedDiffs } = this.#applySnapshotImportRecords(
            integration.added,
            beforeVersion,
          ));
        }
      }
    }
    this.#nextCounter = this.oplogVersion().get(this.#peer) ?? 0;
    const changed = this.#detached
      ? new Set<string>()
      : (deferredChanged ??
        new Set(
          integration.added.flatMap(({ change }) =>
            change.operations.map((op) => formatContainerId(op.container)),
          ),
        ));
    const after = this.#frontiersCodec();
    return {
      status: deferredStatus ?? importStatus(integration.added, integration.pending),
      emit: () =>
        this.#emit(
          "import",
          undefined,
          before,
          after,
          changed,
          beforeValues,
          preparedDiffs,
        ),
    };
  }

  /**
   * Imports a batch of blobs. Independent per-blob validation failures retain
   * valid blobs and emit their events before rethrowing; a failed closing
   * checkout or state application rolls back the entire batch with no events.
   */
  importBatch(blobs: readonly Uint8Array[]): ImportStatus {
    if (blobs.length === 0) return { success: new Map(), pending: null };
    if (blobs.length === 1) return this.import(blobs[0]!);
    const decoded = blobs.map((blob, index) => ({
      index,
      data: this.#decodeImportData(decodeDocument(blob)),
    }));
    this.#commit({}, true);
    const { detail, lastError, emit } = this.#runBatchImport(
      decoded,
      new Array<ImportBlobOutcome | undefined>(blobs.length),
    );
    if (detail.rollbackError !== null) {
      throw new Error(detail.rollbackError);
    }
    emit();
    if (lastError !== undefined) {
      throw lastError;
    }
    return detail.status;
  }

  /** Imports a batch and reports the outcome of each blob individually. */
  importBatchDetailed(blobs: readonly Uint8Array[]): ImportBatchDetail {
    if (blobs.length === 0) {
      return {
        blobs: [],
        status: { success: new Map(), pending: this.#pendingStatusOrNull() },
        rollbackError: null,
      };
    }
    if (blobs.length === 1) {
      this.#commit({}, true);
      let imported: { status: ImportStatus; emit: () => void };
      try {
        imported = this.#atomically(() => this.#importBlob(blobs[0]!));
      } catch (error) {
        return {
          blobs: [{ type: "failed", error: errorMessage(error) }],
          status: { success: new Map(), pending: this.#pendingStatusOrNull() },
          rollbackError: null,
        };
      }
      imported.emit();
      return {
        blobs: [{ type: "imported", status: imported.status }],
        status: {
          success: imported.status.success,
          pending: this.#pendingStatusOrNull(),
        },
        rollbackError: null,
      };
    }
    const outcomes = new Array<ImportBlobOutcome | undefined>(blobs.length);
    const decoded: { index: number; data: DecodedImportData }[] = [];
    for (let index = 0; index < blobs.length; index += 1) {
      try {
        decoded.push({
          index,
          data: this.#decodeImportData(decodeDocument(blobs[index]!)),
        });
      } catch (error) {
        outcomes[index] = { type: "failed", error: errorMessage(error) };
      }
    }
    if (decoded.length === 0) {
      return {
        blobs: outcomes.map((outcome) => outcome!),
        status: { success: new Map(), pending: this.#pendingStatusOrNull() },
        rollbackError: null,
      };
    }
    this.#commit({}, true);
    const { detail, emit } = this.#runBatchImport(decoded, outcomes);
    if (detail.rollbackError === null) emit();
    return detail;
  }

  #pendingStatusOrNull(): Map<PeerID, { start: number; end: number }> | null {
    const pending = historySpans([...this.#pendingHistory.values()]);
    return pending.size === 0 ? null : pending;
  }

  #runBatchImport(
    entries: readonly { readonly index: number; readonly data: DecodedImportData }[],
    outcomes: (ImportBlobOutcome | undefined)[],
  ): { detail: ImportBatchDetail; lastError: unknown; emit: () => void } {
    this.#materializeDeferredHistory();
    const before = this.#frontiersCodec();
    const beforeVersion = this.#historyVersion();
    const modeRank = (data: DecodedImportData): number =>
      data.mode === EncodeMode.FastUpdates
        ? 2
        : data.snapshot !== undefined && data.snapshot.shallowRootState.length > 0
          ? 1
          : 0;
    const ordered = [...entries].sort((left, right) => {
      const lr = modeRank(left.data);
      const rr = modeRank(right.data);
      if (lr !== rr) return lr - rr;
      if (lr === 1 && left.data.shallowPrefix !== right.data.shallowPrefix) {
        return left.data.shallowPrefix - right.data.shallowPrefix;
      }
      return right.data.changeCount - left.data.changeCount;
    });

    const batchSaved = this.#beginImportScope();
    let canBootstrap =
      !this.#detached &&
      this.#history.size === 0 &&
      this.#deferredSnapshotHistory === undefined &&
      this.#shallowRootStore === undefined;
    const savedPending =
      canBootstrap && this.#pendingHistory.size > 0
        ? [...this.#pendingHistory.values()]
        : undefined;
    let bootstrapSeed:
      | {
          readonly data: DecodedImportData;
          readonly seedState: StateSnapshotStore;
          readonly rootStore: StateSnapshotStore | undefined;
          readonly rootEntries: Map<string, StateSnapshotContainerEntry> | undefined;
          readonly snapshotVersion: VersionVector;
        }
      | undefined;
    const batchSuccess = new Map<PeerID, { start: number; end: number }>();
    const allAdded: HistoryRecord[] = [];
    const nonSeedAdded: HistoryRecord[] = [];
    const importedForRoots: HistoryRecord[] = [];
    const importedIndices: number[] = [];
    let lastError: unknown;

    const mergeSuccess = (spanMap: Map<PeerID, { start: number; end: number }>): void => {
      for (const [peer, span] of spanMap) {
        const current = batchSuccess.get(peer);
        batchSuccess.set(
          peer,
          current === undefined
            ? { start: span.start, end: span.end }
            : {
                start: Math.min(current.start, span.start),
                end: Math.max(current.end, span.end),
              },
        );
      }
    };

    const queue = [...ordered];
    let unchecked = queue.length;
    while (queue.length > 0) {
      const item = queue.shift()!;
      const isSnapshot = item.data.snapshot !== undefined;
      const isBootstrap = canBootstrap && isSnapshot;
      if (unchecked > 0) {
        unchecked -= 1;
        if (
          !isBootstrap &&
          item.data.snapshot !== undefined &&
          item.data.snapshot.shallowRootState.length > 0 &&
          item.data.startVersion !== undefined &&
          !versionIncludes(this.#historyVersion(), item.data.startVersion)
        ) {
          queue.push(item);
          continue;
        }
      }

      const blobSaved = this.#beginImportScope();
      try {
        if (isBootstrap) {
          const snapshot = item.data.snapshot!;
          const isShallow = snapshot.shallowRootState.length > 0;
          if (
            !isShallow &&
            ((item.data.startVersion !== undefined &&
              item.data.startVersion.length() > 0) ||
              (item.data.startFrontiers !== undefined &&
                item.data.startFrontiers.length > 0))
          ) {
            throw new Error(
              "Decode data corruption: shallow snapshot root state is missing",
            );
          }
          let shallowRoot = isShallow
            ? decodeShallowRootMetadata(
                snapshot.shallowRootState,
                item.data.startVersion,
                item.data.startFrontiers,
                true,
              )
            : undefined;
          if (shallowRoot !== undefined) {
            if (
              snapshot.state.length === 0 &&
              (shallowRoot.rootStore.kind !== "sstable" ||
                shallowRoot.rootStore.frontiers === undefined)
            ) {
              throw new Error("decode_snapshot: shallow root frontiers are missing");
            }
            validateShallowSnapshotMetadata(
              item.data.oplogEntries!,
              shallowRoot.startVersion,
              shallowRoot.rootFrontiers,
            );
          }
          let seedState = decodeStateSnapshotStore(snapshot.state);
          const rootCounters = new SnapshotCounters(shallowRoot?.rootStore);
          const counters = new SnapshotCounters(seedState);
          counters.read(
            item.data.oplogEntries!,
            rootCounters,
            shallowRoot?.rootVersion,
            () => item.data.records.map(({ change }) => change),
          );
          if (shallowRoot !== undefined) {
            shallowRoot = {
              ...shallowRoot,
              rootStore: rootCounters.restore(shallowRoot.rootStore),
            };
          }
          seedState = counters.restore(seedState);
          const rootStore = shallowRoot?.rootStore;
          const rootEntries =
            rootStore !== undefined && seedState.kind === "sstable"
              ? stateStoreEntriesByKey(rootStore)
              : undefined;
          if (
            shallowRoot !== undefined &&
            item.data.endVersion !== undefined &&
            !versionIncludes(item.data.endVersion, shallowRoot.rootVersion)
          ) {
            throw new Error("shallow snapshot root version exceeds its end version");
          }
          if (savedPending !== undefined) this.#pendingHistory.clear();
          this.#installShallowRoot(shallowRoot, rootEntries);
          const integration = this.#integrateHistory(item.data.records, 0n, false);
          if (integration.hasDepsBeforeShallowRoot) {
            throw new Error(OUTDATED_IMPORT_ERROR);
          }
          const snapshotVersion =
            item.data.endVersion?.clone() ??
            historyVersionForRecords(item.data.records, item.data.startVersion);
          const blobStatus = importStatus(integration.added, integration.pending);
          this.#commitImportScope(blobSaved);
          bootstrapSeed = {
            data: item.data,
            seedState,
            rootStore,
            rootEntries,
            snapshotVersion,
          };
          canBootstrap = false;
          appendAll(allAdded, integration.added.map(cloneHistoryRecord));
          appendAll(importedForRoots, item.data.records);
          mergeSuccess(blobStatus.success);
          if (blobStatus.success.size > 0) unchecked = queue.length;
          outcomes[item.index] = { type: "imported", status: blobStatus };
          importedIndices.push(item.index);
        } else {
          if (
            item.data.snapshot !== undefined &&
            item.data.startVersion !== undefined &&
            !versionIncludes(this.#historyVersion(), item.data.startVersion)
          ) {
            throw new Error(OUTDATED_IMPORT_ERROR);
          }
          const checked = this.#checkAndTrimIncoming(item.data.records, false);
          this.#validateParentLinksNoCycle(checked);
          this.#assertImportsNotOutdated(checked);
          const integration = this.#integrateHistory(checked);
          if (integration.hasDepsBeforeShallowRoot) {
            throw new Error(OUTDATED_IMPORT_ERROR);
          }
          const blobStatus = importStatus(integration.added, integration.pending);
          this.#commitImportScope(blobSaved);
          if (
            canBootstrap &&
            (queue.length === 0 || queue[0]!.data.snapshot === undefined)
          ) {
            canBootstrap = false;
          }
          appendAll(allAdded, integration.added.map(cloneHistoryRecord));
          appendAll(nonSeedAdded, integration.added.map(cloneHistoryRecord));
          appendAll(importedForRoots, checked);
          mergeSuccess(blobStatus.success);
          if (blobStatus.success.size > 0) unchecked = queue.length;
          outcomes[item.index] = { type: "imported", status: blobStatus };
          importedIndices.push(item.index);
        }
      } catch (error) {
        this.#rollbackImportScope(blobSaved);
        if (
          isBootstrap &&
          (queue.length === 0 || queue[0]!.data.snapshot === undefined)
        ) {
          canBootstrap = false;
        }
        outcomes[item.index] = { type: "failed", error: errorMessage(error) };
        lastError = error;
      }
    }

    let beforeValues = new Map<string, unknown>();
    let preparedDiffs = new Map<string, Diff>();
    const changed = new Set<string>();
    try {
      if (bootstrapSeed !== undefined && savedPending !== undefined) {
        const checkedPending = this.#checkAndTrimIncoming(savedPending, false);
        this.#validateParentLinksNoCycle(checkedPending);
        this.#assertImportsNotOutdated(checkedPending);
        const pendingIntegration = this.#integrateHistory(checkedPending);
        if (pendingIntegration.hasDepsBeforeShallowRoot) {
          throw new Error(OUTDATED_IMPORT_ERROR);
        }
        appendAll(allAdded, pendingIntegration.added);
        appendAll(nonSeedAdded, pendingIntegration.added);
        appendAll(importedForRoots, checkedPending);
        mergeSuccess(historySpans(pendingIntegration.added));
      }
      this.#validateImportedOps(nonSeedAdded);
      if (!this.#detached) {
        if (bootstrapSeed !== undefined) {
          if (this.#hasEventSubscribers()) {
            beforeValues = this.#captureEventValues(allAdded);
          }
          for (const store of [bootstrapSeed.rootStore, bootstrapSeed.seedState]) {
            if (store?.kind !== "sstable") continue;
            for (const { id } of store.containers) changed.add(formatContainerId(id));
          }
          const { seedState, rootStore, rootEntries, snapshotVersion } = bootstrapSeed;
          if (rootStore !== undefined && seedState.kind === "empty") {
            this.#rebuildFromHistory();
          } else {
            this.#hydrateState(
              rootStore === undefined
                ? seedState
                : mergeStateSnapshotStores(rootStore, seedState, rootEntries),
              snapshotVersion,
            );
            const forwardRecords = this.#recordsInVersionRange(
              snapshotVersion,
              this.#historyVersion(),
            );
            this.#prepareSnapshotImport(forwardRecords, snapshotVersion);
            this.#applyRecords(forwardRecords);
          }
        } else if (allAdded.length === 0) {
          this.#materializePendingRoots(importedForRoots, [
            ...this.#pendingHistory.values(),
          ]);
        } else {
          ({ beforeValues, preparedDiffs } = this.#applySnapshotImportRecords(
            allAdded,
            beforeVersion,
          ));
        }
        for (const id of changedContainerIds(allAdded)) changed.add(id);
      }
      this.#nextCounter = this.oplogVersion().get(this.#peer) ?? 0;
      this.#commitImportScope(batchSaved);
    } catch (error) {
      this.#rollbackImportScope(batchSaved);
      for (const idx of importedIndices) outcomes[idx] = { type: "rolledBack" };
      return {
        detail: {
          blobs: outcomes.map((outcome) => outcome!),
          status: { success: new Map(), pending: this.#pendingStatusOrNull() },
          rollbackError: errorMessage(error),
        },
        lastError: error,
        emit: () => {},
      };
    }

    const after = this.#frontiersCodec();
    return {
      detail: {
        blobs: outcomes.map((outcome) => outcome!),
        status: { success: batchSuccess, pending: this.#pendingStatusOrNull() },
        rollbackError: null,
      },
      lastError,
      emit: () =>
        this.#emit(
          "import",
          "checkout",
          before,
          after,
          changed,
          beforeValues,
          preparedDiffs,
        ),
    };
  }

  importUpdateBatch(blobs: readonly Uint8Array[]): ImportStatus {
    return this.importBatch(blobs);
  }

  toJSON(): Record<string, unknown> {
    const output: Record<string, unknown> = {};
    for (const [name, container] of this.#rootsByName()) {
      const value = container.toJSON();
      if (this.#hideEmptyRoots && isEmptyJson(value)) continue;
      output[name] = value;
    }
    return output;
  }

  toContainerTree<A extends [options?: DocumentContainerTreeOptions]>(
    ...args: A
  ): DocumentContainerTree<A[0]> {
    return documentToContainerTree(
      this.#visibleRoots(),
      this.#hideEmptyRoots,
      args[0],
    ) as DocumentContainerTree<A[0]>;
  }

  toContainerTreeJson(options?: DocumentContainerTreeOptions): string {
    return documentToContainerTreeJson(
      this.#visibleRoots(),
      this.#hideEmptyRoots,
      options,
    );
  }

  toJsonWithReplacer(
    replacer: (
      key: string | number,
      value: Value | Container,
    ) => Value | Container | undefined,
  ): unknown {
    const processed = new Set<ContainerID>();
    const run = (value: unknown): unknown => {
      if (Array.isArray(value)) {
        return value.flatMap((item, index) => {
          const next = visit(index, item);
          return next === undefined ? [] : [next];
        });
      }
      if (typeof value === "object" && value !== null && !(value instanceof Uint8Array)) {
        return Object.fromEntries(
          Object.entries(value).flatMap(([key, item]) => {
            const next = visit(key, item);
            return next === undefined ? [] : [[key, next]];
          }),
        );
      }
      return value;
    };
    const visit = (key: string | number, value: unknown): unknown => {
      if (
        typeof value === "string" &&
        isContainerId(value) &&
        !processed.has(value as ContainerID)
      ) {
        const id = value as ContainerID;
        processed.add(id);
        const container = this.getContainerById(id);
        if (container === undefined)
          throw new RangeError(`container ${id} does not exist`);
        const replaced = replacer(key, container);
        if (replaced === container) return run(container.getShallowValue());
        if (isContainer(replaced)) {
          throw new TypeError("replacer cannot substitute a different container");
        }
        return replaced === undefined ? undefined : run(replaced);
      }
      if (typeof value === "object" && value !== null && !(value instanceof Uint8Array)) {
        return run(value);
      }
      const replaced = replacer(key, value as Value);
      if (isContainer(replaced)) {
        throw new TypeError("replacer cannot introduce a container");
      }
      return replaced;
    };
    return run(this.getShallowValue());
  }

  diff(from: Frontiers, to: Frontiers, forJson: false): [ContainerID, Diff][];
  diff(from: Frontiers, to: Frontiers, forJson?: true): [ContainerID, JsonDiff][];
  diff(from: Frontiers, to: Frontiers, forJson = true): [ContainerID, Diff | JsonDiff][] {
    return this.#diffWithHook(from, to, forJson);
  }

  #diffWithHook(
    from: Frontiers,
    to: Frontiers,
    forJson: boolean,
    onAtFrom?: () => void,
    onAtTo?: (diffs: [ContainerID, Diff][]) => void,
  ): [ContainerID, Diff | JsonDiff][] {
    this.#commit({}, true);
    const fromVersion = this.#versionForExistingFrontiers(from);
    const toVersion = this.#versionForExistingFrontiers(to);
    this.#assertVersionNotBeforeShallowRoot(fromVersion);
    this.#assertVersionNotBeforeShallowRoot(toVersion);
    if (fromVersion.compare(toVersion) === 0) return [];
    const restoreVersion = this.version();
    const allCurrentToFromForward = this.#recordsInVersionRange(
      restoreVersion,
      fromVersion,
    );
    const allCurrentToFromRetreat = this.#recordsInVersionRange(
      fromVersion,
      restoreVersion,
    );
    const allForwardRecords = this.#recordsInVersionRange(fromVersion, toVersion);
    const allRetreatRecords = this.#recordsInVersionRange(toVersion, fromVersion);
    const rebuilds = this.#prepareSnapshotTransition(
      [
        ...allCurrentToFromRetreat,
        ...allCurrentToFromForward,
        ...allRetreatRecords,
        ...allForwardRecords,
      ],
      restoreVersion,
    );
    const currentToFromForward = this.#filterContainerRecords(
      allCurrentToFromForward,
      rebuilds,
      false,
    );
    const currentToFromRetreat = this.#filterContainerRecords(
      allCurrentToFromRetreat,
      rebuilds,
      false,
    );
    const forwardRecords = this.#filterContainerRecords(
      allForwardRecords,
      rebuilds,
      false,
    );
    const retreatRecords = this.#filterContainerRecords(
      allRetreatRecords,
      rebuilds,
      false,
    );
    const useIncrementalTransition =
      this.#canTransitionRecords([...currentToFromRetreat, ...currentToFromForward]) &&
      this.#canTransitionRecords([...retreatRecords, ...forwardRecords]);
    let materializedVersion = restoreVersion;
    let failed = false;
    try {
      // Applying the forward records directly would insert again the sequence
      // elements that an earlier checkout left hidden in the state.
      const rebuildFrom =
        !useIncrementalTransition &&
        retreatRecords.length === 0 &&
        hasMaterializedSequenceInsertions(forwardRecords, this.#containers);
      if (rebuildFrom || materializedVersion.compare(fromVersion) !== 0) {
        if (useIncrementalTransition) {
          this.#applyVersionTransition(
            currentToFromRetreat,
            currentToFromForward,
            fromVersion,
          );
          this.#moveSnapshotStates(
            allCurrentToFromRetreat,
            allCurrentToFromForward,
            fromVersion,
            rebuilds,
          );
        } else {
          this.#rebuildFromHistory(fromVersion);
        }
        materializedVersion = fromVersion;
      }
      onAtFrom?.();
      const changed = changedContainerIds([...allForwardRecords, ...allRetreatRecords]);
      let before = new Map<string, unknown>();
      let calculated = new Map<string, Diff>();
      let mapKeysAtFrom = new Map<string, Set<string>>();
      let mapKeysAtTo = new Map<string, Set<string>>();
      if (useIncrementalTransition || retreatRecords.length === 0) {
        const recording: EventRecording = {
          beforeValues: new Map(),
          eventStates: new Map(),
        };
        const plan = this.#planSnapshotStates(
          allRetreatRecords,
          allForwardRecords,
          rebuilds,
          true,
        );
        const wholeBefore = this.#snapshotStateValues(plan);
        if (useIncrementalTransition) {
          this.#applyVersionTransition(
            retreatRecords,
            forwardRecords,
            toVersion,
            recording,
          );
        } else {
          this.#applyRecords(forwardRecords, recording);
        }
        this.#applySnapshotStates(
          plan,
          allRetreatRecords,
          allForwardRecords,
          toVersion,
          recording,
        );
        before = recording.beforeValues;
        calculated = this.#recordedEventDiffs(recording, true);
        for (const [key, value] of wholeBefore) {
          before.set(key, value);
          calculated.delete(key);
        }
      } else {
        before = this.#captureContainerEventValues(changed);
        mapKeysAtFrom = this.#captureMapKeys(changed);
        this.#rebuildFromHistory(toVersion);
        mapKeysAtTo = this.#captureMapKeys(changed);
      }
      materializedVersion = toVersion;
      const hiddenNodes = new Map<LoroTree, Map<string, boolean>>();
      const entries = [...changed]
        .flatMap((id) => {
          const container = this.#containers.get(id);
          // As in Rust, a container that is not reachable at `to` (deleted,
          // under a deleted tree node, or a hidden mergeable child) has no entry.
          // An undo or a revert still edits a mergeable child that its key no
          // longer shows: the key can show it again, with the state left there
          // (Rust's `DocState::event_target`). The same holds for an undo and what
          // is below a deleted tree node; Rust 1.21.4 loses those edits.
          // Unknown containers produce Diff::Unknown, which WASM omits.
          return container === undefined ||
            container instanceof LoroUnknown ||
            !(
              this.#isReachable(container, hiddenNodes) ||
              (this.#changesOnlyDiff && this.#keepsEditsWhileHidden(container, toVersion))
            )
            ? []
            : [container];
        })
        .sort((left, right) => containerDepth(left) - containerDepth(right))
        .flatMap((container) => {
          const diff =
            calculated.get(container.id) ??
            containerDiff(container, before.get(container.id), {
              from: mapKeysAtFrom.get(container.id),
              to: mapKeysAtTo.get(container.id),
            });
          return isEmptyContainerDiff(diff) ? [] : [[container.id, diff] as const];
        });
      const undoRead = this.#undoHistoryRead;
      undoRead?.onAtTo();
      if (undoRead !== undefined && !this.#changesOnlyDiff) {
        // Edits of a hidden container move the positions an undo step uses
        // once the container is back.
        for (const id of changed) {
          const container = this.#containers.get(id);
          if (container === undefined || container instanceof LoroUnknown) continue;
          if (this.#isReachable(container, hiddenNodes)) continue;
          const recovery = this.#containerRecovery(container.id);
          if (recovery === ContainerRecovery.Recreated) continue;
          const diff =
            calculated.get(id) ??
            containerDiff(container, before.get(id), {
              from: mapKeysAtFrom.get(id),
              to: mapKeysAtTo.get(id),
            });
          if (!isEmptyContainerDiff(diff)) {
            undoRead.hidden.set(container.id, {
              diff: stripUnknownFromDiff(diff),
              originalOnly: recovery === ContainerRecovery.Movable,
            });
          }
        }
      }
      const completed = this.#completeDiffEntries(
        entries,
        fromVersion,
        this.#changesOnlyDiff,
        false,
        undoRead?.kept,
      );
      const result = completed.map(
        ([id, diff]) =>
          [id, forJson ? diffForJson(diff) : stripUnknownFromDiff(diff)] as [
            ContainerID,
            Diff | JsonDiff,
          ],
      );
      if (!forJson && onAtTo !== undefined) {
        onAtTo(result as [ContainerID, Diff][]);
      }
      return result;
    } catch (error) {
      failed = true;
      throw error;
    } finally {
      // A failure, including one while moving back, restores the state at
      // `restoreVersion` with a full rebuild. The containers that the moves
      // touched were prepared at `restoreVersion`, and a full rebuild leaves
      // no hydrated sequence, so that version is what the rest reflects.
      try {
        if (failed) {
          this.#rebuildFromHistory(restoreVersion);
        } else if (materializedVersion.compare(restoreVersion) !== 0) {
          if (useIncrementalTransition) {
            if (materializedVersion.compare(toVersion) === 0) {
              this.#applyVersionTransition(forwardRecords, retreatRecords, fromVersion);
              this.#moveSnapshotStates(
                allForwardRecords,
                allRetreatRecords,
                fromVersion,
                rebuilds,
              );
              materializedVersion = fromVersion;
            }
            if (materializedVersion.compare(restoreVersion) !== 0) {
              this.#applyVersionTransition(
                currentToFromForward,
                currentToFromRetreat,
                restoreVersion,
              );
              this.#moveSnapshotStates(
                allCurrentToFromForward,
                allCurrentToFromRetreat,
                restoreVersion,
                rebuilds,
              );
            }
          } else {
            this.#rebuildFromHistory(restoreVersion);
          }
        }
      } catch (restoreError) {
        if (!failed) this.#rebuildFromHistory(restoreVersion);
        // eslint-disable-next-line no-unsafe-finally
        throw restoreError;
      }
    }
  }

  /**
   * A movable-list delta reports a moved child container as a delete at its
   * old position plus an insert of the same container. Like Rust's
   * `MovableListHandler::apply_delta`, each such pair becomes one move of the
   * existing element instead of an empty copy; every other insert and delete
   * is applied as is. Positions are resolved through element identity rather
   * than index bookkeeping, so unmerged delta items (`delete 1, delete 2`) and
   * several children moved out of one deleted range stay correct. As in Rust
   * (loro-dev/loro#1138), the deleted ranges go first, right to left, and the
   * inserts after them, so the ops get Rust's IDs. Returns false, leaving the
   * O(delta) path to the caller, only for a delta without deletes.
   */
  #applyMovableListMoves(
    list: LoroMovableList,
    delta: readonly Delta<unknown[]>[],
    containerRemap: Map<ContainerID, Container>,
  ): boolean {
    // Children of a lazily imported list only exist once it is decoded.
    list._ensureHydrated();
    // Deleted ranges in original (pre-delta) indices, in ascending order.
    const deletedRanges: { readonly start: number; readonly length: number }[] = [];
    const insertedChildren: ContainerID[] = [];
    let index = 0;
    for (const operation of delta) {
      if ("retain" in operation) {
        index += operation.retain;
      } else if ("delete" in operation) {
        const last = deletedRanges.at(-1);
        if (last !== undefined && last.start + last.length === index) {
          deletedRanges[deletedRanges.length - 1] = {
            start: last.start,
            length: last.length + operation.delete,
          };
        } else if (operation.delete > 0) {
          deletedRanges.push({ start: index, length: operation.delete });
        }
        index += operation.delete;
      } else {
        for (const value of operation.insert) {
          const id = diffContainerId(value);
          if (id !== undefined) insertedChildren.push(id);
        }
      }
    }
    // Rust deletes before it inserts, right to left, even without moved
    // children, and the op IDs this assigns must match its.
    if (deletedRanges.length === 0) return false;

    const inDeletedRange = (position: number): boolean => {
      const low = lowerBound(
        deletedRanges.length,
        (i) => deletedRanges[i]!.start <= position,
      );
      const range = deletedRanges[low - 1];
      return range !== undefined && position < range.start + range.length;
    };
    // Inserted children that currently occupy a deleted slot of this list.
    const moved = new Map<ContainerID, { element: MovableElement; index: number }>();
    for (const sourceId of insertedChildren) {
      let id: ContainerID | undefined = sourceId;
      let child = this.#containers.get(id);
      for (let hops = 0; child === undefined && hops < 64; hops += 1) {
        id = containerRemap.get(id!)?.id;
        if (id === undefined) break;
        child = this.#containers.get(id);
      }
      if (child === undefined || child.parent() !== list) continue;
      const binding = child._parentLink?.binding ?? recoverParentBinding(child, list);
      if (binding?.kind !== "movable" || binding.element.value !== child) continue;
      const position = list._state.indexOf(binding.element);
      if (position === undefined || !inDeletedRange(position)) continue;
      if (!moved.has(sourceId))
        moved.set(sourceId, { element: binding.element, index: position });
    }

    // Walk the delta once more: each inserted item is placed right after its
    // predecessor in the final order (a retained element or an earlier item).
    type Item = {
      readonly value: unknown;
      readonly movedElement: MovableElement | undefined;
      readonly after: Predecessor | undefined;
      placed: MovableElement | undefined;
    };
    type Predecessor =
      | { readonly kind: "retained"; readonly element: MovableElement }
      | { readonly kind: "item"; readonly item: Item };
    const items: Item[] = [];
    const used = new Set<ContainerID>();
    const movedElements = new Set<MovableElement>();
    let predecessor: Predecessor | undefined;
    index = 0;
    for (const operation of delta) {
      if ("retain" in operation) {
        if (operation.retain > 0) {
          index += operation.retain;
          predecessor = {
            kind: "retained",
            element: list._state.elementAt(index - 1)!,
          };
        }
      } else if ("delete" in operation) {
        index += operation.delete;
      } else {
        for (const value of operation.insert) {
          const id = diffContainerId(value);
          const entry = id === undefined || used.has(id) ? undefined : moved.get(id);
          if (entry !== undefined) {
            used.add(id!);
            movedElements.add(entry.element);
          }
          const item: Item = {
            value,
            movedElement: entry?.element,
            after: predecessor,
            placed: undefined,
          };
          items.push(item);
          predecessor = { kind: "item", item };
        }
      }
    }

    // Delete the deleted ranges back to front, keeping the moved elements.
    // Only the gaps between kept positions are deleted, so the work follows
    // the number of moved children, not the length of the deleted ranges.
    const kept = [...moved.values()]
      .filter(({ element }) => movedElements.has(element))
      .map(({ index: position }) => position)
      .sort((left, right) => right - left);
    let keptIndex = 0;
    for (let rangeIndex = deletedRanges.length - 1; rangeIndex >= 0; rangeIndex -= 1) {
      const range = deletedRanges[rangeIndex]!;
      let end = range.start + range.length;
      while (keptIndex < kept.length && kept[keptIndex]! >= range.start) {
        const position = kept[keptIndex]!;
        keptIndex += 1;
        if (position >= end) continue;
        if (end > position + 1) list.delete(position + 1, end - position - 1);
        end = position;
      }
      if (end > range.start) list.delete(range.start, end - range.start);
    }

    for (const item of items) {
      const after =
        item.after === undefined
          ? undefined
          : item.after.kind === "retained"
            ? item.after.element
            : item.after.item.placed;
      let target = after === undefined ? 0 : list._state.indexOf(after)! + 1;
      if (item.movedElement !== undefined) {
        const from = list._state.indexOf(item.movedElement)!;
        if (from < target) target -= 1;
        if (from !== target) list.move(from, target);
        item.placed = item.movedElement;
        continue;
      }
      insertListDiffValue(list, target, item.value, containerRemap);
      item.placed = list._state.elementAt(target);
    }
    return true;
  }

  /**
   * A tree node that is alive at `to` but not at `from` (it or an ancestor
   * was deleted) is created again together with its whole subtree, parent
   * first, as Rust reports it. A recorded tree diff only lists the nodes whose
   * own records changed: reviving a parent omits its children, and moving a
   * node out of a deleted ancestor shows up as a plain move.
   *
   * With `retireHiddenChildren` the diff also handles the nodes that are
   * hidden at `from`, below a node that comes back, and not part of `to`: a
   * document that holds them brings them back with their parent, so each gets
   * a `create` and a `delete`, as in Rust (`diff_calc/tree/net.rs`). A listener
   * never saw such a node, so events leave them out.
   */
  #completeTreeRevivals(
    tree: LoroTree,
    items: readonly TreeDiffItem[],
    from: VersionVector,
    retireHiddenChildren: boolean,
  ): TreeDiffItem[] {
    if (items.length === 0) return [];
    const aliveCache = new Map<string, boolean>();
    const aliveAtFrom = (node: CodecId): boolean =>
      this.#treeNodeAliveAt(tree, node, from, aliveCache);
    const hiddenCache = new Map<string, boolean>();
    const hiddenNow = (record: TreeNodeRecord): boolean =>
      this.#isTreeRecordHidden(tree, record, hiddenCache);
    // A node that is hidden now (it or an ancestor is deleted) and was alive
    // at `from` is deleted, whatever its item: a move into a deleted subtree
    // or a parent the receiver lacks shows as its removal. A node alive at
    // neither version changes nothing visible and is left out.
    const deleted = new Set<string>();
    const revived = new Set<string>();
    const retired: { readonly node: CodecId; readonly placement: TreePlacement }[] = [];
    // Notes `node`, hidden at both versions, if its parent at `from` is alive now.
    const retire = (node: CodecId): void => {
      if (!retireHiddenChildren || aliveAtFrom(node)) return;
      const placement = this.#treeNodePlacementAt(tree, node, from);
      if (placement?.parent === undefined || placement.deleted) return;
      const parent = tree._nodes.get(formatTreeId(placement.parent));
      if (parent !== undefined && !hiddenNow(parent)) retired.push({ node, placement });
    };
    for (const item of items) {
      if (item.action === "delete") {
        deleted.add(item.target);
        retire(parseTreeId(item.target));
        continue;
      }
      const record = tree._nodes.get(item.target);
      if (record === undefined) continue;
      if (hiddenNow(record)) {
        if (aliveAtFrom(record.id)) deleted.add(item.target);
        else retire(record.id);
        continue;
      }
      if (item.action === "create" || !aliveAtFrom(record.id)) revived.add(item.target);
    }
    // Whether an ancestor is revived, memoized along each walked path.
    const insideCache = new Map<string, boolean>();
    const insideRevived = (target: TreeID): boolean => {
      const path: string[] = [];
      let result = false;
      for (let parent = tree._nodes.get(target)?.parent; parent !== undefined; ) {
        const key = formatTreeId(parent);
        const known = insideCache.get(key);
        if (known !== undefined) {
          result = known;
          break;
        }
        if (revived.has(key)) {
          result = true;
          break;
        }
        path.push(key);
        parent = tree._nodes.get(key)?.parent;
      }
      for (const key of path) insideCache.set(key, result);
      return result;
    };

    // Items apply in order, as in Rust, so each needs the tree its earlier
    // items leave: first the moves of live nodes, parent first, so a node
    // leaves a subtree before the subtree is deleted; then the deletes (the
    // diff's own, and the old copies of moved-in nodes that a revived subtree
    // recreates); then the revived subtrees, parent first. Only the topmost
    // deleted nodes are listed: a delete removes the node's subtree.
    const deleteTargets: CodecId[] = [];
    for (const target of deleted) {
      const node = parseTreeId(target);
      const parent = this.#treeNodePlacementAt(tree, node, from)?.parent;
      if (parent === undefined || !deleted.has(formatTreeId(parent)))
        deleteTargets.push(node);
    }
    const moves: TreeNodeRecord[] = [];
    const revivedTrees: { records: TreeNodeRecord[]; indices: number[] }[] = [];
    for (const item of items) {
      if (item.action === "delete" || deleted.has(item.target)) continue;
      if (!revived.has(item.target)) {
        const record = tree._nodes.get(item.target);
        if (
          record !== undefined &&
          !hiddenNow(record) &&
          item.action === "move" &&
          !insideRevived(item.target)
        ) {
          moves.push(record);
        }
        continue;
      }
      if (insideRevived(item.target)) continue;
      // Iterative preorder: a wide subtree must not be spread into call
      // arguments, and each node is visited once.
      const records: TreeNodeRecord[] = [];
      const indices: number[] = [];
      const top = tree._nodes.get(item.target)!;
      records.push(top);
      indices.push(tree._indexOf(top));
      const stack = [{ children: tree._childrenOf(top.id), next: 0 }];
      while (stack.length > 0) {
        const frame = stack.at(-1)!;
        if (frame.next === frame.children.length) {
          stack.pop();
          continue;
        }
        const index = frame.next;
        frame.next += 1;
        const record = frame.children[index]!;
        records.push(record);
        indices.push(index);
        stack.push({ children: tree._childrenOf(record.id), next: 0 });
      }
      // A node of the subtree that was already alive at `from` (moved in, not
      // revived) is recreated with the rest, so its old copy is deleted, as
      // Rust does. Deleting the topmost such nodes removes the others.
      const alive = new Set<string>();
      for (let position = 1; position < records.length; position += 1) {
        if (aliveAtFrom(records[position]!.id)) alive.add(idKey(records[position]!.id));
      }
      for (let position = 1; position < records.length; position += 1) {
        const record = records[position]!;
        if (!alive.has(idKey(record.id))) continue;
        const parent = this.#treeNodePlacementAt(tree, record.id, from)?.parent;
        if (parent !== undefined && alive.has(idKey(parent))) continue;
        deleteTargets.push(record.id);
      }
      revivedTrees.push({ records, indices });
    }
    // Parent first by depth at `to`: a moved node's new ancestors are then in
    // place, so no move makes a cycle.
    const depths = new Map<string, number>();
    const depthOf = (record: TreeNodeRecord): number => {
      const path: TreeNodeRecord[] = [];
      let depth = 0;
      for (let current: TreeNodeRecord | undefined = record; current !== undefined; ) {
        const known = depths.get(idKey(current.id));
        if (known !== undefined) {
          depth = known;
          break;
        }
        path.push(current);
        current =
          current.parent === undefined
            ? undefined
            : tree._nodes.get(formatTreeId(current.parent));
      }
      for (let index = path.length - 1; index >= 0; index -= 1) {
        depth += 1;
        depths.set(idKey(path[index]!.id), depth);
      }
      return depths.get(idKey(record.id))!;
    };
    const movesByDepth = moves
      .map((record) => ({ record, depth: depthOf(record) }))
      .sort((left, right) => left.depth - right.depth)
      .map(({ record }) => record);
    const changed = new Set(items.map((item) => item.target));
    const result = this.#sequenceTreeItems(
      tree,
      movesByDepth,
      deleteTargets,
      revivedTrees,
      changed,
      from,
      aliveAtFrom,
    );
    // In sibling order, each index counts the final children only: the retired
    // siblings before it are gone again, and those after it do not count.
    retired.sort((left, right) =>
      compareSiblingKeys(
        siblingKey(left.node, left.placement),
        siblingKey(right.node, right.placement),
      ),
    );
    for (const { node, placement } of retired) {
      const target = formatTreeId(node);
      const parent = formatTreeId(placement.parent!);
      const index = tree._childRank(placement.parent, siblingKey(node, placement));
      result.push(
        {
          target,
          action: "create",
          parent,
          index,
          fractionalIndex: fractionalIndexHex(placement.position),
        },
        { target, action: "delete", oldParent: parent, oldIndex: index },
      );
    }
    return result;
  }

  /**
   * Emits `moves`, then deletes of `deleteTargets`, then creates of
   * `revivedTrees`, each index counted in the tree that the earlier items
   * leave, starting from the tree at `from`. Only parents that exist at
   * `from` need counting: a recreated parent gets its children in order.
   * Under such a parent the children at any moment are the unchanged ones
   * plus the present slots of changed nodes: a slot at `from` for each
   * changed node that was there, and a slot at `to` for each moved or revived
   * node placed there. All are in sibling order, so the index of a slot is the
   * number of unchanged children before it (the current rank less the changed
   * nodes before it now) plus the present changed slots before it, kept in a
   * Fenwick tree. The cost is O(changed log n), whatever the sibling count.
   */
  #sequenceTreeItems(
    tree: LoroTree,
    moves: readonly TreeNodeRecord[],
    deleteTargets: readonly CodecId[],
    revivedTrees: readonly { records: TreeNodeRecord[]; indices: number[] }[],
    changed: ReadonlySet<string>,
    from: VersionVector,
    aliveAtFrom: (node: CodecId) => boolean,
  ): TreeDiffItem[] {
    const placements = new Map<string, TreePlacement | undefined>();
    const placementOf = (node: CodecId): TreePlacement | undefined => {
      const key = idKey(node);
      if (!placements.has(key))
        placements.set(key, this.#treeNodePlacementAt(tree, node, from));
      return placements.get(key);
    };
    const parentKey = (parent: CodecId | undefined): string =>
      parent === undefined ? "" : idKey(parent);
    const oldParentOf = (node: CodecId): { parent: CodecId | undefined } | undefined => {
      if (!aliveAtFrom(node)) return undefined;
      const placement = placementOf(node);
      return placement === undefined ? undefined : { parent: placement.parent };
    };

    type Slot = { key: TreeSiblingKey; node: string; isNew: boolean };
    interface ParentOrder {
      readonly parent: CodecId | undefined;
      readonly slots: Slot[];
      // Keys of the changed nodes under the parent now, sorted.
      readonly current: TreeSiblingKey[];
      readonly old: Map<string, number>;
      readonly new: Map<string, number>;
      counts: Fenwick;
    }
    const parents = new Map<string, ParentOrder>();
    const parentEntry = (parent: CodecId | undefined): ParentOrder =>
      getOrCreate(parents, parentKey(parent), () => ({
        parent,
        slots: [],
        current: [],
        old: new Map(),
        new: new Map(),
        counts: new Fenwick(0),
      }));
    for (const record of moves) {
      const old = oldParentOf(record.id);
      if (old !== undefined) parentEntry(old.parent);
      parentEntry(record.parent);
    }
    for (const target of deleteTargets) {
      const old = oldParentOf(target);
      if (old !== undefined) parentEntry(old.parent);
    }
    for (const { records } of revivedTrees) parentEntry(records[0]!.parent);
    for (const target of changed) {
      const node = parseTreeId(target);
      // A slot at `from`, for a changed node that was under the parent then.
      const old = oldParentOf(node);
      const fromEntry =
        old === undefined ? undefined : parents.get(parentKey(old.parent));
      if (fromEntry !== undefined) {
        fromEntry.slots.push({
          key: siblingKey(node, placementOf(node)!),
          node: target,
          isNew: false,
        });
      }
      // A changed node under the parent now is not one of its unchanged children.
      const record = tree._nodes.get(target);
      const nowEntry =
        record === undefined || record.deleted
          ? undefined
          : parents.get(parentKey(record.parent));
      if (nowEntry !== undefined) nowEntry.current.push(siblingKey(record!.id, record!));
    }
    // Slots at `to`: moved nodes and the tops of revived subtrees.
    for (const record of [...moves, ...revivedTrees.map(({ records }) => records[0]!)]) {
      parentEntry(record.parent).slots.push({
        key: siblingKey(record.id, record),
        node: formatTreeId(record.id),
        isNew: true,
      });
    }
    for (const entry of parents.values()) {
      const { slots } = entry;
      slots.sort(
        (left, right) =>
          compareSiblingKeys(left.key, right.key) ||
          Number(left.isNew) - Number(right.isNew),
      );
      slots.forEach((slot, index) =>
        (slot.isNew ? entry.new : entry.old).set(slot.node, index),
      );
      entry.counts = new Fenwick(slots.length, (index) => !slots[index]!.isNew);
      entry.current.sort(compareSiblingKeys);
    }
    // Unchanged children of `entry` that sort before `key`.
    const unchangedBefore = (entry: ParentOrder, key: TreeSiblingKey): number => {
      const low = lowerBound(
        entry.current.length,
        (i) => compareSiblingKeys(entry.current[i]!, key) < 0,
      );
      return tree._childRank(entry.parent, key) - low;
    };
    const indexOf = (entry: ParentOrder, slot: number): number =>
      unchangedBefore(entry, entry.slots[slot]!.key) + entry.counts.prefix(slot);
    const removeOld = (
      node: CodecId,
    ): { parent: CodecId | undefined; index: number } | undefined => {
      const old = oldParentOf(node);
      const entry = old === undefined ? undefined : parents.get(parentKey(old.parent));
      const slot = entry?.old.get(formatTreeId(node));
      if (old === undefined || entry === undefined || slot === undefined)
        return undefined;
      const index = indexOf(entry, slot);
      entry.counts.remove(slot);
      return { parent: old.parent, index };
    };
    const addNew = (record: TreeNodeRecord): number => {
      const entry = parents.get(parentKey(record.parent))!;
      const slot = entry.new.get(formatTreeId(record.id))!;
      entry.counts.add(slot);
      return indexOf(entry, slot);
    };
    const fractionalIndex = (record: TreeNodeRecord): string =>
      fractionalIndexHex(record.position);
    const parentId = (parent: CodecId | undefined): TreeID | undefined =>
      parent === undefined ? undefined : formatTreeId(parent);

    const result: TreeDiffItem[] = [];
    for (const record of moves) {
      const old = removeOld(record.id);
      const index = addNew(record);
      result.push({
        target: formatTreeId(record.id),
        action: "move",
        parent: parentId(record.parent),
        index,
        fractionalIndex: fractionalIndex(record),
        oldParent: parentId(old?.parent),
        oldIndex: old?.index ?? 0,
      });
    }
    for (const target of deleteTargets) {
      const old = removeOld(target);
      if (old === undefined) continue;
      result.push({
        target: formatTreeId(target),
        action: "delete",
        oldParent: parentId(old.parent),
        oldIndex: old.index,
      });
    }
    for (const { records, indices } of revivedTrees) {
      for (let position = 0; position < records.length; position += 1) {
        const record = records[position]!;
        result.push({
          target: formatTreeId(record.id),
          action: "create",
          parent: parentId(record.parent),
          index: position === 0 ? addNew(record) : indices[position]!,
          fractionalIndex: fractionalIndex(record),
        });
      }
    }
    return result;
  }

  /** Whether `container` is reachable from a root container in the current state. */
  /**
   * `hiddenNodes` memoizes, per tree, which nodes are hidden, so the nodes of
   * a deep tree resolve in linear time over one call site's containers.
   */
  #isReachable(
    container: LoroContainer,
    hiddenNodes: Map<LoroTree, Map<string, boolean>> = new Map(),
  ): boolean {
    let depth = 0;
    let seen: Set<LoroContainer> | undefined;
    for (let current: LoroContainer | undefined = container; current !== undefined; ) {
      depth += 1;
      if (depth > 32) {
        seen ??= new Set();
        if (seen.has(current)) return false;
        seen.add(current);
      }
      const id = current._codecId;
      if (id?.kind === "root" && !isMergeableContainerId(id)) {
        return this.#roots.has(formatContainerId(id));
      }
      if (this._isContainerDeleted(current)) return false;
      const parent = current.parent();
      const binding: ReturnType<typeof recoverParentBinding> =
        current._parentLink?.binding ??
        (parent === undefined ? undefined : recoverParentBinding(current, parent));
      if (
        binding?.kind === "tree" &&
        parent instanceof LoroTree &&
        this.#isTreeRecordHidden(
          parent,
          binding.record,
          getOrCreate(hiddenNodes, parent, () => new Map()),
        )
      ) {
        return false;
      }
      current = parent;
    }
    return false;
  }

  /**
   * Whether `record` or an ancestor is deleted. `cache` memoizes every node on
   * the walked path, so the nodes of a deep chain resolve in linear time.
   */
  #isTreeRecordHidden(
    tree: LoroTree,
    record: TreeNodeRecord,
    cache?: Map<string, boolean>,
  ): boolean {
    const path: string[] = [];
    let result = false;
    for (let current: TreeNodeRecord | undefined = record; current !== undefined; ) {
      const key = cache === undefined ? "" : idKey(current.id);
      const known = cache?.get(key);
      if (known !== undefined) {
        result = known;
        break;
      }
      if (current.deleted) {
        result = true;
        break;
      }
      if (cache !== undefined) path.push(key);
      current =
        current.parent === undefined
          ? undefined
          : tree._nodes.get(formatTreeId(current.parent));
    }
    for (const key of path) cache!.set(key, result);
    return result;
  }

  /** `node`'s own placement at `version`, or undefined if it did not exist yet. */
  #treeNodePlacementAt(
    tree: LoroTree,
    node: CodecId,
    version: VersionVector,
  ): TreePlacement | undefined {
    return this.#ensureTreeMoves(tree, this.version()).placementAt(node, version);
  }

  /**
   * Whether `node` and all of its ancestors are alive at `version`. `cache`
   * memoizes every node on the walked path, so a whole subtree resolves in
   * time linear in its size.
   */
  #treeNodeAliveAt(
    tree: LoroTree,
    node: CodecId,
    version: VersionVector,
    cache: Map<string, boolean> = new Map(),
  ): boolean {
    const path: string[] = [];
    const onPath = new Set<string>();
    let result: boolean | undefined;
    for (let current: CodecId | undefined = node; ; ) {
      if (current === undefined) {
        result = true;
        break;
      }
      const key = idKey(current);
      const cached = cache.get(key);
      if (cached !== undefined) {
        result = cached;
        break;
      }
      if (onPath.has(key)) {
        result = false;
        break;
      }
      path.push(key);
      onPath.add(key);
      const placement = this.#treeNodePlacementAt(tree, current, version);
      if (placement === undefined || placement.deleted) {
        result = false;
        break;
      }
      current = placement.parent;
    }
    for (const key of path) cache.set(key, result);
    return result;
  }

  /**
   * Turns the full state `diff` of a re-activated mergeable child (or of a
   * container it keeps) into an edit of what this document holds for it, as
   * Rust's `handler/full_state.rs` does. Children kept by ID become targets
   * too. Identity is kept for shared entries, list prefixes and suffixes,
   * moved movable-list children, and tree nodes by TreeID.
   */
  #alignFullState(
    container: LoroContainer,
    diff: Diff | JsonDiff,
    remap: Map<ContainerID, Container>,
    treeRemap: Map<TreeID, TreeID>,
  ): void {
    const targets = this.#fullStateTargets ?? this.#revivedMetaTargets;
    const keep = (sourceId: ContainerID, child: unknown): void => {
      if (child instanceof LoroContainer) {
        remap.set(sourceId, child as Container);
        targets?.add(child);
      }
    };
    if (diff.type === "map" && container instanceof LoroMap) {
      const wanted = new Map(
        Object.entries(diff.updated).filter(([, value]) => value !== undefined),
      );
      for (const key of container.keys()) {
        if (!wanted.has(key)) container.delete(key);
      }
      for (const [key, value] of wanted) {
        const sourceId = diffContainerId(value);
        const current = container.get(key);
        if (sourceId === undefined) {
          if (isContainer(current) || !sameDiffValue(current, value)) {
            container.set(key, value);
          }
          continue;
        }
        if (
          isContainer(current) &&
          current.id === (remap.get(sourceId)?.id ?? sourceId)
        ) {
          keep(sourceId, current);
          continue;
        }
        this.#applyMapChildDiff(container, key, sourceId, remap);
        // A mergeable child shows the content it had when it was hidden. The
        // batch has its whole state, so that content must not be added to.
        const child = container.get(key);
        if (isContainer(child) && isMergeableContainerId(parseContainerId(child.id))) {
          targets?.add(child as LoroContainer);
        }
      }
      return;
    }
    if (diff.type === "counter" && container instanceof LoroCounter) {
      const change = counterDiffSum(diff).merge(container._sum, -1);
      for (const part of change.increments()) if (part !== 0) container.increment(part);
      return;
    }
    if (diff.type === "text" && container instanceof LoroText) {
      alignText(container, diff.diff);
      return;
    }
    if (diff.type === "list" && container instanceof LoroList) {
      const wanted: unknown[] = [];
      for (const item of diff.diff) if ("insert" in item) appendAll(wanted, item.insert);
      const current = container.toArray();
      const { prefix, suffix } = diffCommonPrefixSuffix(
        current,
        wanted,
        (existing, value) => {
          const sourceId = diffContainerId(value);
          return sourceId === undefined
            ? !isContainer(existing) && sameDiffValue(existing, value)
            : isContainer(existing) &&
                existing.id === (remap.get(sourceId)?.id ?? sourceId);
        },
      );
      const middle = wanted.slice(prefix, wanted.length - suffix);
      const delta: Delta<unknown[]>[] = [];
      if (prefix > 0) delta.push({ retain: prefix });
      const deleted = current.length - prefix - suffix;
      if (deleted > 0) delta.push({ delete: deleted });
      if (middle.length > 0) delta.push({ insert: middle });
      if (delta.length > 0) {
        this.#applyContainerDiff(
          container as Container,
          { type: "list", diff: delta },
          remap,
          treeRemap,
        );
      }
      // Children present in both (kept prefix/suffix, moved middle children
      // of a movable list) keep their ID and are aligned too.
      for (let index = 0; index < wanted.length; index += 1) {
        const sourceId = diffContainerId(wanted[index]);
        if (sourceId === undefined || remap.get(sourceId) !== undefined) continue;
        const existing = container.get(index);
        if (isContainer(existing) && existing.id === sourceId) keep(sourceId, existing);
      }
      return;
    }
    if (diff.type === "tree" && container instanceof LoroTree) {
      const wanted = diff.diff.filter(
        (item): item is Extract<TreeDiffItem, { action: "create" }> =>
          item.action === "create",
      );
      const wantedIds = new Set(wanted.map((item) => item.target));
      // Delete the topmost unwanted nodes; their subtrees go with them.
      const unwanted = (): TreeDiffItem[] => {
        const deletions: TreeDiffItem[] = [];
        for (const node of container.getNodes()) {
          if (wantedIds.has(node.id) || node.isDeleted()) continue;
          const parent = node.parent()?.id;
          if (parent === undefined || wantedIds.has(parent)) {
            deletions.push({
              target: node.id,
              action: "delete",
              oldParent: parent,
              oldIndex: 0,
            });
          }
        }
        return deletions;
      };
      const items = unwanted();
      const kept: TreeID[] = [];
      for (const item of wanted) {
        const alive = container.has(item.target) && !container.isNodeDeleted(item.target);
        if (!alive) {
          items.push(item);
          continue;
        }
        kept.push(item.target);
        items.push({
          target: item.target,
          action: "move",
          parent: item.parent,
          index: item.index,
          fractionalIndex: item.fractionalIndex,
          oldParent: undefined,
          oldIndex: 0,
        });
      }
      this.#applyTreeDiff(container, items, remap, treeRemap);
      // A deleted node comes back with the children that are still below it.
      for (const { target } of wanted) wantedIds.add(treeRemap.get(target) ?? target);
      this.#applyTreeDiff(container, unwanted(), remap, treeRemap);
      for (const node of kept) {
        const data = container.getNodeByID(node)?.data;
        if (data !== undefined) keep(data.id, data);
      }
      return;
    }
    throw diffKindMismatch(container as Container, diff.type);
  }

  /** Empties a container (a full-state target the batch has no entry for). */
  #clearContainer(container: LoroContainer): void {
    if (container instanceof LoroMap) {
      for (const key of container.keys()) container.delete(key);
    } else if (container instanceof LoroList) {
      if (container.length > 0) container.delete(0, container.length);
    } else if (container instanceof LoroText) {
      if (container.length > 0) container.delete(0, container.length);
    } else if (container instanceof LoroCounter) {
      for (const part of container._sum.increments())
        if (part !== 0) container.increment(-part);
    } else if (container instanceof LoroTree) {
      for (const root of container.roots()) container.delete(root.id);
    }
  }

  /**
   * Completes the per-container diffs of a range from `from` to the current
   * state, in parent-first order: tree revivals become creates of the whole
   * subtree, and a container that is unreachable at `from` and reachable now
   * (a map key set back to an older child, a revived list element or tree
   * node, anything under such a container, or a re-activated mergeable child)
   * carries its whole state, as in Rust. With `changesOnly` (revertTo), a
   * re-activated mergeable child keeps only its actual change.
   */
  #completeDiffEntries(
    entries: readonly (readonly [ContainerID, LoroEvent["diff"]])[],
    fromVersion: VersionVector,
    changesOnly: boolean,
    forEvent = false,
    kept?: Map<ContainerID, Diff | undefined>,
  ): [ContainerID, LoroEvent["diff"]][] {
    const diffs = new Map<ContainerID, LoroEvent["diff"]>(entries);
    for (const [id, diff] of diffs) {
      const tree = this.#containers.get(id);
      if (diff.type === "tree" && tree instanceof LoroTree) {
        diffs.set(id, {
          type: "tree",
          diff: this.#completeTreeRevivals(tree, diff.diff, fromVersion, !forEvent),
        });
      }
    }
    // Most diffs attach no child container; skip the reachability pass and
    // keep the caller's depth order.
    const attachesChildren = [...diffs].some(
      ([id, diff]) => this.#attachedChildren(this.#containers.get(id)!, diff).length > 0,
    );
    if (attachesChildren) {
      const created = new Set<ContainerID>();
      const byDepth = new Map<number, LoroContainer[]>();
      const schedule = (container: LoroContainer): void => {
        getOrCreate(byDepth, containerDepth(container), () => []).push(container);
      };
      for (const [id] of entries) schedule(this.#containers.get(id)!);
      for (let depth = 0; byDepth.size > 0; depth += 1) {
        const bucket = byDepth.get(depth);
        if (bucket === undefined) continue;
        byDepth.delete(depth);
        for (const parent of bucket) {
          const diff = diffs.get(parent.id);
          if (diff === undefined) continue;
          const parentCreated = created.has(parent.id);
          // Children that a retained parent's own change attached.
          const attachedNow =
            kept?.has(parent.id) === true && kept.get(parent.id) !== undefined
              ? new Set(this.#attachedChildren(parent, kept.get(parent.id)!))
              : undefined;
          for (const child of this.#attachedChildren(parent, diff)) {
            if (created.has(child.id)) continue;
            // A re-activated mergeable child keeps its id and hidden state.
            // Public diffs report its full state, as Rust's `LoroDoc::diff`
            // does (a full-state batch); revertTo applies only its actual
            // change (Rust's `KeptChange`) so identity is kept.
            // For an event, only a movable-list move keeps the moved child: a
            // listener resets any other attached child, including one that a
            // whole-value List diff (the replay fallback) deletes and inserts
            // again.
            if (
              !parentCreated &&
              ((changesOnly && isMergeableContainerId(child._codecId!)) ||
                (this.#skipRevivedTreeSubtree && parent instanceof LoroTree) ||
                ((!forEvent || parent instanceof LoroMovableList) &&
                  this.#reachableThroughParentAt(child, parent, fromVersion)))
            ) {
              continue;
            }
            if (child instanceof LoroUnknown) continue;
            created.add(child.id);
            if (kept !== undefined) {
              this.#undoHistoryRead?.full.add(child.id);
              // Rust's `Recovery::child`: only a child of a plain map or list
              // comes back as another container.
              const retains =
                parent instanceof LoroMovableList ||
                parent instanceof LoroTree ||
                isMergeableContainerId(child._codecId!);
              const keepsState = parentCreated
                ? kept.has(parent.id) && (retains || !attachedNow?.has(child))
                : retains;
              if (keepsState) kept.set(child.id, diffs.get(child.id));
            }
            if (!diffs.has(child.id)) schedule(child);
            diffs.set(child.id, containerDiff(child, undefined));
          }
        }
      }
      const ordered = [...diffs]
        .filter(([, diff]) => !isEmptyContainerDiff(diff))
        .map(([id, diff]) => ({
          id,
          diff,
          depth: containerDepth(this.#containers.get(id)!),
        }))
        .sort((left, right) => left.depth - right.depth);
      return ordered.map(({ id, diff }) => [id, diff]);
    }
    return [...diffs];
  }

  /** Child containers that a map, list, or tree diff of `parent` attaches. */
  #attachedChildren(parent: LoroContainer, diff: LoroEvent["diff"]): LoroContainer[] {
    const children: LoroContainer[] = [];
    const add = (id: ContainerID | undefined): void => {
      const child = id === undefined ? undefined : this.#containers.get(id);
      if (child !== undefined) children.push(child);
    };
    if (diff.type === "map") {
      for (const value of Object.values(diff.updated)) add(diffContainerId(value));
    } else if (diff.type === "list") {
      for (const delta of diff.diff) {
        if (!("insert" in delta)) continue;
        for (const value of delta.insert) add(diffContainerId(value));
      }
    } else if (diff.type === "tree" && parent instanceof LoroTree) {
      for (const item of diff.diff) {
        if (item.action !== "create") continue;
        const record = parent._nodes.get(item.target);
        // A retired node (#completeTreeRevivals) is deleted again.
        if (record !== undefined && !record.deleted) children.push(record.data);
      }
    }
    return children;
  }

  /**
   * Whether `child` already occupied its slot in `parent` at `version`. Only
   * a sequence can attach a child that was reachable before: a movable-list
   * move reports the moved child as an insert. A map attach always replaces
   * the key's value, and a tree `create` always revives a node.
   */
  #reachableThroughParentAt(
    child: LoroContainer,
    parent: LoroContainer,
    version: VersionVector,
  ): boolean {
    if (!(parent instanceof LoroList)) return false;
    const binding = child._parentLink?.binding ?? recoverParentBinding(child, parent);
    const included = (id: CodecId): boolean => id.counter < (version.get(id.peer) ?? 0);
    if (parent instanceof LoroMovableList) {
      if (binding?.kind !== "movable") return false;
      return parent._state.visibleValueAt(binding.element, included)?.value === child;
    }
    if (binding?.kind !== "sequence") return false;
    const element = binding.element;
    if (!included(element.id)) return false;
    return !parent._sequence.someDeletion(element, included);
  }

  applyDiff(
    diffBatch: readonly (readonly [ContainerID, Diff | JsonDiff])[],
    options: ApplyDiffOptions = {},
  ): void {
    if (!Array.isArray(diffBatch)) throw new TypeError("diff batch must be an array");
    if (this.#detached && !this.#detachedEditing) {
      throw new Error("cannot edit a detached document; call attach() first");
    }

    const checked = this.#validateDiffBatch(diffBatch);

    const missing: string[] = [];
    const createdInBatch = new Set<ContainerID>();
    for (const entry of diffBatch) {
      if (!Array.isArray(entry) || entry.length !== 2 || typeof entry[0] !== "string") {
        continue;
      }
      const id = entry[0] as ContainerID;
      const diff = entry[1] as Diff | JsonDiff;
      const parsed = parseContainerId(id);
      if (
        parsed.kind === "normal" &&
        !createdInBatch.has(id) &&
        typeof parsed.containerType === "string" &&
        this.getContainerById(id) === undefined
      ) {
        missing.push(
          `Normal(${codecTypeToPublic(parsed.containerType)} ${parsed.counter}@${parsed.peer})`,
        );
      }
      if (diff?.type === "map") {
        for (const value of Object.values(diff.updated ?? {})) {
          const cid = diffContainerId(value);
          if (cid !== undefined) createdInBatch.add(cid);
        }
      } else if (diff?.type === "list") {
        for (const op of diff.diff ?? []) {
          if ("insert" in op) {
            for (const value of op.insert) {
              const cid = diffContainerId(value);
              if (cid !== undefined) createdInBatch.add(cid);
            }
          }
        }
      } else if (diff?.type === "tree") {
        for (const item of diff.diff ?? []) {
          if (item.action === "create") {
            const nodeId = parseTreeId(item.target);
            createdInBatch.add(
              formatContainerId({
                kind: "normal",
                ...nodeId,
                containerType: CodecContainerType.Map,
              }),
            );
          }
        }
      }
    }
    if (missing.length > 0) {
      throw new Error(`The containers [${missing.join(", ")}] are not found in the doc`);
    }

    const order = this.#orderMergeableRemovals(diffBatch);
    this.#checkApplyDiffNoUnknownCreation(diffBatch, order, options.fullState === true);
    const containerRemap = new Map<ContainerID, Container>();
    const treeRemap = new Map<TreeID, TreeID>();
    // Full-state targets: re-activated mergeable children (only when fullState is true)
    // and meta maps of tree nodes revived/re-placed by `create` items (#1212, #1311).
    const fullStateTargets =
      options.fullState === true ? new Set<LoroContainer>() : undefined;
    const revivedMetaTargets = new Set<LoroContainer>();
    const visited = new Set<LoroContainer>();
    this.#fullStateTargets = fullStateTargets;
    this.#revivedMetaTargets = revivedMetaTargets;
    try {
      this.#withTxnScopeRollback(() => {
        for (const index of order) {
          const entry = diffBatch[index]!;
          const sourceId = entry[0] as ContainerID;
          const diff = entry[1];
          const container = this.#resolveDiffContainer(sourceId, containerRemap);
          if (container === undefined) continue;
          const inFullState = fullStateTargets?.has(container as LoroContainer) === true;
          const inRevived = revivedMetaTargets.has(container as LoroContainer);
          if (inFullState || inRevived) {
            fullStateTargets?.delete(container as LoroContainer);
            revivedMetaTargets.delete(container as LoroContainer);
            visited.add(container as LoroContainer);
            this.#alignFullState(
              container as LoroContainer,
              diff,
              containerRemap,
              treeRemap,
            );
            continue;
          }
          this.#applyContainerDiff(
            container,
            diff,
            containerRemap,
            treeRemap,
            checked.has(index),
          );
        }
        // A full-state batch lists every non-empty container it revives, and so
        // does any batch for the metadata of the tree nodes it creates, so a
        // reachable target without an entry is empty at the target version.
        for (const target of new Set([
          ...(fullStateTargets ?? []),
          ...revivedMetaTargets,
        ])) {
          if (!visited.has(target) && !this._isContainerUnreachable(target)) {
            this.#clearContainer(target);
          }
        }
      });
    } finally {
      this.#fullStateTargets = undefined;
      this.#revivedMetaTargets = undefined;
    }
  }

  /**
   * Checks the list deltas and tree items of every entry before anything is
   * applied, so an out-of-range list delta or a tree item that cannot apply
   * (see validateTreeItems) rejects the batch as a whole. List lengths are
   * simulated in batch order: an entry starts from the list's current length
   * (looked up without creating anything), the hidden length of a mergeable
   * child, or 0 for a child that an earlier entry creates, and later entries
   * for the same list see the length the earlier ones leave.
   */
  #validateDiffBatch(
    diffBatch: readonly (readonly [ContainerID, Diff | JsonDiff])[],
  ): Set<number> {
    const checked = new Set<number>();
    const lengths = new Map<ContainerID, number>();
    const treeState = newTreeValidationState();
    const created = new Set<ContainerID>();
    const noteChild = (value: unknown): void => {
      const childId = diffContainerId(value);
      // A mergeable child is re-activated with the state it holds here.
      if (childId === undefined || isMergeableContainerId(parseContainerId(childId))) {
        return;
      }
      const existing = this.#peekDiffContainer(childId);
      if (existing === undefined) created.add(childId);
    };
    for (const [index, entry] of diffBatch.entries()) {
      if (!Array.isArray(entry) || entry.length !== 2 || typeof entry[0] !== "string") {
        throw new TypeError("each diff entry must be a [ContainerID, Diff] tuple");
      }
      const id = entry[0] as ContainerID;
      const diff = entry[1] as Diff | JsonDiff;
      if (diff?.type === "map") {
        for (const value of Object.values(diff.updated ?? {})) noteChild(value);
        continue;
      }
      if (diff?.type === "tree") {
        const existing = this.#peekDiffContainer(id);
        if (existing instanceof LoroTree || created.has(id)) {
          validateTreeItems(
            id,
            existing instanceof LoroTree ? existing : undefined,
            diff.diff,
            treeState,
          );
        }
        continue;
      }
      if (diff?.type !== "list") continue;
      let length = lengths.get(id);
      if (length === undefined) {
        const parsed = parseContainerId(id);
        // A hidden mergeable child keeps its state: re-ensuring it (an earlier
        // entry or the map diff that attaches it) resurfaces that length.
        const existing = isMergeableContainerId(parsed)
          ? this.getContainerById(id)
          : this.#peekDiffContainer(id);
        if (existing instanceof LoroList) length = existing.length;
        else if (created.has(id) || parsed.kind === "root") length = 0;
      }
      const next = validateListDelta(diff.diff, length);
      if (next !== undefined) {
        lengths.set(id, next);
        checked.add(index);
      }
      for (const item of diff.diff) {
        if ("insert" in item) for (const value of item.insert) noteChild(value);
      }
    }
    return checked;
  }

  /** A live container for `id` in this document, without creating one. */
  #peekDiffContainer(id: ContainerID): Container | undefined {
    const parsed = parseContainerId(id);
    if (parsed.kind === "root" && !isMergeableContainerId(parsed)) {
      return this.#roots.get(id) as Container | undefined;
    }
    const existing = this.getContainerById(id);
    return existing !== undefined &&
      !this._isContainerUnreachable(existing as LoroContainer)
      ? existing
      : undefined;
  }

  revertTo(frontiers: Frontiers): void {
    if (this.#detached && !this.#detachedEditing) {
      throw new Error("cannot edit a detached document; call attach() first");
    }
    this.#commit({}, true);
    this.#changesOnlyDiff = true;
    let diff: [ContainerID, Diff][];
    try {
      diff = this.diff(this.frontiers(), frontiers, false);
    } finally {
      this.#changesOnlyDiff = false;
    }
    this.applyDiff(diff);
  }

  #resolveDiffContainer(
    sourceId: ContainerID,
    remap: ReadonlyMap<ContainerID, Container>,
  ): Container | undefined {
    const mapped = remap.get(sourceId);
    if (mapped !== undefined) return mapped;

    const parsed = parseContainerId(sourceId);
    if (typeof parsed.containerType !== "string") return undefined;
    if (parsed.kind === "root" && !isMergeableContainerId(parsed)) {
      return this.#getOrCreateContainer(parsed) as Container;
    }
    // Also resolves a child still encoded in a lazily imported snapshot.
    const existing = this.getContainerById(sourceId);
    return existing !== undefined &&
      !this._isContainerUnreachable(existing as LoroContainer)
      ? existing
      : undefined;
  }

  #applyContainerDiff(
    container: Container,
    diff: Diff | JsonDiff,
    containerRemap: Map<ContainerID, Container>,
    treeRemap: Map<TreeID, TreeID>,
    boundsChecked = false,
  ): void {
    if (diff.type === "map") {
      if (!(container instanceof LoroMap)) throw diffKindMismatch(container, diff.type);
      for (const [key, value] of Object.entries(diff.updated)) {
        if (value === undefined) {
          container.delete(key);
          continue;
        }
        const sourceChildId = diffContainerId(value);
        if (sourceChildId === undefined) {
          container.set(key, value);
        } else {
          this.#applyMapChildDiff(container, key, sourceChildId, containerRemap);
        }
      }
      return;
    }

    if (diff.type === "text") {
      if (!(container instanceof LoroText)) throw diffKindMismatch(container, diff.type);
      container.applyDelta(diff.diff);
      return;
    }

    if (diff.type === "counter") {
      if (!(container instanceof LoroCounter))
        throw diffKindMismatch(container, diff.type);
      for (const part of counterDiffSum(diff).increments()) container.increment(part);
      return;
    }

    if (diff.type === "tree") {
      if (!(container instanceof LoroTree)) throw diffKindMismatch(container, diff.type);
      this.#applyTreeDiff(container, diff.diff, containerRemap, treeRemap);
      return;
    }

    if (!(container instanceof LoroList)) throw diffKindMismatch(container, diff.type);
    if (!boundsChecked) validateListDelta(diff.diff, container.length);
    if (
      container instanceof LoroMovableList &&
      this.#applyMovableListMoves(container, diff.diff, containerRemap)
    ) {
      return;
    }
    let position = 0;
    for (const operation of diff.diff) {
      if ("retain" in operation) {
        position += operation.retain;
      } else if ("delete" in operation) {
        container.delete(position, operation.delete);
      } else {
        for (const value of operation.insert) {
          insertListDiffValue(container, position, value, containerRemap);
          position += 1;
        }
      }
    }
  }

  #applyMapChildDiff(
    parent: LoroMap,
    key: string,
    sourceId: ContainerID,
    remap: Map<ContainerID, Container>,
  ): void {
    const mapped = remap.get(sourceId);
    const current = parent.get(key);
    if (mapped !== undefined && current === mapped) return;

    const parsed = parseContainerId(sourceId);
    const type = codecTypeToPublic(parsed.containerType);
    if (isMergeableContainerId(parsed)) {
      const child = this._mapEnsureMergeable(parent, key, type, true);
      remap.set(sourceId, child);
      // In a full-state batch, align the child's state with its hidden state.
      this.#fullStateTargets?.add(child as LoroContainer);
      return;
    }
    if (parsed.kind === "root") {
      throw new TypeError("a root container cannot be assigned as a child");
    }
    // As in Rust, a regular child is set as a new container even when the key
    // already holds one with this ID: the batch carries the child's whole
    // state (a full-state target is aligned instead, see #alignFullState).
    const child = createContainer(type) as Container;
    remap.set(sourceId, parent.setContainer(key, child));
  }

  #applyTreeDiff(
    tree: LoroTree,
    diff: readonly TreeDiffItem[],
    containerRemap: Map<ContainerID, Container>,
    treeRemap: Map<TreeID, TreeID>,
  ): void {
    const resolveNode = (source: TreeID): TreeID | undefined =>
      treeRemap.get(source) ?? (tree.has(source) ? source : undefined);
    // Alive: the node and all its ancestors are not deleted.
    const aliveNode = (source: TreeID): TreeID | undefined => {
      const node = resolveNode(source);
      const record = node === undefined ? undefined : tree._nodes.get(node);
      return record === undefined || this.#isTreeRecordHidden(tree, record)
        ? undefined
        : node;
    };
    const create = (
      item: Extract<TreeDiffItem, { action: "create" | "move" }>,
      parent: TreeID | undefined,
    ): void => {
      const node = tree.createNode(parent, item.index);
      treeRemap.set(item.target, node.id);
      const sourceNode = parseTreeId(item.target);
      const sourceMetaId = formatContainerId({
        kind: "normal",
        ...sourceNode,
        containerType: CodecContainerType.Map,
      });
      containerRemap.set(sourceMetaId, node.data);
    };

    // Items apply in order, as in Rust: each index refers to the tree that the
    // earlier items leave. An item whose parent does not exist yet waits
    // until a later pass, after the item that creates it. As in Rust's
    // `apply_diff`, a create of a node that is alive here moves it, a move of
    // a node that is missing or deleted here creates a new one, and a delete
    // of a node that is already deleted does nothing. Rust places a node at
    // its fractional index rather than its index; equal positions then tie on
    // the new op's writer, so the index reproduces the source order better.
    let pending: readonly TreeDiffItem[] = diff;
    while (pending.length > 0) {
      const deferred: TreeDiffItem[] = [];
      for (const item of pending) {
        if (item.action === "delete") {
          const target = aliveNode(item.target);
          if (target !== undefined) tree.delete(target);
          continue;
        }
        const parent = item.parent === undefined ? undefined : resolveNode(item.parent);
        if (item.parent !== undefined && parent === undefined) {
          deferred.push(item);
          continue;
        }
        const existingId = resolveNode(item.target);
        if (existingId !== undefined) {
          tree.move(existingId, parent, item.index);
          const record = tree._nodes.get(existingId);
          if (record !== undefined && existingId === item.target) {
            const sourceNode = parseTreeId(item.target);
            const sourceMetaId = formatContainerId({
              kind: "normal",
              ...sourceNode,
              containerType: CodecContainerType.Map,
            });
            containerRemap.set(sourceMetaId, record.data);
            // A `create` carries full metadata state, so align the revived or
            // already-alive node's metadata map instead of appending (#1311).
            // Changes-only undo revivals must preserve existing metadata and children.
            if (item.action === "create" && !this.#changesOnlyTreeApply) {
              this.#revivedMetaTargets?.add(record.data);
            }
          }
        } else {
          create(item, parent);
        }
      }
      if (deferred.length === pending.length) {
        throw new RangeError("tree diff refers to a parent that does not exist");
      }
      pending = deferred;
    }
  }

  getDeepValueWithId(): Record<string, unknown> {
    return Object.fromEntries(
      [...this.#rootsByName()].map(([name, container]) => [
        name,
        containerDeepValueWithId(container as Container),
      ]),
    );
  }

  getShallowValue(): Record<string, ContainerID> {
    const out: Record<string, ContainerID> = {};
    for (const container of this.#roots.values()) {
      if (container._codecId?.kind === "root") {
        out[container._codecId.name] = container.id;
      }
    }
    return out;
  }

  getDeepValueWithID(): Record<string, unknown> {
    return this.getDeepValueWithId();
  }

  version(): VersionVector {
    const version = this.#checkoutVersion?.clone() ?? this.#historyVersion();
    if (this.#pending !== undefined) {
      const end = this.#pending.id.counter + this.#pending.operationLength;
      if (end > (version.get(this.#peer) ?? 0)) version.set(this.#peer, end);
    }
    return version;
  }

  oplogVersion(): VersionVector {
    const version = this.#historyVersion();
    const pending = this.#pending;
    if (pending !== undefined && pending.operationLength > 0) {
      const end = pending.id.counter + pending.operationLength;
      if (end > (version.get(pending.id.peer) ?? 0)) {
        version.set(pending.id.peer, end);
      }
    }
    return version;
  }

  #historyVersion(): VersionVector {
    const version =
      this.#deferredSnapshotHistory?.endVersion.clone() ??
      this.#shallowStartVersion.clone();
    for (const [peer, end] of this.#historyEndByPeer) {
      if (end > (version.get(peer) ?? 0)) version.set(peer, end);
    }
    return version;
  }

  frontiers(): Frontiers {
    return this.#frontiersCodec().map(formatOpId);
  }

  oplogFrontiers(): Frontiers {
    const pending = this.#pending;
    if (pending !== undefined && pending.operationLength > 0) {
      const map = new Map(this.#historyFrontiers);
      for (const dep of pending.dependencies) map.delete(idKey(dep));
      const last = {
        peer: pending.id.peer,
        counter: pending.id.counter + pending.operationLength - 1,
      };
      map.set(idKey(last), last);
      return [...map.values()].sort(compareIds).map(formatOpId);
    }
    return [...this.#historyFrontiers.values()].sort(compareIds).map(formatOpId);
  }

  frontiersToVV(frontiers: Frontiers): VersionVector {
    const parsed = frontiers.map(parseOpId);
    for (const id of parsed) {
      if (!this.#knownOrPendingContainsId(id)) {
        throw new Error("Frontiers not found");
      }
    }
    return this.#causalVersionForKnownFrontiers(parsed);
  }

  #knownOrPendingContainsId(id: CodecId): boolean {
    if (this.#recordContaining(id) !== undefined) return true;
    const pending = this.#pending;
    if (
      pending !== undefined &&
      pending.operationLength > 0 &&
      id.peer === pending.id.peer &&
      id.counter >= pending.id.counter &&
      id.counter < pending.id.counter + pending.operationLength
    ) {
      return true;
    }
    return false;
  }

  #versionForExistingFrontiers(frontiers: Frontiers): VersionVector {
    for (const frontier of frontiers) {
      if (this.#recordContaining(parseOpId(frontier)) === undefined) {
        throw new RangeError(
          `frontiers include unknown id ${frontier.counter}@${frontier.peer}`,
        );
      }
    }
    return this.#causalVersionForKnownFrontiers(frontiers.map(parseOpId));
  }

  vvToFrontiers(version: VersionVector): Frontiers {
    return this.#frontiersForVersion(version).map(formatOpId);
  }

  cmpWithFrontiers(frontiers: Frontiers): -1 | 0 | 1 {
    const current = this.oplogFrontiers();
    const version = this.oplogVersion();
    const parsed = frontiers.map(parseOpId);
    if (parsed.every((id) => this.#knownOrPendingContainsId(id))) {
      const targetVersion = this.#causalVersionForKnownFrontiers(parsed);
      const pending = this.#pending;
      if (pending !== undefined && pending.operationLength > 0) {
        for (const id of parsed) {
          if (id.peer === pending.id.peer && id.counter >= pending.id.counter) {
            for (const {
              peer: depPeer,
              counter: depEnd,
            } of this.#causalVersionForKnownFrontiers(
              pending.dependencies,
            )._codecEntriesUnsorted()) {
              if (depEnd > (targetVersion.get(depPeer) ?? 0)) {
                targetVersion.set(depPeer, depEnd);
              }
            }
          }
        }
      }
      const order = version.compare(targetVersion);
      if (order === 0) return 0;
      return order === 1 ? 1 : -1;
    }
    if (frontierSetsEqual(current, frontiers)) return 0;
    return parsed.every((id) => id.counter < (version.get(id.peer) ?? 0)) ? 1 : -1;
  }

  cmpFrontiers(left: Frontiers, right: Frontiers): -1 | 0 | 1 | undefined {
    return this.#versionForExistingFrontiers(left).compare(
      this.#versionForExistingFrontiers(right),
    );
  }

  changeCount(): number {
    this.#materializeDeferredHistory();
    return this.#history.size;
  }

  debugHistory(): void {
    this.#sortedHistory();
  }

  opCount(): number {
    return (
      (this.#deferredSnapshotHistory?.operationCount ?? 0) +
      this.#historyOperationCount +
      (this.#pending?.operationLength ?? 0)
    );
  }

  getAllChanges(): Map<PeerID, Change[]> {
    const changes = new Map<PeerID, Change[]>();
    for (const { change } of this.#sortedHistory()) {
      const peer = peerIdToString(change.id.peer);
      const peerChanges = changes.get(peer);
      if (peerChanges === undefined) changes.set(peer, [publicChange(change)]);
      else peerChanges.push(publicChange(change));
    }
    return changes;
  }

  getChangeAt(id: OpId): Change {
    const target = parseOpId(id);
    const record = this.#recordContaining(target);
    if (record === undefined) {
      throw new RangeError(`change ${target.counter}@${target.peer} is unknown`);
    }
    return publicChange(record.change);
  }

  getChangeAtLamport(peer: PeerIdInput, lamport: number): Change | undefined {
    this.#materializeDeferredHistory();
    const record = this.#recordAtLamport(parsePeerId(peer), lamport);
    return record === undefined ? undefined : publicChange(record.change);
  }

  #recordAtLamport(peer: bigint, lamport: number): HistoryRecord | undefined {
    const records = this.#historyByPeer.get(peer);
    if (records === undefined) return undefined;
    const index = lowerBound(
      records.length,
      (i) => records[i]!.change.lamport <= lamport,
    );
    return records[index - 1];
  }

  getOpsInChange(id: OpId): unknown[] {
    const parsed = parseOpId(id);
    const pending = this.#pending;
    let record: HistoryRecord | undefined;
    if (
      pending !== undefined &&
      pending.operationLength > 0 &&
      parsed.peer === pending.id.peer &&
      parsed.counter >= pending.id.counter &&
      parsed.counter < pending.id.counter + pending.operationLength
    ) {
      record = {
        keys: pending.keys,
        change: {
          id: pending.id,
          dependencies: pending.dependencies,
          lamport: pending.lamport,
          timestamp: 0n,
          message: undefined,
          operations: pending.operations,
        },
      };
    } else {
      record = this.#recordContaining(parsed);
    }
    if (record === undefined) {
      throw new RangeError(`change ${id.counter}@${id.peer} is unknown`);
    }
    return historyRecordToRemoteOps(record);
  }

  getUncommittedOpsAsJson(): JsonSchema | undefined {
    const pending = this.#pending;
    if (pending === undefined || pending.operations.length === 0) return undefined;
    const timestamp =
      this.#nextCommitOptions.timestamp ??
      (this.#recordTimestamp ? Date.now() / 1000 : 0);
    const record: HistoryRecord = {
      keys: pending.keys,
      change: {
        id: pending.id,
        dependencies: pending.dependencies,
        lamport: pending.lamport,
        timestamp: numberToI64(timestamp),
        message: this.#nextCommitOptions.message,
        operations: pending.operations,
      },
    };
    return historyRecordsToJsonSchema([record], pending.dependencies, false);
  }

  travelChangeAncestors(
    ids: Frontiers,
    callback: (change: Change) => boolean | void,
  ): void {
    this.#commit({}, true);
    const parsedIds = ids.map(parseOpId);
    for (const id of parsedIds) {
      if (id.counter < (this.#shallowStartVersion.get(id.peer) ?? 0)) {
        throw new Error(
          "TargetVersionNotIncluded: target version is before shallow root",
        );
      }
      if (this.#recordContaining(id) === undefined) {
        throw new RangeError(`change ${id.counter}@${id.peer} is unknown`);
      }
    }
    const visited = new Set<string>();
    const heap: HistoryRecord[] = [];
    const lamportLast = (record: HistoryRecord): number =>
      record.change.lamport + Math.max(0, changeLength(record.change) - 1);
    const compareHeap = (left: HistoryRecord, right: HistoryRecord): number => {
      const diff = lamportLast(left) - lamportLast(right);
      if (diff !== 0) return diff;
      if (left.change.id.peer < right.change.id.peer) return -1;
      if (left.change.id.peer > right.change.id.peer) return 1;
      return 0;
    };
    const push = (record: HistoryRecord): void => {
      heap.push(record);
      let index = heap.length - 1;
      while (index > 0) {
        const parent = (index - 1) >> 1;
        if (compareHeap(heap[parent]!, heap[index]!) >= 0) break;
        const tmp = heap[parent]!;
        heap[parent] = heap[index]!;
        heap[index] = tmp;
        index = parent;
      }
    };
    const pop = (): HistoryRecord | undefined => {
      if (heap.length === 0) return undefined;
      const top = heap[0]!;
      const last = heap.pop()!;
      if (heap.length > 0) {
        heap[0] = last;
        let index = 0;
        while (true) {
          let largest = index;
          const left = index * 2 + 1;
          const right = left + 1;
          if (left < heap.length && compareHeap(heap[left]!, heap[largest]!) > 0) {
            largest = left;
          }
          if (right < heap.length && compareHeap(heap[right]!, heap[largest]!) > 0) {
            largest = right;
          }
          if (largest === index) break;
          const tmp = heap[index]!;
          heap[index] = heap[largest]!;
          heap[largest] = tmp;
          index = largest;
        }
      }
      return top;
    };
    for (const id of parsedIds) {
      push(this.#recordContaining(id)!);
    }
    while (heap.length > 0) {
      const node = pop()!;
      let cont = true;
      try {
        if (callback(publicChange(node.change)) === false) cont = false;
      } catch {
        // Match loro-wasm travelChangeAncestors: swallow callback exceptions and continue.
      }
      if (!cont) break;
      for (const dependency of node.change.dependencies) {
        const depRecord = this.#recordContaining(dependency);
        if (depRecord === undefined) continue;
        const key = idKey(depRecord.change.id);
        if (visited.has(key)) continue;
        visited.add(key);
        push(depRecord);
      }
    }
  }

  findIdSpansBetween(from: Frontiers, to: Frontiers): VersionVectorDiff {
    const fromVersion = this.#versionForExistingFrontiers(from);
    const toVersion = this.#versionForExistingFrontiers(to);
    this.#assertVersionNotBeforeShallowRoot(fromVersion);
    this.#assertVersionNotBeforeShallowRoot(toVersion);
    const retreat: VersionVectorDiff["retreat"] = [];
    const forward: VersionVectorDiff["forward"] = [];
    const peers = new Set([
      ...fromVersion._codecEntriesUnsorted().map(({ peer }) => peer),
      ...toVersion._codecEntriesUnsorted().map(({ peer }) => peer),
    ]);
    for (const peer of [...peers].sort((left, right) =>
      left < right ? -1 : left > right ? 1 : 0,
    )) {
      const fromCounter = fromVersion.get(peer) ?? 0;
      const toCounter = toVersion.get(peer) ?? 0;
      if (fromCounter < toCounter) {
        forward.push({
          peer: peerIdToString(peer),
          counter: fromCounter,
          length: toCounter - fromCounter,
        });
      } else if (fromCounter > toCounter) {
        retreat.push({
          peer: peerIdToString(peer),
          counter: toCounter,
          length: fromCounter - toCounter,
        });
      }
    }
    return { retreat, forward };
  }

  getChangedContainersIn(id: OpId, len: number): ContainerID[] {
    this.#commit({}, true);
    this.#materializeDeferredHistory();
    if (!Number.isSafeInteger(len) || len < 0) {
      throw new RangeError(`change range length is out of range: ${len}`);
    }
    const start = parseOpId(id);
    const end = start.counter + len;
    const containers = new Set<ContainerID>();
    const records = this.#historyByPeer.get(start.peer) ?? [];
    let recordIndex = Math.max(0, lowerBoundHistory(records, start.counter + 1) - 1);
    for (; recordIndex < records.length; recordIndex += 1) {
      const { change } = records[recordIndex]!;
      if (change.id.counter >= end) break;
      let operationIndex = lowerBoundOperation(change.operations, start.counter + 1) - 1;
      operationIndex = Math.max(0, operationIndex);
      for (; operationIndex < change.operations.length; operationIndex += 1) {
        const operation = change.operations[operationIndex]!;
        if (operation.counter >= end) break;
        if (
          operation.counter < end &&
          operation.counter + operation.length > start.counter
        ) {
          containers.add(formatContainerId(operation.container));
        }
      }
    }
    return [...containers];
  }

  #recordContaining(id: CodecId): HistoryRecord | undefined {
    const records = this.#historyByPeer.get(id.peer);
    const index =
      records === undefined ? -1 : lowerBoundHistory(records, id.counter + 1) - 1;
    const record = index < 0 ? undefined : records![index];
    if (
      record !== undefined &&
      id.counter < record.change.id.counter + changeLength(record.change)
    ) {
      return record;
    }
    return this.#deferredRecordContaining(id);
  }

  #greatestTimestampAt(frontiers: readonly CodecId[]): bigint {
    const version = this.#causalVersionAt(frontiers);
    let greatest = 0n;
    for (const [peer, counter] of version) {
      if (counter === 0) continue;
      const record = this.#recordContaining({ peer, counter: counter - 1 });
      if (record !== undefined) greatest = maxBigInt(greatest, record.change.timestamp);
    }
    return greatest;
  }

  #mergeablePreviousRecord(
    change: DecodedChange,
    interval: bigint,
  ): HistoryRecord | undefined {
    if (change.id.counter === 0) return undefined;
    const previous = this.#recordContaining({
      peer: change.id.peer,
      counter: change.id.counter - 1,
    });
    return previous !== undefined &&
      this.#history.get(idKey(previous.change.id)) === previous &&
      canMergeChanges(previous.change, change, interval)
      ? previous
      : undefined;
  }

  fork(): LoroDoc<T> {
    return this.forkAt(this.frontiers());
  }

  forkAt(frontiers: Frontiers): LoroDoc<T> {
    this.#commit({}, true);
    const version = this.#versionForExistingFrontiers(frontiers);
    this.#assertVersionNotBeforeShallowRoot(version);
    const fork = new LoroDoc<T>();
    fork.#recordTimestamp = this.#recordTimestamp;
    fork.#changeMergeInterval = this.#changeMergeInterval;
    fork.#detachedEditing = this.#detachedEditing;
    fork.#hideEmptyRoots = this.#hideEmptyRoots;
    fork.#textStyles = new Map(this.#textStyles);
    fork.#defaultTextStyle = this.#defaultTextStyle;
    fork.#shallowStartVersion = this.#shallowStartVersion.clone();
    fork.#shallowRootVersion = this.#shallowRootVersion.clone();
    fork.#shallowRootFrontiers = this.#shallowRootFrontiers.map((id) => ({ ...id }));
    fork.#shallowRootStore = this.#shallowRootStore;
    fork.#shallowRootEntries = this.#shallowRootEntries;
    fork.#integrateHistory(this.#recordsAtVersion(version), undefined, false);
    fork.#rebuildFromHistory();
    // A container that loro.js cannot replay keeps its snapshot state in a
    // fork that includes that state's version. An older fork has none of the
    // operations after its version, so it cannot undo them in that state; it
    // keeps the replay of its own history, like main.
    for (const [key, entry] of this.#snapshotSequences) {
      if (entry.kind !== "unreplayable") continue;
      const order = version.compare(entry.version);
      if (order !== 0 && order !== 1) continue;
      fork.#snapshotSequences.set(key, entry);
      fork.#rebuildFromSnapshotState(key, version);
    }
    for (const [key, container] of this.#containers) {
      if (container instanceof LoroTree) {
        const target = fork.#containers.get(key);
        if (target instanceof LoroTree) {
          target._fractionalIndexEnabled = container._fractionalIndexEnabled;
          target._fractionalIndexJitter = container._fractionalIndexJitter;
          target._jitterRng = undefined;
        }
      }
    }
    return fork;
  }

  attach(): void {
    this.checkoutToLatest();
  }

  checkout(frontiers: Frontiers): void {
    this.#commit({}, true);
    for (const frontier of frontiers) {
      if (this.#recordContaining(parseOpId(frontier)) === undefined) {
        throw new RangeError(`frontier ${frontier.counter}@${frontier.peer} is unknown`);
      }
    }
    const before = this.#frontiersCodec();
    // Like Rust's `_checkout_without_emitting` (#1321, #1431): checking out the
    // current version (including non-minimal ancestor IDs) changes nothing and
    // preserves the current attached/detached state.
    const currentFrontiers = this.frontiers();
    if (frontierSetsEqual(currentFrontiers, frontiers)) {
      if (this.#detachedEditing) this.#renewPeerId();
      return;
    }
    const currentVersion = this.version();
    const targetVersion = this.#versionForExistingFrontiers(frontiers);
    this.#assertVersionNotBeforeShallowRoot(targetVersion);
    if (frontierSetsEqual(currentFrontiers, this.vvToFrontiers(targetVersion))) {
      if (this.#detachedEditing) this.#renewPeerId();
      return;
    }
    this.#checkoutVersionTransition(before, currentVersion, targetVersion, () => {
      this.#checkoutVersion = targetVersion;
      this.#detached = true;
    });
  }

  detach(): void {
    this.#commit({}, true);
    this.#checkoutVersion = this.version();
    this.#detached = true;
  }

  isDetached(): boolean {
    return this.#detached;
  }

  checkoutToLatest(): void {
    this.#commit({}, true);
    if (!this.#detached) {
      this.#checkoutVersion = undefined;
      return;
    }
    this.#checkoutVersionTransition(
      this.#frontiersCodec(),
      this.version(),
      this.#historyVersion(),
      () => {
        this.#checkoutVersion = undefined;
        this.#detached = false;
      },
    );
  }

  #checkoutVersionTransition(
    before: readonly CodecId[],
    currentVersion: VersionVector,
    targetVersion: VersionVector,
    setVersion: () => void,
  ): void {
    const forwardRecords = this.#recordsInVersionRange(currentVersion, targetVersion);
    const retreatRecords = this.#recordsInVersionRange(targetVersion, currentVersion);
    const changed = changedContainerIds([...forwardRecords, ...retreatRecords]);
    const { beforeValues, preparedDiffs } = this.#transitionTo(
      currentVersion,
      targetVersion,
      retreatRecords,
      forwardRecords,
      changed,
      setVersion,
    );
    this.#emit(
      "checkout",
      "checkout",
      before,
      this.#frontiersCodec(),
      changed,
      beforeValues,
      preparedDiffs,
    );
    if (this.#detachedEditing) this.#renewPeerId();
  }

  /**
   * Moves the state from `current` to `target` for a checkout and returns the
   * values and diffs of its event. `setVersion` installs the new checkout
   * version once the containers are prepared. If the transition throws, the
   * checkout version and the state at `current` are restored before the error
   * is rethrown, so a failed checkout leaves no partial update.
   */
  #transitionTo(
    current: VersionVector,
    target: VersionVector,
    retreatRecords: readonly HistoryRecord[],
    forwardRecords: readonly HistoryRecord[],
    changed: ReadonlySet<string>,
    setVersion: () => void,
  ): { beforeValues: Map<string, unknown>; preparedDiffs: Map<string, Diff> } {
    const subscribed = this.#hasEventSubscribers();
    const previousCheckoutVersion = this.#checkoutVersion;
    const previousDetached = this.#detached;
    let versionSet = false;
    let wholeBefore = new Map<string, unknown>();
    let beforeValues = new Map<string, unknown>();
    let preparedDiffs = new Map<string, Diff>();
    try {
      // Preparing leaves every container at `current` even when it throws
      // (#completeSnapshotSequence), so only a later failure needs a restore.
      const rebuilds = this.#prepareSnapshotTransition(
        [...forwardRecords, ...retreatRecords],
        current,
      );
      const retreat = this.#filterContainerRecords(retreatRecords, rebuilds, false);
      const forward = this.#filterContainerRecords(forwardRecords, rebuilds, false);
      const plan = this.#planSnapshotStates(
        retreatRecords,
        forwardRecords,
        rebuilds,
        subscribed,
      );
      if (subscribed) wholeBefore = this.#snapshotStateValues(plan);
      setVersion();
      versionSet = true;
      const recording: EventRecording | undefined = subscribed
        ? { beforeValues: new Map(), eventStates: new Map() }
        : undefined;
      if (this.#canTransitionRecords([...forward, ...retreat])) {
        this.#applyVersionTransition(retreat, forward, target, recording);
      } else if (
        retreat.length === 0 &&
        !hasMaterializedSequenceInsertions(forward, this.#containers)
      ) {
        this.#applyRecords(forward, recording);
      } else {
        if (subscribed) beforeValues = this.#captureContainerEventValues(changed);
        this.#rebuildFromHistory(target);
        return { beforeValues, preparedDiffs };
      }
      this.#applySnapshotStates(plan, retreatRecords, forwardRecords, target, recording);
      if (recording !== undefined) {
        beforeValues = recording.beforeValues;
        preparedDiffs = this.#recordedEventDiffs(recording);
      }
    } catch (error) {
      if (versionSet) {
        this.#checkoutVersion = previousCheckoutVersion;
        this.#detached = previousDetached;
        this.#rebuildFromHistory(current);
      }
      throw error;
    }
    for (const [key, value] of wholeBefore) {
      beforeValues.set(key, value);
      preparedDiffs.delete(key);
    }
    return { beforeValues, preparedDiffs };
  }

  #renewPeerId(): void {
    let peer = generatePeerId();
    while (peer === this.#peer || peer === 0xffff_ffff_ffff_ffffn) {
      peer = generatePeerId();
    }
    this.#peer = peer;
    this.#nextCounter = this.oplogVersion().get(peer) ?? 0;
    const peerStr = peerIdToString(peer);
    for (const listener of [...this.#peerIdSubscribers]) {
      listener(peerStr, this.#nextCounter);
    }
  }
  isShallow(): boolean {
    return this.#shallowRootStore !== undefined;
  }
  shallowSinceVV(): VersionVector {
    return this.#shallowStartVersion.clone();
  }
  shallowSinceFrontiers(): Frontiers {
    return this.#shallowRootFrontiers.map(formatOpId);
  }

  subscribe(listener: (event: LoroEventBatch) => void): Subscription {
    this.#subscribers.add(listener);
    return () => this.#subscribers.delete(listener);
  }

  /** Internal undo subscription (fires before container & doc subscribers). */
  _subscribeUndoInternal(listener: (event: InternalUndoEvent) => void): Subscription {
    this.#undoSubscribers.add(listener);
    return () => this.#undoSubscribers.delete(listener);
  }

  _subscribePeerId(listener: (peer: PeerID, nextCounter: number) => void): Subscription {
    this.#peerIdSubscribers.add(listener);
    return () => this.#peerIdSubscribers.delete(listener);
  }

  subscribeLocalUpdates(listener: (bytes: Uint8Array) => void): Subscription {
    this.#localUpdateSubscribers.add(listener);
    return () => this.#localUpdateSubscribers.delete(listener);
  }

  subscribeFirstCommitFromPeer(
    listener: (event: { peer: PeerID }) => void,
  ): Subscription {
    this.#firstCommitSubscribers.add(listener);
    return () => this.#firstCommitSubscribers.delete(listener);
  }

  subscribePreCommit(
    listener: (event: {
      changeMeta: Change;
      origin: string;
      modifier: ChangeModifier;
    }) => void,
  ): Subscription {
    this.#preCommitSubscribers.add(listener);
    return () => this.#preCommitSubscribers.delete(listener);
  }

  subscribeJsonpath(path: string, callback: () => void): Subscription {
    const matches = compileJsonPathEventMatcher(path);
    return this.subscribe((event) => {
      if (event.events.some(matches)) callback();
    });
  }

  JSONPath(path: string): unknown[] {
    const docRoot: JsonPathDocRoot = {
      [LORO_JSONPATH_DOC_ROOT]: true,
      getRoots: () => [...this.#rootsByName().values()],
      getRootByKey: (key) => this.#rootsByName().get(key),
      toJSON: () => this.toJSON(),
    };
    return evaluateJsonPath(docRoot, path);
  }

  getPathToContainer(id: ContainerID): Path | undefined {
    const container = this.getContainerById(id);
    if (container === undefined || this._isContainerUnreachable(container))
      return undefined;
    return containerPath(container);
  }

  getByPath(path: string): unknown {
    const parts = path.split("/");
    if (parts.length === 0 || parts.some((segment) => segment.length === 0)) {
      return undefined;
    }
    let value: unknown = this.#rootByName(parts[0]!);
    if (value === undefined) return undefined;
    for (const part of parts.slice(1)) {
      if (value instanceof LoroMap) {
        value = value.get(part);
      } else if (value instanceof LoroList) {
        const index = parseOptionalPathIndex(part);
        value = index === undefined ? undefined : value.get(index);
      } else if (value instanceof LoroText) {
        const index = parseOptionalPathIndex(part);
        if (index === undefined || index >= value.length) return undefined;
        value = value.charAt(index);
      } else if (value instanceof LoroTree) {
        value = treeNodeAtPath(value, part);
      } else if (value instanceof LoroTreeNode) {
        const index = parseOptionalPathIndex(part);
        value = index === undefined ? value.data.get(part) : value._childAt(index);
      } else {
        return undefined;
      }
      if (value === undefined) return undefined;
    }
    return value instanceof LoroTreeNode ? value.data : value;
  }

  getCursorPos(
    cursor: Cursor,
  ): { update?: Cursor; offset: number; side: Side } | undefined {
    const container = this.getContainerById(cursor.containerId());
    if (container === undefined || this._isContainerUnreachable(container))
      return undefined;
    const id = cursor._idValue();
    if (!(container instanceof LoroList || container instanceof LoroText))
      return undefined;
    const publicLength = container.length;
    if (container instanceof LoroText) return this.#textCursorPos(container, cursor);
    if (id === undefined) {
      return {
        offset: cursor.side() === -1 ? 0 : publicLength,
        side: cursor.side(),
      };
    }

    if (container instanceof LoroMovableList) {
      // Like Rust's `get_index_of_id`, a moved-away position resolves to undefined
      // and an alive pointed item returns its index without adding side === 1.
      const state = container._state;
      let position = state.positions.findById(id);
      if (position === undefined) {
        if (this.#snapshotSequences.has(container.id)) {
          const current = this.version();
          if (current.compare(this.#shallowRootVersion) !== -1) {
            this.#completeSnapshotSequence(container, container.id, current);
            position = container._state.positions.findById(id);
          }
        }
        if (position === undefined) return undefined;
      }
      if (position.element !== undefined && position.element.pos !== position) {
        return undefined;
      }
      if (!position.deleted) {
        return {
          offset: state.userIndexOf(position),
          side: cursor.side(),
        };
      }
      const offset = state.userIndexOf(position);
      const next = state.positionAt(offset);
      return next === undefined
        ? { offset, side: 1, update: new Cursor(container.id, undefined, 1, offset) }
        : { offset, side: -1, update: new Cursor(container.id, next.id, -1, offset) };
    }
    let target = container._sequence.findById(id);
    if (target === undefined) {
      if (this.#snapshotSequences.has(container.id)) {
        const current = this.version();
        if (current.compare(this.#shallowRootVersion) !== -1) {
          this.#completeSnapshotSequence(container, container.id, current);
          target = container._sequence.findById(id);
        }
      }
      if (target === undefined) return undefined;
    }
    const publicOffset = (element: SequenceElement): number =>
      container._sequence.visibleIndexOf(element) ?? 0;
    if (!target.deleted) {
      return {
        offset: publicOffset(target),
        side: cursor.side(),
      };
    }

    const next = container._sequence.nextVisible(target);
    if (next !== undefined) {
      const offset = publicOffset(next);
      return {
        offset,
        side: -1,
        update: new Cursor(container.id, next.id, -1, offset),
      };
    }
    const previous = container._sequence.previousVisible(target);
    if (previous !== undefined) {
      return {
        offset: publicLength,
        side: 1,
        update: new Cursor(container.id, previous.id, 1, publicLength),
      };
    }
    return {
      offset: 0,
      side: 0,
      update: new Cursor(container.id, undefined, 0, 0),
    };
  }

  /**
   * Resolves a Text cursor like Rust's `LoroDoc::query_pos`: a visible target
   * reports its own UTF-16 offset for every side; a deleted target reports the
   * UTF-16 length of the text before it, on the left side; an ID-less cursor
   * sits at the start for the left side and at the end otherwise. A target that
   * was never deleted but is not visible (a detached document before its
   * insertion) or is unknown has no position.
   */
  #textCursorPos(
    text: LoroText,
    cursor: Cursor,
  ): { update?: Cursor; offset: number; side: Side } | undefined {
    const id = cursor._idValue();
    if (id === undefined) {
      return { offset: cursor.side() === -1 ? 0 : text.length, side: cursor.side() };
    }
    let target = text._sequence.findById(id);
    if (target === undefined) {
      if (this.#snapshotSequences.has(text.id)) {
        const current = this.version();
        if (current.compare(this.#shallowRootVersion) !== -1) {
          this.#completeSnapshotSequence(text, text.id, current);
          target = text._sequence.findById(id);
        }
      }
      if (target === undefined) return undefined;
    }
    if (!target.deleted) {
      return {
        offset: text._sequence.visibleMetricOffsetOf(target, "utf16") ?? 0,
        side: cursor.side(),
      };
    }
    if (!text._sequence.someDeletion(target, () => true)) return undefined;
    const offset = text._sequence.visibleMetricOffsetOf(target, "utf16") ?? 0;
    const update = text.getCursor(offset, -1);
    return update === undefined ? { offset, side: -1 } : { offset, side: -1, update };
  }

  _subscribeContainer(
    container: LoroContainer,
    listener: (event: LoroEventBatch) => void,
  ): Subscription {
    const listeners = getOrCreate(
      this.#containerSubscribers,
      container.id,
      () => new Set(),
    );
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
      if (
        listeners.size === 0 &&
        this.#containerSubscribers.get(container.id) === listeners
      ) {
        this.#containerSubscribers.delete(container.id);
      }
    };
  }

  /**
   * Whether `container` is unreachable from the roots: it or an ancestor was
   * removed from its parent, or its tree node is under a deleted node, as in
   * Rust's `DocState::is_deleted`. `_isContainerDeleted` checks only the
   * container's own slot.
   */
  _isContainerUnreachable(container: LoroContainer): boolean {
    let last: LoroContainer = container;
    let depth = 0;
    let seen: Set<LoroContainer> | undefined;
    for (
      let current: LoroContainer | undefined = container;
      current !== undefined;
      current = current.parent()
    ) {
      depth += 1;
      if (depth > 32) {
        seen ??= new Set();
        if (seen.has(current)) return true;
        seen.add(current);
      }
      last = current;
      if (this._isContainerDeleted(current)) return true;
      const binding = current._parentLink?.binding;
      const parent = current.parent();
      if (
        binding?.kind === "tree" &&
        parent instanceof LoroTree &&
        parent._isNodeHidden(binding.record)
      ) {
        return true;
      }
    }
    return (
      last._codecId === undefined ||
      last._codecId.kind !== "root" ||
      isMergeableContainerId(last._codecId)
    );
  }

  _isContainerDeleted(container: LoroContainer): boolean {
    if (
      container._codecId?.kind === "root" &&
      !isMergeableContainerId(container._codecId)
    ) {
      // Plain roots are never considered deleted in DocState::is_deleted().
      return false;
    }
    const parent = container.parent();
    if (
      container._codecId !== undefined &&
      isMergeableContainerId(container._codecId) &&
      parent === undefined
    )
      return true;
    const binding =
      container._parentLink?.binding ??
      (parent === undefined ? undefined : recoverParentBinding(container, parent));
    if (binding?.kind === "map" && parent instanceof LoroMap) {
      const record = parent._entries.get(binding.key);
      return record === undefined || record.deleted || record.value !== container;
    }
    if (binding?.kind === "movable" && parent instanceof LoroMovableList) {
      return (
        !parent._state.isVisible(binding.element) || binding.element.value !== container
      );
    }
    if (binding?.kind === "sequence" && parent instanceof LoroList) {
      return binding.element.deleted || binding.element.value !== container;
    }
    if (binding?.kind === "tree" && parent instanceof LoroTree) {
      return binding.record.deleted || binding.record.data !== container;
    }
    return parent !== undefined;
  }

  /**
   * `isTracked` tells whether an op belongs to the calling UndoManager's
   * history (edits it recorded, including undone ones, and the ops its undo
   * and redo wrote). Without it, every op of this document's peer counts.
   */
  /** The lamport of op `counter` of `peer` (internal; used by UndoManager). */
  _lamportOf(peer: PeerID, counter: number): number {
    return this.#lamportAt({ peer: BigInt(peer), counter });
  }

  _getCounterEnd(peer: bigint): number {
    return Math.max(
      this.oplogVersion().get(peer) ?? 0,
      this.#pending !== undefined && this.#pending.id.peer === peer
        ? this.#nextOperationCounter(this.#pending)
        : 0,
    );
  }

  _frontiersCodec(): CodecId[] {
    return this.#frontiersCodec();
  }

  _causalVersionAt(frontiers: readonly CodecId[]): Map<bigint, number> {
    return this.#causalVersionAt(frontiers);
  }

  _isVersionAhead(later: readonly CodecId[], earlier: readonly CodecId[]): boolean {
    if (later.length === 0 && earlier.length === 0) return false;
    const laterVv = this.#causalVersionAt(later);
    const earlierVv = this.#causalVersionAt(earlier);
    let strictlyAhead = false;
    for (const [peer, counter] of earlierVv) {
      const lv = laterVv.get(peer) ?? 0;
      if (lv < counter) return false;
      if (lv > counter) strictlyAhead = true;
    }
    if (!strictlyAhead) {
      for (const [peer, counter] of laterVv) {
        if (counter > (earlierVv.get(peer) ?? 0)) {
          strictlyAhead = true;
          break;
        }
      }
    }
    return strictlyAhead;
  }

  _movedWithoutVisibleChange(from: readonly CodecId[], to: readonly CodecId[]): boolean {
    const key = (f: readonly CodecId[]): string =>
      f.map((id) => `${id.counter}@${id.peer}`).join(",");
    const fromKey = key(from);
    const toKey = key(to);
    if (fromKey === toKey) return true;
    for (const move of this.#unreportedMoves) {
      if (key(move.from) === fromKey && key(move.to) === toKey) return true;
    }
    return false;
  }

  _recordUnreportedMove(from: readonly CodecId[], to: readonly CodecId[]): void {
    if (
      from.length === to.length &&
      from.every((id, i) => id.peer === to[i]!.peer && id.counter === to[i]!.counter)
    ) {
      return;
    }
    this.#unreportedMoves.push({
      from: from.map((d) => ({ ...d })),
      to: to.map((d) => ({ ...d })),
    });
    if (this.#unreportedMoves.length > 32) {
      this.#unreportedMoves.shift();
    }
  }

  /** Whether `cid` or anything that holds it is deleted or hidden now. */
  _isContainerDeletedUncached(cid: ContainerID): boolean {
    return this.#containerRecovery(cid) !== ContainerRecovery.Live;
  }

  /**
   * Whether an edit of `container`, which nothing shows now, still matters: the
   * original can be shown again, with the state left in it. For what is below a
   * deleted tree node, only an undo asks, and only if the container is in
   * `version`: taking away a node that a step created undoes its content too.
   */
  #keepsEditsWhileHidden(container: LoroContainer, version: VersionVector): boolean {
    const recovery = this.#containerRecovery(container.id);
    if (recovery === ContainerRecovery.Mergeable) return true;
    if (recovery !== ContainerRecovery.Tree || this.#undoHistoryRead === undefined) {
      return false;
    }
    for (
      let current: LoroContainer | undefined = container;
      current !== undefined;
      current = current.parent()
    ) {
      const id = current._codecId;
      if (id?.kind === "normal" && id.counter >= (version.get(id.peer) ?? 0))
        return false;
    }
    return true;
  }

  /** The metadata of every node that `items` hides. */
  #nodesDeletedBy(
    cid: ContainerID,
    items: readonly { readonly action: string; readonly target: TreeID }[],
  ): ContainerID[] {
    const tree = this.getContainerById(cid);
    if (!(tree instanceof LoroTree)) return [];
    const deleted = items.flatMap(({ action, target }) => {
      const node = action === "delete" ? tree._nodes.get(target) : undefined;
      return node === undefined ? [] : [node];
    });
    return Array.from(tree._subtreeRecords(deleted), ({ data }) => data.id);
  }

  _containerPresence(cid: ContainerID): UndoPresence {
    const recovery = this.#containerRecovery(cid);
    if (recovery === ContainerRecovery.Live) return "alive";
    return recovery <= ContainerRecovery.Tree ? "hidden" : "gone";
  }

  /**
   * How `cid` could become reachable again: the most restrictive missing link
   * on the way to its root decides (Rust's `state::Recovery`).
   */
  #containerRecovery(cid: ContainerID): ContainerRecovery {
    const parsed = parseContainerId(cid);
    if (parsed.kind === "root" && !isMergeableContainerId(parsed)) {
      // Top-level roots remain alive for undo ownership even when deleted/hidden.
      return ContainerRecovery.Live;
    }
    const container = this.getContainerById(cid);
    if (container === undefined) return ContainerRecovery.Recreated;
    let recovery = ContainerRecovery.Live;
    const missing = (link: ContainerRecovery): void => {
      if (link > recovery) recovery = link;
    };
    let last: LoroContainer = container;
    let depth = 0;
    let seen: Set<LoroContainer> | undefined;
    for (
      let current: LoroContainer | undefined = container;
      current !== undefined;
      current = current.parent()
    ) {
      depth += 1;
      if (depth > 32) {
        seen ??= new Set();
        if (seen.has(current)) return ContainerRecovery.Recreated;
        seen.add(current);
      }
      last = current;
      const parent = current.parent();
      const binding: ReturnType<typeof recoverParentBinding> =
        current._parentLink?.binding ??
        (parent === undefined ? undefined : recoverParentBinding(current, parent));
      if (
        current._codecId !== undefined &&
        isMergeableContainerId(current._codecId) &&
        parent === undefined
      ) {
        return ContainerRecovery.Recreated;
      }
      if (binding?.kind === "map" && parent instanceof LoroMap) {
        const record = parent._entries.get(binding.key);
        if (record === undefined || record.deleted || record.value !== current) {
          if (
            current._codecId !== undefined &&
            isMergeableContainerId(current._codecId)
          ) {
            missing(ContainerRecovery.Mergeable);
          } else {
            return ContainerRecovery.Recreated;
          }
        }
      } else if (binding?.kind === "movable" && parent instanceof LoroMovableList) {
        if (
          !parent._state.isVisible(binding.element) ||
          binding.element.value !== current
        ) {
          missing(ContainerRecovery.Movable);
        }
      } else if (binding?.kind === "sequence" && parent instanceof LoroList) {
        if (binding.element.deleted || binding.element.value !== current) {
          return ContainerRecovery.Recreated;
        }
      } else if (binding?.kind === "tree" && parent instanceof LoroTree) {
        if (binding.record.data !== current) return ContainerRecovery.Recreated;
        if (parent._isNodeHidden(binding.record)) missing(ContainerRecovery.Tree);
      } else if (parent !== undefined) {
        return ContainerRecovery.Recreated;
      }
    }
    if (
      last._codecId === undefined ||
      last._codecId.kind !== "root" ||
      isMergeableContainerId(last._codecId)
    ) {
      return ContainerRecovery.Recreated;
    }
    return recovery;
  }

  _containerParentCid(cid: ContainerID): ContainerID | undefined {
    const container = this.getContainerById(cid);
    return container?.parent()?.id;
  }

  /**
   * Whether `cid` is hidden by a deleted or replaced movable-list item. A move
   * can bring the original back; an undo makes a copy. Only decide on the
   * current state.
   */
  _needsMovableCopy(cid: ContainerID): boolean {
    return this.#containerRecovery(cid) === ContainerRecovery.Movable;
  }

  /** Whether only a new copy can stand for `cid`. Only decide on the current state. */
  _needsCopy(cid: ContainerID): boolean {
    return this.#containerRecovery(cid) >= ContainerRecovery.Movable;
  }

  _isContainerUnknown(cid: ContainerID): boolean {
    const container = this.getContainerById(cid);
    if (container !== undefined) return container instanceof LoroUnknown;
    const parsed = parseContainerId(cid);
    return typeof parsed.containerType !== "string";
  }

  _treePlacementAt(tree: LoroTree, nodeId: TreeID): UndoTreePlacement | undefined {
    const record = tree._nodes.get(nodeId);
    if (record === undefined) return undefined;
    return {
      parent: record.parent === undefined ? undefined : formatTreeId(record.parent),
      index: record.deleted ? 0 : tree._indexOf(record),
      fractionalIndex: bytesToHex(record.position),
      placedBy: { peer: record.writer.peer, lamport: record.writer.lamport },
      deleted: record.deleted,
    };
  }

  _styleExpand(key: string): TextStyleExpand {
    return this.#textStyleExpand(key);
  }

  _treeStyleExpand(key: string): TextStyleExpand | undefined {
    const baseKey = key.split(":", 1)[0]!;
    return this.#textStyles.get(baseKey) ?? this.#defaultTextStyle;
  }

  _captureContainerSnapshot(container: LoroContainer): UndoContainerSnapshot {
    const id = container.id;
    if (container instanceof LoroText) {
      return { id, kind: "Text", delta: container.toDelta() };
    }
    if (container instanceof LoroCounter) {
      container._ensureHydrated();
      return { id, kind: "Counter", increments: container._sum.increments() };
    }
    if (container instanceof LoroMovableList) {
      const elements = container._state.visibleElements();
      return {
        id,
        kind: "MovableList",
        items: elements.map((e) =>
          isContainer(e.value)
            ? this._captureContainerSnapshot(e.value)
            : cloneRuntimeValue(e.value),
        ),
        elementIds: elements.map((e) => ({ peer: e.peer, lamport: e.lamport })),
      };
    }
    if (container instanceof LoroList) {
      return {
        id,
        kind: "List",
        items: container
          ._visibleElements()
          .map((e) =>
            isContainer(e.value)
              ? this._captureContainerSnapshot(e.value)
              : cloneRuntimeValue(e.value),
          ),
      };
    }
    if (container instanceof LoroMap) {
      return {
        id,
        kind: "Map",
        entries: container
          .entries()
          .map(([k, v]) => [
            k,
            isContainer(v)
              ? this._captureContainerSnapshot(v)
              : cloneRuntimeValue(v as RuntimeValue),
          ]),
      };
    }
    if (container instanceof LoroTree) {
      const nodes: {
        target: TreeID;
        parent: TreeID | undefined;
        fractionalIndex: string;
        meta: (readonly [string, unknown])[];
      }[] = [];
      // Parents first and siblings in order. The tree itself may be out of reach
      // (a peer's write that lost), which makes every node handle look deleted.
      for (const record of container._subtreeRecords(container._childrenOf(undefined))) {
        nodes.push({
          target: formatTreeId(record.id),
          parent: record.parent === undefined ? undefined : formatTreeId(record.parent),
          fractionalIndex: bytesToHex(record.position),
          meta: record.data
            .entries()
            .map(([k, v]) => [
              k,
              isContainer(v)
                ? this._captureContainerSnapshot(v)
                : cloneRuntimeValue(v as RuntimeValue),
            ]),
        });
      }
      return { id, kind: "Tree", nodes };
    }
    return { id, kind: "Map", entries: [] };
  }

  _captureHistoryContainerSnapshot(
    cid: ContainerID,
    atVersion: ReadonlyMap<bigint, number>,
  ): UndoContainerSnapshot | undefined {
    const existing = this.getContainerById(cid);
    if (existing === undefined) return undefined;
    const target = versionVectorFromMap(atVersion);
    const current = this.#checkoutVersion?.clone() ?? this.#historyVersion();
    if (current.compare(target) === 0) {
      return this._captureContainerSnapshot(existing);
    }
    const fork = this.forkAt(this.#frontiersForVersion(target).map(formatOpId));
    const c = fork.getContainerById(cid);
    return c === undefined ? undefined : fork._captureContainerSnapshot(c);
  }

  #createContainerFromSnapshot(
    snapshot: UndoContainerSnapshot,
    kindHint?: ContainerType,
  ): Container {
    const kind = (kindHint ?? snapshot.kind) as ContainerType;
    const child = createContainer(kind) as Container;
    this.#restoreContainerSnapshot(child, snapshot);
    return child;
  }

  #restoreContainerSnapshot(
    container: LoroContainer,
    snapshot: UndoContainerSnapshot,
  ): void {
    if (container instanceof LoroMap && snapshot.kind === "Map") {
      for (const [k, v] of snapshot.entries) {
        if (isUndoSnapshot(v)) {
          container.setContainer(k, this.#createContainerFromSnapshot(v));
        } else if (isContainer(v)) {
          const fresh = createContainer(v.kind()) as Container;
          restoreBlueprint(fresh, captureBlueprint(v));
          container.setContainer(k, fresh);
        } else {
          container.set(k, cloneRuntimeValue(v as RuntimeValue));
        }
      }
    } else if (container instanceof LoroText && snapshot.kind === "Text") {
      container._applyDeltaInternal(snapshot.delta);
    } else if (container instanceof LoroCounter && snapshot.kind === "Counter") {
      for (const part of snapshot.increments) container.increment(part);
    } else if (
      container instanceof LoroList &&
      (snapshot.kind === "List" || snapshot.kind === "MovableList")
    ) {
      for (const item of snapshot.items) {
        if (isUndoSnapshot(item)) {
          container.pushContainer(this.#createContainerFromSnapshot(item));
        } else if (isContainer(item)) {
          const fresh = createContainer(item.kind()) as Container;
          restoreBlueprint(fresh, captureBlueprint(item));
          container.pushContainer(fresh);
        } else {
          container.push(cloneRuntimeValue(item as RuntimeValue));
        }
      }
    } else if (container instanceof LoroTree && snapshot.kind === "Tree") {
      const idMap = new Map<TreeID, TreeID>();
      for (const node of snapshot.nodes) {
        const parent = node.parent === undefined ? undefined : idMap.get(node.parent);
        const created = container.createNode(parent);
        idMap.set(node.target, created.id);
        for (const [k, v] of node.meta) {
          if (isUndoSnapshot(v)) {
            created.data.setContainer(k, this.#createContainerFromSnapshot(v));
          } else {
            created.data.set(k, cloneRuntimeValue(v as RuntimeValue));
          }
        }
      }
    }
  }

  /** Notes the copy of every container in `snapshot`, not only the outermost. */
  #recordSnapshotCopies(
    snapshot: UndoContainerSnapshot,
    copy: LoroContainer,
    record: (original: ContainerID, copy: LoroContainer) => void,
  ): void {
    record(snapshot.id, copy);
    const child = (value: unknown, copied: unknown): void => {
      if (isUndoSnapshot(value) && copied instanceof LoroContainer) {
        this.#recordSnapshotCopies(value, copied, record);
      }
    };
    if (snapshot.kind === "Map" && copy instanceof LoroMap) {
      for (const [key, value] of snapshot.entries) child(value, copy.get(key));
    } else if (snapshot.kind === "List" || snapshot.kind === "MovableList") {
      if (!(copy instanceof LoroList) || !snapshot.items.some(isUndoSnapshot)) return;
      const copied = copy.toArray();
      snapshot.items.forEach((value, index) => child(value, copied[index]));
    } else if (snapshot.kind === "Tree" && copy instanceof LoroTree) {
      // The order `_captureContainerSnapshot` lists them in.
      const copied = copy._subtreeRecords(copy._childrenOf(undefined));
      snapshot.nodes.forEach((node, index) => {
        const data = copied[index]?.data;
        if (data === undefined) return;
        record(`cid:${node.target}:Map`, data);
        for (const [key, value] of node.meta) child(value, data.get(key));
      });
    }
  }

  /** Creates a node in the copy of a tree. Its id is the id of the op that creates it. */
  #createTreeNodeCopy(
    tree: LoroTree,
    parent: CodecId | undefined,
    position: Uint8Array,
  ): TreeNodeRecord {
    const pending = this.#ensurePending();
    const subject = { peer: this.#peer, counter: this.#nextOperationCounter(pending) };
    this.#appendAndApply(tree, { type: "tree-create", subject, parent, position }, 1);
    return tree._nodes.get(formatTreeId(subject))!;
  }

  /**
   * Copies `node`, its data and the nodes below it from the tree that holds it
   * into `tree`, an earlier copy of that tree which has no such node.
   */
  #copyTreeNodeFromOriginal(
    node: TreeID,
    tree: LoroTree,
    parent: CodecId | undefined,
    position: Uint8Array,
    record: (original: ContainerID, copy: LoroContainer) => void,
  ): void {
    const source = this.getContainerById(treeMetaCid(node))?.parent();
    const root = source instanceof LoroTree ? source._nodes.get(node) : undefined;
    const pending = [{ from: root, parent, position }];
    for (let next = pending.pop(); next !== undefined; next = pending.pop()) {
      const { from } = next;
      const copy = this.#createTreeNodeCopy(tree, next.parent, next.position);
      if (from === undefined || !(source instanceof LoroTree)) {
        record(treeMetaCid(node), copy.data);
        continue;
      }
      const data = this._captureContainerSnapshot(from.data);
      this.#restoreContainerSnapshot(copy.data, data);
      this.#recordSnapshotCopies(data, copy.data, record);
      for (const child of [...source._childrenOf(from.id)].reverse()) {
        pending.push({ from: child, parent: copy.id, position: child.position });
      }
    }
  }

  _stepOps(peer: bigint, range: CounterSpan): StepOps | undefined {
    if (range.start >= range.end) return undefined;
    const first = this.#lamportAt({ peer, counter: range.start });
    const last = this.#lamportAt({ peer, counter: range.end - 1 });
    return new StepOps(peer, first, last);
  }

  _splitSpanBasedOnDeps(
    peer: bigint,
    range: CounterSpan,
  ): { span: CounterSpan; deps: CodecId[] }[] {
    if (range.start >= range.end) return [];
    const records = this.#historyByPeer.get(peer) ?? [];
    const result: { span: CounterSpan; deps: CodecId[] }[] = [];
    let currentStart = -1;
    let currentEnd = -1;
    let currentDeps: CodecId[] = [];
    const firstIdx = Math.max(0, lowerBoundHistory(records, range.start + 1) - 1);
    for (let i = firstIdx; i < records.length; i += 1) {
      const record = records[i]!;
      const cStart = record.change.id.counter;
      const cEnd = cStart + changeLength(record.change);
      if (cStart >= range.end) break;
      if (cEnd <= range.start) continue;
      const overlapStart = Math.max(cStart, range.start);
      const overlapEnd = Math.min(cEnd, range.end);
      const recordDeps =
        overlapStart === cStart
          ? record.change.dependencies.map((d) => ({ ...d }))
          : [{ peer, counter: overlapStart - 1 }];
      const contiguous =
        currentStart >= 0 &&
        currentEnd === overlapStart &&
        recordDeps.length === 1 &&
        recordDeps[0]!.peer === peer &&
        recordDeps[0]!.counter === overlapStart - 1;
      if (contiguous) {
        currentEnd = overlapEnd;
      } else {
        if (currentStart >= 0) {
          result.push({
            span: { start: currentStart, end: currentEnd },
            deps: currentDeps,
          });
        }
        currentStart = overlapStart;
        currentEnd = overlapEnd;
        currentDeps = recordDeps;
      }
    }
    if (currentStart >= 0) {
      result.push({
        span: { start: currentStart, end: currentEnd },
        deps: currentDeps,
      });
    }
    return result;
  }

  _forEachOtherPeerOpAfterDeps(
    deps: readonly CodecId[],
    ownPeer: bigint,
    maxLamport: number,
    visit: (op: UndoHistoryOp) => void,
  ): void {
    const depsVersion = this.#causalVersionAt(deps);
    for (const [peer, records] of this.#historyByPeer) {
      if (peer === ownPeer) continue;
      const afterCounter = depsVersion.get(peer) ?? 0;
      const startIdx = Math.max(0, lowerBoundHistory(records, afterCounter + 1) - 1);
      for (let i = startIdx; i < records.length; i += 1) {
        const record = records[i]!;
        if (record.change.lamport > maxLamport) break;
        const cEnd = record.change.id.counter + changeLength(record.change);
        if (cEnd <= afterCounter) continue;
        for (const op of record.change.operations) {
          if (op.counter + op.length <= afterCounter) continue;
          const writer = operationWriter(record.change, op);
          if (writer.lamport > maxLamport) break;
          const cid = formatContainerId(op.container);
          const content = op.content;
          if (content.type === "map-insert") {
            const parentContainer = this.#containers.get(cid);
            if (parentContainer === undefined) continue;
            const raw = this.#decodeRuntimeValue(
              content.value,
              record.keys,
              { peer, counter: op.counter },
              parentContainer,
            );
            const isChild = content.value.type === "container-type";
            const childId = isChild
              ? formatContainerId({
                  kind: "normal",
                  peer,
                  counter: op.counter,
                  containerType: containerTypeFromRawByte(content.value.value),
                })
              : undefined;
            visit({
              kind: "map-set",
              cid,
              key: content.key,
              writer,
              value: isChild ? undefined : raw,
              deleted: false,
              ...(childId !== undefined ? { childId } : {}),
            });
          } else if (content.type === "map-delete") {
            visit({
              kind: "map-set",
              cid,
              key: content.key,
              writer,
              value: undefined,
              deleted: true,
            });
          } else if (content.type === "movable-list-set") {
            const parentContainer = this.#containers.get(cid);
            if (parentContainer === undefined) continue;
            const raw = this.#decodeRuntimeValue(
              content.value,
              record.keys,
              { peer, counter: op.counter },
              parentContainer,
            );
            const isChild = content.value.type === "container-type";
            const childId = isChild
              ? formatContainerId({
                  kind: "normal",
                  peer,
                  counter: op.counter,
                  containerType: containerTypeFromRawByte(content.value.value),
                })
              : undefined;
            visit({
              kind: "movable-set",
              cid,
              elementId: content.elementId,
              writer,
              value: isChild ? undefined : raw,
              ...(childId !== undefined ? { childId } : {}),
            });
          } else if (content.type === "movable-list-move") {
            visit({
              kind: "movable-move",
              cid,
              elementId: content.elementId,
              writer,
              posId: { peer, counter: op.counter },
            });
          }
        }
      }
    }
  }

  _diffUndoRange(
    from: readonly CodecId[],
    to: readonly CodecId[],
    options: {
      changesOnly: boolean;
      onAtFrom?: () => void;
      onAtTo?: (batch: UndoDiffBatch) => void;
    },
  ): {
    readonly diff: UndoDiffBatch;
    /**
     * With `changesOnly`, the actual change (if any) of each container that
     * `diff` has in full because it came back; see `UndoManager.#selectChanges`.
     */
    readonly kept: Map<ContainerID, UndoDiff | undefined>;
    readonly treePlacementsAtDeps: Map<ContainerID, Map<TreeID, UndoTreePlacement>>;
    readonly mapDepsWriters: Map<ContainerID, Map<string, IdLp | undefined>>;
    readonly movableSnapshots: Map<
      ContainerID,
      {
        readonly before: {
          alive: boolean;
          readonly elements: MovableUndoElement[];
        };
        readonly after: {
          alive: boolean;
          readonly elements: MovableUndoElement[];
        };
      }
    >;
  } {
    const fromVersion = this.#causalVersionAt(from);
    const toVersion = this.#causalVersionAt(to);
    const forwardRecords = this.#recordsInVersionRange(
      versionVectorFromMap(fromVersion),
      versionVectorFromMap(toVersion),
    );
    const retreatRecords = this.#recordsInVersionRange(
      versionVectorFromMap(toVersion),
      versionVectorFromMap(fromVersion),
    );
    const allRecords = [...forwardRecords, ...retreatRecords];
    const changed = changedContainerIds(allRecords);

    const batch = new UndoDiffBatch();
    batch.changesOnly = options.changesOnly;
    const prevChangesOnly = this.#changesOnlyDiff;
    const prevSkipRevivedTree = this.#skipRevivedTreeSubtree;
    const savedVersion = this.#checkoutVersion?.clone();
    const savedDetached = this.#detached;
    const mapDepsWriters = new Map<ContainerID, Map<string, IdLp | undefined>>();
    const treePlacementsAtDeps = new Map<ContainerID, Map<TreeID, UndoTreePlacement>>();
    const movableSnapshots = new Map<
      ContainerID,
      {
        readonly before: {
          alive: boolean;
          readonly elements: MovableUndoElement[];
        };
        readonly after: {
          alive: boolean;
          readonly elements: MovableUndoElement[];
        };
      }
    >();
    const movableContainers = new Set<LoroMovableList>();
    for (const cid of changed) {
      const c = this.getContainerById(cid as ContainerID);
      if (c instanceof LoroMovableList) movableContainers.add(c);
    }

    const includesBefore = (id: CodecId): boolean =>
      id.counter < (toVersion.get(id.peer) ?? 0);
    const includesAfter = (id: CodecId): boolean =>
      id.counter < (fromVersion.get(id.peer) ?? 0);
    for (const list of movableContainers) {
      this._ensureContainerHydrated(list);
      if (this.#snapshotSequences.get(list.id)?.kind === "hydrated") {
        this.#completeSnapshotSequence(
          list,
          list.id,
          this.#checkoutVersion ?? this.#historyVersion(),
        );
      }
      if (!list._state.historyComplete) {
        this.#rebuildFromHistory(this.#checkoutVersion);
      }
      // `alive` is filled in while the state is at each end of the range.
      movableSnapshots.set(list.id, {
        before: {
          alive: true,
          elements: list._state.undoSnapshotAt(includesBefore),
        },
        after: {
          alive: true,
          elements: list._state.undoSnapshotAt(includesAfter),
        },
      });
    }

    for (const record of retreatRecords) {
      for (const op of record.change.operations) {
        const cid = formatContainerId(op.container);
        if (op.content.type === "map-insert" || op.content.type === "map-delete") {
          const opWriter = operationWriter(record.change, op);
          // Only what the step's deps include: a peer's concurrent write
          // can come before the step's op too, and an undo gives way to it.
          const prev = this.#previousMapOperation(
            op.container,
            op.content.key,
            opWriter,
            includesBefore,
          );
          let map = mapDepsWriters.get(cid);
          if (map === undefined) {
            map = new Map();
            mapDepsWriters.set(cid, map);
          }
          if (!map.has(op.content.key)) {
            map.set(
              op.content.key,
              prev === undefined
                ? undefined
                : operationWriter(prev.record.change, prev.operation),
            );
          }
        } else if (
          op.content.type === "tree-create" ||
          op.content.type === "tree-move" ||
          op.content.type === "tree-delete"
        ) {
          const tree = this.getContainerById(cid);
          if (tree instanceof LoroTree) {
            const nodeId = formatTreeId(op.content.subject);
            const moves = this.#ensureTreeMoves(tree, this.version());
            const prev = moves.placementAt(op.content.subject, toVersion);
            let map = treePlacementsAtDeps.get(cid);
            if (map === undefined) {
              map = new Map();
              treePlacementsAtDeps.set(cid, map);
            }
            if (!map.has(nodeId)) {
              if (prev === undefined || prev.deleted) {
                map.set(nodeId, {
                  parent: undefined,
                  index: 0,
                  fractionalIndex: bytesToHex(DEFAULT_TREE_POSITION),
                  ...(prev !== undefined
                    ? {
                        placedBy: {
                          peer: prev.writer.peer,
                          lamport: prev.writer.lamport,
                        },
                      }
                    : {}),
                  deleted: true,
                });
              } else {
                map.set(nodeId, {
                  parent:
                    prev.parent === undefined ? undefined : formatTreeId(prev.parent),
                  index: 0,
                  fractionalIndex: bytesToHex(prev.position),
                  placedBy: { peer: prev.writer.peer, lamport: prev.writer.lamport },
                  deleted: false,
                });
              }
            }
          }
        }
      }
    }

    const convert = (cid: ContainerID, d: Diff, full = false): UndoDiff | undefined =>
      this.#publicDiffToUndoDiff(
        full,
        d,
        this.getContainerById(cid),
        mapDepsWriters.get(cid),
        treePlacementsAtDeps.get(cid),
        toVersion,
      );
    const kept = new Map<ContainerID, UndoDiff | undefined>();
    const populateBatch = (publicDiffs: [ContainerID, Diff][]): void => {
      for (const [cid, d] of publicDiffs) {
        const undoDiff = convert(cid, d, history.full.has(cid));
        if (undoDiff !== undefined) batch.upsert(cid, undoDiff);
      }
      for (const [cid, { diff, originalOnly }] of history.hidden) {
        const undoDiff = convert(cid, diff);
        if (undoDiff === undefined) continue;
        batch.upsert(cid, undoDiff);
        if (originalOnly) (batch.originalOnly ??= new Set()).add(cid);
      }
      for (const [cid, d] of history.kept) {
        const change = d === undefined ? undefined : convert(cid, d);
        if (options.changesOnly) {
          kept.set(cid, change);
        } else if (change === undefined) {
          batch.delete(cid);
          (batch.returned ??= new Set()).add(cid);
        } else {
          batch.upsert(cid, change);
        }
      }
    };
    const prevHistory = this.#undoHistoryRead;
    // A list that a deleted item or key holds at one end was copied or came
    // back as a whole; only one that is itself at both ends has a plan.
    const readLiveness = (end: "before" | "after") => (): void => {
      for (const [cid, snapshot] of movableSnapshots) {
        snapshot[end].alive = this.#containerRecovery(cid) <= ContainerRecovery.Tree;
      }
    };
    const readBefore = readLiveness("before");
    const readAfter = readLiveness("after");
    const history: UndoHistoryRead = {
      full: new Set(),
      kept: new Map(),
      hidden: new Map(),
      onAtTo: readBefore,
    };
    try {
      this.#undoHistoryRead = history;
      this.#changesOnlyDiff = options.changesOnly;
      this.#skipRevivedTreeSubtree = options.changesOnly;
      const publicDiffs = this.#diffWithHook(
        from.map(formatOpId),
        to.map(formatOpId),
        false,
        () => {
          readAfter();
          options.onAtFrom?.();
        },
        options.onAtTo !== undefined
          ? (diffs) => {
              populateBatch(diffs);
              options.onAtTo!(batch);
            }
          : undefined,
      ) as [ContainerID, Diff][];
      if (options.onAtTo === undefined) {
        populateBatch(publicDiffs);
      }
    } finally {
      this.#changesOnlyDiff = prevChangesOnly;
      this.#skipRevivedTreeSubtree = prevSkipRevivedTree;
      this.#undoHistoryRead = prevHistory;
      this.#checkoutVersion = savedVersion;
      this.#detached = savedDetached;
    }

    return { diff: batch, kept, treePlacementsAtDeps, mapDepsWriters, movableSnapshots };
  }

  #publicDiffToUndoDiff(
    full: boolean,
    diff: Diff,
    container: LoroContainer | undefined,
    depsWriters: ReadonlyMap<string, IdLp | undefined> | undefined,
    depsTree: ReadonlyMap<TreeID, UndoTreePlacement> | undefined,
    _toVersion: ReadonlyMap<bigint, number>,
  ): UndoDiff | undefined {
    if (diff.type === "text") {
      return { type: "text", diff: publicDeltaToUndoTextDelta(diff.diff) };
    }
    if (diff.type === "list") {
      return {
        type: "list",
        diff: publicDeltaToUndoListDelta(diff.diff),
        ...(container instanceof LoroMovableList ? { isMovable: true } : {}),
      };
    }
    if (diff.type === "counter") {
      return { type: "counter", sum: counterDiffSum(diff) };
    }
    if (diff.type === "map") {
      const updated = new Map<string, UndoMapEntry>();
      for (const [key, value] of Object.entries(diff.updated)) {
        const childId = diffContainerId(value);
        const writer = depsWriters?.get(key);
        if (value === undefined) {
          updated.set(key, {
            value: undefined,
            deleted: true,
            ...(writer !== undefined ? { writer } : {}),
          });
        } else if (childId !== undefined) {
          const parsed = parseContainerId(childId);
          const mergeable = isMergeableContainerId(parsed);
          // Child state is populated ONCE from its own diff entry in decided.diff (Bug C).
          updated.set(key, {
            value: undefined,
            deleted: false,
            childId,
            isMergeable: mergeable,
            ...(writer !== undefined ? { writer } : {}),
          });
        } else {
          updated.set(key, {
            value,
            deleted: false,
            ...(writer !== undefined ? { writer } : {}),
          });
        }
      }
      return { type: "map", updated };
    }
    if (diff.type === "tree") {
      // A tree that kept its state gets each touched node's placement back, as
      // a recorded inverse does. The public diff leaves out nodes that are
      // hidden at both ends, such as a child that a revert deleted below a node
      // the step then deletes: an earlier step that revives the node needs the
      // child in place. A tree that came back with its container is there in
      // full: the step makes a copy, which needs every node and not only the
      // ones that the step touched.
      if (depsTree !== undefined && container instanceof LoroTree && !full) {
        const hidden = new Set<TreeID>();
        // The last item of a node decides: one that moves below a revived parent
        // is deleted and created again.
        for (const item of diff.diff) {
          if (item.action === "delete") hidden.add(item.target);
          else hidden.delete(item.target);
        }
        return {
          type: "tree",
          diff: this.#treeInverseItems(container, depsTree, (node) => hidden.has(node)),
        };
      }
      const items: UndoTreeDiffItem[] = [];
      for (const item of diff.diff) {
        const prev = depsTree?.get(item.target);
        if (item.action === "delete") {
          items.push({
            action: "delete",
            target: item.target,
            oldParent: item.oldParent,
            oldIndex: item.oldIndex,
            ...(prev?.placedBy !== undefined ? { placedBy: prev.placedBy } : {}),
          });
        } else if (item.action === "create") {
          items.push({
            action: "create",
            target: item.target,
            parent: item.parent,
            index: item.index,
            fractionalIndex: item.fractionalIndex,
            ...(prev?.placedBy !== undefined ? { placedBy: prev.placedBy } : {}),
          });
        } else {
          items.push({
            action: "move",
            target: item.target,
            parent: item.parent,
            index: item.index,
            fractionalIndex: item.fractionalIndex,
            ...(prev?.placedBy !== undefined ? { placedBy: prev.placedBy } : {}),
          });
        }
      }
      return { type: "tree", diff: items };
    }
    return undefined;
  }

  _applyRawUndoMark(
    text: LoroText,
    start: number,
    end: number,
    key: string,
    value: Value,
    expand?: TextStyleExpand,
  ): { readonly written: IdLp; readonly startId: CodecId } | undefined {
    const bounds = text._undoMarkEntityBounds(start, end);
    if (bounds === undefined) return undefined;
    const pending = this.#ensurePending();
    const encoded = this.#encodeRuntimeValue(value, pending);
    const info = textStyleInfoByte(expand ?? this.#textStyleExpand(key), value == null);
    const op = this.#appendAndApply(
      text,
      {
        type: "text-mark",
        start: bounds.entityStart,
        end: bounds.entityEnd,
        key,
        value: encoded,
        info,
      },
      1,
    );
    this.#appendAndApply(text, { type: "text-mark-end" }, 1);
    return {
      written: {
        peer: pending.id.peer,
        lamport: pending.lamport + op.counter - pending.id.counter,
      },
      startId: { peer: pending.id.peer, counter: op.counter },
    };
  }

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
  ): IdLp | undefined {
    const pending = this.#ensurePending();
    let op: DecodedOperation;
    // The op that places the value; a child's content follows it.
    const placedAt = this.#nextOperationCounter(pending);
    if (snapshot !== undefined) {
      const child = this.#createContainerFromSnapshot(snapshot);
      const attached = isSet
        ? this._movableSetContainer(list, index, child)
        : this._listInsertContainer(list, index, child);
      this.#recordSnapshotCopies(snapshot, attached, (original, copy) => {
        containerRemap?.set(original, copy);
        populatedChildren?.add(original);
        newCopies?.push([original, copy.id]);
        const orig = this.getContainerById(original);
        if (orig instanceof LoroMovableList && copy instanceof LoroMovableList) {
          recreatedMovableLists?.push({ orig, attached: copy });
        }
      });
      return {
        peer: pending.id.peer,
        lamport: pending.lamport + placedAt - pending.id.counter,
      };
    }
    if (isContainer(value)) {
      const child = createContainer(value.kind()) as Container;
      const attached = isSet
        ? this._movableSetContainer(list, index, child)
        : this._listInsertContainer(list, index, child);
      containerRemap?.set(value.id, attached);
      newCopies?.push([value.id, attached.id]);
      // Only restore blueprint if there is no checkout diff map; when diffEntries is
      // present, an absent entry means the child was empty at `before` and stays empty.
      if (diffEntries === undefined) {
        restoreBlueprint(attached, captureBlueprint(value));
        populatedChildren?.add(value.id);
      }
      if (value instanceof LoroMovableList && attached instanceof LoroMovableList) {
        recreatedMovableLists?.push({ orig: value, attached });
      }
      return {
        peer: pending.id.peer,
        lamport: pending.lamport + placedAt - pending.id.counter,
      };
    }
    const encoded = this.#encodeRuntimeValue(
      cloneRuntimeValue(value as RuntimeValue),
      pending,
    );
    if (isSet) {
      const elem = list._state.elementAt(index)!;
      op = this.#appendAndApply(
        list,
        {
          type: "movable-list-set",
          elementId: { peer: elem.peer, lamport: elem.lamport },
          value: encoded,
        },
        1,
      );
    } else {
      op = this.#appendAndApply(
        list,
        {
          type: "movable-list-insert",
          position: this.#movableOpIndexForInsert(list, index),
          values: [encoded],
        },
        1,
      );
    }
    return {
      peer: pending.id.peer,
      lamport: pending.lamport + op.counter - pending.id.counter,
    };
  }

  /** The visible elements of `list` at the version that `included` describes. */
  #movableElementsAt(
    list: LoroMovableList,
    included: (id: CodecId) => boolean,
  ): MovableUndoElement[] {
    if (this.#snapshotSequences.get(list.id)?.kind === "hydrated") {
      this.#completeSnapshotSequence(
        list,
        list.id,
        this.#checkoutVersion ?? this.#historyVersion(),
      );
    }
    if (list._state.historyComplete) return list._state.undoSnapshotAt(included);
    // A snapshot that its own history does not reproduce: only the present is known.
    return list._state.visibleElements().map((element) => ({
      id: { peer: element.peer, lamport: element.lamport },
      position: list._state.positionWriterOf(element),
      valueWriter: { ...element.valueWriter },
      value: element.value,
    }));
  }

  _applyMovableMove(list: LoroMovableList, from: number, to: number): IdLp | undefined {
    const pending = this.#ensurePending();
    this._movableMove(list, from, to);
    const last = pending.operations[pending.operations.length - 1]!;
    return {
      peer: pending.id.peer,
      lamport: pending.lamport + last.counter - pending.id.counter,
    };
  }

  _applyMovableDelete(list: LoroMovableList, index: number): void {
    this.#deleteMovableElements(list, index, 1);
  }

  _applyUndoStep(
    decided: DecideResult,
    viewMap: Map<ContainerID, ContainerID>,
    elementRemap: ElementRemap,
    replyToken: number,
    stepDeps: readonly (readonly CodecId[])[],
  ): {
    readonly restoreLog: RestoreLog;
    readonly newCopies: [ContainerID, ContainerID][];
    readonly callbackError: { readonly error: unknown } | undefined;
  } {
    // Bug B: pre-check unknown containers BEFORE mutating state.
    for (const [rawCid, d] of decided.diff) {
      if (this._isContainerUnknown(rawCid)) {
        throw new Error(`Unknown container type cannot be modified: ${rawCid}`);
      }
      if (d.type === "map") {
        for (const entry of d.updated.values()) {
          if (entry.childId !== undefined && this._isContainerUnknown(entry.childId)) {
            throw new Error(`Unknown container type cannot be created: ${entry.childId}`);
          }
        }
      } else if (d.type === "list") {
        for (const item of d.diff) {
          if (item.insert !== undefined) {
            for (const val of item.insert) {
              if (val instanceof LoroUnknown) {
                throw new Error(`Unknown container type cannot be created: ${val.id}`);
              }
            }
          }
        }
      }
    }

    const restoreLog = emptyRestoreLog();
    for (const rel of decided.relinquishedStyleOps) {
      restoreLog.relinquished.push(rel);
    }
    const newCopies: [ContainerID, ContainerID][] = [];
    const createdContainers = new Map<ContainerID, LoroContainer>();
    const populatedChildren = new Set<ContainerID>();
    const recreatedMovableLists: {
      readonly orig: LoroMovableList;
      readonly attached: LoroMovableList;
    }[] = [];

    const resolveTarget = (rawCid: ContainerID): ContainerID => {
      let cur = rawCid;
      const seen = new Set<ContainerID>();
      while (!seen.has(cur)) {
        seen.add(cur);
        const next = viewMap.get(cur);
        if (next === undefined) return cur;
        cur = next;
      }
      return cur;
    };

    const recordCopy = (original: ContainerID, copy: LoroContainer): void => {
      createdContainers.set(original, copy);
      newCopies.push([original, copy.id]);
      const orig = this.getContainerById(original);
      if (orig instanceof LoroMovableList && copy instanceof LoroMovableList) {
        recreatedMovableLists.push({ orig, attached: copy });
      }
    };

    const prevChangesOnly = this.#changesOnlyTreeApply;
    this.#changesOnlyTreeApply = true;
    try {
      this.#withTxnScopeRollback(() => {
        // 1. Apply visible text style writes BEFORE any edit can hide text (#1394).
        const deferredStyles = decided.styleWrites.applyVisible(this, restoreLog);

        // 2. Apply movable-list plans (shallower parent before deeper child).
        const orderedMovablePlans = [...decided.movablePlans].sort((a, b) => {
          const ca = this.getContainerById(a.targetCid);
          const cb = this.getContainerById(b.targetCid);
          const da = ca === undefined ? 0 : containerDepth(ca);
          const db = cb === undefined ? 0 : containerDepth(cb);
          return da - db;
        });
        // A list below a deleted tree node can be written once the tree entries
        // have brought the node back.
        const isHidden = (cid: ContainerID): boolean => {
          const container = this.getContainerById(cid);
          return container !== undefined && this._isContainerUnreachable(container);
        };
        const applyPlan = (plan: MovableListPlan): void =>
          plan.apply(
            this,
            elementRemap,
            createdContainers,
            restoreLog,
            decided.diff.entries,
            populatedChildren,
            newCopies,
            recreatedMovableLists,
          );
        let hiddenPlans: MovableListPlan[] = [];
        for (const plan of orderedMovablePlans) {
          if (isHidden(plan.targetCid)) hiddenPlans.push(plan);
          else applyPlan(plan);
        }

        // 3. Apply remaining diff entries parent-before-child (tree revivals first).
        type UndoEntry = (typeof pendingEntries)[number];
        const pendingEntries = [...decided.diff].sort((a, b) => {
          const ap = a[1].type === "tree" ? 0 : 1;
          const bp = b[1].type === "tree" ? 0 : 1;
          return ap - bp;
        });
        const hidingIndices = new Set<number>();
        const order = this.#orderBeforeHiding(
          pendingEntries.map(([cid, d]) => [
            resolveTarget(cid),
            d.type === "map"
              ? [...d.updated].map(([key, entry]) => [key, entry.childId] as const)
              : [],
            d.type === "tree" && decided.diff.entries.size > 1
              ? this.#nodesDeletedBy(resolveTarget(cid), d.diff)
              : [],
          ]),
          hidingIndices,
        );

        /** False if the entry has to wait until its container is there. */
        const applyEntry = ([rawCid, d]: UndoEntry): boolean => {
          if (populatedChildren.has(rawCid)) return true;
          const targetCid = resolveTarget(rawCid);
          const container =
            createdContainers.get(rawCid) ??
            createdContainers.get(targetCid) ??
            this.getContainerById(targetCid);
          // A later entry can bring the container back or make its copy. If
          // none does, it is gone, and like Rust the step leaves it out.
          if (container === undefined || this._isContainerUnreachable(container)) {
            return false;
          }
          if (container instanceof LoroUnknown) return true;

          if (d.type === "text" && this._containerPresence(targetCid) === "alive") {
            deferredStyles.applyBeforeEdit(this, targetCid, restoreLog);
          }

          if (d.type === "map" && container instanceof LoroMap) {
            for (const [key, entry] of d.updated) {
              const restoredFrom = decided.mapRestores.get(`${targetCid}\0${key}`);
              const pendingBefore = this.#ensurePending();
              const prevOpLen = pendingBefore.operations.length;
              if (entry.deleted) {
                container.delete(key);
              } else if (entry.childId !== undefined) {
                const parsed = parseContainerId(entry.childId);
                if (isMergeableContainerId(parsed)) {
                  const child = this._mapEnsureMergeable(
                    container,
                    key,
                    codecTypeToPublic(parsed.containerType),
                    true,
                  );
                  // In a copy of its parent the child has the copy's id.
                  if (child.id !== entry.childId) recordCopy(entry.childId, child);
                  else createdContainers.set(entry.childId, child);
                } else if (entry.snapshot !== undefined) {
                  const fresh = this.#createContainerFromSnapshot(
                    entry.snapshot,
                    codecTypeToPublic(parsed.containerType),
                  );
                  const attached = container.setContainer(key, fresh);
                  this.#recordSnapshotCopies(
                    entry.snapshot,
                    attached,
                    (original, copy) => {
                      recordCopy(original, copy);
                      populatedChildren.add(original);
                    },
                  );
                } else {
                  // Create empty child container; its own diff entry populates it ONCE (Bug C).
                  const orig = this.getContainerById(entry.childId);
                  const type = codecTypeToPublic(parsed.containerType);
                  const fresh = createContainer(type) as Container;
                  const attached = container.setContainer(key, fresh);
                  createdContainers.set(entry.childId, attached);
                  newCopies.push([entry.childId, attached.id]);
                  if (
                    orig instanceof LoroMovableList &&
                    attached instanceof LoroMovableList
                  ) {
                    recreatedMovableLists.push({ orig, attached });
                  }
                }
              } else {
                // Even an equal value is written, as in Rust: from here on the
                // key holds the restored write, which can be a peer's, and no
                // longer ours. Later undos must see that.
                this._mapSet(
                  container,
                  key,
                  cloneRuntimeValue(entry.value as RuntimeValue),
                  true,
                );
              }
              if (
                restoredFrom !== undefined &&
                pendingBefore.operations.length > prevOpLen
              ) {
                // The write of the key comes first; the ops after it fill a child.
                const placed = pendingBefore.operations[prevOpLen]!;
                restoreLog.entries.push({
                  written: {
                    peer: pendingBefore.id.peer,
                    lamport:
                      pendingBefore.lamport + placed.counter - pendingBefore.id.counter,
                  },
                  valueRestoredFrom: restoredFrom,
                  targetKind: "map",
                  cid: targetCid,
                  key,
                });
              }
            }
          } else if (d.type === "text" && container instanceof LoroText) {
            // Bug A: delegate to applyDelta so style inheritance & null overrides match Rust.
            const delta: Delta<string>[] = [];
            for (const item of d.diff) {
              if (item.retain !== undefined) {
                delta.push(
                  item.attributes !== undefined
                    ? { retain: item.retain, attributes: { ...item.attributes } }
                    : { retain: item.retain },
                );
              } else if (item.delete !== undefined) {
                delta.push({ delete: item.delete });
              } else if (item.insert !== undefined) {
                delta.push(
                  item.attributes !== undefined
                    ? { insert: item.insert, attributes: { ...item.attributes } }
                    : { insert: item.insert },
                );
              }
            }
            if (delta.length > 0) container.applyDelta(delta);
          } else if (d.type === "list" && container instanceof LoroList) {
            let pos = 0;
            for (const item of d.diff) {
              if (item.retain !== undefined) {
                pos += item.retain;
              } else if (item.delete !== undefined) {
                container.delete(pos, item.delete);
              } else if (item.insert !== undefined) {
                for (const val of item.insert) {
                  if (isContainer(val)) {
                    const fresh = createContainer(val.kind()) as Container;
                    const attached = container.insertContainer(pos, fresh);
                    createdContainers.set(val.id, attached);
                    newCopies.push([val.id, attached.id]);
                    // Its own entry fills it. No entry means it was empty.
                    if (
                      val instanceof LoroMovableList &&
                      attached instanceof LoroMovableList
                    ) {
                      recreatedMovableLists.push({ orig: val, attached });
                    }
                  } else {
                    container.insert(pos, cloneRuntimeValue(val as RuntimeValue));
                  }
                  pos += 1;
                }
              }
            }
          } else if (d.type === "counter" && container instanceof LoroCounter) {
            if (!d.sum.isZero) {
              for (const part of d.sum.increments()) {
                if (part !== 0) container.increment(part);
              }
            }
          } else if (d.type === "tree" && container instanceof LoroTree) {
            const treeRestores = decided.treeRestores.get(targetCid);
            // The nodes of a copy have new ids. Steps name the original's.
            const nodeHere = (node: TreeID): TreeID => {
              const data = createdContainers.get(treeMetaCid(node));
              return data === undefined ? node : treeNodeOfMeta(data.id);
            };
            for (const item of d.diff) {
              const pending = this.#ensurePending();
              const prevOpLen = pending.operations.length;
              const target = nodeHere(item.target);
              const record = container._nodes.get(target);
              if (item.action === "delete") {
                if (record !== undefined && !record.deleted) {
                  this.#appendAndApply(
                    container,
                    { type: "tree-delete", subject: parseTreeId(target) },
                    1,
                  );
                }
              } else {
                const parent =
                  item.parent === undefined ? undefined : nodeHere(item.parent);
                const parentId = parent === undefined ? undefined : parseTreeId(parent);
                if (parent !== undefined) {
                  const pRec = container._nodes.get(parent);
                  if (pRec === undefined || pRec.deleted) continue;
                }
                const position =
                  item.fractionalIndex.length > 0
                    ? hexToBytes(item.fractionalIndex)
                    : container._positionFor(parentId, item.index).position;
                if (record !== undefined) {
                  this.#appendAndApply(
                    container,
                    {
                      type: "tree-move",
                      subject: parseTreeId(target),
                      parent: parentId,
                      position,
                    },
                    1,
                  );
                } else if (createdContainers.has(rawCid)) {
                  // The step makes the copy and holds all of its content.
                  const node = this.#createTreeNodeCopy(container, parentId, position);
                  recordCopy(treeMetaCid(item.target), node.data);
                } else {
                  // An earlier step made the copy while the node was deleted.
                  // The node comes back as it is in the original.
                  this.#copyTreeNodeFromOriginal(
                    item.target,
                    container,
                    parentId,
                    position,
                    recordCopy,
                  );
                }
              }
              const restoredFrom = treeRestores?.get(item.target);
              if (restoredFrom !== undefined && pending.operations.length > prevOpLen) {
                const last = pending.operations[pending.operations.length - 1]!;
                restoreLog.entries.push({
                  written: {
                    peer: pending.id.peer,
                    lamport: pending.lamport + last.counter - pending.id.counter,
                  },
                  posRestoredFrom: restoredFrom,
                  targetKind: "tree",
                  cid: container.id,
                  treeId: nodeHere(item.target),
                });
              }
            }
          }
          return true;
        };

        let waiting: UndoEntry[] = [];
        const applyWaiting = (): void => {
          let progressed = true;
          while (progressed && (waiting.length > 0 || hiddenPlans.length > 0)) {
            const entries = waiting;
            const plans = hiddenPlans;
            waiting = [];
            hiddenPlans = [];
            progressed = false;
            for (const entry of entries) {
              if (applyEntry(entry)) progressed = true;
              else waiting.push(entry);
            }
            for (const plan of plans) {
              if (isHidden(plan.targetCid)) {
                hiddenPlans.push(plan);
              } else {
                applyPlan(plan);
                progressed = true;
              }
            }
          }
        };
        for (const index of order) {
          // What waits can belong to a copy below the container that goes away.
          if (hidingIndices.has(index)) applyWaiting();
          const entry = pendingEntries[index]!;
          if (!applyEntry(entry)) waiting.push(entry);
        }
        applyWaiting();

        // Apply any deferred styles whose hidden container was revived by tree entries above.
        deferredStyles.applyAllAlive(this, restoreLog);

        // Record element aliases for recreated MovableList children after populating them.
        // The copy has what the list had before the step, so its elements stand
        // for those, not for what the step or a peer did to the original since.
        const includedAtDeps =
          recreatedMovableLists.length === 0
            ? []
            : stepDeps.map((deps) => {
                const version = this.#causalVersionAt(deps);
                return (id: CodecId): boolean => id.counter < (version.get(id.peer) ?? 0);
              });
        for (const { orig, attached } of recreatedMovableLists) {
          for (const included of [...includedAtDeps, () => true]) {
            const aligned = recordRecreatedListAliases(
              elementRemap,
              orig.id,
              this.#movableElementsAt(orig, included),
              attached,
              createdContainers,
            );
            if (aligned) break;
          }
        }
      });
    } finally {
      this.#changesOnlyTreeApply = prevChangesOnly;
    }

    // Bug E: keep step's own commit outside #activeUndoReplyToken; scope token strictly to subscriber delivery.
    const callbackError = this.#commit({ origin: "undo" }, false, replyToken, true);

    // A copy of a copy continues the chain. The steps in between name the first copy.
    const copies = newCopies.map(([original, copy]): [ContainerID, ContainerID] => [
      resolveTarget(original),
      copy,
    ]);
    return { restoreLog, newCopies: copies, callbackError };
  }

  _transformUndoCursor(
    cursor: Cursor,
    cid: ContainerID,
    remoteDiff: UndoDiffBatch,
  ): Cursor {
    const container = this.getContainerById(cid);
    if (!(container instanceof LoroText || container instanceof LoroList)) {
      return cursor;
    }
    const origin = cursor._originPositionValue();
    if (cursor._idValue() === undefined) {
      return cid === cursor.containerId()
        ? cursor
        : (container.getCursor(
            cursor.side() >= 0 ? container.length : 0,
            cursor.side(),
          ) ?? cursor);
    }
    let position =
      container instanceof LoroText && cursor._idValue() !== undefined
        ? (container.convertPos(origin, "unicode", "utf16") ?? container.length)
        : origin;
    const diff = remoteDiff.entries.get(cid);
    if (diff !== undefined && cursor._idValue() !== undefined) {
      position = transformCursorThroughDiff(diff, position, false);
    }
    position = Math.max(0, Math.min(position, container.length));
    return container.getCursor(position, cursor.side()) ?? cursor;
  }

  #shallowRootIndex(): ShallowRootIndex | undefined {
    const store = this.#shallowRootStore;
    if (store === undefined || store.kind !== "sstable") return undefined;
    let index = this.#shallowRootIndexes.get(store);
    if (index === undefined) {
      index = { maps: new Map(), trees: new Map() };
      this.#shallowRootIndexes.set(store, index);
    }
    return index;
  }

  #shallowRootContainerState(containerKey: string): ContainerStateSnapshot | undefined {
    return this.#shallowRootEntryIndex().get(containerKey)?.wrapper.state;
  }

  #shallowRootTreeNode(
    tree: LoroTree,
    nodeKey: string,
  ): Omit<TreeNodeRecord, "data"> | undefined {
    const index = this.#shallowRootIndex();
    const id = tree._codecId;
    if (index === undefined || id === undefined) return undefined;
    const containerKey = this.#containerKey(id);
    let nodes = index.trees.get(containerKey);
    if (nodes === undefined) {
      nodes = new Map();
      const state = this.#shallowRootContainerState(containerKey);
      if (state?.kind === CodecContainerType.Tree) {
        const ids = state.nodes.map((node) => ({
          peer: state.peers[Number(node.peerIndex)]!,
          counter: node.counter,
        }));
        for (const [position, node] of state.nodes.entries()) {
          const lastMoveId = {
            peer: state.peers[Number(node.lastSetPeerIndex)]!,
            counter: node.lastSetCounter,
          };
          nodes.set(formatTreeId(ids[position]!), {
            id: ids[position]!,
            parent:
              node.parentIndexPlusTwo >= 2n
                ? ids[Number(node.parentIndexPlusTwo - 2n)]
                : undefined,
            position: state.positions[node.fractionalIndexIndex]!,
            deleted: node.parentIndexPlusTwo === 1n,
            writer: {
              peer: lastMoveId.peer,
              lamport: node.lastSetCounter + node.lastSetLamportSub,
            },
            lastMoveId,
          });
        }
      }
      index.trees.set(containerKey, nodes);
    }
    return nodes.get(nodeKey);
  }

  #shallowRootMapRecord(map: LoroMap, key: string): MapRecord | undefined {
    const index = this.#shallowRootIndex();
    const id = map._codecId;
    if (index === undefined || id === undefined) return undefined;
    const containerKey = this.#containerKey(id);
    let entries = index.maps.get(containerKey);
    if (entries === undefined) {
      const state = this.#shallowRootContainerState(containerKey);
      entries = new Map();
      if (state?.kind === CodecContainerType.Map) {
        const values = new Map(state.values);
        for (const item of state.metadata) {
          entries.set(item.key, {
            value: values.get(item.key),
            writer: {
              peer: state.peers[Number(item.peerIndex)]!,
              lamport: Number(item.lamport),
            },
          });
        }
      }
      index.maps.set(containerKey, entries);
    }
    const entry = entries.get(key);
    if (entry === undefined) return undefined;
    if (entry.value === undefined) {
      return {
        value: undefined,
        rawValue: undefined,
        deleted: true,
        writer: entry.writer,
      };
    }
    const rawValue = this.#decodeSnapshotValue(entry.value, map);
    return {
      value: this.#materializeMapValue(map, key, rawValue),
      rawValue,
      deleted: false,
      writer: entry.writer,
    };
  }

  #previousMapOperation(
    containerId: CodecContainerId,
    key: string,
    before: LastWriter,
    included?: (id: CodecId) => boolean,
  ): { record: HistoryRecord; operation: DecodedOperation } | undefined {
    const operations = this.#mapOperationHistory
      .get(formatContainerId(containerId))
      ?.get(key);
    if (operations === undefined) return undefined;
    let index =
      operations.byWriter._lowerBoundBy((operation) =>
        compareWriters(operation.writer, before),
      ) - 1;
    for (; index >= 0; index -= 1) {
      const previous = operations.byWriter.at(index)!;
      const id = {
        peer: previous.record.change.id.peer,
        counter: previous.operation.counter,
      };
      if (included === undefined || included(id)) {
        return { record: previous.record, operation: previous.operation };
      }
    }
    return undefined;
  }

  #captureUndoBeforeOp(
    pending: PendingChange,
    container: LoroContainer,
    operation: DecodedOperation,
  ): void {
    const rec = pending.undoRecorder;
    if (rec === undefined || !rec.valid) return;
    const cid = container.id;
    const content = operation.content;
    if (container instanceof LoroUnknown) {
      rec.valid = false;
      return;
    }
    if (container._codecId !== undefined && isMergeableContainerId(container._codecId)) {
      rec.hasMergeable = true;
      rec.valid = false;
      return;
    }
    if (container instanceof LoroMovableList) {
      rec.movableCount += 1;
      if (rec.movableCount > 1) {
        rec.valid = false;
        return;
      }
      const opId = { peer: pending.id.peer, counter: operation.counter };
      const opLamport = pending.lamport + operation.counter - pending.id.counter;
      if (content.type === "movable-list-insert") {
        if (content.values.length !== 1) {
          rec.valid = false;
          return;
        }
        rec.movableOps.push({
          cid,
          op: {
            kind: "insert",
            elementId: { peer: opId.peer, lamport: opLamport },
            index: content.position,
            value: undefined,
          },
        });
      } else if (content.type === "movable-list-delete") {
        const pos = container._state.positions.findById(content.startId);
        const elem = pos?.element;
        if (elem === undefined) {
          rec.valid = false;
          return;
        }
        if (isContainer(elem.value)) {
          rec.hasChildDelete = true;
          rec.valid = false;
          return;
        }
        const idx = container._state.indexOf(elem) ?? 0;
        const nb = container._state.visibleNeighborsAt(idx);
        rec.movableOps.push({
          cid,
          op: {
            kind: "delete",
            elementId: { peer: elem.peer, lamport: elem.lamport },
            index: idx,
            value: cloneRuntimeValue(elem.value),
            prevPos: container._state.positionWriterOf(elem),
            prevValueWriter: { ...elem.valueWriter },
            ...(nb.left !== undefined ? { leftNeighbor: nb.left } : {}),
            ...(nb.right !== undefined ? { rightNeighbor: nb.right } : {}),
          },
        });
      } else if (content.type === "movable-list-move") {
        const elem = container._state.element(
          content.elementId.peer,
          content.elementId.lamport,
        );
        if (elem === undefined) {
          rec.valid = false;
          return;
        }
        const fromIdx = container._state.indexOf(elem) ?? 0;
        const nb = container._state.visibleNeighborsAt(fromIdx);
        rec.movableOps.push({
          cid,
          op: {
            kind: "move",
            elementId: { peer: elem.peer, lamport: elem.lamport },
            fromIndex: fromIdx,
            toIndex: content.to,
            prevPos: container._state.positionWriterOf(elem),
            newPos: { peer: opId.peer, lamport: opLamport },
            ...(nb.left !== undefined ? { leftNeighbor: nb.left } : {}),
            ...(nb.right !== undefined ? { rightNeighbor: nb.right } : {}),
            value: isContainer(elem.value) ? undefined : cloneRuntimeValue(elem.value),
          },
        });
      } else if (content.type === "movable-list-set") {
        const elem = container._state.element(
          content.elementId.peer,
          content.elementId.lamport,
        );
        if (elem === undefined || isContainer(elem.value)) {
          rec.valid = false;
          return;
        }
        const idx = container._state.indexOf(elem) ?? 0;
        rec.movableOps.push({
          cid,
          op: {
            kind: "set",
            elementId: { peer: elem.peer, lamport: elem.lamport },
            index: idx,
            prevValue: cloneRuntimeValue(elem.value),
            prevValueWriter: { ...elem.valueWriter },
            newValueWriter: { peer: opId.peer, lamport: opLamport },
          },
        });
      } else {
        rec.valid = false;
      }
      return;
    }
    if (container instanceof LoroMap) {
      if (content.type !== "map-insert" && content.type !== "map-delete") {
        rec.valid = false;
        return;
      }
      // Bug D: incoming mergeable marker invalidates local inverse.
      if (
        content.type === "map-insert" &&
        content.value.type === "binary" &&
        container._codecId !== undefined &&
        parseMergeableMarker(container._codecId, content.key, content.value.value) !==
          undefined
      ) {
        rec.hasMergeable = true;
        rec.valid = false;
        return;
      }
      const mk = `${cid}\0${content.key}`;
      if (!rec.mapPrev.has(mk)) {
        const current = container._entries.get(content.key);
        if (current !== undefined && !current.deleted && isContainer(current.value)) {
          rec.hasChildDelete = true;
          rec.valid = false;
          return;
        }
        if (
          container._codecId !== undefined &&
          current !== undefined &&
          current.rawValue !== null &&
          parseMergeableMarker(container._codecId, content.key, current.rawValue) !==
            undefined
        ) {
          rec.hasMergeable = true;
          rec.valid = false;
          return;
        }
        const entry: UndoMapEntry =
          current === undefined || current.deleted
            ? { value: undefined, deleted: true }
            : {
                value: cloneRuntimeValue(current.value),
                deleted: false,
                writer: { ...current.writer },
              };
        rec.mapPrev.set(mk, {
          key: content.key,
          entry,
          prevWriter: current === undefined ? undefined : { ...current.writer },
        });
      }
      return;
    }
    if (container instanceof LoroText) {
      if (content.type === "text-mark" || content.type === "text-mark-end") {
        rec.hasMark = true;
        rec.valid = false;
        return;
      }
      rec.textTouches.add(cid);
      const prev = rec.textKind.get(cid);
      if (prev === "insert" && deletesOwnInsertion(content, pending)) return;
      const cur = content.type === "text-insert" ? "insert" : "delete";
      if (prev !== undefined && prev !== cur) {
        rec.hasMixedText = true;
        rec.valid = false;
        return;
      }
      rec.textKind.set(cid, cur);
      return;
    }
    if (container instanceof LoroList) {
      if (content.type === "list-delete") {
        const elem = container._sequence.findById(content.startId);
        if (elem !== undefined && isContainer(elem.value)) {
          rec.hasChildDelete = true;
          rec.valid = false;
          return;
        }
      }
      const prev = rec.listKind.get(cid);
      if (prev === "insert" && deletesOwnInsertion(content, pending)) return;
      const cur = content.type === "list-insert" ? "insert" : "delete";
      if (prev !== undefined && prev !== cur) {
        rec.valid = false;
        return;
      }
      rec.listKind.set(cid, cur);
      return;
    }
    if (container instanceof LoroTree) {
      if (
        content.type !== "tree-create" &&
        content.type !== "tree-move" &&
        content.type !== "tree-delete"
      ) {
        rec.valid = false;
        return;
      }
      const nodeId = formatTreeId(content.subject);
      let map = rec.treePrev.get(cid);
      if (map === undefined) {
        map = new Map();
        rec.treePrev.set(cid, map);
      }
      if (!map.has(nodeId)) {
        const placement = this._treePlacementAt(container, nodeId);
        map.set(
          nodeId,
          placement ?? {
            parent: undefined,
            index: 0,
            fractionalIndex: bytesToHex(DEFAULT_TREE_POSITION),
            deleted: true,
          },
        );
      }
      return;
    }
    if (container instanceof LoroCounter) {
      return;
    }
    rec.valid = false;
  }

  /**
   * Keeps what a local delete removes, before it is applied, so that undoing it
   * needs no checkout. Adjacent deletes, such as repeated backspaces, extend
   * one entry. Text with styles and lists with child containers go through the
   * checkout, which restores styles and children.
   */
  #captureUndoDeletion(
    rec: PendingUndoRecorder,
    container: LoroText | LoroList,
    { position, length }: { readonly position: number; readonly length: number },
  ): void {
    if (!rec.valid) return;
    let deleted: string | unknown[];
    if (container instanceof LoroText) {
      if (container._hasAnyStyles()) {
        rec.valid = false;
        return;
      }
      deleted = container.slice(position, position + length);
    } else {
      const values = container._sequence
        .visibleRange(position, position + length)
        .map((element) => element.value);
      if (values.some(isContainer)) {
        rec.hasChildDelete = true;
        rec.valid = false;
        return;
      }
      deleted = values.map((value) => cloneRuntimeValue(value as RuntimeValue));
    }
    const runs = getOrCreate(rec.deletions, container.id, () => []);
    const last = runs.at(-1);
    if (last !== undefined && extendDeletedRun(last, position, deleted)) return;
    if (runs.length >= MAX_RECORDED_DELETION_RUNS) {
      rec.valid = false;
      return;
    }
    runs.push(deletedRun(position, deleted));
  }

  /** Puts recorded deletions back, the last one first. */
  #deletionInverse(rec: PendingUndoRecorder, cid: string): UndoDiff | undefined {
    let inverse: UndoDiff | undefined;
    for (const run of [...(rec.deletions.get(cid) ?? [])].reverse()) {
      const before = run.position > 0 ? [{ retain: run.position }] : [];
      const next: UndoDiff =
        "text" in run
          ? { type: "text", diff: [...before, { insert: run.text }] }
          : {
              type: "list",
              diff: [...before, { insert: [...run.front].reverse().concat(run.back) }],
            };
      inverse = inverse === undefined ? next : composeUndoDiff(inverse, next);
    }
    return inverse;
  }

  /**
   * The items that put every node of `placements` back where a step found it.
   * Nodes that existed are placed first, parents before children, so each
   * goes under its final ancestors and no move makes a cycle. Nodes that did not
   * exist are deleted last: nodes placed under a parent leave it before it goes,
   * and one that ends hidden is placed while its parent is still alive.
   */
  #treeInverseItems(
    tree: LoroTree,
    placements: ReadonlyMap<TreeID, UndoTreePlacement>,
    wasHidden: (node: TreeID) => boolean,
  ): UndoTreeDiffItem[] {
    const depths = new Map<TreeID, number>();
    const depthOf = (node: TreeID): number => {
      const path: TreeID[] = [];
      const onPath = new Set<TreeID>();
      let depth = 0;
      for (let current: TreeID | undefined = node; current !== undefined; ) {
        const known = depths.get(current);
        if (known !== undefined) {
          depth = known;
          break;
        }
        if (onPath.has(current)) break;
        onPath.add(current);
        path.push(current);
        const placed = placements.get(current);
        if (placed !== undefined) {
          current = placed.deleted ? undefined : placed.parent;
        } else {
          const parent: CodecId | undefined = tree._nodes.get(current)?.parent;
          current = parent === undefined ? undefined : formatTreeId(parent);
        }
      }
      for (let index = path.length - 1; index >= 0; index -= 1) {
        depth += 1;
        depths.set(path[index]!, depth);
      }
      return depths.get(node)!;
    };
    const placed: { readonly item: UndoTreeDiffItem; readonly depth: number }[] = [];
    const deletes: UndoTreeDiffItem[] = [];
    for (const [target, placement] of placements) {
      const placedBy =
        placement.placedBy === undefined ? {} : { placedBy: placement.placedBy };
      if (placement.deleted || wasHidden(target)) {
        deletes.push({
          action: "delete",
          target,
          oldParent: undefined,
          oldIndex: 0,
          ...placedBy,
        });
      } else {
        placed.push({
          item: {
            action: "move",
            target,
            parent: placement.parent,
            index: placement.index,
            fractionalIndex: placement.fractionalIndex,
            ...placedBy,
          },
          depth: depthOf(target),
        });
      }
    }
    placed.sort((left, right) => left.depth - right.depth);
    return [...placed.map(({ item }) => item), ...deletes];
  }

  #finalizePendingLocalInverse(
    pending: PendingChange,
    preparedDiffs: ReadonlyMap<string, Diff>,
  ): LocalInverse | undefined {
    const rec = pending.undoRecorder;
    if (
      rec === undefined ||
      !rec.valid ||
      rec.hasMark ||
      rec.hasChildDelete ||
      rec.hasMergeable ||
      rec.hasMixedText
    ) {
      return undefined;
    }
    const diff = new UndoDiffBatch();
    diff.changesOnly = true;
    const mapDepsWriters = new Map<ContainerID, Map<string, IdLp | undefined>>();
    const treePlacements = new Map<ContainerID, Map<TreeID, UndoTreePlacement>>();

    const mapKeysByCid = new Map<ContainerID, Map<string, UndoMapEntry>>();
    const mapValuesAfter = new Map<ContainerID, Map<string, unknown>>();
    for (const [mk, info] of rec.mapPrev) {
      const sep = mk.indexOf("\0");
      const cid = mk.slice(0, sep) as ContainerID;
      if (info.prevWriter !== undefined) {
        const map = this.#containers.get(cid);
        const now = map instanceof LoroMap ? map._entries.get(info.key) : undefined;
        const after = now === undefined || now.deleted ? undefined : now.value;
        getOrCreate(mapValuesAfter, cid, () => new Map<string, unknown>()).set(
          info.key,
          isContainer(after) ? CHILD_CONTAINER : after,
        );
      }
      let entries = mapKeysByCid.get(cid);
      if (entries === undefined) {
        entries = new Map();
        mapKeysByCid.set(cid, entries);
      }
      entries.set(info.key, info.entry);
      let writers = mapDepsWriters.get(cid);
      if (writers === undefined) {
        writers = new Map();
        mapDepsWriters.set(cid, writers);
      }
      writers.set(info.key, info.prevWriter);
    }
    for (const [cid, entries] of mapKeysByCid) {
      diff.upsert(cid, { type: "map", updated: entries });
    }

    for (const [cid, map] of rec.treePrev) {
      treePlacements.set(cid as ContainerID, map as Map<TreeID, UndoTreePlacement>);
      const tree = this.#containers.get(cid);
      if (!(tree instanceof LoroTree)) return undefined;
      const placements = map as Map<TreeID, UndoTreePlacement>;
      const hiddenBefore = (node: TreeID): boolean => {
        let current: TreeID | undefined = node;
        for (let steps = 0; steps <= tree._nodes.size; steps += 1) {
          if (current === undefined) return false;
          const placed = placements.get(current);
          const record = tree._nodes.get(current);
          if (placed?.deleted ?? record?.deleted ?? true) return true;
          const parent: CodecId | undefined = record?.parent;
          current =
            placed !== undefined
              ? placed.parent
              : parent === undefined
                ? undefined
                : formatTreeId(parent);
        }
        return true;
      };
      const items = this.#treeInverseItems(
        tree,
        placements,
        (node) => !tree.isNodeDeleted(node) && hiddenBefore(node),
      );
      if (items.length > 0)
        diff.upsert(cid as ContainerID, { type: "tree", diff: items });
    }

    for (const [cid, d] of preparedDiffs) {
      if (d.type === "counter") {
        const inv = new CounterSum().merge(counterDiffSum(d), -1);
        if (!inv.isZero) {
          diff.upsert(cid as ContainerID, { type: "counter", sum: inv });
        }
      } else if (d.type === "text" && rec.textTouches.has(cid)) {
        const kind = rec.textKind.get(cid);
        if (kind === "insert") {
          const invItems: { retain?: number; delete?: number }[] = [];
          let pos = 0;
          for (const it of d.diff) {
            if ("retain" in it) {
              pos += it.retain;
            } else if ("insert" in it) {
              if (pos > 0) invItems.push({ retain: pos });
              invItems.push({ delete: it.insert.length });
              pos = 0;
            }
          }
          if (invItems.length > 0) {
            diff.upsert(cid as ContainerID, { type: "text", diff: invItems });
          }
        } else if (kind === "delete") {
          const inverse = this.#deletionInverse(rec, cid);
          if (inverse === undefined) return undefined;
          diff.upsert(cid as ContainerID, inverse);
        }
      } else if (d.type === "list" && rec.listKind.has(cid)) {
        if (rec.listKind.get(cid) === "insert") {
          const invItems: { retain?: number; delete?: number }[] = [];
          let pos = 0;
          for (const it of d.diff) {
            if ("retain" in it) pos += it.retain;
            else if ("insert" in it) {
              if (pos > 0) invItems.push({ retain: pos });
              invItems.push({ delete: it.insert.length });
              pos = 0;
            }
          }
          if (invItems.length > 0) {
            diff.upsert(cid as ContainerID, { type: "list", diff: invItems });
          }
        } else {
          const inverse = this.#deletionInverse(rec, cid);
          if (inverse === undefined) return undefined;
          diff.upsert(cid as ContainerID, inverse);
        }
      }
    }

    return new LocalInverse(
      pending.id.peer,
      { start: pending.id.counter, end: pending.id.counter + pending.operationLength },
      pending.dependencies,
      diff,
      rec.movableOps,
      treePlacements,
      mapDepsWriters,
      mapValuesAfter,
    );
  }

  /** A value that the key already has is not written again, unless `evenIfSame`. */
  _mapSet(container: LoroMap, key: string, value: unknown, evenIfSame = false): void {
    const current = container._entries.get(key);
    if (
      !evenIfSame &&
      current !== undefined &&
      !current.deleted &&
      eventValuesEqual(current.value, normalizeComparableValue(value))
    ) {
      return;
    }
    const encoded = this.#encodeRuntimeValue(value, this.#ensurePending());
    this.#appendAndApply(container, { type: "map-insert", key, value: encoded }, 1);
  }

  _mapDelete(container: LoroMap, key: string): void {
    // Rust records a delete even when the key is absent: it can still win
    // against a concurrent set.
    this.#appendAndApply(container, { type: "map-delete", key }, 1);
  }

  _mapSetContainer<C extends Container>(container: LoroMap, key: string, child: C): C {
    return this.#attachChild(container, child, (rawType) => ({
      type: "map-insert",
      key,
      value: { type: "container-type", value: rawType },
    }));
  }

  /** `overwrite` replaces a non-mergeable value (undo restoring a marker). */
  _mapEnsureMergeable(
    container: LoroMap,
    key: string,
    type: ContainerType,
    overwrite = false,
  ): Container {
    container._ensureHydrated();
    const parentId = container._codecId;
    if (parentId === undefined || container._doc !== this) {
      throw new Error("cannot ensure a mergeable child on a detached map");
    }

    const codecType = publicTypeToCodec(type);
    const childId = newMergeableContainerId(parentId, key, codecType);
    const marker = mergeableMarker(parentId, key, codecType);
    const existing = container._entries.get(key);
    if (existing !== undefined && !existing.deleted && existing.rawValue !== null) {
      const existingType = parseMergeableMarker(parentId, key, existing.rawValue);
      if (existingType === undefined && !overwrite) {
        throw new TypeError(
          `cannot create a mergeable ${type} at key ${JSON.stringify(key)}: ` +
            "the key already holds a non-mergeable value",
        );
      }
      if (
        existing.rawValue instanceof Uint8Array &&
        bytesEqual(existing.rawValue, marker)
      ) {
        return this.#getOrCreateContainer(childId, container) as Container;
      }
    }

    const child = this.#getOrCreateContainer(childId, container) as Container;
    this.#appendAndApply(
      container,
      { type: "map-insert", key, value: { type: "binary", value: marker } },
      1,
    );
    return child;
  }

  _listInsert(container: LoroList, position: number, value: unknown): void {
    const encoded = this.#encodeRuntimeValue(value, this.#ensurePending());
    if (container instanceof LoroMovableList) {
      this.#appendAndApply(
        container,
        {
          type: "movable-list-insert",
          position: this.#movableOpIndexForInsert(container, position),
          values: [encoded],
        },
        1,
      );
      return;
    }
    this.#appendAndApply(
      container,
      { type: "list-insert", position, values: [encoded] },
      1,
    );
  }

  _listInsertContainer<C extends Container>(
    container: LoroList,
    position: number,
    child: C,
  ): C {
    const movable = container instanceof LoroMovableList;
    return this.#attachChild(container, child, (rawType) => ({
      type: movable ? "movable-list-insert" : "list-insert",
      position: movable
        ? this.#movableOpIndexForInsert(container as LoroMovableList, position)
        : position,
      values: [{ type: "container-type", value: rawType }],
    }));
  }

  /** Rust's `convert_index(pos, ForUser, ForOp)`: dead items count in op indices. */
  #movableOpIndexForInsert(container: LoroMovableList, position: number): number {
    this._ensureContainerHydrated(container);
    return container._state.opIndexForInsert(position);
  }

  _sequenceDelete(container: LoroList, position: number, length: number): void {
    if (container instanceof LoroMovableList) {
      this.#deleteMovableElements(container, position, length);
      return;
    }
    this.#deleteSequenceRuns(container, position, length);
  }

  /**
   * Like `MovableListHandler::delete_with_txn`: one op per element, each naming
   * the list item ID and its op index after the earlier deletes.
   */
  #deleteMovableElements(
    container: LoroMovableList,
    position: number,
    length: number,
  ): void {
    this._ensureContainerHydrated(container);
    for (let deleted = 0; deleted < length; deleted += 1) {
      const target = container._state.positionAt(position)!;
      this.#appendAndApply(
        container,
        {
          type: "movable-list-delete",
          startId: { ...target.id },
          position: container._state.opIndexOf(target),
          length: 1n,
        },
        1,
      );
    }
  }

  _textInsert(container: LoroText, position: number, text: string): void {
    this.#appendAndApply(
      container,
      { type: "text-insert", position, value: text },
      unicodeScalarLength(text),
    );
  }

  _textDelete(container: LoroText, position: number, length: number): void {
    this.#deleteTextRuns(container, position, length);
  }

  _textMark(
    container: LoroText,
    start: number,
    end: number,
    key: string,
    value: unknown,
  ): void {
    const encoded = this.#encodeRuntimeValue(value, this.#ensurePending());
    const info = textStyleInfoByte(this.#textStyleExpand(key), value == null);
    this.#appendAndApply(
      container,
      { type: "text-mark", start, end, key, value: encoded, info },
      1,
    );
    this.#appendAndApply(container, { type: "text-mark-end" }, 1);
  }

  /** Like `MovableListHandler::move_with_txn`, `from` and `to` become op indices. */
  _movableMove(container: LoroMovableList, from: number, to: number): void {
    this._ensureContainerHydrated(container);
    const state = container._state;
    const element = state.elementAt(from)!;
    this.#appendAndApply(
      container,
      {
        type: "movable-list-move",
        from: state.opIndexOf(element.pos),
        to: state.opIndexOf(state.positionAt(to)!),
        elementId: { peer: element.peer, lamport: element.lamport },
      },
      1,
    );
  }

  /** Rust writes a set op even when the value is unchanged. */
  _movableSet(container: LoroMovableList, position: number, value: unknown): void {
    this._ensureContainerHydrated(container);
    const element = container._state.elementAt(position)!;
    const encoded = this.#encodeRuntimeValue(value, this.#ensurePending());
    this.#appendAndApply(
      container,
      {
        type: "movable-list-set",
        elementId: { peer: element.peer, lamport: element.lamport },
        value: encoded,
      },
      1,
    );
  }

  _movableSetContainer<C extends Container>(
    container: LoroMovableList,
    position: number,
    child: C,
  ): C {
    this._ensureContainerHydrated(container);
    const element = container._state.elementAt(position)!;
    return this.#attachChild(container, child, (rawType) => ({
      type: "movable-list-set",
      elementId: { peer: element.peer, lamport: element.lamport },
      value: { type: "container-type", value: rawType },
    }));
  }

  _counterIncrement(container: LoroCounter, value: number): void {
    this.#appendAndApply(
      container,
      { type: "future", property: 0, value: { type: "double", value } },
      1,
    );
  }

  #textStyleExpand(key: string): TextStyleExpand {
    const baseKey = key.split(":", 1)[0]!;
    const configured = this.#textStyles.get(baseKey) ?? this.#defaultTextStyle;
    if (configured === undefined) {
      throw new RangeError(`text style ${JSON.stringify(baseKey)} is not configured`);
    }
    return configured;
  }

  _treeCreate<TData extends Record<string, unknown>>(
    tree: LoroTree<TData>,
    parent?: TreeID,
    index?: number,
  ): LoroTreeNode<TData> {
    if (tree._moves === undefined) this.#ensureTreeMoves(tree, this.version());
    const pending = this.#ensurePending();
    const subject = { peer: this.#peer, counter: this.#nextOperationCounter(pending) };
    const parentId = parent === undefined ? undefined : parseTreeId(parent);
    if (parent !== undefined && !tree.has(parent)) {
      throw new RangeError(`tree parent ${parent} does not exist`);
    }
    const { position, rearranged } = tree._positionFor(parentId, index);
    this.#appendAndApply(
      tree,
      { type: "tree-create", subject, parent: parentId, position },
      1,
    );
    this.#moveRearrangedTreeNodes(tree, parentId, rearranged);
    return new LoroTreeNode(tree, subject);
  }

  /** Moves the siblings that `_positionFor` gave new positions, like Rust. */
  #moveRearrangedTreeNodes(
    tree: LoroTree,
    parent: CodecId | undefined,
    rearranged: readonly { id: CodecId; position: Uint8Array }[],
  ): void {
    for (const { id, position } of rearranged) {
      this.#appendAndApply(tree, { type: "tree-move", subject: id, parent, position }, 1);
    }
  }

  _treeMove(tree: LoroTree, target: TreeID, parent?: TreeID, index?: number): void {
    if (tree._moves === undefined) this.#ensureTreeMoves(tree, this.version());
    if (!tree.has(target)) throw new RangeError(`tree node ${target} does not exist`);
    if (parent !== undefined && !tree.has(parent)) {
      throw new RangeError(`tree parent ${parent} does not exist`);
    }
    const subject = parseTreeId(target);
    const parentId = parent === undefined ? undefined : parseTreeId(parent);
    // Like Rust's is_ancestor_of: a deleted node's parent is the deleted
    // root, so the walk stops there. It is bounded so that a malformed cycle
    // cannot loop forever.
    let ancestor = parentId;
    for (let steps = 0; ancestor !== undefined && steps <= tree._nodes.size; steps += 1) {
      if (idsEqual(ancestor, subject)) {
        throw new RangeError("cannot move a tree node below itself or its descendant");
      }
      const record = tree._nodes.get(formatTreeId(ancestor));
      ancestor = record === undefined || record.deleted ? undefined : record.parent;
    }
    // Rust's mov_with_txn: moving a node to where it already is records nothing.
    const record = tree._nodes.get(target)!;
    if (!record.deleted && sameOptionalId(record.parent, parentId)) {
      const current = tree._indexOf(record);
      const siblings = tree._childCount(parentId);
      if (current === (index ?? siblings - 1)) return;
    }
    const { position, rearranged } = tree._positionFor(parentId, index, subject);
    this.#appendAndApply(
      tree,
      { type: "tree-move", subject, parent: parentId, position },
      1,
    );
    this.#moveRearrangedTreeNodes(tree, parentId, rearranged);
  }

  _treeDelete(tree: LoroTree, target: TreeID): void {
    if (tree._moves === undefined) this.#ensureTreeMoves(tree, this.version());
    const record = tree._nodes.get(target);
    if (record === undefined || tree._isNodeHidden(record)) {
      throw new Error(
        `Movable Tree Error: TreeID ${target} is deleted or does not exist`,
      );
    }
    this.#appendAndApply(tree, { type: "tree-delete", subject: parseTreeId(target) }, 1);
  }

  #getContainer(nameOrId: string, expectedType: ContainerType): LoroContainer {
    const byId = isContainerId(nameOrId);
    if (!byId && !checkRootContainerName(nameOrId)) {
      throw new TypeError(`invalid root container name: ${JSON.stringify(nameOrId)}`);
    }
    const id: CodecContainerId = byId
      ? parseContainerId(nameOrId)
      : { kind: "root", name: nameOrId, containerType: publicTypeToCodec(expectedType) };
    if (codecTypeToPublic(id.containerType) !== expectedType) {
      throw new TypeError(`container ${nameOrId} is not a ${expectedType}`);
    }
    if (
      byId &&
      (id.kind === "normal" || isMergeableContainerId(id)) &&
      !this.#containers.has(formatContainerId(id)) &&
      getLazyStateSnapshotContainer(
        this.#deferredSnapshotState?.store ?? { kind: "absent" },
        id,
      ) === undefined
    ) {
      throw new RangeError(`container ${nameOrId} does not exist in this document`);
    }
    const container = this.#getOrCreateContainer(id);
    if (id.kind === "root" && !isMergeableContainerId(id)) {
      this.#roots.set(formatContainerId(id), container);
    }
    return container;
  }

  #getOrCreateContainer(
    id: CodecContainerId,
    parent?: LoroContainer,
    hydrate = true,
  ): LoroContainer {
    const key = this.#containerKey(id);
    const existing = this.#containers.get(key);
    if (existing !== undefined) {
      if (parent !== undefined) existing._parentLink = { container: parent };
      if (hydrate) this._ensureContainerHydrated(existing);
      return existing;
    }
    if (parent === undefined && isMergeableContainerId(id)) {
      const parsedMergeable = parseMergeableContainerId(id);
      if (parsedMergeable !== undefined) {
        parent = this.#containers.get(formatContainerId(parsedMergeable.parent));
      }
    }
    const container =
      typeof id.containerType === "string"
        ? createContainer(codecTypeToPublic(id.containerType))
        : new LoroUnknown(id.containerType.value);
    container._attach(this, id, parent);
    this.#containers.set(key, container);
    const containers = this.#containers;
    this.#importUndo?.push(() => containers.delete(key));
    if (id.kind === "root" && !isMergeableContainerId(id)) {
      const cid = formatContainerId(id);
      const roots = this.#roots;
      const previous = roots.get(cid);
      roots.set(cid, container);
      this.#importUndo?.push(() => {
        if (previous === undefined) roots.delete(cid);
        else roots.set(cid, previous);
      });
    }
    if (hydrate) this._ensureContainerHydrated(container);
    return container;
  }

  #markDeferredDirty(key: string): void {
    const deferred = this.#deferredSnapshotState;
    if (deferred === undefined) return;
    if (deferred.deletedContainers.has(key)) {
      const prev = deferred.deletedContainers.get(key)!;
      if (this.#importUndo) {
        this.#importUndo.push(() => deferred.deletedContainers.set(key, prev));
      }
      deferred.deletedContainers.delete(key);
    }
    if (deferred.dirtyContainers.has(key)) return;
    if (this.#importUndo) {
      this.#importUndo.push(() => deferred.dirtyContainers.delete(key));
    }
    deferred.dirtyContainers.add(key);
  }

  #markDeferredHydrated(key: string): void {
    const deferred = this.#deferredSnapshotState;
    if (deferred === undefined || deferred.hydratedContainers.has(key)) return;
    if (this.#importUndo) {
      this.#importUndo.push(() => deferred.hydratedContainers.delete(key));
    }
    deferred.hydratedContainers.add(key);
  }

  #setDeferredDepth(key: string, depth: bigint): void {
    const deferred = this.#deferredSnapshotState;
    if (deferred === undefined) return;
    if (this.#importUndo) {
      const had = deferred.containerDepths.has(key);
      const prev = deferred.containerDepths.get(key);
      this.#importUndo.push(() => {
        if (had) deferred.containerDepths.set(key, prev!);
        else deferred.containerDepths.delete(key);
      });
    }
    deferred.containerDepths.set(key, depth);
  }

  #markDeferredDeleted(key: string, parsed: CodecContainerId): void {
    const deferred = this.#deferredSnapshotState;
    if (deferred === undefined) return;
    if (this.#importUndo) {
      const had = deferred.deletedContainers.has(key);
      const prev = deferred.deletedContainers.get(key);
      this.#importUndo.push(() => {
        if (had) deferred.deletedContainers.set(key, prev!);
        else deferred.deletedContainers.delete(key);
      });
    }
    deferred.deletedContainers.set(key, parsed);
  }

  _ensureContainerHydrated(container: LoroContainer): void {
    const deferred = this.#deferredSnapshotState;
    const id = container._codecId;
    if (deferred === undefined || id === undefined) return;
    const key = this.#containerKey(id);
    if (deferred.hydratedContainers.has(key) || deferred.hydratingContainers.has(key)) {
      return;
    }
    const entry = getLazyStateSnapshotContainer(deferred.store, id);
    if (entry === undefined) {
      this.#markDeferredHydrated(key);
      this.#markDeferredDirty(key);
      return;
    }

    deferred.hydratingContainers.add(key);
    try {
      const parent =
        entry.wrapper.parent === undefined
          ? undefined
          : this.#getOrCreateContainer(entry.wrapper.parent, undefined, false);
      container._attach(this, id, parent);
      container._reset();
      this.#hydrateContainerState(
        container,
        deferred.counters.get(id) ?? entry.wrapper.state,
      );
      this.#markSnapshotSequence(container, deferred.version);
      this.#setDeferredDepth(key, entry.wrapper.depth);
      this.#markDeferredHydrated(key);
    } finally {
      deferred.hydratingContainers.delete(key);
    }
  }

  /**
   * Drops the lazily decoded latest-state SSTable before a full replay. Replay
   * rebuilds every container from history (or the shallow root); an entry left
   * in the lazy store would later be hydrated on top of the replayed ops.
   */
  #discardDeferredSnapshotState(): void {
    if (this.#deferredSnapshotState === undefined) return;
    this.#materializeDeferredHistory();
    this.#deferredSnapshotState = undefined;
  }

  #containerKey(id: CodecContainerId): string {
    let key = this.#containerKeys.get(id);
    if (key === undefined) {
      key = formatContainerId(id);
      this.#containerKeys.set(id, key);
    }
    return key;
  }

  #ensurePending(): PendingChange {
    if (this.#pending !== undefined) return this.#pending;
    if (this.#detached && !this.#detachedEditing) {
      throw new Error("cannot edit a detached document; call attach() first");
    }
    const from = this.#frontiersCodec();
    const lamport = from.reduce(
      (max, dependency) => Math.max(max, this.#lamportAt(dependency) + 1),
      0,
    );
    this.#nextCounter = Math.max(
      this.#nextCounter,
      this.oplogVersion().get(this.#peer) ?? 0,
    );
    const lastParked = this.#lastParkedAtOrAfter(this.#peer, this.#nextCounter);
    if (lastParked !== undefined) {
      throw concurrentOpsWithSamePeerIdError(this.#peer, lastParked, this.#nextCounter);
    }
    if (this.#detachedEditing && this.#nextCounter > 0) {
      let maxLastCounter = -1;
      for (const dep of from) {
        const depVersion = this.#causalVersionAt([dep]);
        maxLastCounter = Math.max(maxLastCounter, (depVersion.get(this.#peer) ?? 0) - 1);
      }
      if (this.#nextCounter !== maxLastCounter + 1) {
        throw concurrentOpsWithSamePeerIdError(
          this.#peer,
          maxLastCounter,
          this.#nextCounter,
        );
      }
    }
    this.#pending = {
      id: { peer: this.#peer, counter: this.#nextCounter },
      dependencies: from.map((id) => ({ ...id })),
      lamport,
      from,
      operations: [],
      operationLength: 0,
      causalVersion: this.#causalVersionAt(from),
      keys: [],
      keyIndices: new Map(),
      changedContainers: new Set(),
      beforeValues: new Map(),
      eventStates: new Map(),
      undoRecorder:
        this.#undoSubscribers.size > 0
          ? {
              valid: true,
              mapPrev: new Map(),
              treePrev: new Map(),
              movableOps: [],
              movableCount: 0,
              textTouches: new Set(),
              hasMark: false,
              hasChildDelete: false,
              hasMergeable: false,
              hasMixedText: false,
              textKind: new Map(),
              listKind: new Map(),
              deletions: new Map(),
            }
          : undefined,
    };
    return this.#pending;
  }

  #nextOperationCounter(pending: PendingChange): number {
    return pending.id.counter + pending.operationLength;
  }

  #appendAndApply(
    container: LoroContainer,
    content: DecodedOperationContent,
    length: number,
    preferredChild?: LoroContainer,
  ): DecodedOperation {
    if (container._codecId === undefined || container._doc !== this)
      throw new Error("container is detached");
    if (!this.#purgeScope?.has(container.id) && this._isContainerUnreachable(container)) {
      throw new Error(`Container ${container.id} has been deleted`);
    }
    if (
      container._codecId.kind === "root" &&
      !isMergeableContainerId(container._codecId) &&
      !this.#roots.has(container.id)
    ) {
      this.#roots.set(container.id, container);
    }
    this._ensureContainerHydrated(container);
    const pending = this.#ensurePending();
    const counter = this.#nextOperationCounter(pending);
    const operation: DecodedOperation = {
      container: container._codecId,
      counter,
      length,
      content,
    };
    this.#captureUndoBeforeOp(pending, container, operation);
    if (preferredChild !== undefined) {
      const childId = this.#childIdForOperation(operation, preferredChild.kind());
      preferredChild._attach(this, childId, container);
      this.#containers.set(preferredChild.id, preferredChild);
      this.#markDeferredDirty(preferredChild.id);
    }
    if (!appendToTrailingListInsert(pending.operations, operation)) {
      pending.operations.push(operation);
    }
    pending.operationLength += operation.length;
    pending.changedContainers.add(container.id);
    const causalVersion = pending.causalVersion;
    causalVersion.set(
      pending.id.peer,
      Math.max(causalVersion.get(pending.id.peer) ?? 0, operation.counter),
    );
    const finishEvent = this.#prepareEvent(
      pending,
      container,
      operation,
      pending.id,
      causalVersion,
      false,
      pending.undoRecorder?.valid === true ? pending.undoRecorder : undefined,
    );
    this.#applyOperation(
      operation,
      pending.keys,
      pending.id,
      pending.lamport,
      causalVersion,
      container,
      container instanceof LoroMovableList && this.#hasEventSubscribers()
        ? this.#movableEvents(pending, container)
        : undefined,
      true,
      this.#hasEventSubscribers() ? pending : undefined,
    );
    this.#markDeferredDirty(container.id);
    finishEvent?.();
    return operation;
  }

  #prepareEvent(
    recording: EventRecording,
    container: LoroContainer,
    operation: DecodedOperation,
    changeId: CodecId,
    causalVersion: CausalVersion,
    force = false,
    undo?: PendingUndoRecorder,
  ): (() => void) | undefined {
    if (!force && !this.#hasEventSubscribers()) return undefined;
    // MovableListState reports its own changes; see #applyOperation.
    if (container instanceof LoroMovableList) return undefined;
    const content = operation.content;
    if (container instanceof LoroText) {
      const state = this.#sequenceEventState(recording, container, "text");
      if (content.type === "text-insert") {
        return () => {
          const first = container._sequence.findById({
            peer: changeId.peer,
            counter: operation.counter,
          });
          if (first === undefined || first.deleted) return;
          const position = container._sequence.visibleMetricOffsetOf(first, "utf16");
          if (position === undefined) return;
          state.diff.insertText(
            position,
            content.value,
            textElementAttributes(container, first),
          );
        };
      }
      if (content.type === "text-delete") {
        for (const range of this.#sequenceEventDeletionRanges(
          container,
          this.#textDeleteTargets(container, content, causalVersion),
        ).reverse()) {
          if (undo !== undefined) this.#captureUndoDeletion(undo, container, range);
          state.diff.delete(range.position, range.length);
        }
        return undefined;
      }
      if (content.type === "text-mark") return undefined;
      if (content.type === "text-mark-end") {
        // A style takes effect with its end anchor: report the text whose
        // attribute it changes.
        return () => {
          const style = container._styleAt({
            peer: changeId.peer,
            counter: operation.counter - 1,
          });
          if (style === undefined) return;
          const value =
            style.value === null ? null : (runtimeValueToJson(style.value) as Value);
          for (const range of container._sequence.visibleMetricRangesForIdRuns(
            container._styleChangeRuns(style),
            "utf16",
          )) {
            state.diff.formatText(range.start, range.end - range.start, style.key, value);
          }
        };
      }
    } else if (container instanceof LoroList) {
      const state = this.#sequenceEventState(recording, container, "list");
      if (content.type === "list-insert") {
        return () => {
          const first = container._sequence.findById({
            peer: changeId.peer,
            counter: operation.counter,
          });
          if (first === undefined || first.deleted) return;
          const position = container._sequence.visibleIndexOf(first);
          if (position === undefined) return;
          state.diff.insertList(
            position,
            container
              ._visibleElementsRange(position, position + content.values.length)
              .map((element) => cloneRuntimeValue(element.value)),
          );
        };
      }
      if (content.type === "list-delete") {
        for (const range of this.#sequenceEventDeletionRanges(container, [
          { start: content.startId, length: Math.abs(Number(content.length)) },
        ]).reverse()) {
          if (undo !== undefined) this.#captureUndoDeletion(undo, container, range);
          state.diff.delete(range.position, range.length);
        }
        return undefined;
      }
    } else if (container instanceof LoroMap) {
      if (content.type === "map-insert" || content.type === "map-delete") {
        this.#recordMapEventOriginal(recording, container, content.key);
        return undefined;
      }
    } else if (container instanceof LoroTree) {
      if (
        content.type === "tree-create" ||
        content.type === "tree-move" ||
        content.type === "tree-delete"
      ) {
        this.#recordTreeEventOriginal(
          this.#treeEventOriginals(recording, container),
          container,
          formatTreeId(content.subject),
        );
        return undefined;
      }
    } else if (container instanceof LoroCounter) {
      this.#recordCounterEventOriginal(recording, container);
      return undefined;
    }

    if (!recording.beforeValues.has(container.id)) {
      recording.beforeValues.set(container.id, containerEventValue(container));
    }
    return undefined;
  }

  #eventState<K extends PendingEventState["kind"]>(
    recording: EventRecording,
    container: LoroContainer,
    kind: K,
    create: () => Extract<PendingEventState, { kind: K }>,
  ): Extract<PendingEventState, { kind: K }> {
    const existing = recording.eventStates.get(container.id);
    if (existing !== undefined) {
      if (existing.kind !== kind) throw new Error("event state kind changed");
      return existing as Extract<PendingEventState, { kind: K }>;
    }
    const state = create();
    recording.eventStates.set(container.id, state);
    return state;
  }

  #sequenceEventState(
    recording: EventRecording,
    container: LoroText | LoroList,
    kind: "text" | "list",
  ): Extract<PendingEventState, { kind: "sequence" }> {
    return this.#eventState(recording, container, "sequence", () => ({
      kind: "sequence",
      diff: new SequenceEventDiff(kind, container.length),
    }));
  }

  #movableEvents(recording: EventRecording, list: LoroMovableList): MovableListEvents {
    const diff = this.#sequenceEventState(recording, list, "list").diff;
    return {
      delete: (position, length) => diff.delete(position, length),
      insertList: (position, values) => diff.insertList(position, values),
    };
  }

  #recordMapEventOriginal(recording: EventRecording, map: LoroMap, key: string): void {
    const state = this.#eventState(recording, map, "map", () => ({
      kind: "map",
      originals: new Map(),
    }));
    if (state.originals.has(key)) return;
    const record = map._entries.get(key);
    state.originals.set(key, {
      present: record !== undefined,
      visible: record !== undefined && !record.deleted,
      value:
        record === undefined || record.deleted
          ? undefined
          : cloneRuntimeValue(record.value),
    });
  }

  #treeEventOriginals(
    recording: EventRecording,
    tree: LoroTree,
  ): Map<TreeID, TreeEventNode | undefined> {
    return this.#eventState(recording, tree, "tree", () => ({
      kind: "tree",
      originals: new Map(),
    })).originals;
  }

  #recordTreeEventOriginal(
    originals: Map<TreeID, TreeEventNode | undefined>,
    tree: LoroTree,
    id: TreeID,
  ): void {
    if (originals.has(id)) return;
    const record = tree._nodes.get(id);
    originals.set(
      id,
      record === undefined || record.deleted
        ? undefined
        : this.#treeEventNode(tree, record),
    );
  }

  #recordCounterEventOriginal(recording: EventRecording, counter: LoroCounter): void {
    this.#eventState(recording, counter, "counter", () => ({
      kind: "counter",
      before: counter._sum,
    }));
  }

  #treeEventNode(tree: LoroTree, record: TreeNodeRecord): TreeEventNode {
    return {
      id: formatTreeId(record.id),
      parent: record.parent === undefined ? undefined : formatTreeId(record.parent),
      index: tree._indexOf(record),
      fractionalIndex: bytesToHex(record.position).toUpperCase(),
    };
  }

  #sequenceEventDeletionRanges(
    container: LoroText | LoroList,
    runs: readonly SequenceIdRun[],
  ): { position: number; length: number }[] {
    return container._sequence
      .visibleMetricRangesForIdRuns(runs, "utf16")
      .map(({ start, end }) => ({ position: start, length: end - start }));
  }

  #textDeleteTargets(
    text: LoroText,
    content: Extract<DecodedOperationContent, { type: "text-delete" }>,
    causalVersion: CausalVersion,
  ): SequenceIdRun[] {
    const length = Number(content.length);
    // A reversed (backspace) span stores its rightmost position.
    return text._deleteTargets(
      length < 0 ? content.position + length + 1 : content.position,
      Math.abs(length),
      content.startId,
      causalVersion,
    );
  }

  #recordedEventDiffs(
    recording: EventRecording,
    includeMapTombstones = false,
  ): Map<string, Diff> {
    const diffs = new Map<string, Diff>();
    for (const [id, state] of recording.eventStates) {
      const container = this.#containers.get(id);
      if (container === undefined) continue;
      if (state.kind === "sequence") {
        diffs.set(id, state.diff.toDiff());
      } else if (state.kind === "map" && container instanceof LoroMap) {
        const updated: [string, unknown][] = [];
        for (const [key, original] of state.originals) {
          const record = container._entries.get(key);
          const present = record !== undefined;
          const visible = record !== undefined && !record.deleted;
          const value = visible ? cloneRuntimeValue(record.value) : undefined;
          if (
            (includeMapTombstones && present !== original.present) ||
            visible !== original.visible ||
            !eventValuesEqual(value, original.value)
          ) {
            updated.push([key, value]);
          }
        }
        diffs.set(id, { type: "map", updated: Object.fromEntries(updated) });
      } else if (state.kind === "counter" && container instanceof LoroCounter) {
        diffs.set(id, counterDiff(container._sum.merge(state.before, -1)));
      } else if (state.kind === "tree" && container instanceof LoroTree) {
        const before: TreeEventNode[] = [];
        const after: TreeEventNode[] = [];
        for (const [nodeId, original] of state.originals) {
          if (original !== undefined) before.push(original);
          const record = container._nodes.get(nodeId);
          if (record !== undefined && !record.deleted) {
            after.push(this.#treeEventNode(container, record));
          }
        }
        diffs.set(id, { type: "tree", diff: treeDelta(before, after) });
      }
    }
    return diffs;
  }

  #attachChild<C extends Container>(
    parent: LoroContainer,
    child: C,
    content: (rawType: number) => DecodedOperationContent,
  ): C {
    if (child._doc !== undefined && child._doc !== this) {
      throw new Error("cannot attach a container from another document");
    }
    const blueprint = captureBlueprint(child);
    const attached = createContainer(child.kind()) as C;
    const rawType = containerTypeToRawByte(publicTypeToCodec(child.kind()));
    this.#appendAndApply(parent, content(rawType), 1, attached);
    restoreBlueprint(attached, blueprint);
    if (!child.isAttached()) child._attached = attached;
    return attached;
  }

  #childIdForOperation(
    operation: DecodedOperation,
    type: ContainerType,
  ): CodecContainerId {
    return {
      kind: "normal",
      peer: this.#peer,
      counter: operation.counter,
      containerType: publicTypeToCodec(type),
    };
  }

  #deleteSequenceRuns(container: LoroList, position: number, length: number): void {
    for (const run of container._sequence.visibleIdRuns(position, position + length)) {
      this.#appendAndApply(
        container,
        { type: "list-delete", position, length: BigInt(run.length), startId: run.start },
        run.length,
      );
    }
  }

  /**
   * Writes the delete ops for a UTF-16 range like Rust: one op per text run
   * (style anchors split runs and are never deleted), last run first, so every
   * recorded position is still the run's entity position.
   */
  #deleteTextRuns(container: LoroText, position: number, length: number): void {
    const runs = container._deleteRuns(position, position + length);
    for (let index = runs.length - 1; index >= 0; index -= 1) {
      const { position: entity, run } = runs[index]!;
      this.#appendAndApply(
        container,
        {
          type: "text-delete",
          position: entity,
          length: BigInt(run.length),
          startId: run.start,
        },
        run.length,
      );
      this.#mergeTrailingTextDeletes();
    }
  }

  #mergeTrailingTextDeletes(): void {
    const operations = this.#pending?.operations;
    if (operations === undefined || operations.length < 2) return;
    const left = operations[operations.length - 2]!;
    const right = operations[operations.length - 1]!;
    if (
      left.content.type !== "text-delete" ||
      right.content.type !== "text-delete" ||
      !containerIdsEqual(left.container, right.container)
    ) {
      return;
    }

    const leftLength = Number(left.content.length);
    const rightLength = Number(right.content.length);
    if (rightLength <= 0 || left.content.startId.peer !== right.content.startId.peer) {
      return;
    }

    let mergedLength: number | undefined;
    let startId = left.content.startId;
    if (
      leftLength > 0 &&
      left.content.position === right.content.position &&
      right.content.startId.counter === left.content.startId.counter + leftLength
    ) {
      mergedLength = leftLength + rightLength;
    } else if (
      leftLength === 1 &&
      right.content.position + rightLength === left.content.position &&
      right.content.startId.counter + rightLength === left.content.startId.counter
    ) {
      mergedLength = -(leftLength + rightLength);
      startId = right.content.startId;
    } else if (
      leftLength < 0 &&
      right.content.position + rightLength - 1 === left.content.position + leftLength &&
      right.content.startId.counter + rightLength === left.content.startId.counter
    ) {
      mergedLength = leftLength - rightLength;
      startId = right.content.startId;
    }
    if (mergedLength === undefined) return;

    operations.splice(operations.length - 2, 2, {
      ...left,
      length: left.length + right.length,
      content: {
        ...left.content,
        length: BigInt(mergedLength),
        startId,
      },
    });
  }

  #encodeRuntimeValue(value: unknown, pending: PendingChange): ChangeLoroValue {
    const primitive = encodePrimitiveValue(value);
    if (primitive !== undefined) return primitive;
    if (Array.isArray(value)) {
      return {
        type: "list",
        value: value.map((item) => this.#encodeRuntimeValue(item, pending)),
      };
    }
    if (isContainer(value))
      throw new TypeError("attach child containers with a container-specific method");
    if (value instanceof Map) {
      const entries: [bigint, ChangeLoroValue][] = [];
      for (const [key, item] of value.entries()) {
        if (typeof key !== "string") throw new TypeError("Map keys must be strings");
        entries.push([
          BigInt(internIndex(pending.keys, pending.keyIndices, key)),
          this.#encodeRuntimeValue(item, pending),
        ]);
      }
      return { type: "map", value: entries };
    }
    if (typeof value === "object") {
      if (Object.getOwnPropertySymbols(value).length > 0) {
        throw new TypeError("Object keys must be strings");
      }
      return {
        type: "map",
        value: Object.entries(value!).map(([key, item]) => [
          BigInt(internIndex(pending.keys, pending.keyIndices, key)),
          this.#encodeRuntimeValue(item, pending),
        ]),
      };
    }
    throw new TypeError(`unsupported Loro value type: ${typeof value}`);
  }

  #decodeRuntimeValue(
    value: ChangeLoroValue,
    keys: readonly string[],
    operationId: CodecId,
    parent: LoroContainer,
  ): RuntimeValue {
    return decodeChangeLoroValue<RuntimeValue>(
      value,
      keys,
      operationId,
      (bytes) => bytes.slice(),
      (id) => this.#getOrCreateContainer(id, parent),
      () => new Error("change value map key index is out of range"),
    );
  }

  #applyOperation(
    operation: DecodedOperation,
    keys: readonly string[],
    changeId: CodecId,
    changeLamport: number,
    causalVersion: CausalVersion,
    knownContainer?: LoroContainer,
    movableEvents?: MovableListEvents,
    local = false,
    recording?: EventRecording,
  ): void {
    const container = knownContainer ?? this.#getOrCreateContainer(operation.container);
    if (this.#snapshotSequences.size !== 0) {
      const entry = this.#snapshotSequences.get(container.id);
      if (
        entry?.kind === "unreplayable" &&
        operation.counter + operation.length > (entry.applied.get(changeId.peer) ?? 0)
      ) {
        entry.applied.set(changeId.peer, operation.counter + operation.length);
      }
    }
    const operationId = { peer: changeId.peer, counter: operation.counter };
    const lamport = changeLamport + (operation.counter - changeId.counter);
    const writer: LastWriter = { peer: changeId.peer, lamport };
    const content = operation.content;
    if (container instanceof LoroUnknown) return;
    switch (content.type) {
      case "map-insert":
        {
          const rawValue = this.#decodeRuntimeValue(
            content.value,
            keys,
            operationId,
            container,
          );
          (container as LoroMap)._applyValue(
            content.key,
            this.#materializeMapValue(container as LoroMap, content.key, rawValue),
            writer,
            rawValue,
          );
        }
        return;
      case "map-delete":
        (container as LoroMap)._applyDelete(content.key, writer);
        return;
      case "movable-list-insert":
      case "list-insert": {
        const values = content.values.map((value, index) =>
          this.#decodeRuntimeValue(
            value,
            keys,
            { peer: operationId.peer, counter: operationId.counter + index },
            container,
          ),
        );
        if (content.type === "movable-list-insert") {
          (container as LoroMovableList)._state.applyInsert(
            content.position,
            values,
            operationId,
            lamport,
            causalVersion,
            movableEvents,
          );
        } else {
          (container as LoroList)._insertFugue(
            content.position,
            values,
            values.map((_, index) => ({
              peer: operationId.peer,
              counter: operationId.counter + index,
            })),
            values.map((_, index) => lamport + index),
            causalVersion,
          );
        }
        return;
      }
      case "movable-list-delete":
        (container as LoroMovableList)._state.applyDelete(
          content.startId,
          Number(content.length),
          operationId,
          movableEvents,
        );
        return;
      case "list-delete":
        (container as LoroList)._deleteIdSpan(
          content.startId,
          Number(content.length),
          operationId,
        );
        return;
      case "text-insert": {
        (container as LoroText)._insertFugue(
          content.position,
          content.value,
          operationId,
          lamport,
          causalVersion,
        );
        return;
      }
      case "text-delete": {
        const length = Number(content.length);
        const text = container as LoroText;
        const runs = local
          ? [{ start: content.startId, length: Math.abs(length) }]
          : this.#textDeleteTargets(text, content, causalVersion);
        text._deleteTargetRuns(runs, length < 0, operationId);
        return;
      }
      case "text-mark": {
        const value = this.#decodeRuntimeValue(
          content.value,
          keys,
          operationId,
          container,
        );
        (container as LoroText)._applyStyleStart(
          content.start,
          {
            startId: operationId,
            lamport,
            info: content.info,
            value,
            key: content.key,
            end: content.end,
          },
          lamport,
          causalVersion,
        );
        return;
      }
      case "text-mark-end":
        (container as LoroText)._applyStyleEnd(operationId, lamport, causalVersion);
        return;
      case "movable-list-move":
        (container as LoroMovableList)._state.applyMove(
          content.from,
          content.to,
          content.elementId,
          operationId,
          lamport,
          causalVersion,
          movableEvents,
        );
        return;
      case "movable-list-set":
        (container as LoroMovableList)._state.applySet(
          content.elementId,
          this.#decodeRuntimeValue(content.value, keys, operationId, container),
          writer,
          operationId,
          movableEvents,
          local,
        );
        return;
      case "tree-create":
      case "tree-move":
      case "tree-delete": {
        const tree = container as LoroTree;
        const moves = (tree._moves ??= new TreeMoves(tree._nodes.values()));
        this.#installTreeMoves(
          tree,
          moves.apply(content, operationId, writer),
          recording,
        );
        return;
      }
      case "future":
        if (container instanceof LoroCounter) {
          const delta = counterDelta(content);
          if (delta !== undefined) container._sum = container._sum.add(delta);
        }
    }
  }

  /**
   * Runs an import so that it either completes or leaves no trace: history,
   * pending changes, version, containers and state are restored when it
   * throws, and no event has been emitted yet (the caller emits after success),
   * so subscribers and undo managers never see a partial import. This mirrors
   * the Rust contract in context/import-batch-atomicity.md.
   */
  #captureImportCheckpoint(): ImportCheckpoint {
    const pristine =
      this.#history.size === 0 &&
      this.#pendingHistory.size === 0 &&
      this.#deferredSnapshotHistory === undefined &&
      this.#shallowRootStore === undefined;
    return {
      pristine,
      history: this.#history,
      historyOrder: this.#historyOrder,
      historyByPeer: this.#historyByPeer,
      historyEndByPeer: this.#historyEndByPeer,
      historyOperationCount: this.#historyOperationCount,
      historyFrontiers: new Map(this.#historyFrontiers),
      dependencyVersionCache: this.#dependencyVersionCache,
      mapOperationHistory: this.#mapOperationHistory,
      containersWithOperations: this.#containersWithOperations,
      parentEdges: this.#parentEdges,
      pendingHistory: new Map(this.#pendingHistory),
      seenCommittedPeers: new Set(this.#seenCommittedPeers),
      deferredSnapshotHistory: this.#deferredSnapshotHistory,
      // Journaled per write (`#markDeferred*`): cloning all hydrated sets on
      // every incremental import would turn O(1) imports into O(containers).
      deferredSnapshotState: this.#deferredSnapshotState,
      // Journaled per write (`#journalSnapshotSequence`): a document can hold
      // one entry per hydrated sequence, too many to copy on every import.
      snapshotSequences: pristine
        ? new Map(this.#snapshotSequences)
        : this.#snapshotSequences,
      shallowRootEntries: this.#shallowRootEntries,
      shallowStartVersion: this.#shallowStartVersion,
      shallowRootVersion: this.#shallowRootVersion,
      shallowRootFrontiers: this.#shallowRootFrontiers,
      shallowRootStore: this.#shallowRootStore,
      nextCounter: this.#nextCounter,
      containers: pristine ? new Map(this.#containers) : this.#containers,
      roots: pristine ? new Map(this.#roots) : this.#roots,
    };
  }

  #restoreImportCheckpoint(checkpoint: ImportCheckpoint): void {
    const undo = this.#importUndo;
    const touchedState = this.#importTouchedState;
    this.#importUndo = undefined;
    if (undo === null || undo === undefined) {
      if (undo === null) {
        // Nothing existed before; drop everything the import added in place.
        checkpoint.history.clear();
        checkpoint.historyOrder = new OrderedIndex<HistoryRecord>(compareHistoryRecords);
        checkpoint.historyByPeer.clear();
        checkpoint.historyEndByPeer.clear();
        checkpoint.mapOperationHistory.clear();
        checkpoint.containersWithOperations.clear();
        checkpoint.parentEdges.clear();
      }
    } else {
      for (let index = undo.length - 1; index >= 0; index -= 1) undo[index]!();
    }
    this.#history = checkpoint.history;
    this.#historyOrder = checkpoint.historyOrder;
    this.#historyByPeer = checkpoint.historyByPeer;
    this.#historyEndByPeer = checkpoint.historyEndByPeer;
    this.#historyOperationCount = checkpoint.historyOperationCount;
    this.#historyFrontiers = checkpoint.historyFrontiers;
    this.#sortedHistoryCache = undefined;
    this.#dependencyVersionCache = checkpoint.dependencyVersionCache;
    this.#mapOperationHistory = checkpoint.mapOperationHistory;
    this.#containersWithOperations = checkpoint.containersWithOperations;
    this.#parentEdges = checkpoint.parentEdges;
    this.#pendingHistory = checkpoint.pendingHistory;
    this.#seenCommittedPeers = checkpoint.seenCommittedPeers;
    this.#deferredSnapshotHistory = checkpoint.deferredSnapshotHistory;
    this.#deferredSnapshotState = checkpoint.deferredSnapshotState;
    this.#snapshotSequences = checkpoint.snapshotSequences;
    this.#shallowRootEntries = checkpoint.shallowRootEntries;
    // The per-container record index may hold the rolled-back records.
    this.#historyRevision += 1;
    this.#containerHistoryIndex = undefined;
    this.#shallowStartVersion = checkpoint.shallowStartVersion;
    this.#shallowRootVersion = checkpoint.shallowRootVersion;
    this.#shallowRootFrontiers = checkpoint.shallowRootFrontiers;
    this.#shallowRootStore = checkpoint.shallowRootStore;
    this.#nextCounter = checkpoint.nextCounter;
    this.#containers = checkpoint.containers;
    this.#roots = checkpoint.roots;
    // State was changed in place; rebuild it from the restored history.
    if (touchedState) {
      this.#rebuildFromHistory(this.#detached ? this.#checkoutVersion : undefined);
    }
  }

  #atomically<T>(run: () => T): T {
    if (this.#importUndo !== undefined) return run();
    const checkpoint = this.#captureImportCheckpoint();
    this.#importUndo = checkpoint.pristine ? null : [];
    this.#importTouchedState = false;
    try {
      return run();
    } catch (error) {
      this.#restoreImportCheckpoint(checkpoint);
      throw error;
    } finally {
      this.#importUndo = undefined;
      this.#importTouchedState = false;
    }
  }

  #applySnapshotImportRecords(
    records: readonly HistoryRecord[],
    version: VersionVector,
  ): { beforeValues: Map<string, unknown>; preparedDiffs: Map<string, Diff> } {
    this.#prepareSnapshotImport(records, version);
    const recording = this.#hasEventSubscribers()
      ? { beforeValues: new Map(), eventStates: new Map() }
      : undefined;
    this.#applyRecords(records, recording);
    return {
      beforeValues: recording?.beforeValues ?? new Map(),
      preparedDiffs:
        recording === undefined ? new Map() : this.#recordedEventDiffs(recording),
    };
  }

  #installShallowRoot(
    shallowRoot: ShallowRootMetadata | undefined,
    rootEntries: Map<string, StateSnapshotContainerEntry> | undefined,
  ): void {
    if (shallowRoot === undefined) return;
    this.#shallowStartVersion = shallowRoot.startVersion;
    this.#shallowRootVersion = shallowRoot.rootVersion;
    this.#shallowRootFrontiers = shallowRoot.rootFrontiers;
    this.#shallowRootStore = shallowRoot.rootStore;
    this.#shallowRootEntries = rootEntries;
  }

  #decodeImportData(parsed: ParsedDocument): DecodedImportData {
    if (parsed.mode === EncodeMode.FastUpdates) {
      const records = decodeFastUpdatesBody(parsed.body).flatMap(
        decodeHistoryRecordBlock,
      );
      return {
        mode: parsed.mode,
        records,
        changeCount: records.length,
        shallowPrefix: 0,
      };
    }

    const snapshot = decodeFastSnapshotBody(parsed.body);
    const oplogEntries = decodeSstable(snapshot.oplog);
    const { startVersion, startFrontiers, endVersion, records } = parseOplogSstable(
      oplogEntries,
      { decodeRecords: true, validateKeys: true },
    );
    let shallowPrefix = 0;
    if (snapshot.shallowRootState.length > 0 && startVersion !== undefined) {
      for (const { counter } of startVersion._codecEntriesUnsorted()) {
        if (counter > 0) shallowPrefix += counter;
      }
    }
    return {
      mode: parsed.mode,
      records,
      snapshot,
      oplogEntries,
      ...(startVersion === undefined ? {} : { startVersion }),
      ...(startFrontiers === undefined ? {} : { startFrontiers }),
      ...(endVersion === undefined ? {} : { endVersion }),
      changeCount: records.length,
      shallowPrefix,
    };
  }

  #integrateHistory(
    records: readonly HistoryRecord[],
    mergeInterval: bigint | undefined = 0n,
    checkShallowDeps = true,
  ): IntegrationResult {
    const added: HistoryRecord[] = [];
    const addedRecordIndices = new Map<HistoryRecord, number>();
    let hasDepsBeforeShallowRoot = false;
    for (const record of records) {
      const key = idKey(record.change.id);
      const knownEnd = Math.max(
        this.#shallowStartVersion.get(record.change.id.peer) ?? 0,
        this.#deferredSnapshotHistory?.endVersion.get(record.change.id.peer) ?? 0,
        this.#historyEndByPeer.get(record.change.id.peer) ?? 0,
      );
      const recordEnd = record.change.id.counter + changeLength(record.change);
      if (recordEnd <= knownEnd) continue;
      const pending = this.#pendingHistory.get(key);
      if (
        pending !== undefined &&
        pending.change.id.counter + changeLength(pending.change) >= recordEnd
      )
        continue;
      this.#pendingHistory.set(key, record);
    }

    let promoted = true;
    while (promoted) {
      promoted = false;
      const version = this.#historyVersion();
      for (const pendingRecord of [...this.#pendingHistory.values()].sort(
        compareHistoryRecords,
      )) {
        let record = pendingRecord;
        let change = record.change;
        let key = idKey(change.id);
        let sliced = false;
        const knownEnd = version.get(change.id.peer) ?? 0;
        const changeEnd = change.id.counter + changeLength(change);
        if (change.id.counter < knownEnd) {
          this.#pendingHistory.delete(key);
          if (changeEnd <= knownEnd) {
            promoted = true;
            continue;
          }
          record = {
            ...record,
            change: sliceChange(
              change,
              knownEnd - change.id.counter,
              changeLength(change),
            ),
          };
          change = record.change;
          key = idKey(change.id);
          this.#pendingHistory.set(key, record);
          sliced = true;
          promoted = true;
        }
        if (change.id.counter !== (version.get(change.id.peer) ?? 0)) continue;
        if (
          change.dependencies.some((dependency) => !this.#historyContainsId(dependency))
        ) {
          continue;
        }
        // Re-validate unlocked pending changes against shallow root (#1280).
        if (
          checkShallowDeps &&
          this.#shallowRootStore !== undefined &&
          this.#shallowRootFrontiers.length > 0
        ) {
          const effectiveDeps =
            sliced || knownEnd > pendingRecord.change.id.counter
              ? [{ peer: change.id.peer, counter: knownEnd - 1 }]
              : change.dependencies;
          if (this.#depsBeforeShallowRoot(effectiveDeps)) {
            this.#pendingHistory.delete(key);
            hasDepsBeforeShallowRoot = true;
            promoted = true;
            continue;
          }
        }
        // Recompute change.lamport from causal deps when all deps are present (#1238).
        let recomputedLamport: number | undefined = 0;
        for (const dep of change.dependencies) {
          const depRecord = this.#recordContaining(dep);
          if (depRecord === undefined) {
            recomputedLamport = undefined;
            break;
          }
          const depLamport =
            depRecord.change.lamport + (dep.counter - depRecord.change.id.counter);
          if (depLamport + 1 > recomputedLamport) recomputedLamport = depLamport + 1;
        }
        if (recomputedLamport !== undefined && recomputedLamport !== change.lamport) {
          const length = changeLength(change);
          change = { ...change, lamport: recomputedLamport };
          changeLengthCache.set(change, length);
          record = { ...record, change };
        }

        this.#pendingHistory.delete(key);
        const previous =
          mergeInterval === undefined
            ? undefined
            : this.#mergeablePreviousRecord(change, mergeInterval);
        if (previous === undefined) {
          this.#setHistoryRecord(key, record, record);
          addedRecordIndices.set(record, added.length);
        } else {
          const addedPreviousIndex = addedRecordIndices.get(previous);
          if (addedPreviousIndex !== undefined) {
            added[addedPreviousIndex] = cloneHistoryRecord(previous);
            addedRecordIndices.delete(previous);
          }
          const previousLength = changeLength(previous.change);
          this.#journalMergedRecord(previous, previousLength);
          const appended = appendHistoryRecord(previous, record, previousLength);
          this.#appendMergedHistoryRecord(previous, appended, previousLength);
        }
        version.set(change.id.peer, change.id.counter + changeLength(change));
        added.push(record);
        this.#seenCommittedPeers.add(change.id.peer);
        promoted = true;
      }
    }
    return {
      added: sortRecordsCausalDag(added),
      pending: [...this.#pendingHistory.values()].sort(compareHistoryRecords),
      ...(hasDepsBeforeShallowRoot ? { hasDepsBeforeShallowRoot: true } : {}),
    };
  }

  #beginImportScope(): {
    readonly checkpoint: ImportCheckpoint;
    readonly prevUndo: (() => void)[] | null | undefined;
    readonly prevTouched: boolean;
  } {
    const checkpoint = this.#captureImportCheckpoint();
    const prevUndo = this.#importUndo;
    const prevTouched = this.#importTouchedState;
    this.#importUndo = checkpoint.pristine ? null : [];
    this.#importTouchedState = false;
    return { checkpoint, prevUndo, prevTouched };
  }

  #commitImportScope(scope: {
    readonly prevUndo: (() => void)[] | null | undefined;
    readonly prevTouched: boolean;
  }): void {
    const innerUndo = this.#importUndo;
    const innerTouched = this.#importTouchedState;
    this.#importUndo = scope.prevUndo;
    this.#importTouchedState = scope.prevTouched || innerTouched;
    if (Array.isArray(scope.prevUndo) && Array.isArray(innerUndo)) {
      appendAll(scope.prevUndo, innerUndo);
    }
  }

  #rollbackImportScope(scope: {
    readonly checkpoint: ImportCheckpoint;
    readonly prevUndo: (() => void)[] | null | undefined;
    readonly prevTouched: boolean;
  }): void {
    this.#restoreImportCheckpoint(scope.checkpoint);
    this.#importUndo = scope.prevUndo;
    this.#importTouchedState = scope.prevTouched;
  }

  #historyContainsId(id: CodecId): boolean {
    if (id.counter < (this.#shallowStartVersion.get(id.peer) ?? 0)) return true;
    if (id.counter < (this.#deferredSnapshotHistory?.endVersion.get(id.peer) ?? 0)) {
      return true;
    }
    return id.counter < (this.#historyEndByPeer.get(id.peer) ?? 0);
  }

  /**
   * Rust's `pending_root_containers_to_materialize`: an import that applies no
   * change still creates the root containers that its pending changes edit, so
   * they read as empty until the changes apply. Mergeable roots are children
   * and wait for their parent.
   */
  #materializePendingRoots(
    imported: readonly HistoryRecord[],
    pending: readonly HistoryRecord[],
  ): void {
    const pendingChanges = new Set(pending.map(({ change }) => idKey(change.id)));
    for (const { change } of imported) {
      if (!pendingChanges.has(idKey(change.id))) continue;
      for (const operation of change.operations) {
        const id = operation.container;
        if (id.kind === "root" && !isMergeableContainerId(id))
          this.#getOrCreateContainer(id);
      }
    }
  }

  #depsBeforeShallowRoot(deps: readonly CodecId[]): boolean {
    if (this.#shallowRootStore === undefined) return false;
    if (this.#shallowRootFrontiers.length === 0) return false;
    if (deps.length === 0) return true;
    const start = this.#shallowStartVersion;
    if (deps.some((dep) => dep.counter < (start.get(dep.peer) ?? 0))) {
      return true;
    }
    const rootKeys = new Set(this.#shallowRootFrontiers.map(idKey));
    if (
      deps.length < this.#shallowRootFrontiers.length &&
      deps.every((dep) => rootKeys.has(idKey(dep)))
    ) {
      return true;
    }
    // Only reject mixed frontiers when every dep is resolvable (#1280);
    // unknown future deps (e.g. {shallow_root, future_peer}) may park and
    // are re-validated when unlocked in #integrateHistory.
    const resolved = new VersionVector();
    for (const dep of deps) {
      if (!this.#historyContainsId(dep)) return false;
      if (rootKeys.has(idKey(dep))) {
        for (const {
          peer,
          counter,
        } of this.#shallowStartVersion._codecEntriesUnsorted()) {
          resolved.set(peer, Math.max(resolved.get(peer) ?? 0, counter));
        }
        resolved.set(dep.peer, Math.max(resolved.get(dep.peer) ?? 0, dep.counter + 1));
        continue;
      }
      const record = this.#recordContaining(dep);
      if (record === undefined) return false;
      for (const [peer, counter] of this.#dependencyVersion(record.change)) {
        resolved.set(peer, Math.max(resolved.get(peer) ?? 0, counter));
      }
      resolved.set(dep.peer, Math.max(resolved.get(dep.peer) ?? 0, dep.counter + 1));
    }
    return !versionIncludes(resolved, this.#shallowRootVersion);
  }

  #assertImportsNotOutdated(records: readonly HistoryRecord[]): void {
    if (this.#shallowRootStore === undefined) return;
    if (this.#shallowRootFrontiers.length === 0) return;
    const known = this.#historyVersion();
    for (const { change } of records) {
      const { peer } = change.id;
      const counter = Math.max(
        known.get(peer) ?? 0,
        this.#shallowRootVersion.get(peer) ?? 0,
      );
      if (change.id.counter + changeLength(change) <= counter) continue;
      const sliced = change.id.counter < counter;
      const ids = sliced ? [{ peer, counter: counter - 1 }] : change.dependencies;
      if (this.#depsBeforeShallowRoot(ids)) {
        throw new Error(OUTDATED_IMPORT_ERROR);
      }
    }
  }

  #applyRecords(records: readonly HistoryRecord[], recording?: EventRecording): void {
    if (this.#importUndo !== undefined) this.#importTouchedState = true;
    for (const record of records)
      this.#applyChange(record.change, record.keys, recording);
  }

  /**
   * Applies the operations of `change`, or only those on `only.container`.
   * Without event recording, a run of text inserts that each continue the
   * previous one is applied as one insert (see coalescedTextInsert).
   */
  #applyChange(
    change: DecodedChange,
    keys: readonly string[],
    recording?: EventRecording,
    only?: { readonly key: string; readonly container: LoroContainer },
  ): void {
    const causalVersion = this.#causalVersionAt(change.dependencies);
    const operations = change.operations;
    for (let index = 0; index < operations.length; ) {
      let operation = operations[index]!;
      let next = index + 1;
      if (only === undefined || this.#containerKey(operation.container) === only.key) {
        const container =
          only?.container ?? this.#getOrCreateContainer(operation.container);
        if (recording === undefined && operation.content.type === "text-insert") {
          ({ operation, next } = coalescedTextInsert(
            operations,
            index,
            (left, right) =>
              left === right || this.#containerKey(left) === this.#containerKey(right),
          ));
        }
        const finishEvent =
          recording === undefined
            ? undefined
            : this.#prepareEvent(
                recording,
                container,
                operation,
                change.id,
                causalVersion,
                true,
              );
        this.#applyOperation(
          operation,
          keys,
          change.id,
          change.lamport,
          causalVersion,
          container,
          recording !== undefined && container instanceof LoroMovableList
            ? this.#movableEvents(recording, container)
            : undefined,
          false,
          recording,
        );
        if (only === undefined) {
          this.#markDeferredDirty(container.id);
        }
        finishEvent?.();
      }
      causalVersion.set(
        change.id.peer,
        Math.max(
          causalVersion.get(change.id.peer) ?? 0,
          operation.counter + operation.length,
        ),
      );
      index = next;
    }
  }

  #canTransitionRecords(records: readonly HistoryRecord[]): boolean {
    const movableOps = new Map<LoroMovableList, MovableTransitionOp[]>();
    // The inserted elements and style anchors each sequence must still hold,
    // checked once per container below: one tree walk per operation made a
    // checkout O(operations * elements).
    const requiredRuns = new Map<LoroList | LoroText, SequenceIdRun[]>();
    const requireRun = (
      container: LoroList | LoroText,
      start: CodecId,
      length: number,
    ): void => {
      getOrCreate(requiredRuns, container, () => []).push({ start, length });
    };
    for (const { change } of records) {
      const causalVersion = this.#causalVersionAt(change.dependencies);
      for (const operation of change.operations) {
        const container = this.#containers.get(this.#containerKey(operation.container));
        const content = operation.content;
        if (
          content.type === "movable-list-insert" ||
          content.type === "movable-list-delete" ||
          content.type === "movable-list-move" ||
          content.type === "movable-list-set"
        ) {
          if (!(container instanceof LoroMovableList)) return false;
          getOrCreate(movableOps, container, () => []).push(
            movableTransitionOp(change, operation),
          );
        } else if (content.type === "text-mark" || content.type === "text-mark-end") {
          // Transitions toggle the style anchors like inserted text; the style
          // covered its range when its end anchor was applied.
          if (!(container instanceof LoroText)) return false;
          requireRun(container, { peer: change.id.peer, counter: operation.counter }, 1);
        } else if (content.type === "text-insert") {
          if (!(container instanceof LoroText)) return false;
          requireRun(
            container,
            { peer: change.id.peer, counter: operation.counter },
            operation.length,
          );
        } else if (content.type === "list-insert") {
          if (!(container instanceof LoroList)) return false;
          requireRun(
            container,
            { peer: change.id.peer, counter: operation.counter },
            operation.length,
          );
        } else if (content.type === "text-delete" || content.type === "list-delete") {
          if (!(container instanceof LoroList || container instanceof LoroText)) {
            return false;
          }
          // A transition only toggles deletions recorded while applying this op.
          // After a replay to an earlier version the op was never applied here.
          let recorded = 0;
          for (const run of container._sequence.idRunsDeletedBy(
            change.id.peer,
            operation.counter,
            operation.counter + operation.length,
          )) {
            recorded += run.length;
          }
          if (recorded < operation.length) return false;
        } else if (content.type === "map-insert" || content.type === "map-delete") {
          if (!(container instanceof LoroMap)) return false;
        } else if (
          content.type === "tree-create" ||
          content.type === "tree-move" ||
          content.type === "tree-delete"
        ) {
          if (!(container instanceof LoroTree)) return false;
        } else if (content.type === "future") {
          if (
            !(container instanceof LoroCounter) ||
            counterDelta(content) === undefined
          ) {
            return false;
          }
        }
        causalVersion.set(
          change.id.peer,
          Math.max(
            causalVersion.get(change.id.peer) ?? 0,
            operation.counter + operation.length,
          ),
        );
      }
    }
    for (const [container, runs] of requiredRuns) {
      if (!container._sequence.containsIdRuns(runs)) return false;
    }
    for (const [container, ops] of movableOps) {
      if (!container._state.canTransition(ops)) return false;
    }
    return true;
  }

  #applyVersionTransition(
    retreat: readonly HistoryRecord[],
    forward: readonly HistoryRecord[],
    target: VersionVector,
    recording?: EventRecording,
  ): void {
    // Keyed by ID: packed text spans hand out a fresh element view per lookup,
    // so an element deleted by two concurrent ops must not be collected twice.
    const sequences = new Map<LoroList | LoroText, SequenceElementSet>();
    const bulkSequenceRemovals = new Map<LoroList | LoroText, SequenceIdRun[]>();
    const bulkSequenceRestorations = new Map<LoroList | LoroText, SequenceIdRun[]>();
    const textAttributeRuns = new Map<LoroText, Map<string, SequenceIdRun[]>>();
    const textStyleContainers = new Set<LoroText>();
    const movableOps = new Map<LoroMovableList, MovableTransitionOp[]>();
    const mapKeys = new Map<LoroMap, Set<string>>();
    const treeSubjects = new Map<LoroTree, Map<string, CodecId>>();
    const counters = new Map<LoroCounter, CounterSum>();
    const collect = (records: readonly HistoryRecord[], direction: -1 | 1): void => {
      for (const { change } of records) {
        const causalVersion = this.#causalVersionAt(change.dependencies);
        for (const operation of change.operations) {
          const container = this.#containers.get(
            this.#containerKey(operation.container),
          )!;
          const content = operation.content;
          if (content.type === "text-mark" || content.type === "text-mark-end") {
            const text = container as LoroText;
            textStyleContainers.add(text);
            // Anchors take the bulk path, which records no event. Start the
            // text's event baseline before anything moves, or a transition
            // that only toggles a start anchor would diff the text against an
            // empty value and report it as inserted.
            if (recording !== undefined)
              this.#sequenceEventState(recording, text, "text");
            if (recording !== undefined && content.type === "text-mark-end") {
              const style = text._styleAt({
                peer: change.id.peer,
                counter: operation.counter - 1,
              });
              if (style !== undefined) {
                const keys = getOrCreate(textAttributeRuns, text, () => new Map());
                getOrCreate(keys, style.key, () => []).push(
                  ...text._styleMemberRuns(style),
                );
              }
            }
          }
          if (container instanceof LoroMovableList) {
            getOrCreate(movableOps, container, () => []).push(
              movableTransitionOp(change, operation),
            );
          } else if (
            content.type === "text-insert" ||
            content.type === "text-mark" ||
            content.type === "text-mark-end" ||
            content.type === "list-insert"
          ) {
            const sequenceContainer = container as LoroText | LoroList;
            const sequence = sequenceContainer._sequence;
            const insertedRuns = [
              {
                start: { peer: change.id.peer, counter: operation.counter },
                length: operation.length,
              },
            ];
            // Style anchors have no event of their own, so they always take the
            // bulk path; per-element changes would expand a container's bulk
            // removals into single elements.
            const anchor =
              content.type === "text-mark" || content.type === "text-mark-end";
            if (
              direction === -1 ||
              ((recording === undefined || anchor) &&
                sequence.canShowIdRunsAt(insertedRuns, target))
            ) {
              const targetRuns =
                direction === -1 ? bulkSequenceRemovals : bulkSequenceRestorations;
              appendAll(
                getOrCreate(targetRuns, sequenceContainer, () => []),
                insertedRuns,
              );
              causalVersion.set(
                change.id.peer,
                Math.max(
                  causalVersion.get(change.id.peer) ?? 0,
                  operation.counter + operation.length,
                ),
              );
              continue;
            }
            const elements = getOrCreate(
              sequences,
              sequenceContainer,
              () => new SequenceElementSet(),
            );
            for (let offset = 0; offset < operation.length; offset += 1) {
              // A container rebuilt from its snapshot state lacks the elements
              // that the snapshot had already deleted.
              const element = sequence.findById({
                peer: change.id.peer,
                counter: operation.counter + offset,
              });
              if (element !== undefined) elements.add(element);
            }
          } else if (content.type === "text-delete" || content.type === "list-delete") {
            const sequenceContainer = container as LoroText | LoroList;
            const deletedRuns = sequenceContainer._sequence.idRunsDeletedBy(
              change.id.peer,
              operation.counter,
              operation.counter + operation.length,
            );
            if (
              direction === 1 ||
              (recording === undefined &&
                sequenceContainer._sequence.canShowIdRunsAt(deletedRuns, target))
            ) {
              const targetRuns =
                direction === 1 ? bulkSequenceRemovals : bulkSequenceRestorations;
              appendAll(
                getOrCreate(targetRuns, sequenceContainer, () => []),
                deletedRuns,
              );
              causalVersion.set(
                change.id.peer,
                Math.max(
                  causalVersion.get(change.id.peer) ?? 0,
                  operation.counter + operation.length,
                ),
              );
              continue;
            }
            const elements = getOrCreate(
              sequences,
              sequenceContainer,
              () => new SequenceElementSet(),
            );
            for (const element of sequenceContainer._sequence.elementsDeletedBy(
              change.id.peer,
              operation.counter,
              operation.counter + operation.length,
            )) {
              elements.add(element);
            }
          } else if (content.type === "map-insert" || content.type === "map-delete") {
            getOrCreate(mapKeys, container as LoroMap, () => new Set()).add(content.key);
          } else if (
            content.type === "tree-create" ||
            content.type === "tree-move" ||
            content.type === "tree-delete"
          ) {
            getOrCreate(treeSubjects, container as LoroTree, () => new Map()).set(
              idKey(content.subject),
              content.subject,
            );
          } else if (content.type === "future") {
            const counter = container as LoroCounter;
            counters.set(
              counter,
              (counters.get(counter) ?? new CounterSum()).add(
                counterDelta(content)!,
                direction,
              ),
            );
          }
          causalVersion.set(
            change.id.peer,
            Math.max(
              causalVersion.get(change.id.peer) ?? 0,
              operation.counter + operation.length,
            ),
          );
        }
      }
    };
    collect(retreat, -1);
    collect(forward, 1);

    if (recording !== undefined) {
      for (const [container, runs] of [...bulkSequenceRemovals]) {
        if (!sequences.has(container)) continue;
        const elements = getOrCreate(
          sequences,
          container,
          () => new SequenceElementSet(),
        );
        for (const run of runs) {
          for (let offset = 0; offset < run.length; offset += 1) {
            const element = container._sequence.findById({
              peer: run.start.peer,
              counter: run.start.counter + offset,
            });
            if (element !== undefined) elements.add(element as never);
          }
        }
        bulkSequenceRemovals.delete(container);
      }
    }

    const includes = (id: CodecId): boolean => id.counter < (target.get(id.peer) ?? 0);
    const targetDeleted = (
      container: LoroText | LoroList,
      element: SequenceElement,
    ): boolean =>
      !includes(element.id) || container._sequence.someDeletion(element, includes);
    const styleVersion =
      target.compare(this.#historyVersion()) === 0 ? undefined : versionMap(target);
    for (const [text, keys] of textAttributeRuns) {
      const state = this.#sequenceEventState(recording!, text, "text");
      const removedRuns = [
        ...(bulkSequenceRemovals.get(text) ?? []),
        ...[...(sequences.get(text) ?? [])]
          .filter((element) => !element.deleted && targetDeleted(text, element))
          .map((element) => ({ start: element.id, length: 1 })),
      ];
      for (const [key, runs] of keys) {
        for (const transition of text._styleIndex.transitions(
          runs,
          key,
          text._styleVersion,
          styleVersion,
        )) {
          const afterPresent =
            transition.after !== undefined && transition.after.value !== null;
          const afterValue = afterPresent ? transition.after!.value : undefined;
          const retainedRuns = subtractSequenceIdRuns([transition.run], removedRuns);
          for (const range of text._sequence.visibleMetricRangesForIdRuns(
            retainedRuns,
            "utf16",
          )) {
            state.diff.formatText(
              range.start,
              range.end - range.start,
              key,
              afterPresent ? (runtimeValueToJson(afterValue!) as Value) : null,
            );
          }
        }
      }
    }
    for (const text of textStyleContainers) text._setStyleVersion(styleVersion);

    for (const [container, runs] of bulkSequenceRestorations) {
      container._sequence.setIdRunsVisible(runs);
    }

    for (const [container, elements] of sequences) {
      const elementList = [...elements];
      for (const element of elementList) {
        container._sequence.materializeElement(element as never);
      }
      const state =
        recording === undefined
          ? undefined
          : this.#sequenceEventState(
              recording,
              container,
              container instanceof LoroText ? "text" : "list",
            );
      const removals = elementList
        .filter((element) => !element.deleted && targetDeleted(container, element))
        .map((element) => ({
          element,
          position:
            container instanceof LoroText
              ? container._sequence.visibleMetricOffsetOf(
                  element as TextElement,
                  "utf16",
                )!
              : container._sequence.visibleIndexOf(element)!,
        }))
        .sort((left, right) => right.position - left.position);
      for (const { element, position } of removals) {
        const length =
          container instanceof LoroText ? (element.value as string).length : 1;
        // Style anchors have no width and no event of their own.
        if (length > 0) state?.diff.delete(position, length);
        container._sequence.setDeleted(element as never, true);
      }

      const insertions = [...elements]
        .filter((element) => element.deleted && !targetDeleted(container, element))
        .sort(
          (left, right) =>
            container._sequence.physicalIndexOf(left as never)! -
            container._sequence.physicalIndexOf(right as never)!,
        );
      for (const element of insertions) {
        container._sequence.setDeleted(element as never, false);
        if (state === undefined) continue;
        if (container instanceof LoroText) {
          const textElement = element as TextElement;
          if (textElement.anchor !== undefined) continue;
          const position = container._sequence.visibleMetricOffsetOf(
            textElement,
            "utf16",
          )!;
          state.diff.insertText(
            position,
            textElement.value,
            textElementAttributes(container, textElement),
          );
        } else {
          const position = container._sequence.visibleIndexOf(element)!;
          state.diff.insertList(position, [cloneRuntimeValue(element.value)]);
        }
      }
    }

    for (const [container, runs] of bulkSequenceRemovals) {
      if (recording !== undefined) {
        const state = this.#sequenceEventState(
          recording,
          container,
          container instanceof LoroText ? "text" : "list",
        );
        for (const range of container._sequence
          .visibleMetricRangesForIdRuns(runs, "utf16")
          .reverse()) {
          state.diff.delete(range.start, range.end - range.start);
        }
      }
      container._sequence.setIdRunsDeleted(runs);
    }

    for (const [list, ops] of movableOps) {
      list._state.transition(
        ops,
        includes,
        recording === undefined ? undefined : this.#movableEvents(recording, list),
      );
    }

    for (const [map, keys] of mapKeys) {
      const history = this.#mapOperationHistory.get(map.id);
      for (const key of keys) {
        if (recording !== undefined) this.#recordMapEventOriginal(recording, map, key);
        const indexed = latestIncludedOperation(history?.get(key), target);
        if (indexed === undefined) {
          // The winner at `target` may be a root-time op trimmed from a shallow
          // history; the shallow root state still records its value and writer.
          map._replaceRecord(key, this.#shallowRootMapRecord(map, key));
          continue;
        }
        const content = indexed.operation.content;
        if (content.type === "map-delete") {
          map._replaceRecord(key, {
            value: undefined,
            rawValue: undefined,
            deleted: true,
            writer: indexed.writer,
          });
        } else if (content.type === "map-insert") {
          const operationId = {
            peer: indexed.record.change.id.peer,
            counter: indexed.operation.counter,
          };
          const rawValue = this.#decodeRuntimeValue(
            content.value,
            indexed.record.keys,
            operationId,
            map,
          );
          map._replaceRecord(key, {
            value: this.#materializeMapValue(map, key, rawValue),
            rawValue,
            deleted: false,
            writer: indexed.writer,
          });
        }
      }
    }

    for (const [tree, subjects] of treeSubjects) {
      const moves = tree._moves;
      if (moves === undefined) throw new Error("tree move history was not prepared");
      const changed = new Set<string>([...subjects.values()].map(formatTreeId));
      for (const key of moves.transition(target)) changed.add(key);
      this.#installTreeMoves(tree, changed, recording);
    }

    for (const [counter, adjustment] of counters) {
      if (recording !== undefined) this.#recordCounterEventOriginal(recording, counter);
      counter._sum = counter._sum.merge(adjustment);
    }
  }

  /**
   * Resets every container and replays history up to `version`, or the latest
   * version. Every container that loro.js cannot replay is then rebuilt from
   * its snapshot state (#rebuildFromSnapshotState), unless
   * `replaySnapshotStates` asks for the plain replay (a shallow root state).
   */
  #rebuildFromHistory(version?: VersionVector, replaySnapshotStates = false): void {
    if (this.#importUndo !== undefined) this.#importTouchedState = true;
    const target = version ?? this.#historyVersion();
    this.#discardDeferredSnapshotState();
    for (const container of this.#containers.values()) container._reset();
    if (this.#shallowRootStore !== undefined) {
      this.#hydrateState(this.#shallowRootStore, undefined, true);
      this.#assertVersionNotBeforeShallowRoot(target);
      this.#applyRecords(this.#recordsInVersionRange(this.#shallowRootVersion, target));
    } else {
      this.#applyRecords(
        version === undefined ? this.#sortedHistory() : this.#recordsAtVersion(version),
      );
    }
    for (const [key, entry] of this.#snapshotSequences) {
      if (entry.kind === "hydrated") {
        this.#journalSnapshotSequence(key);
        this.#snapshotSequences.delete(key);
      } else if (!replaySnapshotStates) this.#rebuildFromSnapshotState(key, target);
    }
  }

  /**
   * Marks a Text, List, or MovableList hydrated from a snapshot for completion.
   * A MovableList snapshot names positions and elements by their Rust IDs
   * (context/loro-js-movable-list.md), so its replay is comparable like the
   * others'. See context/loro-js-performance.md.
   */
  #markSnapshotSequence(container: LoroContainer, version: VersionVector): void {
    if (container instanceof LoroList || container instanceof LoroText) {
      this.#journalSnapshotSequence(container.id);
      this.#snapshotSequences.set(container.id, { kind: "hydrated", version });
    }
  }

  /** Records how to undo a write of `key` in `#snapshotSequences`. */
  #journalSnapshotSequence(key: string): void {
    if (!this.#importUndo) return;
    const sequences = this.#snapshotSequences;
    const entry = sequences.get(key);
    this.#importUndo.push(() => {
      if (entry === undefined) sequences.delete(key);
      else sequences.set(key, entry);
    });
  }

  /** Reconstruct a hydrated tree's effective move history at `current`. */
  #ensureTreeMoves(tree: LoroTree, current: VersionVector): TreeMoves {
    if (tree._moves !== undefined) return tree._moves;
    this._ensureContainerHydrated(tree);
    const seed: Omit<TreeNodeRecord, "data">[] = [];
    const root = this.#shallowRootContainerState(tree.id);
    if (root?.kind === CodecContainerType.Tree) {
      for (const node of root.nodes) {
        const id = { peer: root.peers[Number(node.peerIndex)]!, counter: node.counter };
        seed.push(this.#shallowRootTreeNode(tree, formatTreeId(id))!);
      }
    }
    const moves = new TreeMoves(seed);
    for (const { change } of this.#containerHistoryRecords(tree.id)) {
      for (const operation of change.operations) {
        const content = operation.content;
        if (
          this.#containerKey(operation.container) === tree.id &&
          (content.type === "tree-create" ||
            content.type === "tree-move" ||
            content.type === "tree-delete") &&
          operation.counter >= (this.#shallowRootVersion.get(change.id.peer) ?? 0)
        ) {
          moves.register(
            content,
            { peer: change.id.peer, counter: operation.counter },
            operationWriter(change, operation),
          );
        }
      }
    }
    moves.transition(current);
    tree._moves = moves;
    return moves;
  }

  #prepareTreeMoves(records: readonly HistoryRecord[], current: VersionVector): void {
    const prepared = new Set<LoroTree>();
    for (const { change } of records) {
      for (const operation of change.operations) {
        const content = operation.content;
        if (
          content.type !== "tree-create" &&
          content.type !== "tree-move" &&
          content.type !== "tree-delete"
        )
          continue;
        const tree = this.#getOrCreateContainer(operation.container) as LoroTree;
        if (!prepared.has(tree)) {
          prepared.add(tree);
          // Registrations are derived from history. A failed import must not
          // leave cached entries whose IDs a later valid import can reuse.
          this.#importUndo?.push(() => {
            tree._moves = undefined;
          });
        }
        this.#ensureTreeMoves(tree, current).register(
          content,
          { peer: change.id.peer, counter: operation.counter },
          operationWriter(change, operation),
        );
      }
    }
  }

  #installTreeMoves(
    tree: LoroTree,
    changed: ReadonlySet<string>,
    recording?: EventRecording,
  ): void {
    const originals =
      recording === undefined ? undefined : this.#treeEventOriginals(recording, tree);
    // Capture every old sibling index before writing any new placements.
    for (const key of changed) {
      if (originals !== undefined) {
        this.#recordTreeEventOriginal(originals, tree, key as TreeID);
      }
    }
    for (const key of changed) {
      const next = tree._moves!.nodes.get(key);
      const previous = tree._nodes.get(key);
      if (next === undefined) {
        if (previous !== undefined) tree._removeRecord(previous);
      } else if (previous === undefined) {
        tree._setRecord({
          ...next,
          data: this.#getOrCreateContainer(
            { kind: "normal", ...next.id, containerType: CodecContainerType.Map },
            tree,
          ) as LoroMap,
        });
      } else if (
        !idsEqual(previous.lastMoveId, next.lastMoveId) ||
        previous.deleted !== next.deleted
      ) {
        tree._updateRecord(
          previous,
          next.parent,
          next.position,
          next.writer,
          next.lastMoveId,
        );
        if (next.deleted) tree._deleteRecord(previous, next.writer, next.lastMoveId);
      }
    }
  }

  /**
   * Readies snapshot-hydrated containers for importing `records` on top of
   * the state at `current`. That state has no tombstones and no MovableList
   * candidate history, so a record concurrent with the snapshot version (its
   * causal view can include items the snapshot deleted), or a MovableList move
   * or set of an element the state lacks, first gets its container rebuilt
   * from that container's own history (#completeSnapshotSequence), as a
   * transition does. Other containers are untouched.
   */
  #prepareSnapshotImport(
    records: readonly HistoryRecord[],
    current: VersionVector,
  ): void {
    this.#prepareTreeMoves(records, current);
    if (this.#snapshotSequences.size === 0 && this.#deferredSnapshotState === undefined) {
      return;
    }
    const complete = new Map<string, LoroList | LoroText>();
    for (const { change } of records) {
      let causalVersion: CausalVersion | undefined;
      for (const operation of change.operations) {
        const key = this.#containerKey(operation.container);
        if (complete.has(key)) continue;
        if (
          this.#deferredSnapshotState !== undefined &&
          !this.#containers.has(key) &&
          getLazyStateSnapshotContainer(
            this.#deferredSnapshotState.store,
            operation.container,
          ) === undefined
        ) {
          continue;
        }
        const container = this.#getOrCreateContainer(operation.container);
        const entry = this.#snapshotSequences.get(key);
        if (
          entry?.kind !== "hydrated" ||
          !(container instanceof LoroList || container instanceof LoroText)
        ) {
          continue;
        }
        causalVersion ??= this.#causalVersionAt(change.dependencies);
        const seen = causalVersion;
        const content = operation.content;
        if (
          entry.version
            ._codecEntriesUnsorted()
            .some(({ peer, counter }) => (seen.get(peer) ?? 0) < counter) ||
          (container instanceof LoroMovableList &&
            (content.type === "movable-list-move" ||
              content.type === "movable-list-set") &&
            container._state.element(
              content.elementId.peer,
              content.elementId.lamport,
            ) === undefined)
        ) {
          complete.set(key, container);
        }
      }
    }
    for (const [key, container] of complete) {
      this.#completeSnapshotSequence(container, key, current);
    }
  }

  /**
   * Readies the containers that `records` touch for a transition from
   * `current`. A lazily encoded container that no transition has touched still
   * holds its latest state, which is also its state at `current`, so it is
   * hydrated now. A snapshot-hydrated sequence is rebuilt from its own history
   * when the transition crosses a snapshot operation
   * (#completeSnapshotSequence). Unrelated containers are not touched.
   * Returns the touched containers that loro.js cannot replay: the caller
   * transitions without their operations and moves them separately
   * (#planSnapshotStates).
   */
  #prepareSnapshotTransition(
    records: readonly HistoryRecord[],
    current: VersionVector,
  ): Set<string> {
    this.#prepareTreeMoves(records, current);
    const rebuilds = new Set<string>();
    const lazy = this.#deferredSnapshotState;
    if (lazy === undefined && this.#snapshotSequences.size === 0) return rebuilds;
    // The first counter per peer of the operations on each touched container.
    const touched = new Map<
      string,
      { readonly id: CodecContainerId; readonly firstCounters: Map<bigint, number> }
    >();
    for (const { change } of records) {
      for (const operation of change.operations) {
        const key = this.#containerKey(operation.container);
        const container = getOrCreate(touched, key, () => ({
          id: operation.container,
          firstCounters: new Map(),
        }));
        const first = container.firstCounters.get(change.id.peer);
        if (first === undefined || operation.counter < first) {
          container.firstCounters.set(change.id.peer, operation.counter);
        }
      }
    }
    for (const [key, { id, firstCounters }] of touched) {
      if (lazy !== undefined) {
        if (
          this.#containers.has(key) ||
          getLazyStateSnapshotContainer(lazy.store, id) !== undefined
        ) {
          this.#getOrCreateContainer(id);
        }
        this.#markDeferredDirty(key);
      }
      const entry = this.#snapshotSequences.get(key);
      if (entry === undefined) continue;
      const container = this.#containers.get(key) as LoroList | LoroText;
      if (entry.kind === "hydrated") {
        // Operations applied after hydration are indexed like any others; only
        // crossing a snapshot operation needs its history.
        const { version } = entry;
        // A MovableList's state has no candidate history for any element it
        // hydrated, so even later operations need it rebuilt.
        if (
          (!(container instanceof LoroMovableList) &&
            [...firstCounters].every(
              ([peer, counter]) => counter >= (version.get(peer) ?? 0),
            )) ||
          !this.#completeSnapshotSequence(container, key, current)
        ) {
          continue;
        }
      }
      rebuilds.add(key);
    }
    return rebuilds;
  }

  /**
   * Rebuilds a snapshot-hydrated sequence container from its own operations up
   * to `version`, starting from its shallow root state in a shallow document,
   * and returns whether the replay differed from the snapshot state. With the
   * style anchors in the sequence (loro-dev/loro#1137), loro.js replays Rust
   * and loro.js histories, styled or not, to their snapshot state; a replay
   * differs only when the snapshot state disagrees with its own history, as in
   * a snapshot written by loro.js 0.2. Such a container keeps its snapshot
   * state and becomes `unreplayable` (see #rebuildFromSnapshotState and
   * context/loro-js-performance.md).
   */
  #completeSnapshotSequence(
    container: LoroList | LoroText,
    key: string,
    version: VersionVector,
  ): boolean {
    const snapshotMovable =
      container instanceof LoroMovableList ? container._state : undefined;
    const snapshotRuns = snapshotMovable === undefined ? sequenceIdRuns(container) : [];
    const snapshot = container._swapState();
    let same: boolean;
    // Any throw reinstalls the snapshot state and leaves the entry hydrated.
    try {
      const root =
        this.#shallowRootStore === undefined
          ? undefined
          : this.#shallowRootEntryIndex().get(key);
      if (root !== undefined) {
        this.#hydrateContainerState(container, root.wrapper.state, true);
      }
      for (const record of this.#containerHistoryRecords(key)) {
        const sliced = sliceRecordToVersionRange(
          record,
          this.#shallowRootVersion,
          version,
        );
        if (sliced !== undefined) {
          this.#applyChange(sliced.change, sliced.keys, undefined, { key, container });
        }
      }
      same =
        snapshotMovable === undefined
          ? sameIdRuns(snapshotRuns, sequenceIdRuns(container))
          : sameMovableListStates(snapshotMovable, (container as LoroMovableList)._state);
      if (same && snapshotMovable === undefined) {
        // Values need a full read; compare them only when the ids already agree.
        const replayedValues = sequenceValues(container);
        const replayed = container._swapState(snapshot);
        const snapshotValues = sequenceValues(container);
        container._swapState(replayed);
        same = sameSequenceValues(snapshotValues, replayedValues);
      }
      if (!same) container._swapState(snapshot);
    } catch (error) {
      container._swapState(snapshot);
      throw error;
    }
    this.#journalSnapshotSequence(key);
    if (same) {
      this.#snapshotSequences.delete(key);
      return false;
    }
    this.#snapshotSequences.set(key, {
      kind: "unreplayable",
      state: this.#containerState(container),
      version: version.clone(),
      applied: version.clone(),
    });
    return true;
  }

  /**
   * Rebuilds an unreplayable container at `version` from its snapshot state,
   * never from a replay. The operations of that state that `version` excludes
   * are undone where the state still has their elements: inserted elements are
   * hidden and styles are filtered by version; the state has no history to
   * restore what it deleted. Operations after it that `version` includes are
   * then applied. So the latest state is always the snapshot state plus the
   * later operations, while older versions are approximate.
   */
  #rebuildFromSnapshotState(key: string, version: VersionVector): void {
    const entry = this.#snapshotSequences.get(key);
    const container = this.#containers.get(key);
    if (
      entry?.kind !== "unreplayable" ||
      !(container instanceof LoroList || container instanceof LoroText)
    ) {
      return;
    }
    container._reset();
    this.#hydrateContainerState(container, entry.state);
    const records = this.#containerHistoryRecords(key);
    for (const { change } of records) {
      const peer = change.id.peer;
      const snapshotEnd = entry.version.get(peer) ?? 0;
      const versionEnd = version.get(peer) ?? 0;
      if (versionEnd >= snapshotEnd) continue;
      for (const operation of change.operations) {
        const content = operation.content;
        if (
          (content.type !== "text-insert" &&
            content.type !== "list-insert" &&
            content.type !== "movable-list-insert") ||
          this.#containerKey(operation.container) !== key
        ) {
          continue;
        }
        const end = Math.min(operation.counter + operation.length, snapshotEnd);
        const sequence =
          container instanceof LoroMovableList
            ? container._state.positions
            : container._sequence;
        for (
          let counter = Math.max(operation.counter, versionEnd);
          counter < end;
          counter++
        ) {
          const element = sequence.findById({ peer, counter });
          if (element !== undefined && !element.deleted) {
            sequence.setDeleted(element as never, true);
          }
        }
      }
    }
    for (const record of records) {
      const sliced = sliceRecordToVersionRange(record, entry.version, version);
      if (sliced !== undefined) {
        this.#applyChange(sliced.change, sliced.keys, undefined, { key, container });
      }
    }
    if (container instanceof LoroText) {
      container._setStyleVersion(
        version.compare(this.#historyVersion()) === 0 ? undefined : versionMap(version),
      );
    }
    const applied = entry.version.clone();
    for (const { peer, counter } of version._codecEntriesUnsorted()) {
      if (counter > (applied.get(peer) ?? 0)) applied.set(peer, counter);
    }
    this.#journalSnapshotSequence(key);
    this.#snapshotSequences.set(key, { ...entry, applied });
    this.#markDeferredDirty(key);
  }

  /**
   * Plans how #applySnapshotStates moves the unreplayable containers in `keys`
   * across a transition, given its full records. When the installed state has
   * every forward operation (`applied`), a Text is toggled by id, as a
   * transition of state without history is. Otherwise the container is
   * rebuilt from its snapshot state. With `record`, a toggled container without
   * style operations reports its events through the transition's recording;
   * style ranges come from positions that loro.js cannot map, so the others
   * need whole-container event values.
   */
  #planSnapshotStates(
    retreat: readonly HistoryRecord[],
    forward: readonly HistoryRecord[],
    keys: ReadonlySet<string>,
    record: boolean,
  ): SnapshotStatePlan {
    const plan: SnapshotStatePlan = {
      recorded: new Set(),
      toggled: new Set(),
      rebuilt: new Set(),
    };
    if (keys.size === 0) return plan;
    const styled = new Set<string>();
    const unapplied = new Set<string>();
    for (const [records, isForward] of [
      [retreat, false],
      [forward, true],
    ] as const) {
      for (const { change } of records) {
        for (const operation of change.operations) {
          const key = this.#containerKey(operation.container);
          if (!keys.has(key)) continue;
          if (operation.content.type === "text-mark") styled.add(key);
          const entry = this.#snapshotSequences.get(key);
          if (
            isForward &&
            entry?.kind === "unreplayable" &&
            operation.counter + operation.length >
              (entry.applied.get(change.id.peer) ?? 0)
          ) {
            unapplied.add(key);
          }
        }
      }
    }
    for (const key of keys) {
      if (unapplied.has(key) || !(this.#containers.get(key) instanceof LoroText)) {
        plan.rebuilt.add(key);
      } else if (record && !styled.has(key)) {
        plan.recorded.add(key);
      } else {
        plan.toggled.add(key);
      }
    }
    return plan;
  }

  /** Moves unreplayable containers to `target` as `plan` says. */
  #applySnapshotStates(
    plan: SnapshotStatePlan,
    retreat: readonly HistoryRecord[],
    forward: readonly HistoryRecord[],
    target: VersionVector,
    recording?: EventRecording,
  ): void {
    for (const key of plan.rebuilt) this.#rebuildFromSnapshotState(key, target);
    for (const [group, groupRecording] of [
      [plan.recorded, recording],
      [plan.toggled, undefined],
    ] as const) {
      if (group.size === 0) continue;
      this.#applyVersionTransition(
        this.#filterContainerRecords(retreat, group, true),
        this.#filterContainerRecords(forward, group, true),
        target,
        groupRecording,
      );
    }
  }

  /** #applySnapshotStates for a transition without events. */
  #moveSnapshotStates(
    retreat: readonly HistoryRecord[],
    forward: readonly HistoryRecord[],
    target: VersionVector,
    keys: ReadonlySet<string>,
  ): void {
    this.#applySnapshotStates(
      this.#planSnapshotStates(retreat, forward, keys, false),
      retreat,
      forward,
      target,
    );
  }

  /** Whole-container event values of the planned containers without recording. */
  #snapshotStateValues(plan: SnapshotStatePlan): Map<string, unknown> {
    const values = new Map<string, unknown>();
    for (const key of [...plan.toggled, ...plan.rebuilt]) {
      const container = this.#containers.get(key);
      if (container !== undefined) values.set(key, containerEventValue(container));
    }
    return values;
  }

  /** `records` filtered to operations inside (or outside) `containers`. */
  #filterContainerRecords(
    records: readonly HistoryRecord[],
    containers: ReadonlySet<string>,
    include: boolean,
  ): HistoryRecord[] {
    if (containers.size === 0) return include ? [] : (records as HistoryRecord[]);
    return records.flatMap((record) => {
      const operations = record.change.operations.filter(
        (operation) =>
          containers.has(this.#containerKey(operation.container)) === include,
      );
      if (operations.length === record.change.operations.length) return [record];
      return operations.length === 0
        ? []
        : [{ ...record, change: { ...record.change, operations } }];
    });
  }

  /**
   * Retained history records that touch the container, in replay order. The
   * index is built on first use after each history change.
   */
  #containerHistoryRecords(key: string): readonly HistoryRecord[] {
    const records = this.#sortedHistory();
    let index = this.#containerHistoryIndex;
    if (index === undefined || index.revision !== this.#historyRevision) {
      const byContainer = new Map<string, HistoryRecord[]>();
      for (const record of records) {
        for (const operation of record.change.operations) {
          const containerRecords = getOrCreate(
            byContainer,
            this.#containerKey(operation.container),
            () => [],
          );
          if (containerRecords.at(-1) !== record) containerRecords.push(record);
        }
      }
      index = { revision: this.#historyRevision, records: byContainer };
      this.#containerHistoryIndex = index;
    }
    return index.records.get(key) ?? [];
  }

  #shallowRootEntryIndex(): Map<string, StateSnapshotContainerEntry> {
    return (this.#shallowRootEntries ??= stateStoreEntriesByKey(
      this.#shallowRootStore ?? { kind: "absent" },
    ));
  }

  #setHistoryRecord(key: string, record: HistoryRecord, appended: HistoryRecord): void {
    const previous = this.#history.get(key);
    const history = this.#history;
    const order = this.#historyOrder;
    history.set(key, record);
    if (previous !== undefined) order.delete(previous);
    order.add(record);
    this.#importUndo?.push(() => {
      order.delete(record);
      if (previous === undefined) {
        history.delete(key);
      } else {
        history.set(key, previous);
        order.add(previous);
      }
    });
    this.#historyOperationCount +=
      changeLength(record.change) -
      (previous === undefined ? 0 : changeLength(previous.change));
    this.#sortedHistoryCache = undefined;
    this.#historyRevision += 1;

    const byPeer = this.#historyByPeer;
    const peer = record.change.id.peer;
    let peerRecords = byPeer.get(peer);
    if (peerRecords === undefined) {
      peerRecords = [];
      byPeer.set(peer, peerRecords);
      this.#importUndo?.push(() => byPeer.delete(peer));
    }
    if (previous !== undefined) {
      const previousIndex = lowerBoundHistory(peerRecords, previous.change.id.counter);
      if (peerRecords[previousIndex] === previous) {
        peerRecords.splice(previousIndex, 1);
        const records = peerRecords;
        this.#importUndo?.push(() => records.splice(previousIndex, 0, previous));
      }
    }
    const index = lowerBoundHistory(peerRecords, record.change.id.counter);
    peerRecords.splice(index, 0, record);
    const records = peerRecords;
    this.#importUndo?.push(() => records.splice(index, 1));
    this.#journalHistoryEnd(peer);
    const last = peerRecords.at(-1);
    if (last === undefined) {
      this.#historyEndByPeer.delete(peer);
    } else {
      this.#historyEndByPeer.set(
        peer,
        last.change.id.counter + changeLength(last.change),
      );
    }

    this.#updateHistoryFrontiers(
      appended,
      record.change.id.peer,
      record.change.id.counter + changeLength(record.change),
      previous === undefined
        ? undefined
        : previous.change.id.counter + changeLength(previous.change),
    );
    this.#dependencyVersion(record.change);
    this.#indexHistoryOperations(appended);
  }

  /** Records how to undo `appendHistoryRecord`'s in-place growth of `record`. */
  #journalMergedRecord(record: HistoryRecord, length: number): void {
    if (!this.#importUndo) return;
    const keys = record.keys;
    const keyCount = keys.length;
    const keyIndices = record.keyIndices;
    const operations = record.change.operations as DecodedOperation[];
    const operationCount = operations.length;
    this.#importUndo.push(() => {
      if (keyIndices === undefined) {
        record.keys = keys;
        delete record.keyIndices;
      } else {
        const grown = record.keys as string[];
        for (const key of grown.slice(keyCount)) {
          if (keyIndices.get(key)! >= keyCount) keyIndices.delete(key);
        }
        grown.length = keyCount;
      }
      operations.length = operationCount;
      changeLengthCache.set(record.change, length);
    });
  }

  #appendMergedHistoryRecord(
    record: HistoryRecord,
    appended: HistoryRecord,
    previousLength: number,
  ): void {
    const appendedLength = changeLength(appended.change);
    this.#historyOperationCount += appendedLength;
    this.#historyRevision += 1;
    const peer = record.change.id.peer;
    const previousEnd = record.change.id.counter + previousLength;
    const end = previousEnd + appendedLength;
    this.#journalHistoryEnd(peer);
    this.#historyEndByPeer.set(peer, end);
    this.#updateHistoryFrontiers(appended, peer, end, previousEnd);
    this.#indexHistoryOperations(appended);
  }

  #updateHistoryFrontiers(
    appended: HistoryRecord,
    peer: bigint,
    end: number,
    previousEnd?: number,
  ): void {
    if (previousEnd !== undefined) {
      this.#historyFrontiers.delete(idKey({ peer, counter: previousEnd - 1 }));
    }
    for (const dependency of appended.change.dependencies) {
      this.#historyFrontiers.delete(idKey(dependency));
    }
    const lastId = { peer, counter: end - 1 };
    this.#historyFrontiers.set(idKey(lastId), lastId);
  }

  #journalHistoryEnd(peer: bigint): void {
    if (!this.#importUndo) return;
    const ends = this.#historyEndByPeer;
    const end = ends.get(peer);
    this.#importUndo.push(() => {
      if (end === undefined) ends.delete(peer);
      else ends.set(peer, end);
    });
  }

  #indexHistoryOperations(record: HistoryRecord): void {
    const undo = this.#importUndo;
    const parentEdges = this.#parentEdges;
    collectCreatedChildren(record, (parent, child) => {
      if (parent.kind === "root" && !isMergeableContainerId(parent)) return;
      const childKey = this.#containerKey(child);
      if (undo) {
        const had = parentEdges.has(childKey);
        const previous = parentEdges.get(childKey);
        undo.push(() => {
          if (had) parentEdges.set(childKey, previous!);
          else parentEdges.delete(childKey);
        });
      }
      parentEdges.set(childKey, parent);
    });
    for (const operation of record.change.operations) {
      const containerKey = this.#containerKey(operation.container);
      if (undo && !this.#containersWithOperations.has(containerKey)) {
        const withOperations = this.#containersWithOperations;
        undo.push(() => withOperations.delete(containerKey));
      }
      this.#containersWithOperations.add(containerKey);
      const content = operation.content;
      const indexed = {
        record,
        operation,
        writer: operationWriter(record.change, operation),
      };
      let bySubject: Map<string, IndexedSubjectHistory> | undefined;
      let subject: string | undefined;
      if (content.type === "map-insert" || content.type === "map-delete") {
        const container = this.#containerKey(operation.container);
        const histories = this.#mapOperationHistory;
        bySubject = histories.get(container);
        if (bySubject === undefined) {
          bySubject = new Map();
          histories.set(container, bySubject);
          undo?.push(() => histories.delete(container));
        }
        subject = content.key;
      }
      if (bySubject === undefined || subject === undefined) continue;
      let history = bySubject.get(subject);
      if (history === undefined) {
        history = {
          byWriter: new OrderedIndex((left, right) =>
            compareWriters(left.writer, right.writer),
          ),
          byPeer: new Map(),
        };
        bySubject.set(subject, history);
        const subjects = bySubject;
        const key = subject;
        undo?.push(() => subjects.delete(key));
      }
      const subjectHistory = history;
      subjectHistory.byWriter.add(indexed);
      undo?.push(() => subjectHistory.byWriter.delete(indexed));
      const peer = record.change.id.peer;
      let peerOperations = subjectHistory.byPeer.get(peer);
      if (peerOperations === undefined) {
        peerOperations = [];
        subjectHistory.byPeer.set(peer, peerOperations);
        undo?.push(() => subjectHistory.byPeer.delete(peer));
      }
      const peerIndex = lowerBound(
        peerOperations.length,
        (i) => peerOperations[i]!.operation.counter < operation.counter,
      );
      peerOperations.splice(peerIndex, 0, indexed);
      const operations = peerOperations;
      undo?.push(() => operations.splice(peerIndex, 1));
    }
  }

  #validateDeferredFrontierBlocks(
    entries: readonly SstableEntry[],
    endVersion: VersionVector,
    frontiers: readonly CodecId[],
  ): Map<SstableEntry, readonly HistoryRecord[]> {
    const changeEntriesByPeer = new Map<
      bigint,
      { readonly entry: SstableEntry; readonly start: CodecId }[]
    >();
    for (const entry of entries) {
      if (entry.key.length !== 12) continue;
      const start = decodeChangeBlockKey(entry.key);
      getOrCreate(changeEntriesByPeer, start.peer, () => []).push({ entry, start });
    }
    for (const peerEntries of changeEntriesByPeer.values()) {
      peerEntries.sort((left, right) => left.start.counter - right.start.counter);
    }
    const validated = new Map<SstableEntry, readonly HistoryRecord[]>();
    const seenPeers = new Set<bigint>();
    for (const frontier of frontiers) {
      const peerEnd = endVersion.get(frontier.peer) ?? 0;
      if (frontier.counter >= peerEnd) {
        throw new Error("snapshot frontier exceeds its end version");
      }
      if (seenPeers.has(frontier.peer)) {
        throw new Error("snapshot contains multiple frontiers for one peer");
      }
      seenPeers.add(frontier.peer);

      const peerEntries = changeEntriesByPeer.get(frontier.peer) ?? [];
      const low = lowerBound(
        peerEntries.length,
        (i) => peerEntries[i]!.start.counter <= frontier.counter,
      );
      const candidate = peerEntries[low - 1];
      if (candidate === undefined) {
        throw new Error("snapshot frontier change block is missing");
      }
      let block = validated.get(candidate.entry);
      if (block === undefined) {
        block = readValidatedChangeBlock(candidate.entry, candidate.start, true);
        validated.set(candidate.entry, block);
      }
      if (
        !block.some(
          ({ change }) =>
            change.id.peer === frontier.peer &&
            change.id.counter <= frontier.counter &&
            frontier.counter < change.id.counter + changeLength(change),
        )
      ) {
        throw new Error("snapshot frontier is not covered by its change block");
      }
    }
    return validated;
  }

  #deferredRecordContaining(id: CodecId): HistoryRecord | undefined {
    const deferred = this.#deferredSnapshotHistory;
    if (
      deferred === undefined ||
      id.counter < 0 ||
      id.counter >= (deferred.endVersion.get(id.peer) ?? 0)
    ) {
      return undefined;
    }
    let candidate: SstableEntry | undefined;
    let candidateStart = -1;
    for (const entry of deferred.entries) {
      if (entry.key.length !== 12) continue;
      const start = decodeChangeBlockKey(entry.key);
      if (
        start.peer === id.peer &&
        start.counter <= id.counter &&
        start.counter > candidateStart
      ) {
        candidate = entry;
        candidateStart = start.counter;
      }
    }
    if (candidate === undefined) return undefined;
    let records = deferred.validatedBlocks.get(candidate);
    if (records === undefined) {
      records = readValidatedChangeBlock(candidate);
      deferred.validatedBlocks.set(candidate, records);
    }
    return records.find(
      ({ change }) =>
        change.id.peer === id.peer &&
        change.id.counter <= id.counter &&
        id.counter < change.id.counter + changeLength(change),
    );
  }

  #materializeDeferredHistory(): void {
    const deferred = this.#deferredSnapshotHistory;
    if (deferred === undefined) return;
    const overlay = this.#historyOrder.values().map(cloneHistoryRecord);

    const records: HistoryRecord[] = [];
    for (const entry of deferred.entries) {
      if (entry.key.length !== 12) continue;
      const decoded =
        deferred.validatedBlocks.get(entry) ?? decodeHistoryRecordBlock(entry.value);
      assertChangeBlockKey(decoded, decodeChangeBlockKey(entry.key));
      for (const record of decoded) {
        records.push(cloneHistoryRecord(record));
      }
    }

    // Validate and build every history index on an isolated document. A malformed
    // deferred block must not leave this document with half-installed history.
    const staged = new LoroDoc();
    staged.#shallowStartVersion = this.#shallowStartVersion.clone();
    const integration = staged.#integrateHistory(records);
    if (integration.pending.length > 0) {
      throw new Error("snapshot history contains changes with missing dependencies");
    }
    if (staged.#historyVersion().compare(deferred.endVersion) !== 0) {
      throw new Error("snapshot version does not match its history");
    }
    if (
      !codecFrontierSetsEqual([...staged.#historyFrontiers.values()], deferred.frontiers)
    ) {
      throw new Error("snapshot frontiers do not match its history");
    }
    if (staged.#historyOperationCount !== deferred.operationCount) {
      throw new Error("snapshot operation count does not match its history");
    }

    const overlayIntegration = staged.#integrateHistory(overlay, undefined);
    if (overlayIntegration.pending.length > 0) {
      throw new Error("snapshot overlay contains changes with missing dependencies");
    }

    // State was already hydrated from the latest-state SSTable. Installing these
    // structures restores only history/DAG indexes; applying records would
    // duplicate counters and sequence content.
    this.#history = staged.#history;
    this.#historyOrder = staged.#historyOrder;
    this.#historyByPeer = staged.#historyByPeer;
    this.#historyEndByPeer = staged.#historyEndByPeer;
    this.#historyOperationCount = staged.#historyOperationCount;
    this.#sortedHistoryCache = staged.#sortedHistoryCache;
    this.#historyFrontiers = staged.#historyFrontiers;
    this.#dependencyVersionCache = staged.#dependencyVersionCache;
    this.#mapOperationHistory = staged.#mapOperationHistory;
    this.#containersWithOperations = staged.#containersWithOperations;
    this.#parentEdges = staged.#parentEdges;
    this.#containerKeys = staged.#containerKeys;
    // Pending changes stay pending: their dependencies were already checked
    // against the deferred version (`#historyContainsId`).
    this.#deferredSnapshotHistory = undefined;
    this.#historyRevision += 1;
  }

  #sortedHistory(): HistoryRecord[] {
    this.#materializeDeferredHistory();
    return (this.#sortedHistoryCache ??= this.#historyOrder.values());
  }

  #recordsAtVersion(version: VersionVector): HistoryRecord[] {
    return this.#recordsInVersionRange(new VersionVector(), version);
  }

  #recordsInVersionRange(from: VersionVector, to: VersionVector): HistoryRecord[] {
    this.#materializeDeferredHistory();
    const selected: HistoryRecord[] = [];
    for (const { peer, counter: toCounter } of to._codecEntriesUnsorted()) {
      const fromCounter = from.get(peer) ?? 0;
      if (fromCounter >= toCounter) continue;
      pushPeerRecordsInRange(
        selected,
        this.#historyByPeer.get(peer) ?? [],
        fromCounter,
        toCounter,
      );
    }
    return sortRecordsCausalDag(selected);
  }

  #recordsInSpans(
    spans: readonly { readonly id: OpId; readonly len: number }[],
  ): HistoryRecord[] {
    this.#materializeDeferredHistory();
    const spansByPeer = new Map<bigint, { start: number; end: number }[]>();
    for (const { id, len } of spans) {
      if (!Number.isSafeInteger(len) || len < 0) {
        throw new RangeError(`update span length is out of range: ${len}`);
      }
      const parsed = parseOpId(id);
      if (len === 0) continue;
      getOrCreate(spansByPeer, parsed.peer, () => []).push({
        start: parsed.counter,
        end: parsed.counter + len,
      });
    }

    const selected: HistoryRecord[] = [];
    for (const [peer, ranges] of spansByPeer) {
      ranges.sort((left, right) => left.start - right.start);
      const merged: { start: number; end: number }[] = [];
      for (const range of ranges) {
        const previous = merged[merged.length - 1];
        if (previous !== undefined && range.start <= previous.end) {
          previous.end = Math.max(previous.end, range.end);
        } else {
          merged.push({ ...range });
        }
      }
      const records = this.#historyByPeer.get(peer) ?? [];
      for (const range of merged) {
        pushPeerRecordsInRange(selected, records, range.start, range.end);
      }

      const preCommit = this.#preCommitRecord;
      if (preCommit?.change.id.peer === peer) {
        for (const range of merged) {
          pushSlicedRecord(selected, preCommit, range.start, range.end);
        }
      }
    }
    return selected.sort(compareHistoryRecords);
  }

  #assertVersionNotBeforeShallowRoot(version: VersionVector): void {
    if (!versionIncludes(version, this.#shallowRootVersion)) {
      throw new RangeError(
        "You cannot switch a document to a version before the shallow history's start version.",
      );
    }
  }

  #isDeferredBaseFrontiers(frontiers: readonly CodecId[]): boolean {
    return (
      this.#deferredSnapshotHistory !== undefined &&
      codecFrontierSetsEqual(frontiers, this.#deferredSnapshotHistory.frontiers)
    );
  }

  #mergeCausalFrontiers(
    version: Map<bigint, number>,
    ids: readonly CodecId[],
    excludeChange?: DecodedChange,
  ): void {
    for (const id of ids) {
      const record = this.#recordContaining(id);
      if (record !== undefined && record.change !== excludeChange) {
        for (const [peer, counter] of this.#dependencyVersion(record.change)) {
          version.set(peer, Math.max(version.get(peer) ?? 0, counter));
        }
      }
      version.set(id.peer, Math.max(version.get(id.peer) ?? 0, id.counter + 1));
    }
  }

  #causalVersionAt(frontiers: readonly CodecId[]): Map<bigint, number> {
    if (
      this.#deferredSnapshotHistory !== undefined &&
      codecFrontierSetsEqual(frontiers, [...this.#historyFrontiers.values()])
    ) {
      return versionMap(this.#historyVersion());
    }
    const version = versionMap(
      this.#isDeferredBaseFrontiers(frontiers)
        ? this.#deferredSnapshotHistory!.endVersion
        : this.#shallowStartVersion,
    );
    this.#mergeCausalFrontiers(version, frontiers);
    return version;
  }

  #dependencyVersion(change: DecodedChange): ReadonlyMap<bigint, number> {
    const cached = this.#dependencyVersionCache.get(change);
    if (cached !== undefined) return cached;
    const deferredBase = this.#isDeferredBaseFrontiers(change.dependencies);
    const version = versionMap(
      deferredBase
        ? this.#deferredSnapshotHistory!.endVersion
        : this.#shallowStartVersion,
    );
    if (!deferredBase) {
      this.#mergeCausalFrontiers(version, change.dependencies, change);
    }
    this.#dependencyVersionCache.set(change, version);
    return version;
  }

  #frontiersForVersion(version: VersionVector): CodecId[] {
    const candidates = new Map<string, CodecId>();
    const candidateByPeer = new Map<bigint, CodecId>();
    const known = this.#historyVersion();
    for (const { peer, counter } of version._codecEntriesUnsorted()) {
      const end = Math.min(counter, known.get(peer) ?? 0);
      if (end === 0) continue;
      const last = { peer, counter: end - 1 };
      if (this.#recordContaining(last) !== undefined) {
        candidates.set(idKey(last), last);
        candidateByPeer.set(peer, last);
      }
    }
    for (const frontier of [...candidates.values()]) {
      const causalVersion = this.#causalVersionAt([frontier]);
      for (const [peer, counter] of causalVersion) {
        const candidate = candidateByPeer.get(peer);
        if (
          candidate !== undefined &&
          !idsEqual(candidate, frontier) &&
          candidate.counter < counter
        ) {
          candidates.delete(idKey(candidate));
        }
      }
    }
    return [...candidates.values()].sort(compareIds);
  }

  #frontiersCodec(): CodecId[] {
    const candidates = new Map<string, CodecId>();
    if (this.#checkoutVersion !== undefined) {
      for (const frontier of this.#frontiersForVersion(this.#checkoutVersion)) {
        candidates.set(idKey(frontier), frontier);
      }
    } else {
      for (const [key, frontier] of this.#historyFrontiers) {
        candidates.set(key, frontier);
      }
    }
    if (this.#pending !== undefined && this.#pending.operations.length > 0) {
      for (const dependency of this.#pending.dependencies)
        candidates.delete(idKey(dependency));
      const last = {
        peer: this.#peer,
        counter: this.#pending.id.counter + this.#pending.operationLength - 1,
      };
      candidates.set(idKey(last), last);
    }
    return [...candidates.values()].sort(compareIds);
  }

  #lamportAt(id: CodecId): number {
    const record = this.#recordContaining(id);
    return record === undefined
      ? 0
      : record.change.lamport + (id.counter - record.change.id.counter);
  }

  #encodeUpdates(records: readonly HistoryRecord[]): Uint8Array {
    return encodeDocument(
      EncodeMode.FastUpdates,
      encodeFastUpdatesBody(records.map(encodeRecordBlock)),
    );
  }

  #encodeDeferredUpdates(): Uint8Array {
    const deferred = this.#deferredSnapshotHistory;
    if (deferred === undefined) return this.#encodeUpdates(this.#sortedHistory());
    const blocks = deferred.entries
      .filter((entry) => entry.key.length === 12)
      .map((entry) => entry.value);
    for (const record of this.#historyOrder.values()) {
      blocks.push(encodeRecordBlock(record));
    }
    return encodeDocument(EncodeMode.FastUpdates, encodeFastUpdatesBody(blocks));
  }

  #encodeSnapshot(): Uint8Array {
    if (this.isShallow()) {
      return this.#encodeShallowSnapshot(this.shallowSinceFrontiers());
    }
    // A snapshot always carries the latest state, as in Rust. A detached
    // document's state (lazy or not) may be at an older version or may miss
    // updates imported while detached.
    const latestVersion = this.#historyVersion();
    const detachedState = this.version().compare(latestVersion) !== 0;
    const historyEntries: SstableEntry[] =
      !detachedState &&
      this.#deferredSnapshotHistory !== undefined &&
      this.#deferredSnapshotState !== undefined
        ? [
            ...this.#deferredSnapshotHistory.entries
              .filter(
                (entry) =>
                  !bytesEqual(entry.key, VERSION_KEY) &&
                  !bytesEqual(entry.key, FRONTIERS_KEY) &&
                  !bytesEqual(entry.key, COUNTER_SUMS_KEY),
              )
              .map(({ key, value }) => ({ key, value })),
            ...this.#historyOrder.values().map(encodeRecordEntry),
          ]
        : this.#sortedHistory().map(encodeRecordEntry);
    return encodeFastSnapshotDocument(
      historyEntries,
      latestVersion,
      [...this.#historyFrontiers.values()].sort(compareIds),
      detachedState ? this.#encodeLatestState() : this.#encodeDeferredSnapshotState(),
    );
  }

  /**
   * The encoded latest state of a detached document, without changing its
   * checkout. Like `diff`, it transitions to the latest version and back when
   * the version delta allows it (O(delta)); lazily encoded containers that the
   * delta does not touch keep their encoded entries. Otherwise it replays the
   * history once on an isolated staging document.
   */
  #encodeLatestState(): EncodedState {
    const current = this.version();
    const latest = this.#historyVersion();
    const allForward = this.#recordsInVersionRange(current, latest);
    const allRetreat = this.#recordsInVersionRange(latest, current);
    const rebuilds = this.#prepareSnapshotTransition(
      [...allRetreat, ...allForward],
      current,
    );
    const forward = this.#filterContainerRecords(allForward, rebuilds, false);
    const retreat = this.#filterContainerRecords(allRetreat, rebuilds, false);
    if (!this.#canTransitionRecords([...retreat, ...forward])) {
      return encodeSnapshotState(this.forkAt(this.oplogFrontiers()).#buildStateStore());
    }
    let restored = false;
    try {
      this.#applyVersionTransition(retreat, forward, latest);
      this.#moveSnapshotStates(allRetreat, allForward, latest, rebuilds);
      const state = this.#encodeDeferredSnapshotState();
      this.#applyVersionTransition(forward, retreat, current);
      this.#moveSnapshotStates(allForward, allRetreat, current, rebuilds);
      restored = true;
      return state;
    } finally {
      if (!restored) this.#rebuildFromHistory(current);
    }
  }

  #encodeDeferredSnapshotState(): EncodedState {
    const deferred = this.#deferredSnapshotState;
    if (deferred === undefined) {
      return encodeSnapshotState(this.#buildStateStore());
    }
    const replacements = [] as {
      id: CodecContainerId;
      wrapper:
        | {
            containerType: CodecContainerId["containerType"];
            depth: bigint;
            parent: CodecContainerId | undefined;
            state: ContainerStateSnapshot;
          }
        | undefined;
    }[];
    for (const id of deferred.deletedContainers.values()) {
      replacements.push({ id, wrapper: undefined });
    }
    for (const id of deferred.counters.correctedValues) {
      const key = this.#containerKey(id);
      if (deferred.deletedContainers.has(key) || deferred.dirtyContainers.has(key))
        continue;
      const { wrapper } = getLazyStateSnapshotContainer(deferred.store, id)!;
      replacements.push({
        id,
        wrapper: { ...wrapper, state: deferred.counters.get(id)! },
      });
    }
    for (const key of deferred.dirtyContainers) {
      if (deferred.deletedContainers.has(key)) continue;
      const container = this.#containers.get(key);
      const id = container?._codecId;
      if (container === undefined || id === undefined) continue;
      this._ensureContainerHydrated(container);
      if (
        id.kind === "root" &&
        this.#deletedRootContainers.has(formatContainerId(id)) &&
        this.#isClearedForSnapshot(container)
      ) {
        if (getLazyStateSnapshotContainer(deferred.store, id) !== undefined) {
          replacements.push({ id, wrapper: undefined });
        }
        continue;
      }
      replacements.push({
        id,
        wrapper: {
          containerType: id.containerType,
          depth: deferred.containerDepths.get(key) ?? BigInt(containerDepth(container)),
          parent: container.parent()?._codecId,
          state: this.#containerState(container),
        },
      });
    }
    const counters = new SnapshotCounters();
    for (const [key, sum] of deferred.counters.sums) counters.sums.set(key, sum);
    for (const { id, wrapper } of replacements) counters.set(id, wrapper?.state);
    return {
      bytes: rewriteLazyStateSnapshotStore(deferred.store, replacements, {
        compression: "auto",
      }),
      counters,
    };
  }

  #encodeShallowSnapshot(requestedFrontiers: Frontiers): Uint8Array {
    const startFrontiers = this.#calculateShallowStart(requestedFrontiers);
    const rootVersion = this.#causalVersionForKnownFrontiers(startFrontiers);
    const startVersion = rootVersion.clone();
    for (const frontier of startFrontiers) {
      startVersion.set(frontier.peer, frontier.counter);
    }

    const latestVersion = this.#historyVersion();
    const latestFrontiers = this.#frontiersForVersion(latestVersion);
    const restoreVersion = this.version();

    // Only containers a retained op can still reach are exported; content
    // deleted before the root must not survive in either state section.
    // See context/internal-encoding.md (shallow snapshot retention set).
    // The root state of a container that loro.js cannot replay is its replay
    // (as without snapshot states): its snapshot state is at a later version
    // and cannot restore what was deleted before it.
    // Rust's `redact_export_states`: null the values of styles that enclose no
    // text at the root, and only those in the latest state
    // (context/shallow-snapshot-style-redaction.md).
    const redacted = new Set<string>();
    this.#rebuildFromHistory(rootVersion, true);
    const rootRetained = this.#retainedContainerKeys();
    for (const key of rootRetained) {
      if (this.#containers.get(key) instanceof LoroUnknown) {
        throw new Error(
          "Cannot export shallow snapshot with unknown container type. Please upgrade the Loro version.",
        );
      }
    }
    const rootStore = this.#buildStateStore(startFrontiers, rootRetained, { redacted });
    this.#rebuildFromHistory(latestVersion);
    const latestRetained = this.#retainedContainerKeys();
    for (const key of rootRetained) latestRetained.add(key);
    for (const [key, container] of this.#containers) {
      const id = container._codecId;
      if (id?.kind === "normal" && id.counter >= (rootVersion.get(id.peer) ?? 0)) {
        latestRetained.add(key);
      }
    }
    const latestStore = this.#buildStateStore(undefined, latestRetained, {
      redacted: new Set(),
      only: redacted,
    });
    if (restoreVersion.compare(latestVersion) !== 0) {
      this.#rebuildFromHistory(restoreVersion);
    }

    const historyEntries = this.#recordsInVersionRange(startVersion, latestVersion).map(
      encodeRecordEntry,
    );
    historyEntries.push(
      {
        key: START_VERSION_KEY,
        value: encodePostcardVersionVector(
          shallowStartEntries(startVersion, startFrontiers),
        ),
      },
      {
        key: START_FRONTIERS_KEY,
        value: encodePostcardFrontiers(startFrontiers),
      },
    );
    return encodeFastSnapshotDocument(
      historyEntries,
      latestVersion,
      latestFrontiers,
      encodeSnapshotState(latestStore),
      encodeSnapshotState(rootStore),
    );
  }

  #calculateShallowStart(requested: Frontiers, allowMultiHeadClamp = false): CodecId[] {
    const parsed = requested.map(parseOpId);
    for (const frontier of requested) {
      if (this.#recordContaining(parseOpId(frontier)) === undefined) {
        throw new RangeError(
          `shallow snapshot frontier ${frontier.counter}@${frontier.peer} is unknown`,
        );
      }
    }

    // Minimize requested frontiers (#1431): drop dominated ancestors before computing
    // the latest single-head critical version.
    const minimalParsed =
      parsed.length <= 1
        ? parsed
        : parsed.filter(
            (candidate, index) =>
              !parsed.some(
                (other, otherIndex) =>
                  otherIndex !== index && this.#tryDoesIdCover(other, candidate) === true,
              ),
          );

    // Every retained op must be causally before or after the root, so a
    // branch merged after `requested` that forked below it moves the root
    // down (loro-dev/loro#1095).
    let start =
      minimalParsed.length === 0
        ? []
        : this.#latestSingleHeadCriticalVersion(minimalParsed, [
            ...this.#historyFrontiers.values(),
          ]);

    if (start.length === 1) {
      const operation = this.#operationAt(start[0]!);
      if (operation?.content.type === "text-mark") {
        // Only advance past StyleStart when counter + 1 exists (#1165).
        const nextId = { peer: start[0]!.peer, counter: start[0]!.counter + 1 };
        if (this.#recordContaining(nextId) !== undefined) {
          start = [nextId];
        }
      }
    }

    const candidateVersion = this.#causalVersionForKnownFrontiers(start);
    if (
      this.isShallow() &&
      !versionIncludes(candidateVersion, this.#shallowRootVersion)
    ) {
      if (this.#shallowRootFrontiers.length > 1 && !allowMultiHeadClamp) {
        throw new Error(
          "Not implemented: exporting shallow snapshot with multi-head root",
        );
      }
      return this.#shallowRootFrontiers.map((id) => ({ ...id }));
    }
    return start;
  }

  /**
   * Port of Rust's `AppDag::try_does_id_cover` (`loro_dag.rs`, #1295): whether
   * `dep` causally covers `target`. Returns `undefined` if `dep` is trimmed.
   */
  #tryDoesIdCover(dep: CodecId, target: CodecId): boolean | undefined {
    if (dep.peer === target.peer) return dep.counter >= target.counter;
    if (this.#shallowRootStore !== undefined && this.#shallowRootFrontiers.length === 1) {
      const rootRecord = this.#recordContaining(this.#shallowRootFrontiers[0]!);
      if (
        rootRecord !== undefined &&
        rootRecord.change.dependencies.length === 1 &&
        idsEqual(rootRecord.change.dependencies[0]!, dep)
      ) {
        return target.counter < (this.#shallowStartVersion.get(target.peer) ?? 0);
      }
    }
    const depRecord = this.#recordContaining(dep);
    if (depRecord === undefined) return undefined;
    const depVersion = this.#dependencyVersion(depRecord.change);
    return target.counter < (depVersion.get(target.peer) ?? 0);
  }

  /**
   * Port of Rust's `latest_single_head_critical_version` (`dag.rs`): the
   * newest op `v` such that every other op in the union of both histories is
   * an ancestor of `v` or causally after it, or the empty version when no
   * such op exists. The heap is always a cut of the unexplored region, so the
   * first time it narrows to one span, that span's last op is the answer.
   */
  #latestSingleHeadCriticalVersion(
    left: readonly CodecId[],
    right: readonly CodecId[],
  ): CodecId[] {
    interface Span {
      readonly peer: bigint;
      readonly counter: number;
      readonly lamport: number;
      len: number;
      readonly deps: readonly CodecId[];
    }
    const spanOf = (id: CodecId): Span | undefined => {
      const record = this.#recordContaining(id);
      if (record === undefined) return undefined;
      const change = record.change;
      return {
        peer: change.id.peer,
        counter: change.id.counter,
        lamport: change.lamport,
        len: id.counter - change.id.counter + 1,
        deps: change.dependencies,
      };
    };
    const lastCounter = (span: Span): number => span.counter + span.len - 1;
    const lastLamport = (span: Span): number => span.lamport + span.len - 1;
    const contains = (span: Span, peer: bigint, counter: number): boolean =>
      span.peer === peer && span.counter <= counter && counter <= lastCounter(span);
    // Max-heap order: last lamport, then peer; a shorter span with the same
    // last op is greater.
    const greater = (a: Span, b: Span): boolean =>
      lastLamport(a) !== lastLamport(b)
        ? lastLamport(a) > lastLamport(b)
        : a.peer !== b.peer
          ? a.peer > b.peer
          : a.len < b.len;
    const heap: Span[] = [];
    const inHeap = new Set<string>();
    const spanKey = (span: Span): string => `${span.peer}:${span.counter}:${span.len}`;
    const push = (span: Span): void => {
      const key = spanKey(span);
      if (inHeap.has(key)) return;
      inHeap.add(key);
      heap.push(span);
      for (let index = heap.length - 1; index > 0; ) {
        const parent = (index - 1) >> 1;
        if (!greater(heap[index]!, heap[parent]!)) break;
        [heap[index], heap[parent]] = [heap[parent]!, heap[index]!];
        index = parent;
      }
    };
    const pop = (): Span => {
      const top = heap[0]!;
      const last = heap.pop()!;
      if (heap.length > 0) {
        heap[0] = last;
        for (let index = 0; ; ) {
          const leftChild = index * 2 + 1;
          const rightChild = leftChild + 1;
          let largest = index;
          if (leftChild < heap.length && greater(heap[leftChild]!, heap[largest]!)) {
            largest = leftChild;
          }
          if (rightChild < heap.length && greater(heap[rightChild]!, heap[largest]!)) {
            largest = rightChild;
          }
          if (largest === index) break;
          [heap[index], heap[largest]] = [heap[largest]!, heap[index]!];
          index = largest;
        }
      }
      inHeap.delete(spanKey(top));
      return top;
    };
    for (const id of [...left, ...right]) {
      const span = spanOf(id);
      if (span === undefined) return [];
      push(span);
    }
    while (heap.length > 0) {
      const node = pop();
      while (
        heap.length > 0 &&
        heap[0]!.peer === node.peer &&
        lastCounter(heap[0]!) === lastCounter(node)
      ) {
        pop();
      }
      if (heap.length === 0) return [{ peer: node.peer, counter: lastCounter(node) }];
      const other = heap[0]!;
      if (contains(node, other.peer, lastCounter(other))) {
        node.len = lastCounter(other) - node.counter + 1;
        push(node);
        continue;
      }
      if (node.len > 1) {
        node.len =
          lastLamport(other) >= node.lamport
            ? Math.min(lastLamport(other) - node.lamport + 1, node.len - 1)
            : 1;
        push(node);
        continue;
      }
      const deps: Span[] = [];
      for (const dependency of node.deps) {
        const span = spanOf(dependency);
        if (span === undefined) return [];
        deps.push(span);
      }
      if (node.counter > 0) {
        const prevId = { peer: node.peer, counter: node.counter - 1 };
        const previous = spanOf(prevId);
        if (
          previous !== undefined &&
          !node.deps.some((dep) => this.#tryDoesIdCover(dep, prevId) === true)
        ) {
          deps.push(previous);
        }
      }
      if (deps.length === 0) return [];
      for (const dep of deps) push(dep);
    }
    return [];
  }

  #causalVersionForKnownFrontiers(frontiers: readonly CodecId[]): VersionVector {
    const version = new VersionVector();
    for (const [peer, counter] of this.#causalVersionAt(frontiers)) {
      version.set(peer, counter);
    }
    return version;
  }

  /**
   * Rust #1125 (`OpLog::validate_movable_list_elem_refs_since`): a MovableList
   * move or set must name an element inserted into the same list within the
   * op's causal history. On a shallow document, an element from before the
   * root must be in the root state; no op after the root can see one that was
   * deleted before it. An index out of range fails while the op is applied.
   * Either way the whole import is rolled back (`#atomically`). A move or set
   * of a deleted element is valid: it has the meaning of a concurrent one. See
   * context/loro-js-movable-list.md.
   */
  #lastParkedAtOrAfter(peer: bigint, counter: number): number | undefined {
    if (this.#pendingHistory.size === 0) return undefined;
    let last: number | undefined;
    for (const record of this.#pendingHistory.values()) {
      const change = record.change;
      if (change.id.peer === peer) {
        const end = change.id.counter + changeLength(change) - 1;
        if (last === undefined || end > last) last = end;
      }
      for (const dep of change.dependencies) {
        if (dep.peer === peer && (last === undefined || dep.counter > last)) {
          last = dep.counter;
        }
      }
    }
    return last !== undefined && last >= counter ? last : undefined;
  }

  #knownEndForPeer(peer: bigint): number {
    return Math.max(
      this.#shallowStartVersion.get(peer) ?? 0,
      this.#deferredSnapshotHistory?.endVersion.get(peer) ?? 0,
      this.#historyEndByPeer.get(peer) ?? 0,
    );
  }

  #checkAndTrimIncoming(
    records: readonly HistoryRecord[],
    jsonLossy = false,
  ): HistoryRecord[] {
    if (records.length === 0) return [];
    const offsetCache: ScalarOffsetCache = new Map();
    let pendingByPeer: Map<bigint, HistoryRecord[]> | undefined;
    for (const record of records) {
      const { peer, counter } = record.change.id;
      const knownEnd = this.#knownEndForPeer(peer);
      const changeEnd = counter + changeLength(record.change);
      if (counter < knownEnd) {
        this.#checkKnownPartOfRecord(record, knownEnd, jsonLossy, offsetCache);
      }
      if (changeEnd > knownEnd && this.#pendingHistory.size > 0) {
        if (pendingByPeer === undefined) {
          pendingByPeer = new Map();
          for (const pendingRecord of this.#pendingHistory.values()) {
            const p = pendingRecord.change.id.peer;
            const list = pendingByPeer.get(p);
            if (list === undefined) pendingByPeer.set(p, [pendingRecord]);
            else list.push(pendingRecord);
          }
        }
        const peerPending = pendingByPeer.get(peer);
        if (peerPending !== undefined) {
          const start = Math.max(counter, knownEnd);
          for (const holder of peerPending) {
            const hStart = holder.change.id.counter;
            const hEnd = hStart + changeLength(holder.change);
            const ovStart = Math.max(start, hStart);
            const ovEnd = Math.min(changeEnd, hEnd);
            if (ovStart < ovEnd) {
              checkRecordSegmentEqual(
                record,
                holder,
                ovStart,
                ovEnd,
                jsonLossy,
                offsetCache,
              );
            }
          }
        }
      }
    }

    if (records.length >= 2) {
      const ends = new Map<bigint, number>();
      let inOrder = true;
      for (const record of records) {
        const { peer, counter } = record.change.id;
        const prevEnd = ends.get(peer) ?? 0;
        if (counter < prevEnd) {
          inOrder = false;
          break;
        }
        ends.set(peer, counter + changeLength(record.change));
      }
      if (!inOrder) {
        interface Claim {
          readonly start: number;
          readonly end: number;
          readonly record: HistoryRecord;
        }
        const held = new Map<bigint, Claim[]>();
        for (const record of records) {
          const { peer, counter } = record.change.id;
          const knownEnd = this.#knownEndForPeer(peer);
          const start = Math.max(counter, knownEnd);
          const end = counter + changeLength(record.change);
          if (start >= end) continue;
          let claims = held.get(peer);
          if (claims === undefined) {
            claims = [];
            held.set(peer, claims);
          }
          const overlaps: { start: number; end: number }[] = [];
          for (const claim of claims) {
            const ovStart = Math.max(start, claim.start);
            const ovEnd = Math.min(end, claim.end);
            if (ovStart < ovEnd) {
              checkRecordSegmentEqual(
                record,
                claim.record,
                ovStart,
                ovEnd,
                jsonLossy,
                offsetCache,
              );
              overlaps.push({ start: ovStart, end: ovEnd });
            }
          }
          if (overlaps.length === 0) {
            claims.push({ start, end, record });
          } else {
            overlaps.sort((a, b) => a.start - b.start);
            let cursor = start;
            for (const ov of overlaps) {
              if (ov.start > cursor) {
                claims.push({ start: cursor, end: ov.start, record });
              }
              if (ov.end > cursor) cursor = ov.end;
            }
            if (cursor < end) claims.push({ start: cursor, end, record });
          }
        }
      }
    }

    const trimmed: HistoryRecord[] = [];
    for (const record of records) {
      const { peer, counter } = record.change.id;
      const knownEnd = this.#knownEndForPeer(peer);
      const length = changeLength(record.change);
      const end = counter + length;
      if (counter >= knownEnd) {
        trimmed.push(record);
      } else if (end > knownEnd) {
        trimmed.push({
          ...record,
          change: sliceChange(record.change, knownEnd - counter, length),
        });
      }
    }

    checkOwnPeerDeps(trimmed);
    this.#checkChangesDoNotSkipCounters(trimmed);
    this.#checkChangesIncludePredecessors(trimmed);
    return trimmed;
  }

  #checkKnownPartOfRecord(
    record: HistoryRecord,
    knownEnd: number,
    jsonLossy: boolean,
    offsetCache: ScalarOffsetCache,
  ): void {
    const peer = record.change.id.peer;
    const shallowStart = this.#shallowStartVersion.get(peer) ?? 0;
    const end = Math.min(
      record.change.id.counter + changeLength(record.change),
      knownEnd,
    );
    let ctr = Math.max(record.change.id.counter, shallowStart);
    while (ctr < end) {
      const local = this.#recordContaining({ peer, counter: ctr });
      if (local === undefined) break;
      const localEnd = local.change.id.counter + changeLength(local.change);
      const segEnd = Math.min(end, localEnd);
      if (segEnd <= ctr) break;
      checkRecordSegmentEqual(record, local, ctr, segEnd, jsonLossy, offsetCache);
      ctr = segEnd;
    }
  }

  #checkChangesDoNotSkipCounters(records: readonly HistoryRecord[]): void {
    if (records.length === 0) return;
    const baseVersion = this.#historyVersion();
    const ends = new Map<bigint, number>();
    const endOf = (peer: bigint): number => ends.get(peer) ?? baseVersion.get(peer) ?? 0;
    for (const { change } of records) {
      const { peer, counter } = change.id;
      const end = endOf(peer);
      const changeEnd = counter + changeLength(change);
      if (changeEnd <= end || this.#depsBeforeShallowRoot(change.dependencies)) {
        continue;
      }
      if (change.dependencies.some((dep) => dep.counter >= endOf(dep.peer))) {
        continue;
      }
      if (counter > end) {
        throw new Error(
          `Invalid change ${counter}@${peer}: its deps are present but ${counter - 1}@${peer} is not, so it skips counters of its peer`,
        );
      }
      ends.set(peer, changeEnd);
    }
  }

  #isTrimmedAndUnresolved(dep: CodecId): boolean {
    if (dep.counter >= (this.#shallowStartVersion.get(dep.peer) ?? 0)) return false;
    if (this.#shallowRootFrontiers.length === 1) {
      const rootRecord = this.#recordContaining(this.#shallowRootFrontiers[0]!);
      if (
        rootRecord !== undefined &&
        rootRecord.change.dependencies.length === 1 &&
        idsEqual(rootRecord.change.dependencies[0]!, dep)
      ) {
        return false;
      }
    }
    return true;
  }

  #checkChangesIncludePredecessors(records: readonly HistoryRecord[]): void {
    if (records.length === 0) return;
    const headFrontiers = [...this.#historyFrontiers.values()];
    const headDominates = (deps: readonly CodecId[]): boolean =>
      headFrontiers.length > 0 &&
      headFrontiers.every((f) => deps.some((d) => idsEqual(d, f)));
    const hasPending = this.#pendingHistory.size > 0;
    if (
      !hasPending &&
      records.every(({ change }) => {
        const id = change.id;
        const target = { peer: id.peer, counter: id.counter - 1 };
        return (
          id.counter === 0 ||
          change.dependencies.some((dep) => idsEqual(dep, target)) ||
          (this.#historyContainsId(target) && headDominates(change.dependencies))
        );
      })
    ) {
      return;
    }

    let importedIndex: Map<bigint, HistoryRecord[]> | undefined;
    let pendingIndex: Map<bigint, HistoryRecord[]> | undefined;
    let waitingByPeer: Map<bigint, HistoryRecord[]> | undefined;

    const getImportedIndex = (): Map<bigint, HistoryRecord[]> => {
      if (importedIndex === undefined) {
        importedIndex = new Map();
        for (const record of records) {
          const peer = record.change.id.peer;
          let list = importedIndex.get(peer);
          if (list === undefined) {
            list = [];
            importedIndex.set(peer, list);
          }
          list.push(record);
        }
        for (const list of importedIndex.values()) {
          list.sort((a, b) => a.change.id.counter - b.change.id.counter);
        }
      }
      return importedIndex;
    };

    const getPendingIndex = (): Map<bigint, HistoryRecord[]> => {
      if (pendingIndex === undefined) {
        pendingIndex = new Map();
        for (const record of this.#pendingHistory.values()) {
          const peer = record.change.id.peer;
          let list = pendingIndex.get(peer);
          if (list === undefined) {
            list = [];
            pendingIndex.set(peer, list);
          }
          list.push(record);
        }
        for (const list of pendingIndex.values()) {
          list.sort((a, b) => a.change.id.counter - b.change.id.counter);
        }
      }
      return pendingIndex;
    };

    const findUnappliedSource = (dep: CodecId): HistoryRecord | undefined =>
      findRecordInSortedMap(getImportedIndex(), dep) ??
      (hasPending ? findRecordInSortedMap(getPendingIndex(), dep) : undefined);

    interface CausalSummary {
      readonly unappliedVv: Map<bigint, number>;
      readonly dagDeps: Map<bigint, number>;
      unresolved: boolean;
    }
    const extendVv = (vv: Map<bigint, number>, id: CodecId): void => {
      const end = id.counter + 1;
      if (end > (vv.get(id.peer) ?? 0)) vv.set(id.peer, end);
    };
    const mergeVv = (dst: Map<bigint, number>, src: Map<bigint, number>): void => {
      for (const [peer, end] of src) {
        if (end > (dst.get(peer) ?? 0)) dst.set(peer, end);
      }
    };
    const memo = new Map<string, CausalSummary>();
    const onStack = new Set<string>();
    const summaryOf = (root: HistoryRecord): CausalSummary => {
      const rootKey = idKey(root.change.id);
      const cached = memo.get(rootKey);
      if (cached !== undefined) return cached;
      interface Frame {
        readonly node: HistoryRecord;
        readonly nodeKey: string;
        readonly deps: readonly CodecId[];
        depIdx: number;
        pendingChild: string | undefined;
        readonly local: CausalSummary;
      }
      onStack.clear();
      onStack.add(rootKey);
      const stack: Frame[] = [
        {
          node: root,
          nodeKey: rootKey,
          deps: root.change.dependencies,
          depIdx: 0,
          pendingChild: undefined,
          local: { unappliedVv: new Map(), dagDeps: new Map(), unresolved: false },
        },
      ];
      while (stack.length > 0) {
        const frame = stack[stack.length - 1]!;
        if (frame.pendingChild !== undefined) {
          const childSummary = memo.get(frame.pendingChild)!;
          mergeVv(frame.local.unappliedVv, childSummary.unappliedVv);
          mergeVv(frame.local.dagDeps, childSummary.dagDeps);
          frame.local.unresolved ||= childSummary.unresolved;
          frame.pendingChild = undefined;
        }
        if (frame.depIdx < frame.deps.length) {
          const dep = frame.deps[frame.depIdx]!;
          frame.depIdx += 1;
          if (this.#historyContainsId(dep)) {
            if (this.#isTrimmedAndUnresolved(dep)) {
              frame.local.unresolved = true;
            } else {
              extendVv(frame.local.dagDeps, dep);
            }
            continue;
          }
          const child = findUnappliedSource(dep);
          if (child === undefined) {
            frame.local.unresolved = true;
            continue;
          }
          extendVv(frame.local.unappliedVv, dep);
          const childKey = idKey(child.change.id);
          const childCached = memo.get(childKey);
          if (childCached !== undefined) {
            mergeVv(frame.local.unappliedVv, childCached.unappliedVv);
            mergeVv(frame.local.dagDeps, childCached.dagDeps);
            frame.local.unresolved ||= childCached.unresolved;
          } else if (!onStack.has(childKey)) {
            onStack.add(childKey);
            frame.pendingChild = childKey;
            stack.push({
              node: child,
              nodeKey: childKey,
              deps: child.change.dependencies,
              depIdx: 0,
              pendingChild: undefined,
              local: { unappliedVv: new Map(), dagDeps: new Map(), unresolved: false },
            });
          } else {
            throw new Error(
              `Invalid change ${child.change.id.counter}@${child.change.id.peer}: cyclic causal dependency`,
            );
          }
          continue;
        }
        stack.pop();
        onStack.delete(frame.nodeKey);
        memo.set(frame.nodeKey, frame.local);
      }
      return memo.get(rootKey)!;
    };

    const candidates: HistoryRecord[] = [...records];
    const visited = new Set<string>();
    const unlockedFrom = new Map<bigint, number>();
    for (let i = 0; i < candidates.length; i += 1) {
      const record = candidates[i]!;
      const change = record.change;
      const key = idKey(change.id);
      if (visited.has(key)) continue;
      visited.add(key);

      if (hasPending) {
        const peer = change.id.peer;
        const lastCounter = change.id.counter + changeLength(change) - 1;
        const nextFrom = unlockedFrom.get(peer) ?? 0;
        if (lastCounter >= nextFrom) {
          if (waitingByPeer === undefined) {
            waitingByPeer = new Map();
            for (const pendingRecord of this.#pendingHistory.values()) {
              for (const dep of pendingRecord.change.dependencies) {
                let list = waitingByPeer.get(dep.peer);
                if (list === undefined) {
                  list = [];
                  waitingByPeer.set(dep.peer, list);
                }
                list.push(pendingRecord);
              }
            }
          }
          const waiters = waitingByPeer.get(peer);
          if (waiters !== undefined) {
            for (const waiter of waiters) {
              if (
                waiter.change.dependencies.some(
                  (dep) =>
                    dep.peer === peer &&
                    dep.counter >= nextFrom &&
                    dep.counter <= lastCounter,
                )
              ) {
                candidates.push(waiter);
              }
            }
          }
          unlockedFrom.set(peer, lastCounter + 1);
        }
      }

      const id = change.id;
      const target = { peer: id.peer, counter: id.counter - 1 };
      if (
        id.counter === 0 ||
        change.dependencies.some((dep) => idsEqual(dep, target)) ||
        (this.#historyContainsId(target) && headDominates(change.dependencies)) ||
        this.#depsBeforeShallowRoot(change.dependencies)
      ) {
        continue;
      }

      if (
        change.dependencies.some((dep) => {
          if (this.#historyContainsId(dep)) return false;
          const src = findUnappliedSource(dep);
          return (
            src !== undefined &&
            src.change.dependencies.some((srcDep) => idsEqual(srcDep, target))
          );
        })
      ) {
        continue;
      }

      const summary = summaryOf(record);
      if (
        summary.unresolved ||
        target.counter < (summary.unappliedVv.get(target.peer) ?? 0)
      ) {
        continue;
      }

      let coveredOrUnresolved = false;
      if (this.#historyContainsId(target) && summary.dagDeps.size > 0) {
        if (
          target.counter < (summary.dagDeps.get(target.peer) ?? 0) ||
          (headFrontiers.length > 0 &&
            headFrontiers.every((f) => f.counter < (summary.dagDeps.get(f.peer) ?? 0)))
        ) {
          coveredOrUnresolved = true;
        } else {
          for (const [peer, endCtr] of summary.dagDeps) {
            if (endCtr <= 0) continue;
            if (this.#tryDoesIdCover({ peer, counter: endCtr - 1 }, target) !== false) {
              coveredOrUnresolved = true;
              break;
            }
          }
        }
      }

      if (!coveredOrUnresolved) {
        throw new Error(
          `Invalid change ${id.counter}@${id.peer}: its deps do not include ${target.counter}@${target.peer} in their causal history, so it skips counters of its peer`,
        );
      }
    }
  }

  #validateParentLinksNoCycle(records: readonly HistoryRecord[]): void {
    const newEdges = new Map<string, CodecContainerId>();
    for (const record of records) {
      collectCreatedChildren(record, (parent, child) => {
        if (parent.kind === "root" && !isMergeableContainerId(parent)) return;
        newEdges.set(formatContainerId(child), parent);
      });
    }
    if (newEdges.size === 0) return;

    let pendingEdges: Map<string, CodecContainerId> | undefined;
    const getPendingEdges = (): Map<string, CodecContainerId> => {
      if (pendingEdges === undefined) {
        pendingEdges = new Map();
        for (const pendingRecord of this.#pendingHistory.values()) {
          collectCreatedChildren(pendingRecord, (parent, child) => {
            if (parent.kind === "root" && !isMergeableContainerId(parent)) return;
            pendingEdges!.set(formatContainerId(child), parent);
          });
        }
      }
      return pendingEdges;
    };

    const parentOf = (
      id: CodecContainerId,
      key: string,
    ): CodecContainerId | undefined => {
      const incoming = newEdges.get(key);
      if (incoming !== undefined) return incoming;
      const existing = this.#containers.get(key);
      const existingParent = existing?._parentLink?.container._codecId;
      if (existingParent !== undefined) return existingParent;
      const indexedParent = this.#parentEdges.get(key);
      if (indexedParent !== undefined) return indexedParent;
      if (this.#deferredSnapshotState !== undefined) {
        const deferredParent = getLazyStateSnapshotContainer(
          this.#deferredSnapshotState.store,
          id,
        )?.wrapper.parent;
        if (deferredParent !== undefined) return deferredParent;
      }
      if (this.#shallowRootStore !== undefined) {
        const shallowParent = this.#shallowRootEntryIndex().get(key)?.wrapper.parent;
        if (shallowParent !== undefined) return shallowParent;
      }
      if (
        id.kind === "normal" &&
        this.#deferredSnapshotHistory !== undefined &&
        id.counter < (this.#deferredSnapshotHistory.endVersion.get(id.peer) ?? 0)
      ) {
        this.#materializeDeferredHistory();
        const materializedParent = this.#parentEdges.get(key);
        if (materializedParent !== undefined) return materializedParent;
      }
      if (this.#pendingHistory.size > 0) {
        const pendingParent = getPendingEdges().get(key);
        if (pendingParent !== undefined) return pendingParent;
      }
      if (isMergeableContainerId(id)) {
        return parseMergeableContainerId(id)?.parent;
      }
      return undefined;
    };

    const state = new Map<string, 1 | 2>();
    const path: string[] = [];
    for (const start of newEdges.values()) {
      const startKey = formatContainerId(start);
      if (state.get(startKey) === 2) continue;
      path.length = 0;
      let curId: CodecContainerId | undefined = start;
      let curKey = startKey;
      while (curId !== undefined) {
        const curState = state.get(curKey);
        if (curState === 2) break;
        if (curState === 1) {
          throw new Error(`container parent links of ${curKey} form a cycle`);
        }
        state.set(curKey, 1);
        path.push(curKey);
        const nextParent = parentOf(curId, curKey);
        if (nextParent === undefined) break;
        curId = nextParent;
        curKey = formatContainerId(nextParent);
      }
      for (const visitedKey of path) state.set(visitedKey, 2);
    }
  }

  #validateImportedOps(records: readonly HistoryRecord[]): void {
    this.#validateMovableListRefs(records);
    this.#validateTreeParentRefs(records);
    this.#validateStyleEndAnchors(records);
  }

  #validateTreeParentRefs(records: readonly HistoryRecord[]): void {
    const touched = new Set<string>();
    const localMovesByTree = new Map<string, TreeMoves>();
    const getLocalMoves = (treeKey: string): TreeMoves => {
      let moves = localMovesByTree.get(treeKey);
      if (moves !== undefined) return moves;
      const seed: Omit<TreeNodeRecord, "data">[] = [];
      const root = this.#shallowRootContainerState(treeKey);
      if (root?.kind === CodecContainerType.Tree) {
        const ids = root.nodes.map((node) => ({
          peer: root.peers[Number(node.peerIndex)]!,
          counter: node.counter,
        }));
        for (const [position, node] of root.nodes.entries()) {
          const lastMoveId = {
            peer: root.peers[Number(node.lastSetPeerIndex)]!,
            counter: node.lastSetCounter,
          };
          seed.push({
            id: ids[position]!,
            parent:
              node.parentIndexPlusTwo >= 2n
                ? ids[Number(node.parentIndexPlusTwo - 2n)]
                : undefined,
            position: root.positions[node.fractionalIndexIndex]!,
            deleted: node.parentIndexPlusTwo === 1n,
            writer: {
              peer: lastMoveId.peer,
              lamport: node.lastSetCounter + node.lastSetLamportSub,
            },
            lastMoveId,
          });
        }
      }
      moves = new TreeMoves(seed);
      for (const { change } of this.#containerHistoryRecords(treeKey)) {
        for (const op of change.operations) {
          const content = op.content;
          if (
            this.#containerKey(op.container) === treeKey &&
            (content.type === "tree-create" ||
              content.type === "tree-move" ||
              content.type === "tree-delete") &&
            op.counter >= (this.#shallowRootVersion.get(change.id.peer) ?? 0)
          ) {
            moves.register(
              content,
              { peer: change.id.peer, counter: op.counter },
              operationWriter(change, op),
            );
          }
        }
      }
      localMovesByTree.set(treeKey, moves);
      return moves;
    };

    for (const { change } of records) {
      let causalVersion: CausalVersion | undefined;
      const inChange = new Map<
        string,
        | { readonly kind: "node"; readonly key: string }
        | { readonly kind: "root" | "deleted" }
      >();
      // Nodes set in this change whose parent chain in `inChange` is proved to
      // reach the root or deleted root. Cleared if an existing node in `inChange`
      // is re-parented within the same change, keeping deep-tree creation O(N).
      const provedSafeInChange = new Set<string>();
      for (const operation of change.operations) {
        const content = operation.content;
        if (
          content.type !== "tree-create" &&
          content.type !== "tree-move" &&
          content.type !== "tree-delete"
        ) {
          continue;
        }
        causalVersion ??= this.#causalVersionAt(change.dependencies);
        const opId: CodecId = { peer: change.id.peer, counter: operation.counter };
        const treeKey = this.#containerKey(operation.container);
        const target = content.subject;
        const targetKey = formatTreeId(target);
        const nodeKey = `${treeKey}|${targetKey}`;
        const isDelete = content.type === "tree-delete";
        const refParent = isDelete ? target : content.parent;
        const checkExists = isDelete || refParent !== undefined;
        if (
          checkExists &&
          refParent !== undefined &&
          !this.#isVisibleTreeParent(
            operation.container,
            treeKey,
            opId,
            refParent,
            causalVersion,
          )
        ) {
          const role = isDelete ? "deletes node" : "names parent";
          throw new Error(
            `Tree op ${opId.counter}@${opId.peer} ${role} ${refParent.counter}@${refParent.peer}, which is not in the tree's causal history`,
          );
        }

        const newParent:
          | { readonly kind: "node"; readonly key: string }
          | { readonly kind: "root" | "deleted" } = isDelete
          ? { kind: "deleted" }
          : content.parent === undefined
            ? { kind: "root" }
            : { kind: "node", key: formatTreeId(content.parent) };

        // Moving a node already in `inChange` invalidates cached proofs that
        // passed through it, so clear them before checking its new parent.
        if (inChange.has(nodeKey)) {
          provedSafeInChange.clear();
        }
        const isFreshCreate = content.type === "tree-create" && idsEqual(target, opId);
        let noCycle = false;
        let walkedSafe = false;
        if (!isDelete && content.parent !== undefined) {
          const parentKey = formatTreeId(content.parent);
          const parentNodeKey = `${treeKey}|${parentKey}`;
          if (idsEqual(content.parent, target)) {
            throw treeCycleError(opId);
          }
          if (provedSafeInChange.has(parentNodeKey)) {
            noCycle = true;
            walkedSafe = true;
          } else {
            const seenInChange = new Set<string>();
            const walkedNodes: string[] = [];
            let walkKey: string | undefined = parentKey;
            while (walkKey !== undefined) {
              if (seenInChange.has(walkKey)) break;
              seenInChange.add(walkKey);
              const walkNodeKey = `${treeKey}|${walkKey}`;
              if (provedSafeInChange.has(walkNodeKey)) {
                noCycle = true;
                walkedSafe = true;
                break;
              }
              const entry = inChange.get(walkNodeKey);
              if (entry === undefined) break;
              if (entry.kind !== "node") {
                noCycle = true;
                walkedSafe = true;
                break;
              }
              if (entry.key === targetKey) {
                throw treeCycleError(opId);
              }
              walkedNodes.push(walkNodeKey);
              walkKey = entry.key;
            }
            if (walkedSafe) {
              for (const w of walkedNodes) provedSafeInChange.add(w);
            }
          }
          if (!noCycle && isFreshCreate && !touched.has(nodeKey) && !this.#detached) {
            const container = this.#containers.get(treeKey);
            const absentInLive =
              container === undefined
                ? !this.#shallowRootHasTreeNode(treeKey, targetKey)
                : container instanceof LoroTree &&
                  !container._nodes.has(targetKey) &&
                  this.#shallowRootTreeNode(container, targetKey) === undefined;
            if (absentInLive) noCycle = true;
          }
          if (!noCycle) {
            const before = new Map(causalVersion);
            before.set(opId.peer, Math.max(before.get(opId.peer) ?? 0, opId.counter));
            if (
              this.#shallowRootStore !== undefined &&
              this.#shallowRootFrontiers.length > 0 &&
              !this.#shallowStartVersion
                ._codecEntriesUnsorted()
                .every(({ peer, counter }) => (before.get(peer) ?? 0) >= counter)
            ) {
              throw new Error(OUTDATED_IMPORT_ERROR);
            }
            const moves = getLocalMoves(treeKey);
            moves.transition(before);
            const seen = new Set<string>();
            let cur: CodecId | undefined = content.parent;
            while (cur !== undefined) {
              const curKey = formatTreeId(cur);
              if (curKey === targetKey) {
                throw treeCycleError(opId);
              }
              if (seen.has(curKey)) break;
              seen.add(curKey);
              const node = moves.nodes.get(curKey);
              cur = node === undefined || node.deleted ? undefined : node.parent;
            }
          }
        }
        touched.add(nodeKey);
        inChange.set(nodeKey, newParent);
        if (isDelete || content.parent === undefined || walkedSafe) {
          provedSafeInChange.add(nodeKey);
        }
      }
    }
  }

  #isVisibleTreeParent(
    container: CodecContainerId,
    treeKey: string,
    opId: CodecId,
    parent: CodecId,
    causalVersion: CausalVersion,
  ): boolean {
    let op = this.#operationAt(parent);
    if (op === undefined && this.#deferredSnapshotHistory !== undefined) {
      this.#materializeDeferredHistory();
      op = this.#operationAt(parent);
    }
    if (op !== undefined) {
      const content = op.content;
      if (
        (content.type === "tree-create" ||
          content.type === "tree-move" ||
          content.type === "tree-delete") &&
        idsEqual(content.subject, parent) &&
        containerIdsEqual(op.container, container)
      ) {
        const causal =
          (parent.peer === opId.peer && parent.counter < opId.counter) ||
          parent.counter < (causalVersion.get(parent.peer) ?? 0);
        if (causal) return true;
      }
    } else if (this.#shallowRootHasTreeNode(treeKey, formatTreeId(parent))) {
      return true;
    }
    return this.#isVisibleTreeParentByTarget(treeKey, opId, parent, causalVersion);
  }

  #shallowRootHasTreeNode(treeKey: string, nodeKey: string): boolean {
    const state = this.#shallowRootContainerState(treeKey);
    if (state?.kind !== CodecContainerType.Tree) return false;
    return state.nodes.some(
      (node) =>
        formatTreeId({
          peer: state.peers[Number(node.peerIndex)]!,
          counter: node.counter,
        }) === nodeKey,
    );
  }

  #isVisibleTreeParentByTarget(
    treeKey: string,
    opId: CodecId,
    parent: CodecId,
    causalVersion: CausalVersion,
  ): boolean {
    for (const { change } of this.#containerHistoryRecords(treeKey)) {
      for (const op of change.operations) {
        const content = op.content;
        if (
          this.#containerKey(op.container) !== treeKey ||
          (content.type !== "tree-create" && content.type !== "tree-move") ||
          !idsEqual(content.subject, parent)
        ) {
          continue;
        }
        const candId = { peer: change.id.peer, counter: op.counter };
        if (
          (candId.peer === opId.peer && candId.counter < opId.counter) ||
          candId.counter < (causalVersion.get(candId.peer) ?? 0)
        ) {
          return true;
        }
      }
    }
    return false;
  }

  #validateStyleEndAnchors(records: readonly HistoryRecord[]): void {
    for (const { change } of records) {
      const ops = change.operations;
      for (let i = 0; i < ops.length; i += 1) {
        const op = ops[i]!;
        if (op.content.type !== "text-mark-end") continue;
        const opId: CodecId = { peer: change.id.peer, counter: op.counter };
        if (i > 0) {
          const prev = ops[i - 1]!;
          if (
            prev.counter + prev.length === op.counter &&
            prev.content.type === "text-mark" &&
            containerIdsEqual(prev.container, op.container)
          ) {
            continue;
          }
        }
        if (opId.counter === 0) {
          throw new Error(
            `Text style end anchor ${opId.counter}@${opId.peer} is not preceded by a style start anchor in the same text`,
          );
        }
        const startId: CodecId = { peer: opId.peer, counter: opId.counter - 1 };
        let startOp = this.#operationAt(startId);
        if (startOp === undefined && this.#deferredSnapshotHistory !== undefined) {
          this.#materializeDeferredHistory();
          startOp = this.#operationAt(startId);
        }
        const valid =
          startOp !== undefined
            ? containerIdsEqual(startOp.container, op.container) &&
              startOp.content.type === "text-mark"
            : this.#shallowRootTextHasStyleEnd(this.#containerKey(op.container), startId);
        if (!valid) {
          throw new Error(
            `Text style end anchor ${opId.counter}@${opId.peer} is not preceded by a style start anchor in the same text`,
          );
        }
      }
    }
  }

  #shallowRootTextHasStyleEnd(textKey: string, startId: CodecId): boolean {
    const state = this.#shallowRootContainerState(textKey);
    if (state?.kind !== CodecContainerType.Text) return false;
    return state.spans.some(
      (span) =>
        span.length === -1 &&
        state.peers[Number(span.peerIndex)] === startId.peer &&
        span.counter === startId.counter + 1,
    );
  }

  #validateMovableListRefs(records: readonly HistoryRecord[]): void {
    for (const { change } of records) {
      let causalVersion: CausalVersion | undefined;
      for (const operation of change.operations) {
        const content = operation.content;
        if (content.type !== "movable-list-move" && content.type !== "movable-list-set") {
          continue;
        }
        causalVersion ??= this.#causalVersionAt(change.dependencies);
        const opId = { peer: change.id.peer, counter: operation.counter };
        const lamport = change.lamport + (operation.counter - change.id.counter);
        if (
          !this.#isMovableElementVisible(
            operation.container,
            opId,
            lamport,
            content.elementId,
            causalVersion,
          )
        ) {
          throw new Error(
            `Movable list op ${opId.counter}@${opId.peer} targets element ` +
              `L${content.elementId.lamport}@${content.elementId.peer}, which is not in the ` +
              "list's causal history",
          );
        }
      }
    }
  }

  #isMovableElementVisible(
    container: CodecContainerId,
    opId: CodecId,
    opLamport: number,
    elementId: { readonly peer: bigint; readonly lamport: number },
    causalVersion: CausalVersion,
  ): boolean {
    if (elementId.lamport >= opLamport) return false;
    let target = this.#idAtLamport(elementId.peer, elementId.lamport);
    const deferred = this.#deferredSnapshotHistory;
    if (target === undefined && deferred !== undefined) {
      // Only the overlay is indexed, so the element comes from the snapshot
      // base. Snapshot state only holds elements inserted into that list, all
      // of them seen by an op that has seen the whole base.
      if (
        this.#snapshotStateHasElement(container, elementId) &&
        deferred.endVersion
          ._codecEntriesUnsorted()
          .every(({ peer, counter }) => counter <= (causalVersion.get(peer) ?? 0))
      ) {
        return true;
      }
      this.#materializeDeferredHistory();
      target = this.#idAtLamport(elementId.peer, elementId.lamport);
    }
    if (target === undefined) return this.#shallowRootHasElement(container, elementId);
    const causal =
      (target.peer === opId.peer && target.counter < opId.counter) ||
      target.counter < (causalVersion.get(target.peer) ?? 0);
    if (!causal) return false;
    const operation = this.#operationAt(target);
    if (operation === undefined) return this.#shallowRootHasElement(container, elementId);
    return (
      operation.content.type === "movable-list-insert" &&
      containerIdsEqual(operation.container, container)
    );
  }

  /**
   * The op ID of `peer`'s op with `lamport`, or undefined when indexed history
   * lacks it. Deferred snapshot history is not indexed.
   */
  #idAtLamport(peer: bigint, lamport: number): CodecId | undefined {
    const record = this.#recordAtLamport(peer, lamport);
    if (record === undefined) return undefined;
    const offset = lamport - record.change.lamport;
    return offset < changeLength(record.change)
      ? { peer, counter: record.change.id.counter + offset }
      : undefined;
  }

  #snapshotStateHasElement(
    id: CodecContainerId,
    elementId: { readonly peer: bigint; readonly lamport: number },
  ): boolean {
    const container = this.#containers.get(this.#containerKey(id));
    if (!(container instanceof LoroMovableList)) return false;
    this._ensureContainerHydrated(container);
    return container._state.element(elementId.peer, elementId.lamport) !== undefined;
  }

  /** Rust's `shallow_root_has_movable_list_elem`. */
  #shallowRootHasElement(
    container: CodecContainerId,
    elementId: { readonly peer: bigint; readonly lamport: number },
  ): boolean {
    const store = this.#shallowRootStore;
    if (store?.kind !== "sstable") return false;
    const key = formatContainerId(container);
    let elements = shallowRootElements.get(store)?.get(key);
    if (elements === undefined) {
      elements = new Set();
      const entry = store.containers.find(({ id }) => formatContainerId(id) === key);
      const state = entry?.wrapper.state;
      if (state?.kind === CodecContainerType.MovableList) {
        let listIndex = Number(state.items[0]?.invisibleListItems ?? 0n);
        let elementIndex = 0;
        for (let index = 1; index < state.items.length; index += 1) {
          const item = state.items[index]!;
          const listItem = state.listItemIds[listIndex]!;
          const id = item.positionIdEqualsElementId
            ? {
                peerIndex: listItem.peerIndex,
                lamport: listItem.counter + listItem.lamportSub,
              }
            : state.elementIds[elementIndex++]!;
          elements.add(`${state.peers[Number(id.peerIndex)]!}:${id.lamport}`);
          listIndex += 1 + Number(item.invisibleListItems);
        }
      }
      let byContainer = shallowRootElements.get(store);
      if (byContainer === undefined) {
        byContainer = new Map();
        shallowRootElements.set(store, byContainer);
      }
      byContainer.set(key, elements);
    }
    return elements.has(`${elementId.peer}:${elementId.lamport}`);
  }

  #operationAt(id: CodecId): DecodedOperation | undefined {
    const record = this.#recordContaining(id);
    if (record === undefined) return undefined;
    const index = lowerBoundOperation(record.change.operations, id.counter + 1) - 1;
    const operation = record.change.operations[index];
    return operation !== undefined && id.counter < operation.counter + operation.length
      ? operation
      : undefined;
  }

  /**
   * Containers reachable from the root containers in the current state. As in
   * Rust, every mergeable container is a root too: its deterministic ID
   * survives a deleted or replaced marker, and re-ensuring the same kind shows
   * its state again. Tree node metadata is followed for every node, including
   * deleted ones: a retained move can revive a deleted node together with its
   * old metadata. Deleted Map and List children are not followed; re-inserting
   * one creates a new container ID.
   */
  #retainedContainerKeys(): Set<string> {
    const retained = new Set<string>();
    const pending: LoroContainer[] = [];
    const visit = (container: LoroContainer): void => {
      const id = container._codecId;
      if (id === undefined) return;
      const key = this.#containerKey(id);
      if (retained.has(key)) return;
      retained.add(key);
      pending.push(container);
    };
    for (const container of this.#containers.values()) {
      if (container._codecId?.kind === "root") visit(container);
    }
    for (
      let container = pending.pop();
      container !== undefined;
      container = pending.pop()
    ) {
      if (container instanceof LoroMap) {
        for (const record of container._entries.values()) {
          if (!record.deleted && record.value instanceof LoroContainer)
            visit(record.value);
        }
      } else if (container instanceof LoroMovableList) {
        for (const value of container._rawValues()) {
          if (value instanceof LoroContainer) visit(value);
        }
      } else if (container instanceof LoroList) {
        for (const element of container._visibleElements()) {
          if (element.value instanceof LoroContainer) visit(element.value);
        }
      } else if (container instanceof LoroTree) {
        for (const record of container._nodes.values()) visit(record.data);
      }
    }
    return retained;
  }

  #buildStateStore(
    frontiers?: readonly CodecId[],
    retained?: ReadonlySet<string>,
    redaction?: StyleRedaction,
  ): StateSnapshotStore {
    const containers: StateSnapshotContainerEntry[] = [];
    for (const container of this.#containers.values()) {
      const id = container._codecId;
      if (id === undefined) continue;
      const key = this.#containerKey(id);
      if (
        id.kind === "root" &&
        this.#deletedRootContainers.has(formatContainerId(id)) &&
        this.#isClearedForSnapshot(container)
      ) {
        continue;
      }
      // Omit empty mergeable containers from shallowRootState (#1413).
      if (
        frontiers !== undefined &&
        isMergeableContainerId(id) &&
        this.#isClearedForSnapshot(container)
      ) {
        continue;
      }
      if (retained !== undefined && !retained.has(key)) continue;
      const parent = container.parent()?._codecId;
      containers.push({
        id,
        wrapper: {
          containerType: id.containerType,
          depth: BigInt(containerDepth(container)),
          parent,
          state: this.#containerState(container, redaction),
        },
      });
    }
    if (containers.length === 0 && frontiers === undefined) {
      return { kind: "empty" };
    }
    return { kind: "sstable", frontiers, containers };
  }

  #containerState(
    container: LoroContainer,
    redaction?: StyleRedaction,
  ): ContainerStateSnapshot {
    if (container instanceof LoroUnknown) {
      return {
        kind: { kind: "unknown", value: container._unknownType },
        payload: new Uint8Array(),
      };
    }
    if (container instanceof LoroMap) {
      const { values: peers, index: peerIndex } = createBigIntTable();
      const values: [string, EncodedLoroValue][] = [];
      const deletedKeys: string[] = [];
      const metadata: MapStateMetadata[] = [];
      for (const [key, record] of container._entries) {
        if (record.deleted) deletedKeys.push(key);
        else
          values.push([key, this.#encodeSnapshotValue(record.rawValue ?? record.value!)]);
        metadata.push({
          key,
          peerIndex: peerIndex(record.writer.peer),
          lamport: BigInt(record.writer.lamport),
        });
      }
      return { kind: CodecContainerType.Map, values, deletedKeys, peers, metadata };
    }
    if (container instanceof LoroText) {
      const { values: peers, index: peerIndex } = createBigIntTable();
      const visible = container._visibleElements();
      const keys: string[] = [];
      const keyIndices = new Map<string, number>();
      const spans: {
        peerIndex: bigint;
        counter: number;
        lamportSub: number;
        length: number;
      }[] = [];
      const marks: {
        keyIndex: number;
        value: EncodedLoroValue;
        info: number;
      }[] = [];
      // Rust's `encode_snapshot_fast`: text and style anchors in document
      // order. A start anchor is a zero-length span followed by its mark, an
      // end anchor a span of length -1 at the start counter + 1 that keeps the
      // start's lamport offset.
      const text: string[] = [];
      for (const element of visible) {
        const anchor = element.anchor;
        if (anchor !== undefined) {
          const style = anchor.style;
          spans.push({
            peerIndex: peerIndex(style.startId.peer),
            counter: style.startId.counter + (anchor.isEnd ? 1 : 0),
            lamportSub: style.lamport - style.startId.counter,
            length: anchor.isEnd ? -1 : 0,
          });
          if (!anchor.isEnd) {
            marks.push({
              keyIndex: internIndex(keys, keyIndices, style.key),
              value: this.#encodeSnapshotValue(style.value),
              info: style.info,
            });
          }
          continue;
        }
        text.push(element.value);
        const index = peerIndex(element.id.peer);
        const lamportSub = element.lamport - element.id.counter;
        const previous = spans.at(-1);
        if (
          previous !== undefined &&
          previous.length > 0 &&
          previous.peerIndex === index &&
          previous.lamportSub === lamportSub &&
          previous.counter + previous.length === element.id.counter
        ) {
          previous.length += 1;
        } else {
          spans.push({
            peerIndex: index,
            counter: element.id.counter,
            lamportSub,
            length: 1,
          });
        }
      }
      if (redaction !== undefined) redactDeadStyleValues(peers, spans, marks, redaction);
      return {
        kind: CodecContainerType.Text,
        text: text.join(""),
        peers,
        spans,
        keys,
        marks,
      };
    }
    if (container instanceof LoroTree) {
      // Match Rust's `TreeState::_bfs_all_nodes`: emit a parent's children in
      // (fractional index, lamport, peer) order, then recurse into each child;
      // alive nodes first, then the deleted root. Rust's decoder requires each
      // parent's children in that order (loro-dev/loro#1088).
      const records: TreeNodeRecord[] = [];
      const pushSubtrees = (top: readonly TreeNodeRecord[]): void => {
        // Iterative so deep trees cannot overflow the JS stack.
        for (const record of top) records.push(record);
        const stack = [{ children: top, next: 0 }];
        while (stack.length > 0) {
          const frame = stack[stack.length - 1]!;
          if (frame.next === frame.children.length) {
            stack.pop();
            continue;
          }
          const children = container._childrenOf(frame.children[frame.next++]!.id);
          if (children.length === 0) continue;
          for (const record of children) records.push(record);
          stack.push({ children, next: 0 });
        }
      };
      pushSubtrees(container._childrenOf(undefined));
      pushSubtrees(
        [...container._nodes.values()]
          .filter((record) => record.deleted)
          .sort((left, right) => compareWriters(left.writer, right.writer)),
      );
      if (records.length !== container._nodes.size) {
        throw new Error("tree snapshot found nodes unreachable from the root");
      }
      const { values: peers, index: peerIndex } = createBigIntTable();
      // Rust registers every node ID peer before any last-move peer, and stores
      // the fractional-index table sorted.
      for (const record of records) peerIndex(record.id.peer);
      // A deleted node has no position in Rust; it encodes the default index.
      const recordPositions = records.map((record) =>
        record.deleted ? DEFAULT_TREE_POSITION : record.position,
      );
      const positionIndices = new Map<string, number>();
      const positions: Uint8Array[] = [];
      for (const position of [...recordPositions].sort(compareBytes)) {
        const key = bytesToHex(position);
        if (positionIndices.has(key)) continue;
        positionIndices.set(key, positions.length);
        positions.push(position.slice());
      }
      const recordIndices = new Map(
        records.map((record, index) => [idKey(record.id), index] as const),
      );
      return {
        kind: CodecContainerType.Tree,
        peers,
        nodes: records.map((record, index) => ({
          peerIndex: peerIndex(record.id.peer),
          counter: record.id.counter,
          parentIndexPlusTwo: record.deleted
            ? 1n
            : record.parent === undefined
              ? 0n
              : BigInt(recordIndices.get(idKey(record.parent))! + 2),
          lastSetPeerIndex: peerIndex(record.lastMoveId.peer),
          lastSetCounter: record.lastMoveId.counter,
          lastSetLamportSub: record.writer.lamport - record.lastMoveId.counter,
          fractionalIndexIndex: positionIndices.get(bytesToHex(recordPositions[index]!))!,
        })),
        positions,
        reserved: new Uint8Array(),
      };
    }
    if (container instanceof LoroCounter) {
      return container._sum;
    }
    if (container instanceof LoroMovableList) {
      return container._state.encodeSnapshot((value) => this.#encodeSnapshotValue(value));
    }
    if (!(container instanceof LoroList)) {
      throw new TypeError(`unsupported container kind ${container.kind()}`);
    }
    const visible = container._visibleElements();
    const { values: peers, index: peerIndex } = createBigIntTable();
    return {
      kind: CodecContainerType.List,
      values: visible.map((element) => this.#encodeSnapshotValue(element.value)),
      peers,
      ids: visible.map((element) => ({
        peerIndex: peerIndex(element.id.peer),
        counter: element.id.counter,
        lamportSub: element.lamport - element.id.counter,
      })),
    };
  }

  #encodeSnapshotValue(value: RuntimeValue): EncodedLoroValue {
    if (isContainer(value)) {
      if (value._codecId === undefined)
        throw new Error("detached child in attached state");
      return { type: "container", value: value._codecId };
    }
    const primitive = encodePrimitiveValue(value, undefined, true);
    if (primitive !== undefined) return primitive;
    if (Array.isArray(value)) {
      return {
        type: "list",
        value: value.map((item) => this.#encodeSnapshotValue(item)),
      };
    }
    return {
      type: "map",
      value: Object.entries(value as Readonly<Record<string, RuntimeValue>>).map(
        ([key, item]) => [key, this.#encodeSnapshotValue(item)],
      ),
    };
  }

  /**
   * Installs every container state in `store`. With `snapshotVersion`, the
   * version of a snapshot's state, sequence containers are marked for history
   * completion before a transition crosses their snapshot operations. A shallow
   * root state that retained history is replayed onto needs no mark.
   * `shallowRoot` marks the state of a shallow root; MovableList then seeds its
   * root-time winners as history (see context/loro-js-movable-list.md).
   */
  #hydrateState(
    store: StateSnapshotStore,
    snapshotVersion: VersionVector | undefined,
    shallowRoot = false,
  ): void {
    if (this.#importUndo !== undefined) this.#importTouchedState = true;
    if (store.kind !== "sstable") return;
    // The root store keys are formatted here anyway; keep them for the shallow
    // root fallbacks (#shallowRootEntryIndex).
    const rootEntries =
      store === this.#shallowRootStore && this.#shallowRootEntries === undefined
        ? new Map<string, StateSnapshotContainerEntry>()
        : undefined;
    for (const entry of store.containers) {
      rootEntries?.set(this.#getOrCreateContainer(entry.id, undefined, false).id, entry);
    }
    if (rootEntries !== undefined) this.#shallowRootEntries = rootEntries;
    for (const { id, wrapper } of store.containers) {
      const container = this.#getOrCreateContainer(id, undefined, false);
      const parent =
        wrapper.parent === undefined
          ? undefined
          : this.#getOrCreateContainer(wrapper.parent, undefined, false);
      container._attach(this, id, parent);
      container._reset();
    }
    for (const { id, wrapper } of store.containers) {
      const container = this.#getOrCreateContainer(id, undefined, false);
      this.#hydrateContainerState(container, wrapper.state, shallowRoot);
      if (snapshotVersion !== undefined) {
        this.#markSnapshotSequence(container, snapshotVersion);
      }
    }
  }

  #hydrateContainerState(
    container: LoroContainer,
    state: ContainerStateSnapshot,
    shallowRoot = false,
  ): void {
    if (container instanceof LoroMap && state.kind === CodecContainerType.Map) {
      const metadata = new Map(state.metadata.map((item) => [item.key, item]));
      for (const [key, value] of state.values) {
        const item = metadata.get(key)!;
        const rawValue = this.#decodeSnapshotValue(value, container);
        container._applyValue(
          key,
          this.#materializeMapValue(container, key, rawValue, false),
          {
            peer: state.peers[Number(item.peerIndex)]!,
            lamport: Number(item.lamport),
          },
          rawValue,
        );
      }
      for (const key of state.deletedKeys) {
        const item = metadata.get(key)!;
        container._applyDelete(key, {
          peer: state.peers[Number(item.peerIndex)]!,
          lamport: Number(item.lamport),
        });
      }
    } else if (container instanceof LoroText && state.kind === CodecContainerType.Text) {
      // Text state lists text spans and style anchors in document order: a
      // start anchor is a zero-length span with the next mark, an end anchor a
      // span of length -1 at the start anchor's counter + 1.
      const characters = Array.from(state.text);
      const elements: TextElement[] = [];
      const styles = new Map<string, TextStyle>();
      let characterIndex = 0;
      let markIndex = 0;
      for (const span of state.spans) {
        const peer = state.peers[Number(span.peerIndex)]!;
        const lamport = span.counter + span.lamportSub;
        if (span.length === 0) {
          const mark = state.marks[markIndex++]!;
          const style: TextStyle = {
            startId: { peer, counter: span.counter },
            lamport,
            info: mark.info,
            value: this.#decodeSnapshotValue(mark.value),
            key: state.keys[mark.keyIndex]!,
            end: -1,
          };
          styles.set(idKey(style.startId), style);
          elements.push({
            value: "",
            id: { peer, counter: span.counter },
            lamport,
            deleted: false,
            originLeft: undefined,
            originRight: undefined,
            anchor: { style, isEnd: false },
          });
          continue;
        }
        if (span.length === -1) {
          const style = styles.get(idKey({ peer, counter: span.counter - 1 }));
          if (style === undefined) continue;
          elements.push({
            value: "",
            id: { peer, counter: span.counter },
            lamport,
            deleted: false,
            originLeft: undefined,
            originRight: undefined,
            anchor: { style, isEnd: true },
          });
          continue;
        }
        if (span.length < -1) continue;
        for (let offset = 0; offset < span.length; offset += 1) {
          elements.push({
            value: characters[characterIndex++]!,
            id: { peer, counter: span.counter + offset },
            lamport: lamport + offset,
            deleted: false,
            originLeft: undefined,
            originRight: undefined,
          });
        }
      }
      container._appendElements(elements);
    } else if (container instanceof LoroTree && state.kind === CodecContainerType.Tree) {
      const records: TreeNodeRecord[] = [];
      for (let index = 0; index < state.nodes.length; index += 1) {
        const node = state.nodes[index]!;
        const nodeId = {
          peer: state.peers[Number(node.peerIndex)]!,
          counter: node.counter,
        };
        const dataId: CodecContainerId = {
          kind: "normal",
          ...nodeId,
          containerType: CodecContainerType.Map,
        };
        const record: TreeNodeRecord = {
          id: nodeId,
          parent: undefined,
          position: state.positions[node.fractionalIndexIndex]!.slice(),
          deleted: node.parentIndexPlusTwo === 1n,
          writer: {
            peer: state.peers[Number(node.lastSetPeerIndex)]!,
            lamport: node.lastSetCounter + node.lastSetLamportSub,
          },
          lastMoveId: {
            peer: state.peers[Number(node.lastSetPeerIndex)]!,
            counter: node.lastSetCounter,
          },
          data: this.#getOrCreateContainer(dataId, container, false) as LoroMap,
        };
        records.push(record);
      }
      for (let index = 0; index < state.nodes.length; index += 1) {
        const parent = state.nodes[index]!.parentIndexPlusTwo;
        if (parent >= 2n) records[index]!.parent = records[Number(parent - 2n)]!.id;
      }
      for (const record of records) container._setRecord(record);
    } else if (
      container instanceof LoroCounter &&
      state.kind === CodecContainerType.Counter
    ) {
      container._sum = CounterSum.fromState(state);
    } else if (
      container instanceof LoroMovableList &&
      state.kind === CodecContainerType.MovableList
    ) {
      container._state.hydrate(
        state,
        (value) => this.#decodeSnapshotValue(value, container),
        shallowRoot,
      );
    } else if (container instanceof LoroList && state.kind === CodecContainerType.List) {
      container._insertVisible(
        0,
        state.values.map((value) => this.#decodeSnapshotValue(value, container)),
        state.ids.map((item) => ({
          peer: state.peers[Number(item.peerIndex)]!,
          counter: item.counter,
        })),
        state.ids.map((item) => item.counter + item.lamportSub),
      );
    }
  }

  #checkApplyDiffNoUnknownCreation(
    diffBatch: readonly (readonly [ContainerID, Diff | JsonDiff])[],
    order: readonly number[],
    fullState: boolean,
  ): void {
    const hasUnknown = diffBatch.some(([, diff]) => diffContainsUnknownContainer(diff));
    if (!hasUnknown) return;
    const fresh = new Set<ContainerID>();
    const removed = new Map<ContainerID, number>();
    const createdInBatch = new Set<ContainerID>();
    for (let pos = 0; pos < order.length; pos += 1) {
      const [sourceId, diff] = diffBatch[order[pos]!]!;
      const parsedSource = parseContainerId(sourceId);
      if (typeof parsedSource.containerType !== "string") continue;
      if (fresh.has(sourceId)) {
        const checkFreshValue = (value: unknown): void => {
          const cid = diffContainerId(value);
          if (cid === undefined) return;
          const parsed = parseContainerId(cid);
          if (typeof parsed.containerType !== "string") {
            throw unknownContainerCreationError(parsed.containerType.value);
          }
          fresh.add(cid);
        };
        if (diff?.type === "map") {
          for (const value of Object.values(diff.updated ?? {})) checkFreshValue(value);
        } else if (diff?.type === "list") {
          for (const item of diff.diff ?? []) {
            if ("insert" in item) item.insert.forEach(checkFreshValue);
          }
        }
        continue;
      }
      const existing = this.#peekDiffContainer(sourceId);
      const isReachable =
        existing !== undefined
          ? !this._isContainerUnreachable(existing as LoroContainer)
          : parsedSource.kind === "root" && !isMergeableContainerId(parsedSource);
      if (existing !== undefined && !isReachable && !createdInBatch.has(sourceId)) {
        let ancestor: LoroContainer | undefined = existing as LoroContainer;
        let wasRemoved = false;
        while (ancestor !== undefined) {
          if (removed.has(ancestor.id)) {
            wasRemoved = true;
            break;
          }
          ancestor = ancestor.parent();
        }
        if (wasRemoved) continue;
      }
      if (diff?.type === "map") {
        for (const [key, value] of Object.entries(diff.updated ?? {})) {
          if (existing instanceof LoroMap) {
            const old = existing.get(key);
            if (isContainer(old) && !isMergeableContainerId(parseContainerId(old.id))) {
              removed.set(old.id, pos);
            }
          }
          const cid = diffContainerId(value);
          if (cid === undefined) continue;
          const parsed = parseContainerId(cid);
          if (isMergeableContainerId(parsed)) {
            const mergeable = parseMergeableContainerId(parsed);
            const expected =
              mergeable !== undefined
                ? formatContainerId(
                    newMergeableContainerId(parsedSource, key, parsed.containerType),
                  )
                : undefined;
            if (expected !== cid) {
              if (typeof parsed.containerType !== "string") {
                throw unknownContainerCreationError(parsed.containerType.value);
              }
              fresh.add(cid);
            } else if (fullState && typeof parsed.containerType === "string") {
              createdInBatch.add(cid);
            }
          } else {
            if (typeof parsed.containerType !== "string") {
              throw unknownContainerCreationError(parsed.containerType.value);
            }
            fresh.add(cid);
            createdInBatch.add(cid);
          }
        }
      } else if (diff?.type === "list") {
        const movableExisting =
          existing instanceof LoroMovableList
            ? new Set<ContainerID>(
                existing._rawValues().flatMap((v) => (isContainer(v) ? [v.id] : [])),
              )
            : undefined;
        for (const item of diff.diff ?? []) {
          if (!("insert" in item)) continue;
          for (const value of item.insert) {
            const cid = diffContainerId(value);
            if (cid === undefined) continue;
            const parsed = parseContainerId(cid);
            if (
              typeof parsed.containerType !== "string" &&
              !(movableExisting?.has(cid) ?? false)
            ) {
              throw unknownContainerCreationError(parsed.containerType.value);
            }
            if (!movableExisting?.has(cid)) {
              fresh.add(cid);
              createdInBatch.add(cid);
            }
          }
        }
      } else if (diff?.type === "tree") {
        for (const item of diff.diff ?? []) {
          if (item.action === "create") {
            const nodeId = parseTreeId(item.target);
            const metaId = formatContainerId({
              kind: "normal",
              ...nodeId,
              containerType: CodecContainerType.Map,
            });
            fresh.add(metaId);
            createdInBatch.add(metaId);
          }
        }
      }
    }
  }

  #decodeSnapshotValue(value: EncodedLoroValue, parent?: LoroContainer): RuntimeValue {
    switch (value.type) {
      case "null":
      case "bool":
      case "double":
      case "i64":
      case "string":
        return decodePrimitiveLoroValue(value)!;
      case "binary":
        return value.value.slice();
      case "list":
        return value.value.map((item) => this.#decodeSnapshotValue(item));
      case "map":
        return Object.fromEntries(
          value.value.map(([key, item]) => [key, this.#decodeSnapshotValue(item)]),
        );
      case "container":
        return this.#getOrCreateContainer(value.value, parent, false);
    }
  }

  #materializeMapValue(
    parent: LoroMap,
    key: string,
    rawValue: RuntimeValue,
    hydrate = true,
  ): RuntimeValue {
    const parentId = parent._codecId;
    if (parentId === undefined) return rawValue;
    const childType = parseMergeableMarker(parentId, key, rawValue);
    if (childType === undefined) return rawValue;
    return this.#getOrCreateContainer(
      newMergeableContainerId(parentId, key, childType),
      parent,
      hydrate,
    );
  }

  #captureEventValues(records: readonly HistoryRecord[]): Map<string, unknown> {
    const values = new Map<string, unknown>();
    for (const { change } of records) {
      for (const operation of change.operations) {
        const id = this.#containerKey(operation.container);
        if (values.has(id)) continue;
        const container = this.#containers.get(id);
        values.set(
          id,
          container === undefined ? undefined : containerEventValue(container),
        );
      }
    }
    return values;
  }

  #captureContainerEventValues(ids: ReadonlySet<string>): Map<string, unknown> {
    const values = new Map<string, unknown>();
    for (const id of ids) {
      const container = this.#containers.get(id);
      values.set(
        id,
        container === undefined ? undefined : containerEventValue(container),
      );
    }
    return values;
  }

  #captureMapKeys(ids: ReadonlySet<string>): Map<string, Set<string>> {
    const keys = new Map<string, Set<string>>();
    for (const id of ids) {
      const container = this.#containers.get(id);
      if (container instanceof LoroMap) keys.set(id, new Set(container._entries.keys()));
    }
    return keys;
  }

  #emit(
    by: "local" | "import" | "checkout",
    origin: string | undefined,
    from: readonly CodecId[],
    to: readonly CodecId[],
    changed: ReadonlySet<string>,
    beforeValues: ReadonlyMap<string, unknown> = new Map(),
    preparedDiffs: ReadonlyMap<string, Diff> = new Map(),
    localInverse?: LocalInverse,
    undoneBy?: number,
    replyTokenForSubscribers?: number,
  ): void {
    const hasUndo = this.#undoSubscribers.size > 0;
    const hasPublic = this.#subscribers.size > 0 || this.#containerSubscribers.size > 0;
    if (!hasUndo && (changed.size === 0 || !hasPublic)) return;
    if (changed.size === 0 && by !== "checkout") {
      this._recordUnreportedMove(from, to);
      if (!hasUndo) return;
    }
    const normalizedOrigin = origin ?? "";
    const run = (): void => {
      const unreachableCache = new Map<LoroContainer, boolean>();
      const hiddenCaches = new Map<LoroTree, Map<string, boolean>>();
      const isUnreachable = (container: LoroContainer): boolean => {
        const path: LoroContainer[] = [];
        let result: boolean | undefined;
        let last: LoroContainer = container;
        for (
          let current: LoroContainer | undefined = container;
          current !== undefined;
          current = current.parent()
        ) {
          const cached = unreachableCache.get(current);
          if (cached !== undefined) {
            result = cached;
            break;
          }
          last = current;
          if (this._isContainerDeleted(current)) {
            result = true;
            break;
          }
          const binding = current._parentLink?.binding;
          const parent = current.parent();
          if (binding?.kind === "tree" && parent instanceof LoroTree) {
            const hiddenCache = getOrCreate(hiddenCaches, parent, () => new Map());
            if (this.#isTreeRecordHidden(parent, binding.record, hiddenCache)) {
              result = true;
              break;
            }
          }
          path.push(current);
        }
        if (result === undefined) {
          result =
            last._codecId === undefined ||
            last._codecId.kind !== "root" ||
            isMergeableContainerId(last._codecId);
        }
        for (const node of path) unreachableCache.set(node, result);
        return result;
      };
      const changesForUndo = new UndoDiffBatch();
      let entries: (readonly [ContainerID, Diff])[] = [];
      for (const id of changed) {
        const container = this.#containers.get(id);
        if (container === undefined || container instanceof LoroUnknown) continue;
        const diff = stripUnknownFromDiff(
          preparedDiffs.get(id) ?? containerDiff(container, beforeValues.get(id)),
        );
        if (isEmptyContainerDiff(diff)) continue;
        const unreachable = isUnreachable(container);
        if (hasUndo) {
          const recovery = unreachable
            ? this.#containerRecovery(id as ContainerID)
            : ContainerRecovery.Live;
          if (recovery !== ContainerRecovery.Recreated) {
            const undoDiff = this.#publicDiffToUndoDiff(
              false,
              diff,
              container,
              undefined,
              undefined,
              new Map(),
            );
            if (undoDiff !== undefined) {
              changesForUndo.upsert(id as ContainerID, undoDiff);
              if (recovery === ContainerRecovery.Movable) {
                (changesForUndo.originalOnly ??= new Set()).add(id as ContainerID);
              }
            }
          }
        }
        if (!unreachable) {
          entries.push([id as ContainerID, diff]);
        }
      }
      // As in Rust, an import or checkout reports the whole state of a
      // container it makes reachable again, such as a re-activated mergeable
      // child; a local event reports only the ops of the commit.
      if (by !== "local" && entries.length > 0) {
        const kept = hasUndo ? new Map<ContainerID, Diff | undefined>() : undefined;
        entries = this.#completeDiffEntries(
          entries,
          this.#causalVersionForKnownFrontiers(from),
          false,
          true,
          kept,
        );
        for (const [id, change] of kept ?? []) {
          if (change === undefined) (changesForUndo.returned ??= new Set()).add(id);
        }
      }
      const events: LoroEvent[] = entries
        .map(([target, diff]) => {
          const path = containerPath(this.#containers.get(target)!);
          return {
            target,
            diff,
            path,
          };
        })
        .sort((left, right) => left.path.length - right.path.length);
      const base = {
        by,
        origin: normalizedOrigin,
        events,
        from: from.map(formatOpId),
        to: to.map(formatOpId),
      } satisfies LoroEventBatch;
      let firstError: unknown;
      let hasError = false;
      const capture = (fn: () => void): void => {
        try {
          fn();
        } catch (error) {
          if (!hasError) {
            firstError = error;
            hasError = true;
          }
        }
      };
      if (events.length === 0) {
        this._recordUnreportedMove(from, to);
        // As in Rust, undo managers hear only of checkouts that change something:
        // one clears their stacks.
        if (by === "checkout" && changesForUndo.recordsNothing) return;
      }
      // Deliver undo subscribers BEFORE container & document subscribers (matching Rust).
      if (hasUndo) {
        const undoEvent: InternalUndoEvent = {
          by,
          origin: normalizedOrigin,
          stateFrom: from,
          to,
          changesForUndo,
          publicEvent: events.length > 0 ? base : undefined,
          localInverse,
          undoneBy,
          nextCounter: this._getCounterEnd(this.#peer),
          peer: peerIdToString(this.#peer),
        };
        for (const listener of [...this.#undoSubscribers]) {
          capture(() => listener(undoEvent));
        }
      }
      if (events.length === 0) {
        if (hasError) throw firstError;
        return;
      }
      // Deliver container subscribers before root subscribers (matching Rust).
      const relevantByTarget = new Map<string, LoroEvent[]>();
      for (const event of events) {
        let current = this.#containers.get(event.target);
        while (current !== undefined) {
          const target = current.id;
          if (this.#containerSubscribers.has(target)) {
            getOrCreate(relevantByTarget, target, () => []).push(event);
          }
          current = current.parent();
        }
      }
      const prevReplyToken = this.#activeUndoReplyToken;
      if (replyTokenForSubscribers !== undefined) {
        this.#activeUndoReplyToken = replyTokenForSubscribers;
      }
      try {
        for (const [target, relevant] of relevantByTarget) {
          const listeners = this.#containerSubscribers.get(target);
          if (listeners === undefined) continue;
          const batch = {
            ...base,
            currentTarget: target as ContainerID,
            events: relevant,
          };
          for (const listener of [...listeners]) {
            capture(() => listener(batch));
          }
        }
        for (const listener of [...this.#subscribers]) {
          capture(() => listener(base));
        }
      } finally {
        this.#activeUndoReplyToken = prevReplyToken;
      }
      if (hasError) throw firstError;
    };

    if (this.#emitting) {
      this.#emitQueue.push(run);
      return;
    }
    this.#emitting = true;
    let firstError: unknown;
    let hasError = false;
    try {
      try {
        run();
      } catch (error) {
        firstError = error;
        hasError = true;
      }
      while (this.#emitQueue.length > 0) {
        const next = this.#emitQueue.shift()!;
        try {
          next();
        } catch (error) {
          if (!hasError) {
            firstError = error;
            hasError = true;
          }
        }
      }
    } finally {
      this.#emitting = false;
    }
    if (hasError) throw firstError;
  }

  #hasEventSubscribers(): boolean {
    return (
      this.#subscribers.size > 0 ||
      this.#containerSubscribers.size > 0 ||
      this.#undoSubscribers.size > 0
    );
  }
}

export class ChangeModifier {
  readonly #options: MutableCommitOptions;

  constructor(options: MutableCommitOptions) {
    this.#options = options;
  }

  free(): void {}

  setMessage(message: string): this {
    this.#options.message = message;
    return this;
  }

  setTimestamp(timestamp: number): this {
    if (!Number.isFinite(timestamp)) throw new TypeError("timestamp must be finite");
    this.#options.timestamp = timestamp;
    return this;
  }
}

export class Loro<
  T extends Record<string, Container> = Record<string, Container>,
> extends LoroDoc<T> {}

export function callPendingEvents(): void {}

export function LORO_VERSION(): string {
  return packageMetadata.version;
}

function dedupeFrontiers(frontiers: readonly CodecId[]): CodecId[] {
  const best = new Map<bigint, CodecId>();
  for (const id of frontiers) {
    const current = best.get(id.peer);
    if (current === undefined || id.counter > current.counter) {
      best.set(id.peer, id);
    }
  }
  return [...best.values()].sort(compareIds);
}

export function encodeFrontiers(frontiers: Frontiers): Uint8Array {
  return encodePostcardFrontiers(dedupeFrontiers(frontiers.map(parseOpId)));
}

export function decodeFrontiers(bytes: Uint8Array): Frontiers {
  return dedupeFrontiers(decodePostcardFrontiers(bytes)).map(formatOpId);
}

export function setDebug(): void {}

export function decodeImportBlobMeta(
  blob: Uint8Array,
  checkChecksum = false,
): ImportBlobMetadata {
  const parsed = decodeDocument(blob, { checkChecksum });
  if (parsed.mode === EncodeMode.FastUpdates) {
    const records = decodeFastUpdatesBody(parsed.body).flatMap(decodeHistoryRecordBlock);
    const startVersion = new VersionVector();
    const endVersion = new VersionVector();
    const startTimestamp = records.length === 0 ? 0n : records[0]!.change.timestamp;
    const endTimestamp =
      records.length === 0 ? 0n : records[records.length - 1]!.change.timestamp;
    for (const { change } of records) {
      const currentStart = startVersion.get(change.id.peer);
      if (currentStart === undefined || change.id.counter < currentStart) {
        startVersion.set(change.id.peer, change.id.counter);
      }
      const end = change.id.counter + changeLength(change);
      if (end > (endVersion.get(change.id.peer) ?? 0)) {
        endVersion.set(change.id.peer, end);
      }
    }
    const startFrontiers = new Map<string, CodecId>();
    for (const { change } of records) {
      for (const dependency of change.dependencies) {
        const start = startVersion.get(dependency.peer);
        if (
          (start !== undefined && start > dependency.counter) ||
          (start === undefined && endVersion.get(dependency.peer) === undefined)
        ) {
          startFrontiers.set(idKey(dependency), dependency);
        }
      }
    }
    return {
      partialStartVersionVector: startVersion,
      partialEndVersionVector: endVersion,
      startFrontiers: [...startFrontiers.values()].map(formatOpId),
      startTimestamp: Number(startTimestamp),
      endTimestamp: Number(endTimestamp),
      mode: "update",
      changeNum: records.length,
    };
  }

  const snapshot = decodeFastSnapshotBody(parsed.body);
  const {
    startVersion = new VersionVector(),
    endVersion = new VersionVector(),
    startFrontiers = [],
    endFrontiers = [],
    records,
  } = parseOplogSstable(decodeSstable(snapshot.oplog, { checkChecksum }), {
    decodeRecords: true,
    decodeEndFrontiers: true,
  });
  if (endVersion.length() === 0) {
    for (const { change } of records) {
      const end = change.id.counter + changeLength(change);
      if (end > (endVersion.get(change.id.peer) ?? 0))
        endVersion.set(change.id.peer, end);
    }
  }
  const timestampAt = (frontiers: readonly CodecId[]): number => {
    const targetByPeer = new Map(frontiers.map((id) => [id.peer, id] as const));
    let timestamp = 0;
    for (const { change } of records) {
      const frontier = targetByPeer.get(change.id.peer);
      if (frontier === undefined) continue;
      const end = change.id.counter + changeLength(change);
      if (frontier.counter >= change.id.counter && frontier.counter < end) {
        timestamp = Math.max(timestamp, Number(change.timestamp));
      }
    }
    return timestamp;
  };
  let latestRecord: HistoryRecord | undefined;
  for (const record of records) {
    if (latestRecord === undefined || compareHistoryRecords(latestRecord, record) < 0) {
      latestRecord = record;
    }
  }
  return {
    partialStartVersionVector: startVersion,
    partialEndVersionVector: endVersion,
    startFrontiers: startFrontiers.map(formatOpId),
    startTimestamp: timestampAt(startFrontiers),
    endTimestamp:
      timestampAt(endFrontiers) || Number(latestRecord?.change.timestamp ?? 0n),
    mode: snapshot.shallowRootState.length > 0 ? "shallow-snapshot" : "snapshot",
    changeNum: records.length,
  };
}

function decodeHistoryRecordBlock(bytes: Uint8Array): HistoryRecord[] {
  const block = decodeChangeBlock(bytes);
  return block.changes.map((change) => ({ change, keys: block.keys }));
}

function assertChangeBlockKey(
  records: readonly HistoryRecord[],
  expected: CodecId,
  requireNonEmpty = false,
): void {
  if (
    records[0] === undefined ? requireNonEmpty : !idsEqual(records[0].change.id, expected)
  ) {
    throw new Error("snapshot change key does not match its block");
  }
}

function readValidatedChangeBlock(
  entry: SstableEntry,
  expected = decodeChangeBlockKey(entry.key),
  requireNonEmpty = false,
): HistoryRecord[] {
  const records = decodeHistoryRecordBlock(entry.value);
  assertChangeBlockKey(records, expected, requireNonEmpty);
  return records;
}

function parseOplogSstable(
  entries: readonly SstableEntry[],
  options: {
    readonly decodeRecords?: boolean;
    readonly validateKeys?: boolean;
    readonly decodeEndFrontiers?: boolean;
  } = {},
): {
  readonly startVersion: VersionVector | undefined;
  readonly startFrontiers: CodecId[] | undefined;
  readonly endVersion: VersionVector | undefined;
  readonly endFrontiers: CodecId[] | undefined;
  readonly records: HistoryRecord[];
} {
  let startVersion: VersionVector | undefined;
  let startFrontiers: CodecId[] | undefined;
  let endVersion: VersionVector | undefined;
  let endFrontiers: CodecId[] | undefined;
  const records: HistoryRecord[] = [];
  for (const entry of entries) {
    if (bytesEqual(entry.key, VERSION_KEY)) {
      endVersion = versionVectorFromCodec(decodePostcardVersionVector(entry.value));
    } else if (options.decodeEndFrontiers && bytesEqual(entry.key, FRONTIERS_KEY)) {
      endFrontiers = decodePostcardFrontiers(entry.value);
    } else if (bytesEqual(entry.key, START_VERSION_KEY)) {
      startVersion = versionVectorFromCodec(decodePostcardVersionVector(entry.value));
    } else if (bytesEqual(entry.key, START_FRONTIERS_KEY)) {
      startFrontiers = decodePostcardFrontiers(entry.value);
    } else if (options.decodeRecords && entry.key.length === 12) {
      records.push(
        ...(options.validateKeys
          ? readValidatedChangeBlock(entry)
          : decodeHistoryRecordBlock(entry.value)),
      );
    }
  }
  return { startVersion, startFrontiers, endVersion, endFrontiers, records };
}

interface ShallowRootMetadata {
  readonly rootStore: StateSnapshotStore;
  readonly startVersion: VersionVector;
  readonly rootVersion: VersionVector;
  readonly rootFrontiers: CodecId[];
}

function decodeShallowRootMetadata(
  shallowRootState: Uint8Array,
  encodedStartVersion: VersionVector | undefined,
  encodedStartFrontiers: readonly CodecId[] | undefined,
  validateFrontiers: boolean,
): ShallowRootMetadata {
  const rootStore = decodeStateSnapshotStore(shallowRootState);
  if (rootStore.kind !== "sstable") {
    throw new Error("shallow snapshot root state must be an SSTable");
  }
  if (
    validateFrontiers &&
    rootStore.frontiers !== undefined &&
    encodedStartFrontiers !== undefined &&
    !codecFrontierSetsEqual(rootStore.frontiers, encodedStartFrontiers)
  ) {
    throw new Error("shallow snapshot start frontiers do not match root state");
  }
  const startFrontiers = encodedStartFrontiers ?? rootStore.frontiers ?? [];
  const startVersion = encodedStartVersion ?? new VersionVector();
  const rootVersion = startVersion.clone();
  for (const frontier of startFrontiers) {
    rootVersion.set(frontier.peer, frontier.counter + 1);
  }
  return {
    rootStore,
    startVersion,
    rootVersion,
    rootFrontiers: startFrontiers.map((id) => ({ ...id })),
  };
}

function encodeRecordBlock(record: HistoryRecord): Uint8Array {
  return encodeChangeBlock({
    peers: [record.change.id.peer],
    keys: record.keys,
    containers: [],
    positions: [],
    changes: [record.change],
  });
}

function encodeRecordEntry(record: HistoryRecord): SstableEntry {
  return {
    key: encodeChangeBlockKey(record.change.id),
    value: encodeRecordBlock(record),
  };
}

interface EncodedState {
  readonly bytes: Uint8Array;
  readonly counters: SnapshotCounters;
}

function encodeSnapshotState(store: StateSnapshotStore): EncodedState {
  return {
    bytes: encodeStateSnapshotStore(store, { compression: "auto" }),
    counters: new SnapshotCounters(store),
  };
}

function encodeFastSnapshotDocument(
  historyEntries: SstableEntry[],
  latestVersion: VersionVector,
  latestFrontiers: readonly CodecId[],
  state: EncodedState,
  shallowRootState?: EncodedState,
): Uint8Array {
  historyEntries.push(
    {
      key: VERSION_KEY,
      value: encodePostcardVersionVector(latestVersion.codecEntries()),
    },
    {
      key: FRONTIERS_KEY,
      value: encodePostcardFrontiers(latestFrontiers),
    },
  );
  state.counters.write(historyEntries, shallowRootState?.counters);
  return encodeDocument(
    EncodeMode.FastSnapshot,
    encodeFastSnapshotBody({
      oplog: encodeSstable(historyEntries, { compression: "auto" }),
      state: state.bytes,
      shallowRootState: shallowRootState?.bytes ?? new Uint8Array(),
    }),
  );
}

function insertListDiffValue(
  list: LoroList,
  position: number,
  value: unknown,
  containerRemap: Map<ContainerID, Container>,
): void {
  const sourceChildId = diffContainerId(value);
  if (sourceChildId === undefined) {
    list.insert(position, value);
    return;
  }
  const parsed = parseContainerId(sourceChildId);
  if (parsed.kind === "root") {
    throw new TypeError("a root container cannot be inserted as a child");
  }
  const child = createContainer(codecTypeToPublic(parsed.containerType)) as Container;
  containerRemap.set(sourceChildId, list.insertContainer(position, child));
}

function textElementAttributes(
  text: LoroText,
  element: TextElement,
): Record<string, Value> {
  return Object.fromEntries(
    [...text._attributesAt(element)].map(([key, value]) => [
      key,
      runtimeValueToJson(value) as Value,
    ]),
  );
}

function createBigIntTable(): {
  readonly values: bigint[];
  readonly index: (value: bigint) => bigint;
} {
  const values: bigint[] = [];
  const indices = new Map<bigint, number>();
  return { values, index: (value) => BigInt(internIndex(values, indices, value)) };
}

function versionVectorFromCodec(ids: readonly CodecId[]): VersionVector {
  return new VersionVector(
    new Map(ids.map((id) => [peerIdToString(id.peer), id.counter])),
  );
}

function diffContainerId(value: unknown): ContainerID | undefined {
  if (isContainer(value)) return value.id;
  if (typeof value !== "string" || !value.startsWith("🦜:")) return undefined;
  const id = value.slice("🦜:".length);
  return isContainerId(id) ? (id as ContainerID) : undefined;
}

function diffKindMismatch(container: Container, diffType: Diff["type"]): TypeError {
  return new TypeError(
    `cannot apply a ${diffType} diff to a ${container.kind()} container`,
  );
}

function createContainer(type: ContainerType): LoroContainer {
  switch (type) {
    case "Map":
      return new LoroMap();
    case "List":
      return new LoroList();
    case "Text":
      return new LoroText();
    case "Tree":
      return new LoroTree();
    case "MovableList":
      return new LoroMovableList();
    case "Counter":
      return new LoroCounter();
  }
}

function idKey(id: CodecId): string {
  return `${id.peer}:${id.counter}`;
}
function frontierSetsEqual(left: Frontiers, right: Frontiers): boolean {
  if (left.length !== right.length) return false;
  const rightIds = new Set(right.map((id) => idKey(parseOpId(id))));
  return left.every((id) => rightIds.has(idKey(parseOpId(id))));
}
function codecFrontierSetsEqual(
  left: readonly CodecId[],
  right: readonly CodecId[],
): boolean {
  if (left.length !== right.length) return false;
  const rightIds = new Set(right.map(idKey));
  return left.every((id) => rightIds.has(idKey(id)));
}
const changeLengthCache = new WeakMap<DecodedChange, number>();
function changeLength(change: DecodedChange): number {
  const cached = changeLengthCache.get(change);
  if (cached !== undefined) return cached;
  const length = change.operations.reduce((sum, operation) => sum + operation.length, 0);
  changeLengthCache.set(change, length);
  return length;
}

function changedContainerIds(records: readonly HistoryRecord[]): Set<string> {
  return new Set(
    records.flatMap(({ change }) =>
      change.operations.map((operation) => formatContainerId(operation.container)),
    ),
  );
}

/**
 * Rust's `shallow_since_vv` keeps a zero entry for a root at a peer's first op;
 * without it Rust treats the imported document as not shallow at all.
 */
function shallowStartEntries(
  startVersion: VersionVector,
  startFrontiers: readonly CodecId[],
): { peer: bigint; counter: number }[] {
  const entries = startVersion.codecEntries();
  for (const frontier of startFrontiers) {
    if (!entries.some(({ peer }) => peer === frontier.peer)) {
      entries.push({ peer: frontier.peer, counter: 0 });
    }
  }
  return entries.sort((left, right) =>
    left.peer < right.peer ? -1 : left.peer > right.peer ? 1 : 0,
  );
}

function movableTransitionOp(
  change: DecodedChange,
  operation: DecodedOperation,
): MovableTransitionOp {
  const content = operation.content;
  const id = { peer: change.id.peer, counter: operation.counter };
  switch (content.type) {
    case "movable-list-insert":
      return {
        type: "insert",
        id,
        lamport: change.lamport + (operation.counter - change.id.counter),
        length: operation.length,
      };
    case "movable-list-delete":
      return { type: "delete", id, length: operation.length };
    case "movable-list-move":
      return { type: "move", id, elementId: content.elementId };
    case "movable-list-set":
      return { type: "set", id, elementId: content.elementId };
    default:
      throw new Error(`${content.type} is not a movable-list operation`);
  }
}

/** Element IDs of each MovableList in a shallow root store, built on first use. */
const shallowRootElements = new WeakMap<object, Map<string, Set<string>>>();

function hasMaterializedSequenceInsertions(
  records: readonly HistoryRecord[],
  containers: ReadonlyMap<string, LoroContainer>,
): boolean {
  for (const { change } of records) {
    for (const operation of change.operations) {
      const content = operation.content;
      // Style anchors are sequence elements too (text-mark and text-mark-end).
      if (
        content.type !== "text-insert" &&
        content.type !== "text-mark" &&
        content.type !== "text-mark-end" &&
        content.type !== "list-insert" &&
        content.type !== "movable-list-insert" &&
        // A move places its element at a new position with its own id.
        content.type !== "movable-list-move"
      ) {
        continue;
      }
      const container = containers.get(formatContainerId(operation.container));
      const id = { peer: change.id.peer, counter: operation.counter };
      if (
        container instanceof LoroMovableList
          ? container._state.positions.findById(id) !== undefined
          : (container instanceof LoroText || container instanceof LoroList) &&
            container._sequence.findById(id) !== undefined
      ) {
        return true;
      }
    }
  }
  return false;
}

function canMergeChanges(
  left: DecodedChange,
  right: DecodedChange,
  interval: bigint,
): boolean {
  return (
    right.id.peer === left.id.peer &&
    right.id.counter === left.id.counter + changeLength(left) &&
    right.dependencies.length === 1 &&
    right.dependencies[0]!.peer === left.id.peer &&
    right.timestamp - left.timestamp <= interval &&
    right.message === left.message
  );
}

function appendHistoryRecord(
  left: HistoryRecord,
  right: HistoryRecord,
  leftLength: number,
): HistoryRecord {
  let keyIndices = left.keyIndices;
  let keys: string[];
  if (keyIndices === undefined) {
    keys = [...left.keys];
    keyIndices = new Map<string, number>();
    for (const [index, key] of keys.entries()) {
      if (!keyIndices.has(key)) keyIndices.set(key, index);
    }
    left.keys = keys;
    left.keyIndices = keyIndices;
  } else {
    keys = left.keys as string[];
  }
  const remappedKeyIndices = right.keys.map((key) => internIndex(keys, keyIndices, key));

  const appendedOperations = right.change.operations.map((operation) =>
    remapOperationKeys(operation, remappedKeyIndices),
  );
  const mergedOperations = left.change.operations as DecodedOperation[];
  for (const operation of appendedOperations) mergedOperations.push(operation);
  const rightLength = changeLength(right.change);
  changeLengthCache.set(left.change, leftLength + rightLength);

  const appended = {
    keys,
    change: {
      ...right.change,
      timestamp: left.change.timestamp,
      message: left.change.message,
      operations: appendedOperations,
    },
  };
  changeLengthCache.set(appended.change, rightLength);
  return appended;
}

function cloneHistoryRecord(record: HistoryRecord): HistoryRecord {
  return {
    keys: record.keys,
    change: { ...record.change, operations: [...record.change.operations] },
  };
}

function appendToTrailingListInsert(
  operations: DecodedOperation[],
  operation: DecodedOperation,
): boolean {
  const content = operation.content;
  if (
    content.type !== "text-insert" &&
    content.type !== "list-insert" &&
    content.type !== "movable-list-insert"
  ) {
    return false;
  }
  const previousIndex = operations.length - 1;
  const previous = operations[previousIndex];
  if (
    previous === undefined ||
    previous.content.type !== content.type ||
    !containerIdsEqual(previous.container, operation.container) ||
    previous.counter + previous.length !== operation.counter ||
    previous.content.position + previous.length !== content.position
  ) {
    return false;
  }
  let mergedContent: DecodedOperationContent;
  if (previous.content.type === "text-insert" && content.type === "text-insert") {
    // Rust merges a text insert that continues the previous one in the change.
    mergedContent = {
      ...previous.content,
      value: previous.content.value + content.value,
    };
  } else if (
    (previous.content.type === "list-insert" ||
      previous.content.type === "movable-list-insert") &&
    content.type !== "text-insert"
  ) {
    const values = previous.content.values as ChangeLoroValue[];
    for (const value of content.values) values.push(value);
    mergedContent = { ...previous.content, values };
  } else {
    return false;
  }
  operations[previousIndex] = {
    ...previous,
    length: previous.length + operation.length,
    content: mergedContent,
  };
  return true;
}

// Key indices inside nested values belong to the input block's table. Build
// only the entries this pending record uses, without scanning the shared table
// once per change. The codec registers named Map/Text keys and root names itself.
function compactPendingRecordKeys(record: HistoryRecord): HistoryRecord {
  if (
    record.change.operations.some(
      ({ container, content }) =>
        content.type === "future" &&
        !(
          container.containerType === CodecContainerType.Counter &&
          content.property === 0 &&
          (content.value.type === "double" ||
            content.value.type === "i64" ||
            content.value.type === "delta-int")
        ),
    )
  ) {
    // Future operation properties/value bytes can refer to their original table
    // in ways this runtime cannot interpret. Preserve it rather than guess.
    return record;
  }
  const keys: string[] = [];
  const keyIndices = new Map<string, number>();
  const remap = (index: number): number | undefined => {
    const key = record.keys[index];
    return key === undefined ? undefined : internIndex(keys, keyIndices, key);
  };
  const operations = record.change.operations.map((operation) =>
    remapOperationKeys(operation, remap),
  );
  return { keys, change: { ...record.change, operations } };
}

type KeyIndexRemap = readonly number[] | ((index: number) => number | undefined);

function remapOperationKeys(
  operation: DecodedOperation,
  remap: KeyIndexRemap,
): DecodedOperation {
  const content = operation.content;
  switch (content.type) {
    case "map-insert":
    case "text-mark":
    case "movable-list-set":
      return {
        ...operation,
        content: { ...content, value: remapLoroValueKeys(content.value, remap) },
      };
    case "list-insert":
    case "movable-list-insert":
      return {
        ...operation,
        content: {
          ...content,
          values: content.values.map((value) => remapLoroValueKeys(value, remap)),
        },
      };
    case "future":
      return {
        ...operation,
        content: { ...content, value: remapChangeValueKeys(content.value, remap) },
      };
    default:
      return operation;
  }
}

function remapChangeValueKeys(value: ChangeValue, remap: KeyIndexRemap): ChangeValue {
  switch (value.type) {
    case "loro-value":
      return { ...value, value: remapLoroValueKeys(value.value, remap) };
    case "mark-start":
      return {
        ...value,
        keyIndex: remapKeyIndex(value.keyIndex, remap),
        value: remapLoroValueKeys(value.value, remap),
      };
    case "list-set":
      return { ...value, value: remapLoroValueKeys(value.value, remap) };
    default:
      return value;
  }
}

function remapLoroValueKeys(
  value: ChangeLoroValue,
  remap: KeyIndexRemap,
): ChangeLoroValue {
  if (value.type === "list") {
    return {
      ...value,
      value: value.value.map((item) => remapLoroValueKeys(item, remap)),
    };
  }
  if (value.type === "map") {
    return {
      ...value,
      value: value.value.map(([keyIndex, item]): readonly [bigint, ChangeLoroValue] => [
        remapKeyIndex(keyIndex, remap),
        remapLoroValueKeys(item, remap),
      ]),
    };
  }
  return value;
}

function remapKeyIndex(keyIndex: bigint, remap: KeyIndexRemap): bigint {
  if (keyIndex < 0n || keyIndex > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new Error("change value map key index is out of range");
  }
  const mapped =
    typeof remap === "function" ? remap(Number(keyIndex)) : remap[Number(keyIndex)];
  if (mapped === undefined) {
    throw new Error("change value map key index is out of range");
  }
  return BigInt(mapped);
}

const I64_MAX = 0x7fff_ffff_ffff_ffffn;
const I64_MIN = -0x8000_0000_0000_0000n;

function numberToI64(value: number): bigint {
  if (Number.isNaN(value)) return 0n;
  if (value >= Number(I64_MAX)) return I64_MAX;
  if (value <= Number(I64_MIN)) return I64_MIN;
  return BigInt(Math.trunc(value));
}

function maxBigInt(left: bigint, right: bigint): bigint {
  return left >= right ? left : right;
}

function pushSlicedRecord(
  out: HistoryRecord[],
  record: HistoryRecord,
  rangeStart: number,
  rangeEnd: number,
): boolean {
  const changeStart = record.change.id.counter;
  if (changeStart >= rangeEnd) return false;
  const length = changeLength(record.change);
  const start = Math.max(0, rangeStart - changeStart);
  const end = Math.min(length, rangeEnd - changeStart);
  if (start < end) {
    out.push(
      start === 0 && end === length
        ? record
        : { ...record, change: sliceChange(record.change, start, end) },
    );
  }
  return true;
}

function pushPeerRecordsInRange(
  out: HistoryRecord[],
  records: readonly HistoryRecord[],
  rangeStart: number,
  rangeEnd: number,
): void {
  let index = Math.max(0, lowerBoundHistory(records, rangeStart + 1) - 1);
  for (; index < records.length; index += 1) {
    if (!pushSlicedRecord(out, records[index]!, rangeStart, rangeEnd)) break;
  }
}

function sliceRecordToVersionRange(
  record: HistoryRecord,
  fromVersion: VersionVector,
  toVersion: VersionVector,
): HistoryRecord | undefined {
  const { change } = record;
  const length = changeLength(change);
  const start = Math.max(0, (fromVersion.get(change.id.peer) ?? 0) - change.id.counter);
  const end = Math.min(length, (toVersion.get(change.id.peer) ?? 0) - change.id.counter);
  if (start >= end) return undefined;
  return start === 0 && end === length
    ? record
    : { ...record, change: sliceChange(change, start, end) };
}

function sliceChange(change: DecodedChange, from: number, to: number): DecodedChange {
  const totalLength = changeLength(change);
  if (
    !Number.isSafeInteger(from) ||
    !Number.isSafeInteger(to) ||
    from < 0 ||
    from >= to ||
    to > totalLength
  ) {
    throw new RangeError("change slice is out of range");
  }

  const operations: DecodedOperation[] = [];
  let offset = 0;
  for (const operation of change.operations) {
    const operationStart = offset;
    const operationEnd = offset + operation.length;
    offset = operationEnd;
    if (operationEnd <= from) continue;
    if (operationStart >= to) break;
    const sliceFrom = Math.max(0, from - operationStart);
    const sliceTo = Math.min(operation.length, to - operationStart);
    if (sliceFrom === 0 && sliceTo === operation.length) {
      operations.push(operation);
    } else {
      operations.push(sliceOperation(operation, sliceFrom, sliceTo));
    }
  }
  return {
    ...change,
    id: { peer: change.id.peer, counter: change.id.counter + from },
    lamport: change.lamport + from,
    dependencies:
      from === 0
        ? change.dependencies
        : [{ peer: change.id.peer, counter: change.id.counter + from - 1 }],
    operations,
  };
}

function slicePendingChange(change: DecodedChange, from: number): DecodedChange {
  if (from === 0) return change;
  const sliced = sliceChange(change, from, changeLength(change));
  // A pending change's original dependencies may still be missing. The own-peer
  // predecessor alone does not prove those dependencies are available.
  return {
    ...sliced,
    dependencies: [
      ...change.dependencies.filter((dependency) => dependency.peer !== change.id.peer),
      ...sliced.dependencies,
    ],
  };
}

function sliceOperation(
  operation: DecodedOperation,
  from: number,
  to: number,
): DecodedOperation {
  if (from < 0 || from >= to || to > operation.length) {
    throw new RangeError("partial operation length is out of range");
  }
  const length = to - from;
  const content = operation.content;
  switch (content.type) {
    case "text-insert":
      return {
        ...operation,
        counter: operation.counter + from,
        length,
        content: {
          ...content,
          position: content.position + from,
          value: sliceUnicodeScalars(content.value, from, to, operation.length),
        },
      };
    case "list-insert":
    case "movable-list-insert":
      return {
        ...operation,
        counter: operation.counter + from,
        length,
        content: {
          ...content,
          position: content.position + from,
          values: content.values.slice(from, to),
        },
      };
    case "text-delete":
    case "list-delete":
    case "movable-list-delete": {
      const signedLength = Number(content.length);
      const positive = signedLength >= 0;
      return {
        ...operation,
        counter: operation.counter + from,
        length,
        content: {
          ...content,
          position: positive ? content.position : content.position - from,
          length: BigInt(positive ? length : -length),
          startId: {
            peer: content.startId.peer,
            counter: content.startId.counter + (positive ? from : operation.length - to),
          },
        },
      };
    }
    default:
      throw new Error(`cannot slice ${content.type} operation`);
  }
}

function versionIncludes(version: VersionVector, required: VersionVector): boolean {
  return required
    ._codecEntriesUnsorted()
    .every(({ peer, counter }) => (version.get(peer) ?? 0) >= counter);
}

function historyVersionForRecords(
  records: readonly HistoryRecord[],
  base?: VersionVector,
): VersionVector {
  const version = base?.clone() ?? new VersionVector();
  for (const { change } of records) {
    const end = change.id.counter + changeLength(change);
    if (end > (version.get(change.id.peer) ?? 0)) {
      version.set(change.id.peer, end);
    }
  }
  return version;
}

function versionDistance(start: VersionVector, end: VersionVector): number {
  let distance = 0;
  for (const { peer, counter } of end._codecEntriesUnsorted()) {
    distance += Math.max(0, counter - (start.get(peer) ?? 0));
  }
  return distance;
}

function stateStoreEntriesByKey(
  store: StateSnapshotStore,
): Map<string, StateSnapshotContainerEntry> {
  return new Map(
    store.kind === "sstable"
      ? store.containers.map((entry) => [formatContainerId(entry.id), entry] as const)
      : [],
  );
}

/**
 * Operations in a run of text inserts on one container, each continuing the
 * previous one at the next counter and position, have the same Fugue placement
 * as one multi-character insert; Loro's Rust runtime stores such a run as one
 * operation. Applying the run as one span avoids a sequence-index update per
 * character when replaying history.
 */
function coalescedTextInsert(
  operations: readonly DecodedOperation[],
  index: number,
  sameContainer: (left: CodecContainerId, right: CodecContainerId) => boolean,
): { readonly operation: DecodedOperation; readonly next: number } {
  const first = operations[index]!;
  if (first.content.type !== "text-insert") return { operation: first, next: index + 1 };
  let next = index + 1;
  let counter = first.counter + first.length;
  let position = first.content.position + first.length;
  const values = [first.content.value];
  for (; next < operations.length; next += 1) {
    const operation = operations[next]!;
    if (
      operation.content.type !== "text-insert" ||
      operation.counter !== counter ||
      operation.content.position !== position ||
      !sameContainer(first.container, operation.container)
    ) {
      break;
    }
    values.push(operation.content.value);
    counter += operation.length;
    position += operation.length;
  }
  if (next === index + 1) return { operation: first, next };
  return {
    operation: {
      container: first.container,
      counter: first.counter,
      length: counter - first.counter,
      content: {
        type: "text-insert",
        position: first.content.position,
        value: values.join(""),
      },
    },
    next,
  };
}

/** Visible element ids of a sequence, as maximal runs. */
function sequenceIdRuns(container: LoroList | LoroText): SequenceIdRun[] {
  return container._sequence.visibleIdRuns(0, container._sequence.visibleLength);
}

function sameIdRuns(
  left: readonly SequenceIdRun[],
  right: readonly SequenceIdRun[],
): boolean {
  return (
    left.length === right.length &&
    left.every(
      (run, index) =>
        run.length === right[index]!.length && idsEqual(run.start, right[index]!.start),
    )
  );
}

/**
 * The values that equal ids do not fix: the Text delta when it has styles
 * (other element values are fixed by their ids).
 */
function sequenceValues(container: LoroList | LoroText): readonly unknown[] | undefined {
  return container instanceof LoroText && !container._styleIndex.isEmpty
    ? container.toDelta()
    : undefined;
}

function sameSequenceValues(
  left: readonly unknown[] | undefined,
  right: readonly unknown[] | undefined,
): boolean {
  if (left === undefined || right === undefined) {
    // Same ids mean the same characters; an unstyled Text only matches a delta
    // without attributes.
    const values = left ?? right;
    return (
      values === undefined ||
      values.every((item) => (item as { attributes?: unknown }).attributes === undefined)
    );
  }
  return eventValuesEqual(left, right);
}

/**
 * Sequence elements deduplicated by id. A packed Text span returns a new
 * wrapper object on every lookup, so object identity does not identify its
 * elements.
 */
class SequenceElementSet {
  readonly #elements = new Map<string, SequenceElement>();

  add(element: SequenceElement): void {
    const key = idKey(element.id);
    if (!this.#elements.has(key)) this.#elements.set(key, element);
  }

  [Symbol.iterator](): IterableIterator<SequenceElement> {
    return this.#elements.values();
  }
}

function versionMap(version: VersionVector): Map<bigint, number> {
  return new Map(
    version._codecEntriesUnsorted().map(({ peer, counter }) => [peer, counter] as const),
  );
}

function mergeStateSnapshotStores(
  root: StateSnapshotStore,
  overlay: StateSnapshotStore,
  rootEntries = stateStoreEntriesByKey(root),
): StateSnapshotStore {
  if (root.kind !== "sstable") return overlay;
  if (overlay.kind !== "sstable") {
    return { kind: "sstable", frontiers: undefined, containers: root.containers };
  }
  const containers = new Map(rootEntries);
  for (const entry of overlay.containers) {
    containers.set(formatContainerId(entry.id), entry);
  }
  return {
    kind: "sstable",
    frontiers: undefined,
    containers: [...containers.values()],
  };
}

function compareHistoryRecords(left: HistoryRecord, right: HistoryRecord): number {
  return (
    left.change.lamport - right.change.lamport ||
    compareIds(left.change.id, right.change.id)
  );
}

function lowerBoundHistory(records: readonly HistoryRecord[], counter: number): number {
  return lowerBound(records.length, (i) => records[i]!.change.id.counter < counter);
}

function lowerBoundOperation(
  operations: readonly DecodedOperation[],
  counter: number,
): number {
  return lowerBound(operations.length, (i) => operations[i]!.counter < counter);
}

interface ShallowRootIndex {
  readonly maps: Map<
    string,
    Map<
      string,
      { readonly value: EncodedLoroValue | undefined; readonly writer: LastWriter }
    >
  >;
  readonly trees: Map<string, Map<string, Omit<TreeNodeRecord, "data">>>;
}

function latestIncludedOperation(
  history: IndexedSubjectHistory | undefined,
  version: VersionVector,
): IndexedHistoryOperation | undefined {
  if (history === undefined) return undefined;
  let latest: IndexedHistoryOperation | undefined;
  for (const [peer, operations] of history.byPeer) {
    const limit = version.get(peer) ?? 0;
    const index =
      lowerBound(operations.length, (i) => operations[i]!.operation.counter < limit) - 1;
    const operation = operations[index];
    if (
      operation !== undefined &&
      (latest === undefined || compareWriters(latest.writer, operation.writer) < 0)
    ) {
      latest = operation;
    }
  }
  return latest;
}

function publicChange(change: DecodedChange): Change {
  return {
    peer: peerIdToString(change.id.peer),
    counter: change.id.counter,
    lamport: change.lamport,
    length: changeLength(change),
    timestamp: Number(change.timestamp),
    deps: change.dependencies.map(formatOpId),
    message: change.message,
  };
}

type JsonPeerMap = ReadonlyMap<bigint, bigint>;

function historyRecordsToJsonSchema(
  records: readonly HistoryRecord[],
  startFrontiers: readonly CodecId[],
  withPeerCompression: boolean,
  nullMessage = true,
): JsonSchema {
  const peers = collectJsonPeers(records);
  const peerMap = withPeerCompression
    ? new Map(peers.map((peer, index) => [peer, BigInt(index)]))
    : undefined;
  return {
    schema_version: 1,
    // Match Rust json_schema.rs: start_version is uncompressed Frontiers.
    start_version: Object.fromEntries(
      startFrontiers.map(({ peer, counter }) => [peerIdToString(peer), counter]),
    ),
    peers: withPeerCompression ? peers.map(peerIdToString) : null,
    changes: records.map((record) =>
      historyRecordToJsonChange(record, peerMap, nullMessage),
    ),
  };
}

function historyRecordToJsonChange(
  record: HistoryRecord,
  peerMap: JsonPeerMap | undefined,
  nullMessage: boolean,
): JsonChange {
  const { change } = record;
  return {
    id: formatJsonOpId(change.id, peerMap),
    timestamp: Number(change.timestamp),
    deps: change.dependencies.map((id) => formatJsonOpId(id, peerMap)),
    lamport: change.lamport,
    msg: change.message ?? (nullMessage ? null : undefined),
    ops: change.operations.map((operation) =>
      decodedOperationToJson(operation, record.keys, change.id.peer, peerMap),
    ),
  };
}

function collectJsonPeers(records: readonly HistoryRecord[]): bigint[] {
  const peers = new Set<bigint>();
  const addId = (id: CodecId | undefined): void => {
    if (id !== undefined) peers.add(id.peer);
  };
  for (const { change } of records) {
    addId(change.id);
    for (const dependency of change.dependencies) addId(dependency);
    for (const operation of change.operations) {
      if (operation.container.kind === "normal") peers.add(operation.container.peer);
      const content = operation.content;
      if (
        content.type === "text-delete" ||
        content.type === "list-delete" ||
        content.type === "movable-list-delete"
      ) {
        addId(content.startId);
      } else if (content.type === "tree-create" || content.type === "tree-move") {
        addId(content.subject);
        addId(content.parent);
      } else if (content.type === "tree-delete") {
        addId(content.subject);
      } else if (
        content.type === "movable-list-move" ||
        content.type === "movable-list-set"
      ) {
        peers.add(content.elementId.peer);
      }
    }
  }
  return [...peers].sort((left, right) => (left < right ? -1 : left > right ? 1 : 0));
}

function decodedOperationToJson(
  operation: DecodedOperation,
  keys: readonly string[],
  changePeer: bigint,
  peerMap: JsonPeerMap | undefined,
): JsonOp {
  const operationId = { peer: changePeer, counter: operation.counter };
  const content = operation.content;
  let json: JsonOpContent;
  switch (content.type) {
    case "map-insert":
      json = {
        type: "insert",
        key: content.key,
        value: changeLoroValueToJson(content.value, keys, operationId, peerMap),
      };
      break;
    case "map-delete":
      json = { type: "delete", key: content.key };
      break;
    case "text-insert":
      json = { type: "insert", pos: content.position, text: content.value };
      break;
    case "text-delete":
      json = {
        type: "delete",
        pos: content.position,
        len: Number(content.length),
        start_id: formatJsonOpId(content.startId, peerMap),
      };
      break;
    case "text-mark":
      json = {
        type: "mark",
        start: content.start,
        end: content.end,
        style_key: content.key,
        style_value: changeLoroValueToJson(content.value, keys, operationId, peerMap),
        info: content.info,
      };
      break;
    case "text-mark-end":
      json = { type: "mark_end" };
      break;
    case "list-insert":
    case "movable-list-insert":
      json = {
        type: "insert",
        pos: content.position,
        value: content.values.map((value, index) =>
          changeLoroValueToJson(
            value,
            keys,
            { peer: changePeer, counter: operation.counter + index },
            peerMap,
          ),
        ),
      };
      break;
    case "list-delete":
    case "movable-list-delete":
      json = {
        type: "delete",
        pos: content.position,
        len: Number(content.length),
        start_id: formatJsonOpId(content.startId, peerMap),
      };
      break;
    case "movable-list-move":
      json = {
        type: "move",
        from: content.from,
        to: content.to,
        elem_id: formatJsonIdLp(content.elementId, peerMap),
      };
      break;
    case "movable-list-set":
      json = {
        type: "set",
        elem_id: formatJsonIdLp(content.elementId, peerMap),
        value: changeLoroValueToJson(content.value, keys, operationId, peerMap),
      };
      break;
    case "tree-create":
    case "tree-move":
      json = {
        type: content.type === "tree-create" ? "create" : "move",
        target: formatJsonTreeId(content.subject, peerMap),
        parent:
          content.parent === undefined ? null : formatJsonTreeId(content.parent, peerMap),
        fractional_index: bytesToHex(content.position).toUpperCase(),
      };
      break;
    case "tree-delete":
      json = { type: "delete", target: formatJsonTreeId(content.subject, peerMap) };
      break;
    case "future": {
      const value = content.value;
      if (value.type === "double" || value.type === "i64") {
        // Rust tags the counter value (`OwnedValue`, serde `value_type`) and
        // rejects an untagged number. Its counter is an f64, so it writes every
        // counter op as "f64", including one decoded from an i64 value.
        json = {
          type: "counter",
          value_type: "f64",
          value: value.type === "double" ? value.value : Number(value.value),
          prop: content.property,
        };
      } else if (value.type === "delta-int") {
        json = {
          type: "counter",
          value_type: "delta_int",
          value: value.value,
          prop: content.property,
        };
      } else {
        json = {
          type: "unknown",
          prop: content.property,
          value: encodeJsonOwnedValue(value),
        };
      }
      break;
    }
  }
  return {
    container: formatJsonContainerId(operation.container, peerMap),
    content: json,
    counter: operation.counter,
  };
}

const LORO_JSON_BINARY_PREFIX = "🦜:binary:";
const BASE64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function encodeJsonBinaryString(bytes: Uint8Array): `🦜:binary:${string}` {
  let out = LORO_JSON_BINARY_PREFIX;
  const fullEnd = bytes.length - (bytes.length % 3);
  for (let i = 0; i < fullEnd; i += 3) {
    const n = (bytes[i]! << 16) | (bytes[i + 1]! << 8) | bytes[i + 2]!;
    out +=
      BASE64_CHARS[(n >>> 18) & 0x3f]! +
      BASE64_CHARS[(n >>> 12) & 0x3f]! +
      BASE64_CHARS[(n >>> 6) & 0x3f]! +
      BASE64_CHARS[n & 0x3f]!;
  }
  const rem = bytes.length - fullEnd;
  if (rem === 1) {
    const n = bytes[fullEnd]! << 16;
    out += BASE64_CHARS[(n >>> 18) & 0x3f]! + BASE64_CHARS[(n >>> 12) & 0x3f]! + "==";
  } else if (rem === 2) {
    const n = (bytes[fullEnd]! << 16) | (bytes[fullEnd + 1]! << 8);
    out +=
      BASE64_CHARS[(n >>> 18) & 0x3f]! +
      BASE64_CHARS[(n >>> 12) & 0x3f]! +
      BASE64_CHARS[(n >>> 6) & 0x3f]! +
      "=";
  }
  return out as `🦜:binary:${string}`;
}

function decodeBase64Sextet(code: number): number {
  if (code >= 0x41 && code <= 0x5a) return code - 0x41;
  if (code >= 0x61 && code <= 0x7a) return code - 0x61 + 26;
  if (code >= 0x30 && code <= 0x39) return code - 0x30 + 52;
  if (code === 0x2b) return 62;
  if (code === 0x2f) return 63;
  return -1;
}

function decodeJsonBinaryBase64(b64: string): Uint8Array {
  if (b64.length % 4 !== 0) {
    throw new TypeError("Invalid binary base64 length in JSON update");
  }
  if (b64.length === 0) return new Uint8Array(0);
  const pad =
    b64.charCodeAt(b64.length - 2) === 0x3d
      ? 2
      : b64.charCodeAt(b64.length - 1) === 0x3d
        ? 1
        : 0;
  const out = new Uint8Array((b64.length / 4) * 3 - pad);
  const fullQuantaEnd = b64.length - (pad > 0 ? 4 : 0);
  let writeOffset = 0;
  for (let i = 0; i < fullQuantaEnd; i += 4) {
    const v0 = decodeBase64Sextet(b64.charCodeAt(i));
    const v1 = decodeBase64Sextet(b64.charCodeAt(i + 1));
    const v2 = decodeBase64Sextet(b64.charCodeAt(i + 2));
    const v3 = decodeBase64Sextet(b64.charCodeAt(i + 3));
    if ((v0 | v1 | v2 | v3) < 0) {
      throw new TypeError("Invalid binary base64 character in JSON update");
    }
    const n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
    out[writeOffset++] = (n >>> 16) & 0xff;
    out[writeOffset++] = (n >>> 8) & 0xff;
    out[writeOffset++] = n & 0xff;
  }
  if (pad > 0) {
    const v0 = decodeBase64Sextet(b64.charCodeAt(fullQuantaEnd));
    const v1 = decodeBase64Sextet(b64.charCodeAt(fullQuantaEnd + 1));
    if ((v0 | v1) < 0) {
      throw new TypeError("Invalid binary base64 character in JSON update");
    }
    if (pad === 2) {
      if (b64.charCodeAt(fullQuantaEnd + 3) !== 0x3d || (v1 & 0x0f) !== 0) {
        throw new TypeError("Invalid binary base64 padding in JSON update");
      }
      out[writeOffset] = ((v0 << 2) | (v1 >>> 4)) & 0xff;
    } else {
      const v2 = decodeBase64Sextet(b64.charCodeAt(fullQuantaEnd + 2));
      if (v2 < 0 || (v2 & 0x03) !== 0) {
        throw new TypeError("Invalid binary base64 padding in JSON update");
      }
      const n = (v0 << 18) | (v1 << 12) | (v2 << 6);
      out[writeOffset++] = (n >>> 16) & 0xff;
      out[writeOffset] = (n >>> 8) & 0xff;
    }
  }
  return out;
}

function decodePrimitiveLoroValue(
  value: ChangeLoroValue | EncodedLoroValue,
): string | number | boolean | null | undefined {
  switch (value.type) {
    case "null":
      return null;
    case "bool":
    case "double":
    case "string":
      return value.value;
    case "i64":
      return Number(value.value);
    default:
      return undefined;
  }
}

function decodeChangeLoroValue<T>(
  value: ChangeLoroValue,
  keys: readonly string[],
  operationId: CodecId,
  onBinary: (bytes: Uint8Array) => T,
  onContainer: (id: CodecContainerId) => T,
  missingKeyError: () => Error,
): T {
  switch (value.type) {
    case "null":
    case "bool":
    case "double":
    case "string":
    case "i64":
      return decodePrimitiveLoroValue(value)! as T;
    case "binary":
      return onBinary(value.value);
    case "list":
      return value.value.map((item, index) =>
        decodeChangeLoroValue(
          item,
          keys,
          { peer: operationId.peer, counter: operationId.counter + index },
          onBinary,
          onContainer,
          missingKeyError,
        ),
      ) as T;
    case "map":
      return Object.fromEntries(
        value.value.map(([keyIndex, item]) => {
          const key = keys[Number(keyIndex)];
          if (key === undefined) throw missingKeyError();
          return [
            key,
            decodeChangeLoroValue(
              item,
              keys,
              operationId,
              onBinary,
              onContainer,
              missingKeyError,
            ),
          ];
        }),
      ) as T;
    case "container-type": {
      const containerType = containerTypeFromRawByte(value.value);
      validateContainerType(containerType);
      return onContainer({
        kind: "normal",
        ...operationId,
        containerType,
      });
    }
  }
}

function encodeNumberValue(
  value: number,
  nonFiniteMessage?: string,
):
  | { readonly type: "i64"; readonly value: bigint }
  | { readonly type: "double"; readonly value: number } {
  if (nonFiniteMessage !== undefined && !Number.isFinite(value)) {
    throw new TypeError(nonFiniteMessage);
  }
  return Number.isSafeInteger(value)
    ? { type: "i64", value: BigInt(value) }
    : { type: "double", value };
}

function encodePrimitiveValue(
  value: unknown,
  nonFiniteMessage?: string,
  strictNull = false,
):
  | { readonly type: "null" }
  | { readonly type: "bool"; readonly value: boolean }
  | { readonly type: "i64"; readonly value: bigint }
  | { readonly type: "double"; readonly value: number }
  | { readonly type: "string"; readonly value: string }
  | { readonly type: "binary"; readonly value: Uint8Array }
  | undefined {
  if (strictNull ? value === null : value == null) return { type: "null" };
  if (typeof value === "boolean") return { type: "bool", value };
  if (typeof value === "number") return encodeNumberValue(value, nonFiniteMessage);
  if (typeof value === "string") return { type: "string", value };
  if (value instanceof Uint8Array) return { type: "binary", value: value.slice() };
  return undefined;
}

function changeLoroValueToJson(
  value: ChangeLoroValue,
  keys: readonly string[],
  operationId: CodecId,
  peerMap: JsonPeerMap | undefined,
): JsonValue {
  return decodeChangeLoroValue<JsonValue>(
    value,
    keys,
    operationId,
    encodeJsonBinaryString,
    (child) => `🦜:${formatJsonContainerId(child, peerMap)}` as JsonContainerID,
    () => new RangeError("JSON value key is out of range"),
  );
}

function historyRecordToRemoteOps(record: HistoryRecord): unknown[] {
  const { change, keys } = record;
  const formatContainer = (id: CodecContainerId): unknown => {
    const type =
      typeof id.containerType === "object"
        ? { Unknown: id.containerType.value }
        : codecTypeToPublic(id.containerType);
    return id.kind === "root"
      ? { Root: { name: id.name, container_type: type } }
      : { Normal: { peer: id.peer, counter: id.counter, container_type: type } };
  };
  const decodeLoroMapObj = (
    value: ChangeLoroValue,
    operationId: CodecId,
    jsonBinary: boolean,
  ): unknown => {
    if (value.type === "null") return undefined;
    if (value.type === "bool" || value.type === "double" || value.type === "string") {
      return value.value;
    }
    if (value.type === "i64") return jsonBinary ? Number(value.value) : value.value;
    if (value.type === "binary") {
      return jsonBinary ? encodeJsonBinaryString(value.value) : [...value.value];
    }
    if (value.type === "container-type") {
      const containerType = containerTypeFromRawByte(value.value);
      validateContainerType(containerType);
      return `🦜:${formatContainerId({
        kind: "normal",
        peer: operationId.peer,
        counter: operationId.counter,
        containerType,
      })}`;
    }
    if (value.type === "list") {
      return value.value.map((item, index) =>
        decodeLoroMapObj(
          item,
          { peer: operationId.peer, counter: operationId.counter + index },
          jsonBinary,
        ),
      );
    }
    if (value.type === "map") {
      const map = new Map<string, unknown>();
      for (const [keyIndex, item] of value.value) {
        const key = keys[Number(keyIndex)];
        if (key === undefined) throw new RangeError("JSON value key is out of range");
        map.set(key, decodeLoroMapObj(item, operationId, jsonBinary));
      }
      return map;
    }
    return undefined;
  };
  const decodeOwned = (value: ChangeValue, operationId: CodecId): unknown => {
    switch (value.type) {
      case "null":
        return { value_type: "null" };
      case "bool":
        return { value_type: "bool", value: value.value };
      case "i64":
        return { value_type: "i64", value: Number(value.value) };
      case "double":
        return { value_type: "f64", value: value.value };
      case "string":
        return { value_type: "str", value: value.value };
      case "binary":
        return { value_type: "binary", value: [...value.value] };
      case "loro-value":
        return {
          value_type: "loro_value",
          value: decodeLoroMapObj(value.value, operationId, true),
        };
      case "future":
        return {
          value_type: "Unknown",
          value: { kind: value.tag, data: [...value.data] },
        };
      case "delta-int":
        return { value_type: "delta_int", value: Number(value.value) };
      default:
        return { value_type: value.type, value: changeValueToJsonUnknown(value) };
    }
  };
  const ops: unknown[] = [];
  for (const op of change.operations) {
    const operationId: CodecId = { peer: change.id.peer, counter: op.counter };
    const container = formatContainer(op.container);
    const c = op.content;
    let content: unknown;
    switch (c.type) {
      case "map-insert":
        content = {
          Map: {
            key: c.key,
            value: decodeLoroMapObj(c.value, operationId, false),
          },
        };
        break;
      case "map-delete":
        content = { Map: { key: c.key } };
        break;
      case "text-insert":
        content = {
          List: {
            Insert: {
              slice: {
                RawStr: {
                  str: c.value,
                  unicode_len: BigInt(unicodeScalarLength(c.value)),
                },
              },
              pos: BigInt(c.position),
            },
          },
        };
        break;
      case "text-delete":
      case "list-delete":
      case "movable-list-delete":
        content = {
          List: {
            Delete: {
              id_start: { peer: c.startId.peer, counter: c.startId.counter },
              span: { pos: BigInt(c.position), signed_len: BigInt(c.length) },
            },
          },
        };
        break;
      case "text-mark":
        content = {
          List: {
            StyleStart: {
              start: c.start,
              end: c.end,
              key: c.key,
              info: { data: c.info },
              value: decodeLoroMapObj(c.value, operationId, false),
            },
          },
        };
        break;
      case "text-mark-end":
        content = { List: "StyleEnd" };
        break;
      case "list-insert":
      case "movable-list-insert":
        content = {
          List: {
            Insert: {
              slice: {
                RawData: c.values.map((item) =>
                  decodeLoroMapObj(item, operationId, false),
                ),
              },
              pos: BigInt(c.position),
            },
          },
        };
        break;
      case "movable-list-move":
        content = {
          List: {
            Move: {
              from: c.from,
              to: c.to,
              elem_id: { lamport: c.elementId.lamport, peer: c.elementId.peer },
            },
          },
        };
        break;
      case "movable-list-set":
        content = {
          List: {
            Set: {
              elem_id: { lamport: c.elementId.lamport, peer: c.elementId.peer },
              value: decodeLoroMapObj(c.value, operationId, false),
            },
          },
        };
        break;
      case "tree-create":
        content = {
          Tree: {
            Create:
              c.parent === undefined
                ? {
                    target: { peer: c.subject.peer, counter: c.subject.counter },
                    position: [...c.position],
                  }
                : {
                    target: { peer: c.subject.peer, counter: c.subject.counter },
                    parent: { peer: c.parent.peer, counter: c.parent.counter },
                    position: [...c.position],
                  },
          },
        };
        break;
      case "tree-move":
        content = {
          Tree: {
            Move:
              c.parent === undefined
                ? {
                    target: { peer: c.subject.peer, counter: c.subject.counter },
                    position: [...c.position],
                  }
                : {
                    target: { peer: c.subject.peer, counter: c.subject.counter },
                    parent: { peer: c.parent.peer, counter: c.parent.counter },
                    position: [...c.position],
                  },
          },
        };
        break;
      case "tree-delete":
        content = {
          Tree: {
            Delete: {
              target: { peer: c.subject.peer, counter: c.subject.counter },
            },
          },
        };
        break;
      case "future":
        if (
          c.value.type === "double" ||
          c.value.type === "i64" ||
          c.value.type === "delta-int"
        ) {
          content = {
            Counter: c.value.type === "double" ? c.value.value : Number(c.value.value),
          };
        } else {
          content = {
            Unknown: {
              prop: c.property,
              value: decodeOwned(c.value, operationId),
            },
          };
        }
        break;
    }
    ops.push({ counter: op.counter, container, content });
  }
  return ops;
}

function changeValueToJsonUnknown(value: unknown): unknown {
  if (typeof value !== "object" || value === null) return value;
  if ("value" in value) {
    const inner = (value as { value: unknown }).value;
    return typeof inner === "bigint" ? Number(inner) : inner;
  }
  if ("data" in value) return (value as { data: Uint8Array }).data.slice();
  return value;
}

function formatJsonOpId(id: CodecId, peerMap?: JsonPeerMap): `${number}@${PeerID}` {
  return `${id.counter}@${(peerMap?.get(id.peer) ?? id.peer).toString()}` as `${number}@${PeerID}`;
}

function formatJsonIdLp(
  id: { readonly peer: bigint; readonly lamport: number },
  peerMap?: JsonPeerMap,
): JsonIdLp {
  return `L${id.lamport}@${(peerMap?.get(id.peer) ?? id.peer).toString()}` as JsonIdLp;
}

function formatJsonTreeId(id: CodecId, peerMap?: JsonPeerMap): TreeID {
  return formatJsonOpId(id, peerMap) as TreeID;
}

function formatJsonContainerId(id: CodecContainerId, peerMap?: JsonPeerMap): ContainerID {
  return formatContainerId(
    id.kind === "normal" ? { ...id, peer: peerMap?.get(id.peer) ?? id.peer } : id,
  );
}

function encodeJsonOwnedValue(value: ChangeValue): unknown {
  switch (value.type) {
    case "null":
      return { value_type: "null" };
    case "bool":
      return { value_type: "bool", value: value.value };
    case "i64":
      return { value_type: "i64", value: Number(value.value) };
    case "double":
      return { value_type: "f64", value: value.value };
    case "string":
      return { value_type: "str", value: value.value };
    case "binary":
      return { value_type: "binary", value: [...value.value] };
    case "delta-int":
      return { value_type: "delta_int", value: value.value };
    case "future":
      return {
        value_type: "Unknown",
        value: { kind: value.tag, data: [...value.data] },
      };
    default:
      return { value_type: value.type, value: changeValueToJsonUnknown(value) };
  }
}

function jsonSchemaToHistoryRecords(schema: JsonSchema): HistoryRecord[] {
  if (!Array.isArray(schema.changes))
    throw new TypeError("JSON changes must be an array");
  if (schema.start_version !== undefined && schema.start_version !== null) {
    if (typeof schema.start_version !== "object" || Array.isArray(schema.start_version)) {
      throw new TypeError("JSON start_version must be an object");
    }
    for (const [peerKey, counter] of Object.entries(schema.start_version)) {
      parsePeerId(peerKey);
      if (typeof counter !== "number" || !Number.isSafeInteger(counter) || counter < 0) {
        throw new RangeError(
          "invalid json counter: start version id counter must be non-negative",
        );
      }
    }
  }
  const peers = Array.isArray(schema.peers) ? schema.peers.map(parsePeerId) : undefined;
  const resolvePeer = (peer: bigint): bigint => {
    if (peers === undefined) return peer;
    const resolved = peers[Number(peer)];
    if (resolved === undefined)
      throw new RangeError(`JSON peer index ${peer} is missing`);
    return resolved;
  };
  const parseJsonId = (value: string, label: string): CodecId => {
    const parsed = parseTreeId(value as TreeID);
    if (parsed.counter < 0) {
      throw new RangeError(`invalid json counter: ${label} counter must be non-negative`);
    }
    return { peer: resolvePeer(parsed.peer), counter: parsed.counter };
  };
  const parseJsonContainer = (value: string): CodecContainerId => {
    const parsed = parseContainerId(value);
    validateContainerType(parsed.containerType);
    if (parsed.kind === "normal") {
      if (parsed.counter < 0) {
        throw new RangeError(
          "invalid json counter: op container counter must be non-negative",
        );
      }
      return { ...parsed, peer: resolvePeer(parsed.peer) };
    }
    return parsed;
  };

  return schema.changes.map((change) => {
    const id = parseJsonId(change.id, "change id");
    if (!Array.isArray(change.ops) || change.ops.length === 0) {
      throw new RangeError("invalid json change: change must contain at least one op");
    }
    const keys: string[] = [];
    const keyIndices = new Map<string, number>();
    const registerJsonKey = (key: string): number => internIndex(keys, keyIndices, key);
    const operations = change.ops.map((operation) =>
      jsonOperationToDecoded(
        operation,
        id.peer,
        resolvePeer,
        parseJsonContainer,
        registerJsonKey,
      ),
    );
    let expectedCounter = id.counter;
    for (const operation of operations) {
      if (operation.counter < 0 || expectedCounter < 0) {
        throw new RangeError("invalid json op counter: op counters must be non-negative");
      }
      if (operation.length <= 0) {
        throw new RangeError(
          "invalid json op counter: op length must be greater than zero",
        );
      }
      if (operation.counter !== expectedCounter) {
        throw new RangeError(
          `JSON operation counter ${operation.counter} does not follow ${expectedCounter}`,
        );
      }
      expectedCounter += operation.length;
    }
    return {
      keys,
      change: {
        id,
        timestamp: BigInt(Math.trunc(change.timestamp)),
        dependencies: change.deps.map((dep) => parseJsonId(dep, "dependency id")),
        lamport: change.lamport,
        message: change.msg ?? undefined,
        operations,
      },
    };
  });
}

function jsonOperationToDecoded(
  operation: JsonOp,
  changePeer: bigint,
  resolvePeer: (peer: bigint) => bigint,
  parseJsonContainer: (value: string) => CodecContainerId,
  registerKey: (key: string) => number,
): DecodedOperation {
  const container = parseJsonContainer(operation.container);
  const content = operation.content as JsonOpContent & Record<string, unknown>;
  const operationId = { peer: changePeer, counter: operation.counter };
  const op = (content: DecodedOperationContent, length = 1): DecodedOperation => ({
    container,
    counter: operation.counter,
    length,
    content,
  });
  if (typeof container.containerType !== "string") {
    if (typeof content !== "object" || content === null || content.type !== "unknown") {
      throw new TypeError("invalid unknown container JSON operation");
    }
    return op({
      type: "future",
      property:
        "prop" in content ? requireJsonInteger(content.prop, "unknown property") : 0,
      value: decodeJsonOwnedValue(content.value, registerKey),
    });
  }
  const containerType = codecTypeToPublic(container.containerType);
  const parseId = (value: unknown, label = "operation id"): CodecId => {
    if (typeof value !== "string")
      throw new TypeError("JSON operation ID must be a string");
    const parsed = parseTreeId(value as TreeID);
    if (parsed.counter < 0) {
      throw new RangeError(`invalid json counter: ${label} counter must be non-negative`);
    }
    return { peer: resolvePeer(parsed.peer), counter: parsed.counter };
  };
  // Rust writes `L{lamport}@{peer}`; loro.js 0.2.1 and earlier omitted the `L`.
  const parseIdLp = (value: unknown): CodecId =>
    parseId(typeof value === "string" && value.startsWith("L") ? value.slice(1) : value);
  const parseParent = (value: unknown): CodecId | undefined =>
    value === null || value === undefined ? undefined : parseId(value, "tree parent id");
  const encodeValue = (
    value: unknown,
    id = operationId,
    allowContainerRef = true,
  ): ChangeLoroValue =>
    jsonValueToChangeLoroValue(value, id, resolvePeer, registerKey, 0, allowContainerRef);

  if (containerType === "Map") {
    if (content.type === "delete") {
      if (typeof content.key !== "string")
        throw new TypeError("map delete key is missing");
      return op({ type: "map-delete", key: content.key });
    }
    if (content.type !== "insert" || typeof content.key !== "string") {
      throw new TypeError("invalid map JSON operation");
    }
    return op({
      type: "map-insert",
      key: content.key,
      value: encodeValue(content.value),
    });
  }

  if (containerType === "Text") {
    if (content.type === "insert" && typeof content.text === "string") {
      const length = Array.from(content.text).length;
      if (length === 0) {
        throw new RangeError(
          "invalid json op counter: op length must be greater than zero",
        );
      }
      return op(
        {
          type: "text-insert",
          position: requireJsonInteger(content.pos, "text insert position"),
          value: content.text,
        },
        length,
      );
    }
    if (content.type === "delete") {
      const length = requireJsonInteger(content.len, "text delete length");
      if (length === 0) {
        throw new RangeError(
          "invalid json op counter: op length must be greater than zero",
        );
      }
      return op(
        {
          type: "text-delete",
          position: requireJsonInteger(content.pos, "text delete position"),
          length: BigInt(length),
          startId: parseId(content.start_id, "text delete start id"),
        },
        Math.abs(length),
      );
    }
    if (content.type === "mark") {
      if (typeof content.style_key !== "string")
        throw new TypeError("text mark key is missing");
      const start = requireJsonInteger(content.start, "text mark start");
      const end = requireJsonInteger(content.end, "text mark end");
      const info = requireJsonInteger(content.info, "text mark info");
      const validLegacyEmpty =
        start === end &&
        start > 0 &&
        (info === 0x80 || info === 0x82 || info === 0x84 || info === 0x86);
      if (start < 0 || end < 0 || (start >= end && !validLegacyEmpty)) {
        throw new RangeError(`invalid text mark range ${start}..${end}`);
      }
      return op({
        type: "text-mark",
        start,
        end,
        key: content.style_key,
        value: encodeValue(content.style_value, operationId, false),
        info,
      });
    }
    if (content.type === "mark_end") {
      return op({ type: "text-mark-end" });
    }
    throw new TypeError("invalid text JSON operation");
  }

  if (containerType === "List" || containerType === "MovableList") {
    const movable = containerType === "MovableList";
    if (content.type === "insert") {
      if (!Array.isArray(content.value))
        throw new TypeError("list insert value must be an array");
      if (content.value.length === 0) {
        throw new RangeError(
          "invalid json op counter: op length must be greater than zero",
        );
      }
      const values = content.value.map((value, index) =>
        encodeValue(value, { peer: changePeer, counter: operation.counter + index }),
      );
      return op(
        {
          type: movable ? "movable-list-insert" : "list-insert",
          position: requireJsonInteger(content.pos, "list insert position"),
          values,
        },
        values.length,
      );
    }
    if (content.type === "delete") {
      const length = requireJsonInteger(content.len, "list delete length");
      if (length === 0) {
        throw new RangeError(
          "invalid json op counter: op length must be greater than zero",
        );
      }
      return op(
        {
          type: movable ? "movable-list-delete" : "list-delete",
          position: requireJsonInteger(content.pos, "list delete position"),
          length: BigInt(length),
          startId: parseId(content.start_id, "list delete start id"),
        },
        Math.abs(length),
      );
    }
    if (movable && content.type === "move") {
      const elementId = parseIdLp(content.elem_id);
      return op({
        type: "movable-list-move",
        from: requireJsonInteger(content.from, "movable-list source"),
        to: requireJsonInteger(content.to, "movable-list destination"),
        elementId: { peer: elementId.peer, lamport: elementId.counter },
      });
    }
    if (movable && content.type === "set") {
      const elementId = parseIdLp(content.elem_id);
      return op({
        type: "movable-list-set",
        elementId: { peer: elementId.peer, lamport: elementId.counter },
        value: encodeValue(content.value),
      });
    }
    throw new TypeError("invalid list JSON operation");
  }

  if (containerType === "Tree") {
    if (content.type === "delete") {
      return op({ type: "tree-delete", subject: parseId(content.target, "tree target") });
    }
    if (content.type !== "create" && content.type !== "move") {
      throw new TypeError("invalid tree JSON operation");
    }
    if (
      content.fractional_index !== undefined &&
      content.fractional_index !== null &&
      typeof content.fractional_index !== "string"
    ) {
      throw new TypeError("tree fractional_index must be a string or null");
    }
    const target = parseId(content.target, "tree target");
    if (
      content.type === "create" &&
      (target.peer !== changePeer || target.counter !== operation.counter)
    ) {
      throw new RangeError(
        "invalid json tree target: tree create target must match the op id",
      );
    }
    const position =
      typeof content.fractional_index === "string"
        ? hexToBytes(content.fractional_index)
        : Uint8Array.of(0x80);
    return op({
      type: content.type === "create" ? "tree-create" : "tree-move",
      subject: target,
      parent: parseParent(content.parent),
      position,
    });
  }

  if (containerType === "Counter") {
    if (typeof content !== "object" || content === null || content.type !== "counter") {
      throw new TypeError("invalid counter JSON operation");
    }
    const valueType = content.value_type;
    if (valueType !== "f64" && valueType !== "i64" && valueType !== "delta_int") {
      throw new TypeError(`unsupported counter JSON value_type: ${String(valueType)}`);
    }
    const value = content.value;
    if (typeof value !== "number") {
      throw new TypeError("counter JSON value must be a number");
    }
    if (valueType !== "f64" && !Number.isFinite(value)) {
      throw new TypeError("counter JSON integer value must be finite");
    }
    return op({
      type: "future",
      property:
        "prop" in content ? requireJsonInteger(content.prop, "counter property") : 0,
      value:
        valueType === "delta_int"
          ? { type: "delta-int", value: Math.trunc(value) }
          : { type: "double", value },
    });
  }

  throw new TypeError("JSON updates do not support this container type");
}

// Byte arrays arrive as number lists (Rust's JSON form of a binary value), so
// small integers are common. Their values are immutable and shared.
const SMALL_JSON_INTEGERS: readonly ChangeLoroValue[] = Array.from(
  { length: 256 },
  (_, value) => Object.freeze({ type: "i64", value: BigInt(value) }) as ChangeLoroValue,
);

function jsonNumberToChangeLoroValue(value: number): ChangeLoroValue {
  if (Number.isInteger(value) && value >= 0 && value < 256) {
    return SMALL_JSON_INTEGERS[value]!;
  }
  return encodeNumberValue(value, "JSON update numbers must be finite");
}

const MAX_JSON_VALUE_DEPTH = 128;

function jsonValueToChangeLoroValue(
  value: unknown,
  operationId: CodecId,
  resolvePeer: (peer: bigint) => bigint,
  registerKey: (key: string) => number,
  depth = 0,
  allowContainerRef = true,
): ChangeLoroValue {
  if (depth > MAX_JSON_VALUE_DEPTH) {
    throw new RangeError(`JSON value nesting depth exceeds ${MAX_JSON_VALUE_DEPTH}`);
  }
  if (typeof value === "string") {
    if (value.startsWith(LORO_JSON_BINARY_PREFIX)) {
      return {
        type: "binary",
        value: decodeJsonBinaryBase64(value.slice(LORO_JSON_BINARY_PREFIX.length)),
      };
    }
    if (value.startsWith("🦜:")) {
      if (!allowContainerRef) {
        throw new RangeError(
          "invalid json container id: container values must not be nested",
        );
      }
      const rawId = value.slice("🦜:".length);
      if (isContainerId(rawId)) {
        const child = parseContainerId(rawId);
        validateContainerType(child.containerType);
        if (child.kind !== "normal") {
          throw new TypeError("JSON child references must use normal container IDs");
        }
        const peer = resolvePeer(child.peer);
        if (peer !== operationId.peer || child.counter !== operationId.counter) {
          throw new RangeError("JSON child container ID does not match its operation ID");
        }
        return {
          type: "container-type",
          value: containerTypeToRawByte(child.containerType),
        };
      }
      throw new TypeError("Invalid Loro container ID in JSON update");
    }
    return { type: "string", value };
  }
  if (typeof value === "number") return jsonNumberToChangeLoroValue(value);
  if (typeof value === "bigint") return { type: "i64", value };
  const primitive = encodePrimitiveValue(value, "JSON update numbers must be finite");
  if (primitive !== undefined) return primitive;
  if (Array.isArray(value)) {
    if (depth + 1 > MAX_JSON_VALUE_DEPTH) {
      throw new RangeError(`JSON value nesting depth exceeds ${MAX_JSON_VALUE_DEPTH}`);
    }
    return {
      type: "list",
      value: value.map((item, index) =>
        typeof item === "number"
          ? jsonNumberToChangeLoroValue(item)
          : jsonValueToChangeLoroValue(
              item,
              { peer: operationId.peer, counter: operationId.counter + index },
              resolvePeer,
              registerKey,
              depth + 1,
              false,
            ),
      ),
    };
  }
  if (typeof value === "object") {
    if (depth + 1 > MAX_JSON_VALUE_DEPTH) {
      throw new RangeError(`JSON value nesting depth exceeds ${MAX_JSON_VALUE_DEPTH}`);
    }
    return {
      type: "map",
      value: Object.entries(value!).map(([key, item]) => [
        BigInt(registerKey(key)),
        jsonValueToChangeLoroValue(
          item,
          operationId,
          resolvePeer,
          registerKey,
          depth + 1,
          false,
        ),
      ]),
    };
  }
  throw new TypeError(`unsupported JSON update value type: ${typeof value}`);
}

function requireJsonInteger(value: unknown, label: string): number {
  if (!Number.isSafeInteger(value)) throw new TypeError(`${label} must be an integer`);
  return value as number;
}

/** Rust's `FractionalIndex::default()`, encoded for nodes under the deleted root. */
const DEFAULT_TREE_POSITION = new Uint8Array([0x80]);

function operationWriter(change: DecodedChange, operation: DecodedOperation): LastWriter {
  return {
    peer: change.id.peer,
    lamport: change.lamport + operation.counter - change.id.counter,
  };
}

function versionVectorFromMap(map: ReadonlyMap<bigint, number>): VersionVector {
  const vv = new VersionVector();
  for (const [peer, counter] of map) vv.set(peer, counter);
  return vv;
}

function isUndoSnapshot(value: unknown): value is UndoContainerSnapshot {
  if (typeof value !== "object" || value === null) return false;
  const kind = (value as { readonly kind?: unknown }).kind;
  return (
    kind === "Map" ||
    kind === "Text" ||
    kind === "Counter" ||
    kind === "List" ||
    kind === "MovableList" ||
    kind === "Tree"
  );
}

function captureBlueprint(container: Container): ContainerBlueprint {
  if (container instanceof LoroText) return { kind: "Text", value: container.toDelta() };
  if (container instanceof LoroCounter) return { kind: "Counter", value: container._sum };
  if (container instanceof LoroMovableList) {
    return { kind: "MovableList", value: [...container._rawValues()] };
  }
  if (container instanceof LoroList) {
    return {
      kind: container.kind(),
      value: container._visibleElements().map((element) => element.value),
    };
  }
  if (container instanceof LoroTree) {
    // Rust attaches a new tree level by level and copies an attached one depth
    // first; the order decides the new node ids.
    const roots = container._childrenOf(undefined);
    let nodes: TreeNodeRecord[] = [];
    if (container.isAttached()) {
      const pending = [...roots].reverse();
      for (let node = pending.pop(); node !== undefined; node = pending.pop()) {
        nodes.push(node);
        pending.push(...[...container._childrenOf(node.id)].reverse());
      }
    } else {
      nodes = container._subtreeRecords(roots);
    }
    return {
      kind: "Tree",
      value: nodes.map(({ id, parent, data }) => ({ id, parent, data })),
    };
  }
  return { kind: "Map", value: container.entries() };
}

function restoreBlueprint(container: Container, blueprint: ContainerBlueprint): void {
  if (container instanceof LoroMap) {
    for (const [key, value] of blueprint.value as [string, unknown][]) {
      if (isContainer(value)) container.setContainer(key, value);
      else container.set(key, value);
    }
  } else if (container instanceof LoroText) {
    container._applyDeltaInternal(blueprint.value as never);
  } else if (container instanceof LoroCounter) {
    // Rust's CounterHandler::attach increments by the detached value, even 0.
    for (const part of (blueprint.value as CounterSum).increments())
      container.increment(part);
  } else if (container instanceof LoroList) {
    for (const value of blueprint.value as unknown[]) {
      if (isContainer(value)) container.pushContainer(value);
      else container.push(value);
    }
  } else if (container instanceof LoroTree) {
    // Every node gets a new id, as in Rust's `TreeHandler::attach`.
    const created = new Map<TreeID, TreeID>();
    const nodes = blueprint.value as Pick<TreeNodeRecord, "id" | "parent" | "data">[];
    for (const { id, parent, data } of nodes) {
      const node = container.createNode(
        parent === undefined ? undefined : created.get(formatTreeId(parent)),
      );
      created.set(formatTreeId(id), node.id);
      restoreBlueprint(node.data, captureBlueprint(data));
      if (!data.isAttached()) data._attached = node.data;
    }
  }
}

function containerDepth(container: LoroContainer): number {
  let depth = 1;
  let parent = container.parent();
  while (parent !== undefined) {
    depth += 1;
    parent = parent.parent();
  }
  return depth;
}

function assertTextStyleExpand(value: string): asserts value is TextStyleExpand {
  if (value !== "before" && value !== "after" && value !== "none" && value !== "both") {
    throw new TypeError(`invalid text style expand mode: ${value}`);
  }
}

function textStyleInfoByte(expand: TextStyleExpand, deleting: boolean): number {
  const effective = deleting
    ? expand === "none"
      ? "both"
      : expand === "both"
        ? "none"
        : expand
    : expand;
  return (
    0x80 |
    (effective === "before" || effective === "both" ? 0x02 : 0) |
    (effective === "after" || effective === "both" ? 0x04 : 0)
  );
}

function generatePeerId(): bigint {
  const cryptoObject = globalThis.crypto;
  if (cryptoObject !== undefined) {
    const bytes = new Uint8Array(8);
    cryptoObject.getRandomValues(bytes);
    let value = 0n;
    for (const byte of bytes) value = (value << 8n) | BigInt(byte);
    if (value !== 0n) return value;
  }
  return fallbackPeer++;
}

function importStatus(
  records: readonly HistoryRecord[],
  pendingRecords: readonly HistoryRecord[],
): ImportStatus {
  const success = historySpans(records);
  const pending = historySpans(pendingRecords);
  return { success, pending: pending.size === 0 ? null : pending };
}

function importStatusBetweenVersions(
  before: VersionVector,
  retainedStart: VersionVector,
  end: VersionVector,
): ImportStatus {
  const success = new Map<PeerID, { start: number; end: number }>();
  for (const { peer, counter } of end._codecEntriesUnsorted()) {
    const start = Math.max(before.get(peer) ?? 0, retainedStart.get(peer) ?? 0);
    if (counter > start) {
      success.set(peerIdToString(peer), { start, end: counter });
    }
  }
  return { success, pending: null };
}

function historySpans(
  records: readonly HistoryRecord[],
): Map<PeerID, { start: number; end: number }> {
  const spans = new Map<PeerID, { start: number; end: number }>();
  for (const { change } of records) {
    const peer = peerIdToString(change.id.peer);
    const start = change.id.counter;
    const end = start + changeLength(change);
    const current = spans.get(peer);
    spans.set(
      peer,
      current === undefined
        ? { start, end }
        : { start: Math.min(start, current.start), end: Math.max(end, current.end) },
    );
  }
  return spans;
}

function isEmptyJson(value: unknown): boolean {
  return (
    value === "" ||
    (Array.isArray(value) && value.length === 0) ||
    (typeof value === "object" && value !== null && Object.keys(value).length === 0) ||
    value === 0
  );
}

interface TextEventValue {
  readonly text: string;
  readonly delta: ReturnType<LoroText["toDelta"]>;
}

interface TreeEventNode {
  readonly id: TreeID;
  readonly parent: TreeID | undefined;
  readonly index: number;
  readonly fractionalIndex: string;
}

function containerEventValue(container: LoroContainer): unknown {
  if (container instanceof LoroUnknown) return undefined;
  if (container instanceof LoroMap) return new Map(container.entries());
  if (container instanceof LoroText) {
    return {
      text: container.toString(),
      delta: container.toDelta(),
    } satisfies TextEventValue;
  }
  if (container instanceof LoroTree) {
    return container.getNodes().map((node) => ({
      id: node.id,
      parent: node.parent()?.id,
      index: node.index() ?? 0,
      fractionalIndex: node.fractionalIndex() ?? "",
    })) satisfies TreeEventNode[];
  }
  if (container instanceof LoroCounter) return container._sum;
  return (container as LoroList).toArray();
}

function containerDiff(
  container: LoroContainer,
  beforeValue: unknown,
  mapOperationKeys: {
    readonly from: ReadonlySet<string> | undefined;
    readonly to: ReadonlySet<string> | undefined;
  } = { from: undefined, to: undefined },
): LoroEvent["diff"] {
  if (container instanceof LoroMap) {
    const before = beforeValue instanceof Map ? beforeValue : new Map<string, unknown>();
    const after = new Map(container.entries());
    const updated: Record<string, unknown> = {};
    const keys = new Set([
      ...before.keys(),
      ...after.keys(),
      ...(mapOperationKeys.from ?? []),
      ...(mapOperationKeys.to ?? []),
    ]);
    for (const key of keys) {
      const previous = before.get(key);
      const next = after.get(key);
      const tombstonePresenceChanged =
        !before.has(key) &&
        !after.has(key) &&
        mapOperationKeys.from?.has(key) !== mapOperationKeys.to?.has(key);
      if (
        tombstonePresenceChanged ||
        !eventValuesEqual(previous, next) ||
        before.has(key) !== after.has(key)
      ) {
        updated[key] = next;
      }
    }
    return { type: "map", updated };
  }
  if (container instanceof LoroText) {
    const before = isTextEventValue(beforeValue)
      ? beforeValue
      : ({ text: "", delta: [] } satisfies TextEventValue);
    const after = containerEventValue(container) as TextEventValue;
    if (eventValuesEqual(before.delta, after.delta)) return { type: "text", diff: [] };
    const styled = [...before.delta, ...after.delta].some(
      (item) => "attributes" in item && item.attributes !== undefined,
    );
    if (styled) {
      return {
        type: "text",
        diff: [
          ...(before.text.length === 0 ? [] : [{ delete: before.text.length } as const]),
          ...after.delta,
        ],
      };
    }
    return { type: "text", diff: stringDelta(before.text, after.text) };
  }
  if (container instanceof LoroTree) {
    return {
      type: "tree",
      diff: treeDelta(
        Array.isArray(beforeValue) ? (beforeValue as TreeEventNode[]) : [],
        containerEventValue(container) as TreeEventNode[],
      ),
    };
  }
  if (container instanceof LoroCounter) {
    container._ensureHydrated();
    return counterDiff(
      beforeValue instanceof CounterSum
        ? container._sum.merge(beforeValue, -1)
        : container._sum,
    );
  }
  return {
    type: "list",
    diff: listDelta(
      Array.isArray(beforeValue) ? beforeValue : [],
      (container as LoroList).toArray(),
    ),
  };
}

function diffForJson(diff: Diff): JsonDiff {
  if (diff.type === "map") {
    return {
      type: "map",
      updated: Object.fromEntries(
        Object.entries(diff.updated).map(([key, value]) => [key, jsonDiffValue(value)]),
      ),
    };
  }
  if (diff.type === "list") {
    return {
      type: "list",
      diff: diff.diff.map((operation) =>
        "insert" in operation
          ? { ...operation, insert: operation.insert.map(jsonDiffValue) }
          : operation,
      ),
    };
  }
  return diff;
}

function jsonDiffValue(value: unknown): Value {
  if (isContainer(value)) return `🦜:${value.id}` as JsonContainerID;
  if (value instanceof Uint8Array || value === null) return value;
  if (Array.isArray(value)) return value.map(jsonDiffValue);
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(
      Object.entries(value).map(([key, child]) => [key, jsonDiffValue(child)]),
    );
  }
  return value as Value;
}

function stringDelta(before: string, after: string): Delta<string>[] {
  const { start, removed, inserted } = diffUnicodeScalars(before, after);
  const diff: Delta<string>[] = [];
  if (start > 0) diff.push({ retain: start });
  if (removed > 0) diff.push({ delete: removed });
  if (inserted.length > 0) diff.push({ insert: inserted });
  return diff;
}

function listDelta(
  before: readonly unknown[],
  after: readonly unknown[],
): Delta<unknown[]>[] {
  const { prefix, suffix } = diffCommonPrefixSuffix(before, after, eventValuesEqual);
  const diff: Delta<unknown[]>[] = [];
  if (prefix > 0) diff.push({ retain: prefix });
  const deleted = before.length - prefix - suffix;
  if (deleted > 0) diff.push({ delete: deleted });
  const inserted = after.slice(prefix, after.length - suffix);
  if (inserted.length > 0) diff.push({ insert: [...inserted] });
  return diff;
}

function treeDelta(
  before: readonly TreeEventNode[],
  after: readonly TreeEventNode[],
): TreeDiffItem[] {
  const beforeById = new Map(before.map((node) => [node.id, node]));
  const afterById = new Map(after.map((node) => [node.id, node]));
  const diff: TreeDiffItem[] = [];
  for (const node of before) {
    if (!afterById.has(node.id)) {
      diff.push({
        target: node.id,
        action: "delete",
        oldParent: node.parent,
        oldIndex: node.index,
      });
    }
  }
  for (const node of after) {
    const previous = beforeById.get(node.id);
    if (previous === undefined) {
      diff.push({
        target: node.id,
        action: "create",
        parent: node.parent,
        index: node.index,
        fractionalIndex: node.fractionalIndex,
      });
    } else if (
      previous.parent !== node.parent ||
      previous.index !== node.index ||
      previous.fractionalIndex !== node.fractionalIndex
    ) {
      diff.push({
        target: node.id,
        action: "move",
        parent: node.parent,
        index: node.index,
        fractionalIndex: node.fractionalIndex,
        oldParent: previous.parent,
        oldIndex: previous.index,
      });
    }
  }
  return diff;
}

const EVENT_VALUE_EQUAL_OPTIONS = {
  isContainer,
  containerEqual: (left: unknown, right: unknown) =>
    (left as LoroContainer).id === (right as LoroContainer).id,
  compareMaps: true,
} as const;

function eventValuesEqual(left: unknown, right: unknown): boolean {
  return deepValuesEqual(left, right, EVENT_VALUE_EQUAL_OPTIONS);
}

function subtractSequenceIdRuns(
  runs: readonly SequenceIdRun[],
  removedRuns: readonly SequenceIdRun[],
): SequenceIdRun[] {
  if (removedRuns.length === 0) return [...runs];
  const removalsByPeer = new Map<bigint, { start: number; end: number }[]>();
  for (const run of removedRuns) {
    getOrCreate(removalsByPeer, run.start.peer, () => []).push({
      start: run.start.counter,
      end: run.start.counter + run.length,
    });
  }
  for (const removals of removalsByPeer.values()) {
    removals.sort((left, right) => left.start - right.start);
    let write = 0;
    for (const removal of removals) {
      const previous = removals[write - 1];
      if (previous !== undefined && removal.start <= previous.end) {
        previous.end = Math.max(previous.end, removal.end);
      } else {
        removals[write++] = removal;
      }
    }
    removals.length = write;
  }

  const retained: SequenceIdRun[] = [];
  for (const run of runs) {
    const removals = removalsByPeer.get(run.start.peer);
    if (removals === undefined) {
      retained.push(run);
      continue;
    }
    const end = run.start.counter + run.length;
    const low = lowerBound(removals.length, (i) => removals[i]!.end <= run.start.counter);
    let cursor = run.start.counter;
    for (let index = low; index < removals.length; index += 1) {
      const removal = removals[index]!;
      if (removal.start >= end) break;
      if (cursor < removal.start) {
        retained.push({
          start: { peer: run.start.peer, counter: cursor },
          length: Math.min(removal.start, end) - cursor,
        });
      }
      cursor = Math.max(cursor, removal.end);
      if (cursor >= end) break;
    }
    if (cursor < end) {
      retained.push({
        start: { peer: run.start.peer, counter: cursor },
        length: end - cursor,
      });
    }
  }
  return retained;
}

function normalizeComparableValue(value: unknown): unknown {
  if (value === undefined) return null;
  if (value instanceof Uint8Array || isContainer(value)) return value;
  if (Array.isArray(value)) return value.map(normalizeComparableValue);
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(
      Object.entries(value).map(([key, child]) => [key, normalizeComparableValue(child)]),
    );
  }
  return value;
}

function isTextEventValue(value: unknown): value is TextEventValue {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as TextEventValue).text === "string" &&
    Array.isArray((value as TextEventValue).delta)
  );
}

const UPPER_HEX_DIGITS = Array.from("0123456789ABCDEF", (digit) => digit.charCodeAt(0));

/**
 * A tree position as Rust prints a fractional index: uppercase hex, built as
 * one flat string (appending pieces leaves ropes that a large diff keeps).
 */
function fractionalIndexHex(position: Uint8Array): string {
  const codes = new Array<number>(position.length * 2);
  for (let index = 0; index < position.length; index += 1) {
    codes[index * 2] = UPPER_HEX_DIGITS[position[index]! >> 4]!;
    codes[index * 2 + 1] = UPPER_HEX_DIGITS[position[index]! & 15]!;
  }
  return String.fromCharCode(...codes);
}

/** Counts present positions; `present` gives each one's initial state. */
class Fenwick {
  readonly #tree: Int32Array;

  constructor(length: number, present: (index: number) => boolean = () => true) {
    this.#tree = new Int32Array(length + 1);
    for (let index = 1; index <= length; index += 1) {
      if (present(index - 1)) this.#tree[index] = this.#tree[index]! + 1;
      const parent = index + (index & -index);
      if (parent <= length) this.#tree[parent] = this.#tree[parent]! + this.#tree[index]!;
    }
  }

  /** Present positions before `index`. */
  prefix(index: number): number {
    let sum = 0;
    for (let at = index; at > 0; at -= at & -at) sum += this.#tree[at]!;
    return sum;
  }

  add(index: number): void {
    for (let at = index + 1; at < this.#tree.length; at += at & -at) {
      this.#tree[at] = this.#tree[at]! + 1;
    }
  }

  remove(index: number): void {
    for (let at = index + 1; at < this.#tree.length; at += at & -at) {
      this.#tree[at] = this.#tree[at]! - 1;
    }
  }
}

interface TreePlacement {
  readonly deleted: boolean;
  readonly parent: CodecId | undefined;
  readonly position: Uint8Array;
  readonly writer: LastWriter;
}

/** Sibling order of tree nodes: position, then last writer, then id. */
interface TreeSiblingKey {
  readonly position: Uint8Array;
  readonly writer: LastWriter;
  readonly id: CodecId;
}

function siblingKey(
  id: CodecId,
  placement: { readonly position: Uint8Array; readonly writer: LastWriter },
): TreeSiblingKey {
  return { position: placement.position, writer: placement.writer, id };
}

function compareSiblingKeys(left: TreeSiblingKey, right: TreeSiblingKey): number {
  return (
    compareBytes(left.position, right.position) ||
    compareWriters(left.writer, right.writer) ||
    compareIds(left.id, right.id)
  );
}

/** What earlier tree items of a batch changed, as validateTreeItems tracks it. */
interface TreeValidationState {
  // Source node -> the node the batch resolves it to (a created node gets a
  // fresh key), shared by every tree in the batch as applyDiff's remap is.
  readonly remap: Map<TreeID, string>;
  readonly parents: Map<string, string | undefined>;
  readonly deleted: Map<string, boolean>;
  /** Children per parent node; the roots of each tree count under its container id. */
  readonly counts: Map<string, number>;
  created: number;
}

function newTreeValidationState(): TreeValidationState {
  return {
    remap: new Map(),
    parents: new Map(),
    deleted: new Map(),
    counts: new Map(),
    created: 0,
  };
}

/**
 * Dry-runs tree items against `tree` (undefined for a tree the batch creates)
 * in the order #applyTreeDiff applies them, deferring an item whose parent
 * does not exist yet, and throws what applying would throw: a missing target
 * or parent, a move below itself, or an index outside the parent's children.
 * Deletes never fail. O(items × depth), like the moves themselves.
 */
function validateTreeItems(
  id: ContainerID,
  tree: LoroTree | undefined,
  items: readonly TreeDiffItem[],
  state: TreeValidationState,
): void {
  if (!Array.isArray(items)) throw new TypeError("tree diff must be an array");
  const has = (node: string): boolean =>
    state.parents.has(node) || (tree?.has(node as TreeID) ?? false);
  const resolve = (source: TreeID): string | undefined => {
    const mapped = state.remap.get(source);
    if (mapped !== undefined) return mapped;
    return has(source) ? source : undefined;
  };
  const parentOf = (node: string): string | undefined => {
    if (state.parents.has(node)) return state.parents.get(node);
    const parent = tree?._nodes.get(node as TreeID)?.parent;
    return parent === undefined ? undefined : formatTreeId(parent);
  };
  const isDeleted = (node: string): boolean =>
    state.deleted.get(node) ?? tree?._nodes.get(node as TreeID)?.deleted ?? false;
  const countOf = (parent: string | undefined): number => {
    const key = parent ?? id;
    const known = state.counts.get(key);
    if (known !== undefined) return known;
    if (parent !== undefined && !(tree?.has(parent as TreeID) ?? false)) return 0;
    return (
      tree?._childCount(
        parent === undefined ? undefined : parseTreeId(parent as TreeID),
      ) ?? 0
    );
  };
  const setCount = (parent: string | undefined, delta: number): void => {
    state.counts.set(parent ?? id, countOf(parent) + delta);
  };
  const checkIndex = (index: unknown, length: number): void => {
    if (
      typeof index !== "number" ||
      !Number.isSafeInteger(index) ||
      index < 0 ||
      index > length
    ) {
      throw new RangeError(`tree index ${String(index)} is out of range`);
    }
  };
  // Alive: the node and all its ancestors are not deleted.
  const alive = (source: TreeID): string | undefined => {
    const node = resolve(source);
    if (node === undefined) return undefined;
    for (
      let current: string | undefined = node;
      current !== undefined;
      current = parentOf(current)
    ) {
      if (isDeleted(current)) return undefined;
    }
    return node;
  };
  let pending: readonly TreeDiffItem[] = items;
  while (pending.length > 0) {
    const deferred: TreeDiffItem[] = [];
    for (const item of pending) {
      if (item.action === "delete") {
        const target = alive(item.target);
        if (target !== undefined) {
          setCount(parentOf(target), -1);
          state.deleted.set(target, true);
        }
        continue;
      }
      const parent = item.parent === undefined ? undefined : resolve(item.parent);
      if (item.parent !== undefined && parent === undefined) {
        deferred.push(item);
        continue;
      }
      const target = alive(item.target);
      if (target === undefined) {
        checkIndex(item.index, countOf(parent));
        const node = `\u0000created:${state.created++}`;
        state.remap.set(item.target, node);
        state.parents.set(node, parent);
        state.deleted.set(node, false);
        state.counts.set(node, 0);
        setCount(parent, 1);
        continue;
      }
      for (let ancestor = parent; ancestor !== undefined; ancestor = parentOf(ancestor)) {
        if (ancestor === target) {
          throw new RangeError("cannot move a tree node below itself or its descendant");
        }
      }
      const sameParent = parentOf(target) === parent;
      checkIndex(item.index, countOf(parent) - (sameParent ? 1 : 0));
      setCount(parentOf(target), -1);
      setCount(parent, 1);
      state.parents.set(target, parent);
    }
    if (deferred.length === pending.length) {
      throw new RangeError("tree diff refers to a parent that does not exist");
    }
    pending = deferred;
  }
}

/**
 * Rejects a list delta that is malformed or, when `length` is known, consumes
 * more elements than the list has. Counts must be non-negative safe integers.
 */
function validateListDelta(
  delta: unknown,
  length: number | undefined,
): number | undefined {
  if (!Array.isArray(delta)) throw new TypeError("list diff must be an array");
  const count = (value: unknown, name: string): number => {
    if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
      throw new RangeError(`list diff ${name} must be a non-negative safe integer`);
    }
    return value;
  };
  let consumed = 0;
  let inserted = 0;
  let deleted = 0;
  for (const item of delta as unknown[]) {
    if (typeof item !== "object" || item === null) {
      throw new TypeError("list diff items must be objects");
    }
    const isRetain = "retain" in item;
    const isDelete = "delete" in item;
    const isInsert = "insert" in item;
    if (Number(isRetain) + Number(isDelete) + Number(isInsert) !== 1) {
      throw new TypeError("list diff items need exactly one of retain, delete, insert");
    }
    if (isInsert) {
      const values = (item as { insert: unknown }).insert;
      if (!Array.isArray(values))
        throw new TypeError("list diff insert must be an array");
      inserted += values.length;
      continue;
    }
    if (isRetain) {
      consumed += count((item as { retain: unknown }).retain, "retain");
    } else {
      const amount = count((item as { delete: unknown }).delete, "delete");
      consumed += amount;
      deleted += amount;
    }
    if (length !== undefined && consumed > length) {
      throw new RangeError(
        `list diff consumes ${consumed} items but the list has ${length}`,
      );
    }
  }
  return length === undefined ? undefined : length - deleted + inserted;
}

function sameDiffValue(left: unknown, right: unknown): boolean {
  if (left instanceof Uint8Array || right instanceof Uint8Array) {
    return (
      left instanceof Uint8Array && right instanceof Uint8Array && bytesEqual(left, right)
    );
  }
  return JSON.stringify(left) === JSON.stringify(right);
}

/**
 * Makes `text` equal to the full-state `delta`: keeps the common prefix and
 * suffix by content, replaces the middle, then marks or unmarks only where the
 * styles differ (including styles an insert inherits from a neighbor).
 */
function alignText(text: LoroText, delta: readonly Delta<string>[]): void {
  const wanted = delta
    .flatMap((item) => ("insert" in item ? [item.insert] : []))
    .join("");
  const { start, removed, inserted } = diffUnicodeScalars(text.toString(), wanted);
  if (removed > 0) text.delete(start, removed);
  if (inserted.length > 0) text.insert(start, inserted);

  // Styles: walk both deltas over the now equal content.
  const runs = (items: readonly Delta<string>[]) =>
    items.flatMap((item) =>
      "insert" in item
        ? [{ length: item.insert.length, attributes: item.attributes ?? {} }]
        : [],
    );
  const target = runs(delta);
  const actual = runs(text.toDelta());
  let position = 0;
  let targetIndex = 0;
  let actualIndex = 0;
  let targetUsed = 0;
  let actualUsed = 0;
  const changes: { start: number; end: number; key: string; value: unknown }[] = [];
  while (targetIndex < target.length && actualIndex < actual.length) {
    const want = target[targetIndex]!;
    const have = actual[actualIndex]!;
    const length = Math.min(want.length - targetUsed, have.length - actualUsed);
    const keys = new Set([
      ...Object.keys(want.attributes),
      ...Object.keys(have.attributes),
    ]);
    for (const key of keys) {
      const wantedValue = (want.attributes as Record<string, unknown>)[key];
      const actualValue = (have.attributes as Record<string, unknown>)[key];
      if (!sameDiffValue(wantedValue ?? null, actualValue ?? null)) {
        changes.push({
          start: position,
          end: position + length,
          key,
          value: wantedValue ?? null,
        });
      }
    }
    position += length;
    targetUsed += length;
    actualUsed += length;
    if (targetUsed === want.length) {
      targetIndex += 1;
      targetUsed = 0;
    }
    if (actualUsed === have.length) {
      actualIndex += 1;
      actualUsed = 0;
    }
  }
  for (const { start: from, end, key, value } of changes) {
    if (value === null) text.unmark({ start: from, end }, key);
    else text.mark({ start: from, end }, key, value);
  }
}

function isEmptyContainerDiff(diff: LoroEvent["diff"]): boolean {
  if (diff.type === "map") return Object.keys(diff.updated).length === 0;
  if (diff.type === "counter") return diff.increment === 0;
  return diff.diff.length === 0;
}

function recoverParentBinding(
  child: LoroContainer,
  parent: LoroContainer,
):
  | { readonly kind: "map"; readonly key: string }
  | { readonly kind: "sequence"; readonly element: SequenceElement }
  | { readonly kind: "movable"; readonly element: MovableElement }
  | { readonly kind: "tree"; readonly record: TreeNodeRecord }
  | undefined {
  parent._ensureHydrated();
  if (parent instanceof LoroMovableList) {
    for (const element of parent._state.visibleElements()) {
      if (element.value !== child) continue;
      const binding = { kind: "movable" as const, element };
      child._setParentBinding(parent, binding);
      return binding;
    }
  } else if (parent instanceof LoroMap) {
    for (const [key, record] of parent._entries) {
      if (record.value !== child) continue;
      const binding = { kind: "map" as const, key };
      child._setParentBinding(parent, binding);
      return binding;
    }
  } else if (parent instanceof LoroList) {
    for (const element of parent._sequence.all()) {
      if (element.value !== child) continue;
      const binding = { kind: "sequence" as const, element };
      child._setParentBinding(parent, binding);
      return binding;
    }
  } else if (parent instanceof LoroTree) {
    for (const record of parent._nodes.values()) {
      if (record.data !== child) continue;
      const binding = { kind: "tree" as const, record };
      child._setParentBinding(parent, binding);
      return binding;
    }
  }
  return undefined;
}

function containerPath(container: LoroContainer): Path {
  const path: Path = [];
  let current: LoroContainer | undefined = container;
  while (current !== undefined) {
    const id = current._codecId;
    if (id?.kind === "root" && !isMergeableContainerId(id)) {
      path.unshift(id.name);
      break;
    }
    const parent = current.parent();
    const binding =
      current._parentLink?.binding ??
      (parent === undefined ? undefined : recoverParentBinding(current, parent));
    if (parent instanceof LoroMap) {
      if (binding?.kind === "map") {
        path.unshift(binding.key);
      }
    } else if (parent instanceof LoroMovableList) {
      const index =
        binding?.kind === "movable" ? parent._state.indexOf(binding.element) : undefined;
      if (index !== undefined && index >= 0) path.unshift(index);
    } else if (parent instanceof LoroList) {
      const index =
        binding?.kind === "sequence"
          ? parent._sequence.visibleIndexOf(binding.element)
          : undefined;
      if (index !== undefined && index >= 0) path.unshift(index);
    } else if (parent instanceof LoroTree) {
      if (binding?.kind === "tree") path.unshift(formatTreeId(binding.record.id));
      else if (id?.kind === "normal") path.unshift(formatTreeId(id));
    }
    current = parent;
  }
  return path;
}

function parseOptionalPathIndex(value: string): number | undefined {
  if (!/^(0|[1-9]\d*)$/u.test(value)) return undefined;
  const index = Number(value);
  return Number.isSafeInteger(index) ? index : undefined;
}

function treeNodeAtPath(tree: LoroTree, part: string): LoroTreeNode | undefined {
  if (part.includes("@")) return tree.getNodeByID(part as TreeID);
  const index = parseOptionalPathIndex(part);
  return index === undefined ? undefined : tree._nodeAt(undefined, index);
}

interface StyleRedaction {
  /** Start IDs (`peer:counter`) of the pairs whose values were nulled. */
  readonly redacted: Set<string>;
  /** Only pairs in this set may be nulled (the shallow root's pairs). */
  readonly only?: ReadonlySet<string>;
}

const STYLE_EXPAND_BOTH = 0x02 | 0x04;

/**
 * Rust's `redact_dead_style_values`: nulls the value of every style pair with
 * no text span between its anchors, except both-expand pairs, which still
 * style future inserts. Anchors and IDs stay so positions do not move.
 */
function redactDeadStyleValues(
  peers: readonly bigint[],
  spans: readonly { peerIndex: bigint; counter: number; length: number }[],
  marks: { value: EncodedLoroValue; info: number }[],
  redaction: StyleRedaction,
): void {
  // Open pairs keyed by the ID their end span carries (start counter + 1).
  const open = new Map<string, { mark: number; id: string; textSpans: number }>();
  let starts = 0;
  let textSpans = 0;
  for (const span of spans) {
    if (span.length > 0) {
      textSpans += 1;
    } else if (span.length === 0) {
      const id = `${peers[Number(span.peerIndex)]}:${span.counter}`;
      open.set(`${span.peerIndex}:${span.counter + 1}`, { mark: starts, id, textSpans });
      starts += 1;
    } else {
      const key = `${span.peerIndex}:${span.counter}`;
      const pair = open.get(key);
      if (pair === undefined) continue;
      open.delete(key);
      if (pair.textSpans !== textSpans) continue;
      const mark = marks[pair.mark]!;
      if ((mark.info & STYLE_EXPAND_BOTH) === STYLE_EXPAND_BOTH) continue;
      if (mark.value.type === "null") continue;
      if (redaction.only !== undefined && !redaction.only.has(pair.id)) continue;
      mark.value = { type: "null" };
      redaction.redacted.add(pair.id);
    }
  }
}

interface ImportCheckpoint {
  readonly pristine: boolean;
  history: Map<string, HistoryRecord>;
  historyOrder: OrderedIndex<HistoryRecord>;
  historyByPeer: Map<bigint, HistoryRecord[]>;
  historyEndByPeer: Map<bigint, number>;
  historyOperationCount: number;
  historyFrontiers: Map<string, CodecId>;
  dependencyVersionCache: WeakMap<DecodedChange, ReadonlyMap<bigint, number>>;
  mapOperationHistory: Map<string, Map<string, IndexedSubjectHistory>>;
  containersWithOperations: Set<string>;
  parentEdges: Map<string, CodecContainerId>;
  pendingHistory: Map<string, HistoryRecord>;
  seenCommittedPeers: Set<bigint>;
  deferredSnapshotHistory: DeferredSnapshotHistory | undefined;
  deferredSnapshotState: DeferredSnapshotState | undefined;
  snapshotSequences: Map<string, SnapshotSequenceState>;
  shallowRootEntries: Map<string, StateSnapshotContainerEntry> | undefined;
  shallowStartVersion: VersionVector;
  shallowRootVersion: VersionVector;
  shallowRootFrontiers: CodecId[];
  shallowRootStore: StateSnapshotStore | undefined;
  nextCounter: number;
  containers: Map<string, LoroContainer>;
  roots: Map<ContainerID, LoroContainer>;
}

const OUTDATED_IMPORT_ERROR =
  "Import failed: Required history was trimmed by the incoming shallow snapshot or by this document's shallow root.";

function usedOpIdError(peer: bigint, counter: number): Error {
  return new Error(
    `Every op id should be unique. ID ${counter}@${peer} has been used. You should use a new PeerID to edit the content. `,
  );
}

function concurrentOpsWithSamePeerIdError(
  peer: bigint,
  lastCounter: number,
  current: number,
): Error {
  return new Error(
    `Concurrent ops with the same peer id is not allowed. PeerID: ${peer}, LastCounter: ${lastCounter}, CurrentCounter: ${current}`,
  );
}

function treeCycleError(opId: CodecId): Error {
  return new Error(
    `Tree op ${opId.counter}@${opId.peer} would create a parent cycle in its causal history`,
  );
}

function checkOwnPeerDeps(records: readonly HistoryRecord[]): void {
  for (const { change } of records) {
    const id = change.id;
    const badDep = change.dependencies.find(
      (dep) => dep.peer === id.peer && dep.counter !== id.counter - 1,
    );
    if (badDep !== undefined) {
      throw new Error(
        `Invalid change ${id.counter}@${id.peer}: it depends on ${badDep.counter}@${badDep.peer}, an op of its own peer other than the previous one`,
      );
    }
  }
}

function findRecordInSortedMap(
  map: Map<bigint, HistoryRecord[]>,
  dep: CodecId,
): HistoryRecord | undefined {
  const list = map.get(dep.peer);
  if (list === undefined) return undefined;
  const idx = lowerBoundHistory(list, dep.counter + 1) - 1;
  const candidate = idx < 0 ? undefined : list[idx];
  return candidate !== undefined &&
    dep.counter < candidate.change.id.counter + changeLength(candidate.change)
    ? candidate
    : undefined;
}

function depsAt(change: DecodedChange, counter: number): readonly CodecId[] {
  return counter === change.id.counter
    ? change.dependencies
    : [{ peer: change.id.peer, counter: counter - 1 }];
}

function sliceOpIfNeeded(
  operation: DecodedOperation,
  ctr: number,
  len: number,
): DecodedOperation {
  const from = ctr - operation.counter;
  const to = from + len;
  return from === 0 && to === operation.length
    ? operation
    : sliceOperation(operation, from, to);
}

interface ScalarOffsetEntry {
  scalar: number;
  utf16: number;
  checkpoints?: number[];
}

type ScalarOffsetCache = Map<DecodedOperation, ScalarOffsetEntry>;

function checkRecordSegmentEqual(
  a: HistoryRecord,
  b: HistoryRecord,
  start: number,
  end: number,
  jsonLossy: boolean,
  offsetCache?: ScalarOffsetCache,
): void {
  const mismatch = !codecFrontierSetsEqual(
    depsAt(a.change, start),
    depsAt(b.change, start),
  )
    ? start
    : firstRecordMismatch(a, b, start, end, jsonLossy, offsetCache);
  if (mismatch !== undefined) {
    throw usedOpIdError(a.change.id.peer, mismatch);
  }
}

function firstRecordMismatch(
  a: HistoryRecord,
  b: HistoryRecord,
  start: number,
  end: number,
  jsonLossy: boolean,
  offsetCache?: ScalarOffsetCache,
): number | undefined {
  const aOps = a.change.operations;
  const bOps = b.change.operations;
  let aIdx = Math.max(0, lowerBoundOperation(aOps, start + 1) - 1);
  let bIdx = Math.max(0, lowerBoundOperation(bOps, start + 1) - 1);
  const opAt = (
    ops: readonly DecodedOperation[],
    ctr: number,
    isA: boolean,
  ): DecodedOperation | undefined => {
    let idx = isA ? aIdx : bIdx;
    while (idx < ops.length) {
      const op = ops[idx]!;
      if (op.counter + op.length > ctr) {
        if (isA) aIdx = idx;
        else bIdx = idx;
        return op.counter <= ctr ? op : undefined;
      }
      idx += 1;
    }
    if (isA) aIdx = idx;
    else bIdx = idx;
    return undefined;
  };
  let ctr = start;
  while (ctr < end) {
    const aOp = opAt(aOps, ctr, true);
    const bOp = opAt(bOps, ctr, false);
    if (aOp === undefined || bOp === undefined) return ctr;
    const len = Math.min(
      end - ctr,
      aOp.counter + aOp.length - ctr,
      bOp.counter + bOp.length - ctr,
    );
    const ac = aOp.content;
    const bc = bOp.content;
    if (!containerIdsEqual(aOp.container, bOp.container) || ac.type !== bc.type) {
      return ctr;
    }
    const aFrom = ctr - aOp.counter;
    const bFrom = ctr - bOp.counter;
    if (ac.type === "text-insert" && bc.type === "text-insert") {
      if (ac.position + aFrom !== bc.position + bFrom) return ctr;
      let aUtf16 = resolveScalarUtf16Offset(aOp, ac.value, aFrom, offsetCache);
      let bUtf16 = resolveScalarUtf16Offset(bOp, bc.value, bFrom, offsetCache);
      for (let i = 0; i < len; i += 1) {
        const aCp = ac.value.codePointAt(aUtf16);
        const bCp = bc.value.codePointAt(bUtf16);
        if (aCp !== bCp || aCp === undefined || bCp === undefined) return ctr + i;
        aUtf16 += aCp > 0xffff ? 2 : 1;
        bUtf16 += bCp > 0xffff ? 2 : 1;
      }
      updateScalarUtf16Cursor(aOp, ac.value, aFrom + len, aUtf16, offsetCache);
      updateScalarUtf16Cursor(bOp, bc.value, bFrom + len, bUtf16, offsetCache);
    } else if (
      (ac.type === "list-insert" || ac.type === "movable-list-insert") &&
      bc.type === ac.type
    ) {
      if (ac.position + aFrom !== bc.position + bFrom) return ctr;
      for (let i = 0; i < len; i += 1) {
        if (
          !changeLoroValuesEqual(
            a.keys,
            b.keys,
            ac.values[aFrom + i]!,
            bc.values[bFrom + i]!,
            jsonLossy,
          )
        ) {
          return ctr + i;
        }
      }
    } else if (
      (ac.type === "text-delete" ||
        ac.type === "list-delete" ||
        ac.type === "movable-list-delete") &&
      bc.type === ac.type
    ) {
      const aPositive = ac.length >= 0n;
      const bPositive = bc.length >= 0n;
      const aPos0 = aPositive ? ac.position : ac.position - aFrom;
      const bPos0 = bPositive ? bc.position : bc.position - bFrom;
      const aStart0 = ac.startId.counter + (aPositive ? aFrom : aOp.length - (aFrom + 1));
      const bStart0 = bc.startId.counter + (bPositive ? bFrom : bOp.length - (bFrom + 1));
      if (aPos0 !== bPos0 || ac.startId.peer !== bc.startId.peer || aStart0 !== bStart0) {
        return ctr;
      }
      if (len > 1 && aPositive !== bPositive) {
        return ctr + 1;
      }
    } else {
      const aSlice = sliceOpIfNeeded(aOp, ctr, len);
      const bSlice = sliceOpIfNeeded(bOp, ctr, len);
      if (!operationEqual(a, b, aSlice, bSlice, jsonLossy)) {
        return ctr;
      }
    }
    ctr += len;
  }
  return undefined;
}

function buildScalarCheckpoints(str: string): number[] {
  const checkpoints: number[] = [0];
  let scalar = 0;
  let off = 0;
  while (off < str.length) {
    off += str.codePointAt(off)! > 0xffff ? 2 : 1;
    scalar += 1;
    if ((scalar & 15) === 0) checkpoints.push(off);
  }
  return checkpoints;
}

function resolveScalarUtf16Offset(
  op: DecodedOperation,
  str: string,
  targetScalar: number,
  cache?: ScalarOffsetCache,
): number {
  if (targetScalar <= 0) return 0;
  if (str.length === op.length) return targetScalar;
  const entry = cache?.get(op);
  if (entry !== undefined) {
    if (targetScalar === entry.scalar) return entry.utf16;
    let scalar: number;
    let off: number;
    if (targetScalar < entry.scalar) {
      const checkpoints = (entry.checkpoints ??= buildScalarCheckpoints(str));
      const block = Math.min(targetScalar >>> 4, checkpoints.length - 1);
      scalar = block << 4;
      off = checkpoints[block]!;
    } else {
      if (entry.checkpoints === undefined && targetScalar - entry.scalar > 64) {
        entry.checkpoints = buildScalarCheckpoints(str);
      }
      if (entry.checkpoints !== undefined) {
        const block = Math.min(targetScalar >>> 4, entry.checkpoints.length - 1);
        const cpScalar = block << 4;
        if (cpScalar > entry.scalar) {
          scalar = cpScalar;
          off = entry.checkpoints[block]!;
        } else {
          scalar = entry.scalar;
          off = entry.utf16;
        }
      } else {
        scalar = entry.scalar;
        off = entry.utf16;
      }
    }
    while (scalar < targetScalar && off < str.length) {
      off += str.codePointAt(off)! > 0xffff ? 2 : 1;
      scalar += 1;
    }
    entry.scalar = scalar;
    entry.utf16 = off;
    return off;
  }
  let scalar = 0;
  let off = 0;
  let checkpoints: number[] | undefined;
  if (cache !== undefined && targetScalar > 64) {
    checkpoints = buildScalarCheckpoints(str);
    const block = Math.min(targetScalar >>> 4, checkpoints.length - 1);
    scalar = block << 4;
    off = checkpoints[block]!;
  }
  while (scalar < targetScalar && off < str.length) {
    off += str.codePointAt(off)! > 0xffff ? 2 : 1;
    scalar += 1;
  }
  cache?.set(
    op,
    checkpoints === undefined
      ? { scalar, utf16: off }
      : { scalar, utf16: off, checkpoints },
  );
  return off;
}

function updateScalarUtf16Cursor(
  op: DecodedOperation,
  str: string,
  scalar: number,
  utf16: number,
  cache?: ScalarOffsetCache,
): void {
  if (cache === undefined || str.length === op.length) return;
  const entry = cache.get(op);
  if (entry === undefined) {
    cache.set(op, { scalar, utf16 });
  } else {
    entry.scalar = scalar;
    entry.utf16 = utf16;
  }
}

function clonePendingOperation(operation: DecodedOperation): DecodedOperation {
  if (
    operation.content.type === "list-insert" ||
    operation.content.type === "movable-list-insert"
  ) {
    return {
      ...operation,
      content: {
        ...operation.content,
        values: operation.content.values.slice(),
      },
    };
  }
  return operation;
}

function scalarUtf16Offset(
  str: string,
  scalarIndex: number,
  totalScalars: number,
): number {
  if (scalarIndex <= 0) return 0;
  if (str.length === totalScalars) return scalarIndex;
  let off = 0;
  for (let i = 0; i < scalarIndex && off < str.length; i += 1) {
    off += str.codePointAt(off)! > 0xffff ? 2 : 1;
  }
  return off;
}

function sliceUnicodeScalars(
  str: string,
  from: number,
  to: number,
  totalScalars: number,
): string {
  if (str.length === totalScalars) return str.slice(from, to);
  const utf16From = scalarUtf16Offset(str, from, totalScalars);
  let utf16To = utf16From;
  for (let i = from; i < to && utf16To < str.length; i += 1) {
    utf16To += str.codePointAt(utf16To)! > 0xffff ? 2 : 1;
  }
  return str.slice(utf16From, utf16To);
}

function operationEqual(
  aRecord: HistoryRecord,
  bRecord: HistoryRecord,
  a: DecodedOperation,
  b: DecodedOperation,
  jsonLossy: boolean,
): boolean {
  if (!containerIdsEqual(a.container, b.container) || a.length !== b.length) {
    return false;
  }
  const ac = a.content;
  const bc = b.content;
  if (ac.type !== bc.type) return false;
  switch (ac.type) {
    case "map-insert": {
      const other = bc as typeof ac;
      return (
        ac.key === other.key &&
        changeLoroValuesEqual(
          aRecord.keys,
          bRecord.keys,
          ac.value,
          other.value,
          jsonLossy,
        )
      );
    }
    case "map-delete":
      return ac.key === (bc as typeof ac).key;
    case "text-insert": {
      const other = bc as typeof ac;
      return ac.position === other.position && ac.value === other.value;
    }
    case "list-insert":
    case "movable-list-insert": {
      const other = bc as typeof ac;
      return (
        ac.position === other.position &&
        ac.values.length === other.values.length &&
        ac.values.every((item, i) =>
          changeLoroValuesEqual(
            aRecord.keys,
            bRecord.keys,
            item,
            other.values[i]!,
            jsonLossy,
          ),
        )
      );
    }
    case "text-delete":
    case "list-delete":
    case "movable-list-delete": {
      const other = bc as typeof ac;
      const absA = ac.length < 0n ? -ac.length : ac.length;
      const absB = other.length < 0n ? -other.length : other.length;
      return (
        ac.position === other.position &&
        idsEqual(ac.startId, other.startId) &&
        (ac.length === other.length || (absA === 1n && absB === 1n))
      );
    }
    case "movable-list-move": {
      const other = bc as typeof ac;
      return (
        ac.from === other.from &&
        ac.to === other.to &&
        ac.elementId.peer === other.elementId.peer &&
        ac.elementId.lamport === other.elementId.lamport
      );
    }
    case "movable-list-set": {
      const other = bc as typeof ac;
      return (
        ac.elementId.peer === other.elementId.peer &&
        ac.elementId.lamport === other.elementId.lamport &&
        changeLoroValuesEqual(
          aRecord.keys,
          bRecord.keys,
          ac.value,
          other.value,
          jsonLossy,
        )
      );
    }
    case "text-mark": {
      const other = bc as typeof ac;
      return (
        ac.start === other.start &&
        ac.end === other.end &&
        ac.key === other.key &&
        ac.info === other.info &&
        changeLoroValuesEqual(
          aRecord.keys,
          bRecord.keys,
          ac.value,
          other.value,
          jsonLossy,
        )
      );
    }
    case "text-mark-end":
      return true;
    case "tree-create":
    case "tree-move": {
      const other = bc as typeof ac;
      return (
        idsEqual(ac.subject, other.subject) &&
        sameOptionalId(ac.parent, other.parent) &&
        bytesEqual(ac.position, other.position)
      );
    }
    case "tree-delete":
      return idsEqual(ac.subject, (bc as typeof ac).subject);
    case "future": {
      const other = bc as typeof ac;
      if (a.container.containerType === CodecContainerType.Counter) {
        const da = counterDelta(ac);
        const db = counterDelta(other);
        if (da !== undefined && db !== undefined) {
          return da === db || (Number.isNaN(da) && Number.isNaN(db));
        }
      }
      return (
        ac.property === other.property &&
        (jsonLossy ||
          changeValuesEqual(aRecord.keys, bRecord.keys, ac.value, other.value))
      );
    }
  }
}

function byteListMatchesBinary(
  bytes: Uint8Array,
  list: readonly ChangeLoroValue[],
): boolean {
  if (bytes.length !== list.length) return false;
  for (let i = 0; i < bytes.length; i += 1) {
    const item = list[i]!;
    const byte = bytes[i]!;
    if (item.type === "i64") {
      if (item.value !== BigInt(byte)) return false;
    } else if (item.type === "double") {
      if (item.value !== byte) return false;
    } else {
      return false;
    }
  }
  return true;
}

function changeLoroValuesEqual(
  aKeys: readonly string[],
  bKeys: readonly string[],
  aRoot: ChangeLoroValue,
  bRoot: ChangeLoroValue,
  jsonLossy: boolean,
): boolean {
  const MAX_EXACT_INTEGER = 1n << 53n;
  const pending: [ChangeLoroValue, ChangeLoroValue][] = [[aRoot, bRoot]];
  while (pending.length > 0) {
    const [a, b] = pending.pop()!;
    if (a.type === "double" && b.type === "double") {
      if (a.value !== b.value && !(Number.isNaN(a.value) && Number.isNaN(b.value))) {
        return false;
      }
      continue;
    }
    if (jsonLossy) {
      if (a.type === "i64" && b.type === "i64") {
        if (a.value !== b.value) {
          const absA = a.value < 0n ? -a.value : a.value;
          const absB = b.value < 0n ? -b.value : b.value;
          if (
            (absA <= MAX_EXACT_INTEGER && absB <= MAX_EXACT_INTEGER) ||
            Number(a.value) !== Number(b.value)
          ) {
            return false;
          }
        }
        continue;
      }
      if (a.type === "double" && b.type === "i64") {
        if (a.value !== Number(b.value)) return false;
        continue;
      }
      if (a.type === "i64" && b.type === "double") {
        if (Number(a.value) !== b.value) return false;
        continue;
      }
      if (
        (a.type === "double" && b.type === "null" && !Number.isFinite(a.value)) ||
        (a.type === "null" && b.type === "double" && !Number.isFinite(b.value))
      ) {
        continue;
      }
      if (a.type === "string" && b.type === "container-type") {
        if (a.value.startsWith("🦜:") && isContainerId(a.value.slice("🦜:".length))) {
          continue;
        }
        return false;
      }
      if (a.type === "container-type" && b.type === "string") {
        if (b.value.startsWith("🦜:") && isContainerId(b.value.slice("🦜:".length))) {
          continue;
        }
        return false;
      }
      if (a.type === "string" && b.type === "binary") {
        if (a.value.startsWith(LORO_JSON_BINARY_PREFIX)) {
          try {
            if (
              bytesEqual(
                decodeJsonBinaryBase64(a.value.slice(LORO_JSON_BINARY_PREFIX.length)),
                b.value,
              )
            ) {
              continue;
            }
          } catch {
            return false;
          }
        }
        return false;
      }
      if (a.type === "binary" && b.type === "string") {
        if (b.value.startsWith(LORO_JSON_BINARY_PREFIX)) {
          try {
            if (
              bytesEqual(
                decodeJsonBinaryBase64(b.value.slice(LORO_JSON_BINARY_PREFIX.length)),
                a.value,
              )
            ) {
              continue;
            }
          } catch {
            return false;
          }
        }
        return false;
      }
      if (a.type === "binary" && b.type === "list") {
        if (!byteListMatchesBinary(a.value, b.value)) return false;
        continue;
      }
      if (a.type === "list" && b.type === "binary") {
        if (!byteListMatchesBinary(b.value, a.value)) return false;
        continue;
      }
    }
    if (a.type !== b.type) return false;
    switch (a.type) {
      case "null":
        break;
      case "bool":
      case "i64":
      case "string":
      case "container-type":
        if (a.value !== (b as typeof a).value) return false;
        break;
      case "binary":
        if (!bytesEqual(a.value, (b as typeof a).value)) return false;
        break;
      case "list": {
        const other = b as typeof a;
        if (a.value.length !== other.value.length) return false;
        for (let i = 0; i < a.value.length; i += 1) {
          pending.push([a.value[i]!, other.value[i]!]);
        }
        break;
      }
      case "map": {
        const other = b as typeof a;
        if (a.value.length !== other.value.length) return false;
        const bMap = new Map<string, ChangeLoroValue>();
        for (const [keyIdx, val] of other.value) {
          const key = bKeys[Number(keyIdx)];
          if (key === undefined) return false;
          bMap.set(key, val);
        }
        if (bMap.size !== a.value.length) return false;
        for (const [keyIdx, val] of a.value) {
          const key = aKeys[Number(keyIdx)];
          if (key === undefined) return false;
          const bVal = bMap.get(key);
          if (bVal === undefined) return false;
          pending.push([val, bVal]);
        }
        break;
      }
    }
  }
  return true;
}

function changeValuesEqual(
  aKeys: readonly string[],
  bKeys: readonly string[],
  a: ChangeValue,
  b: ChangeValue,
): boolean {
  if (a.type !== b.type) return false;
  switch (a.type) {
    case "null":
    case "delete-once":
    case "delete-sequence":
      return true;
    case "bool":
    case "i64":
    case "string":
    case "container-index":
    case "delta-int":
      return a.value === (b as typeof a).value;
    case "double": {
      const bv = (b as typeof a).value;
      return a.value === bv || (Number.isNaN(a.value) && Number.isNaN(bv));
    }
    case "binary":
      return bytesEqual(a.value, (b as typeof a).value);
    case "loro-value":
      return changeLoroValuesEqual(aKeys, bKeys, a.value, (b as typeof a).value, false);
    case "mark-start": {
      const other = b as typeof a;
      return (
        a.info === other.info &&
        a.length === other.length &&
        aKeys[Number(a.keyIndex)] === bKeys[Number(other.keyIndex)] &&
        changeLoroValuesEqual(aKeys, bKeys, a.value, other.value, false)
      );
    }
    case "tree-move": {
      const other = b as typeof a;
      return (
        a.targetIndex === other.targetIndex &&
        a.parentIsNull === other.parentIsNull &&
        a.position === other.position &&
        a.parentIndex === other.parentIndex
      );
    }
    case "list-move": {
      const other = b as typeof a;
      return (
        a.from === other.from &&
        a.fromPeerIndex === other.fromPeerIndex &&
        a.lamport === other.lamport
      );
    }
    case "list-set": {
      const other = b as typeof a;
      return (
        a.peerIndex === other.peerIndex &&
        a.lamport === other.lamport &&
        changeLoroValuesEqual(aKeys, bKeys, a.value, other.value, false)
      );
    }
    case "raw-tree-move": {
      const other = b as typeof a;
      return (
        a.subjectPeerIndex === other.subjectPeerIndex &&
        a.subjectCounter === other.subjectCounter &&
        a.positionIndex === other.positionIndex &&
        a.parentIsNull === other.parentIsNull &&
        a.parentPeerIndex === other.parentPeerIndex &&
        a.parentCounter === other.parentCounter
      );
    }
    case "future": {
      const other = b as typeof a;
      return a.tag === other.tag && bytesEqual(a.data, other.data);
    }
  }
}

function collectCreatedChildren(
  record: HistoryRecord,
  visit: (parent: CodecContainerId, child: CodecContainerId) => void,
): void {
  const peer = record.change.id.peer;
  for (const op of record.change.operations) {
    const content = op.content;
    switch (content.type) {
      case "map-insert":
        if (content.value.type === "container-type") {
          visit(op.container, {
            kind: "normal",
            peer,
            counter: op.counter,
            containerType: containerTypeFromRawByte(content.value.value),
          });
        } else if (content.value.type === "binary") {
          const mergeableType = parseMergeableMarker(
            op.container,
            content.key,
            content.value.value,
          );
          if (mergeableType !== undefined) {
            visit(
              op.container,
              newMergeableContainerId(op.container, content.key, mergeableType),
            );
          }
        }
        break;
      case "list-insert":
      case "movable-list-insert":
        for (let i = 0; i < content.values.length; i += 1) {
          const item = content.values[i]!;
          if (item.type === "container-type") {
            visit(op.container, {
              kind: "normal",
              peer,
              counter: op.counter + i,
              containerType: containerTypeFromRawByte(item.value),
            });
          }
        }
        break;
      case "movable-list-set":
        if (content.value.type === "container-type") {
          visit(op.container, {
            kind: "normal",
            peer,
            counter: op.counter,
            containerType: containerTypeFromRawByte(content.value.value),
          });
        }
        break;
      case "tree-create":
      case "tree-move":
      case "tree-delete":
        visit(op.container, {
          kind: "normal",
          peer: content.subject.peer,
          counter: content.subject.counter,
          containerType: CodecContainerType.Map,
        });
        break;
    }
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * Port of `AppDag::set_version_by_fast_snapshot_import` (`loro_dag.rs:761-813`,
 * #1439): validate shallow start_version/start_frontiers against raw change
 * blocks before any history merging occurs.
 */
function validateShallowSnapshotMetadata(
  oplogEntries: readonly SstableEntry[],
  startVersion: VersionVector,
  startFrontiers: readonly CodecId[],
): void {
  const hasPositiveStart = startVersion
    ._codecEntriesUnsorted()
    .some(({ counter }) => counter > 0);
  if (startFrontiers.length === 0) {
    if (hasPositiveStart) {
      throw new Error(
        "Decode data corruption: empty shallow root has non-zero start version",
      );
    }
    return;
  }

  const entriesByPeer = new Map<
    bigint,
    { readonly entry: SstableEntry; readonly start: CodecId }[]
  >();
  for (const entry of oplogEntries) {
    if (entry.key.length !== 12) continue;
    const start = decodeChangeBlockKey(entry.key);
    getOrCreate(entriesByPeer, start.peer, () => []).push({ entry, start });
  }
  for (const list of entriesByPeer.values()) {
    list.sort((left, right) => left.start.counter - right.start.counter);
  }
  const decodedCache = new Map<SstableEntry, readonly HistoryRecord[]>();
  const isMultiHead = startFrontiers.length > 1;
  let anyRootHasDeps = false;

  for (const id of startFrontiers) {
    if (id.counter < 0) {
      throw new Error("Decode data corruption: negative shallow root counter");
    }
    if ((startVersion.get(id.peer) ?? 0) !== id.counter) {
      throw new Error(
        "Decode data corruption: shallow start version does not match root frontiers",
      );
    }
    const peerEntries = entriesByPeer.get(id.peer) ?? [];
    const low = lowerBound(
      peerEntries.length,
      (i) => peerEntries[i]!.start.counter <= id.counter,
    );
    const candidate = peerEntries[low - 1];
    if (candidate === undefined) {
      throw new Error("Decode data corruption: shallow root change block is missing");
    }
    let records = decodedCache.get(candidate.entry);
    if (records === undefined) {
      records = readValidatedChangeBlock(candidate.entry, candidate.start, true);
      decodedCache.set(candidate.entry, records);
    }
    const record = records.find(
      ({ change }) =>
        change.id.peer === id.peer &&
        change.id.counter <= id.counter &&
        id.counter < change.id.counter + changeLength(change),
    );
    if (record === undefined) {
      throw new Error("Decode data corruption: shallow root change is missing");
    }
    if (record.change.id.counter !== id.counter) {
      throw new Error(
        "Decode data corruption: shallow root frontier is not at its change start",
      );
    }
    if (isMultiHead && changeLength(record.change) > 1) {
      throw new Error(
        "Decode data corruption: multi-head shallow root head shares a change node",
      );
    }
    if (record.change.dependencies.length > 0) {
      anyRootHasDeps = true;
      for (const dep of record.change.dependencies) {
        if (dep.counter < 0 || dep.counter >= (startVersion.get(dep.peer) ?? 0)) {
          throw new Error(
            "Decode data corruption: shallow root dependency is outside start version",
          );
        }
      }
    }
  }
  if (!anyRootHasDeps && hasPositiveStart) {
    throw new Error(
      "Decode data corruption: shallow root without dependencies has non-zero start version",
    );
  }
}

/**
 * Port of Rust's `DagCausalIter` (`crates/loro-internal/src/dag/iter.rs`, #1336):
 * deterministic topological order replaying larger peer first, keeping each peer
 * in ascending counter order and continuing with the same peer's newly unlocked
 * successors first.
 */
function sortRecordsCausalDag(records: readonly HistoryRecord[]): HistoryRecord[] {
  const n = records.length;
  if (n <= 1) return records.slice();

  const byPeer = new Map<bigint, number[]>();
  for (let i = 0; i < n; i += 1) {
    getOrCreate(byPeer, records[i]!.change.id.peer, () => []).push(i);
  }
  for (const indices of byPeer.values()) {
    indices.sort((a, b) => records[a]!.change.id.counter - records[b]!.change.id.counter);
  }

  const inDegree = new Int32Array(n);
  const succ: number[][] = Array.from({ length: n }, () => []);
  const edgeSets: Set<number>[] = Array.from({ length: n }, () => new Set<number>());
  const addEdge = (from: number, to: number): void => {
    if (from === to) return;
    if (edgeSets[from]!.has(to)) return;
    edgeSets[from]!.add(to);
    succ[from]!.push(to);
    inDegree[to] = inDegree[to]! + 1;
  };

  for (let i = 0; i < n; i += 1) {
    for (const dep of records[i]!.change.dependencies) {
      const peerIndices = byPeer.get(dep.peer);
      if (peerIndices === undefined) continue;
      const pos =
        lowerBound(
          peerIndices.length,
          (k) => records[peerIndices[k]!]!.change.id.counter <= dep.counter,
        ) - 1;
      if (pos < 0) continue;
      const depIdx = peerIndices[pos]!;
      const depChange = records[depIdx]!.change;
      if (dep.counter < depChange.id.counter + changeLength(depChange)) {
        addEdge(depIdx, i);
      }
    }
  }

  // Enforce per-peer ascending counter order even for concurrent same-peer records.
  for (const indices of byPeer.values()) {
    for (let k = 1; k < indices.length; k += 1) {
      addEdge(indices[k - 1]!, indices[k]!);
    }
  }

  const compareAsc = (a: number, b: number): number =>
    compareIds(records[a]!.change.id, records[b]!.change.id);
  const stack: number[] = [];
  const inStack = new Uint8Array(n);
  for (let i = 0; i < n; i += 1) {
    if (inDegree[i] === 0) {
      stack.push(i);
      inStack[i] = 1;
    }
  }
  // Sort ascending so LIFO pop visits the larger peer first.
  stack.sort(compareAsc);

  const out: HistoryRecord[] = [];
  const emitted = new Uint8Array(n);
  while (stack.length > 0) {
    const cur = stack.pop()!;
    inStack[cur] = 0;
    if (emitted[cur]) continue;
    emitted[cur] = 1;
    const curRecord = records[cur]!;
    out.push(curRecord);
    const curPeer = curRecord.change.id.peer;
    const ready: number[] = [];
    for (const next of succ[cur]!) {
      inDegree[next] = inDegree[next]! - 1;
      if (inDegree[next] === 0 && !inStack[next] && !emitted[next]) {
        ready.push(next);
      }
    }
    if (ready.length > 0) {
      // Push different peers ascending (larger peer pops first), then same peer last (pops first).
      ready.sort((a, b) => {
        const aSame = records[a]!.change.id.peer === curPeer ? 1 : 0;
        const bSame = records[b]!.change.id.peer === curPeer ? 1 : 0;
        return aSame !== bSame ? aSame - bSame : compareAsc(a, b);
      });
      for (const next of ready) {
        if (!inStack[next]) {
          stack.push(next);
          inStack[next] = 1;
        }
      }
    }
  }

  if (out.length < n) {
    const remaining: HistoryRecord[] = [];
    for (let i = 0; i < n; i += 1) {
      if (!emitted[i]) remaining.push(records[i]!);
    }
    remaining.sort(compareHistoryRecords);
    appendAll(out, remaining);
  }
  return out;
}

function stripUnknownFromDiff(diff: Diff): Diff {
  if (diff.type !== "map") return diff;
  let hasUnknown = false;
  for (const value of Object.values(diff.updated)) {
    if (value instanceof LoroUnknown) {
      hasUnknown = true;
      break;
    }
  }
  if (!hasUnknown) return diff;
  const updated: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(diff.updated)) {
    if (value instanceof LoroUnknown) continue;
    updated[key] = value;
  }
  return { type: "map", updated };
}

function diffContainsUnknownContainer(diff: Diff | JsonDiff | undefined): boolean {
  if (diff === undefined) return false;
  const hasUnknownId = (value: unknown): boolean => {
    const cid = diffContainerId(value);
    return cid !== undefined && typeof parseContainerId(cid).containerType !== "string";
  };
  if (diff.type === "map") {
    return Object.values(diff.updated ?? {}).some(hasUnknownId);
  }
  if (diff.type === "list") {
    return (diff.diff ?? []).some(
      (item) => "insert" in item && item.insert.some(hasUnknownId),
    );
  }
  return false;
}

function decodeJsonOwnedValue(
  raw: unknown,
  registerKey: (key: string) => number,
): ChangeValue {
  if (raw === null || raw === undefined) return { type: "null" };
  if (typeof raw === "boolean") return { type: "bool", value: raw };
  if (typeof raw === "number") return encodeNumberValue(raw);
  if (typeof raw === "string") return { type: "string", value: raw };
  if (typeof raw === "object" && "value_type" in raw && "value" in raw) {
    const typed = raw as { value_type: string; value: unknown };
    switch (typed.value_type) {
      case "null":
        return { type: "null" };
      case "bool":
        return { type: "bool", value: Boolean(typed.value) };
      case "i64":
        return { type: "i64", value: BigInt(typed.value as number | string) };
      case "double":
        return { type: "double", value: Number(typed.value) };
      case "string":
        return { type: "string", value: String(typed.value) };
      case "binary":
        return {
          type: "binary",
          value:
            typed.value instanceof Uint8Array
              ? typed.value.slice()
              : Uint8Array.from(typed.value as number[]),
        };
      case "list":
        return {
          type: "loro-value",
          value: decodeJsonOwnedLoroValue(typed, registerKey),
        };
      case "map":
        return {
          type: "loro-value",
          value: decodeJsonOwnedLoroValue(typed, registerKey),
        };
    }
  }
  throw new TypeError("unsupported JSON unknown op value");
}

function decodeJsonOwnedLoroValue(
  raw: unknown,
  registerKey: (key: string) => number,
  depth = 0,
): ChangeLoroValue {
  if (raw === null || raw === undefined) return { type: "null" };
  if (typeof raw === "boolean") return { type: "bool", value: raw };
  if (typeof raw === "number") return encodeNumberValue(raw);
  if (typeof raw === "string") return { type: "string", value: raw };
  if (typeof raw === "object" && "value_type" in raw && "value" in raw) {
    const typed = raw as { value_type: string; value: unknown };
    switch (typed.value_type) {
      case "null":
        return { type: "null" };
      case "bool":
        return { type: "bool", value: Boolean(typed.value) };
      case "i64":
        return { type: "i64", value: BigInt(typed.value as number | string) };
      case "double":
        return { type: "double", value: Number(typed.value) };
      case "string":
        return { type: "string", value: String(typed.value) };
      case "binary":
        return {
          type: "binary",
          value:
            typed.value instanceof Uint8Array
              ? typed.value.slice()
              : Uint8Array.from(typed.value as number[]),
        };
      case "list":
        if (depth + 1 > MAX_JSON_VALUE_DEPTH) {
          throw new RangeError(
            `JSON value nesting depth exceeds ${MAX_JSON_VALUE_DEPTH}`,
          );
        }
        return {
          type: "list",
          value: (typed.value as unknown[]).map((item) =>
            decodeJsonOwnedLoroValue(item, registerKey, depth + 1),
          ),
        };
      case "map":
        if (depth + 1 > MAX_JSON_VALUE_DEPTH) {
          throw new RangeError(
            `JSON value nesting depth exceeds ${MAX_JSON_VALUE_DEPTH}`,
          );
        }
        return {
          type: "map",
          value: Object.entries(typed.value as Record<string, unknown>).map(([k, v]) => [
            BigInt(registerKey(k)),
            decodeJsonOwnedLoroValue(v, registerKey, depth + 1),
          ]),
        };
    }
  }
  throw new TypeError("unsupported JSON unknown op value");
}
