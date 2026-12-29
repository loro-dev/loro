import type { DecodedOperationContent } from "../codec/change-block-codec";
import { PostcardReader, PostcardWriter } from "../codec/postcard";
import type { CounterStateSnapshot } from "../codec/state-snapshot";
import { ContainerType } from "../codec/types";
import type { CounterDiff } from "./types";

const view = new DataView(new ArrayBuffer(8));
const SIGN = 1n << 63n;
const IMPLICIT = 1n << 52n;
const INF = 0x7ff0_0000_0000_0000n;
const MAX_BITS = 2098 + 95;

function toBits(value: number): bigint {
  view.setFloat64(0, value);
  return view.getBigUint64(0);
}

function fromBits(bits: bigint): number {
  view.setBigUint64(0, bits);
  return view.getFloat64(0);
}

function unitsOf(x: number): bigint {
  const bits = toBits(x);
  const exp = (bits >> 52n) & 0x7ffn;
  const fraction = bits & (IMPLICIT - 1n);
  const units = exp === 0n ? fraction : (fraction | IMPLICIT) << (exp - 1n);
  return x < 0 ? -units : units;
}

/** Immutable so event snapshots and rollback can keep the previous sum.
 * A finite double is an integer multiple of 2^-1074. Only reads round.
 * See crates/loro-internal/src/counter_sum.rs for the other implementation.
 */
export class CounterSum implements CounterStateSnapshot {
  readonly kind = ContainerType.Counter;

  constructor(
    readonly units = 0n,
    private readonly positiveInf = 0n,
    private readonly negativeInf = 0n,
    private readonly nan = 0n,
  ) {}

  static fromState(state: CounterStateSnapshot): CounterSum {
    return state instanceof CounterSum
      ? state
      : new CounterSum().add(fromBits(state.bits));
  }

  add(x: number, direction: 1 | -1 = 1): CounterSum {
    if (Number.isFinite(x)) {
      return new CounterSum(
        this.units + unitsOf(direction * x),
        this.positiveInf,
        this.negativeInf,
        this.nan,
      );
    }
    const step = BigInt(direction);
    return new CounterSum(
      this.units,
      this.positiveInf + (x === Infinity ? step : 0n),
      this.negativeInf + (x === -Infinity ? step : 0n),
      this.nan + (Number.isNaN(x) ? step : 0n),
    );
  }

  merge(other: CounterSum, direction: 1 | -1 = 1): CounterSum {
    const sign = BigInt(direction);
    return new CounterSum(
      this.units + sign * other.units,
      this.positiveInf + sign * other.positiveInf,
      this.negativeInf + sign * other.negativeInf,
      this.nan + sign * other.nan,
    );
  }

  get bits(): bigint {
    const positive = this.positiveInf > 0n || this.negativeInf < 0n;
    const negative = this.negativeInf > 0n || this.positiveInf < 0n;
    if (this.nan !== 0n || (positive && negative)) return toBits(NaN);
    if (positive) return INF;
    if (negative) return SIGN | INF;
    const magnitude = this.units < 0n ? -this.units : this.units;
    const sign = this.units < 0n ? SIGN : 0n;
    const shift = BigInt(Math.max(0, magnitude.toString(2).length - 53));
    if (shift > 2045n) return sign | INF;
    let high = magnitude >> shift;
    if (shift > 0n) {
      const twiceLow = (magnitude - (high << shift)) << 1n;
      const ulp = 1n << shift;
      // Round to nearest, ties to even. Carry can also increase the exponent.
      if (twiceLow > ulp || (twiceLow === ulp && (high & 1n) !== 0n)) high++;
    }
    return sign | ((shift << 52n) + high);
  }

  get value(): number {
    return fromBits(this.bits);
  }

  get isZero(): boolean {
    return (
      this.units === 0n &&
      this.positiveInf === 0n &&
      this.negativeInf === 0n &&
      this.nan === 0n
    );
  }

  /** Write one or more ordinary operations for a copy of a finite sum. */
  increments(): number[] {
    if (this.positiveInf !== 0n || this.negativeInf !== 0n || this.nan !== 0n)
      return [this.value];
    // Match Rust's expansion bound for a single synthetic edit.
    if ((this.units < 0n ? -this.units : this.units) >= 1n << 2114n) {
      throw new RangeError("counter delta too large to copy");
    }
    const out = [];
    let left = this.units;
    do {
      const x = Math.max(
        -Number.MAX_VALUE,
        Math.min(Number.MAX_VALUE, new CounterSum(left).value),
      );
      out.push(x);
      left -= unitsOf(x);
    } while (left !== 0n);
    return out;
  }

  encodeTail(): Uint8Array | undefined {
    const value = this.value;
    if (Number.isFinite(value) && unitsOf(value) === this.units) return undefined;
    const writer = new PostcardWriter();
    for (const count of [this.positiveInf, this.negativeInf, this.nan]) {
      // Postcard i128 uses zigzag encoding. Snapshot counts are nonnegative.
      if (count < 0n || count >= 1n << 95n)
        throw new Error("invalid counter multiplicity");
      let n = count << 1n;
      while (n >= 128n) {
        writer.writeU8(Number(n & 127n) | 128);
        n >>= 7n;
      }
      writer.writeU8(Number(n));
    }
    const shift =
      this.units === 0n ? 0 : (this.units & -this.units).toString(2).length - 1;
    writer.writeUsize(shift);
    let n = this.units >> BigInt(shift);
    const bytes = [];
    while (n < -128n || n > 127n) {
      bytes.push(Number(n & 255n));
      n >>= 8n;
    }
    bytes.push(Number(n & 255n));
    writer.writeBytes(Uint8Array.from(bytes));
    return writer.toUint8Array();
  }

  static decodeTail(bits: bigint, tail: Uint8Array): CounterSum {
    const reader = new PostcardReader(tail);
    const readCount = (): bigint => {
      let count = 0n;
      for (let i = 0n; i < 96n; i += 7n) {
        const byte = reader.readU8();
        count |= BigInt(byte & 127) << i;
        if (byte < 128) {
          if (count & 1n || count >= 1n << 96n) break;
          return count >> 1n;
        }
      }
      throw new Error("invalid counter multiplicity");
    };
    const positive = readCount();
    const negative = readCount();
    const nan = readCount();
    const shift = reader.readUsize();
    const bytes = reader.readBytes();
    reader.assertEnd();
    if (
      shift >= MAX_BITS ||
      bytes.length === 0 ||
      bytes.length > Math.ceil(MAX_BITS / 8)
    ) {
      throw new Error("invalid counter sum size");
    }
    let units = bytes[bytes.length - 1]! >= 128 ? -1n : 0n;
    for (let i = bytes.length - 1; i >= 0; i--) units = (units << 8n) | BigInt(bytes[i]!);
    units <<= BigInt(shift);
    const sum = new CounterSum(units, positive, negative, nan);
    if ((units < 0n ? -units : units) >= 1n << BigInt(MAX_BITS) || sum.bits !== bits) {
      throw new Error("inconsistent counter sum");
    }
    return sum;
  }
}

export function counterDelta(
  content: Extract<DecodedOperationContent, { type: "future" }>,
): number | undefined {
  if (content.value.type === "double") return content.value.value;
  if (content.value.type === "i64") return Number(content.value.value);
  if (content.value.type === "delta-int") return content.value.value;
  return undefined;
}

// Keep the public event shape. A diff passed directly back into applyDiff
// can still carry more precision than fits in its numeric projection.
const exactDiffs = new WeakMap<CounterDiff, CounterSum>();

export function counterDiff(sum: CounterSum): CounterDiff {
  const diff = { type: "counter", increment: sum.value } as const;
  if (!Number.isFinite(diff.increment) || unitsOf(diff.increment) !== sum.units) {
    exactDiffs.set(diff, sum);
  }
  return diff;
}

export function counterDiffSum(diff: CounterDiff): CounterSum {
  const sum = exactDiffs.get(diff);
  return sum !== undefined && sum.value === diff.increment
    ? sum
    : new CounterSum().add(diff.increment);
}
