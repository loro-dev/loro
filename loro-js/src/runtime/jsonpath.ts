import {
  isContainer,
  LoroCounter,
  LoroList,
  LoroMap,
  LoroText,
  LoroTree,
  type LoroContainer,
} from "./containers";
import type { LoroEvent } from "./types";

/** Private marker distinguishing `LoroDoc.JSONPath()` root adapter from user objects. */
export const LORO_JSONPATH_DOC_ROOT = Symbol("loro-doc-root");

/** Adapter passed by `LoroDoc.JSONPath()` so `$` yields plain JSON while `$.foo` yields handlers. */
export interface JsonPathDocRoot {
  readonly [LORO_JSONPATH_DOC_ROOT]: true;
  getRoots(): readonly LoroContainer[];
  getRootByKey(key: string): LoroContainer | undefined;
  toJSON(): Record<string, unknown>;
}

function isDocRoot(value: unknown): value is JsonPathDocRoot {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as Record<symbol, unknown>)[LORO_JSONPATH_DOC_ROOT] === true
  );
}

// ---------------------------------------------------------------------------
// AST (matches crates/loro-internal/src/jsonpath/ast.rs)

interface Query {
  readonly segments: Segment;
}

type Segment =
  | { readonly kind: "root" }
  | {
      readonly kind: "child";
      readonly left: Segment;
      readonly selectors: readonly Selector[];
    }
  | {
      readonly kind: "recursive";
      readonly left: Segment;
      readonly selectors: readonly Selector[];
    };

type Selector =
  | { readonly kind: "name"; readonly name: string }
  | { readonly kind: "index"; readonly index: bigint }
  | {
      readonly kind: "slice";
      readonly start: bigint | undefined;
      readonly stop: bigint | undefined;
      readonly step: bigint | undefined;
    }
  | { readonly kind: "wild" }
  | { readonly kind: "filter"; readonly expression: FilterExpression };

type LogicalOperator = "and" | "or";
type ComparisonOperator = "==" | "!=" | ">=" | ">" | "<=" | "<" | "contains" | "in";

type FilterExpression =
  | { readonly kind: "bool"; readonly value: boolean }
  | { readonly kind: "null" }
  | { readonly kind: "string"; readonly value: string }
  | { readonly kind: "int"; readonly value: bigint }
  | { readonly kind: "float"; readonly value: number }
  | { readonly kind: "array"; readonly values: readonly FilterExpression[] }
  | { readonly kind: "not"; readonly expression: FilterExpression }
  | {
      readonly kind: "logical";
      readonly left: FilterExpression;
      readonly operator: LogicalOperator;
      readonly right: FilterExpression;
    }
  | {
      readonly kind: "comparison";
      readonly left: FilterExpression;
      readonly operator: ComparisonOperator;
      readonly right: FilterExpression;
    }
  | { readonly kind: "relative-query"; readonly query: Query }
  | { readonly kind: "root-query"; readonly query: Query }
  | {
      readonly kind: "function";
      readonly name: string;
      readonly args: readonly FilterExpression[];
    };

function isSegmentSingular(segment: Segment): boolean {
  if (segment.kind === "root") return true;
  if (segment.kind === "recursive") return false;
  if (segment.selectors.length !== 1) return false;
  const sel = segment.selectors[0]!;
  return (sel.kind === "name" || sel.kind === "index") && isSegmentSingular(segment.left);
}

function isQuerySingular(query: Query): boolean {
  return isSegmentSingular(query.segments);
}

function isLiteral(expr: FilterExpression): boolean {
  return (
    expr.kind === "bool" ||
    expr.kind === "null" ||
    expr.kind === "string" ||
    expr.kind === "int" ||
    expr.kind === "float" ||
    expr.kind === "array"
  );
}

// ---------------------------------------------------------------------------
// Parser (matches crates/loro-internal/src/jsonpath/parser.rs)

type ExpressionType = "Logical" | "Nodes" | "Value";

interface FunctionSignature {
  readonly paramTypes: readonly ExpressionType[];
  readonly returnType: ExpressionType;
}

const STANDARD_FUNCTIONS: ReadonlyMap<string, FunctionSignature> = new Map([
  ["count", { paramTypes: ["Nodes"], returnType: "Value" }],
  ["length", { paramTypes: ["Value"], returnType: "Value" }],
  ["match", { paramTypes: ["Value", "Value"], returnType: "Logical" }],
  ["search", { paramTypes: ["Value", "Value"], returnType: "Logical" }],
  ["value", { paramTypes: ["Nodes"], returnType: "Value" }],
]);

const IJSON_MIN = -(2n ** 53n) + 1n;
const IJSON_MAX = 2n ** 53n - 1n;
const I64_MIN = -(1n << 63n);
const I64_MAX = (1n << 63n) - 1n;
const MAX_PARSE_DEPTH = 256;

const PARSED_CACHE_CAPACITY = 64;
const parsedQueryCache: [string, Query][] = [];

function parseCached(path: string): Query {
  const hitIndex = parsedQueryCache.findIndex(([k]) => k === path);
  if (hitIndex !== -1) {
    const entry = parsedQueryCache.splice(hitIndex, 1)[0]!;
    parsedQueryCache.push(entry);
    return entry[1];
  }
  const query = parseJsonPath(path);
  if (path.length <= 1024) {
    if (parsedQueryCache.length >= PARSED_CACHE_CAPACITY) {
      parsedQueryCache.shift();
    }
    parsedQueryCache.push([path, query]);
  }
  return query;
}

function invalidJsonPath(message: string): SyntaxError {
  return new SyntaxError(`Invalid JSONPath: ${message}`);
}

function evaluationError(message: string): Error {
  return new Error(`JSONPath evaluation error: ${message}`);
}

function isBlank(code: number): boolean {
  return code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d;
}

function isDigit(code: number): boolean {
  return code >= 0x30 && code <= 0x39;
}

function isLower(code: number): boolean {
  return code >= 0x61 && code <= 0x7a;
}

function isNameFirst(cp: number): boolean {
  return (
    (cp >= 0x41 && cp <= 0x5a) || (cp >= 0x61 && cp <= 0x7a) || cp === 0x5f || cp >= 0x80
  );
}

function isIdentCont(code: number): boolean {
  return (
    (code >= 0x41 && code <= 0x5a) ||
    (code >= 0x61 && code <= 0x7a) ||
    (code >= 0x30 && code <= 0x39) ||
    code === 0x5f
  );
}

function isHexDigit(code: number): boolean {
  return (
    (code >= 0x30 && code <= 0x39) ||
    (code >= 0x41 && code <= 0x46) ||
    (code >= 0x61 && code <= 0x66)
  );
}

function returnTypeOf(name: string): ExpressionType | undefined {
  return STANDARD_FUNCTIONS.get(name)?.returnType;
}

function isValueType(expr: FilterExpression): boolean {
  if (isLiteral(expr)) return true;
  if (expr.kind === "relative-query" || expr.kind === "root-query") {
    return isQuerySingular(expr.query);
  }
  if (expr.kind === "function") return returnTypeOf(expr.name) === "Value";
  return false;
}

function isNodesType(expr: FilterExpression): boolean {
  if (expr.kind === "relative-query" || expr.kind === "root-query") return true;
  if (expr.kind === "function") return returnTypeOf(expr.name) === "Nodes";
  return false;
}

function isLogicalType(expr: FilterExpression): boolean {
  switch (expr.kind) {
    case "relative-query":
    case "root-query":
    case "logical":
    case "comparison":
    case "not":
      return true;
    case "function": {
      const ret = returnTypeOf(expr.name);
      return ret === "Logical" || ret === "Nodes";
    }
    default:
      return false;
  }
}

function assertComparable(expr: FilterExpression): void {
  if (
    (expr.kind === "relative-query" || expr.kind === "root-query") &&
    !isQuerySingular(expr.query)
  ) {
    throw invalidJsonPath("non-singular query is not comparable");
  }
  if (expr.kind === "function" && returnTypeOf(expr.name) !== "Value") {
    throw invalidJsonPath(`result of ${expr.name}() is not comparable`);
  }
}

function assertCompared(expr: FilterExpression): void {
  if (expr.kind === "function" && returnTypeOf(expr.name) === "Value") {
    throw invalidJsonPath(`result of ${expr.name}() must be compared`);
  }
}

function assertWellTyped(
  funcName: string,
  args: readonly { readonly expr: FilterExpression; readonly logicalOnly: boolean }[],
): FilterExpression[] {
  const sig = STANDARD_FUNCTIONS.get(funcName);
  if (sig === undefined) {
    throw invalidJsonPath(`unknown function \`${funcName}\``);
  }
  const expected = sig.paramTypes.length;
  if (args.length !== expected) {
    const s = expected > 1 ? "s" : "";
    throw invalidJsonPath(
      `${funcName}() takes ${expected} argument${s} but ${args.length} were given`,
    );
  }
  for (let i = 0; i < expected; i += 1) {
    const typ = sig.paramTypes[i]!;
    const { expr, logicalOnly } = args[i]!;
    const ok =
      typ === "Value"
        ? !logicalOnly && isValueType(expr)
        : typ === "Logical"
          ? isLogicalType(expr)
          : !logicalOnly && isNodesType(expr);
    if (!ok) {
      throw invalidJsonPath(
        `argument ${i + 1} of ${funcName}() must be of a '${typ}' type`,
      );
    }
  }
  return args.map((a) => a.expr);
}

type AtomKind = "literal" | "query-strict" | "query-non-strict" | "function";

class ParserCursor {
  readonly #src: string;
  #pos = 0;
  #depth = 0;

  constructor(src: string) {
    this.#src = src;
  }

  parse(): Query {
    if (this.#peek() !== 0x24 /* $ */) {
      throw this.#syntaxErr("JSONPath query must start with `$`");
    }
    this.#pos += 1;
    const { segment } = this.#parseSegments();
    if (this.#pos < this.#src.length) {
      throw this.#syntaxErr("unexpected trailing input");
    }
    return { segments: segment };
  }

  #withDepth<T>(fn: () => T): T {
    if (this.#depth >= MAX_PARSE_DEPTH) {
      throw invalidJsonPath("JSONPath nesting depth exceeds maximum");
    }
    this.#depth += 1;
    try {
      return fn();
    } finally {
      this.#depth -= 1;
    }
  }

  #peek(): number | undefined {
    return this.#pos < this.#src.length ? this.#src.charCodeAt(this.#pos) : undefined;
  }

  #skipWs(): void {
    while (this.#pos < this.#src.length && isBlank(this.#src.charCodeAt(this.#pos))) {
      this.#pos += 1;
    }
  }

  #eatDigits(): number {
    const start = this.#pos;
    while (this.#pos < this.#src.length && isDigit(this.#src.charCodeAt(this.#pos))) {
      this.#pos += 1;
    }
    return this.#pos - start;
  }

  #syntaxErr(msg: string): SyntaxError {
    return invalidJsonPath(`${msg} at byte ${this.#pos}`);
  }

  #parseDelimited<T>(
    close: number,
    allowEmpty: boolean,
    item: () => T,
  ): { readonly items: T[]; readonly hadWs: boolean } {
    this.#pos += 1;
    const beforeFirst = this.#pos;
    this.#skipWs();
    let hadWs = this.#pos !== beforeFirst;
    const items: T[] = [];
    if (allowEmpty && this.#peek() === close) {
      this.#pos += 1;
      return { items, hadWs };
    }
    for (;;) {
      items.push(item());
      const before = this.#pos;
      this.#skipWs();
      hadWs = hadWs || this.#pos !== before;
      const next = this.#peek();
      if (next === 0x2c /* , */) {
        this.#pos += 1;
        this.#skipWs();
      } else if (next === close) {
        this.#pos += 1;
        return { items, hadWs };
      } else {
        throw this.#syntaxErr("unexpected token in delimited list");
      }
    }
  }

  #parseSegments(): { readonly segment: Segment; readonly strict: boolean } {
    let acc: Segment = { kind: "root" };
    let strict = true;
    for (;;) {
      const saved = this.#pos;
      this.#skipWs();
      const ch = this.#peek();
      let recursive = false;
      let selectors: Selector[];
      if (ch === 0x5b /* [ */) {
        const { items, hadWs } = this.#parseDelimited(0x5d /* ] */, false, () =>
          this.#parseSelector(),
        );
        selectors = items;
        strict =
          strict &&
          !hadWs &&
          items.length === 1 &&
          (items[0]!.kind === "name" || items[0]!.kind === "index");
      } else if (ch === 0x2e /* . */ && this.#src.charCodeAt(this.#pos + 1) === 0x2e) {
        this.#pos += 2;
        recursive = true;
        strict = false;
        selectors =
          this.#peek() === 0x5b /* [ */
            ? this.#parseDelimited(0x5d /* ] */, false, () => this.#parseSelector()).items
            : this.#parseDotChild();
      } else if (ch === 0x2e /* . */) {
        this.#pos += 1;
        selectors = this.#parseDotChild();
        strict = strict && selectors.length === 1 && selectors[0]!.kind === "name";
      } else {
        this.#pos = saved;
        return { segment: acc, strict };
      }
      acc = recursive
        ? { kind: "recursive", left: acc, selectors }
        : { kind: "child", left: acc, selectors };
    }
  }

  #parseDotChild(): Selector[] {
    if (this.#peek() === 0x2a /* * */) {
      this.#pos += 1;
      return [{ kind: "wild" }];
    }
    return [{ kind: "name", name: this.#parseMemberName() }];
  }

  #parseSelector(): Selector {
    const ch = this.#peek();
    if (ch === 0x22 /* " */ || ch === 0x27 /* ' */) {
      return { kind: "name", name: this.#parseString() };
    }
    if (ch === 0x2a /* * */) {
      this.#pos += 1;
      return { kind: "wild" };
    }
    if (ch === 0x3f /* ? */) {
      return this.#withDepth(() => {
        this.#pos += 1;
        this.#skipWs();
        return { kind: "filter", expression: this.#parseLogicalOrExpr() };
      });
    }
    if (ch === 0x3a /* : */) {
      this.#pos += 1;
      return this.#parseSliceAfterColon(undefined);
    }
    if (ch === 0x2d /* - */ || (ch !== undefined && isDigit(ch))) {
      const first = this.#parseIJsonInt();
      const saved = this.#pos;
      this.#skipWs();
      if (this.#peek() === 0x3a /* : */) {
        this.#pos += 1;
        return this.#parseSliceAfterColon(first);
      }
      this.#pos = saved;
      return { kind: "index", index: first };
    }
    throw this.#syntaxErr("expected selector");
  }

  #parseSliceAfterColon(start: bigint | undefined): Selector {
    this.#skipWs();
    let stop: bigint | undefined;
    const stopCh = this.#peek();
    if (stopCh === 0x2d /* - */ || (stopCh !== undefined && isDigit(stopCh))) {
      stop = this.#parseIJsonInt();
      this.#skipWs();
    }
    let step: bigint | undefined;
    if (this.#peek() === 0x3a /* : */) {
      this.#pos += 1;
      this.#skipWs();
      const stepCh = this.#peek();
      if (stepCh === 0x2d /* - */ || (stepCh !== undefined && isDigit(stepCh))) {
        step = this.#parseIJsonInt();
      }
    }
    return { kind: "slice", start, stop, step };
  }

  #parseMemberName(): string {
    const start = this.#pos;
    const first = this.#src.codePointAt(this.#pos);
    if (first === undefined || !isNameFirst(first)) {
      throw this.#syntaxErr("expected member name");
    }
    this.#pos += first > 0xffff ? 2 : 1;
    while (this.#pos < this.#src.length) {
      const cp = this.#src.codePointAt(this.#pos)!;
      if (isNameFirst(cp) || isDigit(cp)) {
        this.#pos += cp > 0xffff ? 2 : 1;
      } else {
        break;
      }
    }
    return this.#src.slice(start, this.#pos);
  }

  #eatInt(allowNegZero: boolean): void {
    const neg = this.#peek() === 0x2d /* - */;
    if (neg) this.#pos += 1;
    const ch = this.#peek();
    if (ch === 0x30 /* 0 */ && (!neg || allowNegZero)) {
      this.#pos += 1;
      const after = this.#peek();
      if (after !== undefined && isDigit(after)) {
        throw this.#syntaxErr("leading zeros are not allowed");
      }
      return;
    }
    if (ch !== undefined && ch >= 0x31 && ch <= 0x39) {
      this.#eatDigits();
      return;
    }
    throw this.#syntaxErr("invalid integer");
  }

  #parseIJsonInt(): bigint {
    const start = this.#pos;
    this.#eatInt(false);
    const raw = this.#src.slice(start, this.#pos);
    const value = BigInt(raw);
    if (value < IJSON_MIN || value > IJSON_MAX) {
      throw invalidJsonPath(`index out of range \`${raw}\``);
    }
    return value;
  }

  #parseString(): string {
    const quote = this.#peek();
    if (quote !== 0x22 /* " */ && quote !== 0x27 /* ' */) {
      throw this.#syntaxErr("expected string literal");
    }
    this.#pos += 1;
    let out = "";
    let chunkStart = this.#pos;
    while (this.#pos < this.#src.length) {
      const b = this.#src.charCodeAt(this.#pos);
      if (b === quote) {
        out += this.#src.slice(chunkStart, this.#pos);
        this.#pos += 1;
        return out;
      }
      if (b < 0x20) {
        throw invalidJsonPath(
          `unescaped control character 0x${b.toString(16).toUpperCase().padStart(2, "0")} in string`,
        );
      }
      if (b === 0x5c /* \ */) {
        out += this.#src.slice(chunkStart, this.#pos);
        this.#pos += 1;
        if (this.#pos >= this.#src.length) {
          throw invalidJsonPath("unterminated escape sequence");
        }
        const esc = this.#src.charCodeAt(this.#pos);
        this.#pos += 1;
        if (esc === quote) {
          out += String.fromCharCode(quote);
        } else if (esc === 0x5c /* \ */) {
          out += "\\";
        } else if (esc === 0x2f /* / */) {
          out += "/";
        } else if (esc === 0x62 /* b */) {
          out += "\b";
        } else if (esc === 0x66 /* f */) {
          out += "\f";
        } else if (esc === 0x6e /* n */) {
          out += "\n";
        } else if (esc === 0x72 /* r */) {
          out += "\r";
        } else if (esc === 0x74 /* t */) {
          out += "\t";
        } else if (esc === 0x75 /* u */) {
          out += this.#parseUnicodeEscape();
        } else {
          const badCp = this.#src.codePointAt(this.#pos - 1);
          const badCh =
            badCp !== undefined ? String.fromCodePoint(badCp) : String.fromCharCode(esc);
          throw invalidJsonPath(`invalid escape sequence \`\\${badCh}\``);
        }
        chunkStart = this.#pos;
      } else {
        this.#pos += 1;
      }
    }
    throw invalidJsonPath("unterminated string literal");
  }

  #parseHex4(): number {
    if (this.#pos + 4 > this.#src.length) {
      throw invalidJsonPath("invalid unicode escape");
    }
    for (let i = 0; i < 4; i += 1) {
      if (!isHexDigit(this.#src.charCodeAt(this.#pos + i))) {
        throw invalidJsonPath("invalid unicode escape");
      }
    }
    const val = Number.parseInt(this.#src.slice(this.#pos, this.#pos + 4), 16);
    this.#pos += 4;
    return val;
  }

  #parseUnicodeEscape(): string {
    const code = this.#parseHex4();
    if (code >= 0xd800 && code <= 0xdbff) {
      if (!this.#src.startsWith("\\u", this.#pos)) {
        throw invalidJsonPath("unpaired high surrogate in unicode escape");
      }
      this.#pos += 2;
      const low = this.#parseHex4();
      if (low < 0xdc00 || low > 0xdfff) {
        throw invalidJsonPath("invalid low surrogate in unicode escape");
      }
      const cp = 0x10000 + (((code - 0xd800) << 10) | (low - 0xdc00));
      return String.fromCodePoint(cp);
    }
    if (code >= 0xdc00 && code <= 0xdfff) {
      throw invalidJsonPath("unpaired low surrogate in unicode escape");
    }
    return String.fromCharCode(code);
  }

  #parseLogicalOrExpr(): FilterExpression {
    const acc = this.#parseBasicExpr();
    assertCompared(acc);
    return this.#finishLogical(acc);
  }

  #parseLogicalAndExpr(): FilterExpression {
    const acc = this.#parseBasicExpr();
    assertCompared(acc);
    return this.#parseLogicalTail(acc, "&&", "and", () => this.#parseBasicExpr());
  }

  #finishLogical(expr: FilterExpression): FilterExpression {
    const anded = this.#parseLogicalTail(expr, "&&", "and", () => this.#parseBasicExpr());
    return this.#parseLogicalTail(anded, "||", "or", () => this.#parseLogicalAndExpr());
  }

  #parseLogicalTail(
    initial: FilterExpression,
    tok: string,
    operator: LogicalOperator,
    parseRhs: () => FilterExpression,
  ): FilterExpression {
    let acc = initial;
    for (;;) {
      const saved = this.#pos;
      this.#skipWs();
      if (this.#src.startsWith(tok, this.#pos)) {
        assertCompared(acc);
        this.#pos += tok.length;
        this.#skipWs();
        const right = parseRhs();
        assertCompared(right);
        acc = { kind: "logical", left: acc, operator, right };
      } else {
        this.#pos = saved;
        return acc;
      }
    }
  }

  #parseBasicExpr(): FilterExpression {
    const ch = this.#peek();
    if (ch === 0x21 /* ! */) {
      this.#pos += 1;
      this.#skipWs();
      const next = this.#peek();
      let inner: FilterExpression;
      if (next === 0x28 /* ( */) {
        inner = this.#parseParenInner();
      } else if (next === 0x40 /* @ */ || next === 0x24 /* $ */) {
        inner = this.#parseFilterQuery().expr;
      } else if (next !== undefined && isLower(next)) {
        inner = this.#parseFunctionExpr();
        assertCompared(inner);
      } else {
        throw this.#syntaxErr("expected expression after `!`");
      }
      return { kind: "not", expression: inner };
    }
    if (ch === 0x28 /* ( */) {
      return this.#parseParenInner();
    }
    const { expr: atom, kind } = this.#parseAtom();
    const { expr, isCmp } = this.#tryFinishComparison(atom, kind);
    if (kind === "literal" && !isCmp) {
      throw this.#syntaxErr("expected comparison operator");
    }
    return expr;
  }

  #parseParenInner(): FilterExpression {
    return this.#withDepth(() => {
      this.#pos += 1;
      this.#skipWs();
      const inner = this.#parseLogicalOrExpr();
      this.#skipWs();
      if (this.#peek() !== 0x29 /* ) */) {
        throw this.#syntaxErr("expected `)`");
      }
      this.#pos += 1;
      return inner;
    });
  }

  #tryParseComparisonOp(): ComparisonOperator | undefined {
    const ops: readonly [string, ComparisonOperator, boolean][] = [
      ["==", "==", false],
      ["!=", "!=", false],
      ["<=", "<=", false],
      [">=", ">=", false],
      ["<", "<", false],
      [">", ">", false],
      ["contains", "contains", true],
      ["in", "in", true],
    ];
    for (const [tok, op, word] of ops) {
      if (this.#src.startsWith(tok, this.#pos)) {
        if (word && this.#pos + tok.length < this.#src.length) {
          if (isIdentCont(this.#src.charCodeAt(this.#pos + tok.length))) continue;
        }
        this.#pos += tok.length;
        return op;
      }
    }
    return undefined;
  }

  #tryFinishComparison(
    left: FilterExpression,
    kind: AtomKind,
  ): { readonly expr: FilterExpression; readonly isCmp: boolean } {
    const saved = this.#pos;
    this.#skipWs();
    const operator = this.#tryParseComparisonOp();
    if (operator === undefined) {
      this.#pos = saved;
      return { expr: left, isCmp: false };
    }
    if (kind === "query-non-strict") {
      throw invalidJsonPath("non-singular query is not comparable");
    }
    this.#skipWs();
    const { expr: right, kind: rkind } = this.#parseAtom();
    if (rkind === "query-non-strict") {
      throw invalidJsonPath("non-singular query is not comparable");
    }
    assertComparable(left);
    assertComparable(right);
    return {
      expr: { kind: "comparison", left, operator, right },
      isCmp: true,
    };
  }

  #parseAtom(): { readonly expr: FilterExpression; readonly kind: AtomKind } {
    const ch = this.#peek();
    if (ch === 0x40 /* @ */ || ch === 0x24 /* $ */) {
      const { expr, strict } = this.#parseFilterQuery();
      return { expr, kind: strict ? "query-strict" : "query-non-strict" };
    }
    if (ch !== undefined && isLower(ch)) {
      const kw = this.#tryParseKeyword();
      if (kw !== undefined) return { expr: kw, kind: "literal" };
      return { expr: this.#parseFunctionExpr(), kind: "function" };
    }
    return { expr: this.#parseLiteral(), kind: "literal" };
  }

  #parseFilterQuery(): { readonly expr: FilterExpression; readonly strict: boolean } {
    const isRoot = this.#peek() === 0x24 /* $ */;
    this.#pos += 1;
    const { segment, strict } = this.#parseSegments();
    const query: Query = { segments: segment };
    return {
      expr: isRoot ? { kind: "root-query", query } : { kind: "relative-query", query },
      strict,
    };
  }

  #tryParseKeyword(): FilterExpression | undefined {
    const keywords: readonly [string, FilterExpression][] = [
      ["true", { kind: "bool", value: true }],
      ["false", { kind: "bool", value: false }],
      ["null", { kind: "null" }],
    ];
    for (const [tok, expr] of keywords) {
      if (this.#src.startsWith(tok, this.#pos)) {
        const afterPos = this.#pos + tok.length;
        if (afterPos < this.#src.length) {
          const after = this.#src.charCodeAt(afterPos);
          if (isIdentCont(after) || after === 0x28 /* ( */) continue;
        }
        this.#pos = afterPos;
        return expr;
      }
    }
    return undefined;
  }

  #parseLiteral(): FilterExpression {
    const ch = this.#peek();
    if (ch === 0x22 /* " */ || ch === 0x27 /* ' */) {
      return { kind: "string", value: this.#parseString() };
    }
    if (ch === 0x5b /* [ */) {
      return this.#withDepth(() => ({
        kind: "array",
        values: this.#parseDelimited(0x5d /* ] */, true, () => this.#parseLiteral())
          .items,
      }));
    }
    if (ch === 0x2d /* - */ || (ch !== undefined && isDigit(ch))) {
      return this.#parseNumber();
    }
    if (ch === 0x74 /* t */ || ch === 0x66 /* f */ || ch === 0x6e /* n */) {
      const kw = this.#tryParseKeyword();
      if (kw !== undefined) return kw;
      throw this.#syntaxErr("expected literal");
    }
    throw this.#syntaxErr("expected literal");
  }

  #parseNumber(): FilterExpression {
    const start = this.#pos;
    this.#eatInt(true);
    let isFloat = false;
    if (this.#peek() === 0x2e /* . */) {
      isFloat = true;
      this.#pos += 1;
      if (this.#eatDigits() === 0) {
        throw this.#syntaxErr("expected digits after decimal point");
      }
    }
    const expCh = this.#peek();
    if (expCh === 0x65 /* e */ || expCh === 0x45 /* E */) {
      isFloat = true;
      this.#pos += 1;
      const signCh = this.#peek();
      if (signCh === 0x2b /* + */ || signCh === 0x2d /* - */) this.#pos += 1;
      if (this.#eatDigits() === 0) {
        throw this.#syntaxErr("expected digits in exponent");
      }
    }
    const raw = this.#src.slice(start, this.#pos);
    if (raw === "-0") return { kind: "int", value: 0n };
    if (!isFloat) {
      const big = BigInt(raw);
      if (big >= I64_MIN && big <= I64_MAX) return { kind: "int", value: big };
    }
    return { kind: "float", value: Number(raw) };
  }

  #parseFunctionExpr(): FilterExpression {
    return this.#withDepth(() => {
      const start = this.#pos;
      const first = this.#peek();
      if (first === undefined || !isLower(first)) {
        throw this.#syntaxErr("expected function name");
      }
      this.#pos += 1;
      while (this.#pos < this.#src.length) {
        const ch = this.#src.charCodeAt(this.#pos);
        if (isLower(ch) || isDigit(ch) || ch === 0x5f /* _ */) this.#pos += 1;
        else break;
      }
      const name = this.#src.slice(start, this.#pos);
      if (this.#peek() !== 0x28 /* ( */) {
        throw this.#syntaxErr("expected `(` after function name");
      }
      const { items } = this.#parseDelimited(0x29 /* ) */, true, () =>
        this.#parseFunctionArgument(),
      );
      const args = assertWellTyped(name, items);
      return { kind: "function", name, args };
    });
  }

  #parseFunctionArgument(): {
    readonly expr: FilterExpression;
    readonly logicalOnly: boolean;
  } {
    const ch = this.#peek();
    if (ch === 0x21 /* ! */ || ch === 0x28 /* ( */) {
      return { expr: this.#parseLogicalOrExpr(), logicalOnly: true };
    }
    const { expr: atom, kind } = this.#parseAtom();
    const { expr, isCmp } = this.#tryFinishComparison(atom, kind);
    if (kind === "literal" && !isCmp) {
      return { expr, logicalOnly: false };
    }
    return { expr: this.#finishLogical(expr), logicalOnly: false };
  }
}

function parseJsonPath(query: string): Query {
  if (typeof query !== "string") {
    throw invalidJsonPath("JSONPath query must start with `$` at byte 0");
  }
  return new ParserCursor(query).parse();
}

// ---------------------------------------------------------------------------
// Evaluator (matches crates/loro-internal/src/jsonpath/jsonpath_impl.rs)

type ExprValue =
  | { readonly kind: "bool"; readonly value: boolean }
  | { readonly kind: "int"; readonly value: bigint }
  | { readonly kind: "float"; readonly value: number }
  | { readonly kind: "str"; readonly value: string }
  | { readonly kind: "null" }
  | { readonly kind: "list"; readonly value: readonly unknown[] }
  | { readonly kind: "value"; readonly value: unknown }
  | { readonly kind: "nodes"; readonly nodes: readonly unknown[] };

type ValRef =
  | { readonly kind: "int"; readonly value: bigint }
  | { readonly kind: "float"; readonly value: number }
  | { readonly kind: "str"; readonly value: string }
  | { readonly kind: "bool"; readonly value: boolean }
  | { readonly kind: "null" }
  | { readonly kind: "list"; readonly value: readonly unknown[] }
  | { readonly kind: "other" };

const textEncoder = new TextEncoder();

function utf8ByteLength(str: string): number {
  for (let i = 0; i < str.length; i += 1) {
    if (str.charCodeAt(i) >= 0x80) return textEncoder.encode(str).length;
  }
  return str.length;
}

function plainToValRef(value: unknown): ValRef {
  if (value === null) return { kind: "null" };
  if (typeof value === "boolean") return { kind: "bool", value };
  if (typeof value === "string") return { kind: "str", value };
  if (typeof value === "bigint") return { kind: "int", value };
  if (typeof value === "number") {
    return Number.isSafeInteger(value) && !Object.is(value, -0)
      ? { kind: "int", value: BigInt(value) }
      : { kind: "float", value };
  }
  if (Array.isArray(value)) return { kind: "list", value };
  return { kind: "other" };
}

function exprToValRef(expr: ExprValue): ValRef {
  switch (expr.kind) {
    case "int":
      return { kind: "int", value: expr.value };
    case "float":
      return { kind: "float", value: expr.value };
    case "str":
      return { kind: "str", value: expr.value };
    case "bool":
      return { kind: "bool", value: expr.value };
    case "null":
      return { kind: "null" };
    case "list":
      return { kind: "list", value: expr.value };
    case "value":
      return plainToValRef(expr.value);
    case "nodes":
      return { kind: "null" };
  }
}

function nodeValue(node: unknown): unknown {
  if (isDocRoot(node)) return node.toJSON();
  if (isContainer(node)) return node.toJSON();
  return node;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return (
    typeof value === "object" &&
    value !== null &&
    !Array.isArray(value) &&
    !(value instanceof Uint8Array) &&
    !isContainer(value) &&
    !isDocRoot(value)
  );
}

function getByKey(
  node: unknown,
  key: string,
): { found: true; value: unknown } | undefined {
  if (isDocRoot(node)) {
    const child = node.getRootByKey(key);
    return child === undefined ? undefined : { found: true, value: child };
  }
  if (node instanceof LoroMap) {
    node._ensureHydrated();
    const record = node._entries.get(key);
    return record === undefined || record.deleted
      ? undefined
      : { found: true, value: node.get(key) };
  }
  if (node instanceof Map) {
    return node.has(key) ? { found: true, value: node.get(key) } : undefined;
  }
  if (isPlainObject(node)) {
    return Object.prototype.hasOwnProperty.call(node, key)
      ? { found: true, value: node[key] }
      : undefined;
  }
  return undefined;
}

function getByIndex(
  node: unknown,
  index: number,
): { found: true; value: unknown } | undefined {
  if (index < 0) return undefined;
  if (node instanceof LoroList) {
    return index < node.length ? { found: true, value: node.get(index) } : undefined;
  }
  if (Array.isArray(node)) {
    return index < node.length ? { found: true, value: node[index] } : undefined;
  }
  return undefined;
}

function lengthForPath(node: unknown): number {
  if (isDocRoot(node)) return node.getRoots().length;
  if (node instanceof LoroMap) return node.size;
  if (node instanceof Map) return node.size;
  if (node instanceof LoroList) return node.length;
  if (node instanceof LoroText) return node.length;
  if (node instanceof LoroTree) {
    throw evaluationError("JSONPath tree length is not implemented");
  }
  if (node instanceof LoroCounter) return 0;
  if (typeof node === "string") return utf8ByteLength(node);
  if (Array.isArray(node)) return node.length;
  if (isPlainObject(node)) return Object.keys(node).length;
  return 0;
}

function collectChildren(node: unknown, out: unknown[]): void {
  if (isDocRoot(node)) {
    for (const root of node.getRoots()) out.push(root);
    return;
  }
  if (node instanceof LoroMap) {
    for (const value of node.values()) out.push(value);
    return;
  }
  if (node instanceof Map) {
    for (const value of node.values()) out.push(value);
    return;
  }
  if (node instanceof LoroList) {
    for (const value of node.toArray()) out.push(value);
    return;
  }
  if (node instanceof LoroTree) {
    throw evaluationError("JSONPath tree traversal is not implemented");
  }
  if (Array.isArray(node)) {
    for (const item of node) out.push(item);
    return;
  }
  if (isPlainObject(node)) {
    for (const value of Object.values(node)) out.push(value);
  }
}

function exprToLogical(expr: ExprValue): boolean {
  switch (expr.kind) {
    case "bool":
      return expr.value;
    case "str":
      return expr.value.length > 0;
    case "int":
      return expr.value !== 0n;
    case "float":
      return expr.value !== 0 && !Number.isNaN(expr.value);
    case "null":
      return false;
    case "list":
      return expr.value.length > 0;
    case "nodes":
      return expr.nodes.length > 0;
    case "value": {
      const v = expr.value;
      if (typeof v === "boolean") return v;
      if (typeof v === "string") return v.length > 0;
      if (typeof v === "bigint") return v !== 0n;
      if (typeof v === "number") return v !== 0 && !Number.isNaN(v);
      if (Array.isArray(v)) return v.length > 0;
      if (isPlainObject(v)) return Object.keys(v).length > 0;
      return false;
    }
  }
}

function compareOrd<T extends bigint | string | number>(
  a: T,
  op: ComparisonOperator,
  b: T,
): boolean {
  switch (op) {
    case "==":
      return a === b;
    case "!=":
      return a !== b;
    case "<":
      return a < b;
    case "<=":
      return a <= b;
    case ">":
      return a > b;
    case ">=":
      return a >= b;
    default:
      return false;
  }
}

function compareNums(a: number, op: ComparisonOperator, b: number): boolean {
  if (op === "==") return Math.abs(a - b) < Number.EPSILON;
  if (op === "!=") return Math.abs(a - b) >= Number.EPSILON;
  return compareOrd(a, op, b);
}

function compareUnicodeStrings(a: string, b: string): number {
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    const ca = a.codePointAt(i)!;
    const cb = b.codePointAt(j)!;
    if (ca !== cb) return ca < cb ? -1 : 1;
    i += ca > 0xffff ? 2 : 1;
    j += cb > 0xffff ? 2 : 1;
  }
  return i === a.length ? (j === b.length ? 0 : -1) : 1;
}

function compareStrings(a: string, op: ComparisonOperator, b: string): boolean {
  if (op === "==") return a === b;
  if (op === "!=") return a !== b;
  const cmp = compareUnicodeStrings(a, b);
  switch (op) {
    case "<":
      return cmp < 0;
    case "<=":
      return cmp <= 0;
    case ">":
      return cmp > 0;
    case ">=":
      return cmp >= 0;
    default:
      return false;
  }
}

function compareValRef(l: ValRef, op: ComparisonOperator, r: ValRef): boolean {
  if (op === "in") {
    return (
      r.kind === "list" &&
      r.value.some((item) => compareValRef(l, "==", plainToValRef(item)))
    );
  }
  if (l.kind === "int" && r.kind === "int") return compareOrd(l.value, op, r.value);
  if (l.kind === "float" && r.kind === "float") return compareNums(l.value, op, r.value);
  if (l.kind === "float" && r.kind === "int") {
    return compareNums(l.value, op, Number(r.value));
  }
  if (l.kind === "int" && r.kind === "float") {
    return compareNums(Number(l.value), op, r.value);
  }
  if (l.kind === "str" && r.kind === "str") {
    return op === "contains"
      ? l.value.includes(r.value)
      : compareStrings(l.value, op, r.value);
  }
  if (l.kind === "bool" && r.kind === "bool") {
    if (op === "==") return l.value === r.value;
    if (op === "!=") return l.value !== r.value;
    return false;
  }
  if (l.kind === "null" && r.kind === "null") {
    return op === "==";
  }
  return false;
}

class Evaluator {
  readonly #root: unknown;
  readonly #rootQueryCache = new WeakMap<Query, readonly unknown[]>();

  constructor(root: unknown) {
    this.#root = root;
  }

  evaluateSegment(base: unknown, segment: Segment, results: unknown[]): void {
    if (segment.kind === "root") {
      results.push(base);
      return;
    }
    const { left, selectors } = segment;
    const recursive = segment.kind === "recursive";
    const step = (node: unknown): void => {
      if (recursive) this.#recursiveDescent(node, selectors, results);
      else this.#applySelectors(node, selectors, results);
    };
    if (left.kind === "root") {
      step(base);
    } else {
      const intermediate: unknown[] = [];
      this.evaluateSegment(base, left, intermediate);
      for (const node of intermediate) step(node);
    }
  }

  #applySelectors(
    node: unknown,
    selectors: readonly Selector[],
    results: unknown[],
  ): void {
    for (const sel of selectors) {
      switch (sel.kind) {
        case "name": {
          const hit = getByKey(node, sel.name);
          if (hit !== undefined) results.push(hit.value);
          break;
        }
        case "index": {
          let idx = sel.index;
          if (idx < 0n) idx += BigInt(lengthForPath(node));
          if (idx >= 0n && idx <= BigInt(Number.MAX_SAFE_INTEGER)) {
            const hit = getByIndex(node, Number(idx));
            if (hit !== undefined) results.push(hit.value);
          }
          break;
        }
        case "slice": {
          const len = BigInt(lengthForPath(node));
          const effStep = sel.step ?? 1n;
          if (effStep === 0n) continue;
          const norm = (v: bigint): bigint => (v < 0n ? v + len : v);
          const clamp = (v: bigint, min: bigint, max: bigint): bigint =>
            v < min ? min : v > max ? max : v;
          const startIdx = clamp(
            norm(sel.start ?? (effStep > 0n ? 0n : len - 1n)),
            0n,
            len,
          );
          const stopIdx = clamp(
            norm(sel.stop ?? (effStep > 0n ? len : -len - 1n)),
            -1n,
            len,
          );
          for (let i = startIdx; effStep > 0n ? i < stopIdx : i > stopIdx; i += effStep) {
            if (i >= 0n && i <= BigInt(Number.MAX_SAFE_INTEGER)) {
              const hit = getByIndex(node, Number(i));
              if (hit !== undefined) results.push(hit.value);
            }
          }
          break;
        }
        case "wild":
          collectChildren(node, results);
          break;
        case "filter": {
          const children: unknown[] = [];
          collectChildren(node, children);
          for (const child of children) {
            if (this.#evalFilterExpr(child, sel.expression)) results.push(child);
          }
          break;
        }
      }
    }
  }

  #recursiveDescent(
    node: unknown,
    selectors: readonly Selector[],
    results: unknown[],
  ): void {
    this.#applySelectors(node, selectors, results);
    const children: unknown[] = [];
    collectChildren(node, children);
    for (const child of children) {
      this.#recursiveDescent(child, selectors, results);
    }
  }

  #evalRootQueryCached(query: Query): readonly unknown[] {
    const cached = this.#rootQueryCache.get(query);
    if (cached !== undefined) return cached;
    const out: unknown[] = [];
    this.evaluateSegment(this.#root, query.segments, out);
    this.#rootQueryCache.set(query, out);
    return out;
  }

  #evalFilterExpr(current: unknown, expr: FilterExpression): boolean {
    return exprToLogical(this.#evalExpr(current, expr));
  }

  #evalExpr(current: unknown, expr: FilterExpression): ExprValue {
    switch (expr.kind) {
      case "bool":
        return { kind: "bool", value: expr.value };
      case "null":
        return { kind: "null" };
      case "string":
        return { kind: "str", value: expr.value };
      case "int":
        return { kind: "int", value: expr.value };
      case "float":
        return { kind: "float", value: expr.value };
      case "array": {
        const list: unknown[] = [];
        for (const item of expr.values) {
          const val = this.#evalExpr(current, item);
          if (val.kind === "nodes") return { kind: "null" };
          if (val.kind === "null") list.push(null);
          else list.push(val.value);
        }
        return { kind: "list", value: list };
      }
      case "not":
        return { kind: "bool", value: !this.#evalFilterExpr(current, expr.expression) };
      case "logical": {
        const l = this.#evalFilterExpr(current, expr.left);
        return {
          kind: "bool",
          value:
            expr.operator === "and"
              ? l && this.#evalFilterExpr(current, expr.right)
              : l || this.#evalFilterExpr(current, expr.right),
        };
      }
      case "comparison": {
        const l = this.#evalExpr(current, expr.left);
        const r = this.#evalExpr(current, expr.right);
        return { kind: "bool", value: this.#compareExpr(l, expr.operator, r) };
      }
      case "relative-query": {
        const out: unknown[] = [];
        this.evaluateSegment(current, expr.query.segments, out);
        return { kind: "nodes", nodes: out };
      }
      case "root-query":
        return { kind: "nodes", nodes: this.#evalRootQueryCached(expr.query) };
      case "function":
        return this.#evalFunction(current, expr.name, expr.args);
    }
  }

  #evalFunction(
    current: unknown,
    name: string,
    args: readonly FilterExpression[],
  ): ExprValue {
    if (name === "count" && args.length === 1) {
      const arg = this.#evalExpr(current, args[0]!);
      return { kind: "int", value: arg.kind === "nodes" ? BigInt(arg.nodes.length) : 0n };
    }
    if (name === "length" && args.length === 1) {
      const arg = this.#evalExpr(current, args[0]!);
      if (arg.kind === "str")
        return { kind: "int", value: BigInt(utf8ByteLength(arg.value)) };
      if (arg.kind === "list") return { kind: "int", value: BigInt(arg.value.length) };
      if (arg.kind === "value") {
        return { kind: "int", value: BigInt(lengthForPath(arg.value)) };
      }
      return { kind: "int", value: 0n };
    }
    if (name === "value" && args.length === 1) {
      const arg = this.#evalExpr(current, args[0]!);
      if (arg.kind === "nodes" && arg.nodes.length === 1) {
        return { kind: "value", value: nodeValue(arg.nodes[0]) };
      }
      return { kind: "null" };
    }
    if (name === "match" || name === "search") {
      throw evaluationError(
        `JSONPath function \`${name}()\` is declared but not implemented`,
      );
    }
    throw evaluationError(
      `JSONPath function \`${name}\` is declared but does not have an evaluator`,
    );
  }

  #compareExpr(l: ExprValue, op: ComparisonOperator, r: ExprValue): boolean {
    if (l.kind === "nodes" && r.kind === "nodes") {
      if (l.nodes.length === 0 || r.nodes.length === 0) return false;
      const rVals = r.nodes.map((b) => plainToValRef(nodeValue(b)));
      return l.nodes.some((a) => {
        const lv = plainToValRef(nodeValue(a));
        return rVals.some((rv) => compareValRef(lv, op, rv));
      });
    }
    if (l.kind === "nodes") {
      const rv = exprToValRef(r);
      if (op === "in" && rv.kind !== "list") return false;
      return l.nodes.some((a) => compareValRef(plainToValRef(nodeValue(a)), op, rv));
    }
    if (r.kind === "nodes") {
      const lv = exprToValRef(l);
      return r.nodes.some((b) => compareValRef(lv, op, plainToValRef(nodeValue(b))));
    }
    return compareValRef(exprToValRef(l), op, exprToValRef(r));
  }
}

export function evaluateJsonPath(root: unknown, query: string): unknown[] {
  const parsed = parseCached(query);
  const evaluator = new Evaluator(root);
  const nodes: unknown[] = [];
  evaluator.evaluateSegment(root, parsed.segments, nodes);
  return nodes.map((node) => (isDocRoot(node) ? node.toJSON() : node));
}

// ---------------------------------------------------------------------------
// Conservative NFA event matcher (matches crates/loro-internal/src/jsonpath/subscription.rs)

type MatchSelector =
  | { readonly kind: "name"; readonly name: string }
  | { readonly kind: "index"; readonly index: number }
  | { readonly kind: "wildcard" };

interface MatchStep {
  readonly recursive: boolean;
  readonly selectors: readonly MatchSelector[];
}

type PathElem =
  | { readonly kind: "key"; readonly value: string }
  | { readonly kind: "seq"; readonly value: number | undefined };

function toMatchSelector(sel: Selector): MatchSelector {
  if (sel.kind === "name") return { kind: "name", name: sel.name };
  if (
    sel.kind === "index" &&
    sel.index >= 0n &&
    sel.index <= BigInt(Number.MAX_SAFE_INTEGER)
  ) {
    return { kind: "index", index: Number(sel.index) };
  }
  return { kind: "wildcard" };
}

function buildSteps(segment: Segment, steps: MatchStep[]): void {
  if (segment.kind === "root") return;
  buildSteps(segment.left, steps);
  steps.push({
    recursive: segment.kind === "recursive",
    selectors: segment.selectors.map(toMatchSelector),
  });
}

function selectorMatches(selectors: readonly MatchSelector[], elem: PathElem): boolean {
  return selectors.some((sel) => {
    if (sel.kind === "wildcard") return true;
    if (sel.kind === "name") return elem.kind === "key" && elem.value === sel.name;
    return elem.kind === "seq" && (elem.value === undefined || elem.value === sel.index);
  });
}

export function compileJsonPathEventMatcher(
  query: string,
): (event: LoroEvent) => boolean {
  const parsed = parseCached(query);
  const steps: MatchStep[] = [];
  buildSteps(parsed.segments, steps);

  const passedThroughWildcard = (positions: readonly number[]): boolean =>
    positions.some(
      (pos) =>
        pos > 0 && steps[pos - 1]!.selectors.some((sel) => sel.kind === "wildcard"),
    );

  const stepPositions = (positions: readonly number[], elem: PathElem): number[] => {
    const next = new Set<number>();
    for (const pos of positions) {
      if (pos >= steps.length) {
        next.add(pos);
        continue;
      }
      const step = steps[pos]!;
      if (step.recursive) next.add(pos);
      if (selectorMatches(step.selectors, elem)) next.add(pos + 1);
    }
    return [...next].sort((a, b) => a - b);
  };

  const positionsAfter = (path: readonly (string | number)[]): number[] => {
    let positions = [0];
    for (const part of path) {
      const elem: PathElem =
        typeof part === "string"
          ? { kind: "key", value: part }
          : { kind: "seq", value: part };
      positions = stepPositions(positions, elem);
      if (positions.length === 0) break;
    }
    return positions;
  };

  return (event) => {
    const basePositions = positionsAfter(event.path as readonly (string | number)[]);
    if (basePositions.length === 0) return false;
    if (basePositions.some((p) => p >= steps.length)) return true;
    if (event.diff.type === "map") {
      const keys = Object.keys(event.diff.updated);
      return (
        (passedThroughWildcard(basePositions) && keys.length > 0) ||
        keys.some(
          (key) => stepPositions(basePositions, { kind: "key", value: key }).length > 0,
        )
      );
    }
    if (event.diff.type === "text") return false;
    return stepPositions(basePositions, { kind: "seq", value: undefined }).length > 0;
  };
}
