import type { Container, ContainerType, Delta } from "../../src/index";
import type { RustReference } from "./rust-reference";
import { xorshift32 } from "./test-utils";

export type EngineName = "rust" | "js";
export const ENGINES: readonly EngineName[] = ["rust", "js"];
export type EnginePair<T> = Record<EngineName, T>;

const CONTAINER_CTORS: Record<ContainerType, keyof RustReference> = {
  Map: "LoroMap",
  List: "LoroList",
  Text: "LoroText",
  Counter: "LoroCounter",
  Tree: "LoroTree",
  MovableList: "LoroMovableList",
};

export function compareStrings(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function seedRange(start: number, count: number): number[] {
  return Array.from({ length: count }, (_, index) => start + index);
}

export function isContainer(value: unknown): value is Container {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { kind?: unknown }).kind === "function" &&
    typeof (value as { id?: unknown }).id === "string"
  );
}

export function containerTypeOf(id: string): ContainerType {
  return id.slice(id.lastIndexOf(":") + 1) as ContainerType;
}

export function createDetachedContainer(
  runtime: RustReference,
  type: ContainerType,
): Container {
  const Ctor = runtime[CONTAINER_CTORS[type]] as new () => Container;
  return new Ctor();
}

/** Normalizes containers, byte arrays, Maps, and object keys for structural comparison. */
export function plain(value: unknown): unknown {
  if (isContainer(value)) return `container:${value.id}`;
  if (value instanceof Uint8Array) return { bytes: [...value] };
  if (Array.isArray(value)) return value.map(plain);
  if (value instanceof Map) {
    return Object.fromEntries(
      [...value]
        .map(([key, item]) => [String(key), plain(item)] as const)
        .sort(([left], [right]) => compareStrings(left, right)),
    );
  }
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(
      Object.entries(value)
        .filter(([, item]) => item !== undefined)
        .sort(([left], [right]) => compareStrings(left, right))
        .map(([key, item]) => [key, plain(item)]),
    );
  }
  return value;
}

/** Validates that a list/text delta's retains and deletes stay within `length`. */
export function deltaLengthError(
  length: number,
  delta: readonly Delta<unknown>[],
): string | undefined {
  let index = 0;
  for (const item of delta) {
    if ("retain" in item) {
      if (index + item.retain > length) return `retain ${item.retain} beyond ${length}`;
      index += item.retain;
    } else if ("delete" in item) {
      if (index + item.delete > length) return `delete ${item.delete} beyond ${length}`;
      index += item.delete;
    }
  }
  return undefined;
}

/** Runs `action` on both engines and calls `onMismatch` when only one throws. */
export function runOnPair<T, R>(
  pair: EnginePair<T>,
  action: (item: T, engine: EngineName) => R,
  onMismatch: (failed: EngineName, succeeded: EngineName, error: unknown) => never,
): EnginePair<R> | undefined {
  const results: Partial<EnginePair<R>> = {};
  const errors: Partial<EnginePair<unknown>> = {};
  const failed: EnginePair<boolean> = { rust: false, js: false };
  for (const engine of ENGINES) {
    try {
      results[engine] = action(pair[engine], engine);
    } catch (error) {
      failed[engine] = true;
      errors[engine] = error;
    }
  }
  if (failed.rust !== failed.js) {
    const failedEngine: EngineName = failed.rust ? "rust" : "js";
    const succeededEngine: EngineName = failedEngine === "rust" ? "js" : "rust";
    onMismatch(failedEngine, succeededEngine, errors[failedEngine]);
  }
  return failed.rust ? undefined : (results as EnginePair<R>);
}

export class XorShiftRandom {
  readonly #next: () => number;

  constructor(initialState: number, warmup = 0) {
    this.#next = xorshift32(initialState >>> 0 || 1);
    for (let index = 0; index < warmup; index += 1) this.#next();
  }

  next(): number {
    return this.#next();
  }

  below(limit: number): number {
    return limit <= 0 ? 0 : this.#next() % limit;
  }

  chance(numerator: number, denominator: number): boolean {
    return this.below(denominator) < numerator;
  }

  pick<T>(values: readonly T[]): T {
    return values[this.below(values.length)]!;
  }
}
