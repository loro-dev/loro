// See crates/loro-internal/src/encoding/counter_snapshot.rs. Keep the
// original eight bytes in each wrapper for older readers. The op store's
// optional "cs" entry covers both the shallow root and the live overlay.
import { bytesEqual, bytesToHex, hexToBytes } from "../codec/bytes";
import type { DecodedChange } from "../codec/change-block-codec";
import { decodeContainerId, encodeContainerId } from "../codec/container-id";
import { PostcardReader, PostcardWriter } from "../codec/postcard";
import type { SstableEntry } from "../codec/sstable";
import type { ContainerStateSnapshot, StateSnapshotStore } from "../codec/state-snapshot";
import { ContainerType, type ContainerId } from "../codec/types";
import { CounterSum, counterDelta } from "./counter";
import type { VersionVector } from "./version-vector";

export const COUNTER_SUMS_KEY = Uint8Array.of(0x63, 0x73);
const FRONTIERS_KEY = Uint8Array.of(0x66, 0x72);
const START_FRONTIERS_KEY = Uint8Array.of(0x73, 0x66);

function metadata(entries: readonly SstableEntry[], key: Uint8Array): Uint8Array {
  return entries.find((e) => bytesEqual(e.key, key))?.value ?? new Uint8Array();
}

function keyOf(id: ContainerId): string {
  return bytesToHex(encodeContainerId(id));
}

/** An index of counter states only. Lazy import collects this during the
 * existing validation pass, without decoding other containers again. */
export class SnapshotCounters {
  readonly sums = new Map<string, CounterSum>();
  readonly correctedValues: ContainerId[] = [];

  constructor(store?: StateSnapshotStore) {
    if (store?.kind !== "sstable") return;
    for (const { id, wrapper } of store.containers) this.set(id, wrapper.state);
  }

  set(id: ContainerId, state?: ContainerStateSnapshot): void {
    if (id.containerType !== ContainerType.Counter) return;
    if (state?.kind === ContainerType.Counter) {
      this.sums.set(keyOf(id), CounterSum.fromState(state));
    } else if (state === undefined) {
      this.sums.delete(keyOf(id));
    }
  }

  get(id: ContainerId): CounterSum | undefined {
    return id.containerType === ContainerType.Counter
      ? this.sums.get(keyOf(id))
      : undefined;
  }

  /** The root store is reused on each replay, so preserve its original sum. */
  restore(store: StateSnapshotStore): StateSnapshotStore {
    if (store.kind !== "sstable" || this.sums.size === 0) return store;
    return {
      ...store,
      containers: store.containers.map((entry) => {
        const state = this.get(entry.id);
        if (state === undefined) return entry;
        return { ...entry, wrapper: { ...entry.wrapper, state } };
      }),
    };
  }

  write(entries: SstableEntry[], root?: SnapshotCounters): void {
    if (this.sums.size === 0 && !root?.sums.size) return;
    const writer = new PostcardWriter();
    writer.writeU8(1);
    writer.writeBytes(metadata(entries, START_FRONTIERS_KEY));
    writer.writeBytes(metadata(entries, FRONTIERS_KEY));
    for (const index of [root, this]) {
      if (index === undefined) continue;
      for (const [key, sum] of index.sums) {
        const tail = sum.encodeTail();
        if (tail === undefined) continue;
        writer.writeBool(index === root);
        writer.writeBytes(hexToBytes(key));
        writer.writeBytes(tail);
      }
    }
    entries.push({ key: COUNTER_SUMS_KEY, value: writer.toUint8Array() });
  }

  read(
    entries: readonly SstableEntry[],
    root: SnapshotCounters,
    rootVersion: VersionVector | undefined,
    changes: () => Iterable<DecodedChange>,
  ): void {
    const entry = entries.find((e) => bytesEqual(e.key, COUNTER_SUMS_KEY));
    if (entry !== undefined) {
      const reader = new PostcardReader(entry.value);
      if (reader.readU8() !== 1) throw new Error("invalid counter snapshot format");
      const start = reader.readBytes();
      const end = reader.readBytes();
      // Old writers may pass metadata through while advancing the log.
      if (bytesEqual(start, metadata(entries, START_FRONTIERS_KEY))) {
        const current = bytesEqual(end, metadata(entries, FRONTIERS_KEY));
        const seen = new Set<string>();
        while (reader.input.remaining > 0) {
          const isRoot = reader.readBool();
          const key = bytesToHex(reader.readBytes());
          const tail = reader.readBytes();
          if (!isRoot && !current) continue;
          const index = isRoot ? root : this;
          const state = index.sums.get(key);
          const identity = (isRoot ? "r" : "s") + key;
          if (state === undefined || seen.has(identity) || tail.length > 336) {
            throw new Error("invalid counter snapshot entry");
          }
          seen.add(identity);
          index.sums.set(key, CounterSum.decodeTail(state.bits, tail));
        }
        if (current) return;
      }
    }

    if (this.sums.size === 0) return;
    // A legacy full snapshot has all the increments. An old shallow
    // checkpoint has only its rounded value and the retained suffix.
    const original = new Map(this.sums);
    for (const key of this.sums.keys())
      this.sums.set(key, root.sums.get(key) ?? new CounterSum());
    for (const change of changes()) {
      const start = rootVersion?.get(change.id.peer) ?? 0;
      for (const { container, counter, content } of change.operations) {
        if (
          counter < start ||
          container.containerType !== ContainerType.Counter ||
          content.type !== "future"
        )
          continue;
        const key = keyOf(container);
        const delta = counterDelta(content);
        const sum = this.sums.get(key);
        if (sum !== undefined && delta !== undefined) this.sums.set(key, sum.add(delta));
      }
    }
    // Replaying old increments can change even the visible eight bytes.
    // A lazy export otherwise forwards those stale bytes with fresh metadata.
    for (const [key, sum] of this.sums) {
      if (sum.bits !== original.get(key)!.bits) {
        this.correctedValues.push(decodeContainerId(hexToBytes(key)));
      }
    }
  }
}
