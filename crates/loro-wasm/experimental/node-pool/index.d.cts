import type {
  LoroDoc,
  LoroMap,
  LoroList,
  LoroText,
} from "../../nodejs/index.js";

export interface NodeDocPoolOptions {
  /** Soft limit on resident documents. Defaults to 128. */
  capacity?: number;
  /** Evict idle documents before imports of this size. At capacity, cache
   * exported snapshots this large for later eviction. Defaults to 8 MiB. */
  largeImportBytes?: number;
  /** Local directory for a private, immediately unlinked temporary file. */
  dir?: string;
}

/** Local updates and commits use the same synchronous API as a LoroDoc.
 * Named root handles survive eviction. No detached editing or custom
 * configuration is available through this interface.
 */
export interface PooledDoc
  extends Pick<
    LoroDoc,
    | "peerId"
    | "peerIdStr"
    | "setPeerId"
    | "getPendingTxnLength"
    | "commit"
    | "subscribeLocalUpdates"
    | "import"
    | "importBatch"
    | "importUpdateBatch"
    | "export"
    | "exportPendingUpdates"
    | "getCursorPos"
    | "frontiers"
    | "oplogFrontiers"
    | "version"
    | "oplogVersion"
    | "opCount"
    | "changeCount"
    | "toJSON"
    | "memoryStats"
    | "compactChangeStore"
    | "reclaimMemory"
    | "free"
  > {
  getText(
    name: string,
  ): Pick<
    LoroText,
    | "insert"
    | "insertUtf8"
    | "delete"
    | "deleteUtf8"
    | "push"
    | "length"
    | "toString"
    | "toDelta"
    | "slice"
    | "sliceDelta"
    | "sliceDeltaUtf8"
    | "iter"
    | "charAt"
    | "getCursor"
    | "convertPos"
    | "getEditorOf"
    | "toJSON"
    | "free"
  >;
  getMap(
    name: string,
  ): Pick<LoroMap, "get" | "set" | "delete" | "toJSON" | "free">;
  getList(
    name: string,
  ): Pick<
    LoroList,
    "insert" | "delete" | "length" | "toArray" | "toJSON" | "free"
  >;
  /** Return false if already cold, pinned, busy, or awaiting a commit or update.
   * A nested container obtained through a map or list also pins this document. */
  park(): boolean;
  /** Borrow the native document until free() or pool.close(). Permanently
   * prevents eviction of this document. Do not free the borrowed object. */
  unwrap(): LoroDoc;
}

export interface NodeDocPool {
  /** A scoped constructor. It does not change the default LoroDoc. */
  readonly LoroDoc: new () => PooledDoc;
  readonly active: number;
  readonly stats: {
    readonly opens: number;
    readonly evictions: number;
    readonly reopens: number;
    readonly high: number;
    readonly storage: {
      readonly fileBytes: number;
      readonly writtenBytes: number;
      readonly readBytes: number;
      readonly writes: number;
      readonly reads: number;
    };
  };
  /** Retry eviction after pinned or busy documents become eligible. */
  trim(): void;
  /** Free all documents and discard the temporary backing file. */
  close(): void;
}

/** Node on POSIX. Use in a worker, storage reads and writes are synchronous. */
export function createNodeDocPool(options?: NodeDocPoolOptions): NodeDocPool;
