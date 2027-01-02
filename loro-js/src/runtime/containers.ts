import { CounterSum } from "./counter";
import { bytesEqual, bytesToHex } from "../codec/bytes";
import {
  containerTypeFromHistoricalByte,
  containerTypeToHistoricalByte,
} from "../codec/container-id";
import { PostcardReader, PostcardWriter } from "../codec/postcard";
import type { ContainerId as CodecContainerId, Id as CodecId } from "../codec/types";
import {
  formatContainerId,
  formatTreeId,
  parseContainerId,
  parsePeerId,
  parseTreeId,
} from "./ids";
import {
  compareBytes,
  compareIds,
  compareWriters,
  deepValuesEqual,
  sameOptionalId,
} from "./internal";
import type { LoroDoc } from "./document";
import {
  createPeerJitterRng,
  fractionalIndexBetween,
  fractionalIndexesBetween,
} from "./fractional-index";
import { updateTextByLineMyers, updateTextMyers } from "./text-diff";
import { MovableListState, type MovableElement } from "./movable-list";
import { OrderedIndex } from "./ordered-index";
import { SequenceIndex, SequenceSpan } from "./sequence-index";
import type { SequenceIdRun } from "./sequence-index";
import { TextStyleIndex } from "./text-style-index";
import { containerToTree, containerToTreeSlice } from "./container-tree";
import type {
  ContainerID,
  ContainerNode,
  ContainerTreeOptions,
  ContainerTreeSlice,
  ContainerTreeText,
  ContainerType,
  Delta,
  ElemId,
  LoroEventBatch,
  PeerID,
  Side,
  Subscription,
  TextPosType,
  TextUpdateOptions,
  TreeID,
  TreeNodeJSON,
  TreeNodeShallowValue,
  TreeNodeValue,
  Value,
  ValueWithContainerID,
} from "./types";

export type RuntimeValue =
  | string
  | number
  | boolean
  | null
  | Uint8Array
  | RuntimeValue[]
  | { [key: string]: RuntimeValue }
  | LoroContainer;

export interface LastWriter {
  readonly peer: bigint;
  readonly lamport: number;
}

export interface SequenceElement {
  readonly id: CodecId;
  lamport: number;
  value: RuntimeValue;
  deleted: boolean;
  originLeft: CodecId | undefined;
  originRight: CodecId | undefined;
  deletedBy?: CodecId[] | undefined;
  deletedByPeer?: bigint | undefined;
  deletedByCounter?: number | undefined;
}

export type CausalVersion = ReadonlyMap<bigint, number>;

/**
 * Detached internal state of a List, MovableList, or Text, returned by
 * `_swapState`. The document swaps a snapshot-hydrated state out while it
 * rebuilds the container from history, and can install it again later.
 */
export interface SequenceContainerState {
  readonly sequence: SequenceIndex<SequenceElement> | SequenceIndex<TextElement>;
}

interface ListState extends SequenceContainerState {
  readonly sequence: SequenceIndex<SequenceElement>;
  readonly detachedCounter: number;
}

interface MovableListSwapState extends SequenceContainerState {
  readonly movable: MovableListState;
}

interface TextState extends SequenceContainerState {
  readonly sequence: SequenceIndex<TextElement>;
  readonly detachedCounter: number;
  readonly styleIndex: TextStyleIndex<TextStyle>;
  readonly styleVersion: CausalVersion | undefined;
  readonly anchorStarts: Map<bigint, number[]>;
}

interface ParentLink {
  readonly container: LoroContainer;
  readonly binding?:
    | { readonly kind: "map"; readonly key: string }
    | { readonly kind: "sequence"; readonly element: SequenceElement }
    | { readonly kind: "movable"; readonly element: MovableElement }
    | { readonly kind: "tree"; readonly record: TreeNodeRecord };
}

export abstract class LoroContainer {
  _doc: LoroDoc | undefined;
  _codecId: CodecContainerId | undefined;
  _containerId: ContainerID | undefined;
  _parentLink: ParentLink | undefined;
  _attached: LoroContainer | undefined;

  abstract kind(): ContainerType;
  abstract toJSON(): unknown;
  abstract _reset(): void;

  free(): void {}

  get id(): ContainerID {
    return this._containerId ?? (`cid:0@0:${this.kind()}` as ContainerID);
  }

  isAttached(): boolean {
    return this._doc !== undefined;
  }

  getAttached(): this | undefined {
    return (this.isAttached() ? this : this._attached) as this | undefined;
  }

  parent(): LoroContainer | undefined {
    return this._parentLink?.container;
  }

  isDeleted(): boolean {
    return this._doc?._isContainerUnreachable(this) ?? false;
  }

  subscribe(listener: (event: LoroEventBatch) => void): Subscription {
    if (this._doc === undefined) {
      throw new Error("Document is not attached");
    }
    return this._doc._subscribeContainer(this, listener);
  }

  getShallowValue(): unknown {
    return this.toJSON();
  }

  _attach(doc: LoroDoc, id: CodecContainerId, parent: LoroContainer | undefined): void {
    this._doc = doc;
    this._codecId = id;
    this._containerId = formatContainerId(id);
    this._parentLink = parent === undefined ? undefined : { container: parent };
  }

  _setParentBinding(
    parent: LoroContainer,
    binding: NonNullable<ParentLink["binding"]>,
  ): void {
    this._parentLink = { container: parent, binding };
  }

  _ensureHydrated(): void {
    this._doc?._ensureContainerHydrated(this);
  }
}

export interface MapRecord {
  value: RuntimeValue | undefined;
  rawValue: RuntimeValue | undefined;
  deleted: boolean;
  writer: LastWriter;
}

interface MapKeyRecord {
  readonly key: string;
}

export class LoroMap<
  T extends Record<string, unknown> = Record<string, unknown>,
> extends LoroContainer {
  readonly _entries = new Map<string, MapRecord>();
  readonly _keyIndex = new OrderedIndex<MapKeyRecord>((left, right) =>
    left.key < right.key ? -1 : left.key > right.key ? 1 : 0,
  );
  readonly _keyRecords = new Map<string, MapKeyRecord>();

  kind(): "Map" {
    return "Map";
  }

  get<Key extends keyof T>(key: Key): T[Key] | undefined;
  get(key: string): unknown;
  get(key: string): unknown {
    this._ensureHydrated();
    const record = this._entries.get(key);
    return record === undefined || record.deleted
      ? undefined
      : cloneRuntimeValue(record.value!);
  }

  set<Key extends keyof T>(key: Key, value: T[Key]): void;
  set(key: string, value: unknown): void;
  set(key: string, value: unknown): void {
    this._ensureHydrated();
    if (isContainer(value)) {
      throw new TypeError("use setContainer() to attach a child container");
    }
    if (this._doc === undefined) {
      this._applyValue(key, normalizeDetachedValue(value), { peer: 0n, lamport: 0 });
      return;
    }
    this._doc._mapSet(this, key, value);
  }

  insert(key: string, value: unknown): void {
    this.set(key, value);
  }

  delete(key: string): void {
    this._ensureHydrated();
    if (this._doc === undefined) {
      if (this._entries.has(key)) this._removeVisibleKey(key);
      this._entries.delete(key);
      return;
    }
    this._doc._mapDelete(this, key);
  }

  clear(): void {
    for (const key of this.keys()) this.delete(key);
  }

  keys(): string[] {
    this._ensureHydrated();
    return this._keyIndex.values().map(({ key }) => key);
  }

  values(): unknown[] {
    return this.keys().map((key) => this.get(key));
  }

  entries(): [string, unknown][] {
    return this.keys().map((key) => [key, this.get(key)]);
  }

  get size(): number {
    this._ensureHydrated();
    return this._keyIndex.size;
  }

  setContainer<C extends Container>(key: string, child: C): C {
    assertNoUnknownContainer(child);
    this._ensureHydrated();
    if (this._doc === undefined) {
      this._applyValue(key, child, { peer: 0n, lamport: 0 });
      return child;
    }
    return this._doc._mapSetContainer(this, key, child);
  }

  insertContainer<C extends Container>(key: string, child: C): C {
    return this.setContainer(key, child);
  }

  getOrCreateContainer<C extends Container>(key: string, child: C): C {
    const current = this.get(key);
    if (current === undefined || current === null) return this.setContainer(key, child);
    if (isContainer(current) && current.kind() === child.kind()) return current as C;
    throw new TypeError(`map key ${key} already contains an incompatible value`);
  }

  ensureMergeableMap(key: string): LoroMap {
    return this._ensureMergeable(key, "Map") as LoroMap;
  }

  ensureMergeableList(key: string): LoroList {
    return this._ensureMergeable(key, "List") as LoroList;
  }

  ensureMergeableMovableList(key: string): LoroMovableList {
    return this._ensureMergeable(key, "MovableList") as LoroMovableList;
  }

  ensureMergeableText(key: string): LoroText {
    return this._ensureMergeable(key, "Text") as LoroText;
  }

  ensureMergeableTree(key: string): LoroTree {
    return this._ensureMergeable(key, "Tree") as LoroTree;
  }

  ensureMergeableCounter(key: string): LoroCounter {
    return this._ensureMergeable(key, "Counter") as LoroCounter;
  }

  getLastEditor(key: string): string | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    return this._entries.get(key)?.writer.peer.toString();
  }

  /** The winning write at this version, including a retained deletion. */
  getLastEditId(key: string): { peer: string; lamport: number } | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    const writer = this._entries.get(key)?.writer;
    return writer && { peer: writer.peer.toString(), lamport: writer.lamport };
  }

  toJSON(): Record<string, unknown> {
    return Object.fromEntries(
      this.keys().map((key) => [key, runtimeValueToJson(this._entries.get(key)!.value!)]),
    );
  }

  override getShallowValue(): Record<string, unknown> {
    return Object.fromEntries(
      this.keys().map((key) => [
        key,
        runtimeValueToShallow(this._entries.get(key)!.value!),
      ]),
    );
  }

  getDeepValueWithID(): ValueWithContainerID {
    return containerDeepValueWithId(this) as ValueWithContainerID;
  }

  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "Map" }> {
    return containerToTree(this, args[0]) as Extract<
      ContainerNode<ContainerTreeText<A[0]>>,
      { type: "Map" }
    >;
  }

  _applyValue(
    key: string,
    value: RuntimeValue,
    writer: LastWriter,
    rawValue: RuntimeValue = value,
  ): void {
    const current = this._entries.get(key);
    if (current !== undefined && compareWriters(current.writer, writer) > 0) return;
    if (current === undefined || current.deleted) this._addVisibleKey(key);
    this._entries.set(key, { value, rawValue, deleted: false, writer });
    if (value instanceof LoroContainer) {
      value._setParentBinding(this, { kind: "map", key });
    }
  }

  _applyDelete(key: string, writer: LastWriter): void {
    const current = this._entries.get(key);
    if (current !== undefined && compareWriters(current.writer, writer) > 0) return;
    if (current !== undefined && !current.deleted) this._removeVisibleKey(key);
    this._entries.set(key, {
      value: undefined,
      rawValue: undefined,
      deleted: true,
      writer,
    });
  }

  _replaceRecord(key: string, record: MapRecord | undefined): void {
    const current = this._entries.get(key);
    if (current !== undefined && !current.deleted) this._removeVisibleKey(key);
    if (record === undefined) {
      this._entries.delete(key);
      return;
    }
    this._entries.set(key, record);
    if (!record.deleted) {
      this._addVisibleKey(key);
      if (record.value instanceof LoroContainer) {
        record.value._setParentBinding(this, { kind: "map", key });
      }
    }
  }

  _reset(): void {
    this._entries.clear();
    this._keyIndex.clear();
    this._keyRecords.clear();
  }

  private _addVisibleKey(key: string): void {
    let record = this._keyRecords.get(key);
    if (record === undefined) {
      record = { key };
      this._keyRecords.set(key, record);
    }
    this._keyIndex.add(record);
  }

  private _removeVisibleKey(key: string): void {
    const record = this._keyRecords.get(key);
    if (record !== undefined) this._keyIndex.delete(record);
  }

  private _ensureMergeable(key: string, type: ContainerType): Container {
    this._ensureHydrated();
    if (this._doc === undefined) {
      throw new Error("cannot ensure a mergeable child on a detached map");
    }
    return this._doc._mapEnsureMergeable(this, key, type);
  }
}

export class LoroList<T = unknown> extends LoroContainer {
  _sequence = new SequenceIndex<SequenceElement>();
  _detachedCounter = 0;

  get _elements(): SequenceElement[] {
    this._ensureHydrated();
    return this._sequence.all();
  }

  kind(): ContainerType {
    return "List";
  }

  get length(): number {
    this._ensureHydrated();
    return this._sequence.visibleLength;
  }

  get(index: number): T | undefined {
    this._ensureHydrated();
    return cloneRuntimeValue(this._sequence.atVisible(index)?.value) as T | undefined;
  }

  toArray(): T[] {
    return this._visibleElements().map((element) =>
      cloneRuntimeValue(element.value),
    ) as T[];
  }

  insert(pos: number, value: T): void {
    this._validateInsertPosition(pos);
    if (isContainer(value))
      throw new TypeError("use insertContainer() to attach a child container");
    if (this._doc === undefined) {
      this._insertVisible(
        pos,
        [normalizeDetachedValue(value)],
        [this._nextDetachedId()],
        [0],
      );
      return;
    }
    this._doc._listInsert(this, pos, value);
  }

  push(value: T): void {
    this.insert(this.length, value);
  }

  delete(pos: number, len: number): void {
    validateRange(pos, len, this.length);
    if (len === 0) return;
    if (this._doc === undefined) {
      for (const element of this._sequence.visibleRange(pos, pos + len))
        this._sequence.setDeleted(element, true);
      return;
    }
    this._doc._sequenceDelete(this, pos, len);
  }

  clear(): void {
    this.delete(0, this.length);
  }

  pop(): T | undefined {
    if (this.length === 0) return undefined;
    const value = this.get(this.length - 1);
    this.delete(this.length - 1, 1);
    return (isContainer(value) ? value.id : value) as T | undefined;
  }

  insertContainer<C extends Container>(pos: number, child: C): C {
    assertNoUnknownContainer(child);
    this._validateInsertPosition(pos);
    if (this._doc === undefined) {
      this._insertVisible(pos, [child], [this._nextDetachedId()], [0]);
      return child;
    }
    return this._doc._listInsertContainer(this, pos, child);
  }

  pushContainer<C extends Container>(child: C): C {
    return this.insertContainer(this.length, child);
  }

  getIdAt(pos: number): { peer: string; counter: number } | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    const id = this._sequence.atVisible(pos)?.id;
    return id === undefined
      ? undefined
      : { peer: id.peer.toString(), counter: id.counter };
  }

  getCursor(pos: number, side: Side = 0): Cursor | undefined {
    assertValidSide(side);
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    if (!Number.isSafeInteger(pos) || pos < 0) return undefined;
    const length = this.length;
    if (length === 0) return new Cursor(this.id, undefined, side === 0 ? -1 : side, 0);
    if (pos >= length) return new Cursor(this.id, undefined, 1, length);
    return new Cursor(this.id, this._sequence.atVisible(pos)!.id, side, pos);
  }

  toJSON(): unknown[] {
    return this._visibleElements().map((element) => runtimeValueToJson(element.value));
  }

  override getShallowValue(): unknown[] {
    return this._visibleElements().map((element) => runtimeValueToShallow(element.value));
  }

  getDeepValueWithID(): ValueWithContainerID {
    return containerDeepValueWithId(this) as ValueWithContainerID;
  }

  getRangeValue(start: number, end: number): Value[] {
    const length = this.length;
    const from = Math.max(0, Math.min(length, Math.trunc(start)));
    const to = Math.max(0, Math.min(length, Math.trunc(end)));
    if (from >= to) return [];
    return this._valuesRange(from, to).map((value) =>
      isContainer(value)
        ? (value.toJSON() as Value)
        : (runtimeValueToJson(value as RuntimeValue) as Value),
    );
  }

  getRangeDeepValueWithID(start: number, end: number): (ValueWithContainerID | Value)[] {
    const length = this.length;
    const from = Math.max(0, Math.min(length, Math.trunc(start)));
    const to = Math.max(0, Math.min(length, Math.trunc(end)));
    if (from >= to) return [];
    return this._valuesRange(from, to).map(
      (value) =>
        runtimeValueDeepWithId(value as RuntimeValue) as ValueWithContainerID | Value,
    );
  }

  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    this: LoroMovableList<T>,
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "MovableList" }>;
  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    this: LoroList<T>,
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "List" }>;
  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "List" | "MovableList" }> {
    return containerToTree(this, args[0]) as Extract<
      ContainerNode<ContainerTreeText<A[0]>>,
      { type: "List" | "MovableList" }
    >;
  }

  toContainerTreeSlice<A extends [options?: ContainerTreeOptions]>(
    start: number,
    end: number,
    ...args: A
  ): ContainerTreeSlice<ContainerTreeText<A[0]>> {
    return containerToTreeSlice(this, start, end, args[0]) as ContainerTreeSlice<
      ContainerTreeText<A[0]>
    >;
  }

  _visibleElements(): SequenceElement[] {
    this._ensureHydrated();
    return this._sequence.visible();
  }

  _visibleElementsRange(start: number, end: number): SequenceElement[] {
    this._ensureHydrated();
    return this._sequence.visibleRange(start, end);
  }

  _rawValuesRange(start: number, end: number): RuntimeValue[] {
    this._ensureHydrated();
    return this._sequence.visibleRange(start, end).map((element) => element.value);
  }

  _valuesRange(start: number, end: number): unknown[] {
    this._ensureHydrated();
    return this._sequence
      .visibleRange(start, end)
      .map((element) => cloneRuntimeValue(element.value));
  }

  _visibleElementAt(position: number): SequenceElement | undefined {
    this._ensureHydrated();
    return this._sequence.atVisible(position);
  }

  _insertVisible(
    position: number,
    values: readonly RuntimeValue[],
    ids: readonly CodecId[],
    lamports: readonly number[],
  ): void {
    const elements = buildSequenceElements(values, ids, lamports);
    this._sequence.insertAtVisible(position, elements);
    this._bindChildren(elements);
  }

  _insertFugue(
    position: number,
    values: readonly RuntimeValue[],
    ids: readonly CodecId[],
    lamports: readonly number[],
    causalVersion: CausalVersion,
  ): void {
    const elements = buildSequenceElements(values, ids, lamports);
    insertFugueElements(this._sequence, position, elements, causalVersion);
    this._bindChildren(elements);
  }

  _deleteIdSpan(startId: CodecId, length: number, deletedBy?: CodecId): void {
    this._sequence.deleteIdSpan(startId, length, deletedBy);
  }

  _validateInsertPosition(position: number): void {
    if (!Number.isSafeInteger(position) || position < 0 || position > this.length) {
      throw new RangeError(`list position ${position} is out of range`);
    }
  }

  _nextDetachedId(): CodecId {
    return { peer: 0n, counter: this._detachedCounter++ };
  }

  _reset(): void {
    for (const element of this._sequence.visible()) {
      if (element.value instanceof LoroContainer) {
        element.value._parentLink = { container: this };
      }
    }
    this._sequence.reset();
    this._detachedCounter = 0;
  }

  /** Installs `state`, or an empty state, and returns the replaced state. */
  _swapState(state?: SequenceContainerState): SequenceContainerState {
    const previous: ListState = {
      sequence: this._sequence,
      detachedCounter: this._detachedCounter,
    };
    const next = state as ListState | undefined;
    this._sequence = next?.sequence ?? new SequenceIndex<SequenceElement>();
    this._detachedCounter = next?.detachedCounter ?? 0;
    this._sequence.forEachPhysicalRaw((element) => {
      if (element.value instanceof LoroContainer) this._bindChildren([element]);
    });
    return previous;
  }

  _bindChildren(elements: readonly SequenceElement[]): void {
    for (const element of elements) {
      if (element.value instanceof LoroContainer) {
        element.value._setParentBinding(this, { kind: "sequence", element });
      }
    }
  }
}

export interface TextElement extends SequenceElement {
  value: string;
  /** Set on a zero-width rich-text style anchor. */
  anchor?: TextAnchor | undefined;
  attributes?: Map<string, RuntimeValue> | undefined;
  attributeMeta?: Map<string, TextStyleMeta> | undefined;
  attributeHistory?: Map<string, TextStyleMeta[]> | undefined;
}

class TextRunBuffer {
  #text = "";
  readonly #utf16Ends: number[] = [];
  #lineBreakItems: number[] | undefined;

  static fromText(text: string): TextRunBuffer {
    const buffer = new TextRunBuffer();
    buffer.#text = text;
    let utf16End = 0;
    for (const value of text) {
      utf16End += value.length;
      buffer.#utf16Ends.push(utf16End);
    }
    return buffer;
  }

  static fromItems(items: Iterable<string>): TextRunBuffer {
    const buffer = new TextRunBuffer();
    const chunks: string[] = [];
    let utf16End = 0;
    for (const value of items) {
      chunks.push(value);
      utf16End += value.length;
      buffer.#utf16Ends.push(utf16End);
    }
    buffer.#text = chunks.join("");
    return buffer;
  }

  get length(): number {
    return this.#utf16Ends.length;
  }

  valueAt(offset: number): string {
    return this.textRange(offset, offset + 1);
  }

  textRange(start: number, end: number): string {
    const utf16Start = start === 0 ? 0 : this.#utf16Ends[start - 1]!;
    const utf16End = end === 0 ? 0 : this.#utf16Ends[end - 1]!;
    if (utf16Start === 0 && utf16End === this.#text.length) return this.#text;
    return this.#text.slice(utf16Start, utf16End);
  }

  utf16LengthAt(offset: number): number {
    const start = offset === 0 ? 0 : this.#utf16Ends[offset - 1]!;
    return this.#utf16Ends[offset]! - start;
  }

  lineBreakCountAt(item: number): number {
    const lineBreakItems = this.#ensureLineBreakItems();
    let low = 0;
    let high = lineBreakItems.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (lineBreakItems[middle]! < item) low = middle + 1;
      else high = middle;
    }
    let end = low;
    while (lineBreakItems[end] === item) end += 1;
    return end - low;
  }

  #ensureLineBreakItems(): number[] {
    if (this.#lineBreakItems !== undefined) return this.#lineBreakItems;
    const lineBreakItems: number[] = [];
    let start = 0;
    for (let item = 0; item < this.#utf16Ends.length; item += 1) {
      const end = this.#utf16Ends[item]!;
      for (let offset = start; offset < end; offset += 1) {
        if (this.#text.charCodeAt(offset) === 0x0a) lineBreakItems.push(item);
      }
      start = end;
    }
    this.#lineBreakItems = lineBreakItems;
    return lineBreakItems;
  }
}

const TEXT_NUMBER_STRIDE = 5;
const TEXT_PEER_STRIDE = 4;
const TEXT_COUNTER = 0;
const TEXT_LAMPORT = 1;
const TEXT_ORIGIN_LEFT_COUNTER = 2;
const TEXT_ORIGIN_RIGHT_COUNTER = 3;
const TEXT_DELETED_BY_COUNTER = 4;
const TEXT_ID_PEER = 0;
const TEXT_ORIGIN_LEFT_PEER = 1;
const TEXT_ORIGIN_RIGHT_PEER = 2;
const TEXT_DELETED_BY_PEER = 3;

class TextSequenceSpan extends SequenceSpan<TextElement> {
  #buffer = TextRunBuffer.fromText("");
  #bufferStart = 0;
  #length = 0;
  #numbers: number[] | undefined;
  #peers: (bigint | undefined)[] | undefined;
  #pendingStartPeer: bigint | undefined;
  #pendingStartCounter = 0;
  #pendingLamport = 0;
  #pendingOriginLeftPeer: bigint | undefined;
  #pendingOriginLeftCounter = 0;
  #pendingOriginRightPeer: bigint | undefined;
  #pendingOriginRightCounter = 0;
  #deletedBits = 0;
  #retained: Map<number, PackedTextElement> | undefined;
  #deletedBy: Map<number, CodecId[]> | undefined;

  static fromText(
    text: string,
    startId: CodecId,
    lamport: number,
    originLeft: CodecId | undefined,
    originRight: CodecId | undefined,
  ): TextSequenceSpan {
    const span = new TextSequenceSpan();
    span.#buffer = TextRunBuffer.fromText(text);
    span.#length = span.#buffer.length;
    span.#pendingStartPeer = startId.peer;
    span.#pendingStartCounter = startId.counter;
    span.#pendingLamport = lamport;
    span.#pendingOriginLeftPeer = originLeft?.peer;
    span.#pendingOriginLeftCounter = originLeft?.counter ?? 0;
    span.#pendingOriginRightPeer = originRight?.peer;
    span.#pendingOriginRightCounter = originRight?.counter ?? 0;
    return span;
  }

  static fromElements(elements: readonly TextElement[]): TextSequenceSpan {
    const span = new TextSequenceSpan();
    span.#buffer = TextRunBuffer.fromItems(elements.map(({ value }) => value));
    span.#length = elements.length;
    span.#numbers = [];
    span.#peers = [];
    for (let offset = 0; offset < elements.length; offset += 1) {
      const element = elements[offset]!;
      span.#numbers.push(
        element.id.counter,
        element.lamport,
        element.originLeft?.counter ?? 0,
        element.originRight?.counter ?? 0,
        element.deletedByCounter ?? 0,
      );
      span.#peers.push(
        element.id.peer,
        element.originLeft?.peer,
        element.originRight?.peer,
        element.deletedByPeer,
      );
      if (element.deleted) span.#deletedBits |= 2 ** offset;
      span.#deletedBy = setOffsetMap(span.#deletedBy, offset, element.deletedBy);
      span.retain(offset, element);
    }
    span.#deletedBits >>>= 0;
    return span;
  }

  get length(): number {
    return this.#length;
  }

  override idsAreUnique(): boolean {
    return true;
  }

  elementAt(offset: number): TextElement {
    return this.#retained?.get(offset) ?? new PackedTextElement(this, offset);
  }

  idAt(offset: number): CodecId {
    return {
      peer: this.peerAt(offset),
      counter: this.counterAt(offset),
    };
  }

  override peerAt(offset: number): bigint {
    return this.#peer(offset, TEXT_ID_PEER)!;
  }

  override counterAt(offset: number): number {
    return this.#number(offset, TEXT_COUNTER);
  }

  lamportAt(offset: number): number {
    return this.#number(offset, TEXT_LAMPORT);
  }

  deletedAt(offset: number): boolean {
    return ((this.#deletedBits >>> offset) & 1) !== 0;
  }

  setDeletedAt(offset: number, deleted: boolean): void {
    const bit = 2 ** offset;
    this.#deletedBits = deleted
      ? (this.#deletedBits | bit) >>> 0
      : (this.#deletedBits & ~bit) >>> 0;
  }

  metricsAt(
    offset: number,
    includeLineBreaks = true,
  ): {
    utf16: number;
    utf8: number;
    lineBreaks?: number;
  } {
    const value = this.valueAt(offset);
    const metrics: { utf16: number; utf8: number; lineBreaks?: number } = {
      utf16: this.#buffer.utf16LengthAt(this.#bufferStart + offset),
      utf8: utf8CodePointLength(value),
    };
    if (includeLineBreaks) {
      metrics.lineBreaks = this.#buffer.lineBreakCountAt(this.#bufferStart + offset);
    }
    return metrics;
  }

  slice(start: number, end: number): TextSequenceSpan {
    const output = new TextSequenceSpan();
    output.#buffer = this.#buffer;
    output.#bufferStart = this.#bufferStart + start;
    output.#length = end - start;
    if (this.#numbers === undefined) {
      output.#pendingStartPeer = this.#pendingStartPeer;
      output.#pendingStartCounter = this.#pendingStartCounter + start;
      output.#pendingLamport = this.#pendingLamport + start;
      output.#pendingOriginLeftPeer =
        start === 0 ? this.#pendingOriginLeftPeer : this.#pendingStartPeer;
      output.#pendingOriginLeftCounter =
        start === 0
          ? this.#pendingOriginLeftCounter
          : this.#pendingStartCounter + start - 1;
      output.#pendingOriginRightPeer = this.#pendingOriginRightPeer;
      output.#pendingOriginRightCounter = this.#pendingOriginRightCounter;
    } else {
      output.#numbers = [];
      output.#peers = [];
      for (let offset = start; offset < end; offset += 1) {
        const numberBase = offset * TEXT_NUMBER_STRIDE;
        for (let column = 0; column < TEXT_NUMBER_STRIDE; column += 1) {
          output.#numbers.push(this.#numbers[numberBase + column]!);
        }
        const peerBase = offset * TEXT_PEER_STRIDE;
        output.#peers.push(
          this.#peers![peerBase],
          this.#peers![peerBase + 1],
          this.#peers![peerBase + 2],
          this.#peers![peerBase + 3],
        );
      }
    }
    for (let offset = start; offset < end; offset += 1) {
      const retained = this.#retained?.get(offset);
      if (retained !== undefined) {
        const nextOffset = offset - start;
        retained._retarget(output, nextOffset);
        (output.#retained ??= new Map()).set(nextOffset, retained);
      }
    }
    const length = end - start;
    const mask = length === 32 ? 0xffff_ffff : 2 ** length - 1;
    output.#deletedBits = (this.#deletedBits >>> start) & mask;
    output.#deletedBy = copyOffsetMap(this.#deletedBy, start, end);
    return output;
  }

  override append(other: SequenceSpan<TextElement>): boolean {
    if (!(other instanceof TextSequenceSpan)) return false;
    const oldLength = this.length;
    const keepPending = this.#canAppendPending(other);
    if (!keepPending) this.#materializeColumns();
    if (
      this.#buffer !== other.#buffer ||
      this.#bufferStart + oldLength !== other.#bufferStart
    ) {
      this.#buffer = TextRunBuffer.fromItems(this.#valuesWith(other));
      this.#bufferStart = 0;
    }
    if (!keepPending) {
      for (let offset = 0; offset < other.length; offset += 1) {
        for (let column = 0; column < TEXT_NUMBER_STRIDE; column += 1) {
          this.#numbers!.push(other.#number(offset, column));
        }
        this.#peers!.push(
          other.#peer(offset, 0),
          other.#peer(offset, 1),
          other.#peer(offset, 2),
          other.#peer(offset, 3),
        );
      }
    }
    for (let offset = 0; offset < other.length; offset += 1) {
      const retained = other.#retained?.get(offset);
      if (retained !== undefined) {
        const nextOffset = oldLength + offset;
        retained._retarget(this, nextOffset);
        (this.#retained ??= new Map()).set(nextOffset, retained);
      }
    }
    this.#deletedBits = (this.#deletedBits | (other.#deletedBits * 2 ** oldLength)) >>> 0;
    this.#length += other.length;
    this.#deletedBy = appendOffsetMap(this.#deletedBy, other.#deletedBy, oldLength);
    return true;
  }

  override deletionIdsAt(offset: number): readonly CodecId[] {
    const output = this.#deletedBy?.get(offset)?.slice() ?? [];
    const peer = this.#peer(offset, TEXT_DELETED_BY_PEER);
    if (peer !== undefined) {
      output.unshift({
        peer,
        counter: this.#number(offset, TEXT_DELETED_BY_COUNTER),
      });
    }
    return output;
  }

  override retain(offset: number, element: TextElement): void {
    if (element instanceof PackedTextElement) {
      (this.#retained ??= new Map()).set(offset, element);
    }
  }

  override forEachRetained(visit: (element: TextElement, offset: number) => void): void {
    for (const [offset, element] of this.#retained ?? []) visit(element, offset);
  }

  valueAt(offset: number): string {
    return this.#buffer.valueAt(this.#bufferStart + offset);
  }

  textRange(start: number, end: number): string {
    return this.#buffer.textRange(this.#bufferStart + start, this.#bufferStart + end);
  }

  setValueAt(offset: number, value: string): void {
    const current = this.valueAt(offset);
    if (current === value) return;
    const values = Array.from({ length: this.length }, (_, index) =>
      index === offset ? value : this.valueAt(index),
    );
    this.#buffer = TextRunBuffer.fromItems(values);
    this.#bufferStart = 0;
  }

  originLeftAt(offset: number): CodecId | undefined {
    return this.#idColumnAt(offset, TEXT_ORIGIN_LEFT_PEER, TEXT_ORIGIN_LEFT_COUNTER);
  }

  setOriginLeftAt(offset: number, id: CodecId | undefined): void {
    this.#setIdColumn(offset, TEXT_ORIGIN_LEFT_PEER, TEXT_ORIGIN_LEFT_COUNTER, id);
  }

  originRightAt(offset: number): CodecId | undefined {
    return this.#idColumnAt(offset, TEXT_ORIGIN_RIGHT_PEER, TEXT_ORIGIN_RIGHT_COUNTER);
  }

  setOriginRightAt(offset: number, id: CodecId | undefined): void {
    this.#setIdColumn(offset, TEXT_ORIGIN_RIGHT_PEER, TEXT_ORIGIN_RIGHT_COUNTER, id);
  }

  deletedByPeerAt(offset: number): bigint | undefined {
    return this.#peer(offset, TEXT_DELETED_BY_PEER);
  }

  setDeletedByPeerAt(offset: number, peer: bigint | undefined): void {
    this.#setPeer(offset, TEXT_DELETED_BY_PEER, peer);
  }

  deletedByCounterAt(offset: number): number | undefined {
    return this.#peer(offset, TEXT_DELETED_BY_PEER) === undefined
      ? undefined
      : this.#number(offset, TEXT_DELETED_BY_COUNTER);
  }

  setDeletedByCounterAt(offset: number, counter: number | undefined): void {
    this.#setNumber(offset, TEXT_DELETED_BY_COUNTER, counter ?? 0);
  }

  deletedByAt(offset: number): CodecId[] | undefined {
    return this.#deletedBy?.get(offset);
  }

  setDeletedByAt(offset: number, ids: CodecId[] | undefined): void {
    this.#deletedBy = setOffsetMap(this.#deletedBy, offset, ids);
  }

  #number(offset: number, column: number): number {
    if (this.#numbers !== undefined) {
      return this.#numbers[offset * TEXT_NUMBER_STRIDE + column]!;
    }
    switch (column) {
      case TEXT_COUNTER:
        return this.#pendingStartCounter + offset;
      case TEXT_LAMPORT:
        return this.#pendingLamport + offset;
      case TEXT_ORIGIN_LEFT_COUNTER:
        return offset === 0
          ? this.#pendingOriginLeftCounter
          : this.#pendingStartCounter + offset - 1;
      case TEXT_ORIGIN_RIGHT_COUNTER:
        return this.#pendingOriginRightCounter;
      case TEXT_DELETED_BY_COUNTER:
        return 0;
      default:
        throw new RangeError("text span number column is out of range");
    }
  }

  #setNumber(offset: number, column: number, value: number): void {
    this.#materializeColumns();
    this.#numbers![offset * TEXT_NUMBER_STRIDE + column] = value;
  }

  #peer(offset: number, column: number): bigint | undefined {
    if (this.#peers !== undefined) {
      return this.#peers[offset * TEXT_PEER_STRIDE + column];
    }
    switch (column) {
      case TEXT_ID_PEER:
        return this.#pendingStartPeer;
      case TEXT_ORIGIN_LEFT_PEER:
        return offset === 0 ? this.#pendingOriginLeftPeer : this.#pendingStartPeer;
      case TEXT_ORIGIN_RIGHT_PEER:
        return this.#pendingOriginRightPeer;
      case TEXT_DELETED_BY_PEER:
        return undefined;
      default:
        throw new RangeError("text span peer column is out of range");
    }
  }

  #setPeer(offset: number, column: number, value: bigint | undefined): void {
    this.#materializeColumns();
    this.#peers![offset * TEXT_PEER_STRIDE + column] = value;
  }

  #materializeColumns(): void {
    if (this.#numbers !== undefined) return;
    const numbers: number[] = [];
    const peers: (bigint | undefined)[] = [];
    for (let offset = 0; offset < this.length; offset += 1) {
      numbers.push(
        this.#pendingStartCounter + offset,
        this.#pendingLamport + offset,
        offset === 0
          ? this.#pendingOriginLeftCounter
          : this.#pendingStartCounter + offset - 1,
        this.#pendingOriginRightCounter,
        0,
      );
      peers.push(
        this.#pendingStartPeer,
        offset === 0 ? this.#pendingOriginLeftPeer : this.#pendingStartPeer,
        this.#pendingOriginRightPeer,
        undefined,
      );
    }
    this.#numbers = numbers;
    this.#peers = peers;
  }

  #canAppendPending(other: TextSequenceSpan): boolean {
    if (this.#numbers !== undefined || other.#numbers !== undefined) return false;
    return (
      this.#pendingStartPeer === other.#pendingStartPeer &&
      this.#pendingStartCounter + this.length === other.#pendingStartCounter &&
      this.#pendingLamport + this.length === other.#pendingLamport &&
      other.#pendingOriginLeftPeer === this.#pendingStartPeer &&
      other.#pendingOriginLeftCounter === this.#pendingStartCounter + this.length - 1 &&
      other.#pendingOriginRightPeer === this.#pendingOriginRightPeer &&
      other.#pendingOriginRightCounter === this.#pendingOriginRightCounter
    );
  }

  *#values(): Iterable<string> {
    for (let offset = 0; offset < this.length; offset += 1) yield this.valueAt(offset);
  }

  *#valuesWith(other: TextSequenceSpan): Iterable<string> {
    yield* this.#values();
    for (let offset = 0; offset < other.length; offset += 1) yield other.valueAt(offset);
  }

  #idColumnAt(
    offset: number,
    peerColumn: number,
    counterColumn: number,
  ): CodecId | undefined {
    const peer = this.#peer(offset, peerColumn);
    return peer === undefined
      ? undefined
      : { peer, counter: this.#number(offset, counterColumn) };
  }

  #setIdColumn(
    offset: number,
    peerColumn: number,
    counterColumn: number,
    id: CodecId | undefined,
  ): void {
    this.#setPeer(offset, peerColumn, id?.peer);
    this.#setNumber(offset, counterColumn, id?.counter ?? 0);
  }
}

class PackedTextElement implements TextElement, CodecId {
  #span: TextSequenceSpan;
  #offset: number;
  readonly peer: bigint;
  readonly counter: number;

  constructor(span: TextSequenceSpan, offset: number) {
    this.#span = span;
    this.#offset = offset;
    const id = span.idAt(offset);
    this.peer = id.peer;
    this.counter = id.counter;
  }

  get id(): CodecId {
    return this;
  }

  get lamport(): number {
    return this.#span.lamportAt(this.#offset);
  }

  set lamport(_value: number) {
    throw new TypeError("text element lamport is immutable");
  }

  get value(): string {
    return this.#span.valueAt(this.#offset);
  }

  set value(value: string) {
    this.#span.setValueAt(this.#offset, value);
  }

  get deleted(): boolean {
    return this.#span.deletedAt(this.#offset);
  }

  set deleted(value: boolean) {
    this.#span.setDeletedAt(this.#offset, value);
  }

  get originLeft(): CodecId | undefined {
    return this.#span.originLeftAt(this.#offset);
  }

  set originLeft(value: CodecId | undefined) {
    this.#span.setOriginLeftAt(this.#offset, value);
  }

  get originRight(): CodecId | undefined {
    return this.#span.originRightAt(this.#offset);
  }

  set originRight(value: CodecId | undefined) {
    this.#span.setOriginRightAt(this.#offset, value);
  }

  get deletedByPeer(): bigint | undefined {
    return this.#span.deletedByPeerAt(this.#offset);
  }

  set deletedByPeer(value: bigint | undefined) {
    this.#span.setDeletedByPeerAt(this.#offset, value);
  }

  get deletedByCounter(): number | undefined {
    return this.#span.deletedByCounterAt(this.#offset);
  }

  set deletedByCounter(value: number | undefined) {
    this.#span.setDeletedByCounterAt(this.#offset, value);
  }

  get deletedBy(): CodecId[] | undefined {
    return this.#span.deletedByAt(this.#offset);
  }

  set deletedBy(value: CodecId[] | undefined) {
    this.#span.setDeletedByAt(this.#offset, value);
  }

  _retarget(span: TextSequenceSpan, offset: number): void {
    this.#span = span;
    this.#offset = offset;
  }
}

function setOffsetMap<T>(
  map: Map<number, T> | undefined,
  offset: number,
  value: T | undefined,
): Map<number, T> | undefined {
  if (value === undefined) {
    map?.delete(offset);
    return map;
  }
  const output = map ?? new Map<number, T>();
  output.set(offset, value);
  return output;
}

function copyOffsetMap<T>(
  map: ReadonlyMap<number, T> | undefined,
  start: number,
  end: number,
): Map<number, T> | undefined {
  if (map === undefined) return undefined;
  const output = new Map<number, T>();
  for (const [offset, value] of map) {
    if (offset >= start && offset < end) output.set(offset - start, value);
  }
  return output.size === 0 ? undefined : output;
}

function appendOffsetMap<T>(
  left: Map<number, T> | undefined,
  right: ReadonlyMap<number, T> | undefined,
  offset: number,
): Map<number, T> | undefined {
  if (right === undefined) return left;
  const output = left ?? new Map<number, T>();
  for (const [index, value] of right) output.set(offset + index, value);
  return output;
}

export interface TextStyleMeta {
  readonly startId: CodecId;
  readonly lamport: number;
  readonly info: number;
  readonly value: RuntimeValue;
}

/**
 * A rich-text mark. As in Rust, its start and end anchors are zero-width
 * elements of the text sequence, and the style covers every element between
 * them, including elements inserted there later. See
 * context/loro-js-richtext-anchors.md.
 */
export interface TextStyle extends TextStyleMeta {
  readonly key: string;
  /**
   * The mark op's end entity position in its causal view; the end anchor goes
   * to `end + 1` once the start anchor is in place.
   */
  readonly end: number;
}

export interface TextAnchor {
  readonly style: TextStyle;
  readonly isEnd: boolean;
}

/** Style info byte of detached marks: Rust's `TextStyleInfoFlag::BOLD`. */
const DETACHED_STYLE_INFO = 0x84;

export class LoroText extends LoroContainer {
  _sequence = createTextSequence();
  _detachedCounter = 0;
  _styleIndex = new TextStyleIndex<TextStyle>();
  _styleVersion: CausalVersion | undefined;
  /** Start-anchor counters by peer, ascending; the end anchor is the next counter. */
  #anchorStarts = new Map<bigint, number[]>();
  readonly #attributeValuesCache = new WeakMap<
    ReadonlyMap<string, TextStyle>,
    ReadonlyMap<string, RuntimeValue>
  >();

  get _elements(): TextElement[] {
    this._ensureHydrated();
    return this._sequence.all();
  }

  /** Rebuilds fragmented physical text spans without changing CRDT history. */
  compact(): void {
    this._ensureHydrated();
    this._sequence.compact((elements) =>
      elements.some((element) => element.anchor !== undefined)
        ? undefined
        : TextSequenceSpan.fromElements(elements),
    );
  }

  kind(): "Text" {
    return "Text";
  }

  get length(): number {
    this._ensureHydrated();
    return this._sequence.visibleUtf16Length;
  }

  /** Number of LF-delimited lines. Empty text contains one line. */
  get lineCount(): number {
    this._ensureLineIndex();
    return this._sequence.visibleLineBreaks + 1;
  }

  /** Returns a line's UTF-16 start position. */
  lineStart(line: number): number | undefined {
    this._ensureLineIndex();
    if (!Number.isSafeInteger(line) || line < 0 || line >= this.lineCount) {
      return undefined;
    }
    const entity = this._sequence.visibleIndexAfterLineBreaks(line);
    return entity === undefined
      ? undefined
      : this._sequence.metricOffsetAtVisibleIndex(entity, "utf16");
  }

  /** Returns the zero-based line containing a UTF-16 position. */
  lineAt(position: number): number | undefined {
    this._ensureLineIndex();
    if (!Number.isSafeInteger(position) || position < 0 || position > this.length) {
      return undefined;
    }
    const entity = this.#entityAt(position);
    return entity === undefined
      ? undefined
      : this._sequence.lineBreakOffsetAtVisibleIndex(entity);
  }

  /** Returns a line without its LF or CRLF terminator. */
  getLine(line: number): string | undefined {
    const start = this.lineStart(line);
    if (start === undefined) return undefined;
    const nextStart = this.lineStart(line + 1);
    if (nextStart === undefined) return this.slice(start, this.length);
    const value = this.slice(start, nextStart - 1);
    return value.endsWith("\r") ? value.slice(0, -1) : value;
  }

  toString(): string {
    this._ensureHydrated();
    return this._stringRange(0, this._sequence.visibleLength);
  }

  /** Text of the visible entity range; style anchors contribute nothing. */
  _stringRange(start: number, end: number): string {
    this._ensureHydrated();
    const chunks: string[] = [];
    this._sequence.forEachVisibleStorageRange(
      start,
      end,
      (span, spanStart, spanEnd) => {
        if (span instanceof TextSequenceSpan) {
          chunks.push(span.textRange(spanStart, spanEnd));
          return;
        }
        let chunk = "";
        for (let offset = spanStart; offset < spanEnd; offset += 1) {
          chunk += span.elementAt(offset).value;
        }
        chunks.push(chunk);
      },
      (element) => {
        chunks.push(element.value);
      },
    );
    return chunks.join("");
  }

  iter(callback: (chunk: string) => boolean | void | null): void {
    this._ensureHydrated();
    let chunk: string[] = [];
    let previousPeer: bigint | undefined;
    let previousCounter: number | undefined;
    let stopped = false;
    const append = (
      value: string,
      peer: bigint,
      counter: number,
      endCounter = counter,
    ): boolean => {
      const continues =
        previousPeer !== undefined &&
        previousPeer === peer &&
        previousCounter! + 1 === counter;
      if (!continues && chunk.length > 0) {
        if (callback(chunk.join("")) === false) {
          stopped = true;
          return false;
        }
        chunk = [];
      }
      chunk.push(value);
      previousPeer = peer;
      previousCounter = endCounter;
      return true;
    };
    this._sequence.forEachVisibleStorageRange(
      0,
      this._sequence.visibleLength,
      (span, spanStart, spanEnd) => {
        if (!(span instanceof TextSequenceSpan)) {
          for (let offset = spanStart; offset < spanEnd; offset += 1) {
            const element = span.elementAt(offset);
            if (element.anchor !== undefined) continue;
            if (!append(element.value, element.id.peer, element.id.counter)) {
              return false;
            }
          }
          return;
        }
        let runStart = spanStart;
        let runPeer = span.peerAt(runStart);
        let previousRunCounter = span.counterAt(runStart);
        for (let offset = runStart + 1; offset < spanEnd; offset += 1) {
          const peer = span.peerAt(offset);
          const counter = span.counterAt(offset);
          if (peer !== runPeer || counter !== previousRunCounter + 1) {
            if (
              !append(
                span.textRange(runStart, offset),
                runPeer,
                span.counterAt(runStart),
                previousRunCounter,
              )
            ) {
              return false;
            }
            runStart = offset;
            runPeer = peer;
          }
          previousRunCounter = counter;
        }
        return append(
          span.textRange(runStart, spanEnd),
          runPeer,
          span.counterAt(runStart),
          previousRunCounter,
        );
      },
      (element) =>
        element.anchor !== undefined ||
        append(element.value, element.id.peer, element.id.counter),
    );
    if (!stopped && chunk.length > 0) callback(chunk.join(""));
  }

  insert(pos: number, text: string): void {
    const entity = this.#insertPosition(pos);
    if (text.length === 0) return;
    if (this._doc === undefined) {
      const span = TextSequenceSpan.fromText(
        text,
        { peer: 0n, counter: this._detachedCounter },
        0,
        undefined,
        undefined,
      );
      this._detachedCounter += span.length;
      this._sequence.insertSpanAtVisible(entity, span);
      this.#inheritGapStyles(span.idAt(0), span.length);
      return;
    }
    this._doc._textInsert(this, entity, text);
  }

  push(text: string): void {
    this.insert(this.length, text);
  }

  insertUtf8(index: number, text: string): void {
    const utf16 = this.convertPos(index, "utf8", "utf16");
    if (utf16 === undefined) throw new RangeError("UTF-8 position is out of range");
    this.insert(utf16, text);
  }

  delete(pos: number, len: number): void {
    validateRange(pos, len, this.length);
    if (len === 0) return;
    this.#requireBoundary(pos);
    this.#requireBoundary(pos + len);
    if (this._doc === undefined) {
      for (const { run } of this._deleteRuns(pos, pos + len)) {
        for (let offset = 0; offset < run.length; offset += 1) {
          const element = this._sequence.findById({
            peer: run.start.peer,
            counter: run.start.counter + offset,
          });
          if (element !== undefined) this._sequence.setDeleted(element, true);
        }
      }
      return;
    }
    this._doc._textDelete(this, pos, len);
  }

  deleteUtf8(index: number, length: number): void {
    const start = this.convertPos(index, "utf8", "utf16");
    const end = this.convertPos(index + length, "utf8", "utf16");
    if (start === undefined || end === undefined)
      throw new RangeError("UTF-8 range is out of bounds");
    this.delete(start, end - start);
  }

  slice(start: number, end: number): string {
    this._ensureHydrated();
    validateRange(start, end - start, this.length);
    if (start === end) {
      this.#requireBoundary(start);
      return "";
    }
    return this._stringRange(
      this.#requireBoundary(start),
      this.#endEntityBeforeTrailingAnchors(end),
    );
  }

  charAt(pos: number): string {
    this._ensureHydrated();
    const length = this.length;
    if (!Number.isSafeInteger(pos) || pos < 0 || pos >= length) {
      throw new RangeError(
        `Index out of bound. The given pos is ${pos}, but the length is ${length}.`,
      );
    }
    this.#requireBoundary(pos);
    const entity = this._sequence.visibleIndexOfMetricUnit(pos, "utf16");
    return entity === undefined ? "" : (this._sequence.atVisible(entity)?.value ?? "");
  }

  splice(pos: number, len: number, text: string): string {
    const removed = this.slice(pos, pos + len);
    this.delete(pos, len);
    this.insert(pos, text);
    return removed;
  }

  /**
   * Marks a UTF-16 range like Rust's `TextHandler::mark`: both ends go where
   * text inserted there would go, and a mark that would not change any
   * position's value (or an unmark of a key the range never had) is skipped.
   */
  mark(
    range: { start: number | bigint; end: number | bigint },
    key: string,
    value: unknown,
  ): void {
    this._ensureHydrated();
    const start = toMarkBound(range.start, "start");
    const end = toMarkBound(range.end, "end");
    if (start >= end) {
      throw new RangeError("mark start must be less than its end");
    }
    validateRange(start, end - start, this.length);
    // Align mid-code-point UTF-16 offsets outward (#1371, #1402).
    const alignedStart = this.#alignBoundary(start, false);
    const alignedEnd = this.#alignBoundary(end, true);
    const entityStart = this.#insertPosition(alignedStart);
    const entityEnd = this.#insertPosition(alignedEnd);
    const normalized = normalizeDetachedValue(value);
    if (this.#markIsRedundant(entityStart, entityEnd, key, normalized)) return;
    if (this._doc === undefined) {
      this.#markDetached(entityStart, entityEnd, key, normalized);
      return;
    }
    this._doc._textMark(this, entityStart, entityEnd, key, value);
  }

  unmark(range: { start: number | bigint; end: number | bigint }, key: string): void {
    this.mark(range, key, null);
  }

  /**
   * Applies a Quill delta like Rust's `apply_delta`: inserted text without an
   * attribute explicitly drops the style it would inherit, and every attribute
   * is marked after the whole delta is applied.
   */
  applyDelta(delta: readonly Delta<string>[]): void {
    if (this._doc === undefined) {
      throw new Error("Not implemented: `apply_delta` on a detached text container");
    }
    this._applyDeltaInternal(delta);
  }

  _applyDeltaInternal(delta: readonly Delta<string>[]): void {
    let position = 0;
    const marks: {
      readonly start: number;
      readonly end: number;
      readonly attributes: readonly (readonly [string, unknown])[];
    }[] = [];
    for (const operation of delta) {
      if ("insert" in operation) {
        const length = operation.insert.length;
        if (length === 0) continue;
        if (position > this.length) {
          throw new RangeError(`delta position ${position} is out of range`);
        }
        const attributes = operation.attributes ?? {};
        const overrides = this.#insertOverrides(position, attributes);
        this.insert(position, operation.insert);
        marks.push({ start: position, end: position + length, attributes: overrides });
        position += length;
      } else if ("delete" in operation) {
        this.delete(position, operation.delete);
      } else {
        const end = position + operation.retain;
        if (end > this.length) {
          if (this._doc === undefined) {
            throw new Error(
              "Not implemented: `apply_delta` on a detached text container",
            );
          }
          const entries = Object.entries(operation.attributes ?? {});
          if (entries.length > 0) {
            throw new RangeError(
              `Index out of bound. The given pos is ${end}, but the length is ${this.length}.`,
            );
          }
          position = end;
          continue;
        }
        const entries = Object.entries(operation.attributes ?? {});
        if (entries.length > 0) marks.push({ start: position, end, attributes: entries });
        position = end;
      }
    }
    for (const { start, end, attributes } of marks) {
      for (const [key, value] of attributes) this.mark({ start, end }, key, value);
    }
  }

  toDelta(): Delta<string>[] {
    return textElementsToDelta(this._visibleElements(), this.#attributeResolver());
  }

  sliceDelta(start: number, end: number): Delta<string>[] {
    this._ensureHydrated();
    validateRange(start, end - start, this.length);
    if (start === end) {
      this.#requireBoundary(start);
      return [];
    }
    return textElementsToDelta(
      this._sequence.visibleRange(
        this.#requireBoundary(start),
        this.#endEntityBeforeTrailingAnchors(end),
      ),
      this.#attributeResolver(),
    );
  }

  sliceDeltaUtf8(start: number, end: number): Delta<string>[] {
    this._ensureHydrated();
    const utf16Start = this.convertPos(start, "utf8", "utf16");
    const utf16End = this.convertPos(end, "utf8", "utf16");
    if (utf16Start === undefined || utf16End === undefined) {
      throw new RangeError("UTF-8 range is out of bounds");
    }
    return this.sliceDelta(utf16Start, utf16End);
  }

  convertPos(index: number, from: TextPosType, to: TextPosType): number | undefined {
    this._ensureHydrated();
    if (!isTextPosType(from) || !isTextPosType(to)) return undefined;
    if (from === to) {
      const total =
        from === "unicode"
          ? this._sequence.visibleLength - this._sequence.visibleZeroWidthLength
          : from === "utf16"
            ? this._sequence.visibleUtf16Length
            : this._sequence.visibleUtf8Length;
      return Number.isSafeInteger(index) && index >= 0 && index <= total
        ? index
        : undefined;
    }
    const entity =
      from === "unicode"
        ? this.#entityFrom(index, from)
        : this._sequence.visibleIndexAtMetricOffsetRounded(index, from, false);
    return entity === undefined ? undefined : this.#offsetAt(entity, to);
  }

  /**
   * Matches Rust: an empty text or a position at the end yields an ID-less
   * cursor (left side when empty, right side at the end); otherwise the cursor
   * names the scalar that starts at the UTF-16 position. The encoded origin is
   * Rust's too: the Unicode position, or the UTF-16 length at the end.
   */
  getCursor(pos: number, side: Side = 0): Cursor | undefined {
    assertValidSide(side);
    if (this._doc === undefined) return undefined;
    if (!Number.isSafeInteger(pos) || pos < 0) return undefined;
    const length = this.length;
    if (length === 0) return new Cursor(this.id, undefined, side === 0 ? -1 : side, 0);
    if (pos >= length) return new Cursor(this.id, undefined, 1, length);
    const element = this.#elementAt(pos);
    const unicodePosition = this.convertPos(pos, "utf16", "unicode");
    if (element === undefined || unicodePosition === undefined) return undefined;
    return new Cursor(this.id, element.id, side, unicodePosition);
  }

  getEditorOf(pos: number): string | undefined {
    return this.#elementAt(pos)?.id.peer.toString();
  }

  update(text: string, options?: TextUpdateOptions): void {
    updateTextMyers(this, text, options);
  }

  updateByLine(text: string, options?: TextUpdateOptions): void {
    updateTextByLineMyers(this, text, options);
  }

  toJSON(): string {
    return this.toString();
  }

  override getShallowValue(): string {
    return this.toString();
  }

  getDeepValueWithID(): { cid: ContainerID; value: string } {
    return containerDeepValueWithId(this) as { cid: ContainerID; value: string };
  }

  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "Text" }> {
    return containerToTree(this, args[0]) as Extract<
      ContainerNode<ContainerTreeText<A[0]>>,
      { type: "Text" }
    >;
  }

  /** Visible elements in order, style anchors included. */
  _visibleElements(): TextElement[] {
    this._ensureHydrated();
    return this._sequence.visible();
  }

  _visibleElementsRange(start: number, end: number): TextElement[] {
    this._ensureHydrated();
    return this._sequence.visibleRange(start, end);
  }

  _visibleElementAt(position: number): TextElement | undefined {
    this._ensureHydrated();
    return this._sequence.atVisible(position);
  }

  /**
   * Appends snapshot state: text scalars and style anchors in document order,
   * all visible. Styles cover the elements between their anchors.
   */
  _appendElements(elements: readonly TextElement[]): void {
    if (elements.length === 0) return;
    const base = this._sequence.allLength;
    this._sequence.insertAtPhysical(base, elements);
    const starts = new Map<TextStyle, number>();
    for (let index = 0; index < elements.length; index += 1) {
      const element = elements[index]!;
      const anchor = element.anchor;
      if (anchor === undefined) continue;
      this.#registerAnchor(element);
      if (!anchor.isEnd) {
        starts.set(anchor.style, base + index);
        continue;
      }
      const start = starts.get(anchor.style);
      if (start === undefined) continue;
      this._styleIndex.add(
        this._sequence.physicalIdRuns(start, base + index + 1),
        anchor.style.key,
        anchor.style,
      );
    }
  }

  _insertFugue(
    position: number,
    text: string,
    startId: CodecId,
    lamport: number,
    causalVersion: CausalVersion,
  ): void {
    const insertion = fugueInsertion(
      this._sequence,
      position,
      startId,
      causalVersion,
      true,
    );
    const firstCodePoint = text.codePointAt(0)!;
    const singleScalar =
      text.length === 1 || (text.length === 2 && firstCodePoint > 0xffff);
    let insertedLength: number;
    if (singleScalar) {
      const element: TextElement = {
        value: text,
        id: { peer: startId.peer, counter: startId.counter },
        lamport,
        deleted: false,
        originLeft: insertion.originLeft,
        originRight: insertion.originRight,
      };
      this._sequence.insertAtPhysical(insertion.insertIndex, [element]);
      recordFugueInsertion(this._sequence, insertion, [element.id]);
      insertedLength = 1;
    } else {
      const span = TextSequenceSpan.fromText(
        text,
        startId,
        lamport,
        insertion.originLeft,
        insertion.originRight,
      );
      this._sequence.insertSpanAtPhysical(insertion.insertIndex, span);
      recordFugueInsertionRun(this._sequence, insertion, startId);
      insertedLength = span.length;
    }
    this.#inheritGapStyles(startId, insertedLength, insertion.insertIndex);
  }

  /** Inserts a mark's start anchor at its entity position in the causal view. */
  _applyStyleStart(
    position: number,
    style: TextStyle,
    lamport: number,
    causalVersion: CausalVersion,
  ): void {
    this.#insertAnchor(
      position,
      createAnchorElement(style.startId, lamport, style, false),
      causalVersion,
    );
  }

  /**
   * Inserts a mark's end anchor at `end + 1` in the causal view (which now
   * contains the start anchor) and applies the style to everything between.
   */
  _applyStyleEnd(
    id: CodecId,
    lamport: number,
    causalVersion: CausalVersion,
  ): TextStyle | undefined {
    const start = this._sequence.findById({ peer: id.peer, counter: id.counter - 1 });
    const anchor = start?.anchor;
    if (start === undefined || anchor === undefined || anchor.isEnd) return undefined;
    const style = anchor.style;
    const end = createAnchorElement(id, lamport, style, true);
    this.#insertAnchor(style.end + 1, end, causalVersion);
    this.#applyStyleRange(start, end, style);
    if (this._styleVersion !== undefined) {
      // A detached document edited in place keeps showing its own new style.
      const next = new Map(this._styleVersion);
      next.set(id.peer, Math.max(next.get(id.peer) ?? 0, id.counter + 1));
      this._styleVersion = next;
    }
    return style;
  }

  /** ID runs of every element a style covers, its anchors included. */
  _styleMemberRuns(style: TextStyle): SequenceIdRun[] {
    const start = this._sequence.findById(style.startId);
    const end = this._sequence.findById({
      peer: style.startId.peer,
      counter: style.startId.counter + 1,
    });
    if (start === undefined || end === undefined) return [];
    const from = this._sequence.physicalIndexOf(start);
    const to = this._sequence.physicalIndexOf(end);
    if (from === undefined || to === undefined || from > to) return [];
    return this._sequence.physicalIdRuns(from, to + 1);
  }

  /** Runs of the elements whose winning style is `style`. */
  _styleChangeRuns(style: TextStyle): SequenceIdRun[] {
    return this._styleIndex.winningRuns(
      this._styleMemberRuns(style),
      style.key,
      style,
      this._styleVersion,
    );
  }

  /**
   * Undoes a style like Rust's undo of its op: wherever the style changed the
   * resolved value (from `before` to `after`, the versions around its op), the
   * text gets the `before` value back (`null` drops the attribute).
   */
  _undoStyle(style: TextStyle, before: CausalVersion, after: CausalVersion): void {
    const changes = this._styleIndex
      .transitions(this._styleMemberRuns(style), style.key, before, after)
      .filter(
        ({ before: previous, after: next }) =>
          !styleValuesEqual(previous?.value ?? null, next?.value ?? null),
      )
      .flatMap(({ run, before: previous }) =>
        this._sequence
          .visibleMetricRangesForIdRuns([run], "utf16")
          .map((range) => ({ range, value: previous?.value ?? null })),
      )
      .sort((left, right) => left.range.start - right.range.start);
    for (const { range, value } of changes) {
      if (range.start < range.end) {
        this.mark({ start: range.start, end: range.end }, style.key, value);
      }
    }
  }

  /** The anchored style whose start anchor has this ID. */
  _styleAt(startId: CodecId): TextStyle | undefined {
    const anchor = this._sequence.findById(startId)?.anchor;
    return anchor === undefined || anchor.isEnd ? undefined : anchor.style;
  }

  /**
   * Visits visible UTF-16 runs inside `[utf16Start, utf16End)` whose elements
   * belong to `peer` with `counter >= minCounter` (used for reinserted-character
   * style recovery in `undo-text-styles.ts`). Adjacent elements are only merged
   * when they share the same style-membership map reference.
   */
  _visitNewerLocalRuns(
    utf16Start: number,
    utf16End: number,
    peer: bigint,
    minCounter: number,
    visit: (
      runStart: number,
      runEnd: number,
      firstId: CodecId,
      histories: ReadonlyMap<string, readonly TextStyle[]> | undefined,
    ) => void,
  ): void {
    const len = this.length;
    const clampedStart = Math.max(0, Math.min(len, utf16Start));
    const clampedEnd = Math.max(clampedStart, Math.min(len, utf16End));
    if (clampedStart >= clampedEnd) return;
    const from = this.#requireBoundary(this.#alignBoundary(clampedStart, false));
    const to = this.#endEntityBeforeTrailingAnchors(
      this.#alignBoundary(clampedEnd, true),
    );
    const hasStyles = !this._styleIndex.isEmpty;
    let cursor = clampedStart;
    let runStart = -1;
    let runEnd = -1;
    let runFirstId: CodecId | undefined;
    let runHistories: ReadonlyMap<string, readonly TextStyle[]> | undefined;
    const emit = (s: number, e: number, firstId: CodecId): void => {
      if (s >= e) return;
      const histories = hasStyles ? this._styleIndex.membershipAt(firstId) : undefined;
      if (runStart >= 0 && runEnd === s && runHistories === histories) {
        runEnd = e;
        return;
      }
      if (runStart >= 0 && runFirstId !== undefined) {
        visit(runStart, runEnd, runFirstId, runHistories);
      }
      runStart = s;
      runEnd = e;
      runFirstId = firstId;
      runHistories = histories;
    };
    this._sequence.forEachVisibleStorageRange(
      from,
      to,
      (span, spanStart, spanEnd) => {
        if (span instanceof TextSequenceSpan) {
          for (let offset = spanStart; offset < spanEnd; offset += 1) {
            const textLen = span.textRange(offset, offset + 1).length;
            const elStart = cursor;
            cursor += textLen;
            if (span.peerAt(offset) === peer && span.counterAt(offset) >= minCounter) {
              emit(elStart, cursor, span.idAt(offset));
            }
          }
          return;
        }
        for (let offset = spanStart; offset < spanEnd; offset += 1) {
          const element = span.elementAt(offset);
          if (element.anchor !== undefined) continue;
          const elStart = cursor;
          cursor += element.value.length;
          if (element.id.peer === peer && element.id.counter >= minCounter) {
            emit(elStart, cursor, element.id);
          }
        }
      },
      (element) => {
        if (element.anchor !== undefined) return;
        const elStart = cursor;
        cursor += element.value.length;
        if (element.id.peer === peer && element.id.counter >= minCounter) {
          emit(elStart, cursor, element.id);
        }
      },
    );
    if (runStart >= 0 && runFirstId !== undefined) {
      visit(runStart, runEnd, runFirstId, runHistories);
    }
  }

  /**
   * Bounded O(range) visitor over visible style runs inside `[utf16Start, utf16End)`.
   * Visits every visible subrange (including unstyled runs with `histories === undefined`),
   * coalescing only adjacent elements with the same `histories` reference.
   */
  _visitStyleRunsInRange(
    utf16Start: number,
    utf16End: number,
    visit: (
      start: number,
      end: number,
      histories: ReadonlyMap<string, readonly TextStyle[]> | undefined,
    ) => void,
  ): void {
    const len = this.length;
    const clampedStart = Math.max(0, Math.min(len, utf16Start));
    const clampedEnd = Math.max(clampedStart, Math.min(len, utf16End));
    if (clampedStart >= clampedEnd) return;
    const from = this.#requireBoundary(this.#alignBoundary(clampedStart, false));
    const to = this.#endEntityBeforeTrailingAnchors(
      this.#alignBoundary(clampedEnd, true),
    );
    const hasStyles = !this._styleIndex.isEmpty;
    let cursor = clampedStart;
    let runStart = -1;
    let runEnd = -1;
    let runHistories: ReadonlyMap<string, readonly TextStyle[]> | undefined;
    const emit = (
      s: number,
      e: number,
      histories: ReadonlyMap<string, readonly TextStyle[]> | undefined,
    ): void => {
      if (s >= e) return;
      if (runStart >= 0 && runEnd === s && runHistories === histories) {
        runEnd = e;
        return;
      }
      if (runStart >= 0) {
        visit(runStart, runEnd, runHistories);
      }
      runStart = s;
      runEnd = e;
      runHistories = histories;
    };
    this._sequence.forEachVisibleStorageRange(
      from,
      to,
      (span, spanStart, spanEnd) => {
        if (span instanceof TextSequenceSpan) {
          for (let offset = spanStart; offset < spanEnd; offset += 1) {
            const textLen = span.textRange(offset, offset + 1).length;
            const elStart = cursor;
            cursor += textLen;
            const histories = hasStyles
              ? this._styleIndex.membershipAt(span.idAt(offset))
              : undefined;
            emit(elStart, cursor, histories);
          }
          return;
        }
        for (let offset = spanStart; offset < spanEnd; offset += 1) {
          const element = span.elementAt(offset);
          if (element.anchor !== undefined) continue;
          const elStart = cursor;
          cursor += element.value.length;
          const histories = hasStyles
            ? this._styleIndex.membershipAt(element.id)
            : undefined;
          emit(elStart, cursor, histories);
        }
      },
      (element) => {
        if (element.anchor !== undefined) return;
        const elStart = cursor;
        cursor += element.value.length;
        const histories = hasStyles
          ? this._styleIndex.membershipAt(element.id)
          : undefined;
        emit(elStart, cursor, histories);
      },
    );
    if (runStart >= 0) {
      visit(runStart, runEnd, runHistories);
    }
  }

  _stylesInLamportRange(
    peer: bigint,
    firstLamport: number,
    lastLamport: number,
  ): TextStyle[] {
    if (firstLamport > lastLamport || this._styleIndex.isEmpty) return [];
    const starts = this.#anchorStarts.get(peer);
    if (starts === undefined || starts.length === 0) return [];
    let low = 0;
    let high = starts.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      const style = this._styleAt({ peer, counter: starts[middle]! });
      if (style === undefined || style.lamport < firstLamport) low = middle + 1;
      else high = middle;
    }
    const output: TextStyle[] = [];
    for (let index = low; index < starts.length; index += 1) {
      const style = this._styleAt({ peer, counter: starts[index]! });
      if (style === undefined) continue;
      if (style.lamport > lastLamport) break;
      output.push(style);
    }
    return output;
  }

  /**
   * Read-only scan of visible character runs and their covering style histories
   * (sorted oldest-first by `(lamport, peer)`). Used by `undo-text-styles.ts`
   * without mutating any document state or cache.
   */
  _visitVisibleStyleRuns(
    utf16Start: number,
    utf16End: number,
    visit: (
      start: number,
      end: number,
      histories: ReadonlyMap<string, readonly TextStyle[]> | undefined,
    ) => void,
  ): void {
    if (utf16Start >= utf16End || this._styleIndex.isEmpty) return;
    let cursor = 0;
    let runStart = -1;
    let runEnd = -1;
    let runHistories: ReadonlyMap<string, readonly TextStyle[]> | undefined;
    this._sequence.forEachVisible((element) => {
      if (element.anchor !== undefined) return;
      const len = element.value.length;
      const elStart = cursor;
      const elEnd = cursor + len;
      cursor = elEnd;
      if (elEnd <= utf16Start || elStart >= utf16End) return;
      const clippedStart = Math.max(elStart, utf16Start);
      const clippedEnd = Math.min(elEnd, utf16End);
      const histories = this._styleIndex.membershipAt(element.id);
      if (runStart >= 0 && runEnd === clippedStart && runHistories === histories) {
        runEnd = clippedEnd;
        return;
      }
      if (runStart >= 0) {
        visit(runStart, runEnd, runHistories);
      }
      runStart = clippedStart;
      runEnd = clippedEnd;
      runHistories = histories;
    });
    if (runStart >= 0) {
      visit(runStart, runEnd, runHistories);
    }
  }

  _hasAnyStyles(): boolean {
    return !this._styleIndex.isEmpty;
  }

  /** Resolves UTF-16 boundary to entity start/end positions (read-only). */
  _undoMarkEntityBounds(
    start: number,
    end: number,
  ): { readonly entityStart: number; readonly entityEnd: number } | undefined {
    if (start >= end) return undefined;
    const alignedStart = this.#alignBoundary(start, false);
    const alignedEnd = this.#alignBoundary(end, true);
    return {
      entityStart: this.#insertPosition(alignedStart),
      entityEnd: this.#insertPosition(alignedEnd),
    };
  }

  _deleteIdSpan(startId: CodecId, length: number, deletedBy?: CodecId): void {
    this._sequence.deleteIdSpan(startId, length, deletedBy);
  }

  /**
   * Resolves the elements a delete operation removes. Rust's tracker deletes the
   * visible elements at `position` in the operation's causal view and uses
   * `startId` only to name them, so the position wins when the two disagree
   * (Rust's WASM build can record a `startId` that is off by the UTF-16 length
   * of astral characters). The recorded IDs are used only when the position
   * range does not fit the causal view.
   */
  _deleteTargets(
    position: number,
    length: number,
    startId: CodecId,
    causalVersion: CausalVersion,
  ): SequenceIdRun[] {
    const recorded = [{ start: startId, length }];
    const current = this._sequence.isFullyIncluded(causalVersion);
    if (current && length === 1) {
      const element = this._sequence.atVisible(position);
      if (
        element === undefined ||
        (element.id.peer === startId.peer && element.id.counter === startId.counter)
      ) {
        return recorded;
      }
      return [{ start: element.id, length: 1 }];
    }
    const runs = current
      ? this._sequence.visibleIdRuns(position, position + length)
      : this._sequence.causalView(causalVersion).idRuns(position, position + length);
    let resolved = 0;
    for (const run of runs) resolved += run.length;
    return resolved === length ? runs : recorded;
  }

  /**
   * Deletes resolved target runs. Operation counters follow Rust: a forward
   * delete's k-th counter removes the k-th target, a reversed delete's k-th
   * counter removes the k-th target from the right.
   */
  _deleteTargetRuns(
    runs: readonly SequenceIdRun[],
    reversed: boolean,
    deletedBy: CodecId,
  ): void {
    const total = runs.reduce((sum, run) => sum + run.length, 0);
    let offset = 0;
    for (const run of runs) {
      const counter = reversed
        ? deletedBy.counter + total - offset - run.length
        : deletedBy.counter + offset;
      this._deleteIdSpan(run.start, reversed ? -run.length : run.length, {
        peer: deletedBy.peer,
        counter,
      });
      offset += run.length;
    }
  }

  /**
   * Text runs covering a UTF-16 range, like Rust's `get_text_entity_ranges`:
   * each run is consecutive in both entity position and ID. Style anchors are
   * never deleted and split runs. Positions are entity indexes in the current
   * state.
   */
  _deleteRuns(start: number, end: number): { position: number; run: SequenceIdRun }[] {
    if (start >= end) return [];
    const sequence = this._sequence;
    if (sequence.visibleZeroWidthLength === 0) {
      const first = this.#entityAt(start);
      const stop = this.#entityAt(end);
      if (first === undefined || stop === undefined) return [];
      let position = first;
      return sequence.visibleIdRuns(first, stop).map((run) => {
        const entry = { position, run };
        position += run.length;
        return entry;
      });
    }
    const first = sequence.visibleIndexOfMetricUnit(start, "utf16");
    const last = sequence.visibleIndexOfMetricUnit(end - 1, "utf16");
    if (first === undefined || last === undefined) return [];
    const output: { position: number; run: SequenceIdRun }[] = [];
    let position = first;
    for (const run of sequence.visibleIdRuns(first, last + 1)) {
      const peer = run.start.peer;
      let counter = run.start.counter;
      const runEnd = counter + run.length;
      for (const anchor of this.#anchorCounters(peer, counter, runEnd)) {
        if (anchor > counter) {
          output.push({
            position,
            run: { start: { peer, counter }, length: anchor - counter },
          });
          position += anchor - counter;
        }
        position += 1;
        counter = anchor + 1;
      }
      if (counter < runEnd) {
        output.push({
          position,
          run: { start: { peer, counter }, length: runEnd - counter },
        });
        position += runEnd - counter;
      }
    }
    return output;
  }

  _attributeHistoryAt(
    element: TextElement,
    key: string,
  ): readonly TextStyle[] | undefined {
    return this._styleIndex.historyAt(element.id, key);
  }

  _attributeMetasAt(
    element: TextElement | undefined,
    version: CausalVersion | undefined = this._styleVersion,
  ): ReadonlyMap<string, TextStyle> {
    return element === undefined
      ? new Map()
      : this._styleIndex.metasAt(element.id, version);
  }

  _attributeMetasResolver(
    version: CausalVersion | undefined = this._styleVersion,
  ): (element: TextElement) => ReadonlyMap<string, TextStyle> {
    const metasAt = this._styleIndex.resolver(version);
    return (element) => metasAt(element.id);
  }

  _attributesAt(element: TextElement): ReadonlyMap<string, RuntimeValue> {
    return this.#attributeValues(this._attributeMetasAt(element));
  }

  _setStyleVersion(version: CausalVersion | undefined): void {
    this._styleVersion = version === undefined ? undefined : new Map(version);
  }

  _ensureLineIndex(): void {
    this._ensureHydrated();
    this._sequence.enableLineBreaks();
  }

  _reset(): void {
    this._sequence.reset();
    this._detachedCounter = 0;
    this._styleIndex.reset();
    this._styleVersion = undefined;
    this.#anchorStarts.clear();
  }

  #attributeResolver(): (element: TextElement) => ReadonlyMap<string, RuntimeValue> {
    const metasAt = this._attributeMetasResolver();
    return (element) => this.#attributeValues(metasAt(element));
  }

  #attributeValues(
    metas: ReadonlyMap<string, TextStyle>,
  ): ReadonlyMap<string, RuntimeValue> {
    const cached = this.#attributeValuesCache.get(metas);
    if (cached !== undefined) return cached;
    const attributes = new Map<string, RuntimeValue>();
    for (const [key, meta] of metas) {
      if (meta.value !== null) attributes.set(key, meta.value);
    }
    this.#attributeValuesCache.set(metas, attributes);
    return attributes;
  }

  /** An entity index at a UTF-16 boundary; any one within a run of anchors. */
  #entityAt(position: number): number | undefined {
    return this.#entityFrom(position, "utf16");
  }

  #entityFrom(index: number, from: TextPosType): number | undefined {
    this._ensureHydrated();
    const sequence = this._sequence;
    const length = sequence.visibleLength;
    if (sequence.visibleZeroWidthLength === 0) {
      const direct =
        from === "unicode" ||
        (from === "utf16" && sequence.visibleUtf16Length === length) ||
        (from === "utf8" && sequence.visibleUtf8Length === length);
      if (direct) {
        return Number.isSafeInteger(index) && index >= 0 && index <= length
          ? index
          : undefined;
      }
    }
    return from === "unicode"
      ? sequence.visibleIndexOfWidthElement(index)
      : sequence.visibleIndexAtMetricOffset(index, from);
  }

  #offsetAt(entity: number, to: TextPosType): number | undefined {
    const sequence = this._sequence;
    if (to === "unicode") {
      return sequence.visibleZeroWidthLength === 0
        ? entity
        : entity - sequence.zeroWidthBeforeVisibleIndex(entity)!;
    }
    if (
      sequence.visibleZeroWidthLength === 0 &&
      (to === "utf16" ? sequence.visibleUtf16Length : sequence.visibleUtf8Length) ===
        sequence.visibleLength
    ) {
      return entity;
    }
    return sequence.metricOffsetAtVisibleIndex(entity, to);
  }

  #alignBoundary(position: number, roundUp: boolean): number {
    const direct = this.#entityAt(position);
    if (direct !== undefined) return this.#offsetAt(direct, "utf16")!;
    const rounded = this._sequence.visibleIndexAtMetricOffsetRounded(
      position,
      "utf16",
      roundUp,
    );
    if (rounded === undefined) {
      throw new RangeError(`text position ${position} is out of range`);
    }
    return this.#offsetAt(rounded, "utf16")!;
  }

  #endEntityBeforeTrailingAnchors(position: number): number {
    this.#requireBoundary(position);
    if (this._sequence.visibleZeroWidthLength === 0) {
      return this.#entityAt(position)!;
    }
    const last = this._sequence.visibleIndexOfMetricUnit(position - 1, "utf16");
    return last === undefined ? 0 : last + 1;
  }

  #requireBoundary(position: number): number {
    this._ensureHydrated();
    const entity = this.#entityAt(position);
    if (entity === undefined) {
      throw new RangeError(`text position ${position} is not on a UTF-16 boundary`);
    }
    return entity;
  }

  /** The text scalar that starts at a UTF-16 position. */
  #elementAt(position: number): TextElement | undefined {
    this._ensureHydrated();
    if (this.#entityAt(position) === undefined) return undefined;
    const entity = this._sequence.visibleIndexOfMetricUnit(position, "utf16");
    return entity === undefined ? undefined : this._sequence.atVisible(entity);
  }

  /**
   * The entity index where text inserted at a UTF-16 position goes: Rust's
   * `find_best_insert_pos`. Among the style anchors at that position, the text
   * goes before the first anchor that must stay after it (see
   * `anchorStaysAfterInsert`), or after all of them.
   */
  #insertPosition(position: number): number {
    // Hydrates a lazily loaded text; its anchors decide where the text goes.
    const entity = this.#entityAt(position);
    if (entity === undefined) {
      throw new RangeError(`text position ${position} is out of range`);
    }
    const sequence = this._sequence;
    if (sequence.visibleZeroWidthLength === 0) return entity;
    let index =
      position === 0 ? 0 : sequence.visibleIndexOfMetricUnit(position - 1, "utf16")! + 1;
    sequence.forEachVisibleRange(index, sequence.visibleLength, (element) => {
      const anchor = element.anchor;
      if (anchor === undefined || anchorStaysAfterInsert(anchor)) return false;
      index += 1;
      return undefined;
    });
    return index;
  }

  /**
   * Whether a mark would change nothing, as Rust checks before writing one:
   * every entity position of the range already resolves the key to the value,
   * or it is an unmark and no position has the key at all.
   */
  #markIsRedundant(
    start: number,
    end: number,
    key: string,
    value: RuntimeValue,
  ): boolean {
    const runs = this._sequence.visibleIdRuns(start, end);
    const version = this._styleVersion;
    if (
      this._styleIndex.everyWinner(runs, key, version, (meta) =>
        styleValuesEqual(meta.value, value),
      )
    ) {
      return true;
    }
    return value === null && !this._styleIndex.someHasKey(runs, key, version);
  }

  /** Detached text marks like Rust's `mark_for_detached`, with local anchors. */
  #markDetached(start: number, end: number, key: string, value: RuntimeValue): void {
    const counter = this._detachedCounter;
    this._detachedCounter += 2;
    const style: TextStyle = {
      startId: { peer: 0n, counter },
      lamport: counter,
      info: DETACHED_STYLE_INFO,
      value,
      key,
      end,
    };
    const startAnchor = createAnchorElement(style.startId, counter, style, false);
    const endAnchor = createAnchorElement(
      { peer: 0n, counter: counter + 1 },
      counter + 1,
      style,
      true,
    );
    this._sequence.insertAtVisible(end, [endAnchor]);
    this._sequence.insertAtVisible(start, [startAnchor]);
    this.#registerAnchor(startAnchor);
    this.#registerAnchor(endAnchor);
    this.#inheritGapStyles(startAnchor.id, 1);
    this.#inheritGapStyles(endAnchor.id, 1);
    this.#applyStyleRange(startAnchor, endAnchor, style);
  }

  /**
   * Rust's `insert_with_txn_and_attr`: the styles text inserted at a position
   * would get, compared with the requested attributes. Returns the marks that
   * make the inserted text carry exactly those attributes.
   */
  #insertOverrides(
    position: number,
    attributes: Readonly<Record<string, Value>>,
  ): [string, unknown][] {
    const entity = this.#insertPosition(position);
    const inherited = new Map<string, RuntimeValue>();
    if (entity > 0 && entity < this._sequence.visibleLength) {
      // Rust's `get_styles_for_insert`: the styles shared by both visible
      // neighbors, resolved per key.
      const left = this._styleIndex.membershipAt(
        this._sequence.atVisible(entity - 1)!.id,
      );
      const right = this._styleIndex.membershipAt(this._sequence.atVisible(entity)!.id);
      if (left !== undefined && right !== undefined) {
        const version = this._styleVersion;
        for (const [key, history] of intersectHistories(left, right)) {
          for (let index = history.length - 1; index >= 0; index -= 1) {
            const style = history[index]!;
            if (
              version === undefined ||
              style.startId.counter + 1 < (version.get(style.startId.peer) ?? 0)
            ) {
              inherited.set(key, style.value);
              break;
            }
          }
        }
      }
    }
    const overrides: [string, unknown][] = [];
    for (const [key, value] of inherited) {
      const requested = attributes[key];
      if (
        Object.hasOwn(attributes, key) &&
        styleValuesEqual(value, normalizeDetachedValue(requested))
      ) {
        continue;
      }
      overrides.push([key, requested ?? null]);
    }
    for (const [key, value] of Object.entries(attributes)) {
      if (!inherited.has(key)) overrides.push([key, value]);
    }
    return overrides;
  }

  #insertAnchor(
    position: number,
    element: TextElement,
    causalVersion: CausalVersion,
  ): void {
    const insertion = fugueInsertion(
      this._sequence,
      position,
      element.id,
      causalVersion,
      true,
    );
    element.originLeft = insertion.originLeft;
    element.originRight = insertion.originRight;
    this._sequence.insertAtPhysical(insertion.insertIndex, [element]);
    recordFugueInsertion(this._sequence, insertion, [element.id]);
    this.#registerAnchor(element);
    this.#inheritGapStyles(element.id, 1, insertion.insertIndex);
  }

  #registerAnchor(element: TextElement): void {
    if (element.anchor === undefined || element.anchor.isEnd) return;
    let starts = this.#anchorStarts.get(element.id.peer);
    if (starts === undefined) {
      starts = [];
      this.#anchorStarts.set(element.id.peer, starts);
    }
    const counter = element.id.counter;
    let low = 0;
    let high = starts.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (starts[middle]! < counter) low = middle + 1;
      else high = middle;
    }
    if (starts[low] !== counter) starts.splice(low, 0, counter);
  }

  /** Counters of the style anchors of `peer` in `[start, end)`, ascending. */
  #anchorCounters(peer: bigint, start: number, end: number): number[] {
    const starts = this.#anchorStarts.get(peer);
    if (starts === undefined) return [];
    let low = 0;
    let high = starts.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (starts[middle]! + 1 < start) low = middle + 1;
      else high = middle;
    }
    const output: number[] = [];
    for (let index = low; index < starts.length && starts[index]! < end; index += 1) {
      const counter = starts[index]!;
      if (counter >= start) output.push(counter);
      if (counter + 1 >= start && counter + 1 < end) output.push(counter + 1);
    }
    return output;
  }

  /**
   * Gives newly inserted elements every style that covers their physical gap:
   * the styles shared by the physical neighbors, which is exactly the set of
   * styles whose start anchor precedes and whose end anchor follows the gap.
   */
  #inheritGapStyles(startId: CodecId, length: number, insertIndex?: number): void {
    if (this._styleIndex.isEmpty) return;
    const sequence = this._sequence;
    let index = insertIndex;
    if (index === undefined) {
      const first = sequence.findByIdRaw(startId);
      index = first === undefined ? undefined : sequence.physicalIndexOf(first);
      if (index === undefined) return;
    }
    if (index === 0) return;
    const left = sequence.atPhysicalRaw(index - 1);
    const right = sequence.atPhysicalRaw(index + length);
    if (left === undefined || right === undefined) return;
    const leftStyles = this._styleIndex.membershipAt(left.id);
    const rightStyles = this._styleIndex.membershipAt(right.id);
    if (leftStyles === undefined || rightStyles === undefined) return;
    const shared =
      leftStyles === rightStyles
        ? leftStyles
        : intersectHistories(leftStyles, rightStyles);
    if (shared.size > 0) {
      this._styleIndex.addMembership([{ start: startId, length }], shared);
    }
  }

  #applyStyleRange(start: TextElement, end: TextElement, style: TextStyle): void {
    const from = this._sequence.physicalIndexOf(start);
    const to = this._sequence.physicalIndexOf(end);
    if (from === undefined || to === undefined || from > to) return;
    this._styleIndex.add(this._sequence.physicalIdRuns(from, to + 1), style.key, style);
  }

  /** Installs `state`, or an empty state, and returns the replaced state. */
  _swapState(state?: SequenceContainerState): SequenceContainerState {
    const previous: TextState = {
      sequence: this._sequence,
      detachedCounter: this._detachedCounter,
      styleIndex: this._styleIndex,
      styleVersion: this._styleVersion,
      anchorStarts: this.#anchorStarts,
    };
    const next = state as TextState | undefined;
    this._sequence = next?.sequence ?? createTextSequence();
    this._detachedCounter = next?.detachedCounter ?? 0;
    this._styleIndex = next?.styleIndex ?? new TextStyleIndex<TextStyle>();
    this._styleVersion = next?.styleVersion;
    this.#anchorStarts = next?.anchorStarts ?? new Map();
    return previous;
  }
}

function buildSequenceElements(
  values: readonly RuntimeValue[],
  ids: readonly CodecId[],
  lamports: readonly number[],
): SequenceElement[] {
  return values.map((value, index) => ({
    value,
    id: ids[index]!,
    lamport: lamports[index]!,
    deleted: false,
    originLeft: undefined,
    originRight: undefined,
  }));
}

function createAnchorElement(
  id: CodecId,
  lamport: number,
  style: TextStyle,
  isEnd: boolean,
): TextElement {
  return {
    value: "",
    id: { peer: id.peer, counter: id.counter },
    lamport,
    deleted: false,
    originLeft: undefined,
    originRight: undefined,
    anchor: { style, isEnd },
  };
}

function createTextSequence(): SequenceIndex<TextElement> {
  return new SequenceIndex<TextElement>(
    (element) => ({
      utf16: element.value.length,
      utf8: utf8CodePointLength(element.value),
    }),
    (element) => countLineBreaks(element.value),
  );
}

/**
 * Rust's `prefer_insert_before` plus its first rule: text inserted at an
 * anchor's position goes before a start anchor of an unmark (a null or false
 * value), before a start anchor whose style does not expand before, and before
 * an end anchor whose style expands after.
 */
function anchorStaysAfterInsert(anchor: TextAnchor): boolean {
  const { style, isEnd } = anchor;
  if (isEnd) return (style.info & 0b100) !== 0;
  return style.value === null || style.value === false || (style.info & 0b010) === 0;
}

function intersectHistories<Meta>(
  left: ReadonlyMap<string, readonly Meta[]>,
  right: ReadonlyMap<string, readonly Meta[]>,
): Map<string, Meta[]> {
  const shared = new Map<string, Meta[]>();
  for (const [key, history] of left) {
    const other = right.get(key);
    if (other === undefined) continue;
    const members = new Set(other);
    const common = history.filter((meta) => members.has(meta));
    if (common.length > 0) shared.set(key, common);
  }
  return shared;
}

const STYLE_VALUE_EQUAL_OPTIONS = { isContainer, undefinedAsNull: true };

/** Deep equality of style values; `undefined` equals `null`. */
function styleValuesEqual(left: unknown, right: unknown): boolean {
  return deepValuesEqual(left, right, STYLE_VALUE_EQUAL_OPTIONS);
}

export class LoroMovableList<T = unknown> extends LoroList<T> {
  _state: MovableListState = new MovableListState((element) =>
    this._bindElement(element),
  );
  /** Values of a list that is not attached to a document. */
  _detachedValues: RuntimeValue[] = [];

  constructor() {
    super();
    // A MovableList keeps positions and elements in `_state`; the inherited
    // element sequence stays empty. Fail loudly if a list-only path reads it.
    Object.defineProperty(this, "_sequence", {
      // Hidden from generic walks (`Object.entries`), which must not trip it.
      enumerable: false,
      get(): never {
        throw new Error("LoroMovableList has no element sequence; use _state");
      },
    });
  }

  kind(): "MovableList" {
    return "MovableList";
  }

  override get _elements(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override get length(): number {
    if (this._doc === undefined) return this._detachedValues.length;
    this._ensureHydrated();
    return this._state.length;
  }

  override get(index: number): T | undefined {
    if (this._doc === undefined) {
      return cloneRuntimeValue(this._detachedValues[index]) as T | undefined;
    }
    this._ensureHydrated();
    return cloneRuntimeValue(this._state.elementAt(index)?.value) as T | undefined;
  }

  override toArray(): T[] {
    return this._rawValues().map((value) => cloneRuntimeValue(value)) as T[];
  }

  override toJSON(): unknown[] {
    return this._rawValues().map((value) => runtimeValueToJson(value));
  }

  override getShallowValue(): unknown[] {
    return this._rawValues().map((value) => runtimeValueToShallow(value));
  }

  override insert(pos: number, value: T): void {
    this._validateInsertPosition(pos);
    if (isContainer(value))
      throw new TypeError("use insertContainer() to attach a child container");
    if (this._doc === undefined) {
      this._detachedValues.splice(pos, 0, normalizeDetachedValue(value));
      return;
    }
    this._doc._listInsert(this, pos, value);
  }

  override delete(pos: number, len: number): void {
    validateRange(pos, len, this.length);
    if (len === 0) return;
    if (this._doc === undefined) {
      this._detachedValues.splice(pos, len);
      return;
    }
    this._doc._sequenceDelete(this, pos, len);
  }

  override insertContainer<C extends Container>(pos: number, child: C): C {
    assertNoUnknownContainer(child);
    this._validateInsertPosition(pos);
    if (this._doc === undefined) {
      this._detachedValues.splice(pos, 0, child);
      child._parentLink = { container: this };
      return child;
    }
    return this._doc._listInsertContainer(this, pos, child);
  }

  /** The ID of the list item (position) at `pos`, which a cursor also anchors. */
  override getIdAt(pos: number): { peer: string; counter: number } | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    const id = this._state.positionAt(pos)?.id;
    return id === undefined
      ? undefined
      : { peer: id.peer.toString(), counter: id.counter };
  }

  /** Like Rust, a cursor anchors the list item ID, which a move leaves behind. */
  override getCursor(pos: number, side: Side = 0): Cursor | undefined {
    assertValidSide(side);
    if (!Number.isSafeInteger(pos) || pos < 0 || this._doc === undefined)
      return undefined;
    this._ensureHydrated();
    const length = this._state.length;
    if (length === 0) return new Cursor(this.id, undefined, side === 0 ? -1 : side, 0);
    if (pos >= length) return new Cursor(this.id, undefined, 1, length);
    return new Cursor(this.id, this._state.positionAt(pos)!.id, side, pos);
  }

  move(from: number, to: number): void {
    // Like Rust's attached `mov`, moving an index onto itself is a no-op even
    // when it is out of range.
    if (this._doc !== undefined && from === to && Number.isSafeInteger(from)) return;
    validateIndex(from, this.length);
    if (!Number.isSafeInteger(to) || to < 0 || to >= this.length) {
      throw new RangeError(`movable-list destination ${to} is out of range`);
    }
    if (from === to) return;
    if (this._doc === undefined) {
      const [value] = this._detachedValues.splice(from, 1);
      this._detachedValues.splice(to, 0, value!);
      return;
    }
    this._doc._movableMove(this, from, to);
  }

  mov(from: number, to: number): void {
    this.move(from, to);
  }

  set(pos: number, value: T): void {
    validateIndex(pos, this.length);
    if (isContainer(value))
      throw new TypeError("use setContainer() to attach a child container");
    if (this._doc === undefined) {
      this._detachedValues[pos] = normalizeDetachedValue(value);
      return;
    }
    this._doc._movableSet(this, pos, value);
  }

  setContainer<C extends Container>(pos: number, child: C): C {
    assertNoUnknownContainer(child);
    validateIndex(pos, this.length);
    if (this._doc === undefined) {
      this._detachedValues[pos] = child;
      child._parentLink = { container: this };
      return child;
    }
    return this._doc._movableSetContainer(this, pos, child);
  }

  getCreatorAt(pos: number): string | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    return this._state.elementAt(pos)?.peer.toString();
  }

  getLastMoverAt(pos: number): string | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    return this._state.positionAt(pos)?.id.peer.toString();
  }

  getLastEditorAt(pos: number): string | undefined {
    if (this._doc === undefined) return undefined;
    this._ensureHydrated();
    return this._state.elementAt(pos)?.valueWriter.peer.toString();
  }

  getElemIdAt(pos: number): ElemId | undefined {
    if (this._doc === undefined || !Number.isSafeInteger(pos) || pos < 0)
      return undefined;
    this._ensureHydrated();
    const element = this._state.elementAt(pos);
    return element === undefined
      ? undefined
      : { peer: element.peer.toString() as PeerID, lamport: element.lamport };
  }

  getElemIds(): ElemId[] {
    if (this._doc === undefined) return [];
    this._ensureHydrated();
    return this._state.visibleElements().map((element) => ({
      peer: element.peer.toString() as PeerID,
      lamport: element.lamport,
    }));
  }

  getIndexOfElemId(id: ElemId): number | undefined {
    if (this._doc === undefined) return undefined;
    if (
      typeof id !== "object" ||
      id === null ||
      !Number.isInteger(id.lamport) ||
      id.lamport < 0 ||
      id.lamport > 0xffff_ffff
    ) {
      throw new RangeError("lamport must be an integer in 0..=4294967295");
    }
    const peer = parsePeerId(id.peer);
    this._ensureHydrated();
    const element = this._state.element(peer, id.lamport);
    if (element === undefined || !this._state.isVisible(element)) return undefined;
    return this._state.indexOf(element);
  }

  /** Current values without cloning, attached or not. */
  _rawValues(): RuntimeValue[] {
    if (this._doc === undefined) return this._detachedValues;
    this._ensureHydrated();
    return this._state.visibleElements().map((element) => element.value);
  }

  override _visibleElements(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override _visibleElementsRange(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override _visibleElementAt(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override _rawValuesRange(start: number, end: number): RuntimeValue[] {
    if (this._doc === undefined) return this._detachedValues.slice(start, end);
    this._ensureHydrated();
    return this._state.visibleElementsRange(start, end).map((element) => element.value);
  }

  override _valuesRange(start: number, end: number): unknown[] {
    if (this._doc === undefined) {
      return this._detachedValues
        .slice(start, end)
        .map((value) => cloneRuntimeValue(value));
    }
    this._ensureHydrated();
    return this._state
      .visibleElementsRange(start, end)
      .map((element) => cloneRuntimeValue(element.value));
  }

  override _insertVisible(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override _insertFugue(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  override _deleteIdSpan(): never {
    throw new Error("LoroMovableList has no element sequence; use _state");
  }

  _bindElement(element: MovableElement): void {
    if (element.value instanceof LoroContainer) {
      element.value._setParentBinding(this, { kind: "movable", element });
    }
  }

  override _reset(): void {
    for (const element of this._state.visibleElements()) {
      if (element.value instanceof LoroContainer) {
        element.value._parentLink = { container: this };
      }
    }
    this._state.reset();
    this._detachedValues = [];
  }

  /** Installs `state`, or an empty state, and returns the replaced state. */
  override _swapState(state?: SequenceContainerState): SequenceContainerState {
    const previous: MovableListSwapState = {
      sequence: this._state.positions as unknown as SequenceIndex<SequenceElement>,
      movable: this._state,
    };
    this._state =
      (state as MovableListSwapState | undefined)?.movable ??
      new MovableListState((element) => this._bindElement(element));
    for (const element of this._state.allElements()) this._bindElement(element);
    return previous;
  }
}

export class LoroCounter extends LoroContainer {
  _sum = new CounterSum();

  kind(): "Counter" {
    return "Counter";
  }

  increment(value: number): void {
    this._ensureHydrated();
    if (typeof value !== "number")
      throw new TypeError("counter increment must be a number");
    if (this._doc === undefined) {
      this._sum = this._sum.add(value);
      return;
    }
    this._doc._counterIncrement(this, value);
  }

  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "Counter" }> {
    return containerToTree(this, args[0]) as Extract<
      ContainerNode<ContainerTreeText<A[0]>>,
      { type: "Counter" }
    >;
  }

  decrement(value: number): void {
    this.increment(-value);
  }

  get value(): number {
    this._ensureHydrated();
    return this._sum.value;
  }

  getValue(): number {
    return this.value;
  }

  toJSON(): number {
    return this.value;
  }

  override getShallowValue(): number {
    return this.value;
  }

  _reset(): void {
    this._sum = new CounterSum();
  }
}

export class LoroUnknown extends LoroContainer {
  readonly _unknownType: number;

  constructor(unknownType: number) {
    super();
    this._unknownType = unknownType;
  }

  kind(): ContainerType {
    return `Unknown(${this._unknownType})` as ContainerType;
  }

  toJSON(): null {
    return null;
  }

  override getShallowValue(): null {
    return null;
  }

  getDeepValueWithID(): { cid: ContainerID; value: null } {
    return { cid: this.id, value: null };
  }

  _reset(): void {}
}

export function unknownContainerCreationError(unknownType: number): TypeError {
  return new TypeError(
    `Cannot create a container of type Unknown(${unknownType}): the type is unknown to this version of Loro`,
  );
}

export function assertNoUnknownContainer(root: unknown): void {
  if (!(root instanceof LoroContainer)) return;
  const stack: LoroContainer[] = [root];
  const seen = new Set<LoroContainer>();
  while (stack.length > 0) {
    const current = stack.pop()!;
    if (seen.has(current)) continue;
    seen.add(current);
    if (current instanceof LoroUnknown) {
      throw unknownContainerCreationError(current._unknownType);
    }
    if (current instanceof LoroMap) {
      current._ensureHydrated();
      for (const record of current._entries.values()) {
        if (!record.deleted && record.value instanceof LoroContainer) {
          stack.push(record.value);
        }
      }
    } else if (current instanceof LoroMovableList) {
      current._ensureHydrated();
      for (const value of current._rawValues()) {
        if (value instanceof LoroContainer) stack.push(value);
      }
    } else if (current instanceof LoroList) {
      current._ensureHydrated();
      for (const element of current._visibleElements()) {
        if (element.value instanceof LoroContainer) stack.push(element.value);
      }
    } else if (current instanceof LoroTree) {
      current._ensureHydrated();
      for (const record of current._nodes.values()) {
        if (!record.deleted) stack.push(record.data);
      }
    }
  }
}

export interface TreeNodeRecord {
  readonly id: CodecId;
  parent: CodecId | undefined;
  position: Uint8Array;
  deleted: boolean;
  writer: LastWriter;
  lastMoveId: CodecId;
  readonly data: LoroMap;
}

interface TreeJsonValue<T> {
  readonly id: TreeID;
  readonly parent: TreeID | null;
  readonly index: number;
  readonly fractional_index: string;
  readonly meta: T;
  readonly children: TreeJsonValue<T>[];
}

export class LoroTree<
  T extends Record<string, unknown> = Record<string, unknown>,
> extends LoroContainer {
  readonly _nodes = new Map<string, TreeNodeRecord>();
  readonly _children = new Map<string, OrderedIndex<TreeNodeRecord>>();
  _moves: import("./tree-moves").TreeMoves | undefined;
  _fractionalIndexEnabled = true;
  _fractionalIndexJitter = 0;
  _jitterRng: (() => number) | undefined;
  #detachedCounter = 0;

  kind(): "Tree" {
    return "Tree";
  }

  createNode(parent?: TreeID, index?: number): LoroTreeNode<T> {
    this._ensureHydrated();
    if (this._doc === undefined) {
      const subject: CodecId = { peer: 0n, counter: this.#detachedCounter++ };
      const parentId = parent === undefined ? undefined : parseTreeId(parent);
      if (parent !== undefined && !this.has(parent)) {
        throw new Error(`Movable Tree Error: TreeID ${parent} doesn't exist`);
      }
      const { position, rearranged } = this._positionFor(parentId, index);
      const data = new LoroMap();
      const record: TreeNodeRecord = {
        id: subject,
        parent: parentId,
        position,
        deleted: false,
        writer: { peer: 0n, lamport: subject.counter },
        lastMoveId: subject,
        data,
      };
      this._setRecord(record);
      for (const item of rearranged) {
        const sibling = this._nodes.get(formatTreeId(item.id));
        if (sibling !== undefined) {
          this._updateRecord(sibling, parentId, item.position, sibling.writer, subject);
        }
      }
      return new LoroTreeNode(this, subject);
    }
    return this._doc._treeCreate(this, parent, index);
  }

  move(target: TreeID, parent?: TreeID, index?: number): void {
    this._ensureHydrated();
    if (this._doc === undefined) {
      const record = this._nodes.get(target);
      if (record === undefined) {
        throw new Error(`Movable Tree Error: TreeID ${target} doesn't exist`);
      }
      if (parent !== undefined && !this.has(parent)) {
        throw new Error(`Movable Tree Error: TreeID ${parent} doesn't exist`);
      }
      const parentId = parent === undefined ? undefined : parseTreeId(parent);
      const subject = record.id;
      let ancestor = parentId;
      for (
        let steps = 0;
        ancestor !== undefined && steps <= this._nodes.size;
        steps += 1
      ) {
        if (compareIds(ancestor, subject) === 0) {
          throw new RangeError("cannot move a tree node below itself or its descendant");
        }
        const cur = this._nodes.get(formatTreeId(ancestor));
        ancestor = cur === undefined || cur.deleted ? undefined : cur.parent;
      }
      const { position, rearranged } = this._positionFor(parentId, index, subject);
      const moveId: CodecId = { peer: 0n, counter: this.#detachedCounter++ };
      this._updateRecord(
        record,
        parentId,
        position,
        { peer: 0n, lamport: moveId.counter },
        moveId,
      );
      for (const item of rearranged) {
        const sibling = this._nodes.get(formatTreeId(item.id));
        if (sibling !== undefined) {
          this._updateRecord(sibling, parentId, item.position, sibling.writer, moveId);
        }
      }
      return;
    }
    this._doc._treeMove(this, target, parent, index);
  }

  delete(target: TreeID): void {
    this._ensureHydrated();
    if (this._doc === undefined) {
      const record = this._nodes.get(target);
      if (record === undefined || this._isNodeHidden(record)) {
        throw new Error(
          `Movable Tree Error: TreeID ${target} is deleted or does not exist`,
        );
      }
      const deleteId: CodecId = { peer: 0n, counter: this.#detachedCounter++ };
      this._deleteRecord(record, { peer: 0n, lamport: deleteId.counter }, deleteId);
      return;
    }
    this._doc._treeDelete(this, target);
  }

  has(target: TreeID): boolean {
    this._ensureHydrated();
    return this._nodes.has(target);
  }

  contains(target: TreeID): boolean {
    return this.has(target);
  }

  isNodeDeleted(target: TreeID): boolean {
    this._ensureHydrated();
    const record = this._nodes.get(target);
    if (record === undefined) {
      throw new Error(`Movable Tree Error: TreeID ${target} doesn't exist`);
    }
    return this._isNodeHidden(record);
  }

  /** Whether the node or one of its ancestors is deleted. */
  _isNodeHidden(record: TreeNodeRecord): boolean {
    let current: TreeNodeRecord | undefined = record;
    // A parent chain longer than the node count can only be a cycle.
    for (let steps = 0; steps <= this._nodes.size; steps += 1) {
      if (current === undefined || current.deleted) return true;
      if (current.parent === undefined) return false;
      current = this._nodes.get(formatTreeId(current.parent));
    }
    return true;
  }

  enableFractionalIndex(jitter = 0): void {
    if (!Number.isSafeInteger(jitter) || jitter < 0 || jitter > 0xff) {
      throw new RangeError("fractional-index jitter must be an unsigned byte");
    }
    this._fractionalIndexEnabled = true;
    this._fractionalIndexJitter = jitter;
    this._jitterRng =
      jitter > 0 && this._doc !== undefined
        ? createPeerJitterRng(this._doc.peerId)
        : undefined;
  }

  disableFractionalIndex(): void {
    this._fractionalIndexEnabled = false;
    this._fractionalIndexJitter = 0;
    this._jitterRng = undefined;
  }

  isFractionalIndexEnabled(): boolean {
    return this._fractionalIndexEnabled;
  }

  getNodeByID(target: TreeID): LoroTreeNode<T> | undefined {
    this._ensureHydrated();
    const record = this._nodes.get(target);
    return record === undefined ? undefined : new LoroTreeNode(this, record.id);
  }

  /**
   * Alive nodes in breadth-first order from the roots, like Rust. With
   * `withDeleted`, the deleted nodes and their subtrees follow.
   */
  getNodes(options: { withDeleted?: boolean } = {}): LoroTreeNode<T>[] {
    this._ensureHydrated();
    const records = this._subtreeRecords(this._childrenOf(undefined));
    if (options.withDeleted === true) {
      const deleted = [...this._nodes.values()].filter((record) => record.deleted);
      for (const record of this._subtreeRecords(deleted)) records.push(record);
    }
    return records.map((record) => new LoroTreeNode<T>(this, record.id));
  }

  /** Every node, including deleted ones, as in Rust. */
  nodes(): LoroTreeNode<T>[] {
    this._ensureHydrated();
    return [...this._nodes.values()].map(
      (record) => new LoroTreeNode<T>(this, record.id),
    );
  }

  _subtreeRecords(starts: readonly TreeNodeRecord[]): TreeNodeRecord[] {
    const output = [...starts];
    for (let index = 0; index < output.length; index += 1) {
      for (const child of this._childrenOf(output[index]!.id)) output.push(child);
    }
    return output;
  }

  roots(): LoroTreeNode<T>[] {
    this._ensureHydrated();
    return this._childrenOf(undefined).map(
      (record) => new LoroTreeNode<T>(this, record.id),
    );
  }

  toArray(): TreeNodeValue<T>[] {
    this._ensureHydrated();
    return this._childrenOf(undefined).map(
      (record, index) =>
        serializeTreeNode(this, record, index, TREE_ARRAY_OPTIONS) as TreeNodeValue<T>,
    );
  }

  toJSON(): TreeJsonValue<T>[] {
    this._ensureHydrated();
    return this._childrenOf(undefined).map(
      (record, index) => this._recordToValue(record, index) as TreeJsonValue<T>,
    );
  }

  override getShallowValue(): TreeNodeShallowValue[] {
    return this._childrenOf(undefined).map((record, index) =>
      this._recordToShallowValue(record, index),
    );
  }

  getDeepValueWithID(): ValueWithContainerID {
    return containerDeepValueWithId(this) as ValueWithContainerID;
  }

  toContainerTree<A extends [options?: ContainerTreeOptions]>(
    ...args: A
  ): Extract<ContainerNode<ContainerTreeText<A[0]>>, { type: "Tree" }> {
    return containerToTree(this, args[0]) as Extract<
      ContainerNode<ContainerTreeText<A[0]>>,
      { type: "Tree" }
    >;
  }

  /** How many current children of `parent` sort before `key`, in O(log n). */
  _childRank(
    parent: CodecId | undefined,
    key: Pick<TreeNodeRecord, "position" | "writer" | "id">,
  ): number {
    this._ensureHydrated();
    return (
      this._children
        .get(treeParentKey(parent))
        ?._lowerBoundBy((record) => compareTreeRecords(record, key as TreeNodeRecord)) ??
      0
    );
  }

  _childCount(parent: CodecId | undefined): number {
    this._ensureHydrated();
    return this._children.get(treeParentKey(parent))?.size ?? 0;
  }

  _childrenOf(parent: CodecId | undefined): TreeNodeRecord[] {
    this._ensureHydrated();
    return this._children.get(treeParentKey(parent))?.values() ?? [];
  }

  _nodeAt(parent: CodecId | undefined, index: number): LoroTreeNode<T> | undefined {
    const record = this._children.get(treeParentKey(parent))?.at(index);
    return record === undefined ? undefined : new LoroTreeNode<T>(this, record.id);
  }

  _rootJsonValueAt(index: number): TreeJsonValue<T> | undefined {
    const roots = this._children.get(treeParentKey(undefined));
    const normalized = index < 0 ? (roots?.size ?? 0) + index : index;
    const record = roots?.at(normalized);
    return record === undefined
      ? undefined
      : (this._recordToValue(record, normalized) as TreeJsonValue<T>);
  }

  _rootCount(): number {
    return this._children.get(treeParentKey(undefined))?.size ?? 0;
  }

  _rootJsonValuesRange(start: number, end: number): TreeJsonValue<T>[] {
    return (
      this._children.get(treeParentKey(undefined))?.valuesRange(start, end) ?? []
    ).map(
      (record, offset) => this._recordToValue(record, start + offset) as TreeJsonValue<T>,
    );
  }

  /**
   * Port of Rust's `generate_fi_at`: the position for a node placed at
   * `index` among `parent`'s children, not counting `exclude`. When both
   * neighbors share a position there is no index between them, so the right
   * neighbor and every following sibling with that position get new
   * positions in `rearranged`, in order.
   */
  _positionFor(
    parent: CodecId | undefined,
    index?: number,
    exclude?: CodecId,
  ): { position: Uint8Array; rearranged: { id: CodecId; position: Uint8Array }[] } {
    if (!this._fractionalIndexEnabled) {
      if (index !== undefined) {
        throw new Error(
          "Movable Tree Error: Fractional index is not enabled, you should enable it first by `LoroTree::set_enable_fractional_index`",
        );
      }
      return { position: Uint8Array.of(0x80), rearranged: [] };
    }
    const jitter = this._fractionalIndexJitter;
    if (jitter > 0 && this._jitterRng === undefined && this._doc !== undefined) {
      this._jitterRng = createPeerJitterRng(this._doc.peerId);
    }
    const rng = this._jitterRng;
    const children = this._children.get(treeParentKey(parent));
    const excluded =
      exclude === undefined ? undefined : this._nodes.get(formatTreeId(exclude));
    const excludedIndex =
      excluded === undefined ||
      excluded.deleted ||
      !sameOptionalId(excluded.parent, parent)
        ? undefined
        : children?.indexOf(excluded);
    const length = (children?.size ?? 0) - (excludedIndex === undefined ? 0 : 1);
    const position = index ?? length;
    if (!Number.isSafeInteger(position) || position < 0 || position > length) {
      throw new RangeError(`tree index ${position} is out of range`);
    }
    const siblingAt = (siblingIndex: number): TreeNodeRecord | undefined =>
      children?.at(
        excludedIndex !== undefined && siblingIndex >= excludedIndex
          ? siblingIndex + 1
          : siblingIndex,
      );
    const left = position === 0 ? undefined : siblingAt(position - 1)!.position;
    const right = position === length ? undefined : siblingAt(position)!;
    if (left === undefined || right === undefined || !bytesEqual(left, right.position)) {
      return {
        position: fractionalIndexBetween(left, right?.position, jitter, rng),
        rearranged: [],
      };
    }
    const reset = [right];
    let nextRight: Uint8Array | undefined;
    for (let sibling = position + 1; sibling < length; sibling += 1) {
      const record = siblingAt(sibling)!;
      if (!bytesEqual(record.position, left)) {
        nextRight = record.position;
        break;
      }
      reset.push(record);
    }
    const positions = fractionalIndexesBetween(
      left,
      nextRight,
      reset.length + 1,
      jitter,
      rng,
    );
    return {
      position: positions[0]!,
      rearranged: reset.map((record, offset) => ({
        id: record.id,
        position: positions[offset + 1]!,
      })),
    };
  }

  _setRecord(record: TreeNodeRecord): void {
    this._nodes.set(formatTreeId(record.id), record);
    record.data._setParentBinding(this, { kind: "tree", record });
    if (!record.deleted) this._childrenIndex(record.parent).add(record);
  }

  _updateRecord(
    record: TreeNodeRecord,
    parent: CodecId | undefined,
    position: Uint8Array,
    writer: LastWriter,
    lastMoveId: CodecId,
  ): void {
    if (!record.deleted) this._children.get(treeParentKey(record.parent))?.delete(record);
    record.parent = parent;
    record.position = position;
    record.deleted = false;
    record.writer = writer;
    record.lastMoveId = lastMoveId;
    this._childrenIndex(parent).add(record);
  }

  _deleteRecord(record: TreeNodeRecord, writer: LastWriter, lastMoveId: CodecId): void {
    if (!record.deleted) this._children.get(treeParentKey(record.parent))?.delete(record);
    record.deleted = true;
    record.writer = writer;
    record.lastMoveId = lastMoveId;
  }

  _removeRecord(record: TreeNodeRecord): void {
    if (!record.deleted) this._children.get(treeParentKey(record.parent))?.delete(record);
    record.deleted = true;
    this._nodes.delete(formatTreeId(record.id));
  }

  _indexOf(record: TreeNodeRecord): number {
    return this._children.get(treeParentKey(record.parent))?.indexOf(record) ?? -1;
  }

  _recordToValue(
    record: TreeNodeRecord,
    index = this._indexOf(record),
  ): TreeJsonValue<Record<string, unknown>> {
    return serializeTreeNode(this, record, index, TREE_JSON_OPTIONS);
  }

  _recordToNodeValue(
    record: TreeNodeRecord,
    index = this._indexOf(record),
  ): TreeNodeJSON<Record<string, unknown>> {
    return serializeTreeNode(this, record, index, TREE_NODE_OPTIONS);
  }

  _recordToShallowValue(
    record: TreeNodeRecord,
    index = this._indexOf(record),
  ): TreeNodeShallowValue {
    return serializeTreeNode(this, record, index, TREE_SHALLOW_OPTIONS);
  }

  _reset(): void {
    for (const record of this._nodes.values()) {
      record.data._parentLink = { container: this };
    }
    this._nodes.clear();
    this._children.clear();
    this._moves = undefined;
  }

  private _childrenIndex(parent: CodecId | undefined): OrderedIndex<TreeNodeRecord> {
    const key = treeParentKey(parent);
    let index = this._children.get(key);
    if (index === undefined) {
      index = new OrderedIndex(compareTreeRecords);
      this._children.set(key, index);
    }
    return index;
  }
}

export class LoroTreeNode<T extends Record<string, unknown> = Record<string, unknown>> {
  readonly #tree: LoroTree<T>;
  readonly #id: CodecId;

  constructor(tree: LoroTree<T>, id: CodecId) {
    this.#tree = tree;
    this.#id = id;
  }

  free(): void {}

  get id(): TreeID {
    return formatTreeId(this.#id);
  }

  get data(): LoroMap<T> {
    return this.#record().data as LoroMap<T>;
  }

  createNode(index?: number): LoroTreeNode<T> {
    return this.#tree.createNode(this.id, index);
  }

  move(parent?: LoroTreeNode<T>, index?: number): void {
    this.#tree.move(this.id, parent?.id, index);
  }

  moveAfter(target: LoroTreeNode<T>): void {
    // Rust's mov_after: the index is counted without this node.
    const parent = target.parent();
    const targetIndex = target.index();
    const selfIndex = this.index();
    if (targetIndex === undefined) {
      throw new Error(`Movable Tree Error: TreeID ${target.id} is deleted`);
    }
    let index = targetIndex + 1;
    if (this.#hasParent(parent) && selfIndex !== undefined && selfIndex < index) {
      index -= 1;
    }
    this.move(parent, index);
  }

  moveBefore(target: LoroTreeNode<T>): void {
    const parent = target.parent();
    const targetIndex = target.index();
    const selfIndex = this.index();
    if (targetIndex === undefined) {
      throw new Error(`Movable Tree Error: TreeID ${target.id} is deleted`);
    }
    let index = targetIndex;
    if (
      this.#hasParent(parent) &&
      index >= 1 &&
      selfIndex !== undefined &&
      selfIndex < index
    ) {
      index -= 1;
    }
    this.move(parent, index);
  }

  #hasParent(parent: LoroTreeNode<T> | undefined): boolean {
    const record = this.#record();
    return (
      !record.deleted &&
      (parent === undefined
        ? record.parent === undefined
        : record.parent !== undefined && formatTreeId(record.parent) === parent.id)
    );
  }

  parent(): LoroTreeNode<T> | undefined {
    const record = this.#record();
    if (record.deleted) {
      return new LoroTreeNode(this.#tree, DELETED_TREE_ROOT_ID);
    }
    const parent = record.parent;
    return parent === undefined ? undefined : new LoroTreeNode(this.#tree, parent);
  }

  children(): LoroTreeNode<T>[] | undefined {
    const children = this.#tree._childrenOf(this.#id);
    if (children.length === 0) return undefined;
    return children.map((record) => new LoroTreeNode(this.#tree, record.id));
  }

  _childAt(index: number): LoroTreeNode<T> | undefined {
    return this.#tree._nodeAt(this.#id, index);
  }

  index(): number | undefined {
    const record = this.#record();
    if (record.deleted) return undefined;
    const idx = this.#tree._indexOf(record);
    return idx === -1 ? undefined : idx;
  }

  fractionalIndex(): string | undefined {
    if (this.#tree._doc === undefined) {
      throw new Error("Tree is detached");
    }
    const record = this.#record();
    if (record.deleted) return undefined;
    if (!this.#tree._fractionalIndexEnabled) return "80";
    const hex = bytesToHex(record.position).toUpperCase();
    return hex || "80";
  }

  isDeleted(): boolean {
    return this.#tree._isNodeHidden(this.#record());
  }

  getLastMoveId(): { peer: string; counter: number } | undefined {
    const record = this.#tree._nodes.get(this.id);
    if (record === undefined) return undefined;
    const id = record.lastMoveId;
    return { peer: id.peer.toString(), counter: id.counter };
  }

  creationId(): { peer: string; counter: number } {
    return { peer: this.#id.peer.toString(), counter: this.#id.counter };
  }

  creator(): string {
    return this.#id.peer.toString();
  }

  toJSON(): TreeNodeJSON<T> {
    return this.#tree._recordToNodeValue(this.#record()) as TreeNodeJSON<T>;
  }

  _codecId(): CodecId {
    return this.#id;
  }

  #record(): TreeNodeRecord {
    const record = this.#tree._nodes.get(this.id);
    if (record === undefined) throw new Error(`tree node ${this.id} does not exist`);
    return record;
  }
}

export class Cursor {
  readonly #containerId: ContainerID;
  readonly #id: CodecId | undefined;
  readonly #side: Side;
  readonly #originPosition: number;

  constructor(
    containerId: ContainerID,
    id: CodecId | undefined,
    side: Side,
    originPosition = 0,
  ) {
    this.#containerId = containerId;
    this.#id = id;
    this.#side = side;
    this.#originPosition = originPosition;
  }

  free(): void {}

  containerId(): ContainerID {
    return this.#containerId;
  }

  pos(): { peer: string; counter: number } | undefined {
    return this.#id === undefined
      ? undefined
      : { peer: this.#id.peer.toString(), counter: this.#id.counter };
  }

  side(): Side {
    return this.#side;
  }

  kind(): "Cursor" {
    return "Cursor";
  }

  encode(): Uint8Array {
    const writer = new PostcardWriter();
    writer.writeOption(this.#id, (output, id) => {
      output.writeU64(id.peer);
      output.writeI32(id.counter);
    });
    writePostcardCursorContainer(writer, parseContainerId(this.#containerId));
    writer.writeU32(cursorSideToVariant(this.#side));
    writer.writeUsize(this.#originPosition);
    return writer.toUint8Array();
  }

  static decode(bytes: Uint8Array): Cursor {
    const reader = new PostcardReader(bytes);
    const id = reader.readOption((input) => {
      const peer = input.readU64();
      const counter = input.readI32();
      if (counter < 0) throw new RangeError("cursor ID counter must be non-negative");
      return { peer, counter };
    });
    const containerId = readPostcardCursorContainer(reader);
    if (containerId.kind === "normal" && containerId.counter < 0) {
      throw new RangeError("cursor container ID counter must be non-negative");
    }
    const side = cursorSideFromVariant(reader.readU32());
    const originPosition = reader.readUsize();
    reader.assertEnd();
    return new Cursor(formatContainerId(containerId), id, side, originPosition);
  }

  _idValue(): CodecId | undefined {
    return this.#id;
  }

  _originPositionValue(): number {
    return this.#originPosition;
  }
}

function writePostcardCursorContainer(
  writer: PostcardWriter,
  id: CodecContainerId,
): void {
  if (id.kind === "root") {
    writer.writeU32(0);
    writer.writeString(id.name);
  } else {
    writer.writeU32(1);
    writer.writeU64(id.peer);
    writer.writeI32(id.counter);
  }
  writer.writeU8(containerTypeToHistoricalByte(id.containerType));
}

function readPostcardCursorContainer(reader: PostcardReader): CodecContainerId {
  const variant = reader.readU32();
  if (variant === 0) {
    const name = reader.readString();
    const containerType = containerTypeFromHistoricalByte(reader.readU8());
    return { kind: "root", name, containerType };
  }
  if (variant === 1) {
    const peer = reader.readU64();
    const counter = reader.readI32();
    const containerType = containerTypeFromHistoricalByte(reader.readU8());
    return { kind: "normal", peer, counter, containerType };
  }
  throw new TypeError(`unsupported cursor container variant ${variant}`);
}

function cursorSideToVariant(side: Side): number {
  return side === -1 ? 0 : side === 0 ? 1 : 2;
}

function cursorSideFromVariant(variant: number): Side {
  if (variant === 0) return -1;
  if (variant === 1) return 0;
  if (variant === 2) return 1;
  throw new TypeError(`unsupported cursor side variant ${variant}`);
}

export type Container =
  | LoroMap
  | LoroList
  | LoroText
  | LoroMovableList
  | LoroTree
  | LoroCounter;

export function isContainer(value: unknown): value is Container {
  return value instanceof LoroContainer;
}

export function getType(value: unknown): ContainerType | "Json" {
  return isContainer(value) ? value.kind() : "Json";
}

interface TreeSerializeOptions {
  readonly camelCase?: boolean;
  readonly undefinedRootParent?: boolean;
  readonly deletedSentinel?: boolean;
  readonly meta: (data: LoroMap) => unknown;
}

const TREE_JSON_OPTIONS: TreeSerializeOptions = {
  meta: (data) => data.toJSON(),
};

const TREE_NODE_OPTIONS: TreeSerializeOptions = {
  camelCase: true,
  undefinedRootParent: true,
  deletedSentinel: true,
  meta: (data) => data.toJSON(),
};

const TREE_SHALLOW_OPTIONS: TreeSerializeOptions = {
  deletedSentinel: true,
  meta: (data) => data.id,
};

const DELETED_TREE_ROOT_ID: CodecId = {
  peer: 0xffff_ffff_ffff_ffffn,
  counter: 0x7fff_ffff,
};

const TREE_ARRAY_OPTIONS: TreeSerializeOptions = {
  camelCase: true,
  undefinedRootParent: true,
  deletedSentinel: true,
  meta: (data) => data,
};

const TREE_DEEP_ID_OPTIONS: TreeSerializeOptions = {
  meta: containerDeepValueWithId,
};

/** Iterative DFS serialization (safe for deeply nested trees, #1206). */
function serializeTreeNode<T extends Record<string, unknown>, R>(
  tree: LoroTree<T>,
  rootRecord: TreeNodeRecord,
  rootIndex: number,
  options: TreeSerializeOptions,
): R {
  const makeNode = (
    record: TreeNodeRecord,
    index: number,
  ): { node: Record<string, unknown>; children: unknown[] } => {
    const deleted = options.deletedSentinel === true && record.deleted;
    const parent = deleted
      ? "2147483647@18446744073709551615"
      : record.parent === undefined
        ? options.undefinedRootParent
          ? undefined
          : null
        : formatTreeId(record.parent);
    const fractionalIndex = bytesToHex(record.position).toUpperCase();
    const children: unknown[] = [];
    const node: Record<string, unknown> = {
      id: formatTreeId(record.id),
      parent,
      index: deleted ? 0 : index,
      ...(options.camelCase
        ? { fractionalIndex: fractionalIndex || "80" }
        : { fractional_index: fractionalIndex }),
      meta: options.meta(record.data),
      children,
    };
    return { node, children };
  };
  const root = makeNode(rootRecord, rootIndex);
  const stack: { record: TreeNodeRecord; children: unknown[] }[] = [
    { record: rootRecord, children: root.children },
  ];
  while (stack.length > 0) {
    const frame = stack.pop()!;
    const childRecords = tree._childrenOf(frame.record.id);
    for (let i = 0; i < childRecords.length; i += 1) {
      const childRecord = childRecords[i]!;
      const built = makeNode(childRecord, i);
      frame.children.push(built.node);
      stack.push({ record: childRecord, children: built.children });
    }
  }
  return root.node as R;
}

export function runtimeValueToJson(value: RuntimeValue): unknown {
  return mapRuntimeValue(value, (container) => container.toJSON());
}

export function runtimeValueToShallow(value: RuntimeValue): unknown {
  return mapRuntimeValue(value, (container) => container.id);
}

export function containerDeepValueWithId(container: Container): unknown {
  return { cid: container.id, value: containerValueWithId(container) };
}

function containerValueWithId(container: Container): unknown {
  if (container instanceof LoroMap) {
    return Object.fromEntries(
      container
        .keys()
        .map((key) => [key, runtimeValueDeepWithId(container._entries.get(key)!.value!)]),
    );
  }
  if (container instanceof LoroUnknown) return null;
  if (container instanceof LoroText) return container.toString();
  if (container instanceof LoroCounter) return container.value;
  if (container instanceof LoroTree) {
    return container
      ._childrenOf(undefined)
      .map((record, index) =>
        serializeTreeNode(container, record, index, TREE_DEEP_ID_OPTIONS),
      );
  }
  if (container instanceof LoroMovableList) {
    return container._rawValues().map((value) => runtimeValueDeepWithId(value));
  }
  return container
    ._visibleElements()
    .map((element) => runtimeValueDeepWithId(element.value));
}

function runtimeValueDeepWithId(value: RuntimeValue): unknown {
  return mapRuntimeValue(value, containerDeepValueWithId);
}

export function cloneRuntimeValue(value: RuntimeValue | undefined): unknown {
  return mapRuntimeValue(value, (container) => container);
}

function mapRuntimeValue(
  value: RuntimeValue | undefined,
  onContainer: (container: Container) => unknown,
): unknown {
  if (value === undefined) return undefined;
  if (isContainer(value)) return onContainer(value);
  if (value instanceof Uint8Array) return value.slice();
  if (Array.isArray(value)) {
    return value.map((item) => mapRuntimeValue(item, onContainer));
  }
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [
        key,
        mapRuntimeValue(item, onContainer),
      ]),
    );
  }
  return value;
}

function normalizeDetachedValue(value: unknown, topLevel = true): RuntimeValue {
  if (value === undefined) return null;
  if (
    value === null ||
    typeof value === "string" ||
    typeof value === "boolean" ||
    typeof value === "number"
  ) {
    return value;
  }
  if (value instanceof Uint8Array) return value.slice();
  if (Array.isArray(value))
    return value.map((item) => normalizeDetachedValue(item, false));
  if (isContainer(value)) {
    if (!topLevel) {
      throw new TypeError("containers cannot be nested inside plain values");
    }
    return value;
  }
  if (value instanceof Map) {
    const out: Record<string, RuntimeValue> = {};
    for (const [key, item] of value.entries()) {
      if (typeof key !== "string") throw new TypeError("Map keys must be strings");
      out[key] = normalizeDetachedValue(item, false);
    }
    return out;
  }
  if (typeof value === "object") {
    if (Object.getOwnPropertySymbols(value).length > 0) {
      throw new TypeError("Object keys must be strings");
    }
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [
        key,
        normalizeDetachedValue(item, false),
      ]),
    );
  }
  throw new TypeError(`unsupported Loro value type: ${typeof value}`);
}

export function insertFugueElements<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  position: number,
  inserted: T[],
  causalVersion: CausalVersion,
  useOriginIndex = true,
  positionHint?: FuguePositionHint<T>,
): void {
  if (inserted.length === 0) return;

  const insertion = fugueInsertion(
    sequence,
    position,
    inserted[0]!.id,
    causalVersion,
    useOriginIndex,
    positionHint,
  );
  const { insertIndex, originLeft, originRight } = insertion;

  for (let index = 0; index < inserted.length; index += 1) {
    inserted[index]!.originLeft = index === 0 ? originLeft : inserted[index - 1]!.id;
    inserted[index]!.originRight = originRight;
  }

  sequence.insertAtPhysical(insertIndex, inserted);
  recordFugueInsertion(
    sequence,
    insertion,
    inserted.map((element) => element.id),
  );
}

interface FugueOriginEntry {
  readonly id: CodecId;
  readonly originLeft: CodecId | undefined;
  readonly originRight: CodecId | undefined;
}

interface FugueOriginIndex {
  structureVersion: number;
  readonly explicitChildren: Map<string, FugueOriginEntry[]>;
  /**
   * Sorted counters, per peer, of the elements that are not the implicit child
   * of their predecessor ID. Every other element is linked to `counter - 1`, so
   * an origin-left walk can jump from any element to the head of its run.
   */
  readonly explicitCounters: Map<bigint, number[]>;
}

interface FugueInsertionResult {
  readonly insertIndex: number;
  readonly originLeft: CodecId | undefined;
  readonly originRight: CodecId | undefined;
  readonly indexUpdate?: FugueOriginIndex | undefined;
}

export interface FuguePositionHint<T extends SequenceElement> {
  readonly current: boolean;
  readonly left: T | undefined;
  readonly startIndex?: number | undefined;
  readonly right?: T | undefined;
}

const fugueOriginIndexes = new WeakMap<object, FugueOriginIndex>();

function fugueInsertion<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  position: number,
  insertedId: CodecId,
  causalVersion: CausalVersion,
  useOriginIndex = true,
  positionHint?: FuguePositionHint<T>,
): FugueInsertionResult {
  const current = positionHint?.current ?? sequence.isFullyIncluded(causalVersion);
  const currentContext =
    positionHint === undefined && current
      ? sequence.visibleInsertionContext(Math.min(position, sequence.visibleLength))
      : undefined;
  const authoredVisible =
    positionHint === undefined && !current
      ? sequence.causalView(causalVersion)
      : undefined;
  const authoredLength = current ? sequence.visibleLength : authoredVisible?.length;
  const authoredPosition = Math.min(position, authoredLength ?? position);
  const left =
    positionHint === undefined
      ? current
        ? currentContext?.left
        : authoredVisible?.at(authoredPosition - 1)
      : positionHint.left;
  const originLeft = left?.id;
  const startIndex =
    positionHint?.startIndex ??
    currentContext?.startIndex ??
    (left === undefined ? 0 : (sequence.physicalIndexOf(left) ?? -1) + 1);
  const currentRight = !current
    ? undefined
    : positionHint?.startIndex !== undefined
      ? positionHint.right
      : currentContext !== undefined
        ? currentContext.right
        : sequence.atPhysicalRaw(startIndex);
  const right = current
    ? currentRight === undefined
      ? undefined
      : { element: currentRight, index: startIndex }
    : sequence.findNextIncludedPhysical(startIndex, causalVersion);
  const originRightIndex = right?.index ?? sequence.allLength;
  const originRight = right?.element.id;

  // There is no concurrent/future interval to order. Avoid allocating and
  // maintaining an origin index for the overwhelmingly common local-edit path;
  // structureVersion will force a rebuild if a later merge needs the index.
  if (startIndex === originRightIndex) {
    return { insertIndex: startIndex, originLeft, originRight };
  }

  if (useOriginIndex) {
    const indexed = indexedFugueInsertion(
      sequence,
      startIndex,
      originRightIndex,
      originLeft,
      originRight,
      insertedId,
    );
    if (indexed !== undefined) return indexed;
  }

  return scannedFugueInsertion(
    sequence,
    startIndex,
    originRightIndex,
    originLeft,
    originRight,
    insertedId,
  );
}

function scannedFugueInsertion<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  startIndex: number,
  originRightIndex: number,
  originLeft: CodecId | undefined,
  originRight: CodecId | undefined,
  insertedId: CodecId,
): FugueInsertionResult {
  const parentRightIndex = directRightParentIndex(sequence, originLeft, originRight);

  let insertIndex = startIndex;
  let scanning = false;
  const visited = new Set<string>();
  for (let index = startIndex; index < originRightIndex; index += 1) {
    const other = sequence.atPhysicalRaw(index)!;
    if (
      !sameOptionalId(other.originLeft, originLeft) &&
      (other.originLeft === undefined || !visited.has(sequenceIdKey(other.originLeft)))
    ) {
      break;
    }

    visited.add(sequenceIdKey(other.id));
    if (sameOptionalId(other.originLeft, originLeft)) {
      const step = compareFugueSibling(
        sequence,
        originLeft,
        originRight,
        parentRightIndex,
        other,
        insertedId,
      );
      if (step === "break") break;
      scanning = step === "scan";
    }

    if (!scanning) insertIndex = index + 1;
  }

  return { insertIndex, originLeft, originRight };
}

function indexedFugueInsertion<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  startIndex: number,
  originRightIndex: number,
  originLeft: CodecId | undefined,
  originRight: CodecId | undefined,
  insertedId: CodecId,
): FugueInsertionResult | undefined {
  const originIndex = getFugueOriginIndex(sequence);
  const children = fugueDirectChildren(sequence, originIndex, originLeft);
  const positioned: { readonly entry: FugueOriginEntry; readonly index: number }[] = [];
  for (const entry of children) {
    const element = sequence.findByIdRaw(entry.id);
    const index = element === undefined ? undefined : sequence.physicalIndexOf(element);
    if (index === undefined) return undefined;
    positioned.push({ entry, index });
  }
  positioned.sort((left, right) => left.index - right.index);

  const candidates = positioned.filter(
    (child) => child.index >= startIndex && child.index < originRightIndex,
  );
  const parentRightIndex = directRightParentIndex(sequence, originLeft, originRight);
  let insertIndex = startIndex;
  let scanning = false;
  let afterLastChild = false;
  for (let childIndex = 0; childIndex < candidates.length; childIndex += 1) {
    const { entry: other } = candidates[childIndex]!;
    const step = compareFugueSibling(
      sequence,
      originLeft,
      originRight,
      parentRightIndex,
      other,
      insertedId,
    );
    if (step === "break") break;
    scanning = step === "scan";

    if (!scanning) {
      const next = candidates[childIndex + 1];
      insertIndex = next?.index ?? originRightIndex;
      afterLastChild = next === undefined;
    }
  }

  // Sibling subtrees are contiguous, so the gap between two direct children
  // belongs to the earlier one. After the last child, the interval can also
  // hold concurrent elements whose origin is left of `originLeft`; the scan
  // stops before them, so the insertion must too.
  const lastChild = candidates.at(-1);
  if (afterLastChild && originLeft !== undefined && lastChild !== undefined) {
    const left = sequence.findByIdRaw(originLeft);
    const leftIndex = left === undefined ? undefined : sequence.physicalIndexOf(left);
    if (leftIndex === undefined) return undefined;
    const inSubtree = (index: number): boolean =>
      fugueDescendsFrom(
        sequence,
        originIndex,
        sequence.atPhysicalRaw(index)!.id,
        originLeft,
        leftIndex,
      );
    if (!inSubtree(originRightIndex - 1)) {
      let low = lastChild.index + 1;
      let high = originRightIndex - 1;
      while (low < high) {
        const middle = (low + high) >>> 1;
        if (inSubtree(middle)) low = middle + 1;
        else high = middle;
      }
      insertIndex = low;
    }
  }

  return {
    insertIndex,
    originLeft,
    originRight,
    indexUpdate: originIndex,
  };
}

function compareFugueSibling<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  originLeft: CodecId | undefined,
  originRight: CodecId | undefined,
  parentRightIndex: number | undefined,
  other: { readonly id: CodecId; readonly originRight: CodecId | undefined },
  insertedId: CodecId,
): "break" | "scan" | "advance" {
  if (sameOptionalId(other.originRight, originRight)) {
    return other.id.peer > insertedId.peer ? "break" : "advance";
  }
  const otherParentRightIndex = directRightParentIndex(
    sequence,
    originLeft,
    other.originRight,
  );
  const ordering = compareOptionalPositions(otherParentRightIndex, parentRightIndex);
  if (ordering < 0) return "scan";
  if (ordering === 0 && other.id.peer > insertedId.peer) return "break";
  return "advance";
}

/**
 * Whether `ancestor`, at physical index `ancestorIndex`, is on the origin-left
 * chain of `id`. Ancestors precede their descendants, so the walk stops at the
 * first origin left of `ancestorIndex`; runs of implicit children are skipped
 * through `explicitCounters`.
 */
function fugueDescendsFrom<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  index: FugueOriginIndex,
  id: CodecId,
  ancestor: CodecId,
  ancestorIndex: number,
): boolean {
  let current = id;
  for (;;) {
    const counters = index.explicitCounters.get(current.peer);
    let head = current.counter;
    if (counters !== undefined) {
      let low = 0;
      let high = counters.length;
      while (low < high) {
        const middle = (low + high) >>> 1;
        if (counters[middle]! <= current.counter) low = middle + 1;
        else high = middle;
      }
      if (low > 0) head = counters[low - 1]!;
    }
    if (
      ancestor.peer === current.peer &&
      head <= ancestor.counter &&
      ancestor.counter < current.counter
    ) {
      return true;
    }
    const parent = sequence.findByIdRaw({
      peer: current.peer,
      counter: head,
    })?.originLeft;
    if (parent === undefined) return false;
    if (parent.peer === ancestor.peer && parent.counter === ancestor.counter) return true;
    const element = sequence.findByIdRaw(parent);
    const parentIndex =
      element === undefined ? undefined : sequence.physicalIndexOf(element);
    if (parentIndex === undefined || parentIndex < ancestorIndex) return false;
    current = parent;
  }
}

function getFugueOriginIndex<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
): FugueOriginIndex {
  const cached = fugueOriginIndexes.get(sequence);
  if (cached?.structureVersion === sequence.structureVersion) return cached;

  // Consecutive IDs form the common single-child Fugue chain, so derive those
  // edges on lookup instead of allocating a map entry for every text scalar.
  // Any untracked physical edit changes structureVersion and rebuilds the
  // explicit branch index before it is queried again.
  const rebuilt: FugueOriginIndex = {
    structureVersion: sequence.structureVersion,
    explicitChildren: new Map(),
    explicitCounters: new Map(),
  };
  sequence.forEachPhysicalRaw((element) => {
    recordFugueOriginEntry(rebuilt, element.id, element.originLeft, element.originRight);
  });
  fugueOriginIndexes.set(sequence, rebuilt);
  return rebuilt;
}

function fugueDirectChildren<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  index: FugueOriginIndex,
  originLeft: CodecId | undefined,
): FugueOriginEntry[] {
  const children =
    index.explicitChildren.get(optionalSequenceIdKey(originLeft))?.slice() ?? [];
  if (originLeft === undefined) return children;

  const implicitId = { peer: originLeft.peer, counter: originLeft.counter + 1 };
  const implicit = sequence.findByIdRaw(implicitId);
  if (implicit !== undefined && sameOptionalId(implicit.originLeft, originLeft)) {
    children.push({
      id: implicitId,
      originLeft,
      originRight: implicit.originRight,
    });
  }
  return children;
}

function recordFugueInsertion<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  insertion: FugueInsertionResult,
  insertedIds: readonly CodecId[],
): void {
  const index = insertion.indexUpdate;
  if (index === undefined) return;
  let originLeft = insertion.originLeft;
  for (const id of insertedIds) {
    recordFugueOriginEntry(index, id, originLeft, insertion.originRight);
    originLeft = id;
  }
  index.structureVersion = sequence.structureVersion;
}

function recordFugueInsertionRun<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  insertion: FugueInsertionResult,
  startId: CodecId,
): void {
  const index = insertion.indexUpdate;
  if (index === undefined) return;
  recordFugueOriginEntry(index, startId, insertion.originLeft, insertion.originRight);
  index.structureVersion = sequence.structureVersion;
}

function recordFugueOriginEntry(
  index: FugueOriginIndex,
  id: CodecId,
  originLeft: CodecId | undefined,
  originRight: CodecId | undefined,
): void {
  if (
    originLeft !== undefined &&
    id.peer === originLeft.peer &&
    id.counter === originLeft.counter + 1
  ) {
    return;
  }
  const counters = index.explicitCounters.get(id.peer);
  if (counters === undefined) {
    index.explicitCounters.set(id.peer, [id.counter]);
  } else if (counters.at(-1)! < id.counter) {
    counters.push(id.counter);
  } else {
    let low = 0;
    let high = counters.length;
    while (low < high) {
      const middle = (low + high) >>> 1;
      if (counters[middle]! < id.counter) low = middle + 1;
      else high = middle;
    }
    if (counters[low] !== id.counter) counters.splice(low, 0, id.counter);
  }
  const key = optionalSequenceIdKey(originLeft);
  const children = index.explicitChildren.get(key);
  const entry = {
    id: { ...id },
    originLeft: originLeft === undefined ? undefined : { ...originLeft },
    originRight: originRight === undefined ? undefined : { ...originRight },
  };
  if (children === undefined) index.explicitChildren.set(key, [entry]);
  else children.push(entry);
}

function directRightParentIndex<T extends SequenceElement>(
  sequence: SequenceIndex<T>,
  originLeft: CodecId | undefined,
  originRight: CodecId | undefined,
): number | undefined {
  if (originRight === undefined) return undefined;
  const element = sequence.findByIdRaw(originRight);
  if (element === undefined) return undefined;
  const index = sequence.physicalIndexOf(element);
  return index !== undefined && sameOptionalId(element.originLeft, originLeft)
    ? index
    : undefined;
}

function compareOptionalPositions(
  left: number | undefined,
  right: number | undefined,
): number {
  if (left !== undefined && right !== undefined) return left - right;
  if (left !== undefined) return -1;
  if (right !== undefined) return 1;
  return 0;
}

function sequenceIdKey(id: CodecId): string {
  return `${id.peer}:${id.counter}`;
}

function optionalSequenceIdKey(id: CodecId | undefined): string {
  return id === undefined ? "root" : `id:${sequenceIdKey(id)}`;
}

function validateRange(position: number, length: number, total: number): void {
  if (
    !Number.isSafeInteger(position) ||
    !Number.isSafeInteger(length) ||
    position < 0 ||
    length < 0 ||
    position + length > total
  ) {
    throw new RangeError(
      `range ${position}..${position + length} is out of bounds for length ${total}`,
    );
  }
}

function validateIndex(index: number, length: number): void {
  if (!Number.isSafeInteger(index) || index < 0 || index >= length) {
    throw new RangeError(`index ${index} is out of range for length ${length}`);
  }
}

function compareTreeRecords(left: TreeNodeRecord, right: TreeNodeRecord): number {
  return (
    compareBytes(left.position, right.position) ||
    compareWriters(left.writer, right.writer) ||
    compareIds(left.id, right.id)
  );
}

function treeParentKey(parent: CodecId | undefined): string {
  return parent === undefined ? "root" : sequenceIdKey(parent);
}

function textElementsToDelta(
  elements: readonly TextElement[],
  attributesAt: (element: TextElement) => ReadonlyMap<string, RuntimeValue>,
): Delta<string>[] {
  const output: Delta<string>[] = [];
  let values: string[] = [];
  let attributes: ReadonlyMap<string, RuntimeValue> | undefined;
  const flush = (): void => {
    if (values.length === 0) return;
    const jsonAttributes = Object.fromEntries(
      [...(attributes ?? [])].map(([key, value]) => [
        key,
        runtimeValueToJson(value) as Value,
      ]),
    );
    output.push({
      insert: values.join(""),
      ...(Object.keys(jsonAttributes).length === 0 ? {} : { attributes: jsonAttributes }),
    });
    values = [];
  };
  for (const element of elements) {
    if (element.anchor !== undefined) continue;
    const nextAttributes = attributesAt(element);
    if (values.length > 0 && !textAttributesEqual(attributes, nextAttributes)) {
      flush();
    }
    attributes = nextAttributes;
    values.push(element.value);
  }
  flush();
  return output;
}

function textAttributesEqual(
  left: ReadonlyMap<string, RuntimeValue> | undefined,
  right: ReadonlyMap<string, RuntimeValue> | undefined,
): boolean {
  if (left === right) return true;
  if ((left?.size ?? 0) !== (right?.size ?? 0)) return false;
  for (const [key, value] of left ?? []) {
    if (right?.has(key) !== true || !deepRuntimeValuesEqual(right.get(key), value)) {
      return false;
    }
  }
  return true;
}

function deepRuntimeValuesEqual(left: unknown, right: unknown): boolean {
  if (Object.is(left, right)) return true;
  if (
    typeof left !== "object" ||
    left === null ||
    typeof right !== "object" ||
    right === null
  ) {
    return false;
  }
  if (left instanceof Uint8Array && right instanceof Uint8Array) {
    return bytesEqual(left, right);
  }
  if (Array.isArray(left) && Array.isArray(right)) {
    if (left.length !== right.length) return false;
    for (let i = 0; i < left.length; i += 1) {
      if (!deepRuntimeValuesEqual(left[i], right[i])) return false;
    }
    return true;
  }
  if (Array.isArray(left) || Array.isArray(right)) return false;
  if (left instanceof Uint8Array || right instanceof Uint8Array) return false;
  const leftKeys = Object.keys(left);
  const rightKeys = Object.keys(right);
  if (leftKeys.length !== rightKeys.length) return false;
  const l = left as Record<string, unknown>;
  const r = right as Record<string, unknown>;
  for (const key of leftKeys) {
    if (
      !Object.prototype.hasOwnProperty.call(r, key) ||
      !deepRuntimeValuesEqual(l[key], r[key])
    ) {
      return false;
    }
  }
  return true;
}

function assertValidSide(side: unknown): asserts side is Side {
  if (side !== -1 && side !== 0 && side !== 1) {
    throw new RangeError("Side must be -1 | 0 | 1");
  }
}

function toMarkBound(value: number | bigint, name: string): number {
  if (typeof value === "bigint") {
    const num = Number(value);
    if (!Number.isSafeInteger(num)) {
      throw new RangeError(`mark ${name} must be a safe integer`);
    }
    return num;
  }
  if (!Number.isSafeInteger(value)) {
    throw new RangeError(`mark ${name} must be a safe integer`);
  }
  return value;
}

function isTextPosType(value: string): value is TextPosType {
  return value === "unicode" || value === "utf16" || value === "utf8";
}

function utf8CodePointLength(value: string): number {
  if (value.length === 0) return 0;
  const codePoint = value.codePointAt(0) ?? 0;
  if (codePoint <= 0x7f) return 1;
  if (codePoint <= 0x7ff) return 2;
  if (codePoint <= 0xffff) return 3;
  return 4;
}

function countLineBreaks(value: string): number {
  if (value.length === 1) return value === "\n" ? 1 : 0;
  let count = 0;
  let offset = value.indexOf("\n");
  while (offset !== -1) {
    count += 1;
    offset = value.indexOf("\n", offset + 1);
  }
  return count;
}
